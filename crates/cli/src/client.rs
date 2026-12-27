//! A control plane connection to a local server: connect to its socket,
//! check who is on the other end, do the handshake, then make calls.
//!
//! Most verbs keep to one JSON text per line. Verbs that follow events
//! (`wait`, `events`, `run --wait`) ask for frames in the handshake, since
//! the server streams events only on a frames connection; their control
//! messages then travel in control frames (see `spec/data-plane.md`). The
//! CLI subscribes to no pane, so no other frame comes.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use baud_client_core::link::local::{self, ConnectError};
use baud_proto::frame::{self, Frame, ReadError};
use baud_proto::methods::{Framing, HelloResult, Method, Software};
use baud_proto::{ErrorCode, ErrorObject, Id, Message, Notification, Outcome, Request, Response};
use serde_json::Value;

use crate::failure::Failure;

/// The name the CLI gives in the handshake.
const CLIENT_NAME: &str = "baud";

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: i64,
    /// Whether messages go in control frames (after the handshake).
    frames: bool,
    /// Notifications that came while waiting for a response.
    notes: VecDeque<Notification>,
}

impl Client {
    /// Connects to the socket at `path` and does the handshake, asking for
    /// `framing`. Anything that goes wrong before the handshake succeeds
    /// counts as an unreachable server, except a server that answers
    /// `unsupported_version` (it shares no protocol version with this
    /// build).
    pub fn connect(path: &Path, framing: Framing) -> Result<(Self, HelloResult), Failure> {
        let (reader, hello) = connect(path, framing)?;
        let writer = reader
            .get_ref()
            .try_clone()
            .map_err(|e| Failure::Unreachable(format!("cannot use {}: {e}", path.display())))?;
        let client = Client {
            reader,
            writer,
            next_id: 1,
            // Both sides switch right after the handshake's response line.
            frames: framing == Framing::Frames,
            notes: VecDeque::new(),
        };
        Ok((client, hello))
    }

    /// The next notification from the server, waiting for one. Fails once
    /// the connection ends.
    pub fn notification(&mut self) -> Result<Notification, Failure> {
        if let Some(n) = self.notes.pop_front() {
            return Ok(n);
        }
        loop {
            match self.read_message()? {
                Message::Notification(n) => return Ok(n),
                // An error about nothing we sent (a null id): the server
                // gives up on the connection after one.
                Message::Response(Response {
                    id: None,
                    outcome: Outcome::Error(e),
                    ..
                }) => return Err(Failure::Rpc(e)),
                Message::Response(_) => {}
                Message::Request(r) => self.refuse(r)?,
            }
        }
    }

    /// Calls method `M` and returns its typed result.
    pub fn call<M: Method>(&mut self, params: &M::Params) -> Result<M::Result, Failure> {
        let params = serde_json::to_value(params).expect("params serialize to JSON");
        let response = self.request(M::NAME, Some(params))?;
        if let Outcome::Error(e) = response.outcome {
            return Err(Failure::Rpc(e));
        }
        // Only a result that doesn't fit `M::Result` fails here.
        response
            .into_result::<M>()
            .map_err(|e| Failure::Failed(e.message))
    }

    /// Calls any method by name and returns its result as JSON.
    pub fn call_raw(&mut self, method: &str, params: Option<Value>) -> Result<Value, Failure> {
        match self.request(method, params)?.outcome {
            Outcome::Result(v) => Ok(v),
            Outcome::Error(e) => Err(Failure::Rpc(e)),
        }
    }

    fn request(&mut self, method: &str, params: Option<Value>) -> Result<Response, Failure> {
        let id = Id::Number(self.next_id);
        self.next_id += 1;
        let request = Request {
            jsonrpc: Default::default(),
            id: id.clone(),
            method: method.to_owned(),
            params,
        };
        let text = serde_json::to_string(&request).expect("a request serializes to JSON");
        self.send_message(&text)?;
        loop {
            match self.read_message()? {
                Message::Response(r) if r.id.as_ref() == Some(&id) => return Ok(r),
                Message::Response(r) => {
                    // A null id: the server couldn't read our request.
                    if let (None, Outcome::Error(e)) = (&r.id, r.outcome) {
                        return Err(Failure::Rpc(e));
                    }
                    return Err(Failure::Failed(
                        "the server answered a request this client never sent".into(),
                    ));
                }
                // Events, for the verbs that follow them.
                Message::Notification(n) => self.notes.push_back(n),
                Message::Request(r) => self.refuse(r)?,
            }
        }
    }

    /// The CLI offers no methods; says so, as JSON-RPC asks.
    fn refuse(&mut self, r: Request) -> Result<(), Failure> {
        let e = ErrorObject::new(
            ErrorCode::MethodNotFound,
            format!("the baud CLI has no method {:?}", r.method),
        );
        let reply = serde_json::to_string(&Response::error(Some(r.id), e))
            .expect("a response serializes to JSON");
        self.send_message(&reply)
    }

    fn send_message(&mut self, text: &str) -> Result<(), Failure> {
        let buf = if self.frames {
            Frame::Control(text.to_owned())
                .to_bytes()
                .map_err(|e| Failure::Failed(format!("cannot send to the server: {e}")))?
        } else {
            let mut buf = Vec::with_capacity(text.len() + 1);
            buf.extend_from_slice(text.as_bytes());
            buf.push(b'\n');
            buf
        };
        self.writer
            .write_all(&buf)
            .map_err(|e| Failure::Failed(format!("cannot send to the server: {e}")))
    }

    fn read_message(&mut self) -> Result<Message, Failure> {
        if self.frames {
            return self.read_frame_message();
        }
        loop {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| Failure::Failed(format!("cannot read from the server: {e}")))?;
            if n == 0 {
                return Err(Failure::Failed(
                    "the server closed the connection without answering".into(),
                ));
            }
            if line.trim().is_empty() {
                continue;
            }
            return Message::parse(&line).map_err(|(_, e)| {
                Failure::Failed(format!("the server sent a bad message: {}", e.message))
            });
        }
    }

    /// The next control frame's message; other frames are skipped (the CLI
    /// subscribes to no pane, so none should come).
    fn read_frame_message(&mut self) -> Result<Message, Failure> {
        loop {
            match frame::read_frame(&mut self.reader) {
                Ok(Some(Frame::Control(text))) => {
                    return Message::parse(&text).map_err(|(_, e)| {
                        Failure::Failed(format!("the server sent a bad message: {}", e.message))
                    });
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err(Failure::Failed("the server closed the connection".into()));
                }
                Err(ReadError::Io(e)) => {
                    return Err(Failure::Failed(format!("cannot read from the server: {e}")));
                }
                Err(ReadError::Frame(e)) => {
                    return Err(Failure::Failed(format!("the server sent a bad frame: {e}")));
                }
            }
        }
    }
}

/// Connects to the server on the socket at `path` as this CLI, once it is
/// known to run as this user, and does the handshake.
pub(crate) fn connect(
    path: &Path,
    framing: Framing,
) -> Result<(BufReader<UnixStream>, HelloResult), Failure> {
    let me = Software {
        name: CLIENT_NAME.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    local::connect(path, me, framing, None).map_err(|e| match e {
        // The server is there and works, but can't be used by this build:
        // restarting it won't help, so this isn't "unreachable".
        ConnectError::Unsupported(e) => Failure::Rpc(e),
        // Anything else means no usable server.
        e => Failure::Unreachable(e.to_string()),
    })
}
