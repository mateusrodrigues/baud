//! Connections to a server, whatever carries them.
//!
//! A [`Link`] is one connection past its handshake and switched to frames.
//! A [`Dial`] makes them, and is where a transport plugs in:
//! [`local::LocalDialer`] is the local socket's. The rest of the core sees
//! only frames.

use std::io::{self, Read};

use baud_proto::frame::{self, Frame, ReadError};
use baud_proto::methods::HelloResult;

use crate::connection::DialError;

#[cfg(unix)]
pub mod local;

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
