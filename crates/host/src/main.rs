//! `sameframe.exe`: runs WSL Wayland applications in native Windows windows.

mod alloc;
mod cursor;
mod d3d;
mod doctor;
mod events;
mod guest;
mod handle;
mod input;
mod install;
mod instance;
mod launch;
mod present;
mod screen;
mod share;
mod surface;
mod theme;
mod ui;
mod vsync;
mod window;

use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};

const USAGE: &str = "\
usage: sameframe [options] COMMAND [ARGS...]   run a Linux app in a Windows window
       sameframe stop                          close every window and the host
       sameframe [options] install             install or update the Linux side in WSL
       sameframe [options] bench [--uncapped] [--fullscreen]
                                               measure frame times and latency (under 2 s)
       sameframe [options] host                run the host in this console
       sameframe [options] doctor [--stage present|duplicate|claim|pixels|loop]
options:
  -d, --distro NAME     WSL distribution (default Ubuntu)
  --system-mesa         run the app with the distribution's Mesa
  --xkb-layout L[:V]    keyboard layout instead of the Windows one, when starting the host
  --                    what follows is the command";

pub struct Options {
    pub distro: String,
    /// `L[:V]`, overriding the Windows keyboard layout.
    pub xkb_layout: Option<String>,
}

enum Action {
    Host,
    Doctor,
    Stop,
    Install,
    Bench,
}

fn main() -> ExitCode {
    match start() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("sameframe: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn start() -> Result<ExitCode> {
    let mut options = Options {
        distro: "Ubuntu".into(),
        xkb_layout: None,
    };
    let mut action = None;
    let mut command = Vec::new();
    let mut system_mesa = false;
    let mut stage = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            "-d" | "--distro" => options.distro = value()?,
            "--xkb-layout" => options.xkb_layout = Some(value()?),
            "--system-mesa" => system_mesa = true,
            "--stage" => {
                let name = value()?;
                stage = Some(
                    doctor::Stage::parse(&name)
                        .with_context(|| format!("unknown stage {name:?}\n{USAGE}"))?,
                );
            }
            "host" if action.is_none() => action = Some(Action::Host),
            "doctor" if action.is_none() => action = Some(Action::Doctor),
            "stop" if action.is_none() => action = Some(Action::Stop),
            "install" if action.is_none() => action = Some(Action::Install),
            "bench" if action.is_none() => {
                action = Some(Action::Bench);
                // Everything after `bench` is for the benchmark.
                command.extend(args.by_ref());
            }
            "--" if action.is_none() => command.extend(args.by_ref()),
            // Everything after the command belongs to it.
            _ if action.is_none() && !arg.starts_with('-') => {
                command.push(arg);
                command.extend(args.by_ref());
            }
            _ => bail!("unknown argument {arg:?}\n{USAGE}"),
        }
    }

    match action {
        None if command.is_empty() => {
            eprintln!("{USAGE}");
            return Ok(ExitCode::FAILURE);
        }
        None => return launch::launch(&options, system_mesa, &command),
        Some(Action::Stop) => {
            if !instance::stop()? {
                println!("sameframe is not running");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Some(Action::Install) => return install::install(&options.distro),
        Some(Action::Bench) => return launch::bench(&options, &command),
        Some(Action::Host | Action::Doctor) => {}
    }
    // SAFETY: process-wide setup before any window exists.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }?;
    // SAFETY: a plain query.
    if unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0 {
        bail!("Remote Desktop sessions are not supported");
    }
    if matches!(action, Some(Action::Doctor)) {
        return Ok(doctor::run(&options, stage));
    }
    let Some(instance) = instance::Instance::acquire(&options.distro)? else {
        eprintln!("sameframe: a host is already running");
        return Ok(ExitCode::from(instance::ALREADY_RUNNING));
    };
    ui::run(&options, &instance)?;
    Ok(ExitCode::SUCCESS)
}
