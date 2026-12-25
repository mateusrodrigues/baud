//! A control plane connection to a local server: connect to its socket,
//! check who is on the other end, do the handshake, then make calls.
//!
//! Messages are one JSON text per line: the CLI doesn't ask for the data
//! plane's frames in the handshake (see `spec/protocol.md`).

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use baud_proto::methods::{Framing, Hello, HelloParams, HelloResult, Method, Software};
use baud_proto::version::SUPPORTED;
use baud_proto::{ErrorCode, ErrorObject, Id, Message, Outcome, Request, Response};
use serde_json::Value;

use crate::failure::Failure;

/// The name the CLI gives in the handshake.
pub const CLIENT_NAME: &str = "baud";

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: i64,
}

impl Client {
    /// Connects to the socket at `path` and does the handshake. Anything
    /// that goes wrong before the handshake succeeds counts as an
    /// unreachable server, except a server that answers `unsupported_version`
    /// (it shares no protocol version with this build).
    pub fn connect(path: &Path) -> Result<(Self, HelloResult), Failure> {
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
        };
        let params = HelloParams {
            protocol: SUPPORTED,
            client: Software {
                name: CLIENT_NAME.to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            // The CLI only makes control plane calls.
            framing: Framing::Lines,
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
        Ok((client, hello))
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
        let line = serde_json::to_string(&request).expect("a request serializes to JSON");
        self.send_line(&line)?;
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
                // Event pushes and the like: nothing here subscribes yet.
                Message::Notification(_) => {}
                // The CLI offers no methods; say so, as JSON-RPC asks.
                Message::Request(r) => {
                    let e = ErrorObject::new(
                        ErrorCode::MethodNotFound,
                        format!("the baud CLI has no method {:?}", r.method),
                    );
                    let reply = serde_json::to_string(&Response::error(Some(r.id), e))
                        .expect("a response serializes to JSON");
                    self.send_line(&reply)?;
                }
            }
        }
    }

    fn send_line(&mut self, line: &str) -> Result<(), Failure> {
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        self.writer
            .write_all(&buf)
            .map_err(|e| Failure::Failed(format!("cannot send to the server: {e}")))
    }

    fn read_message(&mut self) -> Result<Message, Failure> {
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
