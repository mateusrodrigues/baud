//! A pane's screen as text, for assistive technology: what a screen reader
//! reads, where its caret is, and what changed since it last looked.
//!
//! Every platform's accessibility API takes text as one string with
//! offsets into it, and wants to hear of changes as pieces of text that
//! went and came: a screen reader speaks what came. [`ScreenText`] is that
//! string for a [`StyledScreen`], and [`ScreenText::edits_to`] finds the
//! pieces, telling a screen that scrolled from one that was rewritten, so
//! that new output is read once and nothing else is.
//!
//! Offsets count characters (Unicode scalar values).

use std::ops::Range;

use baud_vt::{Style, StyledRow, StyledScreen};

/// The rows a person sees, as text.
///
/// Each row is a line that ends in a newline, but for one that soft-wraps,
/// which runs on into the next, and the last. Blanks after a line's text
/// are left out, up to the caret, and so are the blank rows below both the
/// text and the caret.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenText {
    chars: Vec<char>,
    /// Each character's.
    styles: Vec<Style>,
    rows: Vec<Row>,
    caret: usize,
    selection: Vec<Range<usize>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    start: usize,
    /// The row's text soft-wraps into the next one.
    wrapped: bool,
}

/// A piece of the text to read at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Character,
    /// A word, or a run of symbols, with the blanks after it.
    Word,
    /// A row of the screen, with its newline.
    Row,
    /// Rows that soft-wrap into each other, with the newline.
    Line,
}

/// A change to a [`ScreenText`]: the characters `removed`, then `inserted`
/// where they began.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub removed: Range<usize>,
    pub inserted: String,
}

impl ScreenText {
    pub fn new(screen: &StyledScreen) -> Self {
        let mut out = Self::default();
        let cursor = screen.cursor;
        let caret_row = usize::from(cursor.row);
        let caret_in_view = caret_row < screen.rows.len();
        let last = screen
            .rows
            .iter()
            .rposition(|r| !r.text.trim().is_empty())
            .max(caret_in_view.then_some(caret_row));
        let shown = last.map_or(0, |l| l + 1);
        // Where each column of each row begins, and the row ends.
        let mut columns: Vec<Vec<usize>> = Vec::with_capacity(shown);
        for (r, row) in screen.rows[..shown].iter().enumerate() {
            let caret = (caret_in_view && r == caret_row).then_some(usize::from(cursor.col));
            let wrapped = row.wrapped && r + 1 < shown;
            out.rows.push(Row {
                start: out.chars.len(),
                wrapped,
            });
            let columns_of_row = out.push_row(row, wrapped, caret);
            if let Some(c) = caret {
                out.caret = columns_of_row[c.min(row.cells.len())];
            }
            if !wrapped && r + 1 < shown {
                out.push('\n', Style::default());
            }
            columns.push(columns_of_row);
        }
        if !caret_in_view {
            out.caret = out.chars.len();
        }
        out.select(screen, &columns);
        out
    }

    /// Adds a row's text, and returns where each of its columns begins,
    /// and the row's end.
    fn push_row(&mut self, row: &StyledRow, wrapped: bool, caret: Option<usize>) -> Vec<usize> {
        let blank = |col: usize| row.cell_text(col).trim().is_empty();
        let text = (0..row.cells.len())
            .rposition(|c| !blank(c))
            .map_or(0, |c| c + 1);
        let end = if wrapped {
            row.cells.len()
        } else {
            text.max(caret.unwrap_or(0)).min(row.cells.len())
        };
        let mut columns = Vec::with_capacity(row.cells.len() + 1);
        for (col, cell) in row.cells.iter().enumerate() {
            // A wide character's second half is where the character is.
            let half = cell.width == 0 && col > 0;
            columns.push(match columns.last() {
                Some(&whole) if half => whole,
                _ => self.chars.len(),
            });
            if col >= end || half {
                continue;
            }
            match row.cell_text(col) {
                "" => self.push(' ', cell.style),
                t => t.chars().for_each(|c| self.push(c, cell.style)),
            }
        }
        columns.push(self.chars.len());
        columns
    }

    fn push(&mut self, c: char, style: Style) {
        self.chars.push(c);
        self.styles.push(style);
    }

    fn select(&mut self, screen: &StyledScreen, columns: &[Vec<usize>]) {
        let Some(s) = screen.selection else { return };
        let (first, last) = (s.start.min(s.end), s.start.max(s.end));
        // The rows' column `col`, or their end.
        let at = |row: u16, col: usize| {
            columns
                .get(usize::from(row))
                .map_or(self.chars.len(), |c| c[col.min(c.len().saturating_sub(1))])
        };
        // Past a cell is where the next character begins: a wide one's
        // second half doesn't begin any.
        let past = |row: u16, col: u16| {
            let cells = screen
                .rows
                .get(usize::from(row))
                .map_or(&[][..], |r| &r.cells);
            let next = (usize::from(col) + 1..cells.len()).find(|&c| cells[c].width != 0);
            at(row, next.unwrap_or(cells.len()))
        };
        let ranges: Vec<Range<usize>> = if s.rectangular {
            let (left, right) = (first.col.min(last.col), first.col.max(last.col));
            (first.row..=last.row)
                .map(|r| at(r, left.into())..past(r, right))
                .collect()
        } else {
            std::iter::once(at(first.row, first.col.into())..past(last.row, last.col)).collect()
        };
        self.selection = ranges.into_iter().filter(|r| !r.is_empty()).collect();
    }

    /// How many characters there are.
    pub fn len(&self) -> usize {
        self.chars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    /// The characters in `range`, as many as there are.
    pub fn text(&self, range: Range<usize>) -> String {
        let end = range.end.min(self.len());
        self.chars[range.start.min(end)..end].iter().collect()
    }

    /// The offset of the program's cursor; the end when its line isn't in
    /// view.
    pub fn caret(&self) -> usize {
        self.caret
    }

    /// The selected text: one range, or one for each row of a rectangle.
    pub fn selection(&self) -> &[Range<usize>] {
        &self.selection
    }

    /// The unit the character at `offset` is in.
    pub fn unit_at(&self, offset: usize, unit: Unit) -> Range<usize> {
        let offset = offset.min(self.len());
        match unit {
            Unit::Character => offset..(offset + 1).min(self.len()),
            Unit::Row => self.row(self.row_at(offset)),
            Unit::Line => {
                let (mut first, mut last) = (self.row_at(offset), self.row_at(offset));
                while first > 0 && self.rows[first - 1].wrapped {
                    first -= 1;
                }
                while self.rows.get(last).is_some_and(|r| r.wrapped) {
                    last += 1;
                }
                self.row(first).start..self.row(last).end
            }
            Unit::Word => {
                let line = self.unit_at(offset, Unit::Line);
                let class = |i: usize| Class::of(self.chars[i]);
                let begins = |i: usize| {
                    class(i) != Class::Blank && (i == line.start || class(i - 1) != class(i))
                };
                let start = (line.start..=offset)
                    .rev()
                    .find(|&i| i < line.end && begins(i))
                    .unwrap_or(line.start);
                let end = (offset + 1..line.end)
                    .find(|&i| begins(i))
                    .unwrap_or(line.end);
                start..end
            }
        }
    }

    /// The style of the character at `offset`, and the characters around
    /// it that share it.
    pub fn style_at(&self, offset: usize) -> (Style, Range<usize>) {
        let Some(&style) = self.styles.get(offset) else {
            return (Style::default(), self.len()..self.len());
        };
        let differs = |s: &Style| *s != style;
        let start = self.styles[..offset]
            .iter()
            .rposition(differs)
            .map_or(0, |i| i + 1);
        let end = self.styles[offset..]
            .iter()
            .position(differs)
            .map_or(self.len(), |i| offset + i);
        (style, start..end)
    }

    fn row_at(&self, offset: usize) -> usize {
        self.rows
            .partition_point(|r| r.start <= offset)
            .saturating_sub(1)
    }

    fn row(&self, row: usize) -> Range<usize> {
        let start = |r: usize| self.rows.get(r).map_or(self.len(), |r| r.start);
        start(row)..start(row + 1)
    }

    /// A row's characters without the newline.
    fn row_text(&self, row: usize) -> &[char] {
        let chars = &self.chars[self.row(row)];
        chars.strip_suffix(&['\n']).unwrap_or(chars)
    }

    /// The edits that make this text `new`'s, to be made in this order.
    pub fn edits_to(&self, new: &Self) -> Vec<Edit> {
        if self.chars == new.chars {
            return Vec::new();
        }
        let mut edits = Edits::default();
        // Lines that left at the top, or came back there.
        let moved = scrolled(self, new);
        let (gone, back) = (moved.max(0) as usize, (-moved).max(0) as usize);
        edits.push(self.row(gone).start, &new.chars[..new.row(back).start]);

        let (old_rows, new_rows) = (self.rows.len() - gone, new.rows.len() - back);
        for i in 0..old_rows.max(new_rows) {
            // Past either's last row is an empty one.
            let old = &self.chars[self.row(gone + i)];
            let new = &new.chars[new.row(back + i)];
            let shorter = old.len().min(new.len());
            let same = |(a, b): &(&char, &char)| a == b;
            let before = old.iter().zip(new).take_while(same).count();
            let after = (old.iter().rev().zip(new.iter().rev()))
                .take(shorter - before)
                .take_while(same)
                .count();
            edits.keep(&new[..before]);
            edits.push(old.len() - before - after, &new[before..new.len() - after]);
            edits.keep(&new[new.len() - after..]);
        }
        edits.done
    }

    /// Takes out what an edit removes.
    pub fn remove(&mut self, edit: &Edit) {
        let end = edit.removed.end.min(self.len());
        let range = edit.removed.start.min(end)..end;
        self.chars.drain(range.clone());
        self.styles.drain(range);
    }

    /// Puts in what an edit inserts, after [`remove`](Self::remove).
    /// Offsets of rows, caret and selection are the old text's until this
    /// is replaced by the new.
    pub fn insert(&mut self, edit: &Edit) {
        let at = edit.removed.start.min(self.len());
        self.chars.splice(at..at, edit.inserted.chars());
        let count = edit.inserted.chars().count();
        self.styles
            .splice(at..at, std::iter::repeat_n(Style::default(), count));
    }
}

/// Edits as they are found, from the start of the text to its end.
#[derive(Default)]
struct Edits {
    done: Vec<Edit>,
    /// Where the next one goes, with those before it made.
    at: usize,
    /// What was kept since the last one.
    kept: Vec<char>,
}

impl Edits {
    fn keep(&mut self, chars: &[char]) {
        self.at += chars.len();
        self.kept.extend(chars);
    }

    fn push(&mut self, removed: usize, inserted: &[char]) {
        if removed == 0 && inserted.is_empty() {
            return;
        }
        match self.done.last_mut() {
            // Lines that change together are read together.
            Some(last) if matches!(*self.kept, [] | ['\n']) => {
                last.removed.end += self.kept.len() + removed;
                last.inserted.extend(&self.kept);
                last.inserted.extend(inserted);
            }
            _ => self.done.push(Edit {
                removed: self.at..self.at + removed,
                inserted: inserted.iter().collect(),
            }),
        }
        self.at += inserted.len();
        self.kept.clear();
    }
}

/// How many rows went off the top from `old` to `new`; negative if rows
/// came in there. The move that leaves the most rows with text where they
/// were, and none unless that is more than stay without one.
fn scrolled(old: &ScreenText, new: &ScreenText) -> isize {
    let rows = |t: &ScreenText| t.rows.len();
    let stay = |by: isize| {
        let (o, n) = (by.max(0) as usize, (-by).max(0) as usize);
        (o..rows(old))
            .zip(n..rows(new))
            .filter(|&(o, n)| !old.row_text(o).is_empty() && old.row_text(o) == new.row_text(n))
            .count()
    };
    let mut best = (stay(0), 0);
    for by in 1..rows(old).max(rows(new)) as isize {
        for by in [by, -by] {
            let count = stay(by);
            if count > best.0 {
                best = (count, by);
            }
        }
    }
    best.1
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Blank,
    Word,
    Symbol,
}

impl Class {
    fn of(c: char) -> Self {
        if c.is_whitespace() {
            Self::Blank
        } else if c.is_alphanumeric() || c == '_' {
            Self::Word
        } else {
            Self::Symbol
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_vt::{Attrs, CellPoint, Config, DefaultTerminal, Selection, Size, Terminal};
    use proptest::prelude::*;

    struct Pane {
        term: DefaultTerminal,
        screen: StyledScreen,
    }

    impl Pane {
        fn new(cols: u16, rows: u16) -> Self {
            Self {
                term: DefaultTerminal::new(Config {
                    size: Size::new(cols, rows),
                    ..Config::default()
                }),
                screen: StyledScreen::default(),
            }
        }

        fn read(&mut self, output: &str) -> ScreenText {
            self.read_back(output, 0)
        }

        fn read_back(&mut self, output: &str, scroll: usize) -> ScreenText {
            self.term.feed(output.as_bytes());
            self.term.styled_screen(scroll, &mut self.screen);
            ScreenText::new(&self.screen)
        }
    }

    fn all(t: &ScreenText) -> String {
        t.text(0..usize::MAX)
    }

    /// The edits, checked to make `new` of `old`, as (removed, inserted).
    fn edits(old: &ScreenText, new: &ScreenText) -> Vec<(String, String)> {
        let mut t = old.clone();
        let mut out = Vec::new();
        for e in old.edits_to(new) {
            let removed = t.text(e.removed.clone());
            assert_eq!(removed.chars().count(), e.removed.len());
            t.remove(&e);
            t.insert(&e);
            assert_eq!(t.chars.len(), t.styles.len());
            out.push((removed, e.inserted));
        }
        assert_eq!(all(&t), all(new));
        out
    }

    fn pairs(of: &[(&str, &str)]) -> Vec<(String, String)> {
        of.iter().map(|(a, b)| ((*a).into(), (*b).into())).collect()
    }

    #[test]
    fn the_screen_is_text_with_a_caret() {
        let mut p = Pane::new(10, 5);
        assert_eq!(all(&p.read("")), "");
        let t = p.read("one\r\n\r\n$ ");
        // The blank before the caret counts, those after it don't.
        assert_eq!(all(&t), "one\n\n$ ");
        assert_eq!(t.caret(), 7);
        let t = p.read("\x1b[1;2H");
        assert_eq!((all(&t).as_str(), t.caret()), ("one\n\n$", 1));
        // The caret may be on a blank row below the text.
        let t = p.read("\x1b[5;1H");
        assert_eq!((all(&t).as_str(), t.caret()), ("one\n\n$\n\n", 8));
    }

    #[test]
    fn soft_wrapped_rows_run_on() {
        let t = Pane::new(5, 4).read("ab cdefgh\r\nx");
        assert_eq!(all(&t), "ab cdefgh\nx");
        assert_eq!(t.unit_at(6, Unit::Row), 5..10);
        assert_eq!(t.unit_at(6, Unit::Line), 0..10);
        // A word goes on over the wrap.
        assert_eq!(t.unit_at(4, Unit::Word), 3..10);
    }

    #[test]
    fn wide_characters_count_once() {
        let mut p = Pane::new(10, 2);
        let t = p.read("한글 e\u{301}!");
        assert_eq!(all(&t), "한글 e\u{301}!");
        assert_eq!(t.caret(), 6);
        p.screen.selection = Some(Selection {
            start: CellPoint::new(0, 0),
            end: CellPoint::new(2, 0),
            rectangular: false,
        });
        assert_eq!(
            ScreenText::new(&p.screen).selection(),
            std::slice::from_ref(&(0..2))
        );
    }

    #[test]
    fn units_around_an_offset() {
        let t = Pane::new(20, 3).read("  ls -la /tmp\r\nok");
        let word = |at| t.text(t.unit_at(at, Unit::Word));
        assert_eq!(word(0), "  ");
        assert_eq!(word(2), "ls ");
        assert_eq!(word(4), "ls ");
        assert_eq!(word(5), "-");
        assert_eq!(word(6), "la ");
        assert_eq!(word(13), "tmp\n");
        assert_eq!(word(14), "ok");
        assert_eq!(t.unit_at(3, Unit::Character), 3..4);
        assert_eq!(t.text(t.unit_at(3, Unit::Row)), "  ls -la /tmp\n");
        // At the very end, where the caret mostly is.
        assert_eq!(t.unit_at(16, Unit::Character), 16..16);
        assert_eq!(t.text(t.unit_at(16, Unit::Row)), "ok");
        assert_eq!(word(16), "ok");
        assert_eq!(t.unit_at(999, Unit::Row), 14..16);
        let none = ScreenText::default();
        for unit in [Unit::Character, Unit::Word, Unit::Row, Unit::Line] {
            assert_eq!(none.unit_at(3, unit), 0..0);
        }
    }

    #[test]
    fn styles_come_in_runs() {
        let t = Pane::new(20, 2).read("a\x1b[1mbold\x1b[m z");
        let (style, run) = t.style_at(3);
        assert!(style.attrs.contains(Attrs::BOLD));
        assert_eq!(run, 1..5);
        assert_eq!(t.style_at(0), (Style::default(), 0..1));
        assert_eq!(t.style_at(99), (Style::default(), 7..7));
    }

    #[test]
    fn selections_become_ranges() {
        let mut p = Pane::new(10, 4);
        p.read("abcd\r\nef\r\nghij");
        let mut select = |start, end, rectangular| {
            p.screen.selection = Some(Selection {
                start,
                end,
                rectangular,
            });
            ScreenText::new(&p.screen).selection().to_vec()
        };
        let at = CellPoint::new;
        assert_eq!(
            select(at(2, 0), at(1, 2), false),
            std::slice::from_ref(&(2..10))
        );
        assert_eq!(
            select(at(1, 2), at(2, 0), false),
            std::slice::from_ref(&(2..10))
        );
        // A rectangle has a range for each row with text in it.
        assert_eq!(select(at(2, 0), at(3, 2), true), [2..4, 10..12]);
        // Blank cells past a row's text have none.
        assert!(select(at(5, 1), at(8, 1), false).is_empty());
        assert!(select(at(0, 3), at(8, 3), false).is_empty());
    }

    #[test]
    fn typing_and_erasing_are_one_character() {
        let mut p = Pane::new(20, 4);
        let a = p.read("$ l");
        let b = p.read("s");
        assert_eq!(edits(&a, &b), pairs(&[("", "s")]));
        let c = p.read("\x08 \x08");
        assert_eq!(edits(&b, &c), pairs(&[("s", "")]));
        // Only the caret moved.
        let d = p.read("\x1b[D");
        assert!(edits(&c, &d).is_empty());
        assert_ne!(c.caret(), d.caret());
    }

    #[test]
    fn output_is_one_piece() {
        let mut p = Pane::new(20, 8);
        let a = p.read("$ ls");
        let b = p.read("\r\none\r\ntwo\r\n$ ");
        assert_eq!(edits(&a, &b), pairs(&[("", "\none\ntwo\n$ ")]));
    }

    #[test]
    fn scrolling_takes_lines_off_the_top() {
        let mut p = Pane::new(20, 4);
        let a = p.read("1\r\n2\r\n3\r\n$ ls");
        let b = p.read("\r\none\r\n$ ");
        assert_eq!(edits(&a, &b), pairs(&[("1\n2\n", ""), ("", "\none\n$ ")]));
        // The person scrolls back: the lines come in at the top.
        let c = p.read_back("", 2);
        assert_eq!(all(&c), "1\n2\n3\n$ ls");
        assert_eq!(c.caret(), c.len());
        assert_eq!(edits(&b, &c), pairs(&[("", "1\n2\n"), ("\none\n$ ", "")]));
    }

    #[test]
    fn a_scrolled_region_keeps_what_is_below_it() {
        let mut p = Pane::new(20, 5);
        let a = p.read("a\r\nb\r\nc\r\nd\r\n-- status --\x1b[1;4r\x1b[4;1H");
        let b = p.read("\ne");
        let found = edits(&a, &b);
        assert_eq!(found[0], ("a\n".into(), String::new()));
        assert!(found.iter().any(|(_, i)| i.starts_with('e')), "{found:?}");
    }

    #[test]
    fn rows_change_on_their_own() {
        let mut p = Pane::new(20, 5);
        let a = p.read("title\r\n\r\ncount 1\r\n\r\nok");
        let b = p.read("\x1b[3;7H2\x1b[5;1Hno");
        assert_eq!(edits(&a, &b), pairs(&[("1", "2"), ("ok", "no")]));
    }

    #[test]
    fn a_screen_of_new_lines_is_one_piece() {
        let mut p = Pane::new(20, 3);
        let a = p.read("one\r\ntwo\r\n$ seq");
        let b = p.read("\r\n1\r\n2\r\n3\r\n4\r\n$ ");
        // The prompt is where one was already.
        let lines = pairs(&[("one\ntwo", "3\n4"), ("seq", "")]);
        assert_eq!(edits(&a, &b), lines);
    }

    #[test]
    fn repeated_lines_do_not_count_as_scrolling() {
        let mut p = Pane::new(5, 3);
        let a = p.read("y\r\ny\r\ny\r\ny");
        let b = p.read("\r\ny\r\ny");
        assert!(edits(&a, &b).is_empty());
    }

    proptest! {
        /// Whatever happens to the screen, the edits make the new text.
        #[test]
        fn edits_always_lead_to_the_new_text(
            size in (2u16..12, 1u16..6),
            first in "([a-c한 ]{0,6}|\r\n|\x1b\\[[1-5];[1-9]H|\x1b\\[2J){0,12}",
            then in "([a-c한 ]{0,6}|\r\n|\x1b\\[[1-5];[1-9]H|\x1b\\[2J|\x1bM){0,12}",
            back in 0usize..4,
        ) {
            let mut p = Pane::new(size.0, size.1);
            let a = p.read(&first);
            let b = p.read_back(&then, back);
            edits(&a, &b);
            for t in [&a, &b] {
                prop_assert!(t.caret() <= t.len());
                for at in 0..=t.len() {
                    for unit in [Unit::Character, Unit::Word, Unit::Row, Unit::Line] {
                        let u = t.unit_at(at, unit);
                        prop_assert!(u.start <= at && at <= u.end && u.end <= t.len());
                    }
                    let run = t.style_at(at).1;
                    prop_assert!(run.contains(&at) || at == t.len());
                }
            }
        }
    }
}
