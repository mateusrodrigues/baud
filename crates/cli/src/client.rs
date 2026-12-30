//! A control plane connection to a server: connect to its local socket and
//! check who is on the other end, or for one on another machine run `ssh
//! host baud proxy`, or use QUIC if this machine has paired with it; do the
//! handshake, then make calls.
//!
//! Most verbs keep to one JSON text per line. Verbs that follow events
//! (`wait`, `events`, `run --wait`) ask for frames in the handshake, since
//! the server streams events only on a frames connection; their control
//! messages then travel in control frames (see `spec/data-plane.md`). Over
//! QUIC every verb uses frames, which is how the CLI hears of a new host
//! key. The CLI subscribes to no pane, so no other frame comes.

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::net::Shutdown;
use std::path::PathBuf;
use std::sync::Arc;

use baud_client_core::link::quic::{self, QuicDialer};
use baud_client_core::link::ssh::{self, SshTarget};
use baud_client_core::link::{FrameSink, FrameSource, StreamSink, StreamSource, local};
use baud_client_core::servers::Servers;
use baud_proto::frame::{Frame, ReadError};
use baud_proto::methods::{Framing, HelloResult, Method, Software};
use baud_proto::{ErrorCode, ErrorObject, Id, Message, Notification, Outcome, Request, Response};
use serde_json::Value;

use crate::failure::Failure;

/// The name the CLI gives in the handshake.
const CLIENT_NAME: &str = "baud";

/// Where the server is.
pub enum Target {
    /// On this machine, at this socket.
    Local(PathBuf),
    /// On another machine, through ssh.
    Ssh(SshTarget),
    /// On another machine that this one has paired with, over QUIC: the
    /// name it is saved under.
    Paired(Servers, String),
}

/// What a connection carries after its handshake.
pub enum Wire {
    /// One JSON text a line, each way. The reader may hold some that came
    /// right behind the handshake's answer.
    Lines(Box<dyn BufRead + Send>, Box<dyn Write + Send>),
    Frames(Box<dyn FrameSource>, Box<dyn FrameSink>),
}

/// A connection past its handshake, whatever it runs on.
pub struct Opened {
    pub wire: Wire,
    /// Ends the connection from any thread: a read blocked on it fails.
    pub stop: Arc<dyn Fn() + Send + Sync>,
    pub hello: HelloResult,
}

pub struct Client {
    wire: Wire,
    /// Ends the connection when the client is dropped (ssh is waited for).
    _stop: Arc<dyn Fn() + Send + Sync>,
    next_id: i64,
    /// Notifications that came while waiting for a response.
    notes: VecDeque<Notification>,
}

impl Client {
    /// Connects to `target` and does the handshake, asking for `framing`.
    /// Anything that goes wrong before the handshake succeeds counts as an
    /// unreachable server, except a server that answers
    /// `unsupported_version` (it shares no protocol version with this
    /// build).
    pub fn connect(target: &Target, framing: Framing) -> Result<(Self, HelloResult), Failure> {
        let Opened { wire, stop, hello } = connect(target, framing)?;
        let client = Client {
            wire,
            _stop: stop,
            next_id: 1,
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
        match &mut self.wire {
            Wire::Lines(_, writer) => writer.write_all(format!("{text}\n").as_bytes()),
            Wire::Frames(_, sink) => sink.write(&[Frame::Control(text.to_owned())]),
        }
        .map_err(|e| Failure::Failed(format!("cannot send to the server: {e}")))
    }

    fn read_message(&mut self) -> Result<Message, Failure> {
        let bad = |(_, e): (Option<Id>, ErrorObject)| {
            Failure::Failed(format!("the server sent a bad message: {}", e.message))
        };
        match &mut self.wire {
            Wire::Lines(reader, _) => loop {
                let mut line = String::new();
                let n = reader
                    .read_line(&mut line)
                    .map_err(|e| Failure::Failed(format!("cannot read from the server: {e}")))?;
                if n == 0 {
                    return Err(Failure::Failed(
                        "the server closed the connection without answering".into(),
                    ));
                }
                if !line.trim().is_empty() {
                    return Message::parse(&line).map_err(bad);
                }
            },
            // Frames that aren't control frames are skipped: the CLI
            // subscribes to no pane, so none should come.
            Wire::Frames(source, _) => loop {
                match source.read() {
                    Ok(Some(Frame::Control(text))) => return Message::parse(&text).map_err(bad),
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
            },
        }
    }
}

/// Connects to the server at `target` as this CLI and does the handshake:
/// on the local socket once the server is known to run as this user,
/// through ssh, which may ask for a password on the terminal, or over QUIC,
/// which always carries frames.
pub(crate) fn connect(target: &Target, framing: Framing) -> Result<Opened, Failure> {
    let me = Software {
        name: CLIENT_NAME.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    match target {
        Target::Local(path) => {
            let (reader, hello) = local::connect(path, me, framing, None).map_err(|e| match e {
                // The server is there and works, but can't be used by this
                // build: restarting it won't help, so this isn't
                // "unreachable".
                local::ConnectError::Unsupported(e) => Failure::Rpc(e),
                // Anything else means no usable server.
                e => Failure::Unreachable(e.to_string()),
            })?;
            let clone = || {
                reader.get_ref().try_clone().map_err(|e| {
                    Failure::Unreachable(format!("cannot use {}: {e}", path.display()))
                })
            };
            let (writer, stop) = (clone()?, clone()?);
            Ok(Opened {
                wire: wire(framing, reader, writer),
                stop: Arc::new(move || {
                    let _ = stop.shutdown(Shutdown::Both);
                }),
                hello,
            })
        }
        Target::Ssh(target) => {
            let opened = ssh::connect(target, me, framing, None).map_err(|e| match e {
                ssh::ConnectError::Unsupported(e) => Failure::Rpc(e),
                ssh::ConnectError::Target(e) => Failure::Usage(e.to_string()),
                e => Failure::Unreachable(e.to_string()),
            })?;
            let process = opened.process;
            Ok(Opened {
                wire: wire(framing, opened.reader, opened.writer),
                stop: Arc::new(move || process.stop()),
                hello: opened.hello,
            })
        }
        Target::Paired(servers, name) => {
            let link = QuicDialer::new(servers.clone(), name, me)
                .connect()
                .map_err(|e| match e {
                    quic::ConnectError::Unsupported(e) => Failure::Rpc(e),
                    e => Failure::Unreachable(e.to_string()),
                })?;
            Ok(Opened {
                wire: Wire::Frames(link.source, link.sink),
                stop: Arc::from(link.stop),
                hello: link.hello,
            })
        }
    }
}

/// The two ends of a byte stream, on which both sides use `framing` right
/// after the handshake's response line.
fn wire(
    framing: Framing,
    reader: impl BufRead + Send + 'static,
    writer: impl Write + Send + 'static,
) -> Wire {
    match framing {
        Framing::Lines => Wire::Lines(Box::new(reader), Box::new(writer)),
        Framing::Frames => {
            Wire::Frames(Box::new(StreamSource(reader)), Box::new(StreamSink(writer)))
        }
    }
}
