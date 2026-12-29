//! Backend on libghostty-vt 1.0.2, through the `libghostty-vt` bindings.
//!
//! OSCs reach the [`Terminal`] trait's handler through the shared
//! [`OscTap`], like the fallback backend, so both report the same set (every
//! OSC) and the handler never runs inside an FFI callback, where a panic
//! would abort the process. libghostty-vt 1.0 also has native hooks for this
//! (an unknown-sequence callback and a typed OSC 7501 effect); the tests at
//! the bottom exercise them. See the crate README for the trade-off.
//!
//! The program-status effect stays unregistered on purpose: with it set,
//! libghostty-vt answers the OSC 7501 support query (`OSC 7501 ; ?`) itself,
//! and the server answers it from the tap on both backends, so programs
//! would get two answers. Without it the engine neither answers nor keeps
//! any OSC 7501 state.

use std::ops::Range;

use libghostty_vt::effect::{self, OnPtyWrite};
use libghostty_vt::error::Error;
use libghostty_vt::fmt::{Extras, Format, Formatter};
use libghostty_vt::grid_ref::TrackedGridRef;
use libghostty_vt::mode::Mode;
use libghostty_vt::point::{Coordinate, Point, Space};
use libghostty_vt::render::{CellIterator, RenderState, RowIterator};
use libghostty_vt::screen::{self as gscreen, CellContentTag, CellWide, Screen};
use libghostty_vt::selection::Selection;
use libghostty_vt::style::{Style as GStyle, StyleColor, Underline as GUnderline};
use libghostty_vt::terminal::CursorStyle;
use libghostty_vt::{key, mouse};

use crate::input;
use crate::select::{self, Lines, Pos, SelectBy, Selecting, ViewPoint};
use crate::style::{self, Attrs, CursorShape, CursorView, StyledRow, StyledScreen, Underline};
use crate::{
    Cell, Config, Cursor, InputModes, KeyAction, KeyEvent, Mods, MouseAction, MouseButton,
    MouseEvent, OscHandler, OscTap, PtyWriter, Replay, Row, Size, Snapshot, Terminal, WIDE_WRAP,
    clamp_range, clamp_size,
};

type Engine = libghostty_vt::Terminal<'static>;

/// Effect handler registered with libghostty-vt.
#[derive(Default)]
struct Effects {
    pty_writer: Option<PtyWriter>,
}

impl OnPtyWrite for Effects {
    fn on_pty_write<'t>(&mut self, _terminal: &'t libghostty_vt::Terminal<'_>, data: &'t [u8]) {
        if let Some(w) = &mut self.pty_writer {
            w(data);
        }
    }
}

/// [`Terminal`] on libghostty-vt.
///
/// Not `Send`: libghostty-vt is not thread-safe.
pub struct GhosttyTerminal {
    term: Engine,
    tap: OscTap,
    osc_handler: Option<OscHandler>,
    /// [`Config::scrollback_lines`]. libghostty-vt trims scrollback a whole
    /// page at a time once it holds more than this, so it holds anywhere
    /// from about a page fewer to a page more; only the newest this many
    /// are shown, so neither backend shows more than the limit.
    scrollback_max: usize,
    /// libghostty-vt's input encoders, made on first use: a server's
    /// terminals never need them.
    keys: Option<Keys>,
    mouse: Option<Mouse>,
    /// libghostty-vt's render state and its iterators, made on first use:
    /// a server's terminals never draw.
    render: Option<Render>,
    selecting: Option<Selecting>,
    /// The two cells the selection tracks, and the screen they are on.
    tracked: Option<(TrackedGridRef<'static>, TrackedGridRef<'static>, Screen)>,
}

impl Lines for GhosttyTerminal {
    fn grid_size(&self) -> Size {
        self.size()
    }

    fn history(&self) -> usize {
        self.scrollback_window().0
    }

    fn line(&self, line: usize) -> Row {
        let y = u32::try_from(self.scrollback_window().1 + line).unwrap_or(u32::MAX);
        self.row(
            |x| Point::Screen(Coordinate { x, y }),
            self.size().cols,
            &mut vec!['\0'; 8],
        )
    }

    fn track(&mut self, cells: Option<(Pos, Pos)>, _rectangular: bool) {
        let hidden = self.scrollback_window().1;
        let track = |p: Pos| {
            let y = u32::try_from(hidden + p.line).ok()?;
            let at = Point::Screen(Coordinate { x: p.col, y });
            self.term.track_grid_ref(at).ok()
        };
        self.tracked =
            cells.and_then(|(a, b)| Some((track(a)?, track(b)?, self.term.active_screen().ok()?)));
    }

    fn tracked(&self) -> Option<(Pos, Pos)> {
        let (a, b, screen) = self.tracked.as_ref()?;
        if self.term.active_screen().ok()? != *screen {
            return None;
        }
        let hidden = self.scrollback_window().1;
        let pos = |r: &TrackedGridRef<'_>| {
            // Trimmed since, with its page or not yet: what is left of the
            // selection starts at the oldest line.
            let Some(at) = r.point(Space::Screen).ok()? else {
                return Some((false, Pos::new(0, 0)));
            };
            let line = usize::try_from(at.y).ok()?.checked_sub(hidden);
            Some((
                line.is_some(),
                line.map_or(Pos::new(0, 0), |l| Pos::new(l, at.x)),
            ))
        };
        let ((a_kept, a), (b_kept, b)) = (pos(a)?, pos(b)?);
        (a_kept || b_kept).then_some((a, b))
    }

    fn selecting(&mut self) -> &mut Option<Selecting> {
        &mut self.selecting
    }
}

struct Render {
    state: RenderState<'static>,
    rows: RowIterator<'static>,
    cells: CellIterator<'static>,
    /// A cell's grapheme cluster, grown to the longest seen so far.
    graphemes: Vec<char>,
}

impl Render {
    fn new() -> Self {
        Self {
            state: RenderState::new().expect("libghostty-vt: render state"),
            rows: RowIterator::new().expect("libghostty-vt: row iterator"),
            cells: CellIterator::new().expect("libghostty-vt: cell iterator"),
            graphemes: vec!['\0'; 16],
        }
    }
}

struct Keys {
    encoder: key::Encoder<'static>,
    event: key::Event<'static>,
}

impl Keys {
    fn new() -> Self {
        Self {
            encoder: key::Encoder::new().expect("libghostty-vt: key encoder"),
            event: key::Event::new().expect("libghostty-vt: key event"),
        }
    }
}

struct Mouse {
    encoder: mouse::Encoder<'static>,
    event: mouse::Event<'static>,
}

impl Mouse {
    fn new() -> Self {
        let mut encoder = mouse::Encoder::new().expect("libghostty-vt: mouse encoder");
        encoder.set_track_last_cell(true);
        Self {
            encoder,
            event: mouse::Event::new().expect("libghostty-vt: mouse event"),
        }
    }
}

/// A pointer coordinate no further than a pixel outside a pane of `size`
/// pixels, which says as much: libghostty-vt aborts on one whose cell
/// doesn't fit its integer type.
fn near(at: f32, size: u32) -> f32 {
    if at.is_nan() {
        return 0.0;
    }
    at.clamp(-1.0, size as f32 + 1.0)
}

fn mods(m: Mods) -> key::Mods {
    let mut out = key::Mods::empty();
    out.set(key::Mods::SHIFT, m.shift);
    out.set(key::Mods::ALT, m.alt);
    out.set(key::Mods::CTRL, m.ctrl);
    out.set(key::Mods::SUPER, m.logo);
    out.set(key::Mods::CAPS_LOCK, m.caps_lock);
    out.set(key::Mods::NUM_LOCK, m.num_lock);
    out
}

impl GhosttyTerminal {
    /// Scrollback rows the engine holds, and how many of the oldest to hide
    /// to stay within `scrollback_max`.
    fn scrollback_window(&self) -> (usize, usize) {
        let held = self.term.scrollback_rows().unwrap_or(0);
        let len = held.min(self.scrollback_max);
        (len, held - len)
    }

    /// Copies one row; `point` names the row's cell in column `x`.
    fn row(&self, point: impl Fn(u16) -> Point, cols: u16, buf: &mut Vec<char>) -> Row {
        // Cell-by-cell grid refs are the simple, slow path; the render state,
        // formatter and snapshot APIs are the fast ones for real snapshots.
        let cells = (0..cols).map(|x| self.cell_at(point(x), buf)).collect();
        let wrapped = self
            .term
            .grid_ref(point(0))
            .and_then(|r| r.row())
            .and_then(|r| r.is_wrapped())
            .unwrap_or(false);
        Row { cells, wrapped }
    }

    /// Formats the rows from `start` to the bottom-right of `end` as VT,
    /// with `extras`. Empty if a point is out of range.
    fn format(&self, start: Point, end: Point, extras: Extras, trim: bool) -> Vec<u8> {
        let cols = self.size().cols;
        let end = match end {
            Point::Active(c) => Point::Active(Coordinate { x: cols - 1, ..c }),
            Point::History(c) => Point::History(Coordinate { x: cols - 1, ..c }),
            Point::Screen(c) => Point::Screen(Coordinate { x: cols - 1, ..c }),
            p => p,
        };
        let (Ok(start), Ok(end)) = (self.term.grid_ref(start), self.term.grid_ref(end)) else {
            return Vec::new();
        };
        let selection = Selection::new(&self.term, start, end, false);
        let mut formatter = Formatter::new(&self.term).expect("libghostty-vt: formatter");
        formatter
            .set_format(Format::Vt)
            .and_then(|f| f.set_trim(trim))
            // Soft-wrapped rows run on, without a line break, so they wrap
            // again where they did.
            .and_then(|f| f.set_unwrap(true))
            .and_then(|f| f.set_extras(extras))
            .and_then(|f| f.set_selection(Some(selection)))
            .expect("libghostty-vt: formatter options");
        formatter
            .format_alloc(None)
            .map(|b| b.to_vec())
            .unwrap_or_default()
    }

    /// Formats screen rows `first..=last` (counted from the oldest row the
    /// engine holds, scrollback first) as VT, with `extras`, untrimmed.
    ///
    /// The formatter writes nothing for a blank row, so a soft-wrapped row
    /// before one would leave its pending wrap for the blank row's line
    /// break, whose CR cancels it: every row after would land one row up.
    /// So the rows are formatted in parts that end at such a wrapped row,
    /// joined by a space that takes the wrap, a CR back to the start of the
    /// next row, and an erase of the space (an erased cell isn't a space to
    /// libghostty-vt); the next part then writes that row. A row that wraps
    /// with the spacer a wide character that didn't fit leaves has no wrap
    /// pending (the spacer isn't written): unless the next row starts with a
    /// wide character, which puts the spacer back, it ends a part too, and a
    /// wide character printed and erased takes its wrap.
    fn format_rows(&self, first: u32, last: u32, extras: Extras) -> Vec<u8> {
        let screen = |y: u32| Point::Screen(Coordinate { x: 0, y });
        let mut buf = Vec::new();
        let cols = self.size().cols;
        let wide = |x: u16, y: u32| {
            self.term
                .grid_ref(Point::Screen(Coordinate { x, y }))
                .and_then(|r| r.cell())
                .and_then(|c| c.wide())
                .ok()
        };
        // Each split: the last row of a part, and what takes the wrap after
        // it.
        let splits: Vec<(u32, &[u8])> = (first..last)
            .filter_map(|y| {
                let wraps = self
                    .term
                    .grid_ref(screen(y))
                    .and_then(|r| r.row())
                    .and_then(|r| r.is_wrapped())
                    .unwrap_or(false);
                if !wraps {
                    return None;
                }
                if wide(cols - 1, y) == Some(CellWide::SpacerHead) {
                    // The formatter leaves the spacer out, so no wrap is
                    // pending: only a wide character takes it.
                    return (wide(0, y + 1) != Some(CellWide::Wide)).then_some((y, WIDE_WRAP));
                }
                (0..cols)
                    .all(|x| {
                        let at = Point::Screen(Coordinate { x, y: y + 1 });
                        self.cell_at(at, &mut buf).text.is_empty()
                    })
                    .then_some((y, b" \r\x1b[X".as_slice()))
            })
            .collect();
        let whole = self.format(screen(first), screen(last), extras, false);
        if splits.is_empty() {
            return whole;
        }
        let mut rows = Vec::new();
        let mut from = first;
        let mut join: &[u8] = b"";
        for &(y, next) in splits.iter().chain([&(last, b"".as_slice())]) {
            if from > first {
                // Default style and no link, so the erased cells have
                // neither.
                rows.extend_from_slice(b"\x1b[0m\x1b]8;;\x1b\\");
                rows.extend_from_slice(join);
            }
            rows.extend(self.format(screen(from), screen(y), Extras::NONE, false));
            from = y + 1;
            join = next;
        }
        if extras == Extras::NONE {
            return rows;
        }
        // The extras (modes, cursor, tab stops and the like) come before
        // and after the rows: keep them around the rows written in parts.
        let plain = self.format(screen(first), screen(last), Extras::NONE, false);
        match whole.windows(plain.len().max(1)).position(|w| w == plain) {
            Some(at) if !plain.is_empty() => {
                let mut out = whole[..at].to_vec();
                out.extend(rows);
                out.extend_from_slice(&whole[at + plain.len()..]);
                out
            }
            _ => whole,
        }
    }

    fn cell_at(&self, point: Point, buf: &mut Vec<char>) -> Cell {
        let Ok(r) = self.term.grid_ref(point) else {
            return Cell::default();
        };
        let width = match r.cell().and_then(|c| c.wide()) {
            Ok(CellWide::Wide) => 2,
            Ok(CellWide::SpacerTail) => 0,
            _ => 1,
        };
        if width == 0 {
            return Cell {
                text: String::new(),
                width,
            };
        }
        let mut n = r.graphemes(buf);
        if let Err(Error::OutOfSpace { .. }) = n {
            // Grapheme clusters are short; one generous retry is enough.
            buf.resize(64, '\0');
            n = r.graphemes(buf);
        }
        let n = n.unwrap_or(0);
        Cell {
            text: buf[..n].iter().collect(),
            width,
        }
    }
}

/// Appends a cell to `out`: `raw` its cell (for its width and a
/// background-only cell's color), `text` its grapheme cluster.
fn push_cell(
    out: &mut StyledRow,
    raw: Option<gscreen::Cell>,
    text: &[char],
    mut style: style::Style,
) {
    let wide = raw.and_then(|c| c.wide().ok());
    let width = match wide {
        Some(CellWide::Wide) => 2,
        Some(CellWide::SpacerTail) => 0,
        _ => 1,
    };
    // A cell erased with a background color keeps the color in place of
    // text, outside its style.
    if let Some(raw) = raw {
        match raw.content_tag() {
            Ok(CellContentTag::BgColorPalette) => {
                if let Ok(i) = raw.bg_color_palette() {
                    style.bg = style::Color::Indexed(i.0);
                }
            }
            Ok(CellContentTag::BgColorRgb) => {
                if let Ok(c) = raw.bg_color_rgb() {
                    style.bg = style::Color::Rgb(style::Rgb::new(c.r, c.g, c.b));
                }
            }
            _ => {}
        }
    }
    // A space is blank, as on the fallback backend.
    if width == 0 || wide == Some(CellWide::SpacerHead) || text == [' '] {
        out.push([], width, style);
    } else {
        out.push(text.iter().copied(), width, style);
    }
}

/// A libghostty-vt style as a [`style::Style`].
fn styled(s: GStyle) -> style::Style {
    let color = |c: StyleColor| match c {
        StyleColor::None => style::Color::Default,
        StyleColor::Palette(i) => style::Color::Indexed(i.0),
        StyleColor::Rgb(c) => style::Color::Rgb(style::Rgb::new(c.r, c.g, c.b)),
    };
    let mut attrs = Attrs::empty();
    attrs.set(Attrs::BOLD, s.bold);
    attrs.set(Attrs::FAINT, s.faint);
    attrs.set(Attrs::ITALIC, s.italic);
    attrs.set(Attrs::BLINK, s.blink);
    attrs.set(Attrs::INVERSE, s.inverse);
    attrs.set(Attrs::INVISIBLE, s.invisible);
    attrs.set(Attrs::STRIKETHROUGH, s.strikethrough);
    attrs.set(Attrs::OVERLINE, s.overline);
    style::Style {
        fg: color(s.fg_color),
        bg: color(s.bg_color),
        underline_color: color(s.underline_color),
        attrs,
        underline: match s.underline {
            GUnderline::Single => Underline::Single,
            GUnderline::Double => Underline::Double,
            GUnderline::Curly => Underline::Curly,
            GUnderline::Dotted => Underline::Dotted,
            GUnderline::Dashed => Underline::Dashed,
            _ => Underline::None,
        },
    }
}

impl Terminal for GhosttyTerminal {
    fn new(config: Config) -> Self {
        let size = clamp_size(config.size);
        let mut term =
            Engine::new(size.cols, size.rows).expect("libghostty-vt: terminal allocation failed");
        // The byte limit defaults to one page (a few hundred lines at 80
        // columns); lift it so the line limit is the one that applies. A
        // line limit of 0 still keeps a page, so no scrollback at all takes
        // a byte limit of 0.
        let max_bytes = if config.scrollback_lines == 0 {
            0
        } else {
            usize::MAX
        };
        term.set_scrollback_max_lines(Some(config.scrollback_lines))
            .and_then(|t| t.set_scrollback_max_bytes(Some(max_bytes)))
            .expect("libghostty-vt: setting the scrollback limit failed");
        // Not `with_on_program_status`: see the module docs (OSC 7501).
        term.register_effects(Effects::default())
            .and_then(effect::Effects::with_on_pty_write)
            .expect("libghostty-vt: registering effects failed");
        Self {
            term,
            tap: OscTap::default(),
            osc_handler: None,
            scrollback_max: config.scrollback_lines,
            keys: None,
            mouse: None,
            render: None,
            selecting: None,
            tracked: None,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let Self {
            term,
            tap,
            osc_handler,
            ..
        } = self;
        tap.feed(
            bytes,
            |chunk| term.vt_write(chunk),
            |osc| {
                if let Some(h) = osc_handler {
                    h(osc);
                }
            },
        );
    }

    fn resize(&mut self, size: Size) {
        let size = clamp_size(size);
        if size.cols != self.size().cols {
            select::clear(self);
        }
        select::check(self);
        // Pixel sizes only matter for image protocols and size reports; the
        // client supplies real ones once it has a renderer.
        let _ = self.term.resize(size.cols, size.rows, 0, 0);
        select::see(self);
    }

    fn size(&self) -> Size {
        Size::new(self.term.cols().unwrap_or(0), self.term.rows().unwrap_or(0))
    }

    fn cursor(&self) -> Cursor {
        Cursor {
            col: self.term.cursor_x().unwrap_or(0),
            row: self.term.cursor_y().unwrap_or(0),
            visible: self.term.is_cursor_visible().unwrap_or(true),
        }
    }

    fn snapshot(&self) -> Snapshot {
        let size = self.size();
        let mut buf = vec!['\0'; 8];
        let rows = (0..size.rows)
            .map(|y| {
                let y = u32::from(y);
                self.row(|x| Point::Active(Coordinate { x, y }), size.cols, &mut buf)
            })
            .collect();
        Snapshot {
            size,
            cursor: self.cursor(),
            rows,
            scrollback_len: self.scrollback_len(),
        }
    }

    fn styled_screen(&mut self, scroll: usize, out: &mut StyledScreen) {
        let size = self.size();
        let scroll = scroll.min(self.scrollback_len());
        out.reset(size);
        out.scroll = scroll;
        select::check(self);
        out.selection = select::in_view(self, scroll);
        out.reverse_video = self.term.mode(Mode::REVERSE_COLORS).unwrap_or(false);
        let Render {
            state,
            rows,
            cells,
            graphemes: buf,
        } = self.render.get_or_insert_with(Render::new);
        let Ok(snapshot) = state.update(&self.term) else {
            return;
        };
        let cursor = snapshot.cursor().ok();
        if scroll == 0 {
            // The render state's rows: the viewport, which is the screen
            // as long as nothing scrolls the engine's own viewport.
            if let Ok(mut it) = rows.update(&snapshot) {
                let mut y = 0;
                while let (Some(row), Some(out)) = (it.next(), out.rows.get_mut(y)) {
                    if let Ok(mut c) = cells.update(row) {
                        while let Some(cell) = c.next() {
                            let raw = cell.raw_cell().ok();
                            let style = cell.style().map(styled).unwrap_or_default();
                            let n = cell.graphemes_len().unwrap_or(0) as usize;
                            if n > buf.len() {
                                buf.resize(n, '\0');
                            }
                            let text: &[char] = if n == 0 {
                                &[]
                            } else if cell.graphemes_buf(&mut buf[..n]).is_ok() {
                                &buf[..n]
                            } else {
                                &[]
                            };
                            push_cell(out, raw, text, style);
                        }
                    }
                    out.wrapped = row.raw_row().and_then(|r| r.is_wrapped()).unwrap_or(false);
                    y += 1;
                }
            }
        }
        if let Some(c) = cursor {
            out.cursor = CursorView {
                col: 0,
                row: 0,
                visible: false,
                shape: match c.visual_style {
                    CursorStyle::Bar => CursorShape::Bar,
                    CursorStyle::Underline => CursorShape::Underline,
                    _ => CursorShape::Block,
                },
                blinking: c.blinking,
            };
            if let Some(at) = c.viewport.filter(|_| scroll == 0) {
                out.cursor.col = if at.at_wide_tail {
                    at.x.saturating_sub(1)
                } else {
                    at.x
                };
                out.cursor.row = at.y;
                out.cursor.visible = c.visible;
            }
        }
        if scroll == 0 {
            return;
        }
        // Scrolled back: the rows cell by cell, from the oldest row the
        // engine holds.
        let held = self.term.scrollback_rows().unwrap_or(0);
        let top = held - scroll;
        for (i, out) in out.rows.iter_mut().enumerate() {
            let y = (top + i) as u32;
            for x in 0..size.cols {
                let Ok(r) = self.term.grid_ref(Point::Screen(Coordinate { x, y })) else {
                    out.push([], 1, style::Style::default());
                    continue;
                };
                let raw = r.cell().ok();
                let style = r.style().map(styled).unwrap_or_default();
                let mut n = r.graphemes(buf);
                if let Err(Error::OutOfSpace { required }) = n {
                    buf.resize(required.max(buf.len() * 2), '\0');
                    n = r.graphemes(buf);
                }
                let n = n.unwrap_or(0);
                push_cell(out, raw, &buf[..n], style);
            }
            out.wrapped = self
                .term
                .grid_ref(Point::Screen(Coordinate { x: 0, y }))
                .and_then(|r| r.row())
                .and_then(|r| r.is_wrapped())
                .unwrap_or(false);
        }
        let c = self.cursor();
        let row = usize::from(c.row) + scroll;
        let wide_tail = self
            .term
            .grid_ref(Point::Active(Coordinate {
                x: c.col,
                y: u32::from(c.row),
            }))
            .and_then(|r| r.cell())
            .and_then(|c| c.wide())
            .is_ok_and(|w| w == CellWide::SpacerTail);
        out.cursor.col = if wide_tail {
            c.col.saturating_sub(1)
        } else {
            c.col
        };
        out.cursor.row = u16::try_from(row).unwrap_or(u16::MAX);
        out.cursor.visible = c.visible && row < usize::from(size.rows);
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
        self.scrollback_window().0
    }

    fn scrollback(&self, range: Range<usize>) -> Vec<Row> {
        let (len, hidden) = self.scrollback_window();
        let cols = self.size().cols;
        let mut buf = vec!['\0'; 8];
        // History row 0 is the oldest the engine holds.
        clamp_range(range, len)
            .map(|i| {
                let y = u32::try_from(hidden + i).unwrap_or(u32::MAX);
                self.row(|x| Point::History(Coordinate { x, y }), cols, &mut buf)
            })
            .collect()
    }

    fn replay(&self, scrollback: usize) -> Replay {
        let (len, hidden) = self.scrollback_window();
        let lines = scrollback.min(len);
        let size = self.size();
        let held = u32::try_from(hidden + len).unwrap_or(u32::MAX);
        let first = held - u32::try_from(lines).unwrap_or(0);
        let last = held + u32::from(size.rows) - 1;
        // Untrimmed, so the output fills every row of the screen and the
        // scrollback lines above it scroll off into the scrollback. The
        // palette is the client's own.
        let mut bytes = self.format_rows(first, last, Extras::ALL - Extras::PALETTE);
        bytes.extend_from_slice(self.tap.pending());
        Replay {
            size,
            scrollback_lines: lines,
            scrollback_len: len,
            bytes,
        }
    }

    fn scrollback_vt(&self, range: Range<usize>) -> Vec<u8> {
        let (len, hidden) = self.scrollback_window();
        let range = clamp_range(range, len);
        if range.is_empty() {
            return Vec::new();
        }
        let history = |y: usize| {
            let y = u32::try_from(hidden + y).unwrap_or(u32::MAX);
            Point::History(Coordinate { x: 0, y })
        };
        // Scrollback rows come first in screen rows. Untrimmed, so blank
        // lines at the end of the range are kept.
        let row = |y: usize| u32::try_from(hidden + y).unwrap_or(u32::MAX);
        let mut bytes = self.format_rows(row(range.start), row(range.end - 1), Extras::NONE);
        // Back to the default style, whatever the last cell had. The
        // formatter puts line breaks between lines; the last one gets its
        // own unless it wraps into the line after the range.
        bytes.extend_from_slice(b"\x1b[0m");
        let last_wraps = self
            .term
            .grid_ref(history(range.end - 1))
            .and_then(|r| r.row())
            .and_then(|r| r.is_wrapped())
            .unwrap_or(false);
        if !last_wraps {
            bytes.extend_from_slice(b"\r\n");
        }
        bytes
    }

    fn set_osc_handler(&mut self, handler: OscHandler) {
        self.osc_handler = Some(handler);
    }

    fn set_pty_writer(&mut self, writer: PtyWriter) {
        if let Ok(e) = self.term.effect_handler_mut::<Effects>() {
            e.pty_writer = Some(writer);
        }
    }

    fn input_modes(&self) -> InputModes {
        let on = |m| self.term.mode(m).unwrap_or(false);
        let mouse = self.term.is_mouse_tracking().unwrap_or(false);
        InputModes {
            mouse,
            alternate_scroll: !mouse
                && on(Mode::ALT_SCROLL)
                && matches!(self.term.active_screen(), Ok(Screen::Alternate)),
            bracketed_paste: on(Mode::BRACKETED_PASTE),
        }
    }

    fn encode_key(&mut self, e: &KeyEvent) -> Vec<u8> {
        let Keys { encoder, event } = self.keys.get_or_insert_with(Keys::new);
        encoder
            .set_options_from_terminal(&self.term)
            // Whether Option is Alt is the shell's call: it sets `alt` only
            // when it is.
            .set_macos_option_as_alt(key::OptionAsAlt::True);
        event
            .set_action(match e.action {
                KeyAction::Press => key::Action::Press,
                KeyAction::Repeat => key::Action::Repeat,
                KeyAction::Release => key::Action::Release,
            })
            .set_key(e.key.into())
            .set_mods(mods(e.mods))
            .set_consumed_mods(mods(e.consumed))
            .set_composing(e.composing)
            .set_utf8((!e.text.is_empty()).then(|| e.text.clone()))
            // 0 is "none" to it.
            .set_unshifted_codepoint(e.unshifted.unwrap_or('\0'));
        let mut out = Vec::new();
        match encoder.encode_to_vec(event, &mut out) {
            Ok(()) => out,
            Err(_) => Vec::new(),
        }
    }

    fn encode_mouse(&mut self, e: &MouseEvent) -> Vec<u8> {
        let size = self.size();
        let Mouse { encoder, event } = self.mouse.get_or_insert_with(Mouse::new);
        encoder.set_options_from_terminal(&self.term);
        let geometry = mouse::EncoderSize {
            screen_width: e.cell.0.saturating_mul(size.cols.into()),
            screen_height: e.cell.1.saturating_mul(size.rows.into()),
            cell_width: e.cell.0,
            cell_height: e.cell.1,
            ..Default::default()
        };
        if encoder.set_size(geometry).is_err() {
            // A cell with no size.
            return Vec::new();
        }
        encoder.set_any_button_pressed(e.button.is_some());
        event
            .set_action(match e.action {
                MouseAction::Press => mouse::Action::Press,
                MouseAction::Release => mouse::Action::Release,
                MouseAction::Motion => mouse::Action::Motion,
            })
            .set_button(e.button.map(|b| match b {
                MouseButton::Left => mouse::Button::Left,
                MouseButton::Middle => mouse::Button::Middle,
                MouseButton::Right => mouse::Button::Right,
                MouseButton::WheelUp => mouse::Button::Four,
                MouseButton::WheelDown => mouse::Button::Five,
                MouseButton::WheelLeft => mouse::Button::Six,
                MouseButton::WheelRight => mouse::Button::Seven,
                MouseButton::Back => mouse::Button::Eight,
                MouseButton::Forward => mouse::Button::Nine,
            }))
            .set_mods(mods(e.mods))
            .set_position(mouse::Position {
                x: near(e.x, geometry.screen_width),
                y: near(e.y, geometry.screen_height),
            });
        let mut out = Vec::new();
        match encoder.encode_to_vec(event, &mut out) {
            Ok(()) => out,
            Err(_) => Vec::new(),
        }
    }

    fn encode_paste(&self, text: &str) -> Vec<u8> {
        input::encode_paste(text, self.input_modes().bracketed_paste)
    }

    fn encode_focus(&self, focused: bool) -> Vec<u8> {
        if self.term.mode(Mode::FOCUS_EVENT).unwrap_or(false) {
            input::encode_focus(focused)
        } else {
            Vec::new()
        }
    }
}

/// libghostty-vt 1.0's own hooks, used directly: the answer to "does the
/// engine let us see OSC 7501 and OSC 7577?".
#[cfg(test)]
mod native_hooks {
    use libghostty_vt::effect::{
        self, OnProgramStatus, OnPtyWrite, OnUnknownSequence, ProgramStatus, ProgramStatusState,
        UnknownSequence,
    };
    use libghostty_vt::osc::Terminator;

    use super::Engine;

    #[derive(Default)]
    struct Recorder {
        unknown_oscs: Vec<(Vec<u8>, bool)>,
        status: Vec<(Option<ProgramStatusState>, Vec<u8>)>,
        pty: Vec<u8>,
    }

    impl OnPtyWrite for Recorder {
        fn on_pty_write<'t>(&mut self, _t: &'t libghostty_vt::Terminal<'_>, data: &'t [u8]) {
            self.pty.extend_from_slice(data);
        }
    }

    impl OnUnknownSequence for Recorder {
        fn on_unknown_sequence<'t>(
            &mut self,
            _t: &'t libghostty_vt::Terminal<'_>,
            seq: UnknownSequence<'t>,
        ) {
            // Record, never panic: a panic here aborts the process.
            if let UnknownSequence::Osc {
                content,
                truncated,
                terminator,
                ..
            } = seq
            {
                self.unknown_oscs.push((
                    content.to_vec(),
                    terminator == Terminator::Bel && !truncated,
                ));
            }
        }
    }

    impl OnProgramStatus for Recorder {
        fn on_program_status<'t>(
            &mut self,
            _t: &'t libghostty_vt::Terminal<'_>,
            report: ProgramStatus<'t>,
        ) {
            self.status
                .push((report.state().ok(), report.message().to_vec()));
        }
    }

    fn engine() -> Engine {
        let mut t = Engine::new(80, 24).unwrap();
        t.set_unknown_max_bytes(64 * 1024).unwrap();
        t.register_effects(Recorder::default())
            .and_then(effect::Effects::with_on_pty_write)
            .and_then(effect::Effects::with_on_unknown_sequence)
            .and_then(effect::Effects::with_on_program_status)
            .unwrap();
        t
    }

    #[test]
    fn osc_7577_reaches_unknown_sequence_callback() {
        let mut t = engine();
        t.vt_write(b"\x1b]7577;pid=1:time=2:argv=dmlt:mac=00\x07");
        // Implemented OSCs (title) are not reported as unknown.
        t.vt_write(b"\x1b]2;title\x07");
        let r = t.effect_handler::<Recorder>().unwrap();
        assert_eq!(
            r.unknown_oscs,
            [(b"7577;pid=1:time=2:argv=dmlt:mac=00".to_vec(), true)]
        );
    }

    #[test]
    fn osc_7501_is_implemented_natively() {
        let mut t = engine();
        // "QnVpbGRpbmc=" is base64 for "Building".
        t.vt_write(b"\x1b]7501;state=working:msg=QnVpbGRpbmc=\x1b\\");
        t.vt_write(b"\x1b]7501;?\x1b\\");
        let r = t.effect_handler::<Recorder>().unwrap();
        assert_eq!(
            r.status,
            [(Some(ProgramStatusState::Working), b"Building".to_vec())]
        );
        // The support query is answered by the engine, not reported as unknown.
        assert!(r.pty.starts_with(b"\x1b]7501;?:states="), "{:?}", r.pty);
        assert!(r.unknown_oscs.is_empty());
    }

    #[test]
    fn osc_7501_query_gets_no_reply_without_the_status_effect() {
        // The backend's setup: a pty writer, no program-status effect.
        let mut t = Engine::new(80, 24).unwrap();
        t.register_effects(Recorder::default())
            .and_then(effect::Effects::with_on_pty_write)
            .unwrap();
        t.vt_write(b"\x1b]7501;?\x1b\\\x1b]7501;?\x07\x1b[6n");
        let r = t.effect_handler::<Recorder>().unwrap();
        // Only the cursor position report: the pty writer works, the
        // support query goes unanswered.
        assert_eq!(r.pty, b"\x1b[1;1R");
    }
}
