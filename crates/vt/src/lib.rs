//! Baud's terminal (VT) engine, behind a small trait.
//!
//! The server keeps one [`Terminal`] per pane as the source of truth for the
//! screen; each client keeps its own for rendering. Backends:
//!
//! - `ghostty` feature: [`GhosttyTerminal`], on libghostty-vt (needs Zig to
//!   build, see the crate README).
//! - `alacritty` feature (default): [`AlacrittyTerminal`], on
//!   `alacritty_terminal`, pure Rust.
//!
//! Neither engine reports OSC sequences it does not understand, so OSC 7501
//! and OSC 7577 would be dropped silently. Every backend therefore runs the
//! byte stream through an [`OscTap`] as well, which reports every complete
//! OSC to the handler set with [`Terminal::set_osc_handler`]. The tap splits
//! the stream at each OSC terminator, so when the handler runs the engine has
//! processed exactly the bytes up to and including that OSC.
//!
//! A terminal's state also comes out as VT bytes ([`Terminal::replay`]):
//! fed to a new terminal, they rebuild it. The server sends them to a client
//! that attaches to a pane, and the client's own terminal parses them like
//! any other output.
//!
//! A client's terminal also turns the person's input into the bytes the
//! program expects, since that depends on its modes: [`KeyEvent`]s,
//! [`MouseEvent`]s, pastes and focus changes ([`Terminal::encode_key`] and
//! its siblings). The server's never does.

mod input;
mod osc;
#[cfg_attr(not(any(feature = "alacritty", feature = "ghostty")), allow(dead_code))]
mod select;
mod style;

use std::ops::Range;

#[cfg(feature = "alacritty")]
mod alacritty;
#[cfg(feature = "ghostty")]
mod ghostty;

pub use input::{InputModes, Key, KeyAction, KeyEvent, Mods, MouseAction, MouseButton, MouseEvent};
pub use osc::{DEFAULT_MAX_OSC_LEN, MAX_PENDING, Osc, OscTap, OscTerminator};
pub use select::{SelectBy, ViewPoint};
pub use style::{
    Attrs, CellPoint, Color, CursorShape, CursorView, Rgb, Selection, Style, StyledCell, StyledRow,
    StyledScreen, Underline,
};

/// Replay bytes that wrap a line ending in the spacer a wide character that
/// didn't fit leaves, from that line's last column, when the next line
/// doesn't start with a wide character: print one (the terminal puts the
/// spacer there and wraps), then erase the line it went to, which is written
/// next. Not with ECH: erasing just the character takes the spacer away
/// too in libghostty-vt.
#[cfg(any(feature = "alacritty", feature = "ghostty"))]
const WIDE_WRAP: &[u8] = "\u{4e2d}\r\x1b[K".as_bytes();

#[cfg(feature = "alacritty")]
pub use alacritty::AlacrittyTerminal;
#[cfg(feature = "ghostty")]
pub use ghostty::GhosttyTerminal;

/// Terminal size in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Size {
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self { cols, rows }
    }
}

impl Default for Size {
    /// 80x24, as [`Config::default`].
    fn default() -> Self {
        Self::new(80, 24)
    }
}

/// Options for creating a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Initial size, held to at least 2 columns and 1 row as
    /// [`Terminal::resize`] does.
    pub size: Size,
    /// Lines of scrollback to keep, at most. Older lines are trimmed as new
    /// ones scroll off the screen; [`Terminal::scrollback`] never shows more
    /// than this many. The alacritty backend keeps exactly this many once
    /// they have scrolled off. libghostty-vt trims a whole page at a time
    /// (a few hundred lines at 80 columns), so right after a trim it keeps
    /// up to about a page fewer.
    pub scrollback_lines: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            size: Size::new(80, 24),
            scrollback_lines: 10_000,
        }
    }
}

/// Cursor position in the active screen (0-based, top-left origin).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub col: u16,
    pub row: u16,
    pub visible: bool,
}

/// One cell of a [`Snapshot`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cell {
    /// The grapheme cluster in this cell. Empty for a blank cell and for the
    /// trailing half of a wide character.
    pub text: String,
    /// Display width: 1 for a normal cell, 2 for the leading half of a wide
    /// character, 0 for its trailing half.
    pub width: u8,
}

/// One row of a [`Snapshot`] or of the scrollback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// The row soft-wraps into the next one.
    pub wrapped: bool,
}

impl Row {
    /// The row's text with trailing blanks removed.
    pub fn text(&self) -> String {
        let mut s = String::new();
        for cell in &self.cells {
            match (cell.width, cell.text.is_empty()) {
                (0, _) => {}
                (_, true) => s.push(' '),
                (_, false) => s.push_str(&cell.text),
            }
        }
        s.truncate(s.trim_end_matches(' ').len());
        s
    }
}

/// The visible (active) screen at one point in time: text, layout and the
/// cursor, for tests and tools that read a screen. Styles, modes and the
/// rest of the state are in a [`Replay`].
///
/// The scrollback above the screen is read separately, a range at a time,
/// with [`Terminal::scrollback`]; [`scrollback_len`](Self::scrollback_len)
/// says how much there was when the snapshot was taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub size: Size,
    pub cursor: Cursor,
    /// The screen's rows, top to bottom.
    pub rows: Vec<Row>,
    /// Lines of scrollback above the screen: [`Terminal::scrollback_len`]
    /// at the time of the snapshot.
    pub scrollback_len: usize,
}

/// A terminal's state as VT bytes, from [`Terminal::replay`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replay {
    /// The terminal's size: what the terminal that replays `bytes` must
    /// have.
    pub size: Size,
    /// Lines of scrollback `bytes` rebuild above the screen: the newest
    /// ones, as many as asked for and the terminal had.
    pub scrollback_lines: usize,
    /// Lines of scrollback the terminal held ([`Terminal::scrollback_len`]),
    /// `scrollback_lines` of them included.
    pub scrollback_len: usize,
    /// The VT bytes. See [`Terminal::replay`] for what they rebuild.
    pub bytes: Vec<u8>,
}

/// Receives every complete OSC sequence; see [`Terminal::set_osc_handler`].
pub type OscHandler = Box<dyn FnMut(&Osc<'_>)>;

/// Receives bytes the engine wants written back to the PTY (replies to
/// device status reports, DA, DECRQM and similar queries).
pub type PtyWriter = Box<dyn FnMut(&[u8])>;

/// What the server and client core need from a VT engine.
///
/// Implementations are not required to be `Send`: libghostty-vt is not
/// thread-safe, so keep each terminal on one thread.
pub trait Terminal {
    /// Creates a terminal.
    fn new(config: Config) -> Self
    where
        Self: Sized;

    /// Feeds PTY output to the engine. Handlers run synchronously, in stream
    /// order, before this returns.
    fn feed(&mut self, bytes: &[u8]);

    /// Resizes the terminal. It keeps at least 2 columns, so that a wide
    /// character fits, and 1 row; [`Terminal::size`] says what it took.
    fn resize(&mut self, size: Size);

    fn size(&self) -> Size;

    fn cursor(&self) -> Cursor;

    /// Copies the active screen.
    fn snapshot(&self) -> Snapshot;

    /// Copies what a person sees `scroll` lines back from the screen, with
    /// styles, into `out` (reusing its buffers): the screen's rows when
    /// `scroll` is 0, otherwise the last `scroll` lines of scrollback and
    /// the screen's rows below them, as many as fit. `scroll` past the
    /// scrollback stops at its oldest line.
    ///
    /// The cursor is the screen's, moved down with it; it isn't visible
    /// once it has scrolled out of view. The selection is what
    /// [`select`](Self::select) made, if some of it is in view.
    fn styled_screen(&mut self, scroll: usize, out: &mut StyledScreen);

    /// Starts selecting text at `at`, in place of any other selection: the
    /// person pressed there. By cell nothing is selected until
    /// [`extend_selection`](Self::extend_selection) moves the end; by word
    /// or line, the one there is selected at once. `rectangular` selects a
    /// block of cells instead of running from line to line, by cell only.
    ///
    /// The selection stays on its text as the screen scrolls. It goes away
    /// when that text changes, when the program switches to or from the
    /// alternate screen and when the terminal gets another width.
    fn select(&mut self, at: ViewPoint, by: SelectBy, rectangular: bool);

    /// Moves the end of the selection to `to`: the pointer was dragged
    /// there. Does nothing, and returns false, if there is no selection.
    fn extend_selection(&mut self, to: ViewPoint) -> bool;

    fn clear_selection(&mut self);

    /// The text selected, for the clipboard: soft-wrapped lines are joined,
    /// other lines end in a newline, but for the last, and the blanks after
    /// a line's text are left out. `None` if nothing is selected, or only
    /// such blanks.
    fn selection_text(&mut self) -> Option<String>;

    /// Lines of scrollback above the active screen, at most
    /// [`Config::scrollback_lines`]: the lines [`scrollback`] can read.
    ///
    /// Only the primary screen has scrollback, so this is 0 while the
    /// alternate screen is active.
    ///
    /// [`scrollback`]: Self::scrollback
    fn scrollback_len(&self) -> usize;

    /// Copies the scrollback lines in `range`, oldest first.
    ///
    /// Lines are numbered from the oldest one still kept (0) to the one just
    /// above the screen's top row (`scrollback_len() - 1`). The numbers are
    /// positions in the scrollback as it is now, not names for lines: each
    /// line trimmed off the top past the limit moves every other line down
    /// by one, and a resize (which may reflow lines) or clearing the
    /// scrollback (`CSI 3 J`, `ESC c`) renumbers them as well.
    ///
    /// The part of `range` past the end is ignored, so the result may be
    /// shorter than the range, or empty. Rows have the screen's width.
    fn scrollback(&self, range: Range<usize>) -> Vec<Row>;

    /// The terminal's state as VT bytes, with the newest `scrollback` lines
    /// of scrollback (or all there are, if fewer).
    ///
    /// Fed to a new terminal of the same size (one that keeps at least that
    /// much scrollback), the bytes rebuild:
    ///
    /// - the scrollback lines, which scroll off the top into its
    ///   scrollback, then the screen: text, styles and colors (SGR),
    ///   hyperlinks (OSC 8), and which lines soft-wrap;
    /// - the cursor: position (a pending wrap included), visibility, the
    ///   style and hyperlink new text gets;
    /// - the modes that differ from their defaults: the alternate screen,
    ///   cursor keys, keypad, mouse reporting, bracketed paste, focus
    ///   reports, autowrap and the like;
    /// - the parser's state: the unfinished escape sequence or UTF-8
    ///   character at the end of the output, if any ([`OscTap::pending`]).
    ///   The bytes end with it, so the output that follows parses the same
    ///   way in both terminals.
    ///
    /// Not included: the palette (the client keeps its own theme), the
    /// title, and images. While the alternate screen is active only it is
    /// rebuilt: the primary screen comes back blank, without scrollback.
    /// Each backend writes the state it has its own way, so the bytes
    /// differ between backends; on the alacritty fallback the scrolling
    /// region, origin mode, tab stops and character sets are left out too.
    fn replay(&self, scrollback: usize) -> Replay;

    /// The scrollback lines in `range` as VT bytes: their text, styles and
    /// hyperlinks, oldest first, as printed from the start of an empty line
    /// in the default style. A line that soft-wraps runs on into the next
    /// one; every other line ends with CR LF. The bytes end in the default
    /// style, so the bytes of consecutive ranges join up.
    ///
    /// Lines are numbered as for [`scrollback`](Self::scrollback), and the
    /// part of `range` past the end is ignored.
    fn scrollback_vt(&self, range: Range<usize>) -> Vec<u8>;

    /// Sets the handler for OSC sequences.
    ///
    /// The handler sees every complete OSC, whether or not the engine also
    /// acted on it: that lets the embedder implement sequences the engine
    /// ignores (OSC 7501, OSC 7577) and observe ones it applies (OSC 133).
    /// When it runs, the engine has processed the stream up to and including
    /// the OSC's terminator. OSCs longer than the tap's limit are dropped.
    fn set_osc_handler(&mut self, handler: OscHandler);

    /// Sets where engine-generated replies go. Without one they are dropped.
    fn set_pty_writer(&mut self, writer: PtyWriter);

    /// What the program asked for that decides who gets an input event.
    fn input_modes(&self) -> InputModes;

    /// The bytes a key event sends to the program, in the terminal's
    /// current modes. Empty for one that sends nothing: a modifier alone, a
    /// release the program didn't ask for.
    fn encode_key(&mut self, event: &KeyEvent) -> Vec<u8>;

    /// The bytes a mouse event sends to the program: empty unless it asked
    /// for such events, and for motion within the cell last reported.
    fn encode_mouse(&mut self, event: &MouseEvent) -> Vec<u8>;

    /// The bytes that paste `text`. Control characters in it become spaces,
    /// so it can't end its own bracket ([`InputModes::bracketed_paste`]) or
    /// send an escape sequence or Ctrl-C. Without bracketing, each line
    /// break runs as Enter does: a shell may want to ask first.
    fn encode_paste(&self, text: &str) -> Vec<u8>;

    /// The bytes that tell the program its pane got or lost focus: empty
    /// unless it asked (mode 1004).
    fn encode_focus(&self, focused: bool) -> Vec<u8>;
}

/// The backend used by default: libghostty-vt when the `ghostty` feature is
/// on, otherwise the alacritty_terminal fallback.
#[cfg(feature = "ghostty")]
pub type DefaultTerminal = GhosttyTerminal;
/// The backend used by default: libghostty-vt when the `ghostty` feature is
/// on, otherwise the alacritty_terminal fallback.
#[cfg(all(feature = "alacritty", not(feature = "ghostty")))]
pub type DefaultTerminal = AlacrittyTerminal;

/// The part of `range` within `0..len`; empty when it starts past the end.
#[cfg(any(feature = "alacritty", feature = "ghostty"))]
pub(crate) fn clamp_range(range: Range<usize>, len: usize) -> Range<usize> {
    let end = range.end.min(len);
    range.start.min(end)..end
}

/// The smallest terminal: 2 columns, so a wide character fits (with one
/// column alacritty_terminal indexes past the row writing one), and 1 row.
#[cfg(any(feature = "alacritty", feature = "ghostty"))]
pub(crate) fn clamp_size(size: Size) -> Size {
    Size::new(size.cols.max(2), size.rows.max(1))
}
