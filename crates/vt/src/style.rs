//! A terminal's screen with styles, for drawing it: [`StyledScreen`], filled
//! by [`Terminal::styled_screen`](crate::Terminal::styled_screen).
//!
//! Colors stay as the program set them (the default, a palette index or
//! RGB): the client resolves them through its own theme, since replays don't
//! carry the palette.

use std::ops::Range;

use crate::Size;

/// An RGB color.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// A color as the program set it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Color {
    /// The theme's default: its foreground for text, its background for
    /// backgrounds, the text's own color for underlines.
    #[default]
    Default,
    /// An entry of the 256-color palette: 0-15 the theme's ANSI colors,
    /// 16-255 the color cube and gray ramp.
    Indexed(u8),
    /// A direct color.
    Rgb(Rgb),
}

/// How a cell's text is underlined (SGR 4 and its subparameters).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Underline {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// A cell's on/off attributes, as bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Attrs(u8);

impl Attrs {
    pub const BOLD: Self = Self(1);
    pub const FAINT: Self = Self(1 << 1);
    pub const ITALIC: Self = Self(1 << 2);
    pub const BLINK: Self = Self(1 << 3);
    pub const INVERSE: Self = Self(1 << 4);
    pub const INVISIBLE: Self = Self(1 << 5);
    pub const STRIKETHROUGH: Self = Self(1 << 6);
    pub const OVERLINE: Self = Self(1 << 7);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn set(&mut self, other: Self, on: bool) {
        if on {
            self.0 |= other.0;
        } else {
            self.0 &= !other.0;
        }
    }

    pub const fn bits(self) -> u8 {
        self.0
    }
}

impl std::ops::BitOr for Attrs {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// How a cell looks, apart from its text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    /// SGR 58; [`Color::Default`] draws underlines in the text's color.
    pub underline_color: Color,
    pub attrs: Attrs,
    pub underline: Underline,
}

/// One cell of a [`StyledRow`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyledCell {
    /// Where the cell's grapheme cluster is in [`StyledRow::text`]: empty
    /// for a blank cell and for the trailing half of a wide character.
    pub text: Range<u32>,
    /// Display width: 1 for a normal cell, 2 for the leading half of a wide
    /// character, 0 for its trailing half.
    pub width: u8,
    pub style: Style,
}

/// One row of a [`StyledScreen`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyledRow {
    /// Every cell's text, one after the other; cells point into it.
    pub text: String,
    pub cells: Vec<StyledCell>,
    /// The row soft-wraps into the next one.
    pub wrapped: bool,
}

impl StyledRow {
    /// Cell `col`'s grapheme cluster: empty when it's blank.
    pub fn cell_text(&self, col: usize) -> &str {
        self.cells.get(col).map_or("", |c| {
            &self.text[c.text.start as usize..c.text.end as usize]
        })
    }

    /// Empties the row, keeping its buffers.
    pub(crate) fn clear(&mut self) {
        self.text.clear();
        self.cells.clear();
        self.wrapped = false;
    }

    /// Appends a cell whose text is `chars`.
    pub(crate) fn push(&mut self, chars: impl IntoIterator<Item = char>, width: u8, style: Style) {
        let start = self.text.len() as u32;
        self.text.extend(chars);
        let end = self.text.len() as u32;
        self.cells.push(StyledCell {
            text: start..end,
            width,
            style,
        });
    }
}

/// The cursor's shape (DECSCUSR).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Bar,
}

/// Where and how the cursor shows in a [`StyledScreen`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CursorView {
    /// The cursor's cell in the screen's rows. On the trailing half of a
    /// wide character, its leading half.
    pub col: u16,
    pub row: u16,
    /// The program shows the cursor (mode 25) and it is in the rows shown:
    /// a view scrolled back past it has none.
    pub visible: bool,
    pub shape: CursorShape,
    /// The program asked for a blinking cursor.
    pub blinking: bool,
}

/// The rows a person sees, with styles: the screen, or rows of scrollback
/// above it when scrolled back. Filled by
/// [`Terminal::styled_screen`](crate::Terminal::styled_screen), which
/// reuses its buffers, so keep one per pane.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyledScreen {
    pub size: Size,
    /// Rows, top to bottom: `size.rows` of them.
    pub rows: Vec<StyledRow>,
    pub cursor: CursorView,
    /// Lines the view is scrolled back from the screen: 0 shows the screen.
    pub scroll: usize,
    /// Reverse video (DECSCNM, mode 5): the default foreground and
    /// background swap.
    pub reverse_video: bool,
}

impl StyledScreen {
    /// Makes room for `size`, keeping row buffers, and empties every row.
    pub(crate) fn reset(&mut self, size: Size) {
        self.size = size;
        self.rows
            .resize_with(usize::from(size.rows), StyledRow::default);
        for row in &mut self.rows {
            row.clear();
        }
    }
}
