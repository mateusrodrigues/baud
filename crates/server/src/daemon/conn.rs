//! One client connection: the control plane over the local socket.
//!
//! Framing is one JSON message per line (provisional; see
//! `spec/protocol.md`). The connection thread answers `server.hello`,
//! `api.list` and `api.describe` itself and sends every other call to the
//! main loop.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Sender};

use baud_proto::methods::{self, ApiDescribe, ApiList, Hello, Method, session as proto};
use baud_proto::version::SUPPORTED;
use baud_proto::{ErrorCode, ErrorObject, Message, Request, Response};

use super::SERVER_NAME;
use super::core::{Call, CallResult, Msg};
use crate::model::{ClientId, Label};

/// The longest line a client may send, newline excluded.
pub(super) const MAX_LINE: usize = 1 << 20;

/// Serves the connection until the client closes it, sends something the
/// server can't recover from, or the server shuts it down.
pub(super) fn serve(stream: UnixStream, tx: &Sender<Msg>) {
    let mut conn = Conn {
        tx,
        client: None,
        writer: &stream,
    };
    let mut reader = BufReader::new(&stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line);
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        } else if line.len() > MAX_LINE {
            let e = ErrorObject::new(
                ErrorCode::ParseError,
                format!("message longer than {MAX_LINE} bytes"),
            );
            let _ = conn.send(&Response::error(None, e));
            break;
        }
        // else: the last line, cut short by EOF; handle what came.
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let step = match std::str::from_utf8(&line) {
            Ok(text) => conn.message(text),
            Err(e) => {
                let e = ErrorObject::new(ErrorCode::ParseError, format!("not UTF-8: {e}"));
                conn.reply(Response::error(None, e))
            }
        };
        match step {
            Step::Continue => {}
            Step::Close => break,
        }
    }
    if let Some(client) = conn.client {
        let _ = tx.send(Msg::Disconnect(client));
    }
}

enum Step {
    Continue,
    Close,
}

struct Conn<'a> {
    tx: &'a Sender<Msg>,
    /// Set once the handshake succeeds.
    client: Option<ClientId>,
    writer: &'a UnixStream,
}

impl Conn<'_> {
    fn message(&mut self, text: &str) -> Step {
        let request = match Message::parse(text) {
            Ok(Message::Request(r)) => r,
            // Nothing to answer: the server sends no requests, and
            // notifications get no response (before the handshake they are
            // ignored, as the spec says; after it no method takes one yet).
            Ok(Message::Notification(_) | Message::Response(_)) => return Step::Continue,
            Err((id, error)) => return self.reply(Response::error(id, error)),
        };
        let id = request.id.clone();
        let (outcome, step) = self.request(&request);
        let response = match outcome {
            Ok(result) => Response::ok(id, result),
            Err(e) => Response::error(Some(id), e),
        };
        match (self.reply(response), step) {
            (Step::Continue, step) => step,
            (Step::Close, _) => Step::Close,
        }
    }

    fn request(&mut self, req: &Request) -> (CallResult, Step) {
        if req.method == Hello::NAME {
            return self.hello(req);
        }
        if self.client.is_none() {
            let e = ErrorObject::new(
                ErrorCode::HandshakeRequired,
                format!("call {} first", Hello::NAME),
            );
            return (Err(e), Step::Continue);
        }
        (self.dispatch(req), Step::Continue)
    }

    fn hello(&mut self, req: &Request) -> (CallResult, Step) {
        if self.client.is_some() {
            let e = ErrorObject::new(
                ErrorCode::InvalidRequest,
                format!("{} was already called on this connection", Hello::NAME),
            );
            return (Err(e), Step::Continue);
        }
        let params = match req.params::<Hello>() {
            Ok(p) => p,
            Err(e) => return (Err(e), Step::Continue),
        };
        let Some(protocol) = SUPPORTED.negotiate(params.protocol) else {
            let data = methods::UnsupportedVersionData {
                supported: SUPPORTED,
            };
            let e = ErrorObject::from_code(ErrorCode::UnsupportedVersion)
                .with_data(serde_json::to_value(data).expect("serializes"));
            return (Err(e), Step::Close);
        };
        let (reply, answer) = mpsc::sync_channel(1);
        let label = Label::new(params.client.name).ok();
        if self.tx.send(Msg::Connect { label, reply }).is_err() {
            return (Err(shutting_down()), Step::Close);
        }
        let Ok(client) = answer.recv() else {
            return (Err(shutting_down()), Step::Close);
        };
        self.client = Some(client);
        let result = methods::HelloResult {
            protocol,
            server: methods::Software {
                name: SERVER_NAME.into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
        };
        (
            Ok(serde_json::to_value(result).expect("serializes")),
            Step::Continue,
        )
    }

    fn dispatch(&mut self, req: &Request) -> CallResult {
        match req.method.as_str() {
            ApiList::NAME => {
                req.params::<ApiList>()?;
                let methods = methods::all().iter().map(|m| m.summary()).collect();
                to_value(methods::ApiListResult { methods })
            }
            ApiDescribe::NAME => {
                let p = req.params::<ApiDescribe>()?;
                let m = methods::find(&p.method).ok_or_else(|| {
                    ErrorObject::new(
                        ErrorCode::InvalidParams,
                        format!("no method named {:?}", p.method),
                    )
                })?;
                to_value(m.describe())
            }
            proto::SessionCreate::NAME => {
                self.call(Call::SessionCreate(req.params::<proto::SessionCreate>()?))
            }
            proto::SessionList::NAME => {
                req.params::<proto::SessionList>()?;
                self.call(Call::SessionList)
            }
            proto::SessionClose::NAME => {
                self.call(Call::SessionClose(req.params::<proto::SessionClose>()?))
            }
            proto::NewWindow::NAME => self.call(Call::NewWindow(req.params::<proto::NewWindow>()?)),
            proto::NewSplit::NAME => self.call(Call::NewSplit(req.params::<proto::NewSplit>()?)),
            proto::ResizeBlock::NAME => {
                self.call(Call::ResizeBlock(req.params::<proto::ResizeBlock>()?))
            }
            proto::CloseBlock::NAME => {
                self.call(Call::CloseBlock(req.params::<proto::CloseBlock>()?))
            }
            other => Err(ErrorObject::new(
                ErrorCode::MethodNotFound,
                format!("no method named {other:?}"),
            )),
        }
    }

    /// Hands a call to the main loop and waits for its answer.
    fn call(&self, call: Call) -> CallResult {
        let (reply, answer) = mpsc::sync_channel(1);
        self.tx
            .send(Msg::Call { call, reply })
            .map_err(|_| shutting_down())?;
        answer.recv().map_err(|_| shutting_down())?
    }

    fn reply(&mut self, response: Response) -> Step {
        match self.send(&response) {
            Ok(()) => Step::Continue,
            Err(_) => Step::Close,
        }
    }

    fn send(&mut self, response: &Response) -> io::Result<()> {
        let mut line = serde_json::to_vec(response).map_err(io::Error::other)?;
        line.push(b'\n');
        self.writer.write_all(&line)
    }
}

fn to_value<T: serde::Serialize>(value: T) -> CallResult {
    serde_json::to_value(value)
        .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))
}

fn shutting_down() -> ErrorObject {
    ErrorObject::new(ErrorCode::InternalError, "the server is shutting down")
}
