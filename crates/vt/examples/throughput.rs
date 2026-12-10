//! Rough parse throughput per backend, workload and scrollback size.
//!
//! cargo run --release -p baud-vt --example throughput [--features ghostty]
//!
//! Numbers from a Debug build (cargo's or Zig's) say little about release
//! ones, so the first lines print the optimize modes the binary was built
//! with.

use std::time::Instant;

use baud_vt::{Config, Size, Terminal};

/// Scrollback sizes, in lines, each backend runs every workload at.
const SCROLLBACKS: [usize; 3] = [100, 10_000, 100_000];

/// Times each workload is fed.
const ROUNDS: usize = 20;

/// About 1 MiB of typical output: plain text, SGR colours, cursor moves,
/// wide characters and the odd OSC.
fn mixed() -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0u32;
    while out.len() < 1 << 20 {
        out.extend_from_slice(
            format!(
                "\x1b[3{}mline {i:6}\x1b[0m src/main.rs:{}: warning: unused variable `x` 漢字 ✓\r\n",
                i % 8,
                i % 997
            )
            .as_bytes(),
        );
        if i.is_multiple_of(50) {
            out.extend_from_slice(b"\x1b[H\x1b[2J\x1b]7501;state=working\x1b\\");
        }
        i += 1;
    }
    out
}

/// About 1 MiB of `yes`: plain short lines, each of which scrolls the screen
/// once it is full, so every line lands in the scrollback.
fn yes() -> Vec<u8> {
    b"y\r\n".repeat((1 << 20) / 3)
}

/// The cargo profile and, with the ghostty backend, libghostty-vt's Zig mode.
fn print_build() {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!("cargo profile: {profile}");
    #[cfg(feature = "ghostty")]
    {
        // libghostty-vt-sys's build script takes LIBGHOSTTY_VT_SYS_OPTIMIZE
        // when it is set. Otherwise it picks Debug when the profile has
        // debuginfo (cargo's DEBUG, not debug-assertions, which this example
        // can't see), ReleaseSmall at opt-level s or z, else ReleaseFast. So
        // without the variable the mode is only a guess: a release build with
        // debuginfo, as for profiling, gets Debug. Cargo rebuilds this
        // example when the variable changes.
        let zig = match option_env!("LIBGHOSTTY_VT_SYS_OPTIMIZE") {
            Some(mode) => format!("{mode} (LIBGHOSTTY_VT_SYS_OPTIMIZE)"),
            None if cfg!(debug_assertions) => "Debug (guess from the profile, set LIBGHOSTTY_VT_SYS_OPTIMIZE to be sure)".into(),
            None => "ReleaseFast (guess; Debug if the profile has debuginfo, set LIBGHOSTTY_VT_SYS_OPTIMIZE to be sure)".into(),
        };
        println!("libghostty-vt zig mode: {zig}");
    }
    println!();
}

fn mib(bytes: usize, secs: f64) -> f64 {
    bytes as f64 / (1 << 20) as f64 / secs
}

fn lines(data: &[u8]) -> usize {
    data.iter().filter(|&&b| b == b'\n').count()
}

fn run<T: Terminal>(backend: &str, workload: &str, data: &[u8], scrollback: usize) {
    let mut t = T::new(Config {
        size: Size::new(120, 40),
        scrollback_lines: scrollback,
    });
    let counter = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let c = counter.clone();
    t.set_osc_handler(Box::new(move |_| c.set(c.get() + 1)));
    let start = Instant::now();
    for _ in 0..ROUNDS {
        for chunk in data.chunks(4096) {
            t.feed(chunk);
        }
    }
    let secs = start.elapsed().as_secs_f64();
    let snap_start = Instant::now();
    let snap = t.snapshot();
    let snap_time = snap_start.elapsed();
    println!(
        "{backend:9} {workload:5} {scrollback:>7} {:8.1} {:9.2} {:8.2} {:>8} {:>5} {:>10.0?}",
        mib(data.len() * ROUNDS, secs),
        (lines(data) * ROUNDS) as f64 / secs / 1e6,
        secs,
        t.scrollback_len(),
        counter.get(),
        snap_time,
    );
    // The snapshot is the screen's size; keep it alive past the timing.
    std::hint::black_box(snap);
}

/// The OSC tap alone, to show its share of the cost.
fn run_tap(workload: &str, data: &[u8]) {
    let mut tap = baud_vt::OscTap::default();
    let mut oscs = 0usize;
    let start = Instant::now();
    for _ in 0..ROUNDS {
        for chunk in data.chunks(4096) {
            tap.feed(
                chunk,
                |b| {
                    std::hint::black_box(b);
                },
                |_| oscs += 1,
            );
        }
    }
    let secs = start.elapsed().as_secs_f64();
    println!(
        "{:9} {workload:5} {:>7} {:8.1} {:9.2} {secs:8.2} {:>8} {oscs:>5} {:>10}",
        "tap only",
        "-",
        mib(data.len() * ROUNDS, secs),
        (lines(data) * ROUNDS) as f64 / secs / 1e6,
        "-",
        "-",
    );
}

fn main() {
    print_build();
    let workloads = [("mixed", mixed()), ("yes", yes())];
    println!(
        "each workload is about 1 MiB, fed {ROUNDS} times in 4 KiB reads to a 120x40 terminal\n"
    );
    println!(
        "{:9} {:5} {:>7} {:>8} {:>9} {:>8} {:>8} {:>5} {:>10}",
        "backend", "load", "sb max", "MiB/s", "Mlines/s", "secs", "sb held", "OSCs", "snapshot"
    );
    for (name, data) in &workloads {
        run_tap(name, data);
    }
    for (name, data) in &workloads {
        for scrollback in SCROLLBACKS {
            #[cfg(feature = "alacritty")]
            run::<baud_vt::AlacrittyTerminal>("alacritty", name, data, scrollback);
            #[cfg(feature = "ghostty")]
            run::<baud_vt::GhosttyTerminal>("ghostty", name, data, scrollback);
            let _ = (name, data, scrollback);
        }
    }
}
