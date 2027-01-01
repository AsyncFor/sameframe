//! The WSL side: the VM's identity, commands run inside it, and the session with
//! the compositor over a Hyper-V socket.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::windows::io::FromRawSocket;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use sameframe_protocol::{Decoder, PORT, Screen, ToGuest, ToHost, VERSION, encode};
use windows::Win32::Networking::WinSock::{
    SOCK_STREAM, SOCKADDR, WSADATA, WSAGetLastError, WSAStartup, closesocket, connect, socket,
};
use windows::core::GUID;

use crate::events::{Event, Events};

/// `wsl.exe -d <distro> --exec ...`
pub fn wsl(distro: &str) -> Command {
    let mut command = Command::new("wsl.exe");
    command.args(["-d", distro, "--exec"]);
    command
}

/// Runs a command in the guest and returns its standard output.
pub fn output(mut command: Command) -> Result<String> {
    let output = command
        .stderr(Stdio::inherit())
        .output()
        .context("cannot run wsl.exe")?;
    if !output.status.success() {
        bail!("guest command {command:?} failed: {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The running VM's GUID, which changes with each `wsl --shutdown`. Starts the VM.
pub fn vm_id(distro: &str) -> Result<GUID> {
    let mut command = wsl(distro);
    command.args(["wslinfo", "--vm-id", "-n"]);
    let text = output(command)?;
    let text = text.trim();
    GUID::try_from(text).with_context(|| format!("wslinfo printed no VM ID: {text:?}"))
}

/// What the host tells the compositor about the Windows session.
pub struct Session<'a> {
    pub distro: &'a str,
    pub screen: Screen,
    pub xkb_layout: String,
    pub xkb_variant: String,
    /// A `doctor` stage the compositor runs instead of serving Wayland clients.
    pub doctor: Option<&'a str>,
}

/// The running compositor. Dropping it ends it.
pub struct Guest {
    child: Child,
    stdin: Option<ChildStdin>,
    socket: Arc<TcpStream>,
    outbox: Option<Sender<ToGuest>>,
}

impl Guest {
    /// Starts the compositor and shakes hands. Returns it with its renderer string;
    /// everything it sends after that arrives on `events`.
    pub fn start(session: Session, vm: GUID, events: Events) -> Result<(Self, String)> {
        let mut command = wsl(session.distro);
        command.args(["/opt/sameframe/bin/compositor-launch", "--port"]);
        command.arg(PORT.to_string());
        if let Some(stage) = session.doctor {
            command.args(["--doctor", stage]);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("cannot run wsl.exe")?;
        let mut token = [0; 32];
        getrandom::fill(&mut token).map_err(|error| anyhow!("no random token: {error}"))?;
        let mut stdin = child.stdin.take().context("no stdin pipe")?;
        let mut line: String = token.iter().map(|byte| format!("{byte:02x}")).collect();
        line.push('\n');
        // A compositor that already exited is reported below.
        let _ = stdin.write_all(line.as_bytes());

        let mut stdout = BufReader::new(child.stdout.take().context("no stdout pipe")?);
        line.clear();
        stdout.read_line(&mut line)?;
        if line.trim() != "ready" {
            let status = child.wait()?;
            bail!("the compositor did not start ({status}); see its message above");
        }
        // Keep the pipe drained, or a chatty library in the guest would block.
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut stdout, &mut std::io::stderr());
        });

        let socket = Arc::new(connect_vsock(vm, PORT)?);
        let mut guest = Self {
            child,
            stdin: Some(stdin),
            socket: socket.clone(),
            outbox: None,
        };

        let mut out = Vec::new();
        encode(
            &ToGuest::Hello {
                version: VERSION,
                token,
                screen: session.screen,
                xkb_layout: session.xkb_layout,
                xkb_variant: session.xkb_variant,
            },
            &mut out,
        )?;
        (&*socket).write_all(&out)?;

        let mut decoder = Decoder::default();
        let mut chunk = vec![0; 64 * 1024];
        let hello = loop {
            if let Some(message) = decoder.next::<ToHost>()? {
                break message;
            }
            let count = (&*socket).read(&mut chunk)?;
            if count == 0 {
                bail!("the compositor closed the connection");
            }
            decoder.push(&chunk[..count]);
        };
        let ToHost::HelloAck { version, renderer } = hello else {
            bail!("expected HelloAck, got {hello:?}");
        };
        if version != VERSION {
            bail!(
                "protocol version mismatch: compositor {version}, host {VERSION}; run `sameframe install`"
            );
        }

        let reader = socket.clone();
        std::thread::Builder::new()
            .name("reader".into())
            .spawn(move || {
                let result = read_messages(&reader, decoder, chunk, &events);
                events.post(Event::Disconnected(result.err()));
            })?;

        let (outbox, queue) = channel::<ToGuest>();
        std::thread::Builder::new()
            .name("writer".into())
            .spawn(move || {
                let mut out = Vec::new();
                while let Ok(first) = queue.recv() {
                    out.clear();
                    // One write for everything waiting: a fast mouse sends
                    // thousands of messages a second.
                    for message in std::iter::once(first).chain(queue.try_iter()) {
                        if let Err(error) = encode(&message, &mut out) {
                            eprintln!("sameframe: cannot encode {message:?}: {error}");
                        }
                    }
                    // A failed write shows up at the reader as a closed connection.
                    if (&*socket).write_all(&out).is_err() {
                        break;
                    }
                }
            })?;
        guest.outbox = Some(outbox);
        Ok((guest, renderer))
    }

    pub fn send(&self, message: ToGuest) {
        if let Some(outbox) = &self.outbox {
            // The writer only ends when the connection is lost.
            let _ = outbox.send(message);
        }
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.outbox = None;
        // The compositor exits when its stdin or the socket closes.
        self.stdin = None;
        let _ = self.socket.shutdown(Shutdown::Both);
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Ok(None) = self.child.try_wait() {
            if Instant::now() > deadline {
                let _ = self.child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn read_messages(
    socket: &TcpStream,
    mut decoder: Decoder,
    mut chunk: Vec<u8>,
    events: &Events,
) -> Result<()> {
    let mut socket = socket;
    loop {
        while let Some(message) = decoder.next::<ToHost>()? {
            events.post(Event::Message(message));
        }
        let count = socket.read(&mut chunk)?;
        if count == 0 {
            return Ok(());
        }
        decoder.push(&chunk[..count]);
    }
}

/// `SOCKADDR_HV` of `hvsocket.h`.
#[repr(C)]
struct SockaddrHv {
    family: u16,
    reserved: u16,
    vm: GUID,
    service: GUID,
}

const AF_HYPERV: u16 = 34;
const HV_PROTOCOL_RAW: i32 = 1;

/// Connects to a vsock port the guest listens on. Needs no elevation or registry key.
fn connect_vsock(vm: GUID, port: u32) -> Result<TcpStream> {
    let address = SockaddrHv {
        family: AF_HYPERV,
        reserved: 0,
        vm,
        // HV_GUID_VSOCK_TEMPLATE with the port as its first field.
        service: GUID::from_values(
            port,
            0xfacb,
            0x11e6,
            [0xbd, 0x58, 0x64, 0x00, 0x6a, 0x79, 0x86, 0xd3],
        ),
    };
    // SAFETY: WinSock calls with a valid address; the socket is either handed to
    // TcpStream, which closes it, or closed here.
    unsafe {
        let mut data = WSADATA::default();
        let status = WSAStartup(0x0202, &mut data);
        if status != 0 {
            bail!("WSAStartup failed: {status}");
        }
        let raw = socket(AF_HYPERV.into(), SOCK_STREAM, HV_PROTOCOL_RAW)
            .context("cannot create a Hyper-V socket")?;
        if connect(
            raw,
            std::ptr::from_ref(&address).cast::<SOCKADDR>(),
            size_of::<SockaddrHv>() as i32,
        ) != 0
        {
            let error = WSAGetLastError();
            closesocket(raw);
            bail!("cannot connect to the compositor: {error:?}");
        }
        // Read, write and shutdown are plain recv, send and shutdown calls.
        Ok(TcpStream::from_raw_socket(raw.0 as u64))
    }
}
