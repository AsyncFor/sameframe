//! Command line and session bootstrap.

use std::io::{BufRead, Write};
use std::os::fd::AsRawFd;

use anyhow::{Context, Result, bail};
use sameframe_protocol::{ToHost, VERSION};
use smithay::wayland::socket::ListeningSocketSource;

use crate::claim;
use crate::doctor;
use crate::gfx::Gfx;
use crate::net;
use crate::state;

const USAGE: &str = "usage: sameframe-compositor --port PORT [--doctor pixels|loop]\n       \
                     sameframe-compositor --claim TOKEN";

pub fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut port = None;
    let mut stage = None;
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--claim" => return check_claim(&value()?),
            "--port" => port = Some(value()?.parse().context("the port is not a number")?),
            "--doctor" => {
                stage = Some(match value()?.as_str() {
                    "pixels" => doctor::Stage::Pixels,
                    "loop" => doctor::Stage::Loop,
                    other => bail!("unknown doctor stage {other:?}"),
                });
            }
            _ => bail!("unknown argument {arg:?}\n{USAGE}"),
        }
    }
    let port = port.context(USAGE)?;

    let token = read_token()?;
    let listener = net::listen(port)?;
    let socket = ListeningSocketSource::with_name("sameframe-0")
        .context("cannot create the Wayland socket sameframe-0; already running?")?;
    let claim = claim::Device::open()?;
    let gfx = Gfx::new()?;

    let mut stdout = std::io::stdout();
    writeln!(stdout, "ready")?;
    stdout.flush()?;

    let (mut link, hello) = net::accept(&listener, &token)?;
    link.send(&ToHost::HelloAck {
        version: VERSION,
        renderer: gfx.name.clone(),
    })?;
    match stage {
        Some(stage) => {
            let result = doctor::run(link, gfx, claim, stage);
            drop(socket);
            result
        }
        None => state::run(link, hello, gfx, claim, socket),
    }
}

/// The host writes a random token to our stdin, so only it can connect.
fn read_token() -> Result<[u8; 32]> {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("cannot read the token")?;
    let line = line.trim();
    let mut token = [0; 32];
    if line.len() != 64 || !line.is_ascii() {
        bail!("expected a 64 digit hex token on stdin");
    }
    for (index, byte) in token.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&line[2 * index..2 * index + 2], 16)
            .context("expected a hex token on stdin")?;
    }
    Ok(token)
}

fn check_claim(token: &str) -> Result<()> {
    let token = token.parse().context("the token is not a number")?;
    let fd = claim::Device::open()?
        .claim(token)
        .context("claim failed")?;
    let target = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    if target.as_os_str() != "anon_inode:dxgresource" {
        bail!("claimed fd is {target:?}, not a dxg resource");
    }
    println!("claimed");
    Ok(())
}
