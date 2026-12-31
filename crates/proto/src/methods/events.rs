//! `events.*`: event subscriptions. A client subscribes to the server's
//! state changes (sessions, windows and blocks made and closed, layouts,
//! focus, labels, titles, program status, exits, clients) and the server
//! pushes each as an
//! `events.event` notification on the same connection.
//!
//! `events.subscribe` and `events.unsubscribe` need a connection that
//! switched to frames in the handshake ([`Framing::Frames`](super::Framing::Frames)),
//! like `block.subscribe`: on a line-framed connection they fail with
//! `method_not_found`. The notifications come in control frames.
//!
//! # Order and loss
//!
//! Every event has the server's sequence number (`seq`): it increases by
//! one per event across the whole server, so a subscription sees gaps for
//! events it doesn't match, and every subscription on every connection sees
//! events in the same order. A subscriber that falls behind loses its
//! backlog instead of slowing the server: it gets one `events.lagged`
//! notification with how many events it missed, then the events after
//! them. It should read the current state again (`session.list`) rather
//! than guess what it missed.
//!
//! # Forward compatibility
//!
//! Clients must ignore an event `kind` they don't know and fields they
//! don't know in an event: the server adds both as it grows.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::session::{CellArea, CellSize};
use super::{Access, Method, ServerNotification, Target};

/// The most event subscriptions one connection may hold at once.
pub const MAX_SUBSCRIPTIONS: usize = 16;

// ---- Event kinds ----

/// Which kind an event is: its `kind` member, and what `events.subscribe`'s
/// `kinds` filter takes.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    SessionCreated,
    SessionClosed,
    WindowCreated,
    WindowClosed,
    WindowResized,
    LayoutChanged,
    FocusChanged,
    ActiveWindowChanged,
    WindowOrderChanged,
    BlockCreated,
    BlockClosed,
    BlockMoved,
    BlockRestarted,
    LabelChanged,
    TitleChanged,
    StatusChanged,
    ResumeChanged,
    CwdChanged,
    ProcessExited,
    ClientConnected,
    ClientDisconnected,
    ClientAttached,
    ClientDetached,
}

impl EventKind {
    /// Every kind, in the order the enum lists them.
    pub const ALL: [EventKind; 23] = [
        Self::SessionCreated,
        Self::SessionClosed,
        Self::WindowCreated,
        Self::WindowClosed,
        Self::WindowResized,
        Self::LayoutChanged,
        Self::FocusChanged,
        Self::ActiveWindowChanged,
        Self::WindowOrderChanged,
        Self::BlockCreated,
        Self::BlockClosed,
        Self::BlockMoved,
        Self::BlockRestarted,
        Self::LabelChanged,
        Self::TitleChanged,
        Self::StatusChanged,
        Self::ResumeChanged,
        Self::CwdChanged,
        Self::ProcessExited,
        Self::ClientConnected,
        Self::ClientDisconnected,
        Self::ClientAttached,
        Self::ClientDetached,
    ];

    /// The kind's name on the wire, such as `block_closed`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionCreated => "session_created",
            Self::SessionClosed => "session_closed",
            Self::WindowCreated => "window_created",
            Self::WindowClosed => "window_closed",
            Self::WindowResized => "window_resized",
            Self::LayoutChanged => "layout_changed",
            Self::FocusChanged => "focus_changed",
            Self::ActiveWindowChanged => "active_window_changed",
            Self::WindowOrderChanged => "window_order_changed",
            Self::BlockCreated => "block_created",
            Self::BlockClosed => "block_closed",
            Self::BlockMoved => "block_moved",
            Self::BlockRestarted => "block_restarted",
            Self::LabelChanged => "label_changed",
            Self::TitleChanged => "title_changed",
            Self::StatusChanged => "status_changed",
            Self::ResumeChanged => "resume_changed",
            Self::CwdChanged => "cwd_changed",
            Self::ProcessExited => "process_exited",
            Self::ClientConnected => "client_connected",
            Self::ClientDisconnected => "client_disconnected",
            Self::ClientAttached => "client_attached",
            Self::ClientDetached => "client_detached",
        }
    }

    /// The kind named `name`, if there is one.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }
}

// ---- Events ----

/// A state change on the server. Objects are named by their ID's text form
/// (`block:0193…`). Pane events (`title_changed`, `status_changed`,
/// `resume_changed`, `cwd_changed`, `block_restarted`, `process_exited`)
/// name the block's session and window as of when the event happened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// A session was created. Its first window and block get their own
    /// events, right after.
    SessionCreated { session: String },
    /// A session was closed.
    SessionClosed { session: String },
    /// A window (tab) was created.
    WindowCreated { session: String, window: String },
    /// A window was closed.
    WindowClosed { session: String, window: String },
    /// A window's size in cells changed. Every window of a session gets one.
    /// A `layout_changed` with the new cell rects follows.
    WindowResized {
        session: String,
        window: String,
        size: CellSize,
    },
    /// Where a window's blocks sit changed: a block was split off, closed or
    /// moved, a divider moved, or the window was resized. Also sent for a
    /// new window. It has the whole layout, as `session.list` gives it, so
    /// it replaces whatever the client had.
    LayoutChanged {
        session: String,
        window: String,
        size: CellSize,
        /// The size the blocks are laid out at (see `session.list`).
        effective_size: CellSize,
        /// Every block of the window, in reading order.
        blocks: Vec<BlockArea>,
    },
    /// A window's focused block changed. Also sent for a new window.
    FocusChanged {
        session: String,
        window: String,
        /// The block that has the focus now.
        block: String,
    },
    /// A session's active window changed. Also sent for a new session.
    ActiveWindowChanged {
        session: String,
        /// The window that is active now.
        window: String,
    },
    /// A session's windows changed places. Not sent for a window that was
    /// made, which comes last, or closed.
    WindowOrderChanged {
        session: String,
        /// Every window of the session, in tab order.
        windows: Vec<String>,
    },
    /// A block (pane) was created.
    BlockCreated {
        session: String,
        window: String,
        block: String,
    },
    /// A block was closed: its program exited (a `process_exited` comes
    /// first), or a call closed it.
    BlockClosed {
        session: String,
        window: String,
        block: String,
    },
    /// A block moved to another window, maybe in another session.
    BlockMoved {
        block: String,
        from_session: String,
        from_window: String,
        session: String,
        window: String,
    },
    /// A block restored from before the server restarted got a program
    /// again: its resumed program (`resumed`), or the default command.
    /// `reason` says why not resumed, when the block had a resume record:
    /// a name such as `no_rule` (see `spec/osc-7577.md`).
    BlockRestarted {
        session: String,
        window: String,
        block: String,
        resumed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// A session's, window's or block's label was set, or cleared (`label`
    /// left out). Also sent for a new object made with a label.
    LabelChanged {
        /// The session the object is, or is in.
        session: String,
        /// The object's ID, whose `<kind>:` prefix says what it is.
        object: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// The block's terminal title changed (OSC 0 or 2). Program text: show
    /// it sanitized.
    TitleChanged {
        session: String,
        window: String,
        block: String,
        title: String,
    },
    /// Records in the block's program status table (OSC 7501) changed, in
    /// the order they changed. `state` is the block's rolled-up state after
    /// them, left out when it has no records left.
    StatusChanged {
        session: String,
        window: String,
        block: String,
        changes: Vec<StatusChange>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<StatusState>,
    },
    /// Records in the block's program resume table (OSC 7577) changed.
    /// Only their owners are named: a record's command and folder may hold
    /// secrets and never leave the server this way.
    ResumeChanged {
        session: String,
        window: String,
        block: String,
        changes: Vec<ResumeChange>,
    },
    /// The block's working directory changed (OSC 7, when the server turns
    /// it on). A path that isn't UTF-8 has U+FFFD in place of its bad bytes.
    CwdChanged {
        session: String,
        window: String,
        block: String,
        cwd: String,
    },
    /// The block's program exited. `code` is its exit code if it exited
    /// normally, `signal` the signal that ended it otherwise. Its block
    /// closes right after (a `block_closed` follows).
    ProcessExited {
        session: String,
        window: String,
        block: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = i32::MIN, max = i32::MAX))]
        code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = i32::MIN, max = i32::MAX))]
        signal: Option<i32>,
    },
    /// A client connected (finished its handshake).
    ClientConnected { client: String },
    /// A client disconnected.
    ClientDisconnected { client: String },
    /// A client attached to a session.
    ClientAttached { client: String, session: String },
    /// A client detached from a session.
    ClientDetached { client: String, session: String },
}

impl Event {
    pub fn kind(&self) -> EventKind {
        match self {
            Self::SessionCreated { .. } => EventKind::SessionCreated,
            Self::SessionClosed { .. } => EventKind::SessionClosed,
            Self::WindowCreated { .. } => EventKind::WindowCreated,
            Self::WindowClosed { .. } => EventKind::WindowClosed,
            Self::WindowResized { .. } => EventKind::WindowResized,
            Self::LayoutChanged { .. } => EventKind::LayoutChanged,
            Self::FocusChanged { .. } => EventKind::FocusChanged,
            Self::ActiveWindowChanged { .. } => EventKind::ActiveWindowChanged,
            Self::WindowOrderChanged { .. } => EventKind::WindowOrderChanged,
            Self::BlockCreated { .. } => EventKind::BlockCreated,
            Self::BlockClosed { .. } => EventKind::BlockClosed,
            Self::BlockMoved { .. } => EventKind::BlockMoved,
            Self::BlockRestarted { .. } => EventKind::BlockRestarted,
            Self::LabelChanged { .. } => EventKind::LabelChanged,
            Self::TitleChanged { .. } => EventKind::TitleChanged,
            Self::StatusChanged { .. } => EventKind::StatusChanged,
            Self::ResumeChanged { .. } => EventKind::ResumeChanged,
            Self::CwdChanged { .. } => EventKind::CwdChanged,
            Self::ProcessExited { .. } => EventKind::ProcessExited,
            Self::ClientConnected { .. } => EventKind::ClientConnected,
            Self::ClientDisconnected { .. } => EventKind::ClientDisconnected,
            Self::ClientAttached { .. } => EventKind::ClientAttached,
            Self::ClientDetached { .. } => EventKind::ClientDetached,
        }
    }
}

/// A block's place in its window's layout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BlockArea {
    pub block: String,
    /// Its cell rect within the window's effective size.
    pub area: CellArea,
}

/// An OSC 7501 state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StatusState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

/// What a `blocked` record waits for (OSC 7501 `kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
}

/// One OSC 7501 record's change: set to `record`, or removed (`record`
/// left out).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StatusChange {
    /// The record's id path, such as `build/test`; empty for the root
    /// record.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<StatusRecord>,
}

/// An OSC 7501 record. `title` and `msg` are program text, already decoded
/// from base64: show them sanitized.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StatusRecord {
    pub state: StatusState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<BlockedKind>,
    /// 0 to 100; left out when indeterminate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 100))]
    pub progress: Option<u8>,
    /// The record's own `app`, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    /// The record's number: every report that sets a record of the block
    /// gives it a higher one, so two reads with the same number saw the
    /// same report. Numbers are the block's own and hold for one run of
    /// the server (`instance` in `server.hello`). A blocked quick reply
    /// names the record it answers by its number.
    #[schemars(range(max = u64::MAX))]
    pub seq: u64,
}

/// One OSC 7577 record's change, without its contents: which process owns
/// it, and whether it was set (stored or replaced) or removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResumeChange {
    #[schemars(range(min = i32::MIN, max = i32::MAX))]
    pub pid: i32,
    /// The owner's start time, as the server reads it, which tells a pid
    /// apart from a later process that reuses it.
    #[schemars(range(max = u64::MAX))]
    pub start_time: u64,
    pub set: bool,
}

// ---- events.subscribe ----

/// `events.subscribe`: stream the server's events to this connection.
pub struct Subscribe;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeParams {
    /// Only events about this session: its windows and blocks, and pane
    /// events of blocks in it when they happen. A target, resolved like
    /// `session.close`'s. Not with `block`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Only events about this block. A target, resolved like
    /// `session.close_block`'s. Not with `session`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
    /// Only events of these kinds. Left out: every kind. Not empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1), extend("uniqueItems" = true))]
    pub kinds: Option<Vec<EventKind>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeResult {
    /// Names this subscription in its notifications and in
    /// `events.unsubscribe`, on this connection. Never 0.
    #[schemars(range(min = 1, max = u32::MAX))]
    pub subscription: u32,
    /// The session `session` resolved to, if given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The block `block` resolved to, if given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
}

impl Method for Subscribe {
    const NAME: &'static str = "events.subscribe";
    const ACCESS: Access = Access::Read(Target::Filtered);
    const SUMMARY: &'static str =
        "Stream the server's events to this connection, optionally for one session or block";
    type Params = SubscribeParams;
    type Result = SubscribeResult;
}

// ---- events.unsubscribe ----

/// `events.unsubscribe`: end an event subscription.
pub struct Unsubscribe;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeParams {
    /// What `events.subscribe` returned.
    #[schemars(range(min = 1, max = u32::MAX))]
    pub subscription: u32,
}

/// No fields: no notification for the subscription follows the response.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeResult {}

impl Method for Unsubscribe {
    const NAME: &'static str = "events.unsubscribe";
    const ACCESS: Access = Access::Read(Target::Subscription);
    const SUMMARY: &'static str = "End an event subscription on this connection";
    type Params = UnsubscribeParams;
    type Result = UnsubscribeResult;
}

// ---- Notifications ----

/// `events.event`: one event for a subscription.
pub struct EventNotification;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventParams {
    #[schemars(range(min = 1, max = u32::MAX))]
    pub subscription: u32,
    /// The event's place in the server's order: one more for each event
    /// the server publishes, from 1.
    #[schemars(range(min = 1, max = u64::MAX))]
    pub seq: u64,
    pub event: Event,
}

impl ServerNotification for EventNotification {
    const NAME: &'static str = "events.event";
    const SUMMARY: &'static str = "An event for one of this connection's event subscriptions";
    type Params = EventParams;
}

/// `events.lagged`: the subscription fell behind and lost events.
pub struct Lagged;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LaggedParams {
    #[schemars(range(min = 1, max = u32::MAX))]
    pub subscription: u32,
    /// How many events it missed. The events after this notification are
    /// newer than all of them.
    #[schemars(range(min = 1, max = u64::MAX))]
    pub missed: u64,
}

impl ServerNotification for Lagged {
    const NAME: &'static str = "events.lagged";
    const SUMMARY: &'static str =
        "An event subscription fell behind and lost events: read the current state again";
    type Params = LaggedParams;
}
