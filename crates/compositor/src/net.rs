//! The vsock connection to the Windows host, and the event sources every mode shares.

use std::io::{Read, Write};
use std::os::fd::AsFd;

use anyhow::{Context, Result, anyhow, bail};
use sameframe_protocol::{Decoder, Screen, ToGuest, ToHost, VERSION, encode};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, LoopHandle, LoopSignal, Mode, PostAction};
use vsock::{VMADDR_CID_ANY, VMADDR_CID_HOST, VsockListener, VsockStream};

pub struct Link {
    stream: VsockStream,
    decoder: Decoder,
    chunk: Box<[u8; 64 * 1024]>,
    out: Vec<u8>,
}

/// What the host's `Hello` tells the compositor about the Windows session.
pub struct Hello {
    pub screen: Screen,
    pub xkb_layout: String,
    pub xkb_variant: String,
}

pub fn listen(port: u32) -> Result<VsockListener> {
    VsockListener::bind_with_cid_port(VMADDR_CID_ANY, port)
        .with_context(|| format!("cannot listen on vsock port {port}; already running?"))
}

/// Waits for the host that holds `token` and reads its `Hello`.
pub fn accept(listener: &VsockListener, token: &[u8; 32]) -> Result<(Link, Hello)> {
    let stream = loop {
        let (stream, address) = listener.accept().context("vsock accept failed")?;
        if address.cid() == VMADDR_CID_HOST {
            break stream;
        }
        tracing::warn!("rejected a connection from vsock CID {}", address.cid());
    };
    let mut link = Link {
        stream,
        decoder: Decoder::default(),
        chunk: Box::new([0; 64 * 1024]),
        out: Vec::new(),
    };
    let hello = loop {
        if let Some(message) = link.next()? {
            break message;
        }
        if !link.receive()? {
            bail!("the host closed the connection before saying hello");
        }
    };
    let ToGuest::Hello {
        version,
        token: offered,
        screen,
        xkb_layout,
        xkb_variant,
    } = hello
    else {
        bail!("expected Hello, got {hello:?}");
    };
    if offered != *token {
        bail!("the host sent the wrong token");
    }
    if version != VERSION {
        bail!("protocol version mismatch: host {version}, compositor {VERSION}; reinstall both");
    }
    Ok((
        link,
        Hello {
            screen,
            xkb_layout,
            xkb_variant,
        },
    ))
}

impl Link {
    pub fn send(&mut self, message: &ToHost) -> Result<()> {
        self.out.clear();
        encode(message, &mut self.out)?;
        self.stream
            .write_all(&self.out)
            .context("cannot send to the host")
    }

    /// Reads once. `false` means the host closed the connection.
    fn receive(&mut self) -> Result<bool> {
        let count = self
            .stream
            .read(&mut self.chunk[..])
            .context("cannot read from the host")?;
        self.decoder.push(&self.chunk[..count]);
        Ok(count != 0)
    }

    fn next(&mut self) -> Result<Option<ToGuest>> {
        Ok(self.decoder.next()?)
    }
}

/// An event loop state connected to the host.
pub trait Client: 'static {
    fn link(&mut self) -> &mut Link;
    fn message(&mut self, message: ToGuest) -> Result<()>;
    /// Reports an unrecoverable error; the loop stops.
    fn fail(&mut self, error: anyhow::Error);
}

/// Dispatches host messages, and stops the loop when the host or our parent goes away.
pub fn watch<D: Client>(
    handle: &LoopHandle<'static, D>,
    signal: LoopSignal,
    link: &Link,
) -> Result<()> {
    let socket = link.stream.try_clone().context("cannot clone the socket")?;
    let stop = signal.clone();
    handle
        .insert_source(
            Generic::new(socket, Interest::READ, Mode::Level),
            move |_, _, data: &mut D| {
                let result = (|| {
                    let open = data.link().receive()?;
                    while let Some(message) = data.link().next()? {
                        data.message(message)?;
                    }
                    anyhow::Ok(open)
                })();
                match result {
                    Ok(true) => return Ok(PostAction::Continue),
                    Ok(false) => tracing::info!("the host closed the connection"),
                    Err(error) => data.fail(error),
                }
                stop.stop();
                Ok(PostAction::Remove)
            },
        )
        .map_err(|error| anyhow!("cannot watch the socket: {error}"))?;

    // The host keeps our stdin open for as long as it runs.
    let stdin = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .context("cannot clone stdin")?;
    handle
        .insert_source(
            Generic::new(std::fs::File::from(stdin), Interest::READ, Mode::Level),
            move |_, file, _: &mut D| {
                let mut buffer = [0; 256];
                // SAFETY: reading does not move or close the registered file.
                let input = unsafe { file.get_mut() };
                if input.read(&mut buffer)? == 0 {
                    tracing::info!("the host process is gone");
                    signal.stop();
                    return Ok(PostAction::Remove);
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| anyhow!("cannot watch stdin: {error}"))?;
    Ok(())
}
