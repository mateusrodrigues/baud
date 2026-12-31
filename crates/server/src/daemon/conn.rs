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
//! `api.describe` itself, handles subscriptions, scrollback reads,
//! captures, input and acks with the help of the main loop (which only
//! finds the pane), starts the forwarders of its event subscriptions (the
//! main loop makes the bus subscription; see [`super::feed`]), and sends
//! every other call to the main loop.
//!
//! The same code serves QUIC connections from the network listener
//! ([`super::quic`]): [`serve_on`] takes the handshake's reader and writer
//! and, for the switch to frames, a [`FramesIo`] that says where frames
//! come from and go to.
//!
//! Every connection carries its [`Authority`]. Before any call runs,
//! [`Conn::request`] looks up the access the method declares
//! ([`Method::ACCESS`]) and asks the authority for it: a method `baud-proto`
//! doesn't list is `method_not_found` and a refused one `permission_denied`,
//! both before the method's code is reached. What the authority grants (a
//! [`Reach`]) goes along to whatever resolves targets or lists sessions.
//! Input, ack and viewport frames are checked the same way, per frame.
//!
//! A frames connection may attach to a session (`session.attach`) and
//! report its viewport in viewport frames; the main loop's model applies
//! the session's size policy. Input counts as activity for that policy: a
//! connection tells the main loop when it carries input while another
//! client is the latest active one ([`LatestActive`]), not on every
//! keystroke.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use baud_proto::frame::{self, Frame, InputOutcome, PaneHandle, ReadError, SnapshotHeader};
use baud_proto::methods::{
    self, ApiDescribe, ApiList, Framing, Hello, Method, block as proto_block, devices,
    events as proto_events, server as proto_server, session as proto,
};
use baud_proto::version::SUPPORTED;
use baud_proto::{ErrorCode, ErrorObject, Message, Request, Response};
use std::sync::Mutex;

use super::admin::{AdminCall, PairingOwner};
use super::clipboard::{self, Activity, Recipient};
use super::core::{
    Call, CallResult, Connected, LatestActive, Msg, NewFeed, PaneAccess, not_running,
};
use super::data::{AttachError, Attached, DataStats, Outbox, Snapshotter, Tap};
use super::{SERVER_NAME, feed, log};
use crate::events::Subscription;
use crate::model::{BlockId, ClientId, Label, SessionId, Size, SizeCause};
use crate::network::{Authority, Reach};
use crate::pane::{PaneInput, PaneReader};

/// The longest line a client may send, newline excluded.
pub(super) const MAX_LINE: usize = 1 << 20;

/// How long the writer may take to send a protocol error before the
/// connection closes anyway.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long one write to the socket may block before the writer checks
/// whether the connection is closing.
const WRITE_POLL: Duration = Duration::from_millis(100);

/// Serves a local socket connection until the client closes it, sends
/// something the server can't recover from, or the server shuts it down.
/// Peer credentials already matched the server's user, so it has
/// [`Authority::Local`].
pub(super) fn serve(stream: UnixStream, tx: &Sender<Msg>, stats: &Arc<DataStats>) {
    let reader = BufReader::new(&stream);
    serve_on(
        Authority::Local,
        Cutoff::default(),
        reader,
        &stream,
        tx,
        stats,
        |reader, stream| {
            // The writer doesn't count on shutting the socket down to wake
            // a write the kernel is blocking on (it doesn't on every
            // system): its writes time out now and then, so it sees the
            // closed outbox.
            stream.set_write_timeout(Some(WRITE_POLL))?;
            Ok(FramesIo {
                source: Box::new(UnixSource(reader)),
                sink: Box::new(UnixSink(stream)),
                stop: Box::new(move || {
                    let _ = stream.shutdown(Shutdown::Both);
                }),
                // Not the reading half: some systems throw away what
                // waits there to be read.
                write_failed: Box::new(move || {
                    let _ = stream.shutdown(Shutdown::Write);
                }),
                retired: None,
            })
        },
    );
}

/// Set when a connection's device stops being trusted as it was (revoked
/// or rescoped), just before its transport is closed. From then on the
/// connection thread handles nothing more, not even what the client sent
/// earlier that is still queued, so a revoked device's input can't reach a
/// pane after the revocation. Calls go to the main loop with it, which
/// refuses those it gets after the cut: one the connection thread sent
/// while the main loop was revoking its device waits behind the
/// revocation, and must not run after it. A local socket connection's is
/// never set.
#[derive(Clone, Debug, Default)]
pub(super) struct Cutoff(Arc<AtomicBool>);

impl Cutoff {
    pub(super) fn cut(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub(super) fn is_cut(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Where a connection's frames come from and go to once it switches to
/// frames.
pub(super) struct FramesIo<'a> {
    /// The client's frames, in the order the connection handles them.
    pub source: Box<dyn FrameSource + 'a>,
    /// Sends the server's frames; moved to the writer thread.
    pub sink: Box<dyn FrameSink + Send + 'a>,
    /// Ends the transport, so a read or write blocked on it fails.
    pub stop: Box<dyn Fn() + Sync + 'a>,
    /// Called once a write has failed: the client gets nothing more. It
    /// must see that the connection is over, but what it sent before is
    /// still there for `source` to read.
    pub write_failed: Box<dyn Fn() + Sync + 'a>,
    /// Where the connection reports pane handles it retired with
    /// `block.unsubscribe`, for a sink that keeps something per pane (a
    /// QUIC stream).
    pub retired: Option<Arc<Mutex<Vec<PaneHandle>>>>,
}

/// The client's frames.
pub(super) trait FrameSource {
    /// The next frame; `Ok(None)` once the client has closed cleanly.
    fn read(&mut self) -> Result<Option<Frame>, ReadError>;
}

/// Sends the server's frames.
pub(super) trait FrameSink {
    /// Sends one encoded frame. May block, but must fail once the
    /// connection is stopped or `outbox` closed.
    fn write(&mut self, outbox: &Outbox, frame: &[u8]) -> io::Result<()>;
}

struct UnixSource<'a>(BufReader<&'a UnixStream>);

impl FrameSource for UnixSource<'_> {
    fn read(&mut self) -> Result<Option<Frame>, ReadError> {
        frame::read_frame(&mut self.0)
    }
}

struct UnixSink<'a>(&'a UnixStream);

impl FrameSink for UnixSink<'_> {
    fn write(&mut self, outbox: &Outbox, frame: &[u8]) -> io::Result<()> {
        write_frame(outbox, self.0, frame)
    }
}

/// Serves a connection: the handshake and line-framed calls on `reader`
/// and `writer`, then, if the client asks for frames, the frames `frames`
/// gives (it gets the reader back, with whatever it buffered past the
/// handshake's line, and the writer).
pub(super) fn serve_on<'a, R: BufRead, W: Write>(
    authority: Authority,
    cutoff: Cutoff,
    mut reader: R,
    writer: W,
    tx: &Sender<Msg>,
    stats: &Arc<DataStats>,
    frames: impl FnOnce(R, W) -> io::Result<FramesIo<'a>>,
) {
    let outbox = Outbox::with_stats(Arc::clone(stats));
    let mut conn = Conn {
        tx,
        authority,
        cutoff,
        client: None,
        out: Out::Lines(writer),
        subs: HashMap::new(),
        next_handle: 1,
        start_after_reply: None,
        feeds: BTreeSet::new(),
        next_feed: 1,
        feed_after_reply: None,
        retired: None,
        activity: None,
        latest: None,
        viewport_refused: false,
    };
    if let Step::Frames = serve_lines(&mut conn, &mut reader) {
        let Out::Lines(writer) = std::mem::replace(&mut conn.out, Out::Frames(Arc::clone(&outbox)))
        else {
            unreachable!("lines come before frames")
        };
        conn.offer_clipboard(&outbox);
        match frames(reader, writer) {
            Ok(io) => serve_frames(&mut conn, io, outbox),
            Err(e) => log(format_args!("cannot switch a connection to frames: {e}")),
        }
    }
    if let Some(client) = conn.client {
        let _ = tx.send(Msg::Disconnect(client));
    }
}

/// Reads lines until the connection ends or switches to frames.
fn serve_lines<W: Write>(conn: &mut Conn<'_, W>, reader: &mut impl BufRead) -> Step {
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

/// Serves the rest of the connection with frames.
fn serve_frames<W: Write>(conn: &mut Conn<'_, W>, io: FramesIo<'_>, outbox: Arc<Outbox>) {
    let FramesIo {
        mut source,
        sink,
        stop,
        write_failed,
        retired,
    } = io;
    conn.retired = retired;
    thread::scope(|scope| {
        /// Stops the writer however the reader ends, a panic included, so
        /// the scope never waits on it forever: closing the outbox wakes a
        /// writer waiting for frames, and stopping the transport fails a
        /// write it is blocking on.
        struct Stop<'a>(&'a Outbox, &'a (dyn Fn() + Sync));
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.close();
                (self.1)();
            }
        }
        let stop = Stop(&outbox, &*stop);
        let (done_tx, done) = mpsc::sync_channel::<()>(1);
        let writer = thread::Builder::new()
            .name("baud-conn-out".into())
            .spawn_scoped(scope, {
                let outbox = &*outbox;
                let write_failed = &*write_failed;
                move || {
                    write_frames(outbox, sink, write_failed);
                    drop(done_tx);
                }
            });
        if let Err(e) = writer {
            log(format_args!("cannot start a connection's writer: {e}"));
            return;
        }
        let clean = loop {
            match source.read() {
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
        if !clean {
            // Let the error response out before the connection closes, but
            // don't wait long on a client that doesn't read.
            outbox.drain();
            let _ = done.recv_timeout(DRAIN_TIMEOUT);
        }
        drop(stop);
    });
}

/// The writer thread: sends frames until the outbox closes or the
/// transport fails. A failed write doesn't end the reader: most often the
/// client has closed the connection, and what it sent just before (the last
/// keys typed) is still to be handled. The reader ends where that does.
fn write_frames(
    outbox: &Outbox,
    mut sink: Box<dyn FrameSink + Send + '_>,
    write_failed: &(dyn Fn() + Sync),
) {
    while let Some(frame) = outbox.next() {
        if sink.write(outbox, &frame).is_err() {
            outbox.close();
            write_failed();
            return;
        }
    }
}

/// Writes all of `frame`, giving up if the outbox closes meanwhile. A write
/// the client holds up returns after [`WRITE_POLL`] (the socket's write
/// timeout) to check.
fn write_frame(outbox: &Outbox, mut stream: &UnixStream, frame: &[u8]) -> io::Result<()> {
    let mut rest = frame;
    while !rest.is_empty() {
        match stream.write(rest) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => rest = &rest[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if outbox.is_closed() {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

enum Step {
    Continue,
    Close,
    /// The handshake asked for frames: switch after its response.
    Frames,
}

/// Where replies go.
enum Out<W> {
    Lines(W),
    Frames(Arc<Outbox>),
}

/// A block this connection streams, under its pane handle.
struct Sub {
    block: BlockId,
    /// The block's session at subscribe time, which input is checked
    /// against (see [`PaneAccess::session`]).
    session: SessionId,
    /// Whether the client was told that input to this pane is refused;
    /// it is told once, and later input is dropped quietly.
    input_refused: bool,
    tap: Arc<Tap>,
    input: PaneInput,
    /// The input stream the client named, if it did.
    input_stream: Option<String>,
    /// The input offset the next input frame must start at.
    input_offset: u64,
}

struct Conn<'a, W> {
    tx: &'a Sender<Msg>,
    /// Who the peer is, and so which calls it may make.
    authority: Authority,
    /// Set once the peer's device is revoked or rescoped.
    cutoff: Cutoff,
    /// Set once the handshake succeeds.
    client: Option<ClientId>,
    out: Out<W>,
    /// Subscriptions by handle, until `block.unsubscribe` or the block
    /// closes (pruned when next looked at: see `prune_closed`).
    subs: HashMap<PaneHandle, Sub>,
    /// The next handle to give out. Handles below it were given out (some
    /// may be retired); handles from it on never were.
    next_handle: u64,
    /// A pane whose output may flow once the reply being handled is queued.
    start_after_reply: Option<PaneHandle>,
    /// This connection's event subscriptions, until `events.unsubscribe`.
    feeds: BTreeSet<u32>,
    /// The next event subscription number to give out.
    next_feed: u32,
    /// An event subscription to start forwarding once the reply being
    /// handled is queued, so its first event follows the reply.
    feed_after_reply: Option<(u32, Subscription, Option<SessionId>)>,
    /// See [`FramesIo::retired`].
    retired: Option<Arc<Mutex<Vec<PaneHandle>>>>,
    /// When this connection last carried input, if it may be handed
    /// clipboard writes (see [`clipboard`]).
    activity: Option<Activity>,
    /// Where this connection stands in the size policy's activity order.
    /// The server's latest active client, from the handshake.
    latest: Option<LatestActive>,
    /// Whether the client was told its viewport frames are refused; it is
    /// told once.
    viewport_refused: bool,
}

impl<W: Write> Conn<'_, W> {
    fn message(&mut self, text: &str) -> Step {
        if self.cutoff.is_cut() {
            return Step::Close;
        }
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
        if let (Some((id, subscription, grant)), Out::Frames(outbox)) =
            (self.feed_after_reply.take(), &self.out)
        {
            let outbox = Arc::clone(outbox);
            if let Err(e) = feed::start(Arc::clone(&outbox), id, subscription, grant) {
                log(format_args!("cannot start an event subscription: {e}"));
                outbox.remove_event_sub(id);
                self.feeds.remove(&id);
            }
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
        // Default-deny: a method with no declared access never runs.
        let Some(method) = methods::find(&req.method) else {
            let e = ErrorObject::new(
                ErrorCode::MethodNotFound,
                format!("no method named {:?}", req.method),
            );
            return (Err(e), Step::Continue);
        };
        let reach = match self.authority.permit(method.access, method.name) {
            Ok(reach) => reach,
            Err(e) => return (Err(e), Step::Continue),
        };
        (self.dispatch(req, reach), Step::Continue)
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
        let Ok(Connected {
            client,
            latest,
            instance,
        }) = answer.recv()
        else {
            return (Err(shutting_down()), Step::Close);
        };
        self.client = Some(client);
        self.latest = Some(latest);
        let result = methods::HelloResult {
            protocol,
            server: methods::Software {
                name: SERVER_NAME.into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
            scope: self.authority.scope().to_string(),
            instance: Some(instance.to_string()),
        };
        let step = match params.framing {
            Framing::Lines => Step::Continue,
            Framing::Frames => Step::Frames,
        };
        (Ok(serde_json::to_value(result).expect("serializes")), step)
    }

    /// Runs a call the connection's authority permitted, within `reach`.
    /// Calls that need more than reading or input are only permitted with
    /// [`Reach::All`], so they ignore it.
    fn dispatch(&mut self, req: &Request, reach: Reach) -> CallResult {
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
            proto_block::Subscribe::NAME => {
                self.subscribe(req.params::<proto_block::Subscribe>()?, reach)
            }
            proto_block::Unsubscribe::NAME => {
                self.unsubscribe(req.params::<proto_block::Unsubscribe>()?)
            }
            proto_block::Scrollback::NAME => {
                self.scrollback(req.params::<proto_block::Scrollback>()?, reach)
            }
            proto_block::Capture::NAME => {
                self.capture(req.params::<proto_block::Capture>()?, reach)
            }
            proto_block::SendText::NAME => {
                self.send_text(req.params::<proto_block::SendText>()?, reach)
            }
            proto_events::Subscribe::NAME => {
                self.events_subscribe(req.params::<proto_events::Subscribe>()?, reach)
            }
            proto_events::Unsubscribe::NAME => {
                self.events_unsubscribe(req.params::<proto_events::Unsubscribe>()?)
            }
            devices::DevicesList::NAME => {
                req.params::<devices::DevicesList>()?;
                self.call(Call::Admin(AdminCall::DevicesList))
            }
            devices::DevicesAdd::NAME => self.call(Call::Admin(AdminCall::DevicesAdd(
                req.params::<devices::DevicesAdd>()?,
            ))),
            devices::DevicesRevoke::NAME => self.call(Call::Admin(AdminCall::DevicesRevoke(
                req.params::<devices::DevicesRevoke>()?,
            ))),
            devices::DevicesSetScope::NAME => self.call(Call::Admin(AdminCall::DevicesSetScope(
                req.params::<devices::DevicesSetScope>()?,
            ))),
            devices::DevicesPair::NAME => {
                let params = req.params::<devices::DevicesPair>()?;
                let owner = PairingOwner {
                    client: self.client.expect("after the handshake"),
                    outbox: self.outbox(devices::DevicesPair::NAME)?,
                    cutoff: self.cutoff.clone(),
                };
                self.call(Call::Admin(AdminCall::DevicesPair(params, owner)))
            }
            devices::DevicesCancelPairing::NAME => {
                req.params::<devices::DevicesCancelPairing>()?;
                let client = self.client.expect("after the handshake");
                self.call(Call::Admin(AdminCall::DevicesCancelPairing(client)))
            }
            proto_server::RotateHostKey::NAME => self.call(Call::Admin(AdminCall::RotateHostKey(
                req.params::<proto_server::RotateHostKey>()?,
            ))),
            proto::SessionCreate::NAME => {
                self.call(Call::SessionCreate(req.params::<proto::SessionCreate>()?))
            }
            proto::SessionList::NAME => {
                req.params::<proto::SessionList>()?;
                self.call(Call::SessionList(reach))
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
            proto::MoveWindow::NAME => {
                self.call(Call::MoveWindow(req.params::<proto::MoveWindow>()?))
            }
            proto::SelectWindow::NAME => self.call(Call::SelectWindow(
                req.params::<proto::SelectWindow>()?,
                reach,
            )),
            proto::FocusBlock::NAME => {
                self.call(Call::FocusBlock(req.params::<proto::FocusBlock>()?, reach))
            }
            proto::SetLabel::NAME => {
                self.call(Call::SetSessionLabel(req.params::<proto::SetLabel>()?))
            }
            proto::SetWindowLabel::NAME => {
                self.call(Call::SetWindowLabel(req.params::<proto::SetWindowLabel>()?))
            }
            proto_block::SetLabel::NAME => {
                self.call(Call::SetBlockLabel(req.params::<proto_block::SetLabel>()?))
            }
            proto_block::MarkViewed::NAME => self.call(Call::MarkViewed(
                req.params::<proto_block::MarkViewed>()?,
                reach,
            )),
            proto::Attach::NAME => {
                let p = req.params::<proto::Attach>()?;
                self.outbox(proto::Attach::NAME)?;
                let client = self.client.expect("after the handshake");
                let result = self.call(Call::Attach {
                    client,
                    session: p.session,
                    reach,
                })?;
                Ok(result)
            }
            proto::Detach::NAME => {
                req.params::<proto::Detach>()?;
                self.outbox(proto::Detach::NAME)?;
                let client = self.client.expect("after the handshake");
                self.call(Call::Detach(client))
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
            .send(Msg::Call {
                call,
                cutoff: self.cutoff.clone(),
                reply,
            })
            .map_err(|_| shutting_down())?;
        answer.recv().map_err(|_| shutting_down())?
    }

    // ---- The data plane ----

    /// Tells the main loop this frames connection may be handed clipboard
    /// writes, if its authority allows that.
    fn offer_clipboard(&mut self, outbox: &Arc<Outbox>) {
        let Some(client) = self.client else {
            return;
        };
        let Some(reach) = clipboard::reach(&self.authority) else {
            return;
        };
        let activity = Activity::default();
        let recipient = Recipient {
            outbox: Arc::clone(outbox),
            activity: activity.clone(),
            reach,
        };
        if self.tx.send(Msg::Frames { client, recipient }).is_ok() {
            self.activity = Some(activity);
        }
    }

    fn outbox(&self, method: &str) -> Result<Arc<Outbox>, ErrorObject> {
        match &self.out {
            Out::Frames(outbox) => Ok(Arc::clone(outbox)),
            Out::Lines(_) => Err(ErrorObject::new(
                ErrorCode::MethodNotFound,
                format!("{method} needs a connection that asked for frames in the handshake"),
            )),
        }
    }

    /// Asks the main loop for a running block's pane, resolving the target
    /// within `reach`.
    fn lookup(&self, target: String, reach: Reach) -> Result<PaneAccess, ErrorObject> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.tx
            .send(Msg::Lookup {
                target,
                reach,
                cutoff: self.cutoff.clone(),
                reply,
            })
            .map_err(|_| shutting_down())?;
        answer.recv().map_err(|_| shutting_down())?
    }

    fn subscribe(&mut self, p: proto_block::SubscribeParams, reach: Reach) -> CallResult {
        let outbox = self.outbox(proto_block::Subscribe::NAME)?;
        self.prune_closed();
        let PaneAccess {
            block,
            session,
            tap,
            input,
            reader,
        } = self.lookup(p.block, reach)?;
        if let Some(name) = &p.input_stream
            && !proto_block::input_stream_ok(name)
        {
            return Err(ErrorObject::new(
                ErrorCode::InvalidParams,
                "input_stream must be 1 to 64 ASCII letters, digits, - and _",
            ));
        }
        if self.subs.values().any(|s| s.block == block) {
            return Err(ErrorObject::new(
                ErrorCode::InvalidParams,
                format!("this connection already streams {block}"),
            ));
        }
        let pane = u32::try_from(self.next_handle)
            .ok()
            .and_then(PaneHandle::new)
            .ok_or_else(|| {
                ErrorObject::new(
                    ErrorCode::InternalError,
                    "this connection has used up its pane handles",
                )
            })?;
        // Room for the pane's snapshot and output before the tap can send
        // any; it stays held back until the response is queued.
        outbox.add_pane(pane, Some(lag_snapshotter(&tap, &reader)));
        let lines = p
            .scrollback
            .unwrap_or(proto_block::DEFAULT_SNAPSHOT_SCROLLBACK) as usize;
        let resume = p.resume;
        // On the pane thread, so the snapshot and the output after it meet
        // at one offset.
        let attached = {
            let (tap, outbox) = (Arc::clone(&tap), Arc::clone(&outbox));
            reader.at_offset(move |_, term| {
                tap.attach(&outbox, pane, resume, || snapshot(term, lines))
            })
        };
        let attached = match attached {
            Ok(Ok(a)) => a,
            failed => {
                // The client never learns this handle, so it can be given
                // out again.
                outbox.remove_pane(pane);
                return Err(match failed {
                    Ok(Err(AttachError::Ahead { offset })) => ErrorObject::new(
                        ErrorCode::InvalidParams,
                        format!(
                            "can't resume {block} from {}: its output is at {offset}",
                            resume.unwrap_or_default()
                        ),
                    ),
                    _ => not_running(block),
                });
            }
        };
        let Attached { offset, snapshot } = attached;
        let input_offset = p
            .input_stream
            .as_deref()
            .map_or(0, |name| input.stream_offset(name));
        self.next_handle += 1;
        self.subs.insert(
            pane,
            Sub {
                block,
                session,
                input_refused: false,
                tap,
                input,
                input_stream: p.input_stream,
                input_offset,
            },
        );
        self.start_after_reply = Some(pane);
        to_value(proto_block::SubscribeResult {
            block: block.to_string(),
            pane: pane.get(),
            offset,
            snapshot,
            input_offset,
        })
    }

    fn scrollback(&self, p: proto_block::ScrollbackParams, reach: Reach) -> CallResult {
        if p.count > proto_block::MAX_SCROLLBACK_READ {
            return Err(ErrorObject::new(
                ErrorCode::InvalidParams,
                format!(
                    "count is {}, more than {}",
                    p.count,
                    proto_block::MAX_SCROLLBACK_READ
                ),
            ));
        }
        let PaneAccess { block, reader, .. } = self.lookup(p.block, reach)?;
        let start = p.start as usize;
        let read = reader
            .scrollback_vt(
                start..start.saturating_add(p.count as usize),
                proto_block::MAX_SCROLLBACK_VT,
            )
            .map_err(|_| not_running(block))?;
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        to_value(proto_block::ScrollbackResult {
            offset: read.offset,
            scrollback: count(read.scrollback_len),
            start: count(read.start),
            lines: count(read.lines),
            vt: String::from_utf8_lossy(&read.vt).into_owned(),
        })
    }

    fn capture(&self, p: proto_block::CaptureParams, reach: Reach) -> CallResult {
        let PaneAccess { block, reader, .. } = self.lookup(p.block, reach)?;
        let want = p.scrollback.unwrap_or(0) as usize;
        let c = reader
            .at_offset(move |offset, term| capture(offset, term, want))
            .map_err(|_| not_running(block))?;
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        to_value(proto_block::CaptureResult {
            block: block.to_string(),
            offset: c.offset,
            cols: c.cols,
            rows: c.rows,
            scrollback: count(c.scrollback),
            lines: count(c.lines),
            text: c.text,
        })
    }

    fn send_text(&self, p: proto_block::SendTextParams, reach: Reach) -> CallResult {
        if p.text.len() > proto_block::MAX_SEND {
            return Err(ErrorObject::new(
                ErrorCode::InvalidParams,
                format!(
                    "text is {} bytes, more than {}",
                    p.text.len(),
                    proto_block::MAX_SEND
                ),
            ));
        }
        let PaneAccess { block, input, .. } = self.lookup(p.block, reach)?;
        match input.write(p.text.into_bytes()) {
            Ok(()) => to_value(proto_block::SendTextResult {
                block: block.to_string(),
            }),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(ErrorObject::new(
                ErrorCode::InternalError,
                format!("the program in {block} isn't reading its input; nothing was typed"),
            )),
            Err(_) => Err(not_running(block)),
        }
    }

    fn events_subscribe(&mut self, p: proto_events::SubscribeParams, reach: Reach) -> CallResult {
        let outbox = self.outbox(proto_events::Subscribe::NAME)?;
        if self.feeds.len() >= proto_events::MAX_SUBSCRIPTIONS {
            return Err(ErrorObject::new(
                ErrorCode::InvalidParams,
                format!(
                    "this connection already has {} event subscriptions",
                    proto_events::MAX_SUBSCRIPTIONS
                ),
            ));
        }
        let id = self.next_feed;
        let Some(next) = id.checked_add(1) else {
            return Err(ErrorObject::new(
                ErrorCode::InternalError,
                "this connection has used up its event subscription numbers",
            ));
        };
        let (reply, answer) = mpsc::sync_channel(1);
        self.tx
            .send(Msg::Subscribe {
                params: p,
                reach,
                cutoff: self.cutoff.clone(),
                reply,
            })
            .map_err(|_| shutting_down())?;
        let NewFeed {
            subscription,
            session,
            block,
            grant,
        } = answer.recv().map_err(|_| shutting_down())??;
        self.next_feed = next;
        self.feeds.insert(id);
        outbox.add_event_sub(id);
        self.feed_after_reply = Some((id, subscription, grant));
        to_value(proto_events::SubscribeResult {
            subscription: id,
            session: session.map(|s| s.to_string()),
            block: block.map(|b| b.to_string()),
        })
    }

    fn events_unsubscribe(&mut self, p: proto_events::UnsubscribeParams) -> CallResult {
        let outbox = self.outbox(proto_events::Unsubscribe::NAME)?;
        if !self.feeds.remove(&p.subscription) {
            return Err(ErrorObject::new(
                ErrorCode::InvalidParams,
                format!(
                    "no event subscription {} on this connection",
                    p.subscription
                ),
            ));
        }
        // Its queued notifications go, and no more are queued: none goes
        // out after this response. The forwarder sees that and stops.
        outbox.remove_event_sub(p.subscription);
        to_value(proto_events::UnsubscribeResult {})
    }

    fn unsubscribe(&mut self, p: proto_block::UnsubscribeParams) -> CallResult {
        let outbox = self.outbox(proto_block::Unsubscribe::NAME)?;
        self.prune_closed();
        let sub = PaneHandle::new(p.pane).and_then(|pane| Some((pane, self.subs.remove(&pane)?)));
        let Some((pane, sub)) = sub else {
            let message = match PaneHandle::new(p.pane) {
                Some(pane) if self.given_out(pane) => {
                    format!("pane handle {pane} is retired (unsubscribed, or its block closed)")
                }
                _ => format!("no subscription has pane handle {}", p.pane),
            };
            return Err(ErrorObject::new(ErrorCode::InvalidParams, message));
        };
        // Output the writer already took goes out before this response;
        // nothing for the handle comes after it.
        sub.tap.unsubscribe(&outbox, pane);
        outbox.remove_pane(pane);
        if let Some(retired) = &self.retired {
            retired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(pane);
        }
        to_value(proto_block::UnsubscribeResult {})
    }

    /// Forgets subscriptions whose block closed: their handles are retired
    /// (the server sends, or has sent, a closed frame for each).
    fn prune_closed(&mut self) {
        self.subs.retain(|_, sub| !sub.tap.is_closed());
    }

    fn unsubscribe_all(&mut self, outbox: &Outbox) {
        for (pane, sub) in self.subs.drain() {
            sub.tap.unsubscribe(outbox, pane);
        }
    }

    fn frame(&mut self, frame: Frame) -> Step {
        if self.cutoff.is_cut() {
            return Step::Close;
        }
        match frame {
            Frame::Control(text) => self.message(&text),
            Frame::Input { pane, offset, data } => self.input(pane, offset, data),
            Frame::Ack { pane, acked, seq } => self.ack(pane, acked, seq),
            Frame::Viewport { size, user } => self.viewport(size, user),
            Frame::Output { .. }
            | Frame::Snapshot { .. }
            | Frame::Closed { .. }
            | Frame::Resized { .. }
            | Frame::InputAck { .. } => self.protocol_error(
                ErrorCode::InvalidRequest,
                format!("{} frames come from the server", frame.frame_type()),
            ),
        }
    }

    /// Whether `pane` was ever given out on this connection. A frame for a
    /// handle that was, but has no subscription now, is late (the handle was
    /// retired), not wrong.
    fn given_out(&self, pane: PaneHandle) -> bool {
        u64::from(pane.get()) < self.next_handle
    }

    fn input(&mut self, pane: PaneHandle, offset: u64, data: Vec<u8>) -> Step {
        if self.subs.get(&pane).is_some_and(|sub| sub.tap.is_closed()) {
            self.subs.remove(&pane);
        }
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
        let end = sub.input_offset;
        // The scope must allow input, and a per-session grant only to its
        // session (the subscribe checked reading it, not writing to it).
        let allowed = match self.authority.permit(methods::INPUT_FRAME_ACCESS, "input") {
            Ok(Reach::All) => Ok(()),
            Ok(Reach::Session(id)) if *sub.session.as_uuid().as_bytes() == id.0 => Ok(()),
            Ok(Reach::Session(_)) => Err(ErrorObject::new(
                ErrorCode::PermissionDenied,
                format!("this device's session grant doesn't reach pane {pane}"),
            )),
            Err(e) => Err(e),
        };
        if let Err(e) = allowed {
            // Dropped, not a protocol error: a viewer that sends a key
            // stays attached. Told once per pane, and acked as refused.
            if let Some(name) = &sub.input_stream {
                sub.input.skip_stream(name, end);
            }
            let tell = !std::mem::replace(&mut sub.input_refused, true);
            if tell {
                let _ = self.send(&Response::error(None, e));
            }
            self.input_ack(pane, end, InputOutcome::Refused);
            return Step::Continue;
        }
        if let Some(activity) = &self.activity {
            activity.touch();
        }
        if let (Some(client), Some(latest)) = (self.client, &self.latest) {
            let known = *latest.lock().unwrap_or_else(|e| e.into_inner()) == Some(client);
            if !known {
                let _ = self.tx.send(Msg::Touch {
                    client,
                    cutoff: self.cutoff.clone(),
                });
            }
        }
        let written = match &sub.input_stream {
            Some(name) => sub.input.write_stream(name, offset, data),
            None => sub.input.write(data),
        };
        let outcome = match written {
            Ok(()) => InputOutcome::Taken,
            // The program isn't reading its input; the spec lets the server
            // drop it. Or the block is closing, and its closed frame is on
            // the way.
            Err(_) => InputOutcome::Dropped,
        };
        self.input_ack(pane, end, outcome);
        // The echo, and whatever else the input brings, shouldn't wait for
        // coalescing.
        if let Out::Frames(outbox) = &self.out {
            outbox.typed(pane);
        }
        Step::Continue
    }

    /// Tells the client what became of its input to `pane` up to input
    /// offset `offset`. It goes with the control frames, ahead of output.
    fn input_ack(&self, pane: PaneHandle, offset: u64, outcome: InputOutcome) {
        if let Out::Frames(outbox) = &self.out {
            let frame = Frame::InputAck {
                pane,
                offset,
                outcome,
            };
            if let Ok(bytes) = frame.to_bytes() {
                outbox.push_control(bytes);
            }
        }
    }

    /// A viewport frame: the client's viewport for the size policy. Needs a
    /// scope that may send input; a refused one is dropped, as refused
    /// input is, and the client told once.
    fn viewport(&mut self, size: Option<methods::session::CellSize>, user: bool) -> Step {
        if let Err(e) = self
            .authority
            .permit(methods::VIEWPORT_FRAME_ACCESS, "a viewport frame")
        {
            if !std::mem::replace(&mut self.viewport_refused, true) {
                let _ = self.send(&Response::error(None, e));
            }
            return Step::Continue;
        }
        let Some(client) = self.client else {
            return Step::Continue;
        };
        let cause = if user {
            SizeCause::User
        } else {
            SizeCause::Automatic
        };
        let size = size.map(|s| Size::new(s.cols, s.rows));
        let _ = self.tx.send(Msg::Viewport {
            client,
            size,
            cause,
            cutoff: self.cutoff.clone(),
        });
        Step::Continue
    }

    fn ack(&mut self, pane: PaneHandle, acked: frame::FrameType, seq: u64) -> Step {
        if !self.given_out(pane) {
            return self.unknown_handle(pane);
        }
        // Every scope may read, so this passes for any handle the
        // connection was given; checked all the same, as every call is.
        if let Err(e) = self
            .authority
            .permit(methods::ACK_FRAME_ACCESS, "an ack frame")
        {
            return self.protocol_error(e.code, e.message);
        }
        let Out::Frames(outbox) = &self.out else {
            unreachable!("frames are only read after switching")
        };
        // The outbox times the ack and adjusts the pane's window.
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

    /// Answers a call. A client that has closed the connection doesn't get
    /// the answer, but what it sent after the call still counts: the
    /// connection goes on to the end of that.
    fn reply(&mut self, response: Response) -> Step {
        match self.send(&response) {
            Ok(()) => Step::Continue,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Step::Close,
            Err(_) => Step::Continue,
        }
    }

    /// Fails with [`io::ErrorKind::InvalidData`] if the response can't be
    /// put in a message, and otherwise only if the client can't be reached.
    fn send(&mut self, response: &Response) -> io::Result<()> {
        let invalid = |e| io::Error::new(io::ErrorKind::InvalidData, e);
        let mut text = serde_json::to_vec(response).map_err(|e| invalid(e.to_string()))?;
        match &mut self.out {
            Out::Lines(writer) => {
                text.push(b'\n');
                writer.write_all(&text)?;
                writer.flush()
            }
            Out::Frames(outbox) => {
                let text = String::from_utf8(text).expect("JSON is UTF-8");
                let frame = Frame::Control(text).to_bytes().map_err(|e| {
                    log(format_args!("cannot send a response: {e}"));
                    invalid(e.to_string())
                })?;
                if outbox.push_control(frame) {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "the connection is closing",
                    ))
                }
            }
        }
    }
}

/// Asks `reader`'s pane thread for a snapshot-on-lag: the screen only, no
/// scrollback (the client reads what it skipped with `block.scrollback`).
fn lag_snapshotter(tap: &Arc<Tap>, reader: &PaneReader) -> Snapshotter {
    let (tap, reader) = (Arc::clone(tap), reader.clone());
    Arc::new(move |request| {
        let tap = Arc::clone(&tap);
        reader.post_at_offset(move |fed, term| {
            tap.lag_snapshot(request, fed, || snapshot(term, 0));
        });
    })
}

/// What `block.capture` read.
struct Captured {
    offset: u64,
    cols: u16,
    rows: u16,
    scrollback: usize,
    lines: usize,
    text: String,
}

/// The screen and up to `want` newest lines of scrollback as text, within
/// [`proto_block::MAX_CAPTURE_TEXT`]. Runs on the pane thread.
fn capture(offset: u64, term: &dyn baud_vt::Terminal, want: usize) -> Captured {
    let snap = term.snapshot();
    let mut screen = String::new();
    for row in &snap.rows {
        push_row(&mut screen, row);
    }
    // Blank rows at the bottom don't count; the last line still ends with
    // a newline.
    screen.truncate(screen.trim_end_matches('\n').len());
    if !screen.is_empty() {
        screen.push('\n');
    }
    let fit = json_fit(&screen, proto_block::MAX_CAPTURE_TEXT);
    screen.truncate(fit);
    let scrollback = term.scrollback_len();
    let first = scrollback - want.min(scrollback);
    let mut budget = proto_block::MAX_CAPTURE_TEXT - json_len(&screen);
    // Newest first, a chunk at a time, until the budget runs out: a large
    // `want` reads only what fits.
    const CHUNK: usize = 256;
    let mut pieces = Vec::new();
    let mut end = scrollback;
    'read: while end > first {
        let start = end.saturating_sub(CHUNK).max(first);
        for row in term.scrollback(start..end).iter().rev() {
            let mut piece = String::new();
            push_row(&mut piece, row);
            let len = json_len(&piece);
            if len > budget {
                break 'read;
            }
            budget -= len;
            pieces.push(piece);
        }
        end = start;
    }
    let lines = pieces.len();
    let mut text: String = pieces.into_iter().rev().collect();
    text.push_str(&screen);
    Captured {
        offset,
        cols: snap.size.cols,
        rows: snap.size.rows,
        scrollback,
        lines,
        text,
    }
}

/// The bytes a character takes inside a JSON string as serde_json writes
/// it: two for `"`, `\\` and the short escapes, six for other controls.
fn json_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// The bytes `s` takes inside a JSON string, quotes not counted.
fn json_len(s: &str) -> usize {
    s.chars().map(json_char_len).sum()
}

/// The longest prefix of `s`, in bytes, that takes at most `budget` bytes
/// inside a JSON string.
fn json_fit(s: &str, budget: usize) -> usize {
    let mut used = 0;
    for (i, c) in s.char_indices() {
        used += json_char_len(c);
        if used > budget {
            return i;
        }
    }
    s.len()
}

/// Appends a row's text: trailing blanks removed and a newline, unless it
/// soft-wraps into the next row, which then carries on its line.
fn push_row(out: &mut String, row: &baud_vt::Row) {
    if row.wrapped {
        for cell in &row.cells {
            match (cell.width, cell.text.is_empty()) {
                (0, _) => {}
                (_, true) => out.push(' '),
                (_, false) => out.push_str(&cell.text),
            }
        }
    } else {
        out.push_str(&row.text());
        out.push('\n');
    }
}

/// A snapshot's data: its header, then the terminal as VT bytes with up to
/// `lines` lines of scrollback.
fn snapshot(term: &dyn baud_vt::Terminal, lines: usize) -> Vec<u8> {
    let replay = term.replay(lines);
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let header = SnapshotHeader {
        cols: replay.size.cols,
        rows: replay.size.rows,
        lines: count(replay.scrollback_lines),
        scrollback: count(replay.scrollback_len),
    };
    let mut data = header.to_bytes().to_vec();
    data.extend_from_slice(&replay.bytes);
    data
}

fn to_value<T: serde::Serialize>(value: T) -> CallResult {
    serde_json::to_value(value)
        .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))
}

fn shutting_down() -> ErrorObject {
    ErrorObject::new(ErrorCode::InternalError, "the server is shutting down")
}

#[cfg(test)]
mod tests {
    use super::{json_fit, json_len};

    #[test]
    fn json_len_matches_serde_json() {
        for s in [
            "",
            "plain",
            "line\nquote\" back\\slash\ttab\r",
            "\u{1b}[31m\u{0}\u{7f}\u{8}\u{c}",
            "é→😀\u{9b}\u{2028}",
        ] {
            let encoded = serde_json::to_string(s).unwrap();
            assert_eq!(json_len(s), encoded.len() - 2, "{s:?}");
        }
    }

    #[test]
    fn json_fit_cuts_on_a_char_within_the_budget() {
        let s = "a\nb\u{1b}é";
        // a=1, \n=2, b=1, ESC=6, é=2
        assert_eq!(json_fit(s, 0), 0);
        assert_eq!(json_fit(s, 2), 1);
        assert_eq!(json_fit(s, 3), 2);
        assert_eq!(json_fit(s, 9), 3);
        assert_eq!(json_fit(s, 10), 4);
        assert_eq!(json_fit(s, 11), 4);
        assert_eq!(json_fit(s, 12), s.len());
        let fit = json_fit(s, 11);
        assert!(json_len(&s[..fit]) <= 11);
    }
}
