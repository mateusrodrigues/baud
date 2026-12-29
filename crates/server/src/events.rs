//! The event bus: typed events for every state change, fanned out to many
//! subscribers.
//!
//! Producers call [`EventBus::publish`] with an [`Event`]. In the server
//! there is one: the [daemon](crate::daemon)'s main loop, which owns the
//! [model](crate::model) and publishes both model changes and what pane
//! threads report (titles, exits), so every event is published from one
//! place, in the order its change was made. Consumers (the CLI's `events` verb, Lua hooks, connected
//! clients) call [`EventBus::subscribe`] and read from their own
//! [`Subscription`], optionally narrowed by a [`Filter`] on object IDs and
//! event kinds.
//!
//! # Ordering
//!
//! Every published event gets a sequence number ([`Envelope::seq`]), starting
//! at 1 and increasing by one per publish. Publishes are serialized, so every
//! subscriber sees events in the same order, even when several threads
//! publish at once. A subscriber with a filter sees gaps in the sequence for
//! events it filtered out.
//!
//! # Pane events name their session and window
//!
//! Pane events ([`TitleChanged`](Event::TitleChanged),
//! [`StatusChanged`](Event::StatusChanged),
//! [`ResumeChanged`](Event::ResumeChanged), [`CwdChanged`](Event::CwdChanged),
//! [`ProcessExited`](Event::ProcessExited)) carry the block's session and
//! window *as of when they are published*, and [`Event::objects`] includes
//! both. So a [`Filter::object`] on a session sees pane events from every
//! block currently in that session, including blocks that moved in after
//! the subscription was made, and stops seeing a block's events once it
//! moves out. A pane thread doesn't know where its block is, so it reports
//! a [`PaneChange`], and whoever owns the model turns it into an event with
//! [`Event::pane`], which looks the block up.
//!
//! # Backpressure
//!
//! A slow subscriber never blocks a producer. Each subscription has its own
//! bounded queue ([`DEFAULT_CAPACITY`] events unless set with
//! [`EventBus::subscribe_with_capacity`]). [`EventBus::publish`] only takes
//! short, uncontended locks and never waits for a reader.
//!
//! When an event arrives for a full queue, the subscription drops its whole
//! backlog, along with the new event, and counts them as missed. Its next
//! read returns [`Delivery::Lagged`] with that count, then events published
//! after the drop, in order. A subscriber that lags should read the current
//! state again (the model, the block's status) instead of replaying events.
//! This is the rule the wire protocol uses for slow clients (drop the backlog,
//! send a snapshot), applied to events: a stale backlog is worth less than a
//! fresh read, and each slow subscriber costs at most its capacity in memory.
//! Other subscribers are unaffected.
//!
//! # Lifetime
//!
//! Dropping a [`Subscription`] unsubscribes it; the bus forgets it on the
//! next publish or subscribe. [`EventBus`] is cheap to clone and every clone
//! publishes to the same subscribers. When the last clone is dropped, readers
//! receive whatever is still queued, then [`RecvError::Closed`].

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::model::{
    BlockId, CellRect, ClientId, Label, Model, NewSession, NewWindow, ObjectId, Removed, SessionId,
    Size, WindowId,
};

/// Queue length of a subscription made with [`EventBus::subscribe`].
pub const DEFAULT_CAPACITY: usize = 1024;

// ---- Events ----

/// A state change on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    // Model changes.
    /// A session was created. Its first window and block get their own
    /// events.
    SessionCreated { session: SessionId },
    /// A session was closed.
    SessionClosed { session: SessionId },
    /// A window (tab) was created in `session`.
    WindowCreated {
        session: SessionId,
        window: WindowId,
    },
    /// A window was closed.
    WindowClosed {
        session: SessionId,
        window: WindowId,
    },
    /// A block (pane) was created in `window`.
    BlockCreated {
        session: SessionId,
        window: WindowId,
        block: BlockId,
    },
    /// A block was closed.
    BlockClosed {
        session: SessionId,
        window: WindowId,
        block: BlockId,
    },
    /// A block moved from `from_window` in `from_session` to `window` in
    /// `session`. The sessions differ when it moved between sessions.
    BlockMoved {
        block: BlockId,
        from_session: SessionId,
        from_window: WindowId,
        session: SessionId,
        window: WindowId,
    },
    /// A session's, window's or block's label was set (`Some`) or cleared
    /// (`None`), or the object was made with one. `session` is the session
    /// the object is, or is in.
    LabelChanged {
        session: SessionId,
        object: ObjectId,
        label: Option<Label>,
    },
    /// The window's size in cells changed: its session's size policy picked
    /// another size, after a policy change, a client's size report, or a
    /// client attaching or leaving. Every window of a session gets one.
    ///
    /// `size` is [`Window::size`](crate::model::Window::size). A window
    /// smaller than its layout's minimum is laid out larger
    /// ([`Window::effective_size`](crate::model::Window::effective_size));
    /// that size also changes with splits and closes, which don't change
    /// `size`, so it comes with the layout, in the
    /// [`LayoutChanged`](Event::LayoutChanged) that follows.
    WindowResized {
        session: SessionId,
        window: WindowId,
        size: Size,
    },
    /// Where the window's blocks sit in cells changed (a split, a close, a
    /// move, a divider, a resize), or the window is new. Carries the whole
    /// layout: [`Window::size`](crate::model::Window::size),
    /// [`Window::effective_size`](crate::model::Window::effective_size) and
    /// [`Window::cells`](crate::model::Window::cells).
    LayoutChanged {
        session: SessionId,
        window: WindowId,
        size: Size,
        effective_size: Size,
        cells: Vec<(BlockId, CellRect)>,
    },
    /// The window's focus moved to `block`, or the window is new.
    FocusChanged {
        session: SessionId,
        window: WindowId,
        block: BlockId,
    },
    /// The session's active window is now `window`, or the session is new.
    ActiveWindowChanged {
        session: SessionId,
        window: WindowId,
    },
    /// The session's windows changed places: all of them, in tab order. A
    /// window made or closed alone doesn't count.
    WindowOrderChanged {
        session: SessionId,
        windows: Vec<WindowId>,
    },

    // Pane state, reported by the block's terminal. Each names the block's
    // session and window as of the publish (see the module docs).
    /// The block's terminal title changed (OSC 0 or 2).
    TitleChanged {
        session: SessionId,
        window: WindowId,
        block: BlockId,
        title: String,
    },
    /// Records in the block's program status table (OSC 7501) changed:
    /// set or removed, in the order they changed, as one report, prompt or
    /// exit changed them. `state` is the block's rolled-up state after
    /// them, `None` when it has no records left. Reading a block's whole
    /// table (for attach, or after lagging) is not in the protocol yet.
    StatusChanged {
        session: SessionId,
        window: WindowId,
        block: BlockId,
        changes: Vec<StatusChange>,
        state: Option<StatusState>,
    },
    /// Records in the block's program resume table (OSC 7577) changed:
    /// set or removed, in order, as one report changed them. Only the
    /// owners are named: a record's command and folder may hold secrets
    /// and stay in the table (for the resume engine and the resume
    /// inspector), never on the bus.
    ResumeChanged {
        session: SessionId,
        window: WindowId,
        block: BlockId,
        changes: Vec<ResumeRecordChange>,
    },
    /// The block's working directory changed (OSC 7, opt-in).
    CwdChanged {
        session: SessionId,
        window: WindowId,
        block: BlockId,
        cwd: PathBuf,
    },
    /// A block restored from before the server restarted got a program
    /// again: its resume record's (`resumed`), or a fresh one, the default
    /// command. `reason` says why a fresh one, when the block had a resume
    /// record that wasn't resumed (a name such as `no_rule`, see
    /// [`Reason`](crate::resume::gates::Reason)); `None` when it had no
    /// record. The record itself never goes on the bus.
    BlockRestarted {
        session: SessionId,
        window: WindowId,
        block: BlockId,
        resumed: bool,
        reason: Option<&'static str>,
    },
    /// The block's process exited.
    ProcessExited {
        session: SessionId,
        window: WindowId,
        block: BlockId,
        exit: ExitInfo,
    },

    // Clients.
    /// A client connected.
    ClientConnected { client: ClientId },
    /// A client disconnected. If it was attached, a
    /// [`ClientDetached`](Event::ClientDetached) comes first.
    ClientDisconnected { client: ClientId },
    /// A client attached to `session`.
    ClientAttached {
        client: ClientId,
        session: SessionId,
    },
    /// A client detached from `session`, on request or because the session
    /// closed.
    ClientDetached {
        client: ClientId,
        session: SessionId,
    },
}

/// Which variant an [`Event`] is, for [`Filter::kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum EventKind {
    SessionCreated,
    SessionClosed,
    WindowCreated,
    WindowClosed,
    BlockCreated,
    BlockClosed,
    BlockMoved,
    LabelChanged,
    WindowResized,
    LayoutChanged,
    FocusChanged,
    ActiveWindowChanged,
    WindowOrderChanged,
    TitleChanged,
    StatusChanged,
    ResumeChanged,
    CwdChanged,
    BlockRestarted,
    ProcessExited,
    ClientConnected,
    ClientDisconnected,
    ClientAttached,
    ClientDetached,
}

/// A change a block's pane reports, before it is placed in a session and
/// window. [`Event::pane`] turns it into an [`Event`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PaneChange {
    /// See [`Event::TitleChanged`].
    Title(String),
    /// See [`Event::StatusChanged`].
    Status {
        changes: Vec<StatusChange>,
        state: Option<StatusState>,
    },
    /// See [`Event::ResumeChanged`].
    Resume(Vec<ResumeRecordChange>),
    /// See [`Event::CwdChanged`].
    Cwd(PathBuf),
    /// See [`Event::ProcessExited`].
    Exited(ExitInfo),
}

/// The OSC 7501 states a record, and so a block, can have. `clear` is not
/// a state: a block with no records reports `None`.
pub use baud_osc::status::StatusState;
/// One status record's change; see [`baud_osc::status::StatusTable`].
pub use baud_osc::status::{StatusChange, StatusRecord};

/// A process that owns a resume record; see
/// [`baud_osc::resume::ResumeTable`].
pub use baud_osc::resume::Owner as ResumeOwner;

/// One resume record's change, without its contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResumeRecordChange {
    pub owner: ResumeOwner,
    /// Set (stored or replaced), or removed.
    pub set: bool,
}

impl From<&baud_osc::resume::ResumeChange> for ResumeRecordChange {
    fn from(c: &baud_osc::resume::ResumeChange) -> Self {
        Self {
            owner: c.owner,
            set: c.record.is_some(),
        }
    }
}

/// How a block's process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExitInfo {
    /// The exit code, if the process exited normally.
    pub code: Option<i32>,
    /// The signal that ended the process (Unix only).
    pub signal: Option<i32>,
}

impl From<ExitStatus> for ExitInfo {
    fn from(status: ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal = None;
        Self {
            code: status.code(),
            signal,
        }
    }
}

impl Event {
    pub fn kind(&self) -> EventKind {
        match self {
            Self::SessionCreated { .. } => EventKind::SessionCreated,
            Self::SessionClosed { .. } => EventKind::SessionClosed,
            Self::WindowCreated { .. } => EventKind::WindowCreated,
            Self::WindowClosed { .. } => EventKind::WindowClosed,
            Self::BlockCreated { .. } => EventKind::BlockCreated,
            Self::BlockClosed { .. } => EventKind::BlockClosed,
            Self::BlockMoved { .. } => EventKind::BlockMoved,
            Self::LabelChanged { .. } => EventKind::LabelChanged,
            Self::WindowResized { .. } => EventKind::WindowResized,
            Self::LayoutChanged { .. } => EventKind::LayoutChanged,
            Self::FocusChanged { .. } => EventKind::FocusChanged,
            Self::ActiveWindowChanged { .. } => EventKind::ActiveWindowChanged,
            Self::WindowOrderChanged { .. } => EventKind::WindowOrderChanged,
            Self::TitleChanged { .. } => EventKind::TitleChanged,
            Self::StatusChanged { .. } => EventKind::StatusChanged,
            Self::ResumeChanged { .. } => EventKind::ResumeChanged,
            Self::CwdChanged { .. } => EventKind::CwdChanged,
            Self::BlockRestarted { .. } => EventKind::BlockRestarted,
            Self::ProcessExited { .. } => EventKind::ProcessExited,
            Self::ClientConnected { .. } => EventKind::ClientConnected,
            Self::ClientDisconnected { .. } => EventKind::ClientDisconnected,
            Self::ClientAttached { .. } => EventKind::ClientAttached,
            Self::ClientDetached { .. } => EventKind::ClientDetached,
        }
    }

    /// The objects this event names, which [`Filter::object`] matches
    /// against. Pane events name their block, its session and its window; a
    /// layout names its window, not every block in it.
    pub fn objects(&self) -> impl Iterator<Item = ObjectId> {
        let ids = match *self {
            Self::SessionCreated { session }
            | Self::SessionClosed { session }
            | Self::WindowOrderChanged { session, .. } => pad([session.into()]),
            Self::WindowCreated { session, window }
            | Self::WindowClosed { session, window }
            | Self::ActiveWindowChanged { session, window }
            | Self::WindowResized {
                session, window, ..
            }
            | Self::LayoutChanged {
                session, window, ..
            } => pad([session.into(), window.into()]),
            Self::BlockCreated {
                session,
                window,
                block,
            }
            | Self::BlockClosed {
                session,
                window,
                block,
            }
            | Self::FocusChanged {
                session,
                window,
                block,
            } => pad([session.into(), window.into(), block.into()]),
            Self::BlockMoved {
                block,
                from_session,
                from_window,
                session,
                window,
            } => pad([
                block.into(),
                from_session.into(),
                from_window.into(),
                session.into(),
                window.into(),
            ]),
            Self::LabelChanged {
                session, object, ..
            } => pad([session.into(), object]),
            Self::TitleChanged {
                session,
                window,
                block,
                ..
            }
            | Self::StatusChanged {
                session,
                window,
                block,
                ..
            }
            | Self::ResumeChanged {
                session,
                window,
                block,
                ..
            }
            | Self::CwdChanged {
                session,
                window,
                block,
                ..
            }
            | Self::BlockRestarted {
                session,
                window,
                block,
                ..
            }
            | Self::ProcessExited {
                session,
                window,
                block,
                ..
            } => pad([session.into(), window.into(), block.into()]),
            Self::ClientConnected { client } | Self::ClientDisconnected { client } => {
                pad([client.into()])
            }
            Self::ClientAttached { client, session } | Self::ClientDetached { client, session } => {
                pad([client.into(), session.into()])
            }
        };
        ids.into_iter().flatten()
    }

    /// Events for what [`Model::create_session`](crate::model::Model::create_session)
    /// made: the session, its window and its block, in that order.
    pub fn session_created(new: NewSession) -> [Event; 3] {
        [
            Event::SessionCreated {
                session: new.session,
            },
            Event::WindowCreated {
                session: new.session,
                window: new.window,
            },
            Event::BlockCreated {
                session: new.session,
                window: new.window,
                block: new.block,
            },
        ]
    }

    /// Events for what [`Model::create_window`](crate::model::Model::create_window)
    /// made in `session`: the window, then its block.
    pub fn window_created(session: SessionId, new: NewWindow) -> [Event; 2] {
        [
            Event::WindowCreated {
                session,
                window: new.window,
            },
            Event::BlockCreated {
                session,
                window: new.window,
                block: new.block,
            },
        ]
    }

    /// The event for a change a block's pane reported, naming the block's
    /// current session and window. `None` if the block no longer exists
    /// (it closed while the change was on its way).
    pub fn pane<H>(model: &Model<H>, block: BlockId, change: PaneChange) -> Option<Event> {
        let window = model.block(block)?.window();
        let session = model.window(window)?.session();
        Some(match change {
            PaneChange::Title(title) => Event::TitleChanged {
                session,
                window,
                block,
                title,
            },
            PaneChange::Status { changes, state } => Event::StatusChanged {
                session,
                window,
                block,
                changes,
                state,
            },
            PaneChange::Resume(changes) => Event::ResumeChanged {
                session,
                window,
                block,
                changes,
            },
            PaneChange::Cwd(cwd) => Event::CwdChanged {
                session,
                window,
                block,
                cwd,
            },
            PaneChange::Exited(exit) => Event::ProcessExited {
                session,
                window,
                block,
                exit,
            },
        })
    }

    /// [`WindowResized`](Event::WindowResized) events for `windows`, as
    /// [`Model::take_resized`] returns them, with each window's current
    /// size. Windows that no longer exist are skipped.
    pub fn windows_resized<H>(model: &Model<H>, windows: &[WindowId]) -> Vec<Event> {
        windows
            .iter()
            .filter_map(|&id| {
                let w = model.window(id)?;
                Some(Event::WindowResized {
                    session: w.session(),
                    window: id,
                    size: w.size(),
                })
            })
            .collect()
    }

    /// Events for what a model close operation (or
    /// [`Model::move_block`](crate::model::Model::move_block)) removed:
    /// client detaches, then blocks, windows and the session, innermost first.
    ///
    /// Every such operation removes objects from one session, which the
    /// caller passes as `session`: look it up before the call, since the
    /// model has forgotten it afterwards. For `move_block` that is the
    /// block's old session.
    pub fn closed<H>(session: SessionId, removed: &Removed<H>) -> Vec<Event> {
        let detached = removed
            .detached_clients
            .iter()
            .map(|&client| Event::ClientDetached { client, session });
        let blocks = removed.blocks.iter().map(|b| Event::BlockClosed {
            session,
            window: b.window(),
            block: b.id(),
        });
        let windows = removed
            .windows
            .iter()
            .map(|&window| Event::WindowClosed { session, window });
        let sessions = removed
            .sessions
            .iter()
            .map(|&session| Event::SessionClosed { session });
        detached
            .chain(blocks)
            .chain(windows)
            .chain(sessions)
            .collect()
    }
}

/// An event as delivered, with its place in the bus's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    /// Increases by one per publish, starting at 1.
    pub seq: u64,
    pub event: Event,
}

// ---- Filters ----

/// Which events a subscription receives. The default, [`Filter::all`],
/// matches everything. Adding objects or kinds narrows it: an event matches
/// if it names any of the objects (see [`Event::objects`]) and is any of the
/// kinds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    objects: Option<BTreeSet<ObjectId>>,
    kinds: Option<BTreeSet<EventKind>>,
}

impl Filter {
    /// Matches every event.
    pub fn all() -> Self {
        Self::default()
    }

    /// Also matches events that name `id`.
    pub fn object(mut self, id: impl Into<ObjectId>) -> Self {
        self.objects.get_or_insert_default().insert(id.into());
        self
    }

    /// Also matches events of kind `kind`.
    pub fn kind(mut self, kind: EventKind) -> Self {
        self.kinds.get_or_insert_default().insert(kind);
        self
    }

    pub fn matches(&self, event: &Event) -> bool {
        let kind_ok = self
            .kinds
            .as_ref()
            .is_none_or(|k| k.contains(&event.kind()));
        kind_ok
            && self
                .objects
                .as_ref()
                .is_none_or(|o| event.objects().any(|id| o.contains(&id)))
    }
}

// ---- The bus ----

/// The publishing side. Cheap to clone; every clone reaches the same
/// subscribers. `Send` and `Sync`, so pane threads can each hold one.
#[derive(Clone, Default)]
pub struct EventBus {
    inner: Arc<BusInner>,
}

#[derive(Default)]
struct BusInner {
    /// Held for the whole of a publish, so sequence numbers and delivery
    /// order agree across subscribers.
    state: Mutex<BusState>,
}

#[derive(Default)]
struct BusState {
    seq: u64,
    subscribers: Vec<Weak<Shared>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Delivers `event` to every subscription whose filter matches, and
    /// returns its sequence number. Never waits for a subscriber; see the
    /// [module docs](self) for what happens to a full queue.
    pub fn publish(&self, event: Event) -> u64 {
        let mut state = lock(&self.inner.state);
        state.seq += 1;
        let seq = state.seq;
        let mut envelope = Some(Envelope { seq, event });
        let mut dead = false;
        // Deliver to all but the last match by clone, and move into the last.
        let mut pending: Option<Arc<Shared>> = None;
        for weak in &state.subscribers {
            let Some(sub) = weak.upgrade() else {
                dead = true;
                continue;
            };
            let env = envelope.as_ref().expect("taken only after the loop");
            if !sub.filter.matches(&env.event) {
                continue;
            }
            if let Some(prev) = pending.replace(sub) {
                prev.push(env.clone());
            }
        }
        if let Some(last) = pending {
            last.push(envelope.take().expect("not taken yet"));
        }
        if dead {
            state.subscribers.retain(|w| w.strong_count() > 0);
        }
        seq
    }

    /// The sequence number of the last event published, 0 before the
    /// first.
    pub fn last_seq(&self) -> u64 {
        lock(&self.inner.state).seq
    }

    /// Subscribes with [`DEFAULT_CAPACITY`]. The subscription receives events
    /// published after this call.
    pub fn subscribe(&self, filter: Filter) -> Subscription {
        self.subscribe_with_capacity(filter, DEFAULT_CAPACITY)
    }

    /// Subscribes with a queue of `capacity` events (at least 1).
    pub fn subscribe_with_capacity(&self, filter: Filter, capacity: usize) -> Subscription {
        let shared = Arc::new(Shared {
            filter,
            capacity: capacity.max(1),
            queue: Mutex::new(Queue::default()),
            ready: Condvar::new(),
        });
        let mut state = lock(&self.inner.state);
        state.subscribers.retain(|w| w.strong_count() > 0);
        state.subscribers.push(Arc::downgrade(&shared));
        Subscription { shared }
    }

    /// Live subscriptions.
    pub fn subscriber_count(&self) -> usize {
        lock(&self.inner.state)
            .subscribers
            .iter()
            .filter(|w| w.strong_count() > 0)
            .count()
    }
}

impl fmt::Debug for EventBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.inner.state);
        f.debug_struct("EventBus")
            .field("seq", &state.seq)
            .field("subscribers", &state.subscribers.len())
            .finish()
    }
}

impl Drop for BusInner {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        for sub in state.subscribers.iter().filter_map(Weak::upgrade) {
            lock(&sub.queue).closed = true;
            sub.ready.notify_all();
        }
    }
}

// ---- Subscriptions ----

/// One subscriber's queue. Dropping it unsubscribes.
pub struct Subscription {
    shared: Arc<Shared>,
}

struct Shared {
    filter: Filter,
    capacity: usize,
    queue: Mutex<Queue>,
    ready: Condvar,
}

#[derive(Default)]
struct Queue {
    events: VecDeque<Envelope>,
    /// Events dropped since the last [`Delivery::Lagged`]. All of them are
    /// older than everything in `events`.
    missed: u64,
    closed: bool,
}

impl Shared {
    fn push(&self, envelope: Envelope) {
        let mut q = lock(&self.queue);
        if q.events.len() >= self.capacity {
            q.missed += q.events.len() as u64 + 1;
            q.events.clear();
        } else {
            q.events.push_back(envelope);
        }
        drop(q);
        self.ready.notify_one();
    }
}

/// What a read from a [`Subscription`] returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    Event(Envelope),
    /// The queue overflowed and `missed` events were dropped. Read the
    /// current state again; events after this one are newer than the drop.
    Lagged {
        missed: u64,
    },
}

/// The bus is gone and the queue is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvError {
    Closed,
}

/// Why [`Subscription::try_recv`] or [`Subscription::recv_timeout`] returned
/// nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TryRecvError {
    /// Nothing queued (within the timeout, for `recv_timeout`).
    Empty,
    /// The bus is gone and the queue is empty.
    Closed,
}

impl fmt::Display for RecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("event bus closed")
    }
}

impl fmt::Display for TryRecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("no event queued"),
            Self::Closed => f.write_str("event bus closed"),
        }
    }
}

impl std::error::Error for RecvError {}
impl std::error::Error for TryRecvError {}

impl Subscription {
    /// Waits for the next delivery.
    pub fn recv(&self) -> Result<Delivery, RecvError> {
        let mut q = lock(&self.shared.queue);
        loop {
            if let Some(d) = take(&mut q) {
                return Ok(d);
            }
            if q.closed {
                return Err(RecvError::Closed);
            }
            q = self
                .shared
                .ready
                .wait(q)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Returns the next delivery if one is queued.
    pub fn try_recv(&self) -> Result<Delivery, TryRecvError> {
        let mut q = lock(&self.shared.queue);
        match take(&mut q) {
            Some(d) => Ok(d),
            None if q.closed => Err(TryRecvError::Closed),
            None => Err(TryRecvError::Empty),
        }
    }

    /// Waits up to `timeout` for the next delivery. A timeout too long to
    /// represent as a deadline waits like [`recv`](Self::recv).
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Delivery, TryRecvError> {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return self
                .recv()
                .map_err(|RecvError::Closed| TryRecvError::Closed);
        };
        let mut q = lock(&self.shared.queue);
        loop {
            if let Some(d) = take(&mut q) {
                return Ok(d);
            }
            if q.closed {
                return Err(TryRecvError::Closed);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(TryRecvError::Empty);
            }
            q = self
                .shared
                .ready
                .wait_timeout(q, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Events queued now (not counting a pending [`Delivery::Lagged`]).
    pub fn len(&self) -> usize {
        lock(&self.shared.queue).events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.shared.capacity
    }

    pub fn filter(&self) -> &Filter {
        &self.shared.filter
    }
}

impl fmt::Debug for Subscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscription")
            .field("filter", &self.shared.filter)
            .field("capacity", &self.shared.capacity)
            .field("len", &self.len())
            .finish()
    }
}

/// Most objects an event names ([`Event::BlockMoved`]).
const MAX_OBJECTS: usize = 5;

/// Pads `ids` to a fixed array, so [`Event::objects`] doesn't allocate.
fn pad<const N: usize>(ids: [ObjectId; N]) -> [Option<ObjectId>; MAX_OBJECTS] {
    const { assert!(N <= MAX_OBJECTS) };
    let mut out = [None; MAX_OBJECTS];
    for (slot, id) in out.iter_mut().zip(ids) {
        *slot = Some(id);
    }
    out
}

fn take(q: &mut Queue) -> Option<Delivery> {
    if q.missed > 0 {
        let missed = std::mem::take(&mut q.missed);
        return Some(Delivery::Lagged { missed });
    }
    q.events.pop_front().map(Delivery::Event)
}

/// Locks, ignoring poison: every critical section here leaves the data
/// consistent, so a panic elsewhere shouldn't take the bus down with it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
