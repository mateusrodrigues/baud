//! What GTK's input methods (IBus, Fcitx, the compositor's own on Wayland,
//! dead keys) say of the text being composed, as the client core takes it.

use baud_client_core::preedit::Preedit;
use baud_client_core::vt::{Attrs, Color, Rgb, Style, Underline};
use gtk::{pango, prelude::*};

/// Has GTK set up the display's input method before `window` is shown.
///
/// On Wayland, GTK asks the compositor for text input when the first text
/// widget takes the focus, and a pane comes only once the server has
/// answered, when the window has the focus already. Compositors built on
/// wlroots (Sway and others) announce the focus only to text inputs that
/// exist when it moves, so the input method would stay off until the person
/// left the window and came back.
///
/// GTK learns what the compositor offers from its answer, and until then
/// its Wayland context ignores losing the focus: GTK would go on using this
/// one after it is freed, and crash when the window gets the focus. So this
/// waits for the answer in between.
pub fn prepare(window: &impl IsA<gtk::Widget>) {
    let im = gtk::IMMulticontext::new();
    im.set_client_widget(Some(window));
    im.focus_in();
    window.display().sync();
    im.focus_out();
    im.set_client_widget(gtk::Widget::NONE);
}

/// The text `im` is composing, its cursor and how it marks its parts.
pub fn preedit(im: &impl IsA<gtk::IMContext>) -> Preedit {
    let (text, attrs, cursor) = im.preedit_string();
    from_pango(&text, &attrs, cursor)
}

/// `cursor` counts characters.
fn from_pango(text: &str, attrs: &pango::AttrList, cursor: i32) -> Preedit {
    let cursor = usize::try_from(cursor).unwrap_or(0);
    let cursor = text
        .char_indices()
        .nth(cursor)
        .map_or(text.len(), |(at, _)| at);
    // Attributes overlap: each piece between two of their ends has a style
    // of its own.
    let attrs = attrs.attributes();
    let range = |a: &pango::Attribute| {
        let at = |i: u32| (i as usize).min(text.len());
        at(a.start_index())..at(a.end_index())
    };
    let mut ends: Vec<usize> = attrs
        .iter()
        .flat_map(|a| [range(a).start, range(a).end])
        .chain([0, text.len()])
        .collect();
    ends.sort_unstable();
    ends.dedup();
    let styles = ends.windows(2).map(|w| {
        let here = attrs
            .iter()
            .filter(|a| range(a).start <= w[0] && w[1] <= range(a).end);
        (w[0]..w[1], style(here))
    });
    Preedit {
        text: text.to_owned(),
        cursor,
        styles: styles.collect(),
    }
}

fn style<'a>(attrs: impl Iterator<Item = &'a pango::Attribute>) -> Style {
    let mut style = Style::default();
    let mut marks = Attrs::empty();
    for a in attrs {
        let int = || a.downcast_ref::<pango::AttrInt>().map(|a| a.value());
        let color = || a.downcast_ref::<pango::AttrColor>().map(|a| rgb(a.color()));
        match a.type_() {
            pango::AttrType::Underline => {
                style.underline = match int() {
                    Some(pango::ffi::PANGO_UNDERLINE_NONE) | None => Underline::None,
                    Some(pango::ffi::PANGO_UNDERLINE_DOUBLE) => Underline::Double,
                    Some(pango::ffi::PANGO_UNDERLINE_ERROR) => Underline::Curly,
                    Some(_) => Underline::Single,
                };
            }
            pango::AttrType::UnderlineColor => {
                style.underline_color = color().unwrap_or_default();
            }
            pango::AttrType::Foreground => style.fg = color().unwrap_or_default(),
            pango::AttrType::Background => style.bg = color().unwrap_or_default(),
            pango::AttrType::Weight => {
                marks.set(
                    Attrs::BOLD,
                    int().is_some_and(|w| w >= pango::ffi::PANGO_WEIGHT_BOLD),
                );
            }
            pango::AttrType::Strikethrough => {
                marks.set(Attrs::STRIKETHROUGH, int().is_some_and(|on| on != 0));
            }
            _ => {}
        }
    }
    style.attrs = marks;
    // A background without a text color was picked for black text on white.
    if let (Color::Rgb(bg), Color::Default) = (style.bg, style.fg) {
        style.fg = Color::Rgb(readable_on(bg));
    }
    // One that marks nothing still has to look unlike what is typed.
    if style.underline == Underline::None && style.bg == Color::Default {
        style.underline = Underline::Single;
    }
    style
}

fn rgb(c: pango::Color) -> Color {
    let byte = |v: u16| (v >> 8) as u8;
    Color::Rgb(Rgb::new(byte(c.red()), byte(c.green()), byte(c.blue())))
}

/// Black or white, whichever is easier to read on `bg`.
fn readable_on(bg: Rgb) -> Rgb {
    let light = 299 * u32::from(bg.r) + 587 * u32::from(bg.g) + 114 * u32::from(bg.b);
    if light > 128_000 {
        Rgb::new(0, 0, 0)
    } else {
        Rgb::new(255, 255, 255)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn over(a: impl Into<pango::Attribute>, range: std::ops::Range<u32>) -> pango::Attribute {
        let mut a: pango::Attribute = a.into();
        a.set_start_index(range.start);
        a.set_end_index(range.end);
        a
    }

    #[test]
    fn the_cursor_counts_characters() {
        let none = pango::AttrList::new();
        assert_eq!(from_pango("한글", &none, 1).cursor, 3);
        assert_eq!(from_pango("한글", &none, 2).cursor, 6);
        assert_eq!(from_pango("한글", &none, 9).cursor, 6);
        assert_eq!(from_pango("한글", &none, -1).cursor, 0);
        assert!(from_pango("", &none, 0).is_empty());
    }

    #[test]
    fn the_clause_being_converted_stands_out() {
        let attrs = pango::AttrList::new();
        attrs.insert(over(
            pango::AttrInt::new_underline(pango::Underline::Single),
            0..9,
        ));
        attrs.insert(over(
            pango::AttrColor::new_background(0xc8c8, 0xc8c8, 0xf0f0),
            3..6,
        ));
        let p = from_pango("かなや", &attrs, 1);
        let ranges: Vec<_> = p.styles.iter().map(|(r, _)| r.clone()).collect();
        assert_eq!(ranges, [0..3, 3..6, 6..9]);
        assert_eq!(p.styles[0].1.underline, Underline::Single);
        assert_eq!(p.styles[0].1.bg, Color::Default);
        let marked = p.styles[1].1;
        assert_eq!(marked.bg, Color::Rgb(Rgb::new(0xc8, 0xc8, 0xf0)));
        assert_eq!(marked.fg, Color::Rgb(Rgb::new(0, 0, 0)));
        assert_eq!(marked.underline, Underline::Single);
    }

    #[test]
    fn unmarked_text_is_underlined() {
        let p = from_pango("ni", &pango::AttrList::new(), 2);
        assert_eq!(p.styles.len(), 1);
        assert_eq!(p.styles[0].1.underline, Underline::Single);
        // Some input methods mark to the end with the largest index.
        let attrs = pango::AttrList::new();
        attrs.insert(over(
            pango::AttrInt::new_underline(pango::Underline::Double),
            0..u32::MAX,
        ));
        let p = from_pango("ni", &attrs, 2);
        assert_eq!(p.styles[0].0, 0..2);
        assert_eq!(p.styles[0].1.underline, Underline::Double);
    }
}
