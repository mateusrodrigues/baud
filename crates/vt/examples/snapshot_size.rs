//! Sizes of libghostty-vt's own snapshots (issue #33): how much of one is
//! needed to draw the screen, and how much is history and image pixels.
//!
//! cargo run --release -p baud-vt --features ghostty --example snapshot_size
//! cargo run --release -p baud-vt --features ghostty --example snapshot_size -- \
//!     --replay vim.bin 120x40 [--replay FILE COLSxROWS ...]
//!
//! `--replay` feeds a recording of a real program's PTY output (from
//! `script`, or any capture at a known size) instead of the built-in
//! workloads. A snapshot is split by its records: everything up to READY
//! (the screens, styles, hyperlinks, modes, cursor, image metadata and
//! unfinished input) is what a client needs to draw the terminal; image
//! pixels and older scrollback follow it. Compressed sizes are zstd level 3.

use std::fmt::Write as _;
use std::io::Write as _;
use std::time::{Duration, Instant};

use baud_vt::{Config, GhosttyTerminal, Size, Terminal};

const SIZES: [Size; 3] = [Size::new(80, 24), Size::new(120, 40), Size::new(240, 67)];
const SCROLLBACK: usize = 10_000;
/// Scrollback lengths the page-boundary sweep tries.
const SWEEP_MAX: usize = 1_500;
const SWEEP_STEP: usize = 5;

// Record tags of snapshot format 1 (ghostty src/terminal/snapshot/record.zig).
const TAG_PAGE: u16 = 3;
const TAG_HISTORY: u16 = 4;
const TAG_READY: u16 = 5;
const TAG_KITTY_PAYLOAD: u16 = 9;

/// One snapshot, split by what its records carry.
#[derive(Default)]
struct Parts {
    total: usize,
    /// Bytes through the READY record: enough to draw the terminal.
    prefix: usize,
    /// Rows in the pages before READY. libghostty-vt sends whole pages, so
    /// this can be more than the screen's rows.
    prefix_rows: usize,
    /// Image pixels (KITTY_IMAGE_PAYLOAD records), wherever they are.
    pixels: usize,
    /// Pixels of the images on screen, which come right after READY (before
    /// the first HISTORY record).
    screen_pixels: usize,
    /// Everything after READY that isn't pixels: history pages, their image
    /// placements, FINISH.
    history: usize,
    history_rows: usize,
    prefix_zstd: usize,
    total_zstd: usize,
    encode: Duration,
}

fn split(snap: &[u8]) -> Parts {
    assert_eq!(&snap[..8], b"GHOSTSNP", "not a libghostty-vt snapshot");
    let u16_at = |i: usize| u16::from_le_bytes([snap[i], snap[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes(snap[i..i + 4].try_into().unwrap()) as usize;
    let mut p = Parts {
        total: snap.len(),
        ..Parts::default()
    };
    let mut pos = 10; // magic and version
    let mut ready = false;
    let mut in_history = false;
    while pos < snap.len() {
        let (tag, len) = (u16_at(pos), u32_at(pos + 2));
        let payload = pos + 10;
        let size = 10 + len;
        match tag {
            TAG_PAGE if !ready => p.prefix_rows += usize::from(u16_at(payload + 2)),
            TAG_PAGE => p.history_rows += usize::from(u16_at(payload + 2)),
            TAG_HISTORY => in_history = true,
            TAG_KITTY_PAYLOAD => {
                p.pixels += size;
                if !in_history {
                    p.screen_pixels += size;
                }
            }
            _ => {}
        }
        if ready && tag != TAG_KITTY_PAYLOAD {
            p.history += size;
        }
        pos += size;
        if tag == TAG_READY {
            ready = true;
            p.prefix = pos;
        }
    }
    assert_eq!(pos, snap.len(), "truncated snapshot");
    p.prefix_zstd = zstd::bulk::compress(&snap[..p.prefix], 3).unwrap().len();
    p.total_zstd = zstd::bulk::compress(snap, 3).unwrap().len();
    p
}

/// Feeds `input` in PTY-sized reads, then encodes and splits a snapshot.
fn measure(size: Size, input: &[u8]) -> Parts {
    let mut t = GhosttyTerminal::new(Config {
        size,
        scrollback_lines: SCROLLBACK,
    });
    for chunk in input.chunks(4096) {
        t.feed(chunk);
    }
    let mut best = Duration::MAX;
    let mut snap = Vec::new();
    for _ in 0..3 {
        snap.clear();
        let start = Instant::now();
        t.encode_snapshot(&mut snap).expect("encode snapshot");
        best = best.min(start.elapsed());
    }
    let mut p = split(&snap);
    p.encode = best;
    p
}

// ---- Workloads ----

/// A workload: what a program prints, `history` lines of it scrolled above
/// a full screen.
struct Workload {
    name: &'static str,
    what: &'static str,
    input: fn(Size, usize) -> Vec<u8>,
}

const WORKLOADS: &[Workload] = &[
    Workload {
        name: "shell",
        what: "prompts and `ls -l` lines, two styles",
        input: |s, h| lines(s, h, shell_line),
    },
    Workload {
        name: "build",
        what: "compiler warnings, about ten styles",
        input: |s, h| lines(s, h, build_line),
    },
    Workload {
        name: "unicode",
        what: "CJK, emoji (ZWJ, flags, skin tones), combining marks",
        input: |s, h| lines(s, h, unicode_line),
    },
    Workload {
        name: "links",
        what: "`ls --hyperlink`: an OSC 8 link per line",
        input: |s, h| lines(s, h, link_line),
    },
    Workload {
        name: "dashboard",
        what: "alt screen, every cell set, 256-colour fields on banded rows",
        input: |s, h| alt(s, h, dashboard),
    },
    Workload {
        name: "truecolor",
        what: "alt screen, half-block art: a truecolour fg and bg per cell",
        input: |s, h| alt(s, h, half_blocks),
    },
    Workload {
        name: "image",
        what: "Kitty image (RGBA) over half the screen, 10x20 px cells",
        input: image_on_screen,
    },
    Workload {
        name: "images-history",
        what: "five 320x200 Kitty images, scrolled into history",
        input: images_in_history,
    },
];

/// `history + rows` lines of `line`, so the screen is full and `history`
/// lines have scrolled off. The last line has no newline, so it stays.
fn lines(size: Size, history: usize, line: fn(usize, u16) -> String) -> Vec<u8> {
    let n = history + usize::from(size.rows);
    let mut out = String::new();
    for i in 0..n {
        out.push_str(&line(i, size.cols));
        if i + 1 < n {
            out.push_str("\r\n");
        }
    }
    out.into_bytes()
}

/// `history` shell lines on the primary screen, then a full-screen program
/// on the alternate screen.
fn alt(size: Size, history: usize, screen: fn(Size) -> String) -> Vec<u8> {
    let mut out = if history > 0 {
        lines(size, history, shell_line)
    } else {
        Vec::new()
    };
    out.extend_from_slice(b"\x1b[?1049h\x1b[H\x1b[2J");
    out.extend_from_slice(screen(size).as_bytes());
    out
}

fn shell_line(i: usize, _cols: u16) -> String {
    if i.is_multiple_of(12) {
        format!("\x1b[1;32mme@host\x1b[0m:\x1b[1;34m~/src/baud\x1b[0m$ ls -l src/module_{i}")
    } else {
        format!(
            "-rw-r--r-- 1 me me {:>6} Dec  9 10:{:02} file_{i:05}.rs",
            (i * 7919) % 100_000,
            i % 60
        )
    }
}

fn build_line(i: usize, _cols: u16) -> String {
    let (l, c) = (i % 900 + 1, i % 40 + 1);
    match i % 6 {
        0 => format!(
            "\x1b[1m\x1b[92m   Compiling\x1b[0m crate-{i} v0.1.{} (/home/me/src/crate-{i})",
            i % 10
        ),
        1 => format!("\x1b[1m\x1b[33mwarning\x1b[0m\x1b[1m: unused variable: `value_{i}`\x1b[0m"),
        2 => format!("\x1b[1m\x1b[94m  --> \x1b[0msrc/module_{i}.rs:{l}:{c}"),
        3 => "\x1b[1m\x1b[94m    |\x1b[0m".to_string(),
        4 => format!("\x1b[1m\x1b[94m{l:<4}|\x1b[0m     let value_{i} = compute(&input, {i});"),
        _ => format!(
            "\x1b[1m\x1b[94m    |\x1b[0m         \x1b[1m\x1b[33m^^^^^^^^\x1b[0m \x1b[1m\x1b[33mhelp: \
             if this is intentional, prefix it with an underscore: `_value_{i}`\x1b[0m"
        ),
    }
}

fn unicode_line(i: usize, cols: u16) -> String {
    const PARTS: &[&str] = &[
        "日本語のテキスト",
        "漢字かな交じり",
        "한국어 문장",
        "中文字符",
        "👩‍💻",
        "🇧🇷",
        "👍🏽",
        "✓",
        "café",
        "nai\u{308}ve",
        "e\u{301}e\u{300}",
        "Ελληνικά",
        "кириллица",
    ];
    let mut s = format!("{i:5} ");
    let mut width = 6;
    let mut k = i;
    // Roughly two thirds of the row: real lines leave a blank tail.
    while width < usize::from(cols) * 2 / 3 {
        let part = PARTS[k % PARTS.len()];
        s.push_str(part);
        s.push(' ');
        width += part.chars().count() * 2 + 1;
        k += 7;
    }
    s
}

fn link_line(i: usize, _cols: u16) -> String {
    format!(
        "-rw-r--r-- 1 me me {:>6} Dec  9 10:{:02} \
         \x1b]8;;file://host/home/me/src/baud/crates/server/src/file_{i:05}.rs\x1b\\\
         \x1b[1;34mfile_{i:05}.rs\x1b[0m\x1b]8;;\x1b\\",
        (i * 7919) % 100_000,
        i % 60
    )
}

/// An htop/btop-like screen: every row full width on a banded background,
/// eight fields per row, each in its own 256-colour foreground.
fn dashboard(size: Size) -> String {
    let mut s = String::new();
    let cols = usize::from(size.cols);
    let field = cols / 8;
    for r in 0..usize::from(size.rows) {
        let _ = write!(s, "\x1b[{};1H\x1b[48;5;{}m", r + 1, 234 + r % 2);
        for f in 0..8 {
            let color = 16 + (r * 8 + f * 5) % 216;
            let text = format!("{:>w$}", (r * 131 + f * 977) % 100_000, w = field - 1);
            let _ = write!(s, "\x1b[38;5;{color}m{text} ");
        }
        let _ = write!(s, "{:w$}", "", w = cols - field * 8);
        s.push_str("\x1b[0m");
    }
    s
}

/// What chafa or timg draw: '▀' with the upper pixel in the foreground and
/// the lower one in the background, so nearly every cell has its own style.
fn half_blocks(size: Size) -> String {
    let mut s = String::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let px = |x: usize, y: usize, rng: &mut Rng| {
        let n = (rng.next() & 15) as usize;
        (
            (x * 3 + n) % 256,
            (y * 5 + n) % 256,
            ((x + y) * 2 + n) % 256,
        )
    };
    for y in 0..usize::from(size.rows) {
        let _ = write!(s, "\x1b[{};1H", y + 1);
        for x in 0..usize::from(size.cols) {
            let (r1, g1, b1) = px(x, y * 2, &mut rng);
            let (r2, g2, b2) = px(x, y * 2 + 1, &mut rng);
            let _ = write!(s, "\x1b[38;2;{r1};{g1};{b1};48;2;{r2};{g2};{b2}m▀");
        }
    }
    s.push_str("\x1b[0m");
    s
}

/// A shell screen with one image over about half of it, as `kitten icat`
/// would place it. Cells are taken to be 10x20 pixels.
fn image_on_screen(size: Size, history: usize) -> Vec<u8> {
    let rows = usize::from(size.rows);
    let mut out = lines(Size::new(size.cols, (rows / 2) as u16), history, shell_line);
    out.extend_from_slice(b"\r\n");
    let (w, h) = (usize::from(size.cols) * 10 / 2, rows * 20 / 2);
    kitty_image(&mut out, 1, w, h);
    out
}

/// Five images, each followed by a screen of text, so all but the last
/// have scrolled into history.
fn images_in_history(size: Size, history: usize) -> Vec<u8> {
    let mut out = lines(size, history, shell_line);
    for id in 1..=5 {
        out.extend_from_slice(b"\r\n");
        kitty_image(&mut out, id, 320, 200);
        out.extend_from_slice(b"\r\n");
        out.extend(lines(size, 0, shell_line));
    }
    out
}

/// Transmits and displays a `w`x`h` RGBA image in 4 KiB chunks. The pixels
/// are a gradient with noise in the low bits, standing in for a photo.
fn kitty_image(out: &mut Vec<u8>, id: u32, w: usize, h: usize) {
    let mut rng = Rng(u64::from(id) * 0x2545_f491_4f6c_dd1d);
    let mut px = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let n = (rng.next() & 31) as u8;
            px.extend_from_slice(&[
                ((x * 255 / w) as u8).wrapping_add(n),
                ((y * 255 / h) as u8).wrapping_add(n),
                (((x + y) * 127 / (w + h)) as u8).wrapping_add(n),
                255,
            ]);
        }
    }
    let b64 = base64(&px);
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            let _ = write!(out, "\x1b_Gf=32,s={w},v={h},a=T,i={id},q=2,m={more};");
        } else {
            let _ = write!(out, "\x1b_Gm={more};");
        }
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
}

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            s.push(if i <= c.len() {
                A[(n >> shift) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    s
}

/// xorshift64, for repeatable noise.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

// ---- Output ----

fn kb(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.2} MB", n as f64 / (1024.0 * 1024.0))
    }
}

fn header(first: &str) {
    println!(
        "| {first} | size | screen (READY) | zstd | rows before READY | screen pixels | \
         all pixels | history | history rows | total | total zstd | encode |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
}

fn row(name: &str, size: Size, p: &Parts) {
    println!(
        "| {name} | {}x{} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {:.2} ms |",
        size.cols,
        size.rows,
        kb(p.prefix),
        kb(p.prefix_zstd),
        p.prefix_rows,
        kb(p.screen_pixels),
        kb(p.pixels),
        kb(p.history),
        p.history_rows,
        kb(p.total),
        kb(p.total_zstd),
        p.encode.as_secs_f64() * 1e3,
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let replays: Vec<(&str, Size)> = args
        .windows(3)
        .filter(|w| w[0] == "--replay")
        .map(|w| {
            let (c, r) = w[2].split_once('x').expect("size is COLSxROWS");
            (
                w[1].as_str(),
                Size::new(c.parse().unwrap(), r.parse().unwrap()),
            )
        })
        .collect();

    if !replays.is_empty() {
        header("recording");
        for (path, size) in replays {
            let input = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
            let name = std::path::Path::new(path)
                .file_name()
                .unwrap()
                .to_string_lossy();
            row(&name, size, &measure(size, &input));
        }
        return;
    }

    println!("Workloads:\n");
    for w in WORKLOADS {
        println!("- `{}`: {}", w.name, w.what);
    }

    println!("\nScreen only, no scrollback:\n");
    header("workload");
    for w in WORKLOADS {
        for size in SIZES {
            row(w.name, size, &measure(size, &(w.input)(size, 0)));
        }
    }

    let size = Size::new(120, 40);
    println!(
        "\nWith scrollback ({SCROLLBACK} lines kept), {}x{}:\n",
        size.cols, size.rows
    );
    header("workload, lines above the screen");
    for w in WORKLOADS {
        for history in [1_000, 10_000] {
            let name = format!("{}, {history}", w.name);
            row(&name, size, &measure(size, &(w.input)(size, history)));
        }
    }

    // Pages are libghostty-vt's unit, so the part before READY holds the
    // whole pages the screen touches: where the page boundaries fall
    // decides how much scrollback rides along. Sweep the scrollback length
    // and keep the largest.
    println!(
        "\nLargest part before READY over 0 to {SWEEP_MAX} lines of scrollback \
         (step {SWEEP_STEP}):\n"
    );
    header("workload, worst scrollback length");
    for w in WORKLOADS.iter().filter(|w| !w.name.starts_with("image")) {
        for size in SIZES {
            let (history, p) = (0..=SWEEP_MAX)
                .step_by(SWEEP_STEP)
                .map(|h| (h, measure(size, &(w.input)(size, h))))
                .max_by_key(|(_, p)| p.prefix)
                .unwrap();
            row(&format!("{}, {history}", w.name), size, &p);
        }
    }
}
