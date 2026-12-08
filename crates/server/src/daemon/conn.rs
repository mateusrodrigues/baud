//! One client connection on the local socket: the control plane, and the
//! data plane once the client asks for frames.
//!
//! Every connection starts with one JSON message per line (see
//! `spec/protocol.md`). If the client's `server.hello` asks for frames, the
//! connection switches to data plane frames in both directions right after
//! the handshake's response line (`spec/data-plane.md`): the connection
//! thread reads frames, and a writer thread sends what the connection's
//! [`Outbox`] holds (control replies, then pane output).
//!
//! The connection thread answers `server.hello`, `api.list` and
//! `api.describe` itself, handles subscriptions, input and acks with the
//! help of the main loop, and sends every other call to the main loop.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use baud_proto::frame::{self, Frame, PaneHandle, ReadError};
use baud_proto::methods::{
    self, ApiDescribe, ApiList, Framing, Hello, Method, block as proto_block, session as proto,
};
use baud_proto::version::SUPPORTED;
use baud_proto::{ErrorCode, ErrorObject, Message, Request, Response};

use super::core::{Call, CallResult, Msg, Subscribed};
use super::data::{Outbox, Tap};
use super::{SERVER_NAME, log};
use crate::model::{BlockId, ClientId, Label};
use crate::pane::PaneInput;

/// The longest line a client may send, newline excluded.
pub(super) const MAX_LINE: usize = 1 << 20;

/// How long the writer may take to send a protocol error before the
/// connection closes anyway.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Serves the connection until the client closes it, sends something the
/// server can't recover from, or the server shuts it down.
pub(super) fn serve(stream: UnixStream, tx: &Sender<Msg>) {
    let mut conn = Conn {
        tx,
        client: None,
        out: Out::Lines(&stream),
        subs: HashMap::new(),
        next_handle: 1,
        start_after_reply: None,
    };
    let mut reader = BufReader::new(&stream);
    if let Step::Frames = serve_lines(&mut conn, &mut reader) {
        serve_frames(&mut conn, &mut reader, &stream);
    }
    if let Some(client) = conn.client {
        let _ = tx.send(Msg::Disconnect(client));
    }
}

/// Reads lines until the connection ends or switches to frames.
fn serve_lines(conn: &mut Conn<'_>, reader: &mut BufReader<&UnixStream>) -> Step {
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line);
        match read {
            Ok(0) | Err(_) => return Step::Close,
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
            return Step::Close;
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
            Step::Close | Step::Frames => return step,
        }
    }
}

/// Serves the rest of the connection with frames. The reader keeps
/// whatever it buffered past the handshake's line: those bytes are frames.
fn serve_frames(conn: &mut Conn<'_>, reader: &mut BufReader<&UnixStream>, stream: &UnixStream) {
    let outbox = Outbox::new();
    conn.out = Out::Frames(Arc::clone(&outbox));
    thread::scope(|scope| {
        /// Stops the writer if the reader panics, so the scope doesn't wait
        /// on it forever. Otherwise the reader stops it below.
        struct CloseOnPanic<'a>(&'a Outbox);
        impl Drop for CloseOnPanic<'_> {
            fn drop(&mut self) {
                if thread::panicking() {
                    self.0.close();
                }
            }
        }
        let _guard = CloseOnPanic(&outbox);
        let writer = thread::Builder::new()
            .name("baud-conn-out".into())
            .spawn_scoped(scope, || write_frames(&outbox, stream));
        if let Err(e) = writer {
            log(format_args!("cannot start a connection's writer: {e}"));
            return;
        }
        let clean = loop {
            match frame::read_frame(reader) {
                Ok(Some(f)) => match conn.frame(f) {
                    Step::Continue | Step::Frames => {}
                    Step::Close => break false,
                },
                Ok(None) | Err(ReadError::Io(_)) => break true,
                Err(ReadError::Frame(e)) => {
                    conn.protocol_error(ErrorCode::ParseError, e.to_string());
                    break false;
                }
            }
        };
        conn.unsubscribe_all(&outbox);
        if clean {
            outbox.close();
        } else {
            // Let the error response out before the connection closes, but
            // don't wait long on a client that doesn't read.
            let _ = stream.set_write_timeout(Some(DRAIN_TIMEOUT));
            outbox.drain();
        }
    });
}

/// The writer thread: sends frames until the outbox closes or the socket
/// fails.
fn write_frames(outbox: &Outbox, mut stream: &UnixStream) {
    while let Some(frame) = outbox.next() {
        if stream.write_all(&frame).is_err() {
            outbox.close();
            return;
        }
    }
}

enum Step {
    Continue,
    Close,
    /// The handshake asked for frames: switch after its response.
    Frames,
}

/// Where replies go.
enum Out<'a> {
    Lines(&'a UnixStream),
    Frames(Arc<Outbox>),
}

/// A block this connection streams, under its pane handle.
struct Sub {
    block: BlockId,
    tap: Arc<Tap>,
    input: PaneInput,
    /// The input offset the next input frame must start at.
    input_offset: u64,
}

struct Conn<'a> {
    tx: &'a Sender<Msg>,
    /// Set once the handshake succeeds.
    client: Option<ClientId>,
    out: Out<'a>,
    /// Subscriptions by handle, until `block.unsubscribe`. A handle whose
    /// block closed stays here, its input failing quietly.
    subs: HashMap<PaneHandle, Sub>,
    /// The next handle to give out. Handles below it were given out (some
    /// may be retired); handles from it on never were.
    next_handle: u32,
    /// A pane whose output may flow once the reply being handled is queued.
    start_after_reply: Option<PaneHandle>,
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
        let sent = self.reply(response);
        if let (Some(pane), Out::Frames(outbox)) = (self.start_after_reply.take(), &self.out) {
            outbox.start_pane(pane);
        }
        match (sent, step) {
            (Step::Continue, step) => step,
            (step, _) => step,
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
        let step = match params.framing {
            Framing::Lines => Step::Continue,
            Framing::Frames => Step::Frames,
        };
        (Ok(serde_json::to_value(result).expect("serializes")), step)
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
            proto_block::Subscribe::NAME => self.subscribe(req.params::<proto_block::Subscribe>()?),
            proto_block::Unsubscribe::NAME => {
                self.unsubscribe(req.params::<proto_block::Unsubscribe>()?)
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

    // ---- The data plane ----

    fn outbox(&self, method: &str) -> Result<Arc<Outbox>, ErrorObject> {
        match &self.out {
            Out::Frames(outbox) => Ok(Arc::clone(outbox)),
            Out::Lines(_) => Err(ErrorObject::new(
                ErrorCode::MethodNotFound,
                format!("{method} needs a connection that asked for frames in the handshake"),
            )),
        }
    }

    fn subscribe(&mut self, p: proto_block::SubscribeParams) -> CallResult {
        let outbox = self.outbox(proto_block::Subscribe::NAME)?;
        let pane = PaneHandle::new(self.next_handle).ok_or_else(|| {
            ErrorObject::new(
                ErrorCode::InternalError,
                "this connection has used up its pane handles",
            )
        })?;
        // Room for the pane's output before the tap can send any; it stays
        // held back until the response is queued.
        outbox.add_pane(pane);
        let (reply, answer) = mpsc::sync_channel(1);
        let msg = Msg::Subscribe {
            target: p.block,
            outbox: Arc::clone(&outbox),
            pane,
            reply,
        };
        let subscribed = self
            .tx
            .send(msg)
            .map_err(|_| shutting_down())
            .and_then(|()| answer.recv().map_err(|_| shutting_down())?);
        let Subscribed {
            block,
            offset,
            tap,
            input,
        } = match subscribed {
            Ok(s) => s,
            Err(e) => {
                // The client never learns this handle, so it can be given
                // out again.
                outbox.remove_pane(pane);
                return Err(e);
            }
        };
        if self.subs.values().any(|s| s.block == block) {
            tap.unsubscribe(&outbox, pane);
            outbox.remove_pane(pane);
            return Err(ErrorObject::new(
                ErrorCode::InvalidParams,
                format!("this connection already streams {block}"),
            ));
        }
        self.next_handle += 1;
        self.subs.insert(
            pane,
            Sub {
                block,
                tap,
                input,
                input_offset: 0,
            },
        );
        self.start_after_reply = Some(pane);
        to_value(proto_block::SubscribeResult {
            block: block.to_string(),
            pane: pane.get(),
            offset,
        })
    }

    fn unsubscribe(&mut self, p: proto_block::UnsubscribeParams) -> CallResult {
        let outbox = self.outbox(proto_block::Unsubscribe::NAME)?;
        let sub = PaneHandle::new(p.pane).and_then(|pane| Some((pane, self.subs.remove(&pane)?)));
        let Some((pane, sub)) = sub else {
            return Err(ErrorObject::new(
                ErrorCode::InvalidParams,
                format!("no subscription has pane handle {}", p.pane),
            ));
        };
        // Output the writer already took goes out before this response;
        // nothing for the handle comes after it.
        sub.tap.unsubscribe(&outbox, pane);
        outbox.remove_pane(pane);
        to_value(proto_block::UnsubscribeResult {})
    }

    fn unsubscribe_all(&mut self, outbox: &Outbox) {
        for (pane, sub) in self.subs.drain() {
            sub.tap.unsubscribe(outbox, pane);
        }
    }

    fn frame(&mut self, frame: Frame) -> Step {
        match frame {
            Frame::Control(text) => self.message(&text),
            Frame::Input { pane, offset, data } => self.input(pane, offset, data),
            Frame::Ack { pane, acked, seq } => self.ack(pane, acked, seq),
            Frame::Output { .. } | Frame::Closed { .. } => self.protocol_error(
                ErrorCode::InvalidRequest,
                format!("{} frames come from the server", frame.frame_type()),
            ),
        }
    }

    /// Whether `pane` was ever given out on this connection. A frame for a
    /// handle that was, but has no subscription now, is late (the handle was
    /// retired), not wrong.
    fn given_out(&self, pane: PaneHandle) -> bool {
        pane.get() < self.next_handle
    }

    fn input(&mut self, pane: PaneHandle, offset: u64, data: Vec<u8>) -> Step {
        let Some(sub) = self.subs.get_mut(&pane) else {
            if self.given_out(pane) {
                return Step::Continue;
            }
            return self.unknown_handle(pane);
        };
        if offset != sub.input_offset {
            let expected = sub.input_offset;
            return self.protocol_error(
                ErrorCode::InvalidRequest,
                format!("input for pane {pane} at offset {offset}, expected {expected}"),
            );
        }
        sub.input_offset += data.len() as u64;
        match sub.input.write(data) {
            Ok(()) => {}
            // The program isn't reading its input; the spec lets the server
            // drop it.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            // The block is closing; its closed frame is on the way.
            Err(_) => {}
        }
        Step::Continue
    }

    fn ack(&mut self, pane: PaneHandle, acked: frame::FrameType, seq: u64) -> Step {
        if !self.given_out(pane) {
            return self.unknown_handle(pane);
        }
        let Out::Frames(outbox) = &self.out else {
            unreachable!("frames are only read after switching")
        };
        // The write-to-ack time feeds the window once #27 adds it.
        match outbox.ack(pane, acked, seq) {
            Ok(_rtt) => Step::Continue,
            Err(_) => self.protocol_error(
                ErrorCode::InvalidRequest,
                format!("ack for {acked} {seq} on pane {pane}, which isn't in flight"),
            ),
        }
    }

    fn unknown_handle(&mut self, pane: PaneHandle) -> Step {
        self.protocol_error(
            ErrorCode::InvalidRequest,
            format!("pane handle {pane} was never given out"),
        )
    }

    /// Answers a frame the connection can't go on from with an error (`null`
    /// id) and closes it once that is sent.
    fn protocol_error(&mut self, code: ErrorCode, message: impl Into<String>) -> Step {
        let _ = self.send(&Response::error(None, ErrorObject::new(code, message)));
        Step::Close
    }

    // ---- Replies ----

    fn reply(&mut self, response: Response) -> Step {
        match self.send(&response) {
            Ok(()) => Step::Continue,
            Err(_) => Step::Close,
        }
    }

    fn send(&mut self, response: &Response) -> io::Result<()> {
        let mut text = serde_json::to_vec(response).map_err(io::Error::other)?;
        match &self.out {
            Out::Lines(stream) => {
                text.push(b'\n');
                let mut stream: &UnixStream = stream;
                stream.write_all(&text)
            }
            Out::Frames(outbox) => {
                let text = String::from_utf8(text).expect("JSON is UTF-8");
                let frame = Frame::Control(text).to_bytes().map_err(|e| {
                    log(format_args!("cannot send a response: {e}"));
                    io::Error::other(e)
                })?;
                outbox.push_control(frame);
                Ok(())
            }
        }
    }
}

fn to_value<T: serde::Serialize>(value: T) -> CallResult {
    serde_json::to_value(value)
        .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))
}

fn shutting_down() -> ErrorObject {
    ErrorObject::new(ErrorCode::InternalError, "the server is shutting down")
}
