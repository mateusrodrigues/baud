//! Sizes of attach snapshots (issue #33): the VT bytes [`Terminal::replay`]
//! writes, for the screen alone and with 1,000 lines of scrollback (what an
//! attach carried by default until #154), on every enabled backend.
//!
//! cargo run --release -p baud-vt [--features ghostty] --example snapshot_size
//! cargo run --release -p baud-vt [--features ghostty] --example snapshot_size -- \
//!     --replay vim.bin 120x40 [--replay FILE COLSxROWS ...]
//!
//! `--replay` feeds a recording of a real program's PTY output (from
//! `script`, or any capture at a known size) instead of the built-in
//! workloads. Compressed sizes are zstd at level 3, for comparison: the
//! data plane doesn't compress snapshots.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use baud_vt::{Config, Size, Terminal};

const SIZES: [Size; 3] = [Size::new(80, 24), Size::new(120, 40), Size::new(240, 67)];
/// Lines of scrollback measured with the screen: `block.subscribe`'s
/// default `scrollback` until #154 (now 0), and the most one
/// `block.scrollback` call reads.
const ATTACH_LINES: usize = 1_000;
/// Lines the workloads print above the screen, so there are
/// [`ATTACH_LINES`] to carry.
const HISTORY: usize = 1_500;

/// One terminal's replays: the screen alone and with [`ATTACH_LINES`].
struct Sizes {
    screen: usize,
    screen_zstd: usize,
    attach: usize,
    attach_zstd: usize,
    /// Scrollback lines the attach replay carries.
    lines: usize,
    /// Time to write the attach replay.
    time: Duration,
}

fn zstd_len(b: &[u8]) -> usize {
    zstd::bulk::compress(b, 3).unwrap().len()
}

/// Feeds `input` in PTY-sized reads, then replays the terminal.
fn measure<T: Terminal>(size: Size, input: &[u8]) -> Sizes {
    let mut t = T::new(Config {
        size,
        scrollback_lines: 10_000,
    });
    for chunk in input.chunks(4096) {
        t.feed(chunk);
    }
    let screen = t.replay(0).bytes;
    let start = Instant::now();
    let attach = t.replay(ATTACH_LINES);
    let time = start.elapsed();
    Sizes {
        screen: screen.len(),
        screen_zstd: zstd_len(&screen),
        attach: attach.bytes.len(),
        attach_zstd: zstd_len(&attach.bytes),
        lines: attach.scrollback_lines,
        time,
    }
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
    } else {
        format!("{:.1} KB", n as f64 / 1024.0)
    }
}

fn header(first: &str) {
    println!("| {first} | size | screen | zstd | with scrollback | zstd | lines | replay time |");
    println!("|---|---|---|---|---|---|---|---|");
}

fn row(name: &str, size: Size, s: &Sizes) {
    println!(
        "| {name} | {}x{} | {} | {} | {} | {} | {} | {:.2} ms |",
        size.cols,
        size.rows,
        kb(s.screen),
        kb(s.screen_zstd),
        kb(s.attach),
        kb(s.attach_zstd),
        s.lines,
        s.time.as_secs_f64() * 1e3,
    );
}

/// Every table, for one backend.
fn report<T: Terminal>(backend: &str, replays: &[(String, Size, Vec<u8>)]) {
    println!("\n## {backend}\n");
    if !replays.is_empty() {
        header("recording");
        for (name, size, input) in replays {
            row(name, *size, &measure::<T>(*size, input));
        }
        return;
    }
    println!(
        "{HISTORY} lines printed above the screen; the attach replay carries up to {ATTACH_LINES}.\n"
    );
    header("workload");
    for w in WORKLOADS {
        for size in SIZES {
            row(w.name, size, &measure::<T>(size, &(w.input)(size, HISTORY)));
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `--replay FILE COLSxROWS`, repeated; anything else is an error.
    let replays: Vec<(String, Size, Vec<u8>)> = args
        .chunks(3)
        .map(|a| {
            let [flag, path, size] = a else {
                panic!("expected `--replay FILE COLSxROWS`, got {a:?}");
            };
            assert_eq!(flag, "--replay", "unexpected argument {flag:?}");
            let (c, r) = size.split_once('x').expect("size is COLSxROWS");
            let size = Size::new(c.parse().unwrap(), r.parse().unwrap());
            let input = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
            let name = std::path::Path::new(path).file_name().unwrap();
            (name.to_string_lossy().into_owned(), size, input)
        })
        .collect();

    if replays.is_empty() {
        println!("Workloads:\n");
        for w in WORKLOADS {
            println!("- `{}`: {}", w.name, w.what);
        }
    }
    #[cfg(feature = "ghostty")]
    report::<baud_vt::GhosttyTerminal>("libghostty-vt", &replays);
    #[cfg(feature = "alacritty")]
    report::<baud_vt::AlacrittyTerminal>("alacritty", &replays);
}
