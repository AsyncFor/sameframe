//! Windows side of sameframe: shows WSL Wayland windows as native windows.

mod alloc;
mod cursor;
mod d3d;
mod doctor;
mod events;
mod guest;
mod handle;
mod input;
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

const USAGE: &str = "usage: sameframe-host [run|doctor [--stage present|duplicate|claim|pixels|loop]] \
                     [--distro NAME] [--xkb-layout L[:V]]";

pub struct Options {
    pub distro: String,
    /// `L[:V]`, overriding the Windows keyboard layout.
    pub xkb_layout: Option<String>,
}

fn main() -> ExitCode {
    match start() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("sameframe-host: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn start() -> Result<ExitCode> {
    let mut options = Options {
        distro: "Ubuntu".into(),
        xkb_layout: None,
    };
    let mut doctor = false;
    let mut stage = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "run" => doctor = false,
            "doctor" => doctor = true,
            "--distro" => options.distro = value()?,
            "--xkb-layout" => options.xkb_layout = Some(value()?),
            "--stage" => {
                let name = value()?;
                stage = Some(
                    doctor::Stage::parse(&name)
                        .with_context(|| format!("unknown stage {name:?}\n{USAGE}"))?,
                );
            }
            _ => bail!("unknown argument {arg:?}\n{USAGE}"),
        }
    }
    // SAFETY: process-wide setup before any window exists.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }?;
    // SAFETY: a plain query.
    if unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0 {
        bail!("Remote Desktop sessions are not supported");
    }
    if doctor {
        return Ok(doctor::run(&options, stage));
    }
    ui::run(&options)?;
    Ok(ExitCode::SUCCESS)
}
