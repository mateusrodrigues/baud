//! A client's logic, without I/O or a clock.
//!
//! The [`Engine`] knows one server: its sessions, program status, a
//! terminal for every pane the shell watches, the calls waiting for an
//! answer. Whoever drives it (the [`Client`](crate::client::Client), a test)
//! tells it the time and what happened on the connection, passes on the
//! shell's requests, and takes from it the frames to send, the events for
//! the shell, and when to dial.
//!
//! # A lost connection
//!
//! Panes keep their last screen, and input typed meanwhile is held. On the
//! next connection the engine attaches to the same session and subscribes
//! to the same panes, each from the output offset its terminal is at, so
//! one that missed little carries on without a snapshot; then it sends the
//! input it held, in order. Program status, titles and directories stay
//! as they were until that connection's `session.list` brings them up to
//! date.
//!
//! That is only right if the panes still run the same programs. The server
//! says which run of it this is (`instance` in the handshake): if it
//! restarted, every pane takes a snapshot, and held input is thrown away
//! ([`Event::InputDiscarded`]) rather than typed into whatever runs there
//! now. The same happens to held input once the client is offline: by
//! then the person has moved on, and a late "y" can do harm.
//!
//! Input sent just before the loss may not have reached the server. Each
//! watch names an input stream when it subscribes, so the server says how
//! much of it it had dealt with, and the engine sends again only the rest,
//! ahead of what it held; the server's input acks let it forget the rest
//! meanwhile. If the server forgot the stream, nothing goes again
//! ([`Event::InputDiscarded`]): typing something twice is worse than
//! losing it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use baud_proto::frame::{Frame, InputOutcome, PaneHandle};
use baud_proto::methods::block::{self, SubscribeResult};
use baud_proto::methods::client::{
    HostKeyRotated, HostKeyRotatedParams, PairingEnded, PairingEndedParams, SetClipboard,
    SetClipboardParams,
};
use baud_proto::methods::session::{
    Attach, AttachParams, CellSize, Detach, SessionInfo, SessionList,
};
use baud_proto::methods::{HelloResult, Method, NoParams, ServerNotification, events};
use baud_proto::{ErrorCode, ErrorObject, Id, Message, Notification, Outcome, Request, Response};
use baud_vt::{
    Config, DefaultTerminal, InputModes, Key, KeyAction, KeyEvent, Mods, MouseAction, MouseButton,
    MouseEvent, SelectBy, Size, StyledScreen, Terminal, ViewPoint,
};
use serde_json::Value;

use crate::connection::{Connection, ConnectionState, DialError, RetryPolicy};
use crate::ids::{BlockId, SessionId, WindowId};
use crate::pane::{Applied, PaneStream, Unacked, Update};
use crate::session::{Change, Session, SessionModel};
use crate::status::{
    App, IdPath, Kind, Notifier, NotifyAction, NotifyPolicy, StatusChange, StatusModel,
    StatusRecord, StatusState, StatusUpdate, ViewTracker,
};

/// How much input a pane holds while it can't be sent, about, in bytes.
/// Typing never gets there; a large paste is refused.
pub const MAX_HELD_INPUT: usize = 64 * 1024;

/// What a held key counts for, beyond its text.
const HELD_KEY: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineConfig {
    pub retry: RetryPolicy,
    /// Lines of scrollback each pane's terminal keeps.
    pub scrollback_lines: usize,
    /// Lines of scrollback asked for with a pane's snapshot. None by
    /// default: on a slow link they would hold up the screen. A client of
    /// the local socket can ask for all it keeps.
    pub snapshot_scrollback: u32,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            scrollback_lines: Config::default().scrollback_lines,
            snapshot_scrollback: block::DEFAULT_SNAPSHOT_SCROLLBACK,
        }
    }
}

/// Something typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Key(KeyEvent),
    Paste(String),
    /// Bytes for the program as they are.
    Raw(Vec<u8>),
}

impl Input {
    /// Whether the person would miss it: not a key let go, nor a modifier
    /// by itself, which only some programs hear of, nor a step of a
    /// composition, whose text comes on its own.
    pub(crate) fn is_typing(&self) -> bool {
        match self {
            Input::Key(k) => k.action != KeyAction::Release && !k.key.is_modifier() && !k.composing,
            Input::Paste(_) | Input::Raw(_) => true,
        }
    }

    fn held_size(&self) -> usize {
        match self {
            Input::Key(k) => HELD_KEY + k.text.len(),
            Input::Paste(s) => s.len(),
            Input::Raw(b) => b.len(),
        }
    }
}

/// Why input went nowhere. The shell says so, and never as if it had been
/// typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// There is no connection, and hasn't been for a while.
    Offline,
    /// The pane already holds as much as it can until the connection is
    /// back.
    Full,
    /// This device may only watch.
    ReadOnly,
    /// The pane has no program to type to: it isn't running, its block
    /// closed, or the pane isn't watched.
    NoProgram,
}

/// How a watched pane is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneState {
    /// Waiting for its first screen: it has no terminal yet.
    Opening,
    /// Its terminal follows the program.
    Live,
    /// Its terminal shows an old screen, since this time: the server
    /// skipped output this client was too slow for and is sending the
    /// screen as it is now, or the connection was lost.
    CatchingUp { since: Duration },
    /// Its block has no program (the server restarted and didn't resume
    /// it). It goes live if it gets one.
    NotRunning,
    /// Its block closed. A terminal it had keeps the last screen until the
    /// shell stops watching.
    Closed,
    /// The server refused it, for this reason. Tried again on the next
    /// connection.
    Failed(String),
}

/// Something the shell should know.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Connection(ConnectionState),
    /// The sessions changed: all of them, as they are now.
    Sessions(Arc<[Session]>),
    /// This client is attached to another session, or to none: it
    /// detached, or the session closed.
    Attached(Option<SessionId>),
    /// The server couldn't attach it as asked.
    AttachFailed(ErrorObject),
    /// A block's program status changed: for badges.
    Status(StatusUpdate),
    /// Show a desktop notification or take one down
    /// ([`Engine::set_notify`]).
    Notify(NotifyAction),
    Pane {
        block: BlockId,
        state: PaneState,
    },
    /// There is something new to draw in the pane. Sent once, and again
    /// only after the shell has looked ([`Engine::pane`]).
    PaneChanged(BlockId),
    /// The block's program exited; the block closes next.
    Exited {
        block: BlockId,
        code: Option<i32>,
        signal: Option<i32>,
    },
    /// A program wrote to the clipboard, and this is the client to put it
    /// there.
    SetClipboard(SetClipboardParams),
    /// The server's host key changed. Check it with
    /// `baud_transport::rotation` before trusting the new one.
    HostKeyRotated(HostKeyRotatedParams),
    /// The pairing this client opened with `devices.pair` is over. One that
    /// ended with the connection isn't told of: see
    /// [`Connection`](Self::Connection).
    PairingEnded(PairingEndedParams),
    InputRefused {
        block: BlockId,
        why: Refused,
    },
    /// Input that was held for the pane won't be sent (see the module
    /// docs).
    InputDiscarded {
        block: BlockId,
        /// How many keys and pastes.
        count: usize,
    },
    /// The server reported an error about something other than a call: it
    /// refused input this device may not send, say, or is about to close
    /// the connection.
    ServerError(ErrorObject),
}

/// Why a call has no result.
#[derive(Clone, Debug, PartialEq)]
pub enum CallError {
    /// There was no connection, or it was lost before the answer came: the
    /// call may or may not have happened.
    Disconnected,
    Server(ErrorObject),
    /// The answer doesn't fit the method's result.
    BadAnswer(String),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::Disconnected => f.write_str("not connected to the server"),
            CallError::Server(e) => write!(f, "{} ({})", e.message, e.code.name()),
            CallError::BadAnswer(e) => write!(f, "the server's answer makes no sense: {e}"),
        }
    }
}

impl std::error::Error for CallError {}

/// A watched pane, to draw it.
pub struct PaneView<'a> {
    pub state: &'a PaneState,
    /// `None` until the first screen comes.
    pub terminal: Option<&'a DefaultTerminal>,
    /// Who gets the mouse, and how a paste should be handled.
    pub modes: InputModes,
    /// Lines of scrollback the server had at the last snapshot that the
    /// terminal doesn't: `block.scrollback` reads them.
    pub older_lines: u32,
}

type Answer = Box<dyn FnOnce(Result<Value, CallError>)>;

/// What to do with a call's answer.
enum Pending {
    Events,
    List,
    Attach {
        number: u64,
    },
    Subscribe {
        block: BlockId,
        number: u64,
        resumed: bool,
    },
    MarkViewed(BlockId),
    /// Only whether it failed matters, and not much.
    Ignored,
    Caller(Answer),
}

struct Pane {
    /// Tells this watch of the block from an earlier one, whose answers
    /// may still come.
    number: u64,
    state: PaneState,
    terminal: Option<DefaultTerminal>,
    /// The output offset `terminal` is at, while it has every byte up to
    /// there: where to resume.
    resume: Option<u64>,
    older_lines: u32,
    /// The subscription on this connection.
    stream: Option<PaneStream>,
    /// `block.subscribe` is waiting for its answer.
    subscribing: bool,
    /// Its program started while it was, so if the answer is that there is
    /// none, that is old news.
    restarted: bool,
    /// Whether input can go out: subscribed, and the terminal knows the
    /// program's modes.
    ready: bool,
    held: VecDeque<Input>,
    held_size: usize,
    /// Names the input of this watch to the server, so input sent on a
    /// connection that dropped goes again only where it didn't arrive.
    input_stream: String,
    /// Input the last subscription sent that the server hadn't acked.
    unacked: Unacked,
    /// Whether the pane has focus, and what the program was told.
    focus: Option<bool>,
    focus_sent: Option<bool>,
    /// `PaneChanged` went out and the shell hasn't looked since.
    announced: bool,
}

pub struct Engine {
    config: EngineConfig,
    now: Duration,
    connection: Connection,
    /// The state the shell was last told.
    told: ConnectionState,
    /// What the last server said in its handshake.
    hello: Option<HelloResult>,
    /// The size to show windows in, once the shell gave one.
    viewport: Option<Option<CellSize>>,
    /// The session to be attached to: an ID, once the server gave it.
    target: Option<String>,
    attached: Option<SessionId>,
    /// The attach whose answer counts.
    attaching: Option<u64>,
    sessions: SessionModel,
    /// A `session.list` is waiting for its answer, and whether the
    /// sessions changed since it was sent.
    listing: bool,
    stale: bool,
    status: StatusModel,
    notifier: Option<Notifier>,
    view: ViewTracker,
    /// The `seq` of the last status event that changed each record on
    /// this connection: a list from before it doesn't undo it.
    status_seq: HashMap<BlockId, HashMap<IdPath, u64>>,
    /// What this engine's input stream names start with: random, so they
    /// don't meet another client's.
    input_prefix: String,
    /// The newest list's `event_seq` on this connection: events at or below
    /// it are in it already.
    listed_seq: u64,
    panes: HashMap<BlockId, Pane>,
    handles: HashMap<PaneHandle, BlockId>,
    pending: HashMap<i64, Pending>,
    next_call: i64,
    /// Numbers watches and attaches.
    next_number: u64,
    out: Vec<Frame>,
    events: Vec<Event>,
}

/// The server broke the protocol: the connection can't go on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolError(pub String);

impl Engine {
    pub fn new(config: EngineConfig) -> Self {
        let connection = Connection::new(config.retry);
        Self {
            config,
            now: Duration::ZERO,
            told: connection.state().clone(),
            connection,
            hello: None,
            viewport: None,
            target: None,
            attached: None,
            attaching: None,
            sessions: SessionModel::default(),
            listing: false,
            stale: false,
            status: StatusModel::new(),
            notifier: None,
            view: ViewTracker::default(),
            status_seq: HashMap::new(),
            input_prefix: random_name(),
            listed_seq: 0,
            panes: HashMap::new(),
            handles: HashMap::new(),
            pending: HashMap::new(),
            next_call: 1,
            next_number: 1,
            out: Vec::new(),
            events: Vec::new(),
        }
    }

    // ---- For the driver ----

    /// It is `now` (since any fixed origin). Call it before anything else
    /// that happens, and at [`deadline`](Self::deadline).
    pub fn advance(&mut self, now: Duration) {
        self.now = self.now.max(now);
        self.connection.tick(self.now);
        self.connection_changed();
        self.mark_viewed();
    }

    /// When to call [`advance`](Self::advance) and
    /// [`should_dial`](Self::should_dial) next, if nothing else happens.
    pub fn deadline(&self) -> Option<Duration> {
        let viewed = self.view.deadline().filter(|_| self.is_connected());
        self.connection.deadline().into_iter().chain(viewed).min()
    }

    /// Whether to dial now. After a yes, the driver reports
    /// [`connected`](Self::connected) or [`dial_failed`](Self::dial_failed).
    pub fn should_dial(&mut self) -> bool {
        self.connection.should_dial(self.now)
    }

    pub fn dial_failed(&mut self, e: DialError) {
        self.connection.failed(self.now, e);
        self.connection_changed();
    }

    /// A connection is up, past its handshake.
    pub fn connected(&mut self, hello: HelloResult) {
        self.connection.connected(self.now);
        self.connection_changed();
        let same_run = |old: &HelloResult| old.instance.is_some() && old.instance == hello.instance;
        let restarted = self.hello.as_ref().is_some_and(|old| !same_run(old));
        self.hello = Some(hello);
        if restarted {
            self.sessions.forget_programs();
            // What the programs of the last run reported is over with them.
            let gone = self.status.clear();
            self.status_changed(gone);
            let blocks: Vec<BlockId> = self.panes.keys().cloned().collect();
            for block in blocks {
                self.discard_held(&block);
                if let Some(p) = self.panes.get_mut(&block) {
                    p.resume = None;
                    p.focus_sent = None;
                }
            }
        }
        // The size first, so attaching doesn't resize the windows twice.
        if let Some(size) = self.viewport {
            self.send_viewport(size, false);
        }
        // Then events before the list: nothing falls between them. Event
        // numbers are compared within one connection only.
        self.status_seq.clear();
        self.listed_seq = 0;
        self.send::<events::Subscribe>(&events::SubscribeParams::default(), Pending::Events);
        self.refresh();
        self.send_attach();
        let blocks: Vec<BlockId> = self.panes.keys().cloned().collect();
        for block in blocks {
            self.subscribe(&block);
        }
    }

    /// The connection ended, for `reason`.
    pub fn disconnected(&mut self, reason: String) {
        if !self.connection.is_connected() {
            return;
        }
        self.out.clear();
        self.handles.clear();
        self.listing = false;
        self.stale = false;
        self.connection.lost(self.now, reason);
        self.connection_changed();
        let blocks: Vec<BlockId> = self.panes.keys().cloned().collect();
        for block in blocks {
            let since = self.now;
            let Some(p) = self.panes.get_mut(&block) else {
                continue;
            };
            // Sent again on the next connection, where it didn't arrive.
            if let Some(mut stream) = p.stream.take() {
                p.unacked = stream.take_unacked();
            }
            p.subscribing = false;
            p.restarted = false;
            p.ready = false;
            if p.state == PaneState::Live {
                self.set_state(&block, PaneState::CatchingUp { since });
            }
        }
        // Program status stays as it was: the list when the connection is
        // back brings it up to date.
        for (_, pending) in std::mem::take(&mut self.pending) {
            match pending {
                Pending::Caller(answer) => answer(Err(CallError::Disconnected)),
                // The server may not have heard, and the list won't say
                // anything new that would have it told again.
                Pending::MarkViewed(block) => self.view.report_again(self.now, &block),
                _ => {}
            }
        }
    }

    /// A frame came. On an error the driver ends the connection and calls
    /// [`disconnected`](Self::disconnected).
    pub fn frame(&mut self, frame: Frame) -> Result<(), ProtocolError> {
        if let Frame::Control(text) = frame {
            return self.message(&text);
        }
        let Some(handle) = frame.pane() else {
            return Err(ProtocolError(format!(
                "the server sent a {} frame",
                frame.frame_type()
            )));
        };
        // A pane no longer watched: its frames may still be on their way.
        let Some(block) = self.handles.get(&handle).cloned() else {
            return Ok(());
        };
        let Some(pane) = self.panes.get_mut(&block) else {
            return Ok(());
        };
        let Some(stream) = pane.stream.as_mut() else {
            return Ok(());
        };
        if let Frame::InputAck {
            offset, outcome, ..
        } = frame
        {
            stream
                .input_acked(offset)
                .map_err(|e| ProtocolError(e.to_string()))?;
            // The program's input queue was full: what it held is lost.
            if outcome == InputOutcome::Dropped {
                self.events.push(Event::InputDiscarded { block, count: 1 });
            }
            return Ok(());
        }
        let Applied { update, ack } = stream
            .apply(frame)
            .map_err(|e| ProtocolError(e.to_string()))?;
        let offset = stream.offset();
        match update {
            None => {
                if pane.state == PaneState::Live {
                    let since = self.now;
                    self.set_state(&block, PaneState::CatchingUp { since });
                }
            }
            Some(Update::Snapshot {
                size,
                lines,
                scrollback,
                vt,
            }) => {
                let mut terminal = DefaultTerminal::new(Config {
                    size: Size::new(size.cols, size.rows),
                    scrollback_lines: self.config.scrollback_lines,
                });
                terminal.feed(&vt);
                pane.terminal = Some(terminal);
                pane.older_lines = scrollback.saturating_sub(lines);
                pane.resume = Some(offset);
                self.go_live(&block);
                self.pane_changed(&block);
            }
            Some(Update::Output { data, missed }) => {
                if let Some(t) = &mut pane.terminal {
                    t.feed(&data);
                }
                // With a hole in it, the screen may be wrong: don't build
                // on it next time.
                pane.resume = (missed == 0 && pane.resume.is_some()).then_some(offset);
                self.pane_changed(&block);
            }
            Some(Update::Resized(size)) => {
                if let Some(t) = &mut pane.terminal {
                    t.resize(Size::new(size.cols, size.rows));
                }
                self.pane_changed(&block);
            }
            Some(Update::Closed) => {
                self.handles.remove(&handle);
                self.end(&block, PaneState::Closed);
            }
        }
        self.out.extend(ack);
        Ok(())
    }

    /// The frames to send, in order. None are left over from an earlier
    /// connection.
    pub fn take_frames(&mut self) -> Vec<Frame> {
        std::mem::take(&mut self.out)
    }

    /// What the shell should know, in order.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    // ---- For the shell: reading ----

    pub fn connection(&self) -> &ConnectionState {
        self.connection.state()
    }

    /// What the server said about itself and this connection, last time.
    pub fn hello(&self) -> Option<&HelloResult> {
        self.hello.as_ref()
    }

    pub fn sessions(&self) -> &SessionModel {
        &self.sessions
    }

    pub fn status(&self) -> &StatusModel {
        &self.status
    }

    /// The session this client is attached to. Kept while reconnecting.
    pub fn attached(&self) -> Option<&SessionId> {
        self.attached.as_ref()
    }

    /// A watched pane, to draw it. The next change to it is announced
    /// again.
    pub fn pane(&mut self, block: &BlockId) -> Option<PaneView<'_>> {
        let pane = self.panes.get_mut(block)?;
        pane.announced = false;
        Some(PaneView {
            state: &pane.state,
            modes: pane
                .terminal
                .as_ref()
                .map(|t| t.input_modes())
                .unwrap_or_default(),
            terminal: pane.terminal.as_ref(),
            older_lines: pane.older_lines,
        })
    }

    /// Copies what a person sees in a watched pane, `scroll` lines back
    /// from its screen, into `out` ([`Terminal::styled_screen`], which
    /// needs the terminal mutably, so [`PaneView`] can't). Returns the
    /// pane's input modes, or `None` while it has no terminal. Like
    /// [`pane`](Self::pane), the next change to it is announced again.
    pub fn styled_screen(
        &mut self,
        block: &BlockId,
        scroll: usize,
        out: &mut StyledScreen,
    ) -> Option<InputModes> {
        let pane = self.panes.get_mut(block)?;
        pane.announced = false;
        let terminal = pane.terminal.as_mut()?;
        terminal.styled_screen(scroll, out);
        Some(terminal.input_modes())
    }

    /// The text selected in a watched pane, to copy it
    /// ([`Terminal::selection_text`]).
    pub fn selection_text(&mut self, block: &BlockId) -> Option<String> {
        self.panes
            .get_mut(block)?
            .terminal
            .as_mut()?
            .selection_text()
    }

    // ---- For the shell: doing ----

    /// The person asked to connect now, or the network came back.
    pub fn retry_now(&mut self) {
        self.connection.retry_now(self.now);
        self.connection_changed();
    }

    /// Attaches to a session (an ID, label or position), here and on every
    /// later connection until [`detach`](Self::detach) or the session
    /// closes. The answer is [`Event::Attached`] or
    /// [`Event::AttachFailed`].
    pub fn attach(&mut self, session: impl Into<String>) {
        self.target = Some(session.into());
        if self.connection.is_connected() {
            self.send_attach();
        }
    }

    pub fn detach(&mut self) {
        if self.target.is_some() && self.connection.is_connected() {
            self.send::<Detach>(&NoParams {}, Pending::Ignored);
        }
        self.set_detached();
    }

    /// The space the shell has to show a window, in cells, or `None` while
    /// it shows none. `user` says whether the person resized it, which
    /// makes this the client windows fit, or the system did.
    pub fn set_viewport(&mut self, size: Option<CellSize>, user: bool) {
        let size = size.filter(|s| s.cols > 0 && s.rows > 0);
        self.viewport = Some(size);
        if self.connection.is_connected() {
            self.send_viewport(size, user);
        }
    }

    /// Only a client that may type has a say in the size of a window: the
    /// server refuses the frame from any other.
    fn send_viewport(&mut self, size: Option<CellSize>, user: bool) {
        if !self.read_only() {
            self.out.push(Frame::Viewport { size, user });
        }
    }

    /// Starts following a block: its terminal comes and stays up to date
    /// until [`unwatch`](Self::unwatch). A shell watches the blocks it
    /// shows, not every one there is.
    pub fn watch(&mut self, block: BlockId) {
        if self.panes.contains_key(&block) {
            return;
        }
        let number = self.number();
        self.panes.insert(
            block.clone(),
            Pane {
                number,
                state: PaneState::Opening,
                terminal: None,
                resume: None,
                older_lines: 0,
                stream: None,
                subscribing: false,
                restarted: false,
                ready: false,
                held: VecDeque::new(),
                held_size: 0,
                input_stream: format!("{}-{number}", self.input_prefix),
                unacked: Unacked::default(),
                focus: None,
                focus_sent: None,
                announced: false,
            },
        );
        self.subscribe(&block);
    }

    /// Stops following a block and drops its terminal.
    pub fn unwatch(&mut self, block: &BlockId) {
        self.discard_held(block);
        let Some(stream) = self.panes.remove(block).and_then(|p| p.stream) else {
            // If a subscribe is on its way, its answer finds no pane and
            // undoes it.
            return;
        };
        let handle = stream.handle();
        self.handles.remove(&handle);
        self.unsubscribe(handle);
    }

    /// Types into a pane: sent now, or held until it can be.
    pub fn input(&mut self, block: &BlockId, input: Input) -> Result<(), Refused> {
        self.may_type()?;
        let pane = self.panes.get_mut(block).ok_or(Refused::NoProgram)?;
        match pane.state {
            PaneState::Opening | PaneState::Live | PaneState::CatchingUp { .. } => {}
            PaneState::NotRunning | PaneState::Closed | PaneState::Failed(_) => {
                return Err(Refused::NoProgram);
            }
        }
        if !pane.ready {
            let size = input.held_size();
            if pane.held_size + size > MAX_HELD_INPUT {
                return Err(Refused::Full);
            }
            pane.held_size += size;
            pane.held.push_back(input);
            return Ok(());
        }
        type_into(pane, &input, &mut self.out);
        Ok(())
    }

    /// Whether something the shell did is still on its way to the server:
    /// input it hasn't acked (or that waits for its pane to be ready), or a
    /// call it hasn't answered. Never while there is no connection. A
    /// driver that is closing one waits until this is false, or the last
    /// keys may be lost with it.
    pub fn under_way(&self) -> bool {
        let typed =
            |p: &Pane| !p.held.is_empty() || p.stream.as_ref().is_some_and(PaneStream::has_unacked);
        self.connection.is_connected()
            && (!self.pending.is_empty() || self.panes.values().any(typed))
    }

    /// Hands a mouse event to the pane's program. Returns whether it goes
    /// there: if not, a click is the shell's (to select text), and so is
    /// the wheel (to scroll back). A wheel step is an arrow key to a
    /// full-screen program that takes no mouse. Never held: a click is
    /// about what is on screen now.
    pub fn mouse(&mut self, block: &BlockId, event: &MouseEvent) -> bool {
        if self.may_type().is_err() {
            return false;
        }
        let Some(pane) = self.panes.get_mut(block).filter(|p| p.ready) else {
            return false;
        };
        let (Some(terminal), Some(stream)) = (&mut pane.terminal, &mut pane.stream) else {
            return false;
        };
        let modes = terminal.input_modes();
        let bytes = if modes.mouse {
            terminal.encode_mouse(event)
        } else if modes.alternate_scroll && event.action == MouseAction::Press {
            let key = match event.button {
                Some(MouseButton::WheelUp) => Key::ArrowUp,
                Some(MouseButton::WheelDown) => Key::ArrowDown,
                _ => return false,
            };
            terminal.encode_key(&KeyEvent::press(key, Mods::NONE))
        } else {
            return false;
        };
        self.out.extend(stream.input(&bytes));
        true
    }

    /// The person pressed the pointer on a pane to select text there
    /// ([`Terminal::select`]). The selection is this client's alone, and
    /// comes with the pane's [`styled_screen`](Self::styled_screen). It
    /// goes when a snapshot replaces the terminal.
    pub fn select(&mut self, block: &BlockId, at: ViewPoint, by: SelectBy, rectangular: bool) {
        self.change_selection(block, |t| t.select(at, by, rectangular));
    }

    /// The pointer was dragged to `to` ([`Terminal::extend_selection`]).
    pub fn extend_selection(&mut self, block: &BlockId, to: ViewPoint) {
        self.change_selection(block, |t| {
            t.extend_selection(to);
        });
    }

    /// A Shift+click: moves the end of the selection to `at`, also of one
    /// that is out of view or that nothing is selected in yet, or starts one
    /// there by cell if there is none.
    pub fn extend_or_select(&mut self, block: &BlockId, at: ViewPoint, rectangular: bool) {
        self.change_selection(block, |t| {
            if !t.extend_selection(at) {
                t.select(at, SelectBy::Cell, rectangular);
            }
        });
    }

    pub fn clear_selection(&mut self, block: &BlockId) {
        self.change_selection(block, Terminal::clear_selection);
    }

    fn change_selection(&mut self, block: &BlockId, f: impl FnOnce(&mut DefaultTerminal)) {
        if let Some(t) = self.panes.get_mut(block).and_then(|p| p.terminal.as_mut()) {
            f(t);
            self.pane_changed(block);
        }
    }

    /// The pane got or lost keyboard focus. Its program is told if it
    /// asked.
    pub fn focus(&mut self, block: &BlockId, focused: bool) {
        let allowed = self.may_type().is_ok();
        if let Some(pane) = self.panes.get_mut(block) {
            pane.focus = Some(focused);
            if allowed {
                tell_focus(pane, &mut self.out);
            }
        }
    }

    /// Calls a method. `answer` runs once, on this thread, with the result,
    /// or at once if there is no connection.
    pub fn call<M: Method>(
        &mut self,
        params: &M::Params,
        answer: impl FnOnce(Result<M::Result, CallError>) + 'static,
    ) {
        let params = serde_json::to_value(params).expect("params serialize to JSON");
        self.call_raw(
            M::NAME,
            Some(params),
            Box::new(|r| {
                answer(r.and_then(|v| {
                    serde_json::from_value(v).map_err(|e| CallError::BadAnswer(e.to_string()))
                }));
            }),
        );
    }

    /// [`call`](Self::call) for any method by name, with JSON params and
    /// result.
    pub fn call_raw(&mut self, method: &str, params: Option<Value>, answer: Answer) {
        if !self.connection.is_connected() {
            return answer(Err(CallError::Disconnected));
        }
        self.request(method, params, Pending::Caller(answer));
    }

    /// Tells the shell input was refused, for one that types without
    /// waiting to hear.
    pub(crate) fn report_refused(&mut self, block: BlockId, why: Refused) {
        self.events.push(Event::InputRefused { block, why });
    }

    /// Decides which status changes become desktop notifications, in every
    /// session of the server, by `policy`: they come as
    /// [`Event::Notify`]. `None`, as at first, decides nothing. What
    /// programs said before a policy covered it isn't news.
    ///
    /// An app with several clients of one server turns this on in one of
    /// them, or each notification would come once per client.
    pub fn set_notify(&mut self, policy: Option<NotifyPolicy>) {
        match (policy, &mut self.notifier) {
            (Some(p), Some(n)) => n.set_policy(p, &self.status),
            (Some(p), none) => {
                let mut n = Notifier::default();
                n.set_policy(p, &self.status);
                n.set_viewing(self.view.current().cloned());
                *none = Some(n);
            }
            (None, n) => {
                let gone = n.take().map(|mut n| n.clear());
                self.notify(gone.unwrap_or_default());
            }
        }
    }

    /// The pane the person is looking at: focused, in a visible, active
    /// window; `None` when there is none. It doesn't notify, and once it
    /// has been in view for [`VIEWED_AFTER`](crate::status::VIEWED_AFTER)
    /// the server drops its done and error records.
    pub fn set_viewing(&mut self, block: Option<BlockId>) {
        self.view.set(self.now, block.clone());
        let gone = self.notifier.as_mut().map(|n| n.set_viewing(block));
        self.notify(gone.unwrap_or_default());
    }

    // ---- Calls ----

    fn send<M: Method>(&mut self, params: &M::Params, pending: Pending) {
        let params = serde_json::to_value(params).expect("params serialize to JSON");
        self.request(M::NAME, Some(params), pending);
    }

    fn request(&mut self, method: &str, params: Option<Value>, pending: Pending) {
        let id = self.next_call;
        self.next_call += 1;
        self.pending.insert(id, pending);
        let request = Request {
            jsonrpc: Default::default(),
            id: Id::Number(id),
            method: method.to_owned(),
            params,
        };
        let text = serde_json::to_string(&request).expect("a request serializes to JSON");
        self.out.push(Frame::Control(text));
    }

    fn message(&mut self, text: &str) -> Result<(), ProtocolError> {
        let message = Message::parse(text)
            .map_err(|(_, e)| ProtocolError(format!("a bad message: {}", e.message)))?;
        match message {
            Message::Notification(n) => {
                self.notification(&n);
                Ok(())
            }
            Message::Request(r) => {
                let e = ErrorObject::new(
                    ErrorCode::MethodNotFound,
                    format!("a client has no method {:?}", r.method),
                );
                let text = serde_json::to_string(&Response::error(Some(r.id), e))
                    .expect("a response serializes to JSON");
                self.out.push(Frame::Control(text));
                Ok(())
            }
            Message::Response(Response {
                id: None, outcome, ..
            }) => {
                // About no call. If it is the server giving up on the
                // connection, the end of the stream follows.
                if let Outcome::Error(e) = outcome {
                    self.events.push(Event::ServerError(e));
                }
                Ok(())
            }
            Message::Response(r) => {
                let pending = match r.id {
                    Some(Id::Number(n)) => self.pending.remove(&n),
                    _ => None,
                };
                match pending {
                    Some(p) => self.answered(p, r),
                    None => Err(ProtocolError("an answer to a call never made".into())),
                }
            }
        }
    }

    fn answered(&mut self, pending: Pending, r: Response) -> Result<(), ProtocolError> {
        match pending {
            Pending::Caller(answer) => answer(match r.outcome {
                Outcome::Result(v) => Ok(v),
                Outcome::Error(e) => Err(CallError::Server(e)),
            }),
            // A device that may only watch can't, and needn't hear of it.
            Pending::MarkViewed(_) | Pending::Ignored => {}
            Pending::Events => {
                if let Outcome::Error(e) = r.outcome {
                    self.events.push(Event::ServerError(e));
                }
            }
            Pending::List => {
                let result = r.into_result::<SessionList>();
                self.listing = false;
                let stale = std::mem::take(&mut self.stale);
                match result {
                    Ok(list) => self.listed(list.sessions, !stale, list.event_seq),
                    Err(e) => self.events.push(Event::ServerError(e)),
                }
                if stale {
                    self.refresh();
                }
            }
            Pending::Attach { number } => {
                // Another attach, or a detach, came after it.
                if self.attaching != Some(number) {
                    return Ok(());
                }
                self.attaching = None;
                match r.into_result::<Attach>() {
                    Ok(a) => {
                        let id = SessionId::from(a.session.id);
                        self.target = Some(id.to_string());
                        if self.attached.as_ref() != Some(&id) {
                            self.attached = Some(id.clone());
                            self.events.push(Event::Attached(Some(id)));
                        }
                    }
                    Err(e) => {
                        self.events.push(Event::AttachFailed(e));
                        // The server leaves it where it was, which may be
                        // the session it was attached to before.
                        self.send::<Detach>(&NoParams {}, Pending::Ignored);
                        self.set_detached();
                    }
                }
            }
            Pending::Subscribe {
                block,
                number,
                resumed,
            } => {
                let r = r.into_result::<block::Subscribe>();
                return self.subscribed(block, number, resumed, r);
            }
        }
        Ok(())
    }

    fn notification(&mut self, n: &Notification) {
        match n.method.as_str() {
            events::EventNotification::NAME => {
                // An event of a kind this build doesn't know is skipped, as
                // the spec asks.
                if let Ok(p) = n.server_params::<events::EventNotification>() {
                    self.server_event(p.seq, p.event);
                }
            }
            // What was missed is unknown: read it all again.
            events::Lagged::NAME => self.refresh(),
            SetClipboard::NAME => {
                if let Ok(p) = n.server_params::<SetClipboard>() {
                    self.events.push(Event::SetClipboard(p));
                }
            }
            HostKeyRotated::NAME => {
                if let Ok(p) = n.server_params::<HostKeyRotated>() {
                    self.events.push(Event::HostKeyRotated(p));
                }
            }
            PairingEnded::NAME => {
                if let Ok(p) = n.server_params::<PairingEnded>() {
                    self.events.push(Event::PairingEnded(p));
                }
            }
            _ => {}
        }
    }

    // ---- Sessions and status ----

    /// The event numbered `seq`.
    fn server_event(&mut self, seq: u64, event: events::Event) {
        // What programs reported up to the last list is in it.
        if seq <= self.listed_seq
            && matches!(
                event,
                events::Event::TitleChanged { .. }
                    | events::Event::CwdChanged { .. }
                    | events::Event::StatusChanged { .. }
            )
        {
            return;
        }
        match self.sessions.apply_at(seq, &event) {
            Change::None => {}
            Change::Updated => self.sessions_changed(),
            Change::Stale => self.refresh(),
        }
        // The list under way may be from before this and still come after
        // it: list again then. (Titles aren't in lists.)
        if self.listing
            && matches!(
                event,
                events::Event::LabelChanged { .. }
                    | events::Event::LayoutChanged { .. }
                    | events::Event::FocusChanged { .. }
                    | events::Event::ActiveWindowChanged { .. }
                    | events::Event::WindowOrderChanged { .. }
            )
        {
            self.stale = true;
        }
        match event {
            events::Event::StatusChanged {
                session,
                window,
                block,
                changes,
                ..
            } => {
                let changes: Vec<StatusChange> =
                    changes.into_iter().filter_map(status_change).collect();
                let block = BlockId::from(block);
                let touched = self.status_seq.entry(block.clone()).or_default();
                for c in &changes {
                    touched.insert(c.id.clone(), seq);
                }
                let update = self
                    .status
                    .apply(session.into(), window.into(), block, changes);
                self.status_changed([update]);
            }
            events::Event::BlockMoved {
                block,
                session,
                window,
                ..
            } => {
                let update = self
                    .status
                    .move_block(&block.into(), session.into(), window.into());
                self.status_changed(update);
            }
            events::Event::BlockClosed { block, .. } => {
                let update = self.status.remove_block(&block.into());
                self.status_changed(update);
            }
            events::Event::WindowClosed { window, .. } => {
                let updates = self.status.remove_window(&WindowId::from(window));
                self.status_changed(updates);
            }
            events::Event::SessionClosed { session } => {
                let id = SessionId::from(session);
                let updates = self.status.remove_session(&id);
                self.status_changed(updates);
                if self.attached.as_ref() == Some(&id) {
                    self.attached_closed();
                }
            }
            events::Event::BlockRestarted { block, .. } => {
                let block = BlockId::from(block);
                if let Some(pane) = self.panes.get_mut(&block) {
                    pane.restarted = pane.subscribing;
                    if pane.state == PaneState::NotRunning {
                        self.subscribe(&block);
                    }
                }
            }
            events::Event::ProcessExited {
                block,
                code,
                signal,
                ..
            } => self.events.push(Event::Exited {
                block: block.into(),
                code,
                signal,
            }),
            _ => {}
        }
    }

    /// Lists the sessions again, once the call under way (if any) is
    /// answered.
    fn refresh(&mut self) {
        if self.listing {
            self.stale = true;
        } else {
            self.listing = true;
            self.send::<SessionList>(&NoParams {}, Pending::List);
        }
    }

    /// The sessions as the server listed them, as of event `event_seq`.
    /// `current` says nothing changed since it was asked.
    fn listed(&mut self, list: Vec<SessionInfo>, current: bool, event_seq: u64) {
        let had: HashSet<BlockId> = self.block_ids();
        let status = self.listed_status(&list, event_seq);
        if self.sessions.replace(list, current, event_seq) {
            self.sessions_changed();
        }
        self.listed_seq = self.listed_seq.max(event_seq);
        self.status_changed(status);
        // Status views name sessions and windows by their labels.
        self.label_status();
        if current {
            let have = self.block_ids();
            // Blocks gone since the last list, and blocks only status
            // events ever named.
            let gone: Vec<BlockId> = had
                .iter()
                .chain(self.status.blocks())
                .filter(|b| !have.contains(*b))
                .cloned()
                .collect();
            let gone: Vec<StatusUpdate> = gone
                .iter()
                .filter_map(|b| self.status.remove_block(b))
                .collect();
            self.status_changed(gone);
            if let Some(id) = &self.attached
                && self.sessions.session(id).is_none()
            {
                self.attached_closed();
            }
        }
        // Panes without a program have no stream to say what became of
        // them.
        let idle: Vec<BlockId> = self
            .panes
            .iter()
            .filter(|(_, p)| p.state == PaneState::NotRunning && !p.subscribing)
            .map(|(b, _)| b.clone())
            .collect();
        for block in idle {
            match self.sessions.block(&block) {
                Some((_, _, b)) if b.running => self.subscribe(&block),
                None if current => self.end(&block, PaneState::Closed),
                _ => {}
            }
        }
    }

    fn block_ids(&self) -> HashSet<BlockId> {
        self.sessions
            .blocks()
            .map(|(_, _, b)| b.id.clone())
            .collect()
    }

    fn sessions_changed(&mut self) {
        self.label_status();
        self.events
            .push(Event::Sessions(self.sessions.sessions().into()));
    }

    /// Tells the status model what sessions and windows are called.
    /// Each listed block's status table and place, where they differ from
    /// the model's. A record a status event changed since the list stays
    /// as that event left it.
    fn listed_status(&mut self, list: &[SessionInfo], event_seq: u64) -> Vec<StatusUpdate> {
        let mut updates = Vec::new();
        for s in list {
            for w in &s.windows {
                for b in &w.blocks {
                    let block = BlockId::from(b.id.as_str());
                    let newer: HashSet<&IdPath> = self
                        .status_seq
                        .get(&block)
                        .into_iter()
                        .flatten()
                        .filter(|&(_, &n)| n > event_seq)
                        .map(|(id, _)| id)
                        .collect();
                    let mut records: Vec<(IdPath, StatusRecord)> = b
                        .status
                        .iter()
                        .flat_map(|st| &st.records)
                        .filter_map(|e| {
                            let c = status_change(events::StatusChange {
                                id: e.id.clone(),
                                record: Some(e.record.clone()),
                            })?;
                            Some((c.id, c.record?))
                        })
                        .filter(|(id, _)| !newer.contains(id))
                        .collect();
                    records.extend(
                        self.status
                            .records(&block)
                            .filter(|(id, _)| newer.contains(id))
                            .map(|(id, r)| (id.clone(), r.clone())),
                    );
                    let session = SessionId::from(s.id.as_str());
                    let window = WindowId::from(w.id.as_str());
                    let same = (records.is_empty()
                        || self.status.placement(&block) == Some((&session, &window)))
                        && records.len() == self.status.records(&block).count()
                        && records
                            .iter()
                            .all(|(id, r)| self.status.record(&block, id) == Some(r));
                    if !same {
                        updates.push(self.status.replace_block(session, window, block, records));
                    }
                }
            }
        }
        updates
    }

    fn label_status(&mut self) {
        for s in self.sessions.sessions() {
            self.status.set_session_label(s.id.clone(), s.label.clone());
            for w in &s.windows {
                self.status.set_window_label(w.id.clone(), w.label.clone());
            }
        }
    }

    fn status_changed(&mut self, updates: impl IntoIterator<Item = StatusUpdate>) {
        for update in updates.into_iter().filter(|u| !u.is_empty()) {
            self.view.on_update(self.now, &self.status, &update);
            let actions = self
                .notifier
                .as_mut()
                .map(|n| n.on_update(self.now, &self.status, &update));
            self.events.push(Event::Status(update));
            self.notify(actions.unwrap_or_default());
        }
    }

    fn notify(&mut self, actions: Vec<NotifyAction>) {
        self.events.extend(actions.into_iter().map(Event::Notify));
    }

    /// Tells the server once the pane in view counts as viewed, if that
    /// changes anything there. Without a connection it waits for one.
    fn mark_viewed(&mut self) {
        if !self.is_connected() {
            return;
        }
        let Some(block) = self.view.poll(self.now) else {
            return;
        };
        let lasting = self
            .status
            .records(&block)
            .any(|(_, r)| matches!(r.state, StatusState::Done | StatusState::Error));
        if lasting {
            let params = block::MarkViewedParams {
                block: block.to_string(),
            };
            self.send::<block::MarkViewed>(&params, Pending::MarkViewed(block));
        }
    }

    fn is_connected(&self) -> bool {
        self.connection.is_connected()
    }

    fn send_attach(&mut self) {
        let Some(session) = self.target.clone() else {
            return;
        };
        let number = self.number();
        self.attaching = Some(number);
        self.send::<Attach>(&AttachParams { session }, Pending::Attach { number });
    }

    /// The session it was attached to is gone. An attach to another one may
    /// be on its way, and still counts.
    fn attached_closed(&mut self) {
        let closed = self.attached.as_ref().map(SessionId::as_str);
        if self.attaching.is_none() || self.target.as_deref() == closed {
            self.set_detached();
        } else {
            self.attached = None;
            self.events.push(Event::Attached(None));
        }
    }

    fn set_detached(&mut self) {
        self.target = None;
        self.attaching = None;
        if self.attached.take().is_some() {
            self.events.push(Event::Attached(None));
        }
    }

    // ---- Panes ----

    fn number(&mut self) -> u64 {
        self.next_number += 1;
        self.next_number
    }

    /// Subscribes to a watched pane, if there is a connection and it isn't
    /// already.
    fn subscribe(&mut self, block: &BlockId) {
        if !self.connection.is_connected() {
            return;
        }
        let Some(pane) = self.panes.get_mut(block) else {
            return;
        };
        if pane.subscribing || pane.stream.is_some() || pane.state == PaneState::Closed {
            return;
        }
        pane.subscribing = true;
        let (number, resume) = (pane.number, pane.resume);
        let input_stream = pane.input_stream.clone();
        let scrollback = self.config.snapshot_scrollback;
        self.send::<block::Subscribe>(
            &block::SubscribeParams {
                block: block.to_string(),
                scrollback: (scrollback > 0).then_some(scrollback),
                resume,
                input_stream: Some(input_stream),
            },
            Pending::Subscribe {
                block: block.clone(),
                number,
                resumed: resume.is_some(),
            },
        );
    }

    fn unsubscribe(&mut self, handle: PaneHandle) {
        self.send::<block::Unsubscribe>(
            &block::UnsubscribeParams { pane: handle.get() },
            Pending::Ignored,
        );
    }

    fn subscribed(
        &mut self,
        block: BlockId,
        number: u64,
        resumed: bool,
        result: Result<SubscribeResult, ErrorObject>,
    ) -> Result<(), ProtocolError> {
        let may_type = self.may_type().is_ok();
        let Some(pane) = self.panes.get_mut(&block).filter(|p| p.number == number) else {
            // Not watched any more.
            if let Ok(r) = result
                && let Some(handle) = PaneHandle::new(r.pane)
            {
                self.unsubscribe(handle);
            }
            return Ok(());
        };
        pane.subscribing = false;
        let restarted = std::mem::take(&mut pane.restarted);
        match result {
            Ok(r) => {
                let stream = PaneStream::new(&r).map_err(|e| ProtocolError(e.to_string()))?;
                if !r.snapshot && pane.resume != Some(r.offset) {
                    return Err(ProtocolError(
                        "the server resumed a pane from another offset".into(),
                    ));
                }
                if self.handles.contains_key(&stream.handle()) {
                    return Err(ProtocolError(
                        "the server gave two panes the same handle".into(),
                    ));
                }
                self.handles.insert(stream.handle(), block.clone());
                let mut stream = stream;
                // Ahead of input held meanwhile, which goes once live; a
                // device that may only watch now sends none of it.
                let unacked = std::mem::take(&mut pane.unacked);
                let (frames, lost) = if unacked.is_empty() || may_type {
                    stream.resend(unacked)
                } else {
                    (Vec::new(), true)
                };
                self.out.extend(frames);
                pane.stream = Some(stream);
                if lost {
                    self.events.push(Event::InputDiscarded {
                        block: block.clone(),
                        count: 1,
                    });
                }
                if !r.snapshot {
                    self.go_live(&block);
                }
            }
            // The offset is no good after all, or a program started since.
            Err(e) if e.code == ErrorCode::InvalidParams && (resumed || restarted) => {
                pane.resume = None;
                self.subscribe(&block);
            }
            Err(e) => {
                let state = match e.code {
                    ErrorCode::InvalidParams => PaneState::NotRunning,
                    ErrorCode::NotFound => PaneState::Closed,
                    _ => PaneState::Failed(e.message),
                };
                self.end(&block, state);
            }
        }
        Ok(())
    }

    /// The pane's terminal is up to date, and the program can be typed to.
    fn go_live(&mut self, block: &BlockId) {
        self.set_state(block, PaneState::Live);
        if self.may_type().is_err() {
            // Typed before the server said this device may only watch.
            self.discard_held(block);
            return;
        }
        let Some(pane) = self.panes.get_mut(block) else {
            return;
        };
        pane.ready = true;
        pane.held_size = 0;
        for input in std::mem::take(&mut pane.held) {
            type_into(pane, &input, &mut self.out);
        }
        tell_focus(pane, &mut self.out);
    }

    /// The pane's stream is over, and there is nothing to type to.
    fn end(&mut self, block: &BlockId, state: PaneState) {
        self.discard_held(block);
        if let Some(pane) = self.panes.get_mut(block) {
            pane.stream = None;
            pane.resume = None;
            pane.ready = false;
            pane.focus_sent = None;
        }
        self.set_state(block, state);
    }

    fn set_state(&mut self, block: &BlockId, state: PaneState) {
        if let Some(pane) = self.panes.get_mut(block)
            && pane.state != state
        {
            pane.state = state.clone();
            self.events.push(Event::Pane {
                block: block.clone(),
                state,
            });
        }
    }

    fn pane_changed(&mut self, block: &BlockId) {
        if let Some(pane) = self.panes.get_mut(block)
            && !std::mem::replace(&mut pane.announced, true)
        {
            self.events.push(Event::PaneChanged(block.clone()));
        }
    }

    // ---- Input ----

    /// Whether this client can type anything now.
    fn may_type(&self) -> Result<(), Refused> {
        if !self.connection.takes_input() {
            return Err(Refused::Offline);
        }
        if self.read_only() {
            return Err(Refused::ReadOnly);
        }
        Ok(())
    }

    /// Whether this device may only watch: `read-only` and
    /// `session:<uuid>:read-only`. The server checks whatever this says.
    pub fn read_only(&self) -> bool {
        let scope = self.hello.as_ref().map(|h| h.scope.as_str());
        scope.is_some_and(|s| s.ends_with("read-only"))
    }

    /// Tells the shell if the connection's state changed.
    fn connection_changed(&mut self) {
        if *self.connection.state() == self.told {
            return;
        }
        self.told = self.connection.state().clone();
        self.events.push(Event::Connection(self.told.clone()));
        if !self.connection.takes_input() {
            let blocks: Vec<BlockId> = self.panes.keys().cloned().collect();
            for block in blocks {
                self.discard_held(&block);
            }
        }
    }

    fn discard_held(&mut self, block: &BlockId) {
        let Some(pane) = self.panes.get_mut(block) else {
            return;
        };
        let held = std::mem::take(&mut pane.held);
        let mut count = held.iter().filter(|i| i.is_typing()).count();
        pane.held_size = 0;
        // Sent, but maybe not arrived: it won't go again either.
        if !std::mem::take(&mut pane.unacked).is_empty() {
            count += 1;
        }
        if count > 0 {
            self.events.push(Event::InputDiscarded {
                block: block.clone(),
                count,
            });
        }
    }
}

/// Sends `input` to a ready pane's program, encoded for the modes its
/// terminal is in now.
fn type_into(pane: &mut Pane, input: &Input, out: &mut Vec<Frame>) {
    let (Some(terminal), Some(stream)) = (&mut pane.terminal, &mut pane.stream) else {
        return;
    };
    let bytes = match input {
        Input::Key(k) => terminal.encode_key(k),
        Input::Paste(s) => terminal.encode_paste(s),
        Input::Raw(b) => return out.extend(stream.input(b)),
    };
    out.extend(stream.input(&bytes));
}

/// Tells a ready pane's program about focus, if that changed.
fn tell_focus(pane: &mut Pane, out: &mut Vec<Frame>) {
    let (true, Some(focus)) = (pane.ready, pane.focus) else {
        return;
    };
    let (Some(terminal), Some(stream)) = (&pane.terminal, &mut pane.stream) else {
        return;
    };
    if pane.focus_sent != Some(focus) {
        pane.focus_sent = Some(focus);
        out.extend(stream.input(&terminal.encode_focus(focus)));
    }
}

/// 32 hex digits no other client is likely to pick: from the hash keys the
/// standard library seeds from the system's random source.
fn random_name() -> String {
    use std::hash::{BuildHasher, Hasher};
    let half = || {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(std::process::id().into());
        h.finish()
    };
    format!("{:016x}{:016x}", half(), half())
}

/// A status change as the server sent it, or `None` if its id is no good.
fn status_change(c: events::StatusChange) -> Option<StatusChange> {
    let id = match c.id.as_str() {
        "" => IdPath::root(),
        id => IdPath::parse(id.as_bytes())?,
    };
    let record = c.record.map(|r| StatusRecord {
        state: match r.state {
            events::StatusState::Idle => StatusState::Idle,
            events::StatusState::Working => StatusState::Working,
            events::StatusState::Done => StatusState::Done,
            events::StatusState::Blocked => StatusState::Blocked,
            events::StatusState::Error => StatusState::Error,
        },
        kind: r.kind.map(|k| match k {
            events::BlockedKind::Permission => Kind::Permission,
            events::BlockedKind::Question => Kind::Question,
            events::BlockedKind::Auth => Kind::Auth,
        }),
        progress: r.progress,
        app: r.app.and_then(|a| App::parse(a.as_bytes())),
        title: r.title,
        msg: r.msg,
        seq: r.seq,
    });
    Some(StatusChange { id, record })
}

#[cfg(test)]
mod tests;
