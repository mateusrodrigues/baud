# baud-vt

Baud's terminal (VT) engine behind a small `Terminal` trait, plus the findings
of the libghostty-vt spike (issue #7).

## Recommendation

**Keep libghostty-vt.** Pin ghostty tag `vt-1.0.2` through the
[`libghostty-rs`](https://github.com/uzaaft/libghostty-rs) bindings at an exact
git revision. Since 1.0, libghostty-vt has a stable C ABI, a callback for
unknown OSC sequences (which is how OSC 7577 arrives), and a native OSC 7501
implementation. It built and passed the same tests as the fallback here, and
parses typical mixed output about 1.5-2x faster, though plain scrolling lines
are slower (see [Performance](#performance)). The costs are a Zig 0.17 toolchain in every build
environment and third-party Rust bindings that still churn. Keep the
`alacritty_terminal` backend as the no-Zig fallback, and drop it once CI and
every packaging target have Zig.

## What's in the crate

- `Terminal` trait: `new`, `feed`, `resize`, `size`, `cursor`, `snapshot`
  (rows of cells: grapheme, width, soft-wrap flag), `scrollback_len` and
  `scrollback` (a range of scrollback lines, oldest first, in the same
  rows), `replay` (the terminal's state as VT bytes that rebuild it in a new
  terminal: the screen, the newest scrollback lines, styles, hyperlinks,
  cursor, modes and the parser's pending bytes; the server's attach
  snapshot), `scrollback_vt` (scrollback lines as VT bytes),
  `set_osc_handler`, `set_pty_writer`. Not `Send`, because
  libghostty-vt isn't thread-safe: keep each terminal on one thread.
  libghostty-vt trims scrollback a whole page at a time (a few hundred lines
  at 80 columns), so it holds from about a page fewer than the configured
  lines to a page more; its backend shows at most the configured number, as
  the fallback does, but can show fewer right after a trim.
- `GhosttyTerminal` (feature `ghostty`, needs Zig) and `AlacrittyTerminal`
  (feature `alacritty`, on by default). `DefaultTerminal` picks ghostty when
  it's enabled.
- `OscTap`: a Rust-side scanner that finds complete OSC sequences in the PTY
  stream. Both backends run it, so the OSC handler sees every OSC (including
  7501, 7577 and 133) with the same semantics on either engine. It follows
  ghostty's parser state table (no false OSCs inside DCS, APC, PM, SOS or CSI;
  8-bit C1 only inside escape sequences, since ground is UTF-8; ESC ends an
  OSC). It splits the stream at each terminator, so when the handler runs the
  engine has processed exactly the bytes up to the end of that OSC. One
  deliberate difference: CAN and SUB abort an OSC without reporting it.
  Bodies over 64 KiB are dropped. It also keeps the bytes of an unfinished
  escape sequence or UTF-8 character (`pending`, up to 64 KiB), which
  `replay` appends last. On its own it scans typical output about 2-3x
  faster than libghostty-vt parses it, and 3-7x faster than
  `alacritty_terminal` (see [Performance](#performance)).
- `examples/snapshot_size.rs`: how big attach snapshots (`replay`) are;
  see [Snapshot sizes](#snapshot-sizes-issue-33).
- Tests (`tests/terminal.rs`) run one suite against every enabled backend:
  OSC 7501 reaching the handler (split across two reads), 7577 and known OSCs,
  ordering against engine replies, text, cursor, resize, wide characters,
  wrapping, DSR replies, scrollback reads (ranges past the end, the
  alternate screen, trimming at the limit), and replays (split at every byte
  of a sample, the alternate screen, a pending wrap; with both backends on,
  each one's replay loads in the other). `src/ghostty.rs` also tests libghostty-vt's
  native hooks directly.

```sh
cargo test -p baud-vt                       # fallback only, no Zig
cargo test -p baud-vt --features ghostty    # both backends, needs Zig 0.17
cargo run --release -p baud-vt --features ghostty --example throughput
```

## Pinned versions

| What | Pin |
|---|---|
| ghostty (libghostty-vt) | tag `vt-1.0.2`, commit `573c4a21e02311ae87844af26b6a7a179f82858e` (2026-11-24) |
| Rust bindings | `libghostty-vt` from `uzaaft/libghostty-rs` at rev `89a9fb1ff115026ec3c0c52953f9fe8ba520b96c` (master, 2026-12-04, unreleased). Its `build.rs` pins the ghostty commit above. |
| Zig | 0.17.x (ghostty's `minimum_zig_version` is 0.17.0; tested with 0.17.1) |
| Rust | 1.96+ (the bindings' `rust-version`) |
| Fallback | `alacritty_terminal =0.26.0` |

The latest crates.io release of the bindings (0.2.2, 2026-09-28) builds a
pre-1.0 ghostty (`a887df42c56f`, 2026-07-11) with Zig 0.15.2. That ghostty
has no unknown-OSC callback: its OSC parser sends any number it doesn't know
to an `invalid` state and drops the sequence. The spike first ran on that
release (it built and passed the same suite through `OscTap`), then moved to
the git pin for the 1.0 ABI and hooks. Move back to a crates.io version once
one targets 1.0.

## Build steps

1. Install Zig 0.17.x and put `zig` on `PATH` (or set `ZIG` to its path).
   The official tarball for Linux x86_64 is about 57 MB.
2. `cargo build -p baud-vt --features ghostty`. The bindings' `build.rs`:
   - clones ghostty at the pinned commit into `OUT_DIR` (partial clone, about
     160 MB on disk),
   - runs `zig build -Demit-lib-vt=true` with `-Dcpu=baseline`, which fetches
     ghostty's Zig packages into Zig's global cache (`~/.cache/zig`),
   - links `libghostty-vt.a` statically (feature `link-dynamic` for the
     shared library).

Network-free and reproducible builds (CI, distro packaging): set
`GHOSTTY_SOURCE_DIR` to a ghostty checkout at the pinned commit and
`GHOSTTY_ZIG_SYSTEM_DIR` to a pre-fetched `zig build --system` package
directory. `LIBGHOSTTY_VT_SYS_OPTIMIZE` overrides the Zig optimize mode
(debug profiles default to `Debug`, release to `ReleaseFast`), and
`LIBGHOSTTY_VT_SYS_CPU` the CPU model.

**Test with `LIBGHOSTTY_VT_SYS_OPTIMIZE=ReleaseSafe`**, as CI does. A
`Debug` libghostty-vt takes about 1.7 ms per line of plain output, whatever
the scrollback size: feeding 131,072 lines of `y` (one 256 KiB PTY buffer)
takes about 3.5 minutes. `ReleaseSafe` does it in about 13 ms and keeps
Zig's safety checks. Under `Debug`, server tests that run `yes` in a pane
take minutes or time out, because stopping a pane waits for the feed in
progress (#136). The first `ReleaseSafe` build of libghostty-vt is slower
(about 4.5 minutes on 4 threads).

Build time on an 8-thread x86_64 Linux machine (cold, including the clone):

| Build | Wall time |
|---|---|
| Debug profile (Zig `Debug`), Zig packages already cached | 44 s |
| Release profile (Zig `ReleaseFast`) | 75 s |
| Each extra target, `zig build` alone (table below) | 40-90 s |

The first build also downloads ghostty's Zig packages. After both pins were
built, Zig's global cache held about 1 GB. `libghostty-vt.a` is 67 MB in a
debug build and 22 MB in release, before the linker drops unused code.

### Cross-compiling

Zig cross-compiles libghostty-vt itself well. Results of `zig build
-Demit-lib-vt=true -Doptimize=ReleaseFast` for each target, on a Linux x86_64
host, vt-1.0.2 with Zig 0.17.1:

| Target | Result | Time |
|---|---|---|
| aarch64-macos | OK (`.a`, `.dylib`) | 72 s |
| x86_64-macos | OK (`.a`, `.dylib`) | 75 s |
| x86_64-windows-gnu | OK (static `.lib`, import `.lib`) | 88 s |
| x86_64-freebsd | OK (`.a`, `.so`) | 71 s |
| aarch64-linux-musl | OK (`.a`, `.so`) | 77 s |
| wasm32-freestanding | OK (`.a`) | 38 s |
| aarch64-ios | needs the Apple SDK | - |
| aarch64-linux-android | needs the Android NDK | - |
| x86_64-windows-msvc | needs MSVC/Windows SDK headers | - |

The last three were tried on the pre-1.0 pin (Zig 0.15.2) and failed
looking for the platform SDK, not in Zig or ghostty code.

What needs more than Zig:

- **iOS** needs the Apple SDK, so build on macOS. **Android** needs the NDK
  (`ANDROID_NDK_HOME`), which the Rust side needs anyway. **Windows MSVC**
  needs the Windows SDK and MSVC headers, so build on Windows (or use the GNU
  ABI).
- **The bindings' `build.rs` maps only some Rust targets to Zig targets**
  (Linux gnu/musl, macOS, Windows, Android, wasm), and only uses that map
  when cross-compiling: a native build lets Zig detect the host. Cross
  builds to `*-freebsd` panic in `build.rs` with "unsupported Rust target";
  adding `x86_64-unknown-freebsd => x86_64-freebsd` and
  `aarch64-unknown-freebsd => aarch64-freebsd` to the map fixes them (tried:
  `cargo build -p baud-vt --features ghostty --target
  x86_64-unknown-freebsd` on Linux then builds). iOS goes through
  ghostty's xcframework instead and needs a macOS host.
- **FreeBSD builds natively** with Zig's official FreeBSD binaries (FreeBSD's
  own `lang/zig` port can lag behind 0.17.x) and git, which the bindings'
  `build.rs` uses to clone ghostty. The `freebsd` CI job builds and tests
  the server and this crate this way on FreeBSD 15.1, x86_64.

## Does libghostty-vt expose a hook for custom OSC?

**Yes, from 1.0.** `GHOSTTY_TERMINAL_OPT_UNKNOWN_SEQUENCE` is a callback for
every complete OSC (and APC) sequence libghostty-vt doesn't implement. It gets
the bytes between `ESC ]` and the terminator, the terminator (BEL or ST, to
reply in kind) and a truncation flag, bounded by
`GHOSTTY_TERMINAL_OPT_UNKNOWN_MAX_BYTES`, which must be set or nothing is
reported. Sequences cancelled by CAN or SUB aren't reported. The bindings
expose it as `effect::OnUnknownSequence`.

For our two sequences:

- **OSC 7577** isn't implemented by libghostty-vt, so it arrives through the
  unknown-sequence callback (test `osc_7577_reaches_unknown_sequence_callback`).
- **OSC 7501** is implemented natively, as the typed `PROGRAM_STATUS` effect
  (`effect::OnProgramStatus`): the state, kind, id, app and progress, with
  `title` and `msg` already base64-decoded, and the `OSC 7501 ; ?` support
  query answered through the pty-write callback. It is never reported as
  unknown, and if the effect isn't registered, reports are dropped (test
  `osc_7501_is_implemented_natively`) and the query goes unanswered. The
  backend leaves the effect off, so the server's own reply, sent from the
  tap, is the only one on either engine (test
  `osc_7501_query_gets_no_reply_without_the_status_effect`).

**Before 1.0 (the crates.io 0.2.2 pin): no.** Only typed callbacks for OSCs
ghostty implements (title, pwd, clipboard and others); unknown numbers are
dropped inside the parser.

**What the crate does today, and the trade-off.** The trait's handler is fed
by `OscTap` on both backends rather than by the native hooks, because:

- the fallback engine has no hook at all (`alacritty_terminal` logs unknown
  OSCs at debug level and drops them), so the tap gives one behaviour to test;
- the handler runs in plain Rust, not inside an `extern "C"` callback, where a
  panic aborts the process.

The native route is better on the ghostty backend once we commit to it: no
second scan, and ghostty's spec-checked OSC 7501 parsing and query reply for
free. That means the trait should grow a typed program-status event, and the
fallback would need its own 7501 parser. Decide that when building the status
feature; it doesn't change the recommendation.

## Is the API stable enough to pin?

The C ABI: yes, from 1.0. Ghostty tagged `vt-1.0.0` on 2026-11-06 and
`vt-1.0.2` on 2026-11-24. Its stability page promises that a program built
against one 1.x release keeps working with every later 1.x release (minor
releases only add functions, types, enum values and trailing fields of sized
structs), and says CI checks it. Before 1.0 the header said the API "is not
yet stable and is definitely going to change", which matches what the plan
assumed.

The snapshot byte format (`ghostty_snapshot_encode` and the decoder) is
versioned separately and may change in any release, and only libghostty-vt
reads it. So attach doesn't use it: the server's snapshots are VT bytes
(`replay`, built on libghostty-vt's VT formatter), which any terminal engine
reads and which don't tie clients to the server's libghostty-vt.

The Rust bindings are the less stable part: third-party, pre-1.0, and they
changed a lot between 0.2.2 and master (one terminal lifetime instead of two,
a trait-based effects API, new module layout). Our trait keeps that churn in
one file.

## Performance

`examples/throughput.rs` feeds two workloads, each about 1 MiB, 20 times in
4 KiB reads to a 120x40 terminal, at 100, 10,000 and 100,000 lines of
scrollback, on each enabled backend:

- `mixed`: typical output (SGR colours, cursor moves, clears, wide
  characters, an OSC 7501 every 50 lines).
- `yes`: plain short lines (`y`), each of which scrolls the screen and adds
  a scrollback line.

It prints the cargo profile and libghostty-vt's Zig optimize mode first:
Debug numbers (cargo's or Zig's) are not comparable with release ones. Zig
`Debug` is the slow case: about 1.7 ms per scrolled line, whatever the
scrollback (#136).

```sh
LIBGHOSTTY_VT_SYS_OPTIMIZE=ReleaseSafe \
    cargo run --release -p baud-vt --features ghostty --example throughput
```

### Results

Three runs of the command above (cargo release, Zig `ReleaseSafe`,
libghostty-vt 1.0.2, `alacritty_terminal` 0.26), as the range across runs.
Machine caveat: a 4-vCPU cloud container shared with other work, so the
numbers are noisy (up to about a third between runs) and are best read relative
to each other, not as absolute speeds. Both backends include the OSC tap.

| Backend | Workload | Scrollback | MiB/s | Million lines/s |
|---|---|---:|---:|---:|
| `OscTap` alone | mixed | - | 237-298 | 3.1-3.9 |
| `OscTap` alone | yes | - | 262-331 | 92-116 |
| alacritty | mixed | 100 | 65-83 | 0.86-1.10 |
| alacritty | mixed | 10,000 | 53-72 | 0.70-0.95 |
| alacritty | mixed | 100,000 | 41-50 | 0.54-0.66 |
| ghostty | mixed | 100 | 97-131 | 1.28-1.73 |
| ghostty | mixed | 10,000 | 89-122 | 1.17-1.61 |
| ghostty | mixed | 100,000 | 90-110 | 1.19-1.45 |
| alacritty | yes | 100 | 73-77 | 25.6-27.1 |
| alacritty | yes | 10,000 | 63-69 | 22.0-24.0 |
| alacritty | yes | 100,000 | 41-50 | 14.3-17.6 |
| ghostty | yes | 100 | 31-33 | 10.9-11.5 |
| ghostty | yes | 10,000 | 21-22 | 7.5-7.8 |
| ghostty | yes | 100,000 | 12-13 | 4.3-4.6 |

Throughput drops as scrollback grows on both backends, most on `yes`,
where every line scrolls: ghostty goes from about 11 to about 4.3 million
lines/s between 100 and 100,000 lines, alacritty from about 26 to about 16.
The cause is inside libghostty-vt, not in this crate or the bindings; see
[Why ghostty slows down on scrolling output](#why-ghostty-slows-down-on-scrolling-output-issue-170).
Even the slowest case (ghostty, `yes`, 100,000 lines) feeds 131,072 lines in
about 30 ms, far ahead of what a PTY produces. On `mixed` ghostty ends up
holding about 58,000 lines at the 100,000 limit, alacritty the full 100,000
(the example prints both).

Snapshot of a 120x40 screen: about 40-230 µs on alacritty, about 250-670 µs
on ghostty. The ghostty snapshot is slower because it walks grid refs cell by
cell. The render state, formatter or snapshot APIs are the fast paths for
real snapshots.

### Why ghostty slows down on scrolling output (issue #170)

**Cause: libghostty-vt zeroes each page of scrollback it trims, and with a
large scrollback that page is cold.** libghostty-vt keeps rows in pages,
about 400 KB each (382 rows at 120 columns). Its scrollback limit is a line
count (`max_lines`, physical rows) and is enforced a whole page at a time;
the byte limit is a separate setting, which this crate lifts. Once the
scrollback is full, every new page of output trims the oldest page, and
`PageList.destroyNodeExt` (in `Limits.enforce`, mode `.retain`) zeroes all
of it with `memset` so the page pool can hand it straight back. That is
about 1 KB of writes per scrolled line at 120 columns, whatever the line
holds. With 100 lines of scrollback the trimmed page was written moments
earlier and is still in the CPU cache. With 100,000 lines (about 100 MB of
pages at 120 columns) it was last touched 100,000 lines ago, so the
zeroing runs at memory speed. `alacritty_terminal` recycles its oldest row
too, but resets only the cells the row used (`Row::reset` up to `occ`):
one cell for `yes`. That is why it slows down less.

How this was found: `perf` 6.8 sampling `cpu-clock` (a software event; the
container has no hardware counters) with call graphs, on a harness that
feeds the `yes` workload 20 times to one ghostty terminal at 120x40, plus
per-round timers. Share of samples in `memset`, all of it under
`PageList.grow` (scrolling):

| Zig mode | Scrollback | `memset` total | of it, trimming (`destroyNodeExt`) | of it, new page (`createPageExt`) |
|---|---:|---:|---:|---:|
| `ReleaseSafe` | 100 | 43% | 22% | 21% |
| `ReleaseSafe` | 100,000 | 72% | 60% | 11% |
| `ReleaseFast` | 100 | 34% | 34% | - |
| `ReleaseFast` | 100,000 | 71% | 71% | - |

Per round of about 350,000 lines (`ReleaseSafe`), everything else (the
parser, printing, `cursorScrollAbove`, our tap) takes about the same time
at both sizes, about 20-24 ms; the trimming `memset` grows from about 8 ms
to about 50 ms. A standalone `memset` of 400 KB on the same machine takes
10-11 µs when it cycles over 3 buffers (1.2 MB, in cache) and 25-40 µs over
260 buffers (106 MB), which matches.

Not the cause:

- **This crate.** `feed` makes one `vt_write` per run of bytes between OSC
  terminators, so one per 4 KiB read for `yes`. `OscTap` is 5-17% of
  samples, about the same time at every scrollback size. The scrollback settings
  don't help either: a byte limit instead of the line limit trims through
  `grow`'s other path, which zeroes the reused page just the same, and
  would make the limit a byte budget, unlike the fallback.
- **The bindings.** `Terminal::vt_write` is a direct call to
  `ghostty_terminal_vt_write`; no copies or per-call work.
- **Page allocation.** Trimmed pages are reused, not unmapped: system time
  is about 3% of the run. Patching libghostty-vt to give trimmed pages back
  to the OS instead (`.reclaim`: `madvise(MADV_DONTNEED)`, then a page fault
  per 4 KiB on reuse) made `yes` 2-3x slower at every size (2.2-3.5 million
  lines/s), so its choice to keep and zero them is the better one.

**`ReleaseSafe` against `ReleaseFast`.** In runtime-safety modes
`createPageExt` zeroes every new pool page again, though trimming just
zeroed it (it is in cache by then, so the cost doesn't grow with the
scrollback). `ReleaseFast` skips that. Three interleaved runs of the
example each:

| Zig mode | `yes`, 100 | `yes`, 10,000 | `yes`, 100,000 | `mixed`, 100 | `mixed`, 100,000 |
|---|---:|---:|---:|---:|---:|
| `ReleaseSafe` | 9.7-10.5 | 7.7-8.8 | 4.6-5.2 | 1.26-1.29 | 1.15-1.18 |
| `ReleaseFast` | 14.0-15.4 | 11.6-12.1 | 6.8-8.4 | 1.45-1.52 | 1.27-1.30 |

(Million lines/s.) `ReleaseFast` is about 1.5x faster on `yes` and about
10-20% faster on `mixed`, and slows down with scrollback just the same.
Release builds that ship should use `ReleaseFast` (the bindings' default
for a release profile without debuginfo), and tests keep `ReleaseSafe`.

**What would fix it, upstream:** zero only what a page used rather than all
of it when trimming (for example, track how far each row was written, as
`alacritty_terminal` does), or reset a recycled row only when it is written
again; and skip the second `memset` of pool pages, which are already zero,
in safety modes. No change in this crate removes the cost. Until then, the
scrollback limit trades history for speed on long scrolling output: at
100,000 lines ghostty still parses `yes` at 4-8 million lines/s, far
ahead of a PTY, so this doesn't block picking a default.

## Snapshot sizes (issue #33)

The sync prototype (`crates/netsim`) stood in for a snapshot with 8 KB.
`examples/snapshot_size.rs` measures the real thing: the VT bytes `replay`
writes for an attach, for the screen alone and with 1,000 lines of
scrollback (`block.subscribe`'s default until #154), on each enabled backend. It
runs built-in workloads (1,500 lines printed above the screen) and replays
of real programs' PTY output.

```sh
cargo run --release -p baud-vt [--features ghostty] --example snapshot_size
cargo run --release -p baud-vt [--features ghostty] --example snapshot_size -- \
    --replay vim.bin 120x40      # a capture of real output, at its size
```

### Results

Release build, libghostty-vt backend. Alacritty's bytes are mostly up to
about 20% smaller (`top` at 240x67: 6.3 KB against 15.3 KB), vim's 17%
larger at 240x67 (16.4 KB). Each cell is raw / zstd level 3, in KB. The
data plane sends snapshots raw, so the first number is what goes on the
wire; the second shows what compression would buy.

Real programs, captured through a PTY at each size: vim on a Rust file with
syntax highlighting and `top` (alternate screen, so no scrollback), a colored
`git log -p` in `less`, then two that scroll past 1,000 lines, `ls -la
--color` of two big directories and `git log --graph --stat`:

| Program | Screen only, 80x24 | 120x40 | 240x67 | With 1,000 lines, 80x24 | 120x40 | 240x67 |
|---|---|---|---|---|---|---|
| vim | 3.4 / 1.0 | 7.0 / 1.9 | 14.0 / 3.5 | (no scrollback) | | |
| top | 2.2 / 0.6 | 4.8 / 0.9 | 15.3 / 1.3 | (no scrollback) | | |
| less | 1.2 / 0.5 | 2.2 / 0.9 | 3.5 / 1.3 | 3.7 / 1.6 (46 lines) | 6.2 / 2.4 (78) | 10.4 / 3.5 (132) |
| ls -la --color | 1.8 / 0.4 | 3.2 / 0.7 | 5.6 / 1.0 | 65.1 / 9.6 | 88.1 / 12.9 | 91.3 / 13.4 |
| git log --graph --stat | 1.6 / 0.6 | 2.9 / 0.9 | 5.0 / 1.5 | 94.3 / 17.0 | 109.0 / 18.3 | 116.8 / 19.0 |

Built-in workloads:

| Workload | Screen only, 80x24 | 120x40 | 240x67 | With 1,000 lines, 120x40 |
|---|---|---|---|---|
| shell: prompts and `ls -l`, 2 styles | 1.4 / 0.3 | 2.3 / 0.4 | 3.9 / 0.6 | 57.5 / 3.8 |
| build: compiler warnings, ~10 styles | 1.7 / 0.4 | 3.1 / 0.5 | 5.3 / 0.6 | 78.6 / 3.6 |
| unicode: CJK, emoji, combining marks | 1.8 / 0.4 | 4.3 / 0.5 | 13.2 / 0.6 | 107.5 / 2.3 |
| links: an OSC 8 hyperlink per line | 3.6 / 0.4 | 5.9 / 0.5 | 10.0 / 0.7 | 151.4 / 6.7 |
| dashboard: alt screen, every cell set, 256 colours | 6.9 / 1.2 | 13.0 / 1.8 | 29.7 / 2.9 | (no scrollback) |
| truecolor: half-block art, a colour per cell | 80.4 / 19.4 | 197.1 / 49.5 | 664.9 / 163.1 | (no scrollback) |

The built-in workloads repeat themselves, so their compressed sizes are
optimistic; the real programs are the better guide. A real line of
scrollback is 60-110 bytes raw and 9-18 compressed. Writing a replay takes
under 0.2 ms for most screens (up to 2 ms for truecolor art at 240x67) and
0.3-4 ms with 1,000 lines.

For comparison, libghostty-vt's own binary snapshot format, which attach
doesn't use, was larger before compression: it stores whole internal pages,
so a screen brought up to a few hundred lines of scrollback with it (up to
290 KB raw for text).

### Budget

What a snapshot's size puts at risk is recovery after snapshot-on-lag (#28):
on a slow link a snapshot competes with the output that follows it. On an
attach, it is the time to the first screen (#154, item 3).
`sync_bench` (in `crates/netsim`) takes the snapshot size as `--snap-kb`.
Its gate, run once per size (one seed), has one check that moves with the
size: Ctrl-C to prompt in the flooding pane on 3G (1 Mbit/s down), limit 1 s
at p50 and 2 s at worst:

| Snapshot | 8 KB | 16 KB | 24 KB | 32 KB | 48 KB | 64 KB | 160 KB |
|---|---|---|---|---|---|---|---|
| Ctrl-C p50 | 482 ms | 706 ms | 854 ms | 917 ms | 1106 ms | 2191 ms | 3083 ms |
| Ctrl-C max | 879 ms | 731 ms | 1126 ms | 1527 ms | 1502 ms | 3406 ms | 5116 ms |
| Gate | pass | pass | pass | pass | fail | fail | fail |

Typing in a quiet pane, the LAN client next to a 3G one and the server's
backlog peak (under 1 MB) pass at every size. Part of the cost of a large
snapshot in the bench is that its backlog cap is at least four snapshots,
so it also snapshots less often; either way, a bigger snapshot on a slow
link means a later prompt.

The budget (decided 2026-12-09; the plan's Decisions record it):

1. **Target 16 KB, ceiling 32 KB per snapshot on the wire.** Past 32 KB the
   3G Ctrl-C gate fails. `sync_bench` now uses 16 KB instead of 8 KB.
2. **A snapshot-on-lag carries the screen only** (`scrollback` 0). Raw,
   every real program measured is at or about the target at every size on
   either backend (16.4 KB at most, vim at 240x67), and every built-in text
   workload fits the ceiling (29.7 KB at most), so no compression is needed
   for them. The client reads the scrollback it skipped with
   `block.scrollback`, which isn't in the budget.
3. **An attach carries the screen only too** (decided 2026-12-09, #154):
   `block.subscribe`'s `scrollback` defaults to 0. With 1,000 lines an
   attach is 55-207 KB raw (62-117 KB for the real programs), and the
   screen comes last in a replay, so the client shows nothing until all of
   it is in: on 3G, `sync_bench`'s `attach` scenario shows the first
   screen after about 2 s, against 0.3-0.5 s for the screen alone. The
   client reads the scrollback afterwards with `block.scrollback`, a few KB
   at a time on a slow link, which leaves typing echo as it was; on the
   local socket it may ask for lines at subscribe. Compressing snapshot
   frames (1,000 real lines compress to 9-19 KB) got the first screen in
   about 0.6 s, no faster than the screen alone, for a codec in every
   client; it stays an option for later.
4. **Known exception: a truecolor colour per cell** (image previews drawn
   with half blocks, `chafa`, `timg`) is 73-665 KB raw for the screen alone
   and still 19-163 KB compressed, so recovery from lag on 3G takes seconds
   while one is on screen. Accept that rather than design around it.

Images aren't in snapshots yet; when they are, their pixels (0.4-3 MB raw for
one image over half the screen) can't fit any of this and will need to come
after the screen, behind live output.

## Risks

- **Zig in every build.** Contributors, CI, and each platform's packaging need
  Zig 0.17.x. The minimum Zig version moved from 0.15.2 to 0.17.0 between the
  two pins, so upgrading ghostty can mean upgrading Zig.
- **The build fetches from the network** (ghostty clone and Zig packages)
  unless `GHOSTTY_SOURCE_DIR` and `GHOSTTY_ZIG_SYSTEM_DIR` are set. Sandboxed
  builds (Flatpak, Nix, distro builders) must pre-fetch.
- **Third-party bindings.** `libghostty-rs` is not part of ghostty; we pin an
  unreleased revision. If it stalls, maintaining our own thin `-sys` over the
  stable C ABI is feasible (bindgen over `ghostty/vt.h`).
- **Target gap in the bindings' `build.rs`**: cross builds to FreeBSD
  (native ones work); see above.
- **Not thread-safe.** One terminal per thread. The server needs a per-pane
  thread or a local executor.
- **Panics in effect callbacks abort.** Any native-hook code must not panic.
- **Native vs tap OSC semantics.** If we move 7501 to the native effect, OSC
  handling on the two backends differs until the fallback gets a 7501 parser.

## Fallbacks considered

- **`alacritty_terminal`** (implemented here): mature screen model, reflow,
  scrollback, pure Rust. No unknown-OSC hook, so it needs `OscTap`. Slower than
  libghostty-vt on typical output in this benchmark, faster on plain scrolling
  lines. Its `vte` processor buffers output during synchronized
  updates (mode 2026), which would delay engine state relative to OSC
  callbacks there. Apache-2.0, compatible with our MIT.
- **`vte`**: parser only. Its `osc_dispatch` sees every OSC, but we would
  write the whole screen model ourselves.
- **`termwiz`**: its parser reports unknown OSCs
  (`OperatingSystemCommand::Unspecified`), but WezTerm's screen model
  (`wezterm-term`) isn't published on crates.io.
- **`vt100`**: small, has an `unhandled_osc` callback, lower fidelity
  (no reflow).
