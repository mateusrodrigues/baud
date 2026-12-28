//! Renders terminal output to a PNG, offscreen.
//!
//! ```sh
//! # A built-in sample: colors, styles, ligatures, wide characters, emoji.
//! cargo run -p baud-render --example render_png -- out.png
//! # Any program's output, from a file of the bytes it wrote:
//! script -q -c 'ls --color=always' /dev/null > ls.out
//! cargo run -p baud-render --example render_png -- out.png --input ls.out
//! ```
//!
//! Options: `--cols N --rows N` (80x24), `--font FAMILY` (repeatable),
//! `--size PX` (13), `--scale N` (2), `--day` (Baud Day), `--unfocused`,
//! `--no-ligatures`, `--scroll N`.

use baud_render::headless::{FORMAT, Headless};
use baud_render::{CellPoint, FontConfig, Renderer, Selection, Theme, View};
use baud_vt::{Config, DefaultTerminal, Size, StyledScreen, Terminal};

const SAMPLE: &str = "\
\x1b[1mBaud\x1b[0m renders \x1b[3mitalic\x1b[0m, \x1b[1;3mbold italic\x1b[0m, \x1b[2mfaint\x1b[0m and \x1b[7m inverse \x1b[0m text.\r\n\
\x1b[4msingle\x1b[0m \x1b[4:2mdouble\x1b[0m \x1b[4:3;58;5;9mcurly\x1b[0m \x1b[4:4mdotted\x1b[0m \x1b[4:5mdashed\x1b[0m \x1b[9mstruck\x1b[0m \x1b[53moverline\x1b[0m\r\n\
\x1b[30m 0 \x1b[31m 1 \x1b[32m 2 \x1b[33m 3 \x1b[34m 4 \x1b[35m 5 \x1b[36m 6 \x1b[37m 7 \x1b[0m\
\x1b[90m 8 \x1b[91m 9 \x1b[92m10 \x1b[93m11 \x1b[94m12 \x1b[95m13 \x1b[96m14 \x1b[97m15 \x1b[0m\r\n\
\x1b[40m   \x1b[41m   \x1b[42m   \x1b[43m   \x1b[44m   \x1b[45m   \x1b[46m   \x1b[47m   \x1b[0m\
\x1b[100m   \x1b[101m   \x1b[102m   \x1b[103m   \x1b[104m   \x1b[105m   \x1b[106m   \x1b[107m   \x1b[0m\r\n\
Ligatures: -> => != === <= >= :: |> <!-- --> www\r\n\
Wide: \u{4e2d}\u{6587}\u{65e5}\u{672c}\u{8a9e} \u{d55c}\u{ad6d}\u{c5b4}  Emoji: \u{1f600} \u{1f680} \u{2764}\u{fe0f} \u{1f44d}\u{1f3fd}\r\n\
Accents: e\u{301} n\u{303} \u{e7} \u{f8}  Greek: \u{3b1}\u{3b2}\u{3b3}  Cyrillic: \u{436}\u{437}\u{438}\r\n\
\u{250c}\u{2500}\u{2500}\u{2500}\u{2510} \u{2588}\u{2593}\u{2592}\u{2591} \u{2580}\u{2584}\r\n\
\u{2502}box\u{2502} \x1b[38;2;255;128;0mtruecolor\x1b[0m \x1b[38;5;199m256-color\x1b[0m\r\n\
\u{2514}\u{2500}\u{2500}\u{2500}\u{2518}\r\n\
\x1b[32mmateus@devbox\x1b[0m:\x1b[34m~/baud\x1b[0m$ cargo test --workspace";

fn main() {
    let mut args = std::env::args().skip(1);
    let mut out = None;
    let mut input = None;
    let (mut cols, mut rows) = (80u16, 24u16);
    let mut fonts = FontConfig {
        scale: 2.0,
        ..FontConfig::default()
    };
    let mut theme = Theme::baud_night();
    let mut focused = true;
    let mut scroll = 0;
    while let Some(a) = args.next() {
        let mut value = || args.next().expect("a value after the option");
        match a.as_str() {
            "--input" => input = Some(value()),
            "--cols" => cols = value().parse().expect("--cols"),
            "--rows" => rows = value().parse().expect("--rows"),
            "--font" => fonts.families.push(value()),
            "--size" => fonts.size = value().parse().expect("--size"),
            "--scale" => fonts.scale = value().parse().expect("--scale"),
            "--scroll" => scroll = value().parse().expect("--scroll"),
            "--day" => theme = Theme::baud_day(),
            "--unfocused" => focused = false,
            "--no-ligatures" => fonts.ligatures = false,
            _ if out.is_none() => out = Some(a),
            _ => panic!("unknown argument {a}"),
        }
    }
    let out = out.unwrap_or_else(|| "baud.png".into());
    let bytes = match input {
        Some(path) => std::fs::read(path).expect("reading the input"),
        None => SAMPLE.as_bytes().to_vec(),
    };

    let mut term = DefaultTerminal::new(Config {
        size: Size::new(cols, rows),
        scrollback_lines: 10_000,
    });
    term.feed(&bytes);
    let mut screen = StyledScreen::default();
    term.styled_screen(scroll, &mut screen);

    let gpu = Headless::new().expect("a GPU adapter");
    eprintln!(
        "adapter: {} ({:?})",
        gpu.adapter_info.name, gpu.adapter_info.backend
    );
    let mut renderer = Renderer::new(&gpu.device, FORMAT, fonts, theme).expect("fonts");
    let m = renderer.metrics();
    eprintln!(
        "font: {}, cell {}x{} px",
        renderer.fonts().family(),
        m.width,
        m.height
    );
    let pad = (8.0 * renderer.fonts().config().scale) as u32;
    let size = (
        u32::from(cols) * m.width + 2 * pad,
        u32::from(rows) * m.height + 2 * pad,
    );
    let selection = input_is_sample(&bytes).then_some(Selection {
        start: CellPoint::new(41, 4),
        end: CellPoint::new(55, 4),
        rectangular: false,
    });
    let start = std::time::Instant::now();
    let image = gpu.render(
        &mut renderer,
        &View {
            screen: &screen,
            target_size: size,
            origin: (pad as i32, pad as i32),
            focused,
            cursor_blink_on: true,
            selection,
        },
    );
    eprintln!("first frame: {:?}", start.elapsed());
    let start = std::time::Instant::now();
    let frames = 20;
    for _ in 0..frames {
        renderer.prepare(
            &gpu.device,
            &gpu.queue,
            &View {
                screen: &screen,
                target_size: size,
                origin: (pad as i32, pad as i32),
                focused,
                cursor_blink_on: true,
                selection,
            },
        );
    }
    eprintln!("prepare, cached: {:?} a frame", start.elapsed() / frames);

    let file = std::fs::File::create(&out).expect("creating the PNG");
    let mut png = png::Encoder::new(std::io::BufWriter::new(file), image.width, image.height);
    png.set_color(png::ColorType::Rgba);
    png.set_depth(png::BitDepth::Eight);
    png.write_header()
        .and_then(|mut w| w.write_image_data(&image.pixels))
        .expect("writing the PNG");
    eprintln!("wrote {out} ({}x{})", image.width, image.height);
}

fn input_is_sample(bytes: &[u8]) -> bool {
    bytes == SAMPLE.as_bytes()
}
