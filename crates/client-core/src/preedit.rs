//! The text an input method is composing (its preedit), shown in a pane
//! where it will be typed.
//!
//! The program knows nothing of it until it is committed: a shell keeps
//! what its toolkit's input method says, and draws a copy of the pane's
//! screen with the text laid over it ([`Preedit::show_in`]).

use std::ops::Range;

use baud_vt::{Style, StyledCell, StyledRow, StyledScreen, Underline};
use unicode_width::UnicodeWidthChar;

/// Text being composed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preedit {
    pub text: String,
    /// Where the input method's own cursor is, as an offset in `text` in
    /// bytes.
    pub cursor: usize,
    /// How the input method wants parts of the text to look, such as the
    /// clause being converted: ranges of `text` in bytes. The rest is
    /// underlined.
    pub styles: Vec<(Range<usize>, Style)>,
}

/// One character of the preedit with the marks that combine with it.
struct Cluster {
    text: String,
    width: u16,
    style: Style,
}

impl Preedit {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Lays the text over `screen` from its cursor, which moves to the
    /// input method's. Text that would run past the end of the line starts
    /// further left instead, and of text longer than the line the part
    /// around the cursor shows.
    ///
    /// Does nothing when the cursor's line isn't in view: a shell scrolls
    /// back to it as the person types.
    pub fn show_in(&self, screen: &mut StyledScreen) {
        let Some(row) = screen.rows.get_mut(usize::from(screen.cursor.row)) else {
            return;
        };
        let cols = u16::try_from(row.cells.len()).unwrap_or(u16::MAX);
        let (mut clusters, mut caret) = self.clusters();
        if clusters.is_empty() || cols == 0 {
            return;
        }
        // The cursor needs a cell too, also after the text.
        while caret >= cols && !clusters.is_empty() {
            caret -= clusters.remove(0).width;
        }
        let mut width = 0;
        clusters.retain(|c| {
            let fits = width + c.width <= cols;
            width = if fits { width + c.width } else { cols };
            fits
        });
        let width: u16 = clusters.iter().map(|c| c.width).sum();
        let at = screen.cursor.col.min(cols - width.max(caret + 1));
        *row = overlay(row, at, &clusters);
        screen.cursor.col = at + caret;
    }

    /// The text in cells, and how many of them are before the cursor.
    fn clusters(&self) -> (Vec<Cluster>, u16) {
        let mut out: Vec<Cluster> = Vec::new();
        let (mut width, mut caret) = (0u16, None);
        for (i, c) in self.text.char_indices() {
            // Control characters have no width, and no place here.
            let Some(w) = c.width() else { continue };
            match out.last_mut() {
                Some(last) if w == 0 => last.text.push(c),
                _ => {
                    if i >= self.cursor {
                        caret.get_or_insert(width);
                    }
                    let w = w.max(1) as u16;
                    width = width.saturating_add(w);
                    out.push(Cluster {
                        text: c.into(),
                        width: w,
                        style: self.style_at(i),
                    });
                }
            }
        }
        (out, caret.unwrap_or(width))
    }

    fn style_at(&self, at: usize) -> Style {
        let given = self.styles.iter().rev().find(|(r, _)| r.contains(&at));
        given.map_or(
            Style {
                underline: Underline::Single,
                ..Style::default()
            },
            |(_, s)| *s,
        )
    }
}

/// `row` with `clusters` in place of its cells from `at` on.
fn overlay(row: &StyledRow, at: u16, clusters: &[Cluster]) -> StyledRow {
    let at = usize::from(at);
    let end = at + clusters.iter().map(|c| usize::from(c.width)).sum::<usize>();
    let mut out = StyledRow {
        wrapped: row.wrapped,
        ..StyledRow::default()
    };
    // The row's own cell; blank where the other half of its wide character
    // is covered.
    let own = |out: &mut StyledRow, col: usize| {
        let cell = &row.cells[col];
        let cut = (cell.width == 2 && col + 1 == at) || (cell.width == 0 && col == end);
        if cut {
            push(out, "", 1, cell.style);
        } else {
            push(out, row.cell_text(col), cell.width, cell.style);
        }
    };
    for col in 0..at {
        own(&mut out, col);
    }
    for c in clusters {
        push(&mut out, &c.text, c.width as u8, c.style);
        if c.width == 2 {
            push(&mut out, "", 0, c.style);
        }
    }
    for col in end..row.cells.len() {
        own(&mut out, col);
    }
    out
}

fn push(row: &mut StyledRow, text: &str, width: u8, style: Style) {
    let start = row.text.len() as u32;
    row.text.push_str(text);
    row.cells.push(StyledCell {
        text: start..row.text.len() as u32,
        width,
        style,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_vt::{Attrs, Config, DefaultTerminal, Size, Terminal};

    fn screen(cols: u16, output: &str) -> StyledScreen {
        let mut term = DefaultTerminal::new(Config {
            size: Size::new(cols, 2),
            ..Config::default()
        });
        term.feed(output.as_bytes());
        let mut screen = StyledScreen::default();
        term.styled_screen(0, &mut screen);
        screen
    }

    fn preedit(text: &str, cursor: usize) -> Preedit {
        Preedit {
            text: text.into(),
            cursor,
            styles: Vec::new(),
        }
    }

    /// The first row with blanks as dots, and the cursor's column.
    fn shown(screen: &StyledScreen) -> (String, u16) {
        let row = &screen.rows[0];
        assert_eq!(row.cells.len(), usize::from(screen.size.cols));
        let text = (0..row.cells.len())
            .filter(|&c| row.cells[c].width != 0)
            .map(|c| match row.cell_text(c) {
                "" => ".",
                t => t,
            })
            .collect();
        (text, screen.cursor.col)
    }

    fn after(cols: u16, output: &str, p: &Preedit) -> (String, u16) {
        let mut s = screen(cols, output);
        p.show_in(&mut s);
        shown(&s)
    }

    #[test]
    fn it_shows_at_the_cursor_underlined() {
        let mut s = screen(10, "$ ");
        preedit("ni", 2).show_in(&mut s);
        assert_eq!(shown(&s), ("$.ni......".into(), 4));
        let underlined: Vec<bool> = s.rows[0]
            .cells
            .iter()
            .map(|c| c.style.underline == Underline::Single)
            .collect();
        assert_eq!(underlined[1..5], [false, true, true, false]);
        // The input method's cursor may be inside.
        assert_eq!(after(10, "$ ", &preedit("ni", 1)).1, 3);
    }

    #[test]
    fn wide_text_takes_two_cells_and_marks_none() {
        assert_eq!(
            after(10, "$ ", &preedit("한글", 6)),
            ("$.한글....".into(), 6)
        );
        assert_eq!(
            after(10, "$ ", &preedit("e\u{301}x", 3)),
            ("$.e\u{301}x......".into(), 3)
        );
        // A mark alone still shows.
        assert_eq!(after(10, "$ ", &preedit("\u{301}", 2)).1, 3);
    }

    #[test]
    fn it_moves_left_at_the_end_of_the_line() {
        // With room for the cursor after it.
        assert_eq!(
            after(8, "1234567", &preedit("abc", 3)),
            ("1234abc.".into(), 7)
        );
        // Longer than the line: the part with the cursor.
        assert_eq!(
            after(8, "$ ", &preedit("abcdefghij", 10)),
            ("defghij.".into(), 7)
        );
        assert_eq!(
            after(8, "$ ", &preedit("abcdefghij", 0)),
            ("abcdefgh".into(), 0)
        );
        assert_eq!(after(8, "$ ", &preedit("한글한글", 12)).1, 7);
        assert_eq!(after(2, "", &preedit("한글", 6)).0, "..");
    }

    #[test]
    fn a_wide_character_it_half_covers_goes_blank() {
        let s = |cursor: &str| format!("한글\x1b[1;{cursor}H");
        // Over the first half of the second character.
        assert_eq!(after(6, &s("3"), &preedit("a", 1)).0, "한a...");
        // The cursor on a character's second half counts as on the first.
        let mut half = screen(6, &s("1"));
        half.cursor.col = 1;
        preedit("a", 1).show_in(&mut half);
        assert_eq!(shown(&half).0, ".a글..");
    }

    #[test]
    fn styles_are_the_input_methods() {
        let mut converting = Style::default();
        converting.attrs.set(Attrs::INVERSE, true);
        let mut p = preedit("abc", 0);
        p.styles = vec![(1..2, converting)];
        let mut s = screen(10, "");
        p.show_in(&mut s);
        let cells = &s.rows[0].cells;
        assert_eq!(cells[0].style.underline, Underline::Single);
        assert_eq!(cells[1].style, converting);
        assert_eq!(cells[2].style.underline, Underline::Single);
    }

    #[test]
    fn nothing_without_text_or_its_line() {
        let before = screen(10, "$ ");
        let mut s = before.clone();
        preedit("", 0).show_in(&mut s);
        preedit("\u{7}", 0).show_in(&mut s);
        assert_eq!(s, before);
        // Scrolled back past the cursor.
        s.cursor.row = 2;
        let away = s.clone();
        preedit("ni", 2).show_in(&mut s);
        assert_eq!(s, away);
    }
}
