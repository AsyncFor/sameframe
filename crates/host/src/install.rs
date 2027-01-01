//! `sameframe install`: installs or updates the Linux side in a distribution.
//! A released sameframe.exe carries it appended to itself; a developer build
//! installs from the source tree it was built from.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail};

use crate::instance;

/// Ends a released executable, after the bundle and its length (`u64` LE).
const MARK: &[u8; 8] = b"SFBUNDLE";

/// Unpacks the bundle from standard input and installs it.
const UNPACK: &str = r#"directory=$(mktemp -d) && chmod 755 "$directory" &&
tar -xzf - -C "$directory" && bash "$directory/scripts/guest/install.sh" </dev/null
status=$?
rm -rf "$directory"
exit $status"#;

pub fn install(distro: &str) -> Result<ExitCode> {
    let bundle = bundle()?;
    // The running compositor keeps the old module in use.
    instance::stop()?;
    let mut command = Command::new("wsl.exe");
    command.args(["-d", distro, "-u", "root"]);
    let status = match bundle {
        Some(bundle) => {
            let mut child = command
                .args(["--exec", "bash", "-c", UNPACK])
                .stdin(Stdio::piped())
                .spawn()
                .context("cannot run wsl.exe")?;
            let written = child
                .stdin
                .take()
                .context("no stdin pipe")?
                .write_all(&bundle);
            let status = child.wait()?;
            // A script that failed early explains more than the broken pipe.
            if status.success() {
                written.context("cannot send the files to WSL")?;
            }
            status
        }
        None => {
            let source = Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .filter(|root| root.join("scripts/guest/install.sh").is_file())
                .context("this sameframe.exe carries no Linux files: download a release")?;
            command
                .arg("--cd")
                .arg(source)
                .args(["--exec", "bash", "scripts/guest/install.sh"])
                .status()
                .context("cannot run wsl.exe")?
        }
    };
    if !status.success() {
        bail!("the installation in {distro} failed; see the messages above");
    }
    println!("sameframe is installed in {distro}");
    Ok(ExitCode::SUCCESS)
}

fn bundle() -> Result<Option<Vec<u8>>> {
    let mut file = File::open(std::env::current_exe()?)?;
    let end = file.seek(SeekFrom::End(0))?;
    let Some(trailer_at) = end.checked_sub(16) else {
        return Ok(None);
    };
    let mut trailer = [0; 16];
    file.seek(SeekFrom::Start(trailer_at))?;
    file.read_exact(&mut trailer)?;
    let (length, mark) = trailer.split_at(8);
    if mark != MARK {
        return Ok(None);
    }
    let length = u64::from_le_bytes(length.try_into()?);
    let start = trailer_at
        .checked_sub(length)
        .context("the files inside sameframe.exe are damaged: download it again")?;
    let mut bundle = vec![0; usize::try_from(length)?];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut bundle)?;
    Ok(Some(bundle))
}
