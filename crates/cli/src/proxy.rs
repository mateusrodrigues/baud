//! `baud proxy`: the far end of `--host`.
//!
//! A client on another machine runs `ssh host baud proxy`, and this passes
//! the bytes between ssh's stdin and stdout and the server's local socket,
//! both ways, without reading them: the client does the handshake with the
//! server itself. ssh authenticated the person; the server then sees a
//! local client of the user ssh logged in as, and applies the local
//! socket's rules (spec/protocol.md, "SSH bridge").
//!
//! It ends when the server closes the connection, or once the client's
//! side has closed and the server has answered what came before.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::thread;

use baud_client_core::link::local;

use crate::failure::Failure;

/// Bytes moved per read.
const CHUNK: usize = 64 * 1024;

/// Connects to the socket at `path`, once its server is known to run as
/// this user, and passes bytes through until either side is done.
pub fn run(path: &Path) -> Result<(), Failure> {
    let socket = local::open(path).map_err(|e| Failure::Unreachable(e.to_string()))?;
    let failed = |e: io::Error| Failure::Failed(format!("cannot use {}: {e}", path.display()));
    let up = socket.try_clone().map_err(failed)?;
    // The client's bytes to the server. When the client is done, the
    // server is told so, and closes once it has answered.
    thread::spawn(move || {
        let _ = pass(io::stdin().lock(), &up);
        let _ = up.shutdown(Shutdown::Write);
    });
    // The server's bytes to the client, until it closes. A client that
    // has gone (ssh closed our stdout) ends it too.
    let down = pass(&socket, io::stdout().lock());
    let _ = socket.shutdown(Shutdown::Both);
    match down {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(Failure::Failed(format!("the connection broke: {e}"))),
    }
}

/// Copies `from` to `to` until `from` ends, flushing every chunk at once:
/// a keystroke or a frame must not wait for a buffer to fill.
fn pass(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..n])?;
        to.flush()?;
    }
}
