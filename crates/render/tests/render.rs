//! The renderer end to end: terminal output in, pixels read back from the
//! GPU out. Runs on any adapter wgpu finds, software ones included (Mesa's
//! lavapipe in CI). Without one the tests are skipped, unless
//! `BAUD_REQUIRE_GPU` is set, as CI sets it on Linux.

use std::sync::OnceLock;

use baud_render::headless::{FORMAT, Headless, Image};
use baud_render::{CellPoint, FontConfig, Renderer, Selection, Theme, View};
use baud_vt::{Config, DefaultTerminal, Rgb, Size, StyledScreen, Terminal};

/// The one GPU device every test draws with. It is never destroyed: the
/// Vulkan loader looks devices up in a list that destroying a device changes
/// under a different lock, so a test that ended while another was making its
/// device or a buffer crashed the process (seen with loader 1.4.341).
fn gpu() -> Option<&'static Headless> {
    static GPU: OnceLock<Option<Headless>> = OnceLock::new();
    GPU.get_or_init(|| match Headless::new() {
        Ok(g) => Some(g),
        Err(e) if std::env::var_os("BAUD_REQUIRE_GPU").is_some() => panic!("{e}"),
        Err(e) => {
            eprintln!("skipped: {e}");
            None
        }
    })
    .as_ref()
}

fn fonts() -> FontConfig {
    FontConfig {
        size: 24.0,
        scale: 1.0,
        ..FontConfig::default()
    }
}

fn screen(cols: u16, rows: u16, output: &[u8]) -> StyledScreen {
    let mut t = DefaultTerminal::new(Config {
        size: Size::new(cols, rows),
        scrollback_lines: 100,
    });
    t.feed(output);
    let mut s = StyledScreen::default();
    t.styled_screen(0, &mut s);
    s
}

struct Frame {
    image: Image,
    cell: (u32, u32),
    origin: (u32, u32),
}

impl Frame {
    /// Every pixel of cell (`col`, `row`).
    fn cell_pixels(&self, col: u16, row: u16) -> Vec<[u8; 3]> {
        let (cw, ch) = self.cell;
        let (x0, y0) = (
            self.origin.0 + u32::from(col) * cw,
            self.origin.1 + u32::from(row) * ch,
        );
        let mut out = Vec::new();
        for y in y0..y0 + ch {
            for x in x0..x0 + cw {
                let [r, g, b, _] = self.image.pixel(x, y);
                out.push([r, g, b]);
            }
        }
        out
    }

    /// Whether every pixel of the cell is `color`.
    fn cell_is(&self, col: u16, row: u16, color: Rgb) -> bool {
        self.cell_pixels(col, row)
            .iter()
            .all(|p| close(*p, color, 2))
    }

    /// Whether the middle half of the cell, left to right, is all `color`.
    /// A glyph's ink may overhang its cell by a pixel or so (macOS's Menlo
    /// does), so a neighbour's edges aren't always clean.
    fn cell_middle_is(&self, col: u16, row: u16, color: Rgb) -> bool {
        let cw = self.cell.0 as usize;
        self.cell_pixels(col, row).chunks(cw).all(|line| {
            line[cw / 4..cw - cw / 4]
                .iter()
                .all(|p| close(*p, color, 2))
        })
    }

    /// How many of the cell's pixels are `color`.
    fn count(&self, col: u16, row: u16, color: Rgb) -> usize {
        self.cell_pixels(col, row)
            .iter()
            .filter(|p| close(**p, color, 2))
            .count()
    }
}

fn close(p: [u8; 3], c: Rgb, tolerance: u8) -> bool {
    p[0].abs_diff(c.r) <= tolerance
        && p[1].abs_diff(c.g) <= tolerance
        && p[2].abs_diff(c.b) <= tolerance
}

struct Options {
    format: wgpu::TextureFormat,
    origin: (u32, u32),
    extra: (u32, u32),
    focused: bool,
    selection: Option<Selection>,
    theme: Theme,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            format: FORMAT,
            origin: (0, 0),
            extra: (0, 0),
            focused: true,
            selection: None,
            theme: Theme::baud_night(),
        }
    }
}

fn render(gpu: &Headless, screen: &StyledScreen, o: Options) -> Frame {
    let mut r = Renderer::new(&gpu.device, o.format, fonts(), o.theme.clone()).expect("a font");
    render_with(gpu, &mut r, screen, &o)
}

fn render_with(gpu: &Headless, r: &mut Renderer, screen: &StyledScreen, o: &Options) -> Frame {
    let m = r.metrics();
    let size = (
        o.origin.0 + u32::from(screen.size.cols) * m.width + o.extra.0,
        o.origin.1 + u32::from(screen.size.rows) * m.height + o.extra.1,
    );
    let image = gpu.render(
        r,
        &View {
            screen,
            target_size: size,
            origin: (o.origin.0 as i32, o.origin.1 as i32),
            focused: o.focused,
            cursor_blink_on: true,
            selection: o.selection,
        },
    );
    Frame {
        image,
        cell: (m.width, m.height),
        origin: o.origin,
    }
}

#[test]
fn blank_screen_is_the_background_with_a_block_cursor() {
    let Some(gpu) = gpu() else { return };
    let t = Theme::baud_night();
    let s = screen(4, 2, b"");
    let f = render(gpu, &s, Options::default());
    assert!(f.cell_is(0, 0, t.cursor), "the cursor is a solid block");
    for (c, r) in [(1, 0), (3, 0), (0, 1), (3, 1)] {
        assert!(f.cell_is(c, r, t.background), "cell {c},{r}");
    }
}

#[test]
fn text_is_drawn_in_its_colors() {
    let Some(gpu) = gpu() else { return };
    let t = Theme::baud_night();
    // Red M, blank, green M on blue, inverse M; cursor parked elsewhere.
    let s = screen(
        6,
        2,
        b"\x1b[31mM\x1b[0m \x1b[32;44mM\x1b[0m\x1b[7mM\x1b[0m\x1b[2;6H",
    );
    let f = render(gpu, &s, Options::default());
    assert!(f.count(0, 0, t.ansi[1]) > 5, "red text");
    assert!(f.cell_middle_is(1, 0, t.background), "a blank cell");
    assert!(f.count(2, 0, t.ansi[2]) > 5, "green text");
    assert!(f.count(2, 0, t.ansi[4]) > 20, "on blue");
    assert_eq!(
        f.count(2, 0, t.background),
        0,
        "the background covers the cell"
    );
    // Inverse: the default background as text on the foreground.
    assert!(f.count(3, 0, t.foreground) > 20);
    assert!(f.count(3, 0, t.background) > 5);
}

#[test]
fn faint_text_is_lighter() {
    let Some(gpu) = gpu() else { return };
    let s = screen(4, 1, b"M\x1b[2mM\x1b[0m\x1b[1;4H");
    let f = render(gpu, &s, Options::default());
    let brightest = |col| {
        f.cell_pixels(col, 0)
            .iter()
            .map(|p| u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]))
            .max()
            .unwrap()
    };
    assert!(brightest(1) < brightest(0));
}

#[test]
fn underline_and_strikethrough_cross_the_cell() {
    let Some(gpu) = gpu() else { return };
    let t = Theme::baud_night();
    let s = screen(
        4,
        1,
        b"\x1b[4;31m \x1b[0m\x1b[9;32m \x1b[0m\x1b[4:3;34m \x1b[0m\x1b[1;4H",
    );
    let f = render(gpu, &s, Options::default());
    let (cw, _) = f.cell;
    // A space: only the line is drawn, a full row of it.
    assert!(f.count(0, 0, t.ansi[1]) >= cw as usize);
    assert!(f.count(1, 0, t.ansi[2]) >= cw as usize);
    // Curly: drawn, but not as a straight full-width line.
    assert!(f.count(2, 0, t.ansi[4]) > 0);
}

#[test]
fn selection_and_unfocused_cursor() {
    let Some(gpu) = gpu() else { return };
    let t = Theme::baud_night();
    let s = screen(5, 2, b"ab");
    let f = render(
        gpu,
        &s,
        Options {
            focused: false,
            selection: Some(Selection {
                start: CellPoint::new(3, 0),
                end: CellPoint::new(0, 1),
                rectangular: false,
            }),
            ..Options::default()
        },
    );
    assert!(f.cell_is(3, 0, t.selection_background));
    assert!(f.cell_is(4, 0, t.selection_background));
    assert!(f.cell_is(0, 1, t.selection_background));
    assert!(f.cell_is(1, 1, t.background));
    // Unfocused, the cursor (at column 2) is a hollow block: its edge is
    // the cursor color, its middle isn't.
    let px = f.cell_pixels(2, 0);
    let (cw, ch) = f.cell;
    assert!(close(px[0], t.cursor, 2));
    let middle = px[(ch / 2 * cw + cw / 2) as usize];
    assert!(close(middle, t.background, 2));
}

#[test]
fn bar_cursor_and_hidden_cursor() {
    let Some(gpu) = gpu() else { return };
    let t = Theme::baud_night();
    let f = render(gpu, &screen(3, 1, b"\x1b[6 q"), Options::default());
    let px = f.cell_pixels(0, 0);
    let (cw, ch) = f.cell;
    assert!(close(px[(ch / 2 * cw) as usize], t.cursor, 2), "left edge");
    assert!(
        close(px[(ch / 2 * cw + cw - 1) as usize], t.background, 2),
        "right edge"
    );
    let f = render(gpu, &screen(3, 1, b"\x1b[?25l"), Options::default());
    assert!(f.cell_is(0, 0, t.background));
}

#[test]
fn origin_offsets_the_grid_and_the_rest_is_background() {
    let Some(gpu) = gpu() else { return };
    let t = Theme::baud_night();
    let s = screen(2, 1, b"");
    let f = render(
        gpu,
        &s,
        Options {
            origin: (7, 5),
            extra: (11, 13),
            ..Options::default()
        },
    );
    assert!(f.cell_is(0, 0, t.cursor));
    assert!(close(
        {
            let [r, g, b, _] = f.image.pixel(6, 5);
            [r, g, b]
        },
        t.background,
        2
    ));
    let (w, h) = (f.image.width, f.image.height);
    let [r, g, b, _] = f.image.pixel(w - 1, h - 1);
    assert!(close([r, g, b], t.background, 2));
}

#[test]
fn srgb_targets_get_the_same_colors() {
    let Some(gpu) = gpu() else { return };
    let t = Theme::baud_day();
    let s = screen(3, 1, b"\x1b[41m \x1b[0m");
    let f = render(
        gpu,
        &s,
        Options {
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            theme: t.clone(),
            ..Options::default()
        },
    );
    assert!(f.cell_is(0, 0, t.ansi[1]));
    assert!(f.cell_is(1, 0, t.cursor));
    assert!(f.cell_is(2, 0, t.background));
}

#[test]
fn reverse_video_swaps_the_defaults() {
    let Some(gpu) = gpu() else { return };
    let t = Theme::baud_night();
    let mut s = screen(2, 1, b"\x1b[?25l");
    s.reverse_video = true;
    let f = render(gpu, &s, Options::default());
    assert!(f.cell_is(0, 0, t.foreground));
}

#[test]
fn a_full_atlas_grows_and_the_frame_still_draws() {
    let Some(gpu) = gpu() else { return };
    let t = Theme::baud_night();
    // Big glyphs, all different: more than a 1024x1024 atlas holds.
    let mut r = Renderer::new(
        &gpu.device,
        FORMAT,
        FontConfig {
            size: 160.0,
            ..fonts()
        },
        t.clone(),
    )
    .expect("a font");
    let text: String = (0x21u8..0x7f).map(char::from).collect();
    let mut out = Vec::new();
    for (i, chunk) in text.as_bytes().chunks(24).enumerate() {
        out.extend_from_slice(if i % 2 == 0 { b"\x1b[0m" } else { b"\x1b[1m" });
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    let s = screen(24, 5, &out);
    assert_eq!(r.atlas_sizes().0, 1024);
    let f = render_with(gpu, &mut r, &s, &Options::default());
    assert!(r.atlas_sizes().0 > 1024, "{:?}", r.atlas_sizes());
    // Every printed cell has ink.
    for (i, _) in text.chars().enumerate() {
        let (col, row) = ((i % 24) as u16, (i / 24) as u16);
        assert!(
            f.count(col, row, t.background) < f.cell_pixels(col, row).len(),
            "cell {col},{row} is blank"
        );
    }
}

#[test]
fn grid_size_and_font_changes() {
    let Some(gpu) = gpu() else { return };
    let mut r = Renderer::new(&gpu.device, FORMAT, fonts(), Theme::default()).expect("a font");
    let m = r.metrics();
    assert!(m.width > 3 && m.height > m.width, "{m:?}");
    assert!(m.baseline < m.height && m.underline_top < m.height);
    assert_eq!(
        r.grid_size(m.width * 80 + m.width - 1, m.height * 24),
        Size::new(80, 24)
    );
    assert_eq!(r.grid_size(0, 0), Size::new(1, 1));
    r.set_font(FontConfig {
        scale: 2.0,
        ..fonts()
    })
    .unwrap();
    let big = r.metrics();
    assert!(
        big.width >= 2 * m.width - 1 && big.height >= 2 * m.height - 1,
        "{big:?}"
    );
}
