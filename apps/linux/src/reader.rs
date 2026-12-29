//! What a pane says to assistive technology, over AT-SPI through GTK: its
//! screen as text ([`ScreenText`]), where the cursor is, what is selected,
//! and each change, so that a screen reader reads new output.
//!
//! The text is what a person sees: scrolled back, it is that. It follows
//! the terminal soon after each change, whether or not the pane is being
//! drawn: a compositor may stop asking for frames while the screen is off.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::time::{Duration, Instant};

use baud_client_core::reading::{ScreenText, Unit};
use baud_client_core::vt::{Attrs, Rgb, Style, Underline};
use baud_render::Theme;
use gtk::glib;
use gtk::prelude::*;

/// How long after a change the next is told, at the least. A person hardly
/// types faster, so each character typed is a change of its own, which a
/// screen reader tells from output.
const TYPING: Duration = Duration::from_millis(30);

/// The same after more came than a person types: a program can redraw the
/// screen for every frame, and output is read better in larger pieces.
const OUTPUT: Duration = Duration::from_millis(150);

/// A pane's text as assistive technology knows it.
#[derive(Default)]
pub struct Reader {
    text: RefCell<ScreenText>,
    /// The pane had a terminal when the text was last read.
    had_screen: Cell<bool>,
    due: RefCell<Option<glib::SourceId>>,
    /// When the next change may be told.
    next: Cell<Option<Instant>>,
}

impl Reader {
    /// Calls `read` once the text may be brought up to date, unless that is
    /// to happen already.
    pub fn soon(&self, read: impl FnOnce() + 'static) {
        let mut due = self.due.borrow_mut();
        if due.is_some() {
            return;
        }
        let now = Instant::now();
        let wait = self
            .next
            .get()
            .map_or(Duration::ZERO, |next| next.saturating_duration_since(now));
        *due = Some(glib::timeout_add_local_once(wait, read));
    }

    /// Takes the pane's text as it is now (`None` without a terminal), and
    /// tells what changed. In answer to [`soon`](Self::soon).
    pub fn update(&self, widget: &impl IsA<gtk::AccessibleText>, new: Option<ScreenText>) {
        self.due.take();
        let has_screen = new.is_some();
        let new = new.unwrap_or_default();
        // A pane that opens isn't news to read out: a screen reader reads
        // what it wants of it as it gets there.
        let mut inserted = 0;
        if self.had_screen.replace(has_screen) && has_screen {
            inserted = self.tell_edits(widget, &new);
        }
        let wait = if inserted > 2 { OUTPUT } else { TYPING };
        self.next.set(Some(Instant::now() + wait));
        let old = self.text.replace(new);
        let text = self.text.borrow();
        let (caret, selection) = (
            text.caret() != old.caret(),
            text.selection() != old.selection(),
        );
        drop(text);
        // GTK reads the text as it is told, so nothing may be borrowed.
        if caret {
            widget.update_caret_position();
        }
        if selection {
            widget.update_selection_bound();
        }
    }

    /// Returns how many characters came.
    fn tell_edits(&self, widget: &impl IsA<gtk::AccessibleText>, new: &ScreenText) -> usize {
        let edits = self.text.borrow().edits_to(new);
        let mut inserted = 0;
        for e in edits {
            // GTK sends the text that goes with each: it has to be there
            // still, and there already.
            if !e.removed.is_empty() {
                let (start, end) = (offset(e.removed.start), offset(e.removed.end));
                widget.update_contents(gtk::AccessibleTextContentChange::Remove, start, end);
                self.text.borrow_mut().remove(&e);
            }
            if !e.inserted.is_empty() {
                self.text.borrow_mut().insert(&e);
                let count = e.inserted.chars().count();
                inserted += count;
                let start = e.removed.start;
                let end = start + count;
                widget.update_contents(
                    gtk::AccessibleTextContentChange::Insert,
                    offset(start),
                    offset(end),
                );
            }
        }
        inserted
    }

    pub fn stop(&self) {
        if let Some(due) = self.due.take() {
            due.remove();
        }
    }

    pub fn contents(&self, start: u32, end: u32) -> glib::Bytes {
        bytes(self.text.borrow().text(start as usize..end as usize))
    }

    pub fn contents_at(
        &self,
        at: u32,
        granularity: gtk::AccessibleTextGranularity,
    ) -> (u32, u32, glib::Bytes) {
        use gtk::AccessibleTextGranularity as Granularity;
        let unit = match granularity {
            Granularity::Character => Unit::Character,
            Granularity::Word => Unit::Word,
            // Programs' output has no sentences to tell from its lines.
            Granularity::Sentence | Granularity::Paragraph => Unit::Line,
            _ => Unit::Row,
        };
        let text = self.text.borrow();
        let found = text.unit_at(at as usize, unit);
        (
            offset(found.start),
            offset(found.end),
            bytes(text.text(found)),
        )
    }

    pub fn caret(&self) -> u32 {
        offset(self.text.borrow().caret())
    }

    pub fn selection(&self) -> Vec<gtk::AccessibleTextRange> {
        self.text.borrow().selection().iter().map(range).collect()
    }

    /// How the character at `at` looks, as far as one can hear of it. Never
    /// empty: GTK 4.14 crashes on a character without attributes when one
    /// is asked for by name.
    pub fn attributes(
        &self,
        at: u32,
        theme: &Theme,
    ) -> Vec<(gtk::AccessibleTextRange, glib::GString, glib::GString)> {
        let (style, run) = self.text.borrow().style_at(at as usize);
        attributes_of(&style, theme)
            .into_iter()
            .map(|(name, value)| (range(&run), name.into(), value.into()))
            .collect()
    }
}

/// The attributes of text in the default style, and the font's.
pub fn default_attributes(family: &str, theme: &Theme) -> Vec<(glib::GString, glib::GString)> {
    let family = (gtk::ACCESSIBLE_ATTRIBUTE_FAMILY.as_str(), family.to_owned());
    std::iter::once(family)
        .chain(attributes_of(&Style::default(), theme))
        .map(|(name, value)| (name.into(), value.into()))
        .collect()
}

fn attributes_of(style: &Style, theme: &Theme) -> [(&'static str, String); 6] {
    let has = |a| style.attrs.contains(a);
    let mut fg = theme.resolve(style.fg, theme.foreground);
    let mut bg = theme.resolve(style.bg, theme.background);
    if has(Attrs::INVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }
    let color = |c: Rgb| format!("{},{},{}", c.r, c.g, c.b);
    let underline = match style.underline {
        Underline::None => gtk::ACCESSIBLE_ATTRIBUTE_UNDERLINE_NONE,
        Underline::Double => gtk::ACCESSIBLE_ATTRIBUTE_UNDERLINE_DOUBLE,
        Underline::Curly => gtk::ACCESSIBLE_ATTRIBUTE_UNDERLINE_ERROR,
        _ => gtk::ACCESSIBLE_ATTRIBUTE_UNDERLINE_SINGLE,
    };
    let slant = if has(Attrs::ITALIC) {
        gtk::ACCESSIBLE_ATTRIBUTE_STYLE_ITALIC
    } else {
        gtk::ACCESSIBLE_ATTRIBUTE_STYLE_NORMAL
    };
    let weight = if has(Attrs::BOLD) { "700" } else { "400" };
    [
        (gtk::ACCESSIBLE_ATTRIBUTE_WEIGHT.as_str(), weight.to_owned()),
        (gtk::ACCESSIBLE_ATTRIBUTE_STYLE.as_str(), slant.to_string()),
        (
            gtk::ACCESSIBLE_ATTRIBUTE_UNDERLINE.as_str(),
            underline.to_string(),
        ),
        (
            gtk::ACCESSIBLE_ATTRIBUTE_STRIKETHROUGH.as_str(),
            has(Attrs::STRIKETHROUGH).to_string(),
        ),
        (gtk::ACCESSIBLE_ATTRIBUTE_FOREGROUND.as_str(), color(fg)),
        (gtk::ACCESSIBLE_ATTRIBUTE_BACKGROUND.as_str(), color(bg)),
    ]
}

/// The screen's text has far fewer characters than this can count.
fn offset(at: usize) -> u32 {
    u32::try_from(at).unwrap_or(u32::MAX)
}

fn range(of: &Range<usize>) -> gtk::AccessibleTextRange {
    gtk::AccessibleTextRange::new(of.start, of.len())
}

fn bytes(text: String) -> glib::Bytes {
    // GTK ends it with a NUL, and would cut it at one of the text's; a
    // terminal's cells have none.
    glib::Bytes::from_owned(text.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_client_core::vt::Color;

    #[test]
    fn attributes_say_how_it_looks() {
        let theme = Theme::baud_night();
        let find = |style: &Style, name: &str| {
            let all = attributes_of(style, &theme);
            all.into_iter().find(|(n, _)| *n == name).unwrap().1
        };
        let mut style = Style {
            fg: Color::Rgb(Rgb::new(1, 2, 3)),
            ..Style::default()
        };
        assert_eq!(find(&style, "weight"), "400");
        assert_eq!(find(&style, "fg-color"), "1,2,3");
        style.attrs = Attrs::BOLD | Attrs::INVERSE;
        style.underline = Underline::Dotted;
        assert_eq!(find(&style, "weight"), "700");
        assert_eq!(find(&style, "underline"), "single");
        assert_eq!(find(&style, "bg-color"), "1,2,3");
        let default = default_attributes("Mono", &theme);
        assert!(
            default
                .iter()
                .any(|(n, v)| n == "family-name" && v == "Mono")
        );
    }
}
