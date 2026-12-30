//! Connections to a server, whatever carries them.
//!
//! A [`Link`] is one connection past its handshake and switched to frames.
//! A [`Dial`] makes them, and is where a transport plugs in:
//! [`local::LocalDialer`] is the local socket's, [`ssh::SshDialer`] runs
//! `ssh host baud proxy` and talks through its stdio, and
//! [`quic::QuicDialer`] reaches a server this device has paired with over
//! the network. The rest of the core sees only frames.

use std::io::{self, BufRead, Read, Write};

use baud_proto::frame::{self, Frame, ReadError};
use baud_proto::methods::{Framing, Hello, HelloParams, HelloResult, Software};
use baud_proto::version::SUPPORTED;
use baud_proto::{ErrorCode, ErrorObject, Message, Outcome, Request, Response};

use crate::connection::DialError;

#[cfg(unix)]
pub mod local;
#[cfg(unix)]
pub mod quic;
pub mod ssh;

/// Connects to one server, again and again.
pub trait Dial: Send + Sync {
    /// Connects and does the handshake, asking for frames. Blocks, on a
    /// thread of its own, and must give up by itself in the end.
    fn dial(&self) -> Result<Link, DialError>;
}

/// One connection.
pub struct Link {
    pub hello: HelloResult,
    pub source: Box<dyn FrameSource>,
    pub sink: Box<dyn FrameSink>,
    /// Ends the connection, from any thread: a read or write blocked on it
    /// fails.
    pub stop: Box<dyn Fn() + Send + Sync>,
}

/// The server's frames.
///
/// A pane's frames come in order, and never before the control frame that
/// answers its `block.subscribe`. A transport that gives panes streams of
/// their own holds a pane's frames back until then.
pub trait FrameSource: Send {
    /// The next frame, waiting for it. `Ok(None)` once the server has
    /// closed the connection cleanly.
    fn read(&mut self) -> Result<Option<Frame>, ReadError>;
}

/// Sends the client's frames.
pub trait FrameSink: Send {
    /// Sends `frames` in order, waiting until the transport took them.
    fn write(&mut self, frames: &[Frame]) -> io::Result<()>;

    /// Nothing more will be written: waits until the server has what was,
    /// if closing the connection right away could lose it. It may take as
    /// long as the network does, unless the connection is stopped.
    fn finish(&mut self) {}
}

/// Frames on one ordered byte stream.
pub struct StreamSource<R>(pub R);

impl<R: Read + Send> FrameSource for StreamSource<R> {
    fn read(&mut self) -> Result<Option<Frame>, ReadError> {
        frame::read_frame(&mut self.0)
    }
}

/// Frames on one ordered byte stream.
pub struct StreamSink<W>(pub W);

impl<W: io::Write + Send> FrameSink for StreamSink<W> {
    fn write(&mut self, frames: &[Frame]) -> io::Result<()> {
        let mut bytes = Vec::new();
        for frame in frames {
            frame
                .encode(&mut bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        }
        self.0.write_all(&bytes)?;
        self.0.flush()
    }
}

/// The longest handshake answer read: as long as a control message may be.
const MAX_HELLO: u64 = 1 << 20;

/// Why a handshake failed.
#[derive(Debug)]
pub(crate) enum HelloError {
    /// The server shares no protocol version with this build.
    Unsupported(ErrorObject),
    /// What answered doesn't speak the protocol: it sent something that
    /// isn't a JSON-RPC message.
    NotBaud(String),
    /// The connection broke, or the server refused the handshake.
    Failed(String),
}

impl std::fmt::Display for HelloError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(e) => write!(f, "{} ({})", e.message, e.code.name()),
            Self::NotBaud(e) | Self::Failed(e) => f.write_str(e),
        }
    }
}

/// The handshake's request, as the line that starts a connection.
fn hello_line(client: Software, framing: Framing) -> String {
    let request = Request::call::<Hello>(
        0,
        &HelloParams {
            protocol: SUPPORTED,
            client,
            framing,
        },
    );
    let mut line = serde_json::to_string(&request).expect("a request serializes to JSON");
    line.push('\n');
    line
}

/// Reads the line the server answered the handshake with.
fn hello_answer(answer: &[u8]) -> Result<HelloResult, HelloError> {
    if answer.last() != Some(&b'\n') {
        return Err(HelloError::Failed(
            "the server closed the connection without answering".into(),
        ));
    }
    let Ok(answer) = std::str::from_utf8(answer) else {
        return Err(HelloError::NotBaud("a bad message: not UTF-8".into()));
    };
    let response = match Message::parse(answer) {
        Ok(Message::Response(r)) => r,
        Ok(_) => return Err(HelloError::NotBaud("the answer isn't a response".into())),
        Err((_, e)) => return Err(HelloError::NotBaud(format!("a bad message: {}", e.message))),
    };
    match response {
        Response {
            outcome: Outcome::Error(e),
            ..
        } if e.code == ErrorCode::UnsupportedVersion => Err(HelloError::Unsupported(e)),
        r => r
            .into_result::<Hello>()
            .map_err(|e| HelloError::Failed(format!("{} ({})", e.message, e.code.name()))),
    }
}

/// Does the handshake as `client`, asking for `framing`: a line each way,
/// whatever comes after it. Both sides use `framing` from the next byte on,
/// and `reader` may already hold some of it.
pub(crate) fn hello(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    client: Software,
    framing: Framing,
) -> Result<HelloResult, HelloError> {
    let failed = |e: io::Error| HelloError::Failed(e.to_string());
    writer
        .write_all(hello_line(client, framing).as_bytes())
        .map_err(failed)?;
    writer.flush().map_err(failed)?;
    let mut answer = Vec::new();
    reader
        .take(MAX_HELLO)
        .read_until(b'\n', &mut answer)
        .map_err(failed)?;
    hello_answer(&answer)
}
