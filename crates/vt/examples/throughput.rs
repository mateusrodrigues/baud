//! Rough parse throughput per backend.
//!
//! cargo run --release -p baud-vt --example throughput [--features ghostty]

use std::time::Instant;

use baud_vt::{Config, Size, Terminal};

/// About 1 MiB of typical output: plain text, SGR colours, cursor moves,
/// wide characters and the odd OSC.
fn workload() -> Vec<u8> {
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

fn run<T: Terminal>(name: &str, data: &[u8]) {
    let mut t = T::new(Config {
        size: Size::new(120, 40),
        scrollback_lines: 10_000,
    });
    let counter = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let c = counter.clone();
    t.set_osc_handler(Box::new(move |_| c.set(c.get() + 1)));
    let rounds = 20;
    let start = Instant::now();
    for _ in 0..rounds {
        for chunk in data.chunks(4096) {
            t.feed(chunk);
        }
    }
    let secs = start.elapsed().as_secs_f64();
    let oscs = counter.get();
    let mib = (data.len() * rounds) as f64 / (1 << 20) as f64;
    let snap_start = Instant::now();
    let snap = t.snapshot();
    println!(
        "{name:10} {:7.1} MiB/s  ({mib:.0} MiB in {secs:.2}s, {oscs} OSCs, snapshot {}x{} in {:?})",
        mib / secs,
        snap.size.cols,
        snap.size.rows,
        snap_start.elapsed()
    );
}

/// The OSC tap alone, to show its share of the cost.
fn run_tap(data: &[u8]) {
    let mut tap = baud_vt::OscTap::default();
    let mut oscs = 0usize;
    let rounds = 20;
    let start = Instant::now();
    for _ in 0..rounds {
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
    let mib = (data.len() * rounds) as f64 / (1 << 20) as f64;
    println!("{:10} {:7.1} MiB/s  ({oscs} OSCs)", "tap only", mib / secs);
}

fn main() {
    let data = workload();
    run_tap(&data);
    #[cfg(feature = "alacritty")]
    run::<baud_vt::AlacrittyTerminal>("alacritty", &data);
    #[cfg(feature = "ghostty")]
    run::<baud_vt::GhosttyTerminal>("ghostty", &data);
    let _ = &data;
}
