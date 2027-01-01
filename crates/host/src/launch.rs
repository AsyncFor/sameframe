//! `sameframe COMMAND`: starts the host in the background if none runs, then the
//! application.

use std::fs::{File, OpenOptions};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, WaitForMultipleObjects, WaitForSingleObject,
};

use crate::Options;
use crate::guest;
use crate::instance::{self, ALREADY_RUNNING};

const MAX_LOG: u64 = 1 << 20;

/// Fails with 125 without sameframe in the distribution, with 127 without the command.
const CHECK: &str = r#"command -v sameframe-run >/dev/null || exit 125
command -v -- "$1" >/dev/null || exit 127"#;
const RUN: &str = r#"exec sameframe-run "$@""#;
const BENCH: &str = "/opt/sameframe/bin/sameframe-bench";

pub fn launch(options: &Options, system_mesa: bool, command: &[String]) -> Result<ExitCode> {
    let log = prepare(options, &command[0])?;
    let mut app = shell(&options.distro, RUN);
    if system_mesa {
        app.arg("--system-mesa");
    }
    // The application outlives this process.
    app.args(command)
        .stdin(Stdio::null())
        .stdout(output(log.as_ref())?)
        .stderr(output(log.as_ref())?)
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .context("cannot run wsl.exe")?;
    Ok(ExitCode::SUCCESS)
}

/// Runs the benchmark in this console.
pub fn bench(options: &Options, arguments: &[String]) -> Result<ExitCode> {
    prepare(options, BENCH)?;
    let status = shell(&options.distro, RUN)
        .arg(BENCH)
        .args(arguments)
        .status()
        .context("cannot run wsl.exe")?;
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Checks that the program can run, then makes sure a host serves it. Returns
/// the log of the background processes; release builds keep none.
fn prepare(options: &Options, program: &str) -> Result<Option<(File, PathBuf)>> {
    keep_std_handles_private();
    let distro = &options.distro;
    let status = shell(distro, CHECK)
        .arg(program)
        .status()
        .context("cannot run wsl.exe")?;
    match status.code() {
        Some(0) => {}
        Some(125) => bail!("sameframe is not installed in {distro}: run `sameframe install`"),
        Some(127) => bail!("{program}: command not found in {distro}"),
        _ => bail!("cannot run commands in {distro} ({status})"),
    }
    let log = if cfg!(debug_assertions) {
        Some(open_log()?)
    } else {
        None
    };
    ensure_host(options, log.as_ref())?;
    Ok(log)
}

/// Where a background process writes.
fn output(log: Option<&(File, PathBuf)>) -> Result<Stdio> {
    Ok(match log {
        Some((file, _)) => file.try_clone()?.into(),
        None => Stdio::null(),
    })
}

/// A login shell, so that commands are found as they are in a terminal.
fn shell(distro: &str, script: &str) -> Command {
    let mut command = guest::wsl(distro);
    command.args(["/bin/sh", "-lc", script, "sh"]);
    command
}

/// Returns once a host serves the distribution.
fn ensure_host(options: &Options, log: Option<&(File, PathBuf)>) -> Result<()> {
    let ready = instance::ready_event(&options.distro)?;
    // SAFETY: our own handle.
    if unsafe { WaitForSingleObject(ready.0, 0) } == WAIT_OBJECT_0 {
        return Ok(());
    }
    let mut host = Command::new(std::env::current_exe()?);
    host.args(["--distro", &options.distro]);
    if let Some(layout) = &options.xkb_layout {
        host.args(["--xkb-layout", layout]);
    }
    // A hidden console, which its wsl.exe children share. Not the current
    // directory, which the long-running process would keep locked.
    let mut child = host
        .arg("host")
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(output(log)?)
        .stderr(output(log)?)
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .context("cannot start the host")?;
    let handles = [ready.0, HANDLE(child.as_raw_handle())];
    // SAFETY: both handles are open for the duration of the wait.
    let woke = unsafe { WaitForMultipleObjects(&handles, false, 60_000) };
    if woke == WAIT_OBJECT_0 {
        return Ok(());
    }
    if woke == WAIT_TIMEOUT {
        bail!("the host did not start within 60 s; run `sameframe host` to see why");
    }
    let status = child.wait()?;
    if status.code() == Some(ALREADY_RUNNING.into()) {
        // Another launcher started one at the same time.
        // SAFETY: our own handle.
        if unsafe { WaitForSingleObject(ready.0, 30_000) } == WAIT_OBJECT_0 {
            return Ok(());
        }
        bail!("a host for another distribution is running; run `sameframe stop` first");
    }
    let Some((_, path)) = log else {
        bail!(
            "the host did not start (after a WSL update, run `sameframe install`); run `sameframe host` to see why"
        );
    };
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    bail!(
        "the host did not start (after a WSL update, run `sameframe install`). Last lines of {}:\n{}",
        path.display(),
        lines[lines.len().saturating_sub(10)..].join("\n")
    )
}

fn open_log() -> Result<(File, PathBuf)> {
    let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
    let directory = PathBuf::from(base).join("sameframe");
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("cannot create {}", directory.display()))?;
    let path = directory.join("sameframe.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG) {
        let _ = std::fs::remove_file(&path);
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    Ok((file, path))
}

/// Keeps the background processes from inheriting our console or pipes, which
/// would leave a caller waiting for them to close.
fn keep_std_handles_private() {
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: changes a flag of our own handles.
        unsafe {
            if let Ok(handle) = GetStdHandle(id)
                && !handle.is_invalid()
            {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
            }
        }
    }
}
