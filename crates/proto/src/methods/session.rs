//! `session.*`: sessions, windows and their layout of blocks.
//!
//! Objects are named on the wire by their ID's text form, `<kind>:<uuid>`
//! (`session:0193…`). Params that pick an existing object take a *target*
//! string instead, which the server resolves in this order: full ID (with or
//! without the `<kind>:` prefix), label, 1-based position, then a suffix of
//! the ID. No match is `not_found`; more than one at the first step that
//! matches is `ambiguous`.
//!
//! Every method that makes a block starts a program in it: `command` if
//! given (an argv array, looked up on `PATH` unless it holds a `/`), else
//! the server's default, the user's login shell.
//!
//! Every window of a session has one size in cells, which the session's
//! size policy picks from the viewports of the clients attached to it
//! (`session.attach`, then viewport frames on the data plane). See
//! `spec/data-plane.md` for the policy.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::events::{StatusRecord, StatusState};
use super::{Access, Method, NoParams, Target};

/// How a split divides its area, as error data names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    /// Side by side: the split divides columns.
    Horizontal,
    /// Stacked: the split divides rows.
    Vertical,
}

/// The `data` of a `no_space` error: the block that has no room, and how
/// many cells it has and needs along the split's axis.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoSpaceData {
    pub block: String,
    pub orientation: Orientation,
    /// Columns (horizontal) or rows (vertical) the block has.
    #[schemars(range(max = u16::MAX))]
    pub have: u16,
    /// What it would need for the change to fit.
    #[schemars(range(max = u16::MAX))]
    pub need: u16,
}

/// The `data` of a `too_large` error: the layout would need `need` cells
/// along `orientation`, more than the 65,535 any window has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TooLargeData {
    pub orientation: Orientation,
    #[schemars(range(max = u32::MAX))]
    pub need: u32,
}

/// A size in terminal cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CellSize {
    #[schemars(range(max = u16::MAX))]
    pub cols: u16,
    #[schemars(range(max = u16::MAX))]
    pub rows: u16,
}

/// The largest pane, on each side: an 8K screen full of 4 pixel wide cells
/// fits. A size field goes to 65,535 by 65,535, whose terminal would take
/// all the memory there is, so the server holds windows to this and
/// clients refuse panes past it.
pub const MAX_PANE_SIDE: u16 = 4096;

/// The largest pane, in cells.
pub const MAX_PANE_CELLS: u32 = 1 << 22;

impl CellSize {
    /// Whether a pane of this size is one to make a terminal for: neither
    /// side 0 or past [`MAX_PANE_SIDE`], and at most [`MAX_PANE_CELLS`].
    pub fn fits(self) -> bool {
        let side = 1..=MAX_PANE_SIDE;
        side.contains(&self.cols)
            && side.contains(&self.rows)
            && u32::from(self.cols) * u32::from(self.rows) <= MAX_PANE_CELLS
    }

    /// This size held to the limits: each side to [`MAX_PANE_SIDE`], then
    /// the rows to what [`MAX_PANE_CELLS`] leaves for the columns. Sides of
    /// 0 stay 0.
    pub fn capped(self) -> CellSize {
        let cols = self.cols.min(MAX_PANE_SIDE);
        let mut rows = self.rows.min(MAX_PANE_SIDE);
        if cols > 0 && u32::from(cols) * u32::from(rows) > MAX_PANE_CELLS {
            // At most 4096, since cols is at least 1024 here.
            rows = (MAX_PANE_CELLS / u32::from(cols)) as u16;
        }
        CellSize { cols, rows }
    }
}

/// A block's area in whole cells, from its window's top left corner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CellArea {
    #[schemars(range(max = u16::MAX))]
    pub col: u16,
    #[schemars(range(max = u16::MAX))]
    pub row: u16,
    #[schemars(range(max = u16::MAX))]
    pub cols: u16,
    #[schemars(range(max = u16::MAX))]
    pub rows: u16,
}

/// A direction on screen, for splitting and resizing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// What a close removed. Closing a window's last block closes the window,
/// and closing a session's last window closes the session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Closed {
    /// Block IDs, innermost objects first.
    pub blocks: Vec<String>,
    pub windows: Vec<String>,
    pub sessions: Vec<String>,
}

// ---- session.create ----

/// `session.create`: a new session with one window holding one block.
pub struct SessionCreate;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionCreateParams {
    /// The session's label: 1 to 64 ASCII letters, digits, `-`, `_` and
    /// `.`, starting with a letter, digit or `_`, and not all digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The program to run in the first block, as an argv array. Default:
    /// the user's login shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub command: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionCreateResult {
    pub session: String,
    pub window: String,
    pub block: String,
}

impl Method for SessionCreate {
    const NAME: &'static str = "session.create";
    const ACCESS: Access = Access::Sessions;
    const SUMMARY: &'static str = "Create a session with one window running a program";
    type Params = SessionCreateParams;
    type Result = SessionCreateResult;
}

// ---- session.list ----

/// `session.list`: every session with its windows and blocks.
pub struct SessionList;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionListResult {
    /// Sessions in creation order.
    pub sessions: Vec<SessionInfo>,
    /// The `seq` of the last event the server published before it read
    /// these: a client that subscribed to events first can skip the ones at
    /// or below it, which the result already includes.
    #[schemars(range(max = u64::MAX))]
    pub event_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The window clients show for this session.
    pub active_window: String,
    /// Windows in tab order.
    pub windows: Vec<WindowInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WindowInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The window's size, shared by every window of its session: what the
    /// session's size policy picked from the attached clients' viewports.
    pub size: CellSize,
    /// The size the window's blocks are laid out at: `size`, grown in
    /// either dimension where the layout needs more to give every block
    /// the minimum (2x1 cells). A client draws the window at this size,
    /// letterboxed or scaled to fit its viewport.
    pub effective_size: CellSize,
    /// The block with input focus.
    pub focused: String,
    /// Blocks in reading order (top to bottom, left to right).
    pub blocks: Vec<BlockInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlockInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Where the block sits in its window, in the server's rounding: its
    /// pane's size, within `effective_size`. Clients draw these rects
    /// rather than work out their own from the layout.
    pub area: CellArea,
    /// Whether a program runs in the block. Blocks restored after a server
    /// restart are not running.
    pub running: bool,
    /// The terminal title (OSC 0 or 2), if its program set one. Program
    /// text: show it sanitized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Its working directory (OSC 7), when the server reports them and the
    /// program said. A path that isn't UTF-8 has U+FFFD in place of its bad
    /// bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Its program status records (OSC 7501), left out when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<BlockStatus>,
}

/// A block's whole program status table, as `status_changed` events build
/// it up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlockStatus {
    /// The block's rolled-up state: its most urgent record's.
    pub state: StatusState,
    /// Every record, in id order.
    pub records: Vec<StatusEntry>,
}

/// One program status record and its id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusEntry {
    /// The record's id path, such as `build/test`; empty for the root
    /// record.
    pub id: String,
    pub record: StatusRecord,
}

impl Method for SessionList {
    const NAME: &'static str = "session.list";
    const ACCESS: Access = Access::Read(Target::Filtered);
    const SUMMARY: &'static str = "List sessions with their windows and blocks";
    type Params = NoParams;
    type Result = SessionListResult;
}

// ---- session.attach ----

/// `session.attach`: show a session on this connection. From then on the
/// connection's viewport (viewport frames) counts towards the size of the
/// session's windows, under the session's size policy, and attaching
/// counts as activity, which under the default policy hands the size to
/// this client. A connection is attached to one session at a time:
/// attaching to another detaches it from the first.
pub struct Attach;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachParams {
    /// Target: the session to attach to.
    pub session: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachResult {
    /// The session as it is after attaching: if this client's viewport
    /// took over the size, its windows already have the new one.
    pub session: SessionInfo,
    /// The `seq` of the last event published before the session was read,
    /// as in `session.list`.
    #[schemars(range(max = u64::MAX))]
    pub event_seq: u64,
}

impl Method for Attach {
    const NAME: &'static str = "session.attach";
    const ACCESS: Access = Access::Read(Target::SessionParam);
    const SUMMARY: &'static str = "Attach this connection to a session, so its windows fit it";
    type Params = AttachParams;
    type Result = AttachResult;
}

// ---- session.detach ----

/// `session.detach`: stop showing the attached session. Its windows may
/// resize to the clients still attached.
pub struct Detach;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DetachResult {
    /// The session this connection was attached to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

impl Method for Detach {
    const NAME: &'static str = "session.detach";
    const ACCESS: Access = Access::Read(Target::Attached);
    const SUMMARY: &'static str = "Detach this connection from its session";
    type Params = NoParams;
    type Result = DetachResult;
}

// ---- session.close ----

/// `session.close`: close a session, stopping every program in it.
pub struct SessionClose;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionCloseParams {
    /// Target: the session to close.
    pub session: String,
}

impl Method for SessionClose {
    const NAME: &'static str = "session.close";
    const ACCESS: Access = Access::Sessions;
    const SUMMARY: &'static str = "Close a session and stop its programs";
    type Params = SessionCloseParams;
    type Result = Closed;
}

// ---- session.new_window ----

/// `session.new_window`: add a window (tab) with one block to a session,
/// as its last tab, and make it the active window.
pub struct NewWindow;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewWindowParams {
    /// Target: the session to add the window to.
    pub session: String,
    /// The window's label (same rules as a session's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The program to run in the window's block. Default: the user's login
    /// shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub command: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewWindowResult {
    pub window: String,
    pub block: String,
}

impl Method for NewWindow {
    const NAME: &'static str = "session.new_window";
    const ACCESS: Access = Access::Sessions;
    const SUMMARY: &'static str = "Add a window to a session, running a program";
    type Params = NewWindowParams;
    type Result = NewWindowResult;
}

// ---- session.select_window ----

/// `session.select_window`: make a window its session's active one, the one
/// clients show. Every client of the session sees the change.
pub struct SelectWindow;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectWindowParams {
    /// Target: the window to make active.
    pub window: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectWindowResult {
    /// The window's session.
    pub session: String,
    /// The window `window` resolved to.
    pub window: String,
}

impl Method for SelectWindow {
    const NAME: &'static str = "session.select_window";
    const ACCESS: Access = Access::Input(Target::WindowParam);
    const SUMMARY: &'static str = "Make a window its session's active one";
    type Params = SelectWindowParams;
    type Result = SelectWindowResult;
}

// ---- session.move_window ----

/// `session.move_window`: give a window another place among its session's
/// tabs. The others keep their order.
pub struct MoveWindow;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveWindowParams {
    /// Target: the window to move.
    pub window: String,
    /// The place it has afterwards, counting from 1. Past the last one
    /// means last.
    #[schemars(range(min = 1, max = u32::MAX))]
    pub to: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveWindowResult {
    /// The window's session.
    pub session: String,
    /// The session's windows, in their new order.
    pub windows: Vec<String>,
}

impl Method for MoveWindow {
    const NAME: &'static str = "session.move_window";
    const ACCESS: Access = Access::Sessions;
    const SUMMARY: &'static str = "Move a window to another place among its session's tabs";
    type Params = MoveWindowParams;
    type Result = MoveWindowResult;
}

// ---- session.focus_block ----

/// `session.focus_block`: give a block its window's focus, and make that
/// window its session's active one. Every client of the session sees the
/// change.
pub struct FocusBlock;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FocusBlockParams {
    /// Target: the block to focus.
    pub block: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FocusBlockResult {
    /// The block's session.
    pub session: String,
    /// The block's window, now active.
    pub window: String,
    /// The block `block` resolved to.
    pub block: String,
}

impl Method for FocusBlock {
    const NAME: &'static str = "session.focus_block";
    const ACCESS: Access = Access::Input(Target::BlockParam);
    const SUMMARY: &'static str = "Focus a block and make its window active";
    type Params = FocusBlockParams;
    type Result = FocusBlockResult;
}

// ---- session.set_label ----

/// `session.set_label`: set or clear a session's label.
pub struct SetLabel;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetLabelParams {
    /// Target: the session to label.
    pub session: String,
    /// The new label (same rules as in `session.create`). Left out: clear
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetLabelResult {
    /// The session `session` resolved to.
    pub session: String,
}

impl Method for SetLabel {
    const NAME: &'static str = "session.set_label";
    const ACCESS: Access = Access::Sessions;
    const SUMMARY: &'static str = "Set or clear a session's label";
    type Params = SetLabelParams;
    type Result = SetLabelResult;
}

// ---- session.set_window_label ----

/// `session.set_window_label`: set or clear a window's label.
pub struct SetWindowLabel;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetWindowLabelParams {
    /// Target: the window to label.
    pub window: String,
    /// The new label (same rules as a session's). Left out: clear it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetWindowLabelResult {
    /// The window `window` resolved to.
    pub window: String,
}

impl Method for SetWindowLabel {
    const NAME: &'static str = "session.set_window_label";
    const ACCESS: Access = Access::Sessions;
    const SUMMARY: &'static str = "Set or clear a window's label";
    type Params = SetWindowLabelParams;
    type Result = SetWindowLabelResult;
}

// ---- session.new_split ----

/// `session.new_split`: split a block and put a new block on one side. The
/// new block gets its window's focus; the session's active window doesn't
/// change.
pub struct NewSplit;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewSplitParams {
    /// Target: the block to split.
    pub block: String,
    /// Which side of it the new block goes on.
    pub direction: Direction,
    /// The new block's label (same rules as a session's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The program to run in the new block. Default: the user's login
    /// shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub command: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewSplitResult {
    pub block: String,
}

impl Method for NewSplit {
    const NAME: &'static str = "session.new_split";
    const ACCESS: Access = Access::Sessions;
    const SUMMARY: &'static str = "Split a block, running a program in the new half";
    type Params = NewSplitParams;
    type Result = NewSplitResult;
}

// ---- session.resize_block ----

/// `session.resize_block`: grow (or shrink) a block towards one side by
/// moving the nearest divider on that side.
pub struct ResizeBlock;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResizeBlockParams {
    /// Target: the block to resize.
    pub block: String,
    /// The side whose divider moves.
    pub direction: Direction,
    /// How far, as a fraction of the enclosing split's extent: 0.1 grows the
    /// block by a tenth of it, a negative value shrinks it. The divider stops
    /// where a block would get smaller than the minimum. Give this or `to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<f64>,
    /// Where to move the divider: the window's column (or row, for `up` and
    /// `down`) that the block on its right (or below) then starts at, as a
    /// client does when it is dragged. It stops where `delta` would. Give
    /// this or `delta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = u16::MAX))]
    pub to: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResizeBlockResult {
    /// The split's new ratio: its first (left or top) side's share.
    pub ratio: f64,
}

impl Method for ResizeBlock {
    const NAME: &'static str = "session.resize_block";
    const ACCESS: Access = Access::Sessions;
    const SUMMARY: &'static str = "Move the divider on one side of a block";
    type Params = ResizeBlockParams;
    type Result = ResizeBlockResult;
}

// ---- session.close_block ----

/// `session.close_block`: close a block and stop its program. Its sibling
/// takes its place; closing a window's last block closes the window.
pub struct CloseBlock;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CloseBlockParams {
    /// Target: the block to close.
    pub block: String,
}

impl Method for CloseBlock {
    const NAME: &'static str = "session.close_block";
    const ACCESS: Access = Access::Sessions;
    const SUMMARY: &'static str = "Close a block and stop its program";
    type Params = CloseBlockParams;
    type Result = Closed;
}
