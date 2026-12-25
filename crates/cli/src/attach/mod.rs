//! `baud attach`: use a session in the terminal you already have.
//!
//! It connects with frames, reports the terminal's size (a viewport frame),
//! attaches to the session (`session.attach`) and subscribes to the active
//! window's focused block (`block.subscribe`). Then, in raw mode:
//!
//! - a reader thread takes the server's frames: the block's snapshot and
//!   output go to a render thread ([`view`]), and are acked once it has
//!   them, so a terminal that can't keep up slows the stream (the server
//!   sends a fresh snapshot if it falls too far behind); a clipboard write
//!   (`client.set_clipboard`) becomes an OSC 52 for the terminal;
//! - this thread sends keystrokes as input frames, a new viewport on
//!   `SIGWINCH`, and watches for the detach key.
//!
//! When the block closes (its program exited), it follows the session's
//! focused block again, and ends once the session is gone. The detach key
//! ends it too, leaving the session running, as does losing the server or
//! a signal. Every way out puts the terminal back as it was.

mod filter;
mod tty;
mod view;

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use baud_proto::frame::{self, Frame, FrameType, PaneHandle, SnapshotHeader};
use baud_proto::methods::block::{Subscribe, SubscribeParams, SubscribeResult};
use baud_proto::methods::client::SetClipboardParams;
use baud_proto::methods::session::{
    Attach, AttachParams, CellSize, SessionInfo, SessionList, SessionListResult,
};
use baud_proto::methods::{Framing, Hello, HelloParams, Method, NoParams, Software};
use baud_proto::version::SUPPORTED;
use baud_proto::{ErrorCode, ErrorObject, Id, Message, Outcome, Request, Response};
use serde::Serialize;

use crate::client::{CLIENT_NAME, check_peer};
use crate::failure::Failure;

use view::Event;

/// The size assumed for a terminal that doesn't give one.
const FALLBACK_SIZE: CellSize = CellSize { cols: 80, rows: 24 };

/// How many render events may wait before the reader stops reading (and
/// so stops acking).
const RENDER_QUEUE: usize = 64;

#[derive(clap::Args)]
pub struct AttachArgs {
    /// The session: ID, label, position or ID suffix [default: the only
    /// session]
    session: Option<String>,
    /// The key that detaches, leaving the session running: ^X for Ctrl-X
    /// (^\ ^] ^^ ^_ ^@ and ^? too), or "none"
    #[arg(long, value_name = "KEY", default_value = "^\\", value_parser = DetachKey::parse)]
    detach_key: DetachKey,
}

/// The byte that detaches, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachKey(Option<u8>);

impl DetachKey {
    fn parse(s: &str) -> Result<Self, String> {
        if s == "none" {
            return Ok(Self(None));
        }
        let bytes = s.as_bytes();
        match bytes {
            [b'^', b'?'] => Ok(Self(Some(0x7f))),
            [b'^', c] if c.is_ascii_alphabetic() || (b'@'..=b'_').contains(c) => {
                Ok(Self(Some(c.to_ascii_uppercase() & 0x1f)))
            }
            _ => {
                Err("use ^ and a letter or one of @[\\]^_?, such as ^\\ or ^B, or \"none\"".into())
            }
        }
    }

    /// How to type it, as the status line says.
    fn hint(self) -> String {
        match self.0 {
            None => "no detach key".into(),
            Some(0x7f) => "^? detaches".into(),
            Some(b) => format!("^{} detaches", char::from(b | 0x40)),
        }
    }
}

/// How the attachment ended.
enum End {
    /// The detach key.
    Detached,
    /// The session closed (its last block's program exited, or someone
    /// closed it).
    SessionClosed,
    /// A signal: SIGINT exits 130, the others 1.
    Signal(libc::c_int),
    /// Anything else: the connection, the server or the terminal failed.
    Failed(Failure),
}

/// What `--json` prints when it ends without an error.
#[derive(Serialize)]
struct Summary {
    session: String,
    block: String,
    ended: &'static str,
}

/// Runs `baud attach` and returns what goes on stdout once the terminal is
/// back to normal.
pub fn run(socket: &Path, json: bool, args: AttachArgs) -> Result<String, Failure> {
    if !tty::is_terminal() {
        return Err(Failure::Usage(
            "baud attach needs a terminal: run it with stdin and stdout on one".into(),
        ));
    }
    let mut conn = Conn::connect(socket)?;
    let session = match args.session {
        Some(s) => s,
        None => only_session(&conn.call::<SessionList>(&NoParams {})?)?,
    };
    let tty_size = tty::size();
    conn.send(&Frame::Viewport {
        size: Some(tty_size.unwrap_or(FALLBACK_SIZE)),
        user: false,
    })?;
    let attached = conn.call::<Attach>(&AttachParams { session })?.session;
    let block = focused_block(&attached)
        .ok_or_else(|| Failure::Failed("the session has no block to show".into()))?;
    let sub = conn.call::<Subscribe>(&SubscribeParams {
        block,
        scrollback: None,
        resume: None,
    })?;
    let pane = PaneHandle::new(sub.pane)
        .ok_or_else(|| Failure::Failed("the server gave pane handle 0".into()))?;

    let failed = |what: &str, e: io::Error| Failure::Failed(format!("{what}: {e}"));
    let signals = tty::Signals::install(&[
        libc::SIGWINCH,
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGQUIT,
    ])
    .map_err(|e| failed("cannot follow signals", e))?;
    let wake = Arc::new(tty::Pipe::new().map_err(|e| failed("cannot make a pipe", e))?);
    let raw =
        tty::RawMode::enter().map_err(|e| failed("cannot put the terminal in raw mode", e))?;

    let shared = Arc::new(Shared {
        link: Mutex::new(Link {
            pane: Some(pane),
            input: 0,
            block: sub.block.clone(),
        }),
        end: Mutex::new(None),
    });
    let (render_tx, render_rx) = mpsc::sync_channel(RENDER_QUEUE);
    let hint = args.detach_key.hint();
    let tty_now = tty_size.unwrap_or(FALLBACK_SIZE);
    let tty_slot = view::TerminalSize::default();
    let render = {
        let slot = tty_slot.clone();
        thread::spawn(move || view::run(render_rx, tty_now, slot, hint, io::stdout()))
    };
    let writer = conn.writer.clone();
    let stream = lock(&writer).try_clone();
    let reader = {
        let shared = shared.clone();
        let wake = wake.clone();
        let render_tx = render_tx.clone();
        let session_id = attached.id.clone();
        thread::spawn(move || {
            let end = Reader {
                conn,
                render: render_tx,
                shared: shared.clone(),
                session: session_id,
                pane: Some(pane),
                snapshot: Vec::new(),
                waiting: None,
            }
            .run();
            shared.finish(end);
            wake.wake(0);
        })
    };

    let end = input_loop(
        &shared,
        &writer,
        &signals,
        &wake,
        (&render_tx, &tty_slot),
        args.detach_key,
    );
    shared.finish(end);
    // Stop the reader: shutting the socket ends its read.
    if let Ok(s) = &stream {
        let _ = s.shutdown(std::net::Shutdown::Both);
    }
    let _ = reader.join();
    drop(render_tx);
    let _ = render.join();
    drop(raw);
    drop(signals);

    let end = lock(&shared.end).take().unwrap_or(End::Detached);
    let block = lock(&shared.link).block.clone();
    let session = attached
        .label
        .clone()
        .unwrap_or_else(|| attached.id.clone());
    let (ended, text) = match end {
        End::Detached => ("detached", format!("[detached from session {session}]\n")),
        End::SessionClosed => ("closed", format!("[session {session} closed]\n")),
        End::Signal(libc::SIGINT) => return Err(Failure::Interrupted),
        End::Signal(sig) => {
            return Err(Failure::Failed(format!(
                "stopped by signal {}",
                signal_name(sig)
            )));
        }
        End::Failed(f) => return Err(f),
    };
    if json {
        let mut s = serde_json::to_string(&Summary {
            session: attached.id,
            block,
            ended,
        })
        .expect("the outcome serializes to JSON");
        s.push('\n');
        Ok(s)
    } else {
        Ok(text)
    }
}

/// Takes keys from the terminal and signals until something ends the
/// attachment.
fn input_loop(
    shared: &Shared,
    writer: &Mutex<UnixStream>,
    signals: &tty::Signals,
    wake: &tty::Pipe,
    (render, tty_slot): (&SyncSender<Event>, &view::TerminalSize),
    detach: DetachKey,
) -> End {
    let stdin = io::stdin();
    let mut buf = [0u8; 4096];
    loop {
        let ready = match tty::poll(&[stdin.as_fd(), signals.fd(), wake.read.as_fd()]) {
            Ok(r) => r,
            Err(e) => return End::Failed(Failure::Failed(format!("cannot wait for input: {e}"))),
        };
        if ready[2] {
            // The reader ended; its reason is already recorded.
            return End::Detached;
        }
        if ready[1] {
            for sig in signals.take() {
                if sig == libc::SIGWINCH {
                    let size = tty::size();
                    let frame = Frame::Viewport {
                        size: Some(size.unwrap_or(FALLBACK_SIZE)),
                        user: true,
                    };
                    if let Err(f) = send(writer, &frame) {
                        return End::Failed(f);
                    }
                    *lock(tty_slot) = Some(size.unwrap_or(FALLBACK_SIZE));
                    // Never wait on the render thread: with its queue full
                    // it is busy, and reads the slot before it next draws.
                    let _ = render.try_send(Event::Terminal);
                } else {
                    return End::Signal(sig);
                }
            }
        }
        if ready[0] {
            let n = match tty::read_stdin(&mut buf) {
                Ok(0) => return End::Detached,
                Ok(n) => n,
                Err(e) => {
                    return End::Failed(Failure::Failed(format!("cannot read the terminal: {e}")));
                }
            };
            let keys = &buf[..n];
            let (keys, detached) = match detach.0.and_then(|k| keys.iter().position(|&b| b == k)) {
                Some(i) => (&keys[..i], true),
                None => (keys, false),
            };
            if !keys.is_empty() {
                let mut link = lock(&shared.link);
                // Between blocks, keys have nowhere to go.
                if let Some(pane) = link.pane {
                    let frame = Frame::Input {
                        pane,
                        offset: link.input,
                        data: keys.to_vec(),
                    };
                    link.input += keys.len() as u64;
                    drop(link);
                    if let Err(f) = send(writer, &frame) {
                        return End::Failed(f);
                    }
                }
            }
            if detached {
                return End::Detached;
            }
        }
    }
}

/// What the threads share.
struct Shared {
    link: Mutex<Link>,
    /// The first reason to end; later ones are dropped.
    end: Mutex<Option<End>>,
}

impl Shared {
    fn finish(&self, end: End) {
        let mut slot = lock(&self.end);
        if slot.is_none() {
            *slot = Some(end);
        }
    }

    fn ended(&self) -> bool {
        lock(&self.end).is_some()
    }
}

/// The pane keys go to.
struct Link {
    pane: Option<PaneHandle>,
    /// Input bytes sent to `pane` so far: the next input frame's offset.
    input: u64,
    /// The block shown (or shown last).
    block: String,
}

/// The reader thread: frames from the server.
struct Reader {
    conn: Conn,
    render: SyncSender<Event>,
    shared: Arc<Shared>,
    session: String,
    /// The pane subscribed to, if any.
    pane: Option<PaneHandle>,
    /// A snapshot's parts so far.
    snapshot: Vec<u8>,
    /// A call made from this thread, waiting for its response.
    waiting: Option<(i64, Waiting)>,
}

#[derive(Clone, Copy)]
enum Waiting {
    List,
    Subscribe,
}

impl Reader {
    fn run(mut self) -> End {
        // Frames that came with the setup calls' responses first.
        while let Some(frame) = self.conn.pending.pop_front() {
            if let Err(end) = self.frame(frame) {
                return end;
            }
        }
        loop {
            let frame = match frame::read_frame(&mut self.conn.reader) {
                Ok(Some(f)) => f,
                Ok(None) => return lost("the server closed the connection".into()),
                Err(e) => return lost(format!("the connection to the server broke: {e}")),
            };
            if let Err(end) = self.frame(frame) {
                return end;
            }
        }
    }

    fn frame(&mut self, frame: Frame) -> Result<(), End> {
        match frame {
            Frame::Control(text) => return self.message(&text),
            Frame::Snapshot {
                pane,
                offset,
                more,
                data,
            } if Some(pane) == self.pane => {
                self.snapshot.extend_from_slice(&data);
                if !more {
                    let data = std::mem::take(&mut self.snapshot);
                    let (header, vt) = match SnapshotHeader::parse(&data) {
                        Ok(h) => h,
                        Err(e) => return Err(lost(format!("a bad snapshot: {e:?}"))),
                    };
                    let size = CellSize {
                        cols: header.cols,
                        rows: header.rows,
                    };
                    self.render(Event::Snapshot {
                        size,
                        vt: vt.to_vec(),
                    })?;
                    return self.ack(pane, FrameType::Snapshot, offset);
                }
            }
            Frame::Output { pane, offset, data } if Some(pane) == self.pane => {
                self.render(Event::Output(data))?;
                return self.ack(pane, FrameType::Output, offset);
            }
            Frame::Resized { pane, size, .. } if Some(pane) == self.pane => {
                self.render(Event::Resized(size))?;
            }
            Frame::Closed { pane, .. } if Some(pane) == self.pane => {
                self.pane = None;
                self.snapshot.clear();
                lock(&self.shared.link).pane = None;
                self.render(Event::Closed)?;
                // Follow the session's focused block, if it still has one.
                return self.request::<SessionList>(&NoParams {}, Waiting::List);
            }
            // Frames for a pane this client no longer follows.
            _ => {}
        }
        Ok(())
    }

    fn message(&mut self, text: &str) -> Result<(), End> {
        let message = match Message::parse(text) {
            Ok(m) => m,
            Err((_, e)) => {
                return Err(lost(format!(
                    "the server sent a bad message: {}",
                    e.message
                )));
            }
        };
        match message {
            Message::Notification(n) if n.method == "client.set_clipboard" => {
                let params = n
                    .params
                    .and_then(|p| serde_json::from_value::<SetClipboardParams>(p).ok());
                if let Some(p) = params {
                    self.render(Event::Raw(osc52(&p)))?;
                }
            }
            Message::Notification(_) => {}
            Message::Request(r) => {
                if let Err(f) = self.conn.refuse(r) {
                    return Err(End::Failed(f));
                }
            }
            // An error about nothing this client sent: the server is giving
            // up on the connection.
            Message::Response(Response {
                id: None,
                outcome: Outcome::Error(e),
                ..
            }) => return Err(End::Failed(Failure::Rpc(e))),
            Message::Response(r) => {
                let Some((id, what)) = self.waiting else {
                    return Ok(());
                };
                if r.id != Some(Id::Number(id)) {
                    return Ok(());
                }
                self.waiting = None;
                return self.answer(what, r);
            }
        }
        Ok(())
    }

    /// The response to a call this thread made.
    fn answer(&mut self, what: Waiting, r: Response) -> Result<(), End> {
        match what {
            Waiting::List => {
                let list = match r.into_result::<SessionList>() {
                    Ok(l) => l,
                    Err(e) => return Err(End::Failed(Failure::Rpc(e))),
                };
                let block = list
                    .sessions
                    .iter()
                    .find(|s| s.id == self.session)
                    .and_then(focused_block);
                match block {
                    None => Err(End::SessionClosed),
                    Some(block) => self.request::<Subscribe>(
                        &SubscribeParams {
                            block,
                            scrollback: None,
                            resume: None,
                        },
                        Waiting::Subscribe,
                    ),
                }
            }
            Waiting::Subscribe => match r.into_result::<Subscribe>() {
                Ok(SubscribeResult { block, pane, .. }) => {
                    let pane = PaneHandle::new(pane)
                        .ok_or_else(|| lost("the server gave pane handle 0".into()))?;
                    self.pane = Some(pane);
                    let mut link = lock(&self.shared.link);
                    link.pane = Some(pane);
                    link.input = 0;
                    link.block = block;
                    Ok(())
                }
                // The block closed before we got to it: look again.
                Err(e) if e.code == ErrorCode::NotFound => {
                    self.request::<SessionList>(&NoParams {}, Waiting::List)
                }
                Err(e) => Err(End::Failed(Failure::Rpc(e))),
            },
        }
    }

    fn request<M: Method>(&mut self, params: &M::Params, what: Waiting) -> Result<(), End> {
        match self.conn.send_request::<M>(params) {
            Ok(id) => {
                self.waiting = Some((id, what));
                Ok(())
            }
            Err(f) => Err(End::Failed(f)),
        }
    }

    /// Hands an event to the render thread, waiting while it is behind.
    fn render(&self, event: Event) -> Result<(), End> {
        self.render
            .send(event)
            .map_err(|_| lost("cannot write to the terminal".into()))
    }

    fn ack(&mut self, pane: PaneHandle, acked: FrameType, seq: u64) -> Result<(), End> {
        match self.conn.send(&Frame::Ack { pane, acked, seq }) {
            Ok(()) => Ok(()),
            Err(_) if self.shared.ended() => Ok(()),
            Err(f) => Err(End::Failed(f)),
        }
    }
}

fn lost(why: String) -> End {
    End::Failed(Failure::Failed(why))
}

/// An OSC 52 that writes `p`'s data to its selections.
fn osc52(p: &SetClipboardParams) -> Vec<u8> {
    use baud_proto::methods::client::Selection;
    let targets: String = p
        .selections
        .iter()
        .map(|s| match s {
            Selection::Clipboard => 'c',
            Selection::Primary => 'p',
        })
        .collect();
    // The data is base64 from the server; anything else would let it end
    // the sequence early.
    let data: String = p
        .data
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        .collect();
    format!("\x1b]52;{targets};{data}\x1b\\").into_bytes()
}

/// The session to attach to when none is named: the only one there is.
fn only_session(list: &SessionListResult) -> Result<String, Failure> {
    match list.sessions.as_slice() {
        [] => Err(Failure::Failed(
            "there is no session to attach to; start one with `baud session create`".into(),
        )),
        [one] => Ok(one.id.clone()),
        many => {
            let names: Vec<String> = many
                .iter()
                .map(|s| s.label.clone().unwrap_or_else(|| s.id.clone()))
                .collect();
            Err(Failure::Usage(format!(
                "there are {} sessions; say which: {}",
                many.len(),
                names.join(", ")
            )))
        }
    }
}

/// The active window's focused block.
fn focused_block(s: &SessionInfo) -> Option<String> {
    let window = s.windows.iter().find(|w| w.id == s.active_window)?;
    Some(window.focused.clone())
}

fn signal_name(sig: libc::c_int) -> String {
    match sig {
        libc::SIGTERM => "SIGTERM".into(),
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGQUIT => "SIGQUIT".into(),
        other => other.to_string(),
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn send(writer: &Mutex<UnixStream>, frame: &Frame) -> Result<(), Failure> {
    let bytes = frame
        .to_bytes()
        .map_err(|e| Failure::Failed(format!("cannot encode a frame: {e:?}")))?;
    lock(writer)
        .write_all(&bytes)
        .map_err(|e| Failure::Failed(format!("cannot send to the server: {e}")))
}

/// A frames connection to the server.
struct Conn {
    reader: BufReader<UnixStream>,
    writer: Arc<Mutex<UnixStream>>,
    next_id: i64,
    /// Frames that came while a setup call waited for its response.
    pending: VecDeque<Frame>,
}

impl Conn {
    /// Connects, checks who runs the server, and does the handshake asking
    /// for frames; as [`crate::client::Client::connect`] does for lines.
    fn connect(path: &Path) -> Result<Self, Failure> {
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
        let mut reader = BufReader::new(stream.try_clone().map_err(unreachable)?);
        let mut writer = stream;
        // The handshake is one line each way; both sides switch to frames
        // right after it.
        let hello = Request {
            jsonrpc: Default::default(),
            id: Id::Number(0),
            method: Hello::NAME.to_owned(),
            params: Some(
                serde_json::to_value(HelloParams {
                    protocol: SUPPORTED,
                    client: Software {
                        name: CLIENT_NAME.to_owned(),
                        version: env!("CARGO_PKG_VERSION").to_owned(),
                    },
                    framing: Framing::Frames,
                })
                .expect("params serialize to JSON"),
            ),
        };
        let mut line = serde_json::to_string(&hello).expect("a request serializes to JSON");
        line.push('\n');
        let handshake =
            |e: String| Failure::Unreachable(format!("{}: handshake failed: {e}", path.display()));
        writer
            .write_all(line.as_bytes())
            .map_err(|e| handshake(e.to_string()))?;
        let mut answer = String::new();
        match reader.read_line(&mut answer) {
            Ok(0) => return Err(handshake("the server closed the connection".into())),
            Ok(_) => {}
            Err(e) => return Err(handshake(e.to_string())),
        }
        match Message::parse(&answer) {
            Ok(Message::Response(Response {
                outcome: Outcome::Result(_),
                ..
            })) => {}
            Ok(Message::Response(Response {
                outcome: Outcome::Error(e),
                ..
            })) if e.code == ErrorCode::UnsupportedVersion => return Err(Failure::Rpc(e)),
            Ok(Message::Response(Response {
                outcome: Outcome::Error(e),
                ..
            })) => return Err(handshake(e.message)),
            Ok(_) => return Err(handshake("an answer that isn't a response".into())),
            Err((_, e)) => return Err(handshake(e.message)),
        }
        Ok(Self {
            reader,
            writer: Arc::new(Mutex::new(writer)),
            next_id: 1,
            pending: VecDeque::new(),
        })
    }

    fn send(&self, frame: &Frame) -> Result<(), Failure> {
        send(&self.writer, frame)
    }

    /// Sends a request for `M` and returns its id.
    fn send_request<M: Method>(&mut self, params: &M::Params) -> Result<i64, Failure> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request {
            jsonrpc: Default::default(),
            id: Id::Number(id),
            method: M::NAME.to_owned(),
            params: Some(serde_json::to_value(params).expect("params serialize to JSON")),
        };
        let text = serde_json::to_string(&request).expect("a request serializes to JSON");
        self.send(&Frame::Control(text))?;
        Ok(id)
    }

    /// Calls `M` and waits for its result, keeping other frames for the
    /// reader thread.
    fn call<M: Method>(&mut self, params: &M::Params) -> Result<M::Result, Failure> {
        let id = self.send_request::<M>(params)?;
        loop {
            let frame = match frame::read_frame(&mut self.reader) {
                Ok(Some(f)) => f,
                Ok(None) => {
                    return Err(Failure::Failed(
                        "the server closed the connection without answering".into(),
                    ));
                }
                Err(e) => {
                    return Err(Failure::Failed(format!("cannot read from the server: {e}")));
                }
            };
            let Frame::Control(text) = frame else {
                self.pending.push_back(frame);
                continue;
            };
            let message = Message::parse(&text).map_err(|(_, e)| {
                Failure::Failed(format!("the server sent a bad message: {}", e.message))
            })?;
            match message {
                Message::Response(r) if r.id == Some(Id::Number(id)) => {
                    return match r.outcome {
                        Outcome::Error(e) => Err(Failure::Rpc(e)),
                        Outcome::Result(_) => {
                            r.into_result::<M>().map_err(|e| Failure::Failed(e.message))
                        }
                    };
                }
                Message::Response(Response {
                    id: None,
                    outcome: Outcome::Error(e),
                    ..
                }) => return Err(Failure::Rpc(e)),
                Message::Request(r) => self.refuse(r)?,
                // A notification before the stream starts (a clipboard
                // write) would be for a block not shown yet.
                _ => {}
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
        self.send(&Frame::Control(reply))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detach_keys() {
        assert_eq!(DetachKey::parse("^\\"), Ok(DetachKey(Some(0x1c))));
        assert_eq!(DetachKey::parse("^b"), Ok(DetachKey(Some(0x02))));
        assert_eq!(DetachKey::parse("^B"), Ok(DetachKey(Some(0x02))));
        assert_eq!(DetachKey::parse("^]"), Ok(DetachKey(Some(0x1d))));
        assert_eq!(DetachKey::parse("^@"), Ok(DetachKey(Some(0x00))));
        assert_eq!(DetachKey::parse("^?"), Ok(DetachKey(Some(0x7f))));
        assert_eq!(DetachKey::parse("none"), Ok(DetachKey(None)));
        for bad in ["", "^", "b", "^bb", "^1", "C-b", "^ "] {
            assert!(DetachKey::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(DetachKey(Some(0x1c)).hint(), "^\\ detaches");
        assert_eq!(DetachKey(Some(0x02)).hint(), "^B detaches");
    }

    #[test]
    fn clipboard_writes_become_osc52() {
        use baud_proto::methods::client::Selection;
        let p = SetClipboardParams {
            block: "b".into(),
            selections: vec![Selection::Clipboard, Selection::Primary],
            data: "aGk=\x07\x1b".into(),
        };
        assert_eq!(osc52(&p), b"\x1b]52;cp;aGk=\x1b\\");
    }
}
