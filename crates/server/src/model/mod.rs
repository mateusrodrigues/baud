//! The server's object model: sessions, windows, blocks and clients.
//!
//! - A [`Session`] is a group of related work, such as a project. It runs
//!   whether or not any client views it, and holds one or more windows.
//! - A [`Window`] is a tab within a session. It holds a [`Layout`] of blocks.
//! - A [`Block`] is one pane in a window. Today a block is always a terminal;
//!   its process is reached through a handle of type `H` that the runtime sets
//!   with [`Model::set_terminal`]. The server's handle wraps a
//!   [`Pane`](crate::pane::Pane) (PTY plus terminal on a pane thread); see
//!   [`daemon`](crate::daemon) for who owns the model. Tests use simpler
//!   handles.
//! - A [`Client`] is a program connected to the server. It may be attached to
//!   one session.
//!
//! Every object has a permanent UUIDv7 ID ([`SessionId`], [`WindowId`],
//! [`BlockId`], [`ClientId`]) and an optional [`Label`]. Labels need not be
//! unique; [`Model::resolve_block`] and friends turn a target string into an
//! ID and report ambiguity.
//!
//! The model is a plain synchronous data structure: no threads, I/O or
//! processes. Every operation keeps these invariants, which
//! [`Model::check_invariants`] verifies and deserialization enforces:
//!
//! - every session has at least one window, and its active window is one of
//!   them;
//! - every window belongs to exactly one session, its layout is valid
//!   ([`Layout::validate`]), and its focused block is in its layout;
//! - every block appears in exactly one layout, that of its window;
//! - an attached client points at an existing session.
//!
//! Focus has two levels: each window's focused block, and each session's
//! active window. Only [`Model::create_window`], [`Model::select_window`] and
//! [`Model::focus`] change the active window; [`Model::split`] and
//! [`Model::move_block`] focus a block within its window only, so work done in
//! a background window (by a script, say) doesn't change what a client shows.
//! A caller that wants the view to follow calls [`Model::select_window`]. The
//! one exception: when a move empties and closes the active window, its
//! session's destination window becomes active.
//!
//! Closing the last block of a window closes the window, and closing the last
//! window of a session closes the session. Closing operations return the
//! removed objects in [`Removed`], so the caller can stop their terminals.
//!
//! Sizes: every window has a size in cells ([`Window::size`]), shared by all
//! its blocks' terminals through [`Layout::cells`]. Clients report their
//! viewport with [`Model::set_client_size`], and the [`SizePolicy`] (the
//! server default, or the session's own) picks the size of all of a
//! session's windows: by default the latest active client's (see
//! [`Model::touch_client`]), or the smallest, or a fixed size.
//! Windows whose size changed are collected for [`Model::take_resized`].
//! Splits and moves fail with [`LayoutError::NoSpace`] rather than make a
//! block smaller than [`MIN_BLOCK`], and dividers stop before that.

mod id;
mod label;
mod layout;
mod size;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

pub use id::{BlockId, ClientId, ObjectId, ObjectKind, ParseIdError, SessionId, WindowId};
pub use label::{Label, LabelError};
pub use layout::{
    CellRect, Direction, Layout, LayoutError, MIN_RATIO, Node, Orientation, Rect, Split,
};
pub use size::{DEFAULT_WINDOW_SIZE, DIVIDER_CELLS, MIN_BLOCK, Size, SizeCause, SizePolicy};

/// A group of related work, holding one or more windows (tabs).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    id: SessionId,
    label: Option<Label>,
    windows: Vec<WindowId>,
    active_window: WindowId,
    /// Overrides the server's default size policy for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size_policy: Option<SizePolicy>,
}

impl Session {
    /// This session's own size policy, if it overrides the server default.
    pub fn size_policy(&self) -> Option<SizePolicy> {
        self.size_policy
    }

    pub fn id(&self) -> SessionId {
        self.id
    }

    pub fn label(&self) -> Option<&Label> {
        self.label.as_ref()
    }

    /// The session's windows in tab order.
    pub fn windows(&self) -> &[WindowId] {
        &self.windows
    }

    pub fn active_window(&self) -> WindowId {
        self.active_window
    }
}

/// A tab within a session, holding a layout of blocks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Window {
    id: WindowId,
    label: Option<Label>,
    session: SessionId,
    layout: Layout,
    focused: BlockId,
    /// Missing in snapshots from before sizes were tracked.
    #[serde(default = "default_window_size")]
    size: Size,
}

fn default_window_size() -> Size {
    DEFAULT_WINDOW_SIZE
}

impl Window {
    pub fn id(&self) -> WindowId {
        self.id
    }

    pub fn label(&self) -> Option<&Label> {
        self.label.as_ref()
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The block with input focus in this window.
    pub fn focused(&self) -> BlockId {
        self.focused
    }

    /// The window's size in cells, as the size policy last set it.
    pub fn size(&self) -> Size {
        self.size
    }

    /// The size the layout is laid out at: [`size`](Self::size), grown where
    /// it is smaller than the layout's minimum (see
    /// [`Layout::effective_size`]).
    pub fn effective_size(&self) -> Size {
        self.layout.effective_size(self.size)
    }

    /// Every block with its area in cells, in reading order. These are the
    /// sizes to give the blocks' terminals.
    pub fn cells(&self) -> Vec<(BlockId, CellRect)> {
        self.layout.cells(self.size)
    }
}

/// One pane in a window.
///
/// `H` is the runtime's handle to the block's terminal (its PTY and VT state
/// on a pane thread: [`Pane`](crate::pane::Pane) in the server). The model
/// never looks inside it. It is `None` until the runtime sets it, and it is
/// not serialized. A block with no terminal is not running: blocks restored
/// after a server restart ([`Model::from_parts`], [`crate::persist`]) start
/// that way, and stay so until the runtime starts a process for them.
#[derive(Debug, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Block<H> {
    id: BlockId,
    label: Option<Label>,
    window: WindowId,
    #[serde(skip)]
    terminal: Option<H>,
}

impl<H> Block<H> {
    pub fn id(&self) -> BlockId {
        self.id
    }

    pub fn label(&self) -> Option<&Label> {
        self.label.as_ref()
    }

    pub fn window(&self) -> WindowId {
        self.window
    }

    pub fn terminal(&self) -> Option<&H> {
        self.terminal.as_ref()
    }

    /// Takes the terminal handle out, for example to shut it down.
    pub fn into_terminal(self) -> Option<H> {
        self.terminal
    }

    /// A copy of this block's persistent fields, with no terminal handle.
    pub fn without_terminal(&self) -> Block<()> {
        new_block(self.id, self.label.clone(), self.window)
    }
}

/// A program connected to the server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Client {
    id: ClientId,
    label: Option<Label>,
    attached: Option<SessionId>,
    /// The client's viewport in cells, once it has reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<Size>,
    /// When the client last acted, on the model's own activity clock.
    #[serde(skip)]
    last_active: u64,
}

impl Client {
    pub fn id(&self) -> ClientId {
        self.id
    }

    pub fn label(&self) -> Option<&Label> {
        self.label.as_ref()
    }

    /// The session this client is attached to, if any.
    pub fn attached(&self) -> Option<SessionId> {
        self.attached
    }

    /// The client's viewport in cells, if it has reported one.
    pub fn size(&self) -> Option<Size> {
        self.size
    }
}

/// What [`Model::create_session`] made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewSession {
    pub session: SessionId,
    pub window: WindowId,
    pub block: BlockId,
}

/// What [`Model::create_window`] made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewWindow {
    pub window: WindowId,
    pub block: BlockId,
}

/// Objects an operation removed. The caller owns the removed blocks, and with
/// them their terminal handles.
#[derive(Debug)]
pub struct Removed<H> {
    pub blocks: Vec<Block<H>>,
    pub windows: Vec<WindowId>,
    pub sessions: Vec<SessionId>,
    /// Clients that were attached to a removed session and are now detached.
    pub detached_clients: Vec<ClientId>,
}

impl<H> Default for Removed<H> {
    fn default() -> Self {
        Self {
            blocks: Vec::new(),
            windows: Vec::new(),
            sessions: Vec::new(),
            detached_clients: Vec::new(),
        }
    }
}

impl<H> Removed<H> {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
            && self.windows.is_empty()
            && self.sessions.is_empty()
            && self.detached_clients.is_empty()
    }
}

/// Why a model operation failed. A failed operation changes nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelError {
    NotFound(ObjectId),
    Layout(LayoutError),
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "{id} not found"),
            Self::Layout(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ModelError {}

impl From<LayoutError> for ModelError {
    fn from(e: LayoutError) -> Self {
        Self::Layout(e)
    }
}

/// Why a target string didn't resolve to exactly one object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    NotFound(String),
    /// More than one object matched at the first step that matched at all.
    Ambiguous {
        target: String,
        matches: Vec<ObjectId>,
    },
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(t) => write!(f, "no object matches {t:?}"),
            Self::Ambiguous { target, matches } => {
                write!(f, "{target:?} matches {} objects:", matches.len())?;
                for m in matches {
                    write!(f, " {m}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ResolveError {}

/// Where [`Model::resolve_window`] and [`Model::resolve_block`] look for
/// labels, positions and ID suffixes. Full IDs resolve anywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Every object on the server.
    Server,
    /// Objects in this session.
    Session(SessionId),
    /// Objects in this window (for windows, just the window itself).
    Window(WindowId),
}

/// A broken model invariant, found by [`Model::check_invariants`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvariantError(String);

impl fmt::Display for InvariantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid model: {}", self.0)
    }
}

impl std::error::Error for InvariantError {}

/// Every session, window, block and client on a server.
///
/// Serializes as maps from ID to object. Deserializing checks every
/// invariant; restored blocks have no terminal handle.
#[derive(Debug, Serialize, Deserialize)]
#[serde(bound = "", try_from = "ModelData<H>")]
pub struct Model<H = ()> {
    sessions: BTreeMap<SessionId, Session>,
    windows: BTreeMap<WindowId, Window>,
    blocks: BTreeMap<BlockId, Block<H>>,
    clients: BTreeMap<ClientId, Client>,
    /// Server configuration, not state: not serialized.
    #[serde(skip)]
    size_policy: SizePolicy,
    /// Ticks once per client action, for [`SizePolicy::LatestActive`].
    #[serde(skip)]
    clock: u64,
    /// The client that acted last: the one [`touch_client`](Self::touch_client)
    /// last marked.
    #[serde(skip)]
    latest_active: Option<ClientId>,
    /// Windows whose size changed since the last [`Model::take_resized`].
    #[serde(skip)]
    resized: BTreeSet<WindowId>,
}

#[derive(Deserialize)]
#[serde(bound = "")]
struct ModelData<H> {
    sessions: BTreeMap<SessionId, Session>,
    windows: BTreeMap<WindowId, Window>,
    blocks: BTreeMap<BlockId, Block<H>>,
    clients: BTreeMap<ClientId, Client>,
}

impl<H> TryFrom<ModelData<H>> for Model<H> {
    type Error = InvariantError;

    fn try_from(d: ModelData<H>) -> Result<Self, Self::Error> {
        let model = Self {
            sessions: d.sessions,
            windows: d.windows,
            blocks: d.blocks,
            clients: d.clients,
            size_policy: SizePolicy::default(),
            clock: 0,
            latest_active: None,
            resized: BTreeSet::new(),
        };
        model.check_invariants()?;
        Ok(model)
    }
}

impl<H> Default for Model<H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H> Model<H> {
    pub fn new() -> Self {
        Self {
            sessions: BTreeMap::new(),
            windows: BTreeMap::new(),
            blocks: BTreeMap::new(),
            clients: BTreeMap::new(),
            size_policy: SizePolicy::default(),
            clock: 0,
            latest_active: None,
            resized: BTreeSet::new(),
        }
    }

    /// Builds a model from saved sessions, windows and blocks, with no clients
    /// and no terminal handles: every block is not running until the runtime
    /// sets its terminal. Fails if two objects share an ID or an invariant
    /// doesn't hold.
    pub fn from_parts(
        sessions: impl IntoIterator<Item = Session>,
        windows: impl IntoIterator<Item = Window>,
        blocks: impl IntoIterator<Item = Block<()>>,
    ) -> Result<Self, InvariantError> {
        let mut model = Self::new();
        let dup = |id: ObjectId| Err(InvariantError(format!("{id} appears more than once")));
        for s in sessions {
            if let Some(s) = model.sessions.insert(s.id, s) {
                return dup(s.id.into());
            }
        }
        for w in windows {
            if let Some(w) = model.windows.insert(w.id, w) {
                return dup(w.id.into());
            }
        }
        for b in blocks {
            if model.blocks.contains_key(&b.id) {
                return dup(b.id.into());
            }
            model
                .blocks
                .insert(b.id, new_block(b.id, b.label, b.window));
        }
        model.check_invariants()?;
        Ok(model)
    }

    // ---- Lookup ----

    pub fn session(&self, id: SessionId) -> Option<&Session> {
        self.sessions.get(&id)
    }

    pub fn window(&self, id: WindowId) -> Option<&Window> {
        self.windows.get(&id)
    }

    pub fn block(&self, id: BlockId) -> Option<&Block<H>> {
        self.blocks.get(&id)
    }

    pub fn client(&self, id: ClientId) -> Option<&Client> {
        self.clients.get(&id)
    }

    /// Sessions in creation order (IDs are UUIDv7, so ID order).
    pub fn sessions(&self) -> impl Iterator<Item = &Session> {
        self.sessions.values()
    }

    /// Clients in connection order.
    pub fn clients(&self) -> impl Iterator<Item = &Client> {
        self.clients.values()
    }

    /// Windows in `scope`: sessions in order, each session's windows in tab
    /// order.
    pub fn windows_in(&self, scope: Scope) -> Vec<WindowId> {
        match scope {
            Scope::Server => self
                .sessions
                .values()
                .flat_map(|s| s.windows.iter().copied())
                .collect(),
            Scope::Session(s) => self
                .sessions
                .get(&s)
                .map(|s| s.windows.clone())
                .unwrap_or_default(),
            Scope::Window(w) => self.windows.get(&w).map(|w| w.id).into_iter().collect(),
        }
    }

    /// Blocks in `scope`: windows as in [`windows_in`](Self::windows_in), each
    /// window's blocks in reading order.
    pub fn blocks_in(&self, scope: Scope) -> Vec<BlockId> {
        self.windows_in(scope)
            .into_iter()
            .flat_map(|w| self.windows[&w].layout.blocks())
            .collect()
    }

    /// The runtime's handle to `block`'s terminal.
    pub fn terminal_mut(&mut self, block: BlockId) -> Option<&mut H> {
        self.blocks.get_mut(&block)?.terminal.as_mut()
    }

    /// Sets `block`'s terminal handle, returning the old one.
    pub fn set_terminal(&mut self, block: BlockId, terminal: H) -> Result<Option<H>, ModelError> {
        Ok(self.block_mut(block)?.terminal.replace(terminal))
    }

    /// Clears `block`'s terminal handle, returning it.
    pub fn take_terminal(&mut self, block: BlockId) -> Result<Option<H>, ModelError> {
        Ok(self.block_mut(block)?.terminal.take())
    }

    // ---- Creation ----

    /// Creates a session with one window holding one block.
    pub fn create_session(&mut self, label: Option<Label>) -> NewSession {
        let session = SessionId::new();
        let (window, block) = self.insert_window(session, None, DEFAULT_WINDOW_SIZE);
        self.sessions.insert(
            session,
            Session {
                id: session,
                label,
                windows: vec![window],
                active_window: window,
                size_policy: None,
            },
        );
        // A fixed default size applies from the start.
        self.apply_size_policy(session);
        self.resized.remove(&window);
        NewSession {
            session,
            window,
            block,
        }
    }

    /// Adds a window with one block as the session's last tab and makes it
    /// active.
    pub fn create_window(
        &mut self,
        session: SessionId,
        label: Option<Label>,
    ) -> Result<NewWindow, ModelError> {
        if !self.sessions.contains_key(&session) {
            return Err(ModelError::NotFound(session.into()));
        }
        // Every window of a session has the same size.
        let size = self.windows[&self.sessions[&session].active_window].size;
        let (window, block) = self.insert_window(session, label, size);
        let s = self.sessions.get_mut(&session).expect("checked above");
        s.windows.push(window);
        s.active_window = window;
        Ok(NewWindow { window, block })
    }

    /// Splits `target` and puts a new block on the `direction` side. The new
    /// block becomes its window's focused block; the session's active window
    /// doesn't change. Fails with [`LayoutError::NoSpace`] if either half
    /// would be smaller than [`MIN_BLOCK`] at the window's size.
    pub fn split(
        &mut self,
        target: BlockId,
        direction: Direction,
        label: Option<Label>,
    ) -> Result<BlockId, ModelError> {
        let window = self.block_ref(target)?.window;
        let block = BlockId::new();
        let w = self
            .windows
            .get_mut(&window)
            .expect("block's window exists");
        w.layout.split(target, direction, block, Some(w.size))?;
        w.focused = block;
        self.blocks.insert(block, new_block(block, label, window));
        Ok(block)
    }

    fn insert_window(
        &mut self,
        session: SessionId,
        label: Option<Label>,
        size: Size,
    ) -> (WindowId, BlockId) {
        let window = WindowId::new();
        let block = BlockId::new();
        self.blocks.insert(block, new_block(block, None, window));
        self.windows.insert(
            window,
            Window {
                id: window,
                label,
                session,
                layout: Layout::new(block),
                focused: block,
                size,
            },
        );
        (window, block)
    }

    // ---- Removal ----

    /// Closes `block`. Its sibling takes its area. If it was the window's
    /// last block the window closes too, and so on up to the session.
    pub fn close_block(&mut self, block: BlockId) -> Result<Removed<H>, ModelError> {
        let mut removed = self.unlink_block(block)?;
        removed
            .blocks
            .push(self.blocks.remove(&block).expect("checked by unlink"));
        Ok(removed)
    }

    /// Closes `window` and its blocks. If it was the session's last window the
    /// session closes too.
    pub fn close_window(&mut self, window: WindowId) -> Result<Removed<H>, ModelError> {
        let blocks = self.window_ref(window)?.layout.blocks();
        let mut removed = self.unlink_window(window);
        removed
            .blocks
            .extend(blocks.into_iter().filter_map(|b| self.blocks.remove(&b)));
        Ok(removed)
    }

    /// Closes `session` with all its windows and blocks, detaching its
    /// clients.
    pub fn close_session(&mut self, session: SessionId) -> Result<Removed<H>, ModelError> {
        let windows = self.session_ref(session)?.windows.clone();
        let mut removed = Removed::default();
        for w in windows {
            let blocks = self.windows[&w].layout.blocks();
            self.windows.remove(&w);
            removed.windows.push(w);
            removed
                .blocks
                .extend(blocks.into_iter().filter_map(|b| self.blocks.remove(&b)));
        }
        self.drop_session(session, &mut removed);
        Ok(removed)
    }

    /// Removes the session record and detaches its clients.
    fn drop_session(&mut self, session: SessionId, removed: &mut Removed<H>) {
        self.sessions.remove(&session);
        removed.sessions.push(session);
        for c in self.clients.values_mut() {
            if c.attached == Some(session) {
                c.attached = None;
                removed.detached_clients.push(c.id);
            }
        }
    }

    /// Takes `block` out of its window's layout without dropping it, closing
    /// the window (and session) if it was the last block there.
    fn unlink_block(&mut self, block: BlockId) -> Result<Removed<H>, ModelError> {
        let window = self.block_ref(block)?.window;
        let w = self
            .windows
            .get_mut(&window)
            .expect("block's window exists");
        match w.layout.remove(block) {
            Ok(heir) => {
                if w.focused == block {
                    w.focused = heir;
                }
                Ok(Removed::default())
            }
            Err(LayoutError::LastBlock(_)) => Ok(self.unlink_window(window)),
            Err(e) => Err(e.into()),
        }
    }

    /// Removes `window` from the model, leaving its blocks for the caller.
    fn unlink_window(&mut self, window: WindowId) -> Removed<H> {
        let session = self.windows[&window].session;
        let s = &self.sessions[&session];
        if s.windows.len() == 1 {
            let mut removed = Removed::default();
            self.windows.remove(&window);
            removed.windows.push(window);
            self.drop_session(session, &mut removed);
            return removed;
        }
        self.windows.remove(&window);
        let s = self.sessions.get_mut(&session).expect("exists");
        let index = s.windows.iter().position(|&w| w == window).expect("listed");
        s.windows.remove(index);
        if s.active_window == window {
            s.active_window = s.windows[index.min(s.windows.len() - 1)];
        }
        Removed {
            windows: vec![window],
            ..Removed::default()
        }
    }

    // ---- Layout ----

    /// Grows `block` towards `direction` by `delta` (see [`Layout::resize`]),
    /// keeping every block at least [`MIN_BLOCK`] at the window's size.
    pub fn resize(
        &mut self,
        block: BlockId,
        direction: Direction,
        delta: f64,
    ) -> Result<f64, ModelError> {
        let w = self.window_of(block)?;
        Ok(w.layout.resize(block, direction, delta, Some(w.size))?)
    }

    /// Moves the divider on `block`'s `direction` side to a column or row of
    /// its window (see [`Layout::place_divider`]).
    pub fn place_divider(
        &mut self,
        block: BlockId,
        direction: Direction,
        to: u16,
    ) -> Result<f64, ModelError> {
        let w = self.window_of(block)?;
        Ok(w.layout.place_divider(block, direction, to, w.size)?)
    }

    /// Sets the divider on `block`'s `direction` side (see
    /// [`Layout::set_divider`]), keeping every block at least [`MIN_BLOCK`]
    /// at the window's size.
    pub fn set_divider(
        &mut self,
        block: BlockId,
        direction: Direction,
        ratio: f64,
    ) -> Result<f64, ModelError> {
        let w = self.window_of(block)?;
        Ok(w.layout
            .set_divider(block, direction, ratio, Some(w.size))?)
    }

    /// Swaps two blocks' places, within a window or across windows. Focus
    /// stays with the block in a same-window swap and with the place in a
    /// cross-window one.
    pub fn swap_blocks(&mut self, a: BlockId, b: BlockId) -> Result<(), ModelError> {
        let wa = self.block_ref(a)?.window;
        let wb = self.block_ref(b)?.window;
        if wa == wb {
            return Ok(self.window_of(a)?.layout.swap(a, b)?);
        }
        for (w, from, to) in [(wa, a, b), (wb, b, a)] {
            let w = self.windows.get_mut(&w).expect("exists");
            w.layout.replace(from, to)?;
            if w.focused == from {
                w.focused = to;
            }
        }
        self.blocks.get_mut(&a).expect("exists").window = wb;
        self.blocks.get_mut(&b).expect("exists").window = wa;
        Ok(())
    }

    /// Moves `block` next to `target` (possibly in another window), on
    /// `target`'s `direction` side, and makes it that window's focused block.
    /// `block`'s old place goes to its sibling; if it was alone in its window,
    /// that window closes.
    ///
    /// The active window doesn't change, except that if the closed window was
    /// active and `target`'s window is in the same session, `target`'s window
    /// becomes active, rather than whichever tab took the closed one's place.
    ///
    /// Fails with [`LayoutError::NoSpace`], changing nothing, if `target`
    /// (after `block` leaves, when they share a window) has no room for
    /// `block` beside it.
    pub fn move_block(
        &mut self,
        block: BlockId,
        target: BlockId,
        direction: Direction,
    ) -> Result<Removed<H>, ModelError> {
        let source = self.block_ref(block)?.window;
        let dest = self.block_ref(target)?.window;
        if block == target {
            return Err(LayoutError::SameBlock(block).into());
        }
        let d = &self.windows[&dest];
        if source == dest {
            let mut after = d.layout.clone();
            after.remove(block)?;
            after.check_split(target, direction, Some(d.size))?;
        } else {
            d.layout.check_split(target, direction, Some(d.size))?;
        }
        let session = self.windows[&dest].session;
        let follow = self.windows[&source].session == session
            && self.sessions[&session].active_window == source;
        let removed = self.unlink_block(block)?;
        if follow && removed.windows.contains(&source) {
            self.sessions
                .get_mut(&session)
                .expect("dest's session survives")
                .active_window = dest;
        }
        let w = self
            .windows
            .get_mut(&dest)
            .expect("target's window survives");
        let size = w.size;
        w.layout
            .split(target, direction, block, Some(size))
            .expect("checked above");
        w.focused = block;
        self.blocks.get_mut(&block).expect("exists").window = dest;
        Ok(removed)
    }

    // ---- Focus ----

    /// Focuses `block` in its window and makes that window the session's
    /// active one.
    pub fn focus(&mut self, block: BlockId) -> Result<(), ModelError> {
        let window = self.block_ref(block)?.window;
        let w = self.windows.get_mut(&window).expect("exists");
        w.focused = block;
        let session = w.session;
        self.sessions
            .get_mut(&session)
            .expect("exists")
            .active_window = window;
        Ok(())
    }

    /// Moves `window`'s focus to the neighbouring block in `direction`, as
    /// the window is laid out in cells (see [`Layout::cell_neighbor`]).
    /// Returns the newly focused block, or `None` (focus unchanged) if there
    /// is no block that way.
    pub fn focus_direction(
        &mut self,
        window: WindowId,
        direction: Direction,
    ) -> Result<Option<BlockId>, ModelError> {
        let w = self
            .windows
            .get_mut(&window)
            .ok_or(ModelError::NotFound(window.into()))?;
        let next = w.layout.cell_neighbor(w.focused, direction, w.size)?;
        if let Some(b) = next {
            w.focused = b;
        }
        Ok(next)
    }

    /// Makes `window` its session's active window.
    pub fn select_window(&mut self, window: WindowId) -> Result<(), ModelError> {
        let session = self.window_ref(window)?.session;
        self.sessions
            .get_mut(&session)
            .expect("exists")
            .active_window = window;
        Ok(())
    }

    /// Gives `window` the place `to` among its session's windows, counting
    /// from 0, or the last one if there are fewer. The others keep their
    /// order, and the active window stays active.
    pub fn move_window(&mut self, window: WindowId, to: usize) -> Result<(), ModelError> {
        let session = self.window_ref(window)?.session;
        let windows = &mut self.sessions.get_mut(&session).expect("exists").windows;
        windows.retain(|w| *w != window);
        windows.insert(to.min(windows.len()), window);
        Ok(())
    }

    // ---- Labels ----

    /// Sets or clears an object's label, returning the old one.
    pub fn set_label(
        &mut self,
        id: impl Into<ObjectId>,
        label: Option<Label>,
    ) -> Result<Option<Label>, ModelError> {
        let id = id.into();
        let slot = match id {
            ObjectId::SessionId(i) => self.sessions.get_mut(&i).map(|o| &mut o.label),
            ObjectId::WindowId(i) => self.windows.get_mut(&i).map(|o| &mut o.label),
            ObjectId::BlockId(i) => self.blocks.get_mut(&i).map(|o| &mut o.label),
            ObjectId::ClientId(i) => self.clients.get_mut(&i).map(|o| &mut o.label),
        };
        let slot = slot.ok_or(ModelError::NotFound(id))?;
        Ok(std::mem::replace(slot, label))
    }

    // ---- Clients ----

    /// Registers a newly connected client, not attached to any session.
    pub fn connect_client(&mut self, label: Option<Label>) -> ClientId {
        let id = ClientId::new();
        self.clients.insert(
            id,
            Client {
                id,
                label,
                attached: None,
                size: None,
                last_active: 0,
            },
        );
        id
    }

    /// Removes `client`. Its session's windows may resize to another client.
    pub fn disconnect_client(&mut self, client: ClientId) -> Result<Client, ModelError> {
        let c = self
            .clients
            .remove(&client)
            .ok_or(ModelError::NotFound(client.into()))?;
        if let Some(s) = c.attached {
            self.apply_size_policy(s);
        }
        Ok(c)
    }

    /// Attaches `client` to `session`, replacing any earlier attachment.
    /// Attaching counts as activity (see [`touch_client`](Self::touch_client)).
    pub fn attach(&mut self, client: ClientId, session: SessionId) -> Result<(), ModelError> {
        self.session_ref(session)?;
        let old = self.client_mut(client)?.attached.replace(session);
        if let Some(old) = old.filter(|&old| old != session) {
            self.apply_size_policy(old);
        }
        self.touch_client(client)
    }

    /// Detaches `client`, returning the session it was attached to. That
    /// session's windows may resize to another client.
    pub fn detach(&mut self, client: ClientId) -> Result<Option<SessionId>, ModelError> {
        let old = self.client_mut(client)?.attached.take();
        if let Some(s) = old {
            self.apply_size_policy(s);
        }
        Ok(old)
    }

    /// Records `client`'s viewport in cells (`None` if it has none, say while
    /// minimized) and resizes its session's windows if the policy says so.
    /// A resize the user made counts as activity; others don't (see
    /// [`SizeCause`]).
    pub fn set_client_size(
        &mut self,
        client: ClientId,
        size: Option<Size>,
        cause: SizeCause,
    ) -> Result<(), ModelError> {
        self.client_mut(client)?.size = size;
        match cause {
            SizeCause::User => self.touch_client(client),
            SizeCause::Automatic => {
                if let Some(s) = self.clients[&client].attached {
                    self.apply_size_policy(s);
                }
                Ok(())
            }
        }
    }

    /// Marks `client` as the most recently active one. Call it for input the
    /// user sends: keystrokes, pastes, mouse clicks and scrolls in a pane.
    /// Not for focus alone, so glancing at another device doesn't take the
    /// size. Under [`SizePolicy::LatestActive`] the client's viewport then
    /// sets its session's size.
    pub fn touch_client(&mut self, client: ClientId) -> Result<(), ModelError> {
        self.clock += 1;
        let clock = self.clock;
        let c = self.client_mut(client)?;
        c.last_active = clock;
        let attached = c.attached;
        self.latest_active = Some(client);
        if let Some(s) = attached {
            self.apply_size_policy(s);
        }
        Ok(())
    }

    /// The client that acted most recently (attached, typed, or resized
    /// its viewport itself), if any has.
    pub fn latest_active(&self) -> Option<ClientId> {
        self.latest_active
    }

    /// The server's default size policy, from its config.
    pub fn default_size_policy(&self) -> SizePolicy {
        self.size_policy
    }

    /// Sets the server's default size policy and applies it to every
    /// session without an override.
    pub fn set_default_size_policy(&mut self, policy: SizePolicy) {
        self.size_policy = policy;
        let sessions: Vec<_> = self.sessions.keys().copied().collect();
        for s in sessions {
            self.apply_size_policy(s);
        }
    }

    /// Overrides the size policy for `session`, or with `None` returns it to
    /// the server default. Returns the old override. The override is saved
    /// with the session.
    pub fn set_session_size_policy(
        &mut self,
        session: SessionId,
        policy: Option<SizePolicy>,
    ) -> Result<Option<SizePolicy>, ModelError> {
        let s = self
            .sessions
            .get_mut(&session)
            .ok_or(ModelError::NotFound(session.into()))?;
        let old = std::mem::replace(&mut s.size_policy, policy);
        self.apply_size_policy(session);
        Ok(old)
    }

    /// The policy in force for `session`: its override, else the default.
    pub fn size_policy_of(&self, session: SessionId) -> Result<SizePolicy, ModelError> {
        Ok(self
            .session_ref(session)?
            .size_policy
            .unwrap_or(self.size_policy))
    }

    /// Windows whose size changed since the last call, so the runtime can
    /// resize their blocks' terminals (to [`Window::cells`]). Layout
    /// operations change block sizes without changing the window's; the
    /// runtime handles those where it calls them.
    pub fn take_resized(&mut self) -> Vec<WindowId> {
        std::mem::take(&mut self.resized)
            .into_iter()
            .filter(|w| self.windows.contains_key(w))
            .collect()
    }

    /// The size the session's policy picks for its windows, held to the
    /// largest pane ([`Size::capped`]). `None` when it depends on clients
    /// and no attached client has reported a size.
    fn policy_size(&self, session: SessionId) -> Option<Size> {
        let sizes = || self.clients_of(session).filter_map(|c| c.size);
        let size = match self.size_policy_of(session).ok()? {
            // Ties (as among clients restored with no activity) go to the
            // most recently connected.
            SizePolicy::LatestActive => self
                .clients_of(session)
                .filter_map(|c| Some((c.last_active, c.size?)))
                .max_by_key(|&(t, _)| t)
                .map(|(_, size)| size),
            SizePolicy::Smallest => {
                sizes().reduce(|a, b| Size::new(a.cols.min(b.cols), a.rows.min(b.rows)))
            }
            SizePolicy::Fixed(size) => Some(size),
        };
        size.map(Size::capped)
    }

    /// Resizes `session`'s windows to the policy's pick. With no client to
    /// pick from, windows keep their size.
    fn apply_size_policy(&mut self, session: SessionId) {
        let Some(size) = self.policy_size(session) else {
            return;
        };
        let Some(s) = self.sessions.get(&session) else {
            return;
        };
        for w in &s.windows {
            let win = self.windows.get_mut(w).expect("listed windows exist");
            if win.size != size {
                win.size = size;
                self.resized.insert(*w);
            }
        }
    }

    /// Clients attached to `session`.
    pub fn clients_of(&self, session: SessionId) -> impl Iterator<Item = &Client> {
        self.clients
            .values()
            .filter(move |c| c.attached == Some(session))
    }

    // ---- Target resolution ----

    /// Resolves a target string to a session. Tries, in order: full ID
    /// (`session:<uuid>` or a bare UUID), label, 1-based position, then
    /// a suffix of the ID. The first step with any match decides; more than
    /// one match there is an error.
    pub fn resolve_session(&self, target: &str) -> Result<SessionId, ResolveError> {
        let candidates = self.sessions.values().map(|s| (s.id, s.label.as_ref()));
        resolve(target, candidates, |id| self.sessions.contains_key(&id))
    }

    /// Resolves a target string as [`resolve_session`](Self::resolve_session)
    /// does, but with `only` as the one candidate for labels, positions and
    /// suffixes (so position 1 is `only`). A full ID still resolves to any
    /// session, so check the result.
    pub fn resolve_session_among(
        &self,
        target: &str,
        only: SessionId,
    ) -> Result<SessionId, ResolveError> {
        let candidates = self
            .sessions
            .get(&only)
            .map(|s| (s.id, s.label.as_ref()))
            .into_iter();
        resolve(target, candidates, |id| self.sessions.contains_key(&id))
    }

    /// Resolves a target string to a window within `scope`, as
    /// [`resolve_session`](Self::resolve_session) does. Positions count across
    /// the scope in [`windows_in`](Self::windows_in) order.
    pub fn resolve_window(&self, target: &str, scope: Scope) -> Result<WindowId, ResolveError> {
        let candidates = self
            .windows_in(scope)
            .into_iter()
            .map(|w| (w, self.windows[&w].label.as_ref()));
        resolve(target, candidates, |id| self.windows.contains_key(&id))
    }

    /// Resolves a target string to a block within `scope`, as
    /// [`resolve_session`](Self::resolve_session) does. Positions count across
    /// the scope in [`blocks_in`](Self::blocks_in) order.
    pub fn resolve_block(&self, target: &str, scope: Scope) -> Result<BlockId, ResolveError> {
        let candidates = self
            .blocks_in(scope)
            .into_iter()
            .map(|b| (b, self.blocks[&b].label.as_ref()));
        resolve(target, candidates, |id| self.blocks.contains_key(&id))
    }

    /// Resolves a target string to a client, as
    /// [`resolve_session`](Self::resolve_session) does.
    pub fn resolve_client(&self, target: &str) -> Result<ClientId, ResolveError> {
        let candidates = self.clients.values().map(|c| (c.id, c.label.as_ref()));
        resolve(target, candidates, |id| self.clients.contains_key(&id))
    }

    // ---- Invariants ----

    /// Checks every invariant listed in the [module docs](self).
    pub fn check_invariants(&self) -> Result<(), InvariantError> {
        let fail = |msg: String| Err(InvariantError(msg));
        let mut listed = BTreeSet::new();
        for (&id, s) in &self.sessions {
            if s.id != id {
                return fail(format!("session stored under {id} has ID {}", s.id));
            }
            if s.windows.is_empty() {
                return fail(format!("{id} has no windows"));
            }
            if !s.windows.contains(&s.active_window) {
                return fail(format!("{id}'s active window is not one of its windows"));
            }
            for w in &s.windows {
                if !listed.insert(*w) {
                    return fail(format!("{w} is listed more than once"));
                }
                match self.windows.get(w) {
                    Some(win) if win.session == id => {}
                    _ => return fail(format!("{id} lists {w}, which is missing or elsewhere")),
                }
            }
        }
        // Every listed window exists and is distinct, so equal counts mean
        // every window is listed.
        if listed.len() != self.windows.len() {
            return fail("a window is not listed by any session".into());
        }
        let mut in_layouts = 0;
        for (&id, w) in &self.windows {
            if w.id != id {
                return fail(format!("window stored under {id} has ID {}", w.id));
            }
            if !self.sessions.contains_key(&w.session) {
                return fail(format!("{id}'s session {} is missing", w.session));
            }
            w.layout
                .validate()
                .or_else(|e| fail(format!("{id}'s layout: {e}")))?;
            if !w.layout.contains(w.focused) {
                return fail(format!("{id}'s focused block is not in its layout"));
            }
            for b in w.layout.blocks() {
                in_layouts += 1;
                match self.blocks.get(&b) {
                    Some(block) if block.window == id => {}
                    _ => {
                        return fail(format!(
                            "{id}'s layout has {b}, which is missing or elsewhere"
                        ));
                    }
                }
            }
        }
        if in_layouts != self.blocks.len() {
            return fail("a block is not in exactly one layout".into());
        }
        for (&id, b) in &self.blocks {
            if b.id != id {
                return fail(format!("block stored under {id} has ID {}", b.id));
            }
        }
        for (&id, c) in &self.clients {
            if c.id != id {
                return fail(format!("client stored under {id} has ID {}", c.id));
            }
            if let Some(s) = c.attached
                && !self.sessions.contains_key(&s)
            {
                return fail(format!("{id} is attached to missing {s}"));
            }
        }
        Ok(())
    }

    // ---- Helpers ----

    fn session_ref(&self, id: SessionId) -> Result<&Session, ModelError> {
        self.sessions
            .get(&id)
            .ok_or(ModelError::NotFound(id.into()))
    }

    fn window_ref(&self, id: WindowId) -> Result<&Window, ModelError> {
        self.windows.get(&id).ok_or(ModelError::NotFound(id.into()))
    }

    fn block_ref(&self, id: BlockId) -> Result<&Block<H>, ModelError> {
        self.blocks.get(&id).ok_or(ModelError::NotFound(id.into()))
    }

    fn block_mut(&mut self, id: BlockId) -> Result<&mut Block<H>, ModelError> {
        self.blocks
            .get_mut(&id)
            .ok_or(ModelError::NotFound(id.into()))
    }

    fn client_mut(&mut self, id: ClientId) -> Result<&mut Client, ModelError> {
        self.clients
            .get_mut(&id)
            .ok_or(ModelError::NotFound(id.into()))
    }

    fn window_of(&mut self, block: BlockId) -> Result<&mut Window, ModelError> {
        let window = self.block_ref(block)?.window;
        Ok(self.windows.get_mut(&window).expect("exists"))
    }
}

fn new_block<H>(id: BlockId, label: Option<Label>, window: WindowId) -> Block<H> {
    Block {
        id,
        label,
        window,
        terminal: None,
    }
}

/// An ID type that target resolution can work with.
trait TargetId: Copy + Eq + std::str::FromStr + Into<ObjectId> {
    fn from_uuid(uuid: uuid::Uuid) -> Self;
    fn uuid(&self) -> uuid::Uuid;
}

macro_rules! target_id {
    ($($t:ty),*) => {$(
        impl TargetId for $t {
            fn from_uuid(uuid: uuid::Uuid) -> Self {
                <$t>::from_uuid(uuid)
            }
            fn uuid(&self) -> uuid::Uuid {
                *self.as_uuid()
            }
        }
    )*};
}
target_id!(SessionId, WindowId, BlockId, ClientId);

fn resolve<'a, I: TargetId>(
    target: &str,
    candidates: impl Iterator<Item = (I, Option<&'a Label>)>,
    exists: impl Fn(I) -> bool,
) -> Result<I, ResolveError> {
    let not_found = || ResolveError::NotFound(target.to_owned());
    if target.is_empty() {
        return Err(not_found());
    }
    // 1. Full ID, anywhere.
    let full = target
        .parse::<I>()
        .ok()
        .or_else(|| uuid::Uuid::try_parse(target).ok().map(I::from_uuid));
    if let Some(id) = full {
        return if exists(id) { Ok(id) } else { Err(not_found()) };
    }
    let candidates: Vec<(I, Option<&Label>)> = candidates.collect();
    let pick = |matches: Vec<I>| match matches.as_slice() {
        [] => None,
        [one] => Some(Ok(*one)),
        _ => Some(Err(ResolveError::Ambiguous {
            target: target.to_owned(),
            matches: matches.into_iter().map(Into::into).collect(),
        })),
    };
    // 2. Label.
    let by_label = candidates
        .iter()
        .filter(|(_, l)| l.is_some_and(|l| l.as_str() == target))
        .map(|(id, _)| *id)
        .collect();
    if let Some(r) = pick(by_label) {
        return r;
    }
    // 3. Position, 1-based.
    if target.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = target.parse::<usize>()
        && let Some((id, _)) = n.checked_sub(1).and_then(|i| candidates.get(i))
    {
        return Ok(*id);
    }
    // 4. ID suffix, case-insensitive, with or without hyphens.
    let needle = target.to_ascii_lowercase();
    if needle.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        let by_suffix = candidates
            .iter()
            .filter(|(id, _)| {
                let u = id.uuid();
                u.hyphenated().to_string().ends_with(&needle)
                    || u.simple().to_string().ends_with(&needle)
            })
            .map(|(id, _)| *id)
            .collect();
        if let Some(r) = pick(by_suffix) {
            return r;
        }
    }
    Err(not_found())
}
