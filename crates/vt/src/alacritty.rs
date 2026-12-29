//! Fallback backend on `alacritty_terminal` (pure Rust).

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use std::io::Write as _;
use std::time::Duration;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection as TermSelection, SelectionType};
use alacritty_terminal::term::cell::{Cell as GridCell, Flags, Hyperlink};
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorStyle, NamedColor, Processor, Timeout};

use crate::input::{self, MouseFormat, MouseTracking};
use crate::select::{self, Lines, Pos, SelectBy, Selecting, ViewPoint};
use crate::style::{self, Attrs, CursorShape, CursorView, StyledRow, StyledScreen, Underline};
use crate::{
    Cell, Config, Cursor, InputModes, KeyEvent, MouseEvent, OscHandler, OscTap, PtyWriter, Replay,
    Row, Size, Snapshot, Terminal, WIDE_WRAP, clamp_range, clamp_size,
};

/// Turns off synchronized updates (mode 2026) in the parser. With them on,
/// it holds output back while a program draws a frame, for up to 150 ms,
/// and applies it later; a server terminal draws nothing, and a snapshot
/// taken meanwhile would miss output it has already counted.
#[derive(Default)]
struct NoSync;

impl Timeout for NoSync {
    fn set_timeout(&mut self, _: Duration) {}
    fn clear_timeout(&mut self) {}
    fn pending_timeout(&self) -> bool {
        false
    }
}

/// Collects engine events; replies are drained after each chunk so they keep
/// their place in the stream relative to OSC handler calls.
#[derive(Clone, Default)]
struct Listener {
    replies: Rc<RefCell<Vec<u8>>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(s) = event {
            self.replies.borrow_mut().extend_from_slice(s.as_bytes());
        }
    }
}

struct Dims(Size);

impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
    fn screen_lines(&self) -> usize {
        self.0.rows.into()
    }
    fn columns(&self) -> usize {
        self.0.cols.into()
    }
}

/// [`Terminal`] on `alacritty_terminal`.
pub struct AlacrittyTerminal {
    term: Term<Listener>,
    parser: Processor<NoSync>,
    listener: Listener,
    tap: OscTap,
    osc_handler: Option<OscHandler>,
    pty_writer: Option<PtyWriter>,
    size: Size,
    /// The cell of the last mouse event encoded.
    mouse_cell: Option<(u16, u16)>,
    selecting: Option<Selecting>,
    /// The two cells the selection tracks are in the engine's own, which
    /// puts them in order: whether each one's line and column come second.
    tracked_after: (bool, bool),
}

impl Lines for AlacrittyTerminal {
    fn grid_size(&self) -> Size {
        self.size
    }

    fn history(&self) -> usize {
        self.scrollback_len()
    }

    fn line(&self, line: usize) -> Row {
        self.row(AlacrittyTerminal::line(self, line))
    }

    fn track(&mut self, cells: Option<(Pos, Pos)>, rectangular: bool) {
        let Some((a, b)) = cells else {
            self.term.selection = None;
            return;
        };
        let (ty, first, last) = if rectangular {
            self.tracked_after = (a.line > b.line, a.col > b.col);
            (
                SelectionType::Block,
                Pos::new(a.line.min(b.line), a.col.min(b.col)),
                Pos::new(a.line.max(b.line), a.col.max(b.col)),
            )
        } else {
            self.tracked_after = (a > b, a > b);
            (SelectionType::Simple, a.min(b), a.max(b))
        };
        let point =
            |p: Pos| Point::new(AlacrittyTerminal::line(self, p.line), Column(p.col.into()));
        let mut selection = TermSelection::new(ty, point(first), Side::Left);
        selection.update(point(last), Side::Right);
        self.term.selection = Some(selection);
    }

    fn tracked(&self) -> Option<(Pos, Pos)> {
        let range = self.term.selection.as_ref()?.to_range(&self.term)?;
        let history = self.scrollback_len() as i32;
        let line = |l: Line| usize::try_from(l.0 + history).unwrap_or(0);
        let col = |c: Column| u16::try_from(c.0).unwrap_or(u16::MAX);
        let mut a = Pos::new(line(range.start.line), col(range.start.column));
        let mut b = Pos::new(line(range.end.line), col(range.end.column));
        if self.tracked_after.0 {
            std::mem::swap(&mut a.line, &mut b.line);
        }
        if self.tracked_after.1 {
            std::mem::swap(&mut a.col, &mut b.col);
        }
        Some((a, b))
    }

    fn selecting(&mut self) -> &mut Option<Selecting> {
        &mut self.selecting
    }
}

impl AlacrittyTerminal {
    /// Copies one line of the grid: a screen line (0 and up) or a scrollback
    /// line (negative).
    fn row(&self, y: Line) -> Row {
        let line = &self.term.grid()[y];
        let cols = self.term.grid().columns();
        let cells = (0..cols)
            .map(|x| {
                let c = &line[Column(x)];
                if c.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    return Cell {
                        text: String::new(),
                        width: 0,
                    };
                }
                let mut text = String::new();
                if c.c != ' ' || c.zerowidth().is_some() {
                    text.push(c.c);
                    if let Some(zw) = c.zerowidth() {
                        text.extend(zw);
                    }
                }
                Cell {
                    text,
                    width: if c.flags.contains(Flags::WIDE_CHAR) {
                        2
                    } else {
                        1
                    },
                }
            })
            .collect();
        Row {
            cells,
            wrapped: line[Column(cols - 1)].flags.contains(Flags::WRAPLINE),
        }
    }

    /// Copies grid line `y` with styles into `out`.
    fn styled_row(&self, y: Line, out: &mut StyledRow) {
        let line = &self.term.grid()[y];
        let cols = self.term.grid().columns();
        for x in 0..cols {
            let c = &line[Column(x)];
            let style = styled(c);
            if c.flags.contains(Flags::WIDE_CHAR_SPACER) {
                out.push([], 0, style);
                continue;
            }
            let blank = c.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
                || (c.c == ' ' && c.zerowidth().is_none());
            let width = if c.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            if blank {
                out.push([], width, style);
            } else {
                let zw = c.zerowidth().unwrap_or(&[]);
                out.push(std::iter::once(c.c).chain(zw.iter().copied()), width, style);
            }
        }
        out.wrapped = line[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
    }

    /// The grid line for scrollback line `i` (0 the oldest) or, past the
    /// scrollback, screen line `i - scrollback_len`.
    fn line(&self, i: usize) -> Line {
        Line(i as i32 - self.scrollback_len() as i32)
    }

    /// Writes lines `range` (numbered as for [`line`](Self::line)): text and
    /// styles, CR LF after every line that doesn't soft-wrap unless
    /// `last_crlf` is false for the last one. Leaves the pen in `pen`.
    fn write_lines(&self, out: &mut Vec<u8>, range: Range<usize>, last_crlf: bool, pen: &mut Pen) {
        let cols = self.term.grid().columns();
        let end = range.end;
        // The previous line was written to its last column and wraps, so the
        // replaying terminal has a pending wrap.
        let mut pending_wrap = false;
        // The previous line wraps and ends in the spacer a wide character
        // that didn't fit leaves, which isn't written: the replaying
        // terminal's cursor is on that last column, with no wrap pending.
        let mut spacer_wrap = false;
        for i in range {
            let line = &self.term.grid()[self.line(i)];
            let last = &line[Column(cols - 1)];
            let wrapped = last.flags.contains(Flags::WRAPLINE);
            // A line that wraps is written to its end, so the next character
            // wraps; others stop at their last cell that isn't a default
            // blank.
            let len = if wrapped {
                cols
            } else {
                (0..cols)
                    .rev()
                    .find(|&x| !is_blank(&line[Column(x)]))
                    .map_or(0, |x| x + 1)
            };
            if pending_wrap && len == 0 {
                // A CR would cancel the wrap, leaving the CR LF below on
                // this line's row instead of the next. Print a blank to
                // take the wrap: it is what an erased cell holds.
                pen.reset(out);
                out.push(b' ');
            } else if spacer_wrap && !line[Column(0)].flags.contains(Flags::WIDE_CHAR) {
                // Only a wide character puts the spacer back and wraps, and
                // this line doesn't start with one (it was erased or written
                // over): print one, then erase it.
                pen.reset(out);
                out.extend_from_slice(WIDE_WRAP);
            }
            spacer_wrap = wrapped && last.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER);
            pending_wrap = wrapped && !spacer_wrap;
            for x in 0..len {
                let cell = &line[Column(x)];
                // The terminal places a wide character's spacers itself: the
                // trailing half after it, and the leading one at the end of
                // a line whose next wide character didn't fit.
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                pen.set(out, cell);
                write_cell(out, cell);
            }
            if !wrapped && (i + 1 < end || last_crlf) {
                // A line feed at the bottom scrolls in a line erased in the
                // current background color: make that the default one.
                pen.reset(out);
                out.extend_from_slice(b"\r\n");
            }
        }
    }

    /// The modes that differ from a new terminal's, other than the
    /// alternate screen, as the sequences that set them.
    fn write_modes(&self, out: &mut Vec<u8>) {
        let mode = *self.term.mode();
        let default = TermMode::default();
        let private: &[(TermMode, u16)] = &[
            (TermMode::APP_CURSOR, 1),
            (TermMode::LINE_WRAP, 7),
            (TermMode::SHOW_CURSOR, 25),
            (TermMode::MOUSE_REPORT_CLICK, 1000),
            (TermMode::MOUSE_DRAG, 1002),
            (TermMode::MOUSE_MOTION, 1003),
            (TermMode::FOCUS_IN_OUT, 1004),
            (TermMode::UTF8_MOUSE, 1005),
            (TermMode::SGR_MOUSE, 1006),
            (TermMode::ALTERNATE_SCROLL, 1007),
            (TermMode::URGENCY_HINTS, 1042),
            (TermMode::BRACKETED_PASTE, 2004),
        ];
        for &(flag, n) in private {
            if mode.contains(flag) != default.contains(flag) {
                let set = if mode.contains(flag) { 'h' } else { 'l' };
                let _ = write!(out, "\x1b[?{n}{set}");
            }
        }
        for (flag, n) in [(TermMode::INSERT, 4), (TermMode::LINE_FEED_NEW_LINE, 20)] {
            if mode.contains(flag) {
                let _ = write!(out, "\x1b[{n}h");
            }
        }
        if mode.contains(TermMode::APP_KEYPAD) {
            out.extend_from_slice(b"\x1b=");
        }
        let kitty = (mode & TermMode::KITTY_KEYBOARD_PROTOCOL).bits()
            / TermMode::DISAMBIGUATE_ESC_CODES.bits();
        if kitty != 0 {
            let _ = write!(out, "\x1b[={kitty};1u");
        }
        let style = self.term.cursor_style();
        if style != CursorStyle::default() {
            use alacritty_terminal::vte::ansi::CursorShape;
            let n = match (style.shape, style.blinking) {
                (CursorShape::Underline, true) => 3,
                (CursorShape::Underline, false) => 4,
                (CursorShape::Beam, true) => 5,
                (CursorShape::Beam, false) => 6,
                (_, true) => 1,
                (_, false) => 2,
            };
            let _ = write!(out, "\x1b[{n} q");
        }
    }

    /// Moves the cursor where it is, with a pending wrap if it has one.
    fn write_cursor(&self, out: &mut Vec<u8>, pen: &mut Pen) {
        let cursor = &self.term.grid().cursor;
        let row = cursor.point.line.0.max(0) + 1;
        let col = cursor.point.column.0 + 1;
        if cursor.input_needs_wrap {
            // Only printing in the last column sets a pending wrap, and CUP
            // clears it: print that cell again over itself, or the wide
            // character whose trailing half it is.
            let mut point = cursor.point;
            if self.term.grid()[point]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
                && point.column.0 > 0
            {
                point.column.0 -= 1;
            }
            let _ = write!(out, "\x1b[{row};{}H", point.column.0 + 1);
            let cell = &self.term.grid()[point];
            pen.set(out, cell);
            write_cell(out, cell);
        } else {
            let _ = write!(out, "\x1b[{row};{col}H");
        }
    }

    fn flush_replies(listener: &Listener, pty_writer: &mut Option<PtyWriter>) {
        let mut replies = listener.replies.borrow_mut();
        if replies.is_empty() {
            return;
        }
        if let Some(w) = pty_writer {
            w(&replies);
        }
        replies.clear();
    }
}

impl Terminal for AlacrittyTerminal {
    fn new(config: Config) -> Self {
        let size = clamp_size(config.size);
        let listener = Listener::default();
        let term_config = TermConfig {
            scrolling_history: config.scrollback_lines,
            ..TermConfig::default()
        };
        Self {
            term: Term::new(term_config, &Dims(size), listener.clone()),
            parser: Processor::new(),
            listener,
            tap: OscTap::default(),
            osc_handler: None,
            pty_writer: None,
            size,
            mouse_cell: None,
            selecting: None,
            tracked_after: (false, false),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let Self {
            term,
            parser,
            listener,
            tap,
            osc_handler,
            pty_writer,
            ..
        } = self;
        tap.feed(
            bytes,
            |chunk| {
                parser.advance(term, chunk);
                Self::flush_replies(listener, pty_writer);
            },
            |osc| {
                if let Some(h) = osc_handler {
                    h(osc);
                }
            },
        );
    }

    fn resize(&mut self, size: Size) {
        let size = clamp_size(size);
        if size.cols != self.size.cols {
            select::clear(self);
        }
        select::check(self);
        self.term.resize(Dims(size));
        self.size = size;
        select::see(self);
    }

    fn size(&self) -> Size {
        self.size
    }

    fn cursor(&self) -> Cursor {
        let point = self.term.grid().cursor.point;
        Cursor {
            col: u16::try_from(point.column.0).unwrap_or(u16::MAX),
            row: u16::try_from(point.line.0.max(0)).unwrap_or(u16::MAX),
            visible: self.term.mode().contains(TermMode::SHOW_CURSOR),
        }
    }

    fn snapshot(&self) -> Snapshot {
        let lines = self.term.grid().screen_lines();
        Snapshot {
            size: self.size,
            cursor: self.cursor(),
            rows: (0..lines).map(|y| self.row(Line(y as i32))).collect(),
            scrollback_len: self.scrollback_len(),
        }
    }

    fn styled_screen(&mut self, scroll: usize, out: &mut StyledScreen) {
        let scroll = scroll.min(self.scrollback_len());
        out.reset(self.size);
        out.scroll = scroll;
        select::check(self);
        out.selection = select::in_view(self, scroll);
        for (y, row) in out.rows.iter_mut().enumerate() {
            self.styled_row(Line(y as i32 - scroll as i32), row);
        }
        let cursor = self.cursor();
        let style = self.term.cursor_style();
        let row = usize::from(cursor.row) + scroll;
        let mut col = cursor.col;
        if col > 0
            && self.term.grid()[self.term.grid().cursor.point]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        {
            col -= 1;
        }
        use alacritty_terminal::vte::ansi::CursorShape as Shape;
        out.cursor = CursorView {
            col,
            row: u16::try_from(row).unwrap_or(u16::MAX),
            visible: cursor.visible
                && row < usize::from(self.size.rows)
                && style.shape != Shape::Hidden,
            shape: match style.shape {
                Shape::Underline => CursorShape::Underline,
                Shape::Beam => CursorShape::Bar,
                _ => CursorShape::Block,
            },
            blinking: style.blinking,
        };
        // alacritty_terminal has no reverse video mode (DECSCNM).
        out.reverse_video = false;
    }

    fn select(&mut self, at: ViewPoint, by: SelectBy, rectangular: bool) {
        select::start(self, at, by, rectangular);
    }

    fn extend_selection(&mut self, to: ViewPoint) -> bool {
        select::extend(self, to)
    }

    fn clear_selection(&mut self) {
        select::clear(self);
    }

    fn selection_text(&mut self) -> Option<String> {
        select::text(self)
    }

    fn scrollback_len(&self) -> usize {
        self.term.grid().history_size()
    }

    fn scrollback(&self, range: Range<usize>) -> Vec<Row> {
        let len = self.scrollback_len();
        // Line -1 is the one just above the screen, -len the oldest.
        clamp_range(range, len)
            .map(|i| self.row(Line(i as i32 - len as i32)))
            .collect()
    }

    fn replay(&self, scrollback: usize) -> Replay {
        let len = self.scrollback_len();
        let lines = scrollback.min(len);
        let rows = self.term.grid().screen_lines();
        let mut out = Vec::new();
        let mut pen = Pen::default();
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            // Before the content, so it lands on the alternate screen.
            out.extend_from_slice(b"\x1b[?1049h");
        }
        self.write_lines(&mut out, len - lines..len + rows, false, &mut pen);
        self.write_modes(&mut out);
        self.write_cursor(&mut out, &mut pen);
        // The style and hyperlink new text gets.
        pen.set(&mut out, &self.term.grid().cursor.template);
        out.extend_from_slice(self.tap.pending());
        Replay {
            size: self.size,
            scrollback_lines: lines,
            scrollback_len: len,
            bytes: out,
        }
    }

    fn scrollback_vt(&self, range: Range<usize>) -> Vec<u8> {
        let range = clamp_range(range, self.scrollback_len());
        let mut out = Vec::new();
        let mut pen = Pen::default();
        self.write_lines(&mut out, range, true, &mut pen);
        pen.reset(&mut out);
        out
    }

    fn set_osc_handler(&mut self, handler: OscHandler) {
        self.osc_handler = Some(handler);
    }

    fn set_pty_writer(&mut self, writer: PtyWriter) {
        self.pty_writer = Some(writer);
    }

    fn input_modes(&self) -> InputModes {
        let mode = self.term.mode();
        let mouse = mode.intersects(TermMode::MOUSE_MODE);
        InputModes {
            mouse,
            alternate_scroll: !mouse
                && mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL),
            bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
        }
    }

    fn encode_key(&mut self, event: &KeyEvent) -> Vec<u8> {
        input::encode_key(event, self.term.mode().contains(TermMode::APP_CURSOR))
    }

    fn encode_mouse(&mut self, event: &MouseEvent) -> Vec<u8> {
        let mode = self.term.mode();
        let tracking = if mode.contains(TermMode::MOUSE_MOTION) {
            MouseTracking::Motion
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            MouseTracking::Drag
        } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            MouseTracking::Buttons
        } else {
            self.mouse_cell = None;
            return Vec::new();
        };
        let format = if mode.contains(TermMode::SGR_MOUSE) {
            MouseFormat::Sgr
        } else if mode.contains(TermMode::UTF8_MOUSE) {
            MouseFormat::Utf8
        } else {
            MouseFormat::X10
        };
        input::encode_mouse(event, tracking, format, self.size, &mut self.mouse_cell)
    }

    fn encode_paste(&self, text: &str) -> Vec<u8> {
        input::encode_paste(text, self.input_modes().bracketed_paste)
    }

    fn encode_focus(&self, focused: bool) -> Vec<u8> {
        if self.term.mode().contains(TermMode::FOCUS_IN_OUT) {
            input::encode_focus(focused)
        } else {
            Vec::new()
        }
    }
}

/// A cell's style, as [`style::Style`].
fn styled(cell: &GridCell) -> style::Style {
    let mut attrs = Attrs::empty();
    for (flag, attr) in [
        (Flags::BOLD, Attrs::BOLD),
        (Flags::DIM, Attrs::FAINT),
        (Flags::ITALIC, Attrs::ITALIC),
        (Flags::INVERSE, Attrs::INVERSE),
        (Flags::HIDDEN, Attrs::INVISIBLE),
        (Flags::STRIKEOUT, Attrs::STRIKETHROUGH),
    ] {
        attrs.set(attr, cell.flags.contains(flag));
    }
    let underline = if cell.flags.contains(Flags::UNDERCURL) {
        Underline::Curly
    } else if cell.flags.contains(Flags::DOUBLE_UNDERLINE) {
        Underline::Double
    } else if cell.flags.contains(Flags::DOTTED_UNDERLINE) {
        Underline::Dotted
    } else if cell.flags.contains(Flags::DASHED_UNDERLINE) {
        Underline::Dashed
    } else if cell.flags.contains(Flags::UNDERLINE) {
        Underline::Single
    } else {
        Underline::None
    };
    style::Style {
        fg: color(cell.fg),
        bg: color(cell.bg),
        underline_color: cell.underline_color().map_or(style::Color::Default, color),
        attrs,
        underline,
    }
}

/// An alacritty color as a [`style::Color`]. Its named dim and bright
/// variants are the plain palette entries: faint is an attribute the client
/// draws.
fn color(c: Color) -> style::Color {
    match c {
        Color::Spec(rgb) => style::Color::Rgb(style::Rgb::new(rgb.r, rgb.g, rgb.b)),
        Color::Indexed(i) => style::Color::Indexed(i),
        Color::Named(n) => {
            use NamedColor::*;
            let i = match n {
                Black | DimBlack => 0,
                Red | DimRed => 1,
                Green | DimGreen => 2,
                Yellow | DimYellow => 3,
                Blue | DimBlue => 4,
                Magenta | DimMagenta => 5,
                Cyan | DimCyan => 6,
                White | DimWhite => 7,
                BrightBlack => 8,
                BrightRed => 9,
                BrightGreen => 10,
                BrightYellow => 11,
                BrightBlue => 12,
                BrightMagenta => 13,
                BrightCyan => 14,
                BrightWhite => 15,
                _ => return style::Color::Default,
            };
            style::Color::Indexed(i)
        }
    }
}

/// Whether a cell is blank in the default style: what an erased cell is,
/// and what a line written short leaves. Anything else is written, even a
/// space whose style can't be seen, so a replay rebuilds every cell.
fn is_blank(cell: &GridCell) -> bool {
    cell.c == ' '
        && cell.fg == Color::Named(NamedColor::Foreground)
        && cell.bg == Color::Named(NamedColor::Background)
        && cell.extra.is_none()
        && (cell.flags - Flags::WRAPLINE).is_empty()
}

fn write_cell(out: &mut Vec<u8>, cell: &GridCell) {
    let mut buf = [0; 4];
    out.extend_from_slice(cell.c.encode_utf8(&mut buf).as_bytes());
    for c in cell.zerowidth().into_iter().flatten() {
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
}

/// The style and hyperlink the replayed terminal writes with, so a cell's
/// SGR and OSC 8 are written only when they change.
struct Pen {
    style: Style,
    link: Option<Hyperlink>,
}

impl Default for Pen {
    /// A new terminal's: the default style, no hyperlink.
    fn default() -> Self {
        Pen {
            style: Style::of(&GridCell::default()),
            link: None,
        }
    }
}

/// The parts of a cell's look that SGR sets.
#[derive(Clone, PartialEq, Eq)]
struct Style {
    fg: Color,
    bg: Color,
    underline: Option<Color>,
    flags: Flags,
}

impl Style {
    fn of(cell: &GridCell) -> Self {
        Style {
            fg: cell.fg,
            bg: cell.bg,
            underline: cell.underline_color(),
            flags: cell.flags
                & (Flags::INVERSE
                    | Flags::BOLD
                    | Flags::ITALIC
                    | Flags::DIM
                    | Flags::HIDDEN
                    | Flags::STRIKEOUT
                    | Flags::ALL_UNDERLINES),
        }
    }

    fn is_default(&self) -> bool {
        *self == Style::of(&GridCell::default())
    }

    /// The SGR that sets this style from scratch.
    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"\x1b[0");
        let attrs = [
            (Flags::BOLD, "1"),
            (Flags::DIM, "2"),
            (Flags::ITALIC, "3"),
            (Flags::INVERSE, "7"),
            (Flags::HIDDEN, "8"),
            (Flags::STRIKEOUT, "9"),
        ];
        for (flag, sgr) in attrs {
            if self.flags.contains(flag) {
                let _ = write!(out, ";{sgr}");
            }
        }
        let underline = [
            (Flags::UNDERLINE, "4"),
            (Flags::DOUBLE_UNDERLINE, "4:2"),
            (Flags::UNDERCURL, "4:3"),
            (Flags::DOTTED_UNDERLINE, "4:4"),
            (Flags::DASHED_UNDERLINE, "4:5"),
        ];
        if let Some((_, sgr)) = underline.iter().find(|(f, _)| self.flags.contains(*f)) {
            let _ = write!(out, ";{sgr}");
        }
        write_color(out, self.fg, 30, 90, 38);
        write_color(out, self.bg, 40, 100, 48);
        if let Some(c) = self.underline {
            write_color(out, c, 58, 58, 58);
        }
        out.push(b'm');
    }
}

/// `;` and the SGR parameters for color `c`: `base + n` for the first eight
/// named colors, `bright + n` for the next eight, `ext` with an index or
/// RGB otherwise. The default colors (and the dim and cursor colors, which
/// cells don't hold) add nothing.
fn write_color(out: &mut Vec<u8>, c: Color, base: u8, bright: u8, ext: u8) {
    let _ = match c {
        Color::Named(n) if (n as usize) < 8 && base != ext => write!(out, ";{}", base + n as u8),
        Color::Named(n) if (n as usize) < 16 && base != ext => {
            write!(out, ";{}", bright + n as u8 - 8)
        }
        Color::Named(n) if (n as usize) < 16 => write!(out, ";{ext};5;{}", n as u8),
        Color::Named(_) => Ok(()),
        Color::Indexed(i) => write!(out, ";{ext};5;{i}"),
        Color::Spec(rgb) => write!(out, ";{ext};2;{};{};{}", rgb.r, rgb.g, rgb.b),
    };
}

impl Pen {
    /// Writes what it takes for the next character to look like `cell`.
    fn set(&mut self, out: &mut Vec<u8>, cell: &GridCell) {
        let style = Style::of(cell);
        if self.style != style {
            style.write(out);
            self.style = style;
        }
        let link = cell.hyperlink();
        if self.link != link {
            match &link {
                Some(l) => {
                    let _ = write!(out, "\x1b]8;id={};{}\x1b\\", l.id(), l.uri());
                }
                None => out.extend_from_slice(b"\x1b]8;;\x1b\\"),
            }
            self.link = link;
        }
    }

    /// Back to the default style and no hyperlink.
    fn reset(&mut self, out: &mut Vec<u8>) {
        if !self.style.is_default() {
            out.extend_from_slice(b"\x1b[0m");
            self.style = Style::of(&GridCell::default());
        }
        if self.link.take().is_some() {
            out.extend_from_slice(b"\x1b]8;;\x1b\\");
        }
    }
}
