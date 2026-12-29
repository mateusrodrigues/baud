//! Selecting text with the pointer, the same way on every backend.
//!
//! A backend keeps two cells of the selection where their text is as the
//! screen scrolls ([`Lines::track`]). Everything else is here: which cells a
//! press and a drag select, whole words and lines, the text they copy, and
//! noticing that the program wrote over it.

use crate::style::{CellPoint, Selection};
use crate::{Cell, Row, Size};

/// What a press selects, and what a drag then grows by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SelectBy {
    /// Nothing until the pointer moves, then cell by cell.
    #[default]
    Cell,
    /// Whole words, for a double click: letters, digits and the punctuation
    /// found in paths, URLs and options. Anything else is selected alone.
    Word,
    /// Whole lines, for a triple click. One that soft-wraps counts as one.
    Line,
}

/// Where the pointer is over the rows a person sees.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ViewPoint {
    /// The cell, held to the screen if it is outside.
    pub col: u16,
    pub row: u16,
    /// On the cell's right half: selecting by cell starts and ends between
    /// cells, at the edge nearest the pointer.
    pub right: bool,
    /// Lines the view is scrolled back, as for
    /// [`Terminal::styled_screen`](crate::Terminal::styled_screen).
    pub scroll: usize,
}

/// A cell by line, counted from the oldest line of scrollback kept, and
/// column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Pos {
    pub line: usize,
    pub col: u16,
}

impl Pos {
    pub const fn new(line: usize, col: u16) -> Self {
        Self { line, col }
    }
}

/// What a backend gives the functions here.
pub(crate) trait Lines {
    fn grid_size(&self) -> Size;

    /// Lines of scrollback, before the screen's.
    fn history(&self) -> usize;

    /// Copies a line: one of scrollback or, past it, of the screen.
    fn line(&self, line: usize) -> Row;

    /// Follows these two cells from now on, or none.
    fn track(&mut self, cells: Option<(Pos, Pos)>, rectangular: bool);

    /// Where those cells are now, in the same order. `None` once their text
    /// is gone, or while the other screen is active.
    fn tracked(&self) -> Option<(Pos, Pos)>;

    fn selecting(&mut self) -> &mut Option<Selecting>;
}

/// A selection, apart from the cells its backend tracks: the one the person
/// started at, then the one they are at, both selected.
#[derive(Clone, Debug)]
pub(crate) struct Selecting {
    by: SelectBy,
    rectangular: bool,
    /// Nothing is selected yet: both cells are the one pressed.
    empty: bool,
    /// Selecting by cell, it started at the first cell's right edge rather
    /// than its left one.
    right: bool,
    /// The selected text of the lines that can still change (those on the
    /// screen), last line first.
    seen: Vec<String>,
}

/// Starts a selection at `at`, in place of any other.
pub(crate) fn start(t: &mut impl Lines, at: ViewPoint, by: SelectBy, rectangular: bool) {
    let pos = position(t, at);
    let rectangular = rectangular && by == SelectBy::Cell;
    t.track(Some((pos, pos)), rectangular);
    *t.selecting() = Some(Selecting {
        by,
        rectangular,
        empty: true,
        right: at.right,
        seen: Vec::new(),
    });
    if by != SelectBy::Cell {
        extend(t, at);
    }
}

/// Moves the end of the selection to `to`, if there is one.
pub(crate) fn extend(t: &mut impl Lines, to: ViewPoint) -> bool {
    let Some((anchor, _)) = t.tracked() else {
        clear(t);
        return false;
    };
    let Some(s) = t.selecting().clone() else {
        return false;
    };
    let head = position(t, to);
    let (cells, right) = match s.by {
        SelectBy::Cell if s.rectangular => {
            let (a, h) = (edge(anchor.col, s.right), edge(head.col, to.right));
            let right = h < a;
            let (first, last) = (a.min(h), a.max(h));
            let cells = (first < last).then(|| {
                let (near, far) = if right {
                    (last - 1, first)
                } else {
                    (first, last - 1)
                };
                (Pos::new(anchor.line, near), Pos::new(head.line, far))
            });
            (cells, right)
        }
        SelectBy::Cell => {
            let a = (anchor.line, edge(anchor.col, s.right));
            let h = (head.line, edge(head.col, to.right));
            let right = h < a;
            let cells = between(t, a.min(h), a.max(h));
            (cells.map(|c| directed(c, right)), right)
        }
        SelectBy::Word | SelectBy::Line => {
            let whole = |at| match s.by {
                SelectBy::Line => line_at(t, at),
                _ => word_at(t, at),
            };
            let ((a0, a1), (h0, h1)) = (whole(anchor), whole(head));
            let back = h0 < a0;
            (Some(directed((a0.min(h0), a1.max(h1)), back)), back)
        }
    };
    match cells {
        Some(cells) => {
            t.track(Some(cells), s.rectangular);
            *t.selecting() = Some(Selecting {
                empty: false,
                right,
                ..s
            });
            see(t);
        }
        None => {
            t.track(Some((anchor, anchor)), s.rectangular);
            *t.selecting() = Some(Selecting {
                empty: true,
                seen: Vec::new(),
                ..s
            });
        }
    }
    true
}

pub(crate) fn clear(t: &mut impl Lines) {
    if t.selecting().take().is_some() {
        t.track(None, false);
    }
}

/// Remembers the selected text on the screen: after the selection changed,
/// or the screen's height did, which moves lines between it and the
/// scrollback. [`check`] first for that one.
pub(crate) fn see(t: &mut impl Lines) {
    let seen = on_screen(t);
    if let Some(s) = t.selecting() {
        s.seen = seen;
    }
}

/// Drops the selection if its text changed since it was last looked at.
pub(crate) fn check(t: &mut impl Lines) {
    let Some(s) = t.selecting().clone() else {
        return;
    };
    let Some(e) = Extent::of(t, s.rectangular) else {
        return clear(t);
    };
    if s.empty {
        return;
    }
    let (first, last) = (e.first.line, e.last.line);
    let same = s.seen.iter().enumerate().all(|(back, seen)| {
        match last.checked_sub(back).filter(|line| *line >= first) {
            Some(line) => *seen == selected(&t.line(line), e.columns(line)),
            // Trimmed off the top of the scrollback.
            None => true,
        }
    });
    if !same {
        return clear(t);
    }
    // Lines that scrolled off the screen don't change any more.
    let left = (last + 1).saturating_sub(first.max(t.history()));
    if let Some(s) = t.selecting() {
        s.seen.truncate(left);
    }
}

/// The selected cells in the rows seen `scroll` lines back.
pub(crate) fn in_view(t: &mut impl Lines, scroll: usize) -> Option<Selection> {
    let s = t.selecting().clone().filter(|s| !s.empty)?;
    let e = Extent::of(t, s.rectangular)?;
    let (first, last) = (e.first.line, e.last.line);
    let top = t.history().saturating_sub(scroll);
    let bottom = top + usize::from(t.grid_size().rows) - 1;
    if last < top || first > bottom {
        return None;
    }
    let point = |line: usize, col| CellPoint::new(col, (line - top) as u16);
    let (from, to) = (first.max(top), last.min(bottom));
    Some(Selection {
        start: point(from, e.columns(from).0),
        end: point(to, e.columns(to).1),
        rectangular: s.rectangular,
    })
}

/// The text selected, as it is copied: soft-wrapped lines joined, and the
/// blanks after a line's text left out. `None` if nothing is selected, or
/// only such blanks.
pub(crate) fn text(t: &mut impl Lines) -> Option<String> {
    check(t);
    let s = t.selecting().clone().filter(|s| !s.empty)?;
    let e = Extent::of(t, s.rectangular)?;
    let (first, last) = (e.first.line, e.last.line);
    let mut out = String::new();
    let mut row = t.line(first);
    for line in first..=last {
        let (from, to) = e.columns(line);
        let next = (line < last).then(|| t.line(line + 1));
        let wraps = row.wrapped && !s.rectangular;
        let mut text = selected(&row, (from, to));
        if wraps {
            if next.as_ref().is_some_and(|n| ends_in_spacer(&row, n)) {
                text.pop();
            }
        } else if row.cells.iter().skip(usize::from(to) + 1).all(spaces) {
            text.truncate(text.trim_end_matches(' ').len());
        }
        out.push_str(&text);
        if line < last && !wraps {
            out.push('\n');
        }
        if let Some(next) = next {
            row = next;
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The cell under the pointer.
fn position(t: &impl Lines, at: ViewPoint) -> Pos {
    let size = t.grid_size();
    let history = t.history();
    Pos::new(
        history - at.scroll.min(history) + usize::from(at.row.min(size.rows - 1)),
        at.col.min(size.cols - 1),
    )
}

/// The edge a pointer over a cell is nearest: how many columns are to its
/// left.
fn edge(col: u16, right: bool) -> u16 {
    col + u16::from(right)
}

/// `cells`, the last first if `back`.
fn directed((first, last): (Pos, Pos), back: bool) -> (Pos, Pos) {
    if back { (last, first) } else { (first, last) }
}

/// The first and last cell between two edges, whole wide characters.
fn between(t: &impl Lines, from: (usize, u16), to: (usize, u16)) -> Option<(Pos, Pos)> {
    let cols = t.grid_size().cols;
    let mut first = if from.1 < cols {
        Pos::new(from.0, from.1)
    } else {
        Pos::new(from.0 + 1, 0)
    };
    let mut last = if to.1 > 0 {
        Pos::new(to.0, to.1 - 1)
    } else {
        Pos::new(to.0.checked_sub(1)?, cols - 1)
    };
    if first > last {
        return None;
    }
    let width = |at: Pos| {
        t.line(at.line)
            .cells
            .get(usize::from(at.col))
            .map(|c| c.width)
    };
    if first.col > 0 && width(first) == Some(0) {
        first.col -= 1;
    }
    if last.col + 1 < cols && width(last) == Some(2) {
        last.col += 1;
    }
    Some((first, last))
}

/// The selected cells: from the first line to the last, and in each line
/// the columns [`columns`](Self::columns) says.
struct Extent {
    first: Pos,
    last: Pos,
    /// The last column there is.
    end: u16,
    rectangular: bool,
}

impl Extent {
    fn of(t: &impl Lines, rectangular: bool) -> Option<Self> {
        let (a, b) = t.tracked()?;
        let (mut first, mut last) = (a.min(b), a.max(b));
        if rectangular {
            (first.col, last.col) = (a.col.min(b.col), a.col.max(b.col));
        }
        Some(Self {
            first,
            last,
            end: t.grid_size().cols - 1,
            rectangular,
        })
    }

    /// The first and last selected column of a line.
    fn columns(&self, line: usize) -> (u16, u16) {
        let whole = |edge: Pos| !self.rectangular && line != edge.line;
        (
            if whole(self.first) { 0 } else { self.first.col },
            if whole(self.last) {
                self.end
            } else {
                self.last.col
            },
        )
    }
}

/// The selected text of the lines on the screen, last line first.
fn on_screen(t: &mut impl Lines) -> Vec<String> {
    let Some(s) = t.selecting().clone().filter(|s| !s.empty) else {
        return Vec::new();
    };
    let Some(e) = Extent::of(t, s.rectangular) else {
        return Vec::new();
    };
    (e.first.line.max(t.history())..=e.last.line)
        .rev()
        .map(|line| selected(&t.line(line), e.columns(line)))
        .collect()
}

/// A row's text in these columns, both included, blanks as spaces.
fn selected(row: &Row, (from, to): (u16, u16)) -> String {
    let mut out = String::new();
    let cells = row.cells.iter().take(usize::from(to) + 1);
    for cell in cells.skip(usize::from(from)) {
        if cell.width > 0 {
            out.push_str(if blank(cell) { " " } else { &cell.text });
        }
    }
    out
}

fn blank(cell: &Cell) -> bool {
    cell.text.is_empty()
}

/// Whether a cell shows nothing: blank, or a space the program printed,
/// which not every backend tells apart.
fn spaces(cell: &Cell) -> bool {
    blank(cell) || cell.text == " "
}

/// Whether `row`, which soft-wraps into `next`, ends in the blank cell a
/// wide character that didn't fit leaves.
fn ends_in_spacer(row: &Row, next: &Row) -> bool {
    row.cells.last().is_some_and(|c| c.width == 1 && blank(c))
        && next.cells.first().is_some_and(|c| c.width == 2)
}

/// Punctuation that counts as part of a word: what paths, URLs, options and
/// file positions are made of.
const WORD_PUNCTUATION: &str = "-#%&+,./:=?@\\_~";

fn in_word(cell: &Cell) -> bool {
    cell.text
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || WORD_PUNCTUATION.contains(c))
}

/// The word at `at`, across soft wraps, or the one character there.
fn word_at(t: &impl Lines, at: Pos) -> (Pos, Pos) {
    let cols = t.grid_size().cols;
    let end = usize::from(cols) - 1;
    let row = t.line(at.line);
    // A wide character's trailing half goes with its leading one.
    let lead = |row: &Row, col: usize| col - usize::from(col > 0 && row.cells[col].width == 0);
    let tail = |row: &Row, col: usize| col + usize::from(col < end && row.cells[col].width == 2);
    let at_col = lead(&row, usize::from(at.col));
    let (mut first, mut last) = ((at.line, at_col), (at.line, tail(&row, at_col)));
    let pos = |(line, col): (usize, usize)| Pos::new(line, col as u16);
    if !in_word(&row.cells[at_col]) {
        return (pos(first), pos(last));
    }
    let mut line = row.clone();
    loop {
        if first.1 > 0 {
            let col = lead(&line, first.1 - 1);
            if !in_word(&line.cells[col]) {
                break;
            }
            first.1 = col;
            continue;
        }
        let Some(above) = first.0.checked_sub(1) else {
            break;
        };
        let before = t.line(above);
        let col = end - usize::from(ends_in_spacer(&before, &line));
        let col = lead(&before, col);
        if !before.wrapped || !in_word(&before.cells[col]) {
            break;
        }
        first = (above, col);
        line = before;
    }
    let lines = t.history() + usize::from(t.grid_size().rows);
    let mut line = row;
    loop {
        let next = last.1 + 1;
        if next <= end && in_word(&line.cells[next]) {
            last.1 = tail(&line, next);
            continue;
        }
        if !line.wrapped || last.0 + 1 >= lines {
            break;
        }
        let below = t.line(last.0 + 1);
        let at_end = next > end || (next == end && ends_in_spacer(&line, &below));
        if !at_end || !in_word(&below.cells[0]) {
            break;
        }
        last = (last.0 + 1, tail(&below, 0));
        line = below;
    }
    (pos(first), pos(last))
}

/// The whole line at `at`, soft wraps included.
fn line_at(t: &impl Lines, at: Pos) -> (Pos, Pos) {
    let size = t.grid_size();
    let lines = t.history() + usize::from(size.rows);
    let (mut first, mut last) = (at.line, at.line);
    while first > 0 && t.line(first - 1).wrapped {
        first -= 1;
    }
    while last + 1 < lines && t.line(last).wrapped {
        last += 1;
    }
    (Pos::new(first, 0), Pos::new(last, size.cols - 1))
}
