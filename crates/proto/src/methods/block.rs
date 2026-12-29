//! `block.*`: what happens inside a block. So far, attaching to a terminal
//! block over the data plane (a snapshot, then its output), reading its
//! scrollback, capturing its screen as text and typing into it.
//!
//! `block.subscribe` and `block.unsubscribe` need a connection that switched
//! to frames in the handshake ([`Framing::Frames`](super::Framing::Frames));
//! on a line-framed connection they fail with `method_not_found`.
//! `block.scrollback`, `block.capture` and `block.send` work on either.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Access, Method, Target};

// ---- block.subscribe ----

/// `block.subscribe`: attach to a block: a snapshot of its terminal, then
/// its output, as data plane frames on this connection.
pub struct Subscribe;

/// Lines of scrollback a snapshot carries when `block.subscribe` doesn't
/// say: none, so the snapshot is the screen and stays within the size
/// budget (issue #154); the client reads scrollback with `block.scrollback`.
pub const DEFAULT_SNAPSHOT_SCROLLBACK: u32 = 0;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeParams {
    /// The block: a target, resolved like `session.close_block`'s.
    pub block: String,
    /// Lines of scrollback the snapshot carries above the screen, at most:
    /// the newest ones. Default 0, the screen only. The rest can be read
    /// with `block.scrollback`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = u32::MAX))]
    pub scrollback: Option<u32>,
    /// For a client that had the block before (on a connection that
    /// dropped): the output offset its terminal is at. If the server still
    /// has the pane's output from there, the stream resumes from it with no
    /// snapshot; otherwise a snapshot comes first, as without it. Past the
    /// pane's current offset is `invalid_params`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = u64::MAX))]
    pub resume: Option<u64>,
    /// Names this client's input stream for the block, so input offsets
    /// carry across connections: the server remembers how much of the
    /// stream it has dealt with, starts this subscription's input there
    /// (`input_offset` in the result) and skips input it already had. 1 to
    /// 64 ASCII letters, digits, `-` and `_`, chosen at random by the
    /// client (16 random bytes, say) and kept while it holds input for the
    /// block. Without it, input offsets start at 0 and nothing is
    /// remembered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_stream: Option<String>,
}

/// Whether `name` is a valid `input_stream`.
pub fn input_stream_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeResult {
    /// The block's ID.
    pub block: String,
    /// The pane handle that names the block in data plane frames on this
    /// connection, until a `closed` frame or `block.unsubscribe` retires it.
    /// Never 0.
    #[schemars(range(min = 1, max = u32::MAX))]
    pub pane: u32,
    /// The output offset the stream starts at: the snapshot's `seq`, and
    /// the first output frame's (unless the server had to drop output
    /// since). When resuming, the offset asked for.
    #[schemars(range(max = u64::MAX))]
    pub offset: u64,
    /// Whether a snapshot comes first. False only when the stream resumes
    /// from the `resume` offset.
    pub snapshot: bool,
    /// The input offset this subscription's first input frame starts at:
    /// with `input_stream`, the bytes of that stream the server has dealt
    /// with (taken, dropped or refused; see the `input_ack` frame), else 0.
    #[serde(default)]
    #[schemars(range(max = u64::MAX))]
    pub input_offset: u64,
}

impl Method for Subscribe {
    const NAME: &'static str = "block.subscribe";
    const ACCESS: Access = Access::Read(Target::BlockParam);
    const SUMMARY: &'static str =
        "Attach to a block: a snapshot of its terminal, then its output, as data plane frames";
    type Params = SubscribeParams;
    type Result = SubscribeResult;
}

// ---- block.unsubscribe ----

/// `block.unsubscribe`: stop streaming a block's output.
pub struct Unsubscribe;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeParams {
    /// The pane handle `block.subscribe` returned.
    #[schemars(range(min = 1, max = u32::MAX))]
    pub pane: u32,
}

/// No fields: no output frame for the handle follows the response.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeResult {}

impl Method for Unsubscribe {
    const NAME: &'static str = "block.unsubscribe";
    const ACCESS: Access = Access::Read(Target::PaneHandle);
    const SUMMARY: &'static str = "Stop streaming a block's output to this connection";
    type Params = UnsubscribeParams;
    type Result = UnsubscribeResult;
}

// ---- block.scrollback ----

/// `block.scrollback`: read lines of a terminal block's scrollback.
pub struct Scrollback;

/// The most lines one `block.scrollback` call reads.
pub const MAX_SCROLLBACK_READ: u32 = 1000;

/// The most bytes of VT text a `block.scrollback` call returns, unless a
/// single line takes more. JSON writes each control byte as six (`\u001b`),
/// so even all-escape text fits in one control frame or line.
pub const MAX_SCROLLBACK_VT: usize = 128 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScrollbackParams {
    /// The block: a target, resolved like `session.close_block`'s.
    pub block: String,
    /// The first line to read. Lines are numbered from the oldest the pane
    /// still keeps (0) to the one just above the screen; the numbers shift
    /// down as old lines are trimmed.
    #[schemars(range(max = u32::MAX))]
    pub start: u32,
    /// How many lines to read, at most 1000. Lines past the end aren't
    /// there to read, and a read stops early rather than send more than
    /// 128 KiB of VT text (it reads at least one line), so the result may
    /// have fewer.
    #[schemars(range(max = 1000))]
    pub count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScrollbackResult {
    /// The output offset the lines were read at: they reflect the pane's
    /// output before it and none after.
    #[schemars(range(max = u64::MAX))]
    pub offset: u64,
    /// Lines of scrollback the pane held at that offset.
    #[schemars(range(max = u32::MAX))]
    pub scrollback: u32,
    /// The number of the first line read: `start`, or `scrollback` if that
    /// was past the end.
    #[schemars(range(max = u32::MAX))]
    pub start: u32,
    /// How many lines were read: at most `count`, fewer at the end of the
    /// scrollback or when they would have taken more than 128 KiB of VT
    /// text.
    #[schemars(range(max = 1000))]
    pub lines: u32,
    /// The lines as VT text, oldest first: their text, styles and
    /// hyperlinks, as printed from the start of an empty line in the default
    /// style. A line that soft-wraps runs on into the next; every other
    /// line ends with CR LF. It ends in the default style, so the text of
    /// consecutive reads joins up. Printed to a terminal as wide as the
    /// pane, it shows the lines as the pane did.
    pub vt: String,
}

impl Method for Scrollback {
    const NAME: &'static str = "block.scrollback";
    const ACCESS: Access = Access::Read(Target::BlockParam);
    const SUMMARY: &'static str = "Read lines of a terminal block's scrollback, as VT text";
    type Params = ScrollbackParams;
    type Result = ScrollbackResult;
}

// ---- block.capture ----

/// `block.capture`: a terminal block's screen, and optionally its newest
/// scrollback, as plain text.
pub struct Capture;

/// The most bytes a `block.capture` call's text takes once written as a
/// JSON string, escapes counted, so the answer fits in one control frame
/// or line. Scrollback lines are left out, oldest first, to stay under it;
/// the screen is cut only if it alone takes more.
pub const MAX_CAPTURE_TEXT: usize = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureParams {
    /// The block: a target, resolved like `session.close_block`'s.
    pub block: String,
    /// Lines of scrollback to include above the screen, at most: the
    /// newest ones. Default 0, the screen only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = u32::MAX))]
    pub scrollback: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureResult {
    /// The block's ID.
    pub block: String,
    /// The output offset the text was read at: it reflects the pane's
    /// output before it and none after.
    #[schemars(range(max = u64::MAX))]
    pub offset: u64,
    /// The screen's size in cells.
    #[schemars(range(max = u16::MAX))]
    pub cols: u16,
    #[schemars(range(max = u16::MAX))]
    pub rows: u16,
    /// Lines of scrollback the pane held.
    #[schemars(range(max = u32::MAX))]
    pub scrollback: u32,
    /// How many of them `text` starts with: at most what was asked for,
    /// fewer if the pane had fewer or the text would have taken more than
    /// 512 KiB as a JSON string.
    #[schemars(range(max = u32::MAX))]
    pub lines: u32,
    /// The scrollback lines, then the screen, as text without styles: one
    /// line per row, each ending with a newline, trailing blanks removed.
    /// A row that soft-wraps runs on into the next one without a newline.
    /// Blank rows at the bottom of the screen are left out.
    pub text: String,
}

impl Method for Capture {
    const NAME: &'static str = "block.capture";
    const ACCESS: Access = Access::Read(Target::BlockParam);
    const SUMMARY: &'static str =
        "Read a terminal block's screen, and optionally its newest scrollback, as plain text";
    type Params = CaptureParams;
    type Result = CaptureResult;
}

// ---- block.send ----

/// `block.send`: type text into a block, as if from its keyboard.
pub struct SendText;

/// The most bytes of text one `block.send` call takes.
pub const MAX_SEND: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendTextParams {
    /// The block: a target, resolved like `session.close_block`'s.
    pub block: String,
    /// What to type, as UTF-8, at most 64 KiB. It reaches the program as
    /// it is: a newline is `\n`, Enter is usually `\r`, and escape
    /// sequences pass through. Empty sends nothing.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendTextResult {
    /// The block's ID.
    pub block: String,
}

impl Method for SendText {
    const NAME: &'static str = "block.send";
    const ACCESS: Access = Access::Input(Target::BlockParam);
    const SUMMARY: &'static str = "Type text into a block, as if from its keyboard";
    type Params = SendTextParams;
    type Result = SendTextResult;
}

// ---- block.set_label ----

/// `block.set_label`: set or clear a block's label.
pub struct SetLabel;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetLabelParams {
    /// Target: the block to label.
    pub block: String,
    /// The new label: 1 to 64 ASCII letters, digits, `-`, `_` and `.`,
    /// starting with a letter, digit or `_`, and not all digits. Left out:
    /// clear it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetLabelResult {
    /// The block `block` resolved to.
    pub block: String,
}

impl Method for SetLabel {
    const NAME: &'static str = "block.set_label";
    const ACCESS: Access = Access::Sessions;
    const SUMMARY: &'static str = "Set or clear a block's label";
    type Params = SetLabelParams;
    type Result = SetLabelResult;
}

// ---- block.mark_viewed ----

/// `block.mark_viewed`: a person viewed a block, so what its program
/// reported as done or failed is no longer news.
pub struct MarkViewed;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkViewedParams {
    /// Target: the block a person viewed.
    pub block: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkViewedResult {
    /// The block `block` resolved to.
    pub block: String,
}

impl Method for MarkViewed {
    const NAME: &'static str = "block.mark_viewed";
    const ACCESS: Access = Access::Input(Target::BlockParam);
    const SUMMARY: &'static str =
        "Say a person viewed a block: its done and error status records go";
    type Params = MarkViewedParams;
    type Result = MarkViewedResult;
}
