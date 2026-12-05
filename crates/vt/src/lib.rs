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

mod osc;

#[cfg(feature = "alacritty")]
mod alacritty;
#[cfg(feature = "ghostty")]
mod ghostty;

pub use osc::{DEFAULT_MAX_OSC_LEN, Osc, OscTap, OscTerminator};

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

/// Options for creating a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Initial size. Both dimensions must be non-zero.
    pub size: Size,
    /// Lines of scrollback to keep.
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

/// One row of a [`Snapshot`].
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

/// The visible (active) screen at one point in time.
///
/// Text and layout only for now; styles, colors, hyperlinks and scrollback
/// come with the attach snapshot work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub size: Size,
    pub cursor: Cursor,
    pub rows: Vec<Row>,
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

    /// Resizes the terminal. Zero dimensions are clamped to 1.
    fn resize(&mut self, size: Size);

    fn size(&self) -> Size;

    fn cursor(&self) -> Cursor;

    /// Copies the active screen.
    fn snapshot(&self) -> Snapshot;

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
}

/// The backend used by default: libghostty-vt when the `ghostty` feature is
/// on, otherwise the alacritty_terminal fallback.
#[cfg(feature = "ghostty")]
pub type DefaultTerminal = GhosttyTerminal;
/// The backend used by default: libghostty-vt when the `ghostty` feature is
/// on, otherwise the alacritty_terminal fallback.
#[cfg(all(feature = "alacritty", not(feature = "ghostty")))]
pub type DefaultTerminal = AlacrittyTerminal;

#[cfg(any(feature = "alacritty", feature = "ghostty"))]
pub(crate) fn clamp_size(size: Size) -> Size {
    Size::new(size.cols.max(1), size.rows.max(1))
}
