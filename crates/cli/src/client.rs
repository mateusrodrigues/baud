//! A control plane connection to a local server: connect to its socket,
//! check who is on the other end, do the handshake, then make calls.
//!
//! Most verbs keep to one JSON text per line. Verbs that follow events
//! (`wait`, `events`, `run --wait`) ask for frames in the handshake, since
//! the server streams events only on a frames connection; their control
//! messages then travel in control frames (see `spec/data-plane.md`). The
//! CLI subscribes to no pane, so no other frame comes.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use baud_proto::frame::{self, Frame, ReadError};
use baud_proto::methods::{Framing, Hello, HelloParams, HelloResult, Method, Software};
use baud_proto::version::SUPPORTED;
use baud_proto::{ErrorCode, ErrorObject, Id, Message, Notification, Outcome, Request, Response};
use serde_json::Value;

use crate::failure::Failure;

/// The name the CLI gives in the handshake.
pub const CLIENT_NAME: &str = "baud";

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
        let unreachable = |e: io::Error| {
            Failure::Unreachable(match e.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => format!(
                    "no server is listening on {} (is baud-server running?)",
                    path.display()
                ),
                _ => format!("cannot connect to {}: {e}", path.display()),
            })
        };
        let stream = UnixStream::connect(path).map_err(unreachable)?;
        check_peer(&stream, path)?;
        let mut client = Client {
            reader: BufReader::new(stream.try_clone().map_err(unreachable)?),
            writer: stream,
            next_id: 1,
            frames: false,
            notes: VecDeque::new(),
        };
        let params = HelloParams {
            protocol: SUPPORTED,
            client: Software {
                name: CLIENT_NAME.to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            framing,
        };
        let hello = match client.call::<Hello>(&params) {
            Ok(r) => r,
            // The server is there and works, but can't be used by this
            // build: restarting it won't help, so this isn't "unreachable".
            Err(
                e @ Failure::Rpc(ErrorObject {
                    code: ErrorCode::UnsupportedVersion,
                    ..
                }),
            ) => return Err(e),
            // Anything else (a broken connection, a server shutting down
            // and answering internal_error, a peer that doesn't speak the
            // handshake) means no usable server.
            Err(e) => {
                return Err(Failure::Unreachable(format!(
                    "{}: handshake failed: {e}",
                    path.display()
                )));
            }
        };
        // Both sides switch right after the handshake's response line.
        client.frames = framing == Framing::Frames;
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

/// Refuses a server that runs as another user: whoever owns the socket
/// would see every call, commands and all. The server makes the same check
/// on its side.
pub(crate) fn check_peer(stream: &UnixStream, path: &Path) -> Result<(), Failure> {
    let uid = rustix::process::geteuid().as_raw();
    let peer = peer_uid(stream).map_err(|e| {
        Failure::Unreachable(format!(
            "cannot tell who runs the server on {}: {e}",
            path.display()
        ))
    })?;
    if peer != uid {
        return Err(Failure::Unreachable(format!(
            "the server on {} runs as uid {peer}, not as this user (uid {uid}); not talking to it",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    Ok(rustix::net::sockopt::socket_peercred(stream)?.uid.as_raw())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: the descriptor is valid while `stream` is borrowed, and
    // `uid`/`gid` are valid out-pointers.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}
