//! The colors a pane is drawn in.
//!
//! Only what the renderer needs: a [`Theme`] value and the two built-in
//! themes from the design system's `term-*` and `ansi-*` tokens. The theme
//! file format and the starter set are #40.

use baud_vt::{Color, Rgb};

/// A terminal theme: default colors, the cursor, the selection and the 16
/// ANSI colors. Palette entries 16-255 are the standard color cube and gray
/// ramp, the same in every theme.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    pub foreground: Rgb,
    pub background: Rgb,
    /// The block cursor, and the bar and underline cursors.
    pub cursor: Rgb,
    /// Text under a block cursor; `None` uses the background.
    pub cursor_text: Option<Rgb>,
    pub selection_background: Rgb,
    /// Selected text; `None` keeps each cell's own color.
    pub selection_foreground: Option<Rgb>,
    /// ANSI colors 0-15: black, red, green, yellow, blue, magenta, cyan,
    /// white, then their bright versions.
    pub ansi: [Rgb; 16],
    /// Bold text in colors 0-7 uses colors 8-15, as xterm does.
    pub bold_is_bright: bool,
}

const fn hex(v: u32) -> Rgb {
    Rgb::new((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

impl Theme {
    /// Baud Night, the default theme (the design system's Dark values).
    pub fn baud_night() -> Self {
        Self {
            foreground: hex(0xd6dde0),
            background: hex(0x0e1113),
            cursor: hex(0x2ec4b0),
            cursor_text: None,
            selection_background: hex(0x1f3d39),
            selection_foreground: None,
            ansi: [
                hex(0x1a1f22),
                hex(0xe5676a),
                hex(0x7cc48a),
                hex(0xe2b65c),
                hex(0x6aa7e6),
                hex(0xc58fde),
                hex(0x4fd0bf),
                hex(0xc9d1d4),
                hex(0x7d878c),
                hex(0xf28b8d),
                hex(0x9bdaa7),
                hex(0xf0cd80),
                hex(0x8fc0f2),
                hex(0xd9aeee),
                hex(0x7fe3d6),
                hex(0xf2f5f6),
            ],
            bold_is_bright: false,
        }
    }

    /// Baud Day (the design system's Light values).
    pub fn baud_day() -> Self {
        Self {
            foreground: hex(0x1d2326),
            background: hex(0xfbfcfc),
            cursor: hex(0x0b7566),
            cursor_text: None,
            selection_background: hex(0xcdeee8),
            selection_foreground: None,
            ansi: [
                hex(0x1d2326),
                hex(0xc23b3f),
                hex(0x2e7d43),
                hex(0x8f6400),
                hex(0x2463b0),
                hex(0x8a3fae),
                hex(0x0b7566),
                hex(0xc4cbce),
                hex(0x6b757a),
                hex(0xa8282d),
                hex(0x24673a),
                hex(0x6f4e00),
                hex(0x1d4f8f),
                hex(0x6f2d8f),
                hex(0x0a5f53),
                hex(0xe7ebec),
            ],
            bold_is_bright: false,
        }
    }

    /// Palette entry `i`: the theme's ANSI colors, then the 6x6x6 color
    /// cube (16-231) and the 24-step gray ramp (232-255).
    pub fn palette(&self, i: u8) -> Rgb {
        match i {
            0..=15 => self.ansi[usize::from(i)],
            16..=231 => {
                let i = i - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                Rgb::new(level(i / 36), level(i / 6 % 6), level(i % 6))
            }
            _ => {
                let v = 8 + (i - 232) * 10;
                Rgb::new(v, v, v)
            }
        }
    }

    /// A cell's color, `default` standing in for [`Color::Default`].
    pub fn resolve(&self, color: Color, default: Rgb) -> Rgb {
        match color {
            Color::Default => default,
            Color::Indexed(i) => self.palette(i),
            Color::Rgb(c) => c,
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::baud_night()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_has_the_cube_and_ramp() {
        let t = Theme::baud_night();
        assert_eq!(t.palette(1), hex(0xe5676a));
        assert_eq!(t.palette(16), Rgb::new(0, 0, 0));
        assert_eq!(t.palette(196), Rgb::new(255, 0, 0));
        assert_eq!(t.palette(231), Rgb::new(255, 255, 255));
        assert_eq!(t.palette(232), Rgb::new(8, 8, 8));
        assert_eq!(t.palette(255), Rgb::new(238, 238, 238));
    }

    #[test]
    fn resolve_uses_the_default_for_default() {
        let t = Theme::baud_day();
        assert_eq!(t.resolve(Color::Default, t.foreground), t.foreground);
        assert_eq!(t.resolve(Color::Indexed(4), t.foreground), hex(0x2463b0));
        let c = Rgb::new(1, 2, 3);
        assert_eq!(t.resolve(Color::Rgb(c), t.foreground), c);
    }
}
