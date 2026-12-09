# baud-vt

Baud's terminal (VT) engine behind a small `Terminal` trait, plus the findings
of the libghostty-vt spike (issue #7).

## Recommendation

**Keep libghostty-vt.** Pin ghostty tag `vt-1.0.2` through the
[`libghostty-rs`](https://github.com/uzaaft/libghostty-rs) bindings at an exact
git revision. Since 1.0, libghostty-vt has a stable C ABI, a callback for
unknown OSC sequences (which is how OSC 7577 arrives), and a native OSC 7501
implementation. It built and passed the same tests as the fallback here, and
parses about 2.7x faster. The costs are a Zig 0.17 toolchain in every build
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
  `replay` appends last. It scans at about 1.3 GiB/s: small next
  to `alacritty_terminal`, but about a fifth on top of libghostty-vt's own
  parse time.
- `GhosttyTerminal::encode_snapshot`: libghostty-vt's own snapshot of the
  whole terminal (see [Snapshot sizes](#snapshot-sizes-issue-33)), and
  `examples/snapshot_size.rs`, which measures it.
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
  `osc_7501_is_implemented_natively`).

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

`examples/throughput.rs`, release build, 1 MiB of mixed output (SGR colours,
cursor moves, clears, wide characters, an OSC 7501 every 50 lines) fed 20
times in 4 KiB reads, 120x40 terminal:

| Backend | Throughput |
|---|---|
| `OscTap` alone | 1.3-1.4 GiB/s |
| libghostty-vt 1.0.2 (includes the tap) | 300-330 MiB/s |
| `alacritty_terminal` 0.26 (includes the tap) | 112-124 MiB/s |

Snapshot of a 120x40 screen: about 100 µs on alacritty, about 210 µs on
ghostty.

The ghostty snapshot is slower because it walks grid refs cell by cell. The
render state, formatter or snapshot APIs are the fast paths for real
snapshots.

## Snapshot sizes (issue #33)

The sync prototype (`crates/netsim`) stood in for a snapshot with 8 KB.
`examples/snapshot_size.rs` measures real ones: libghostty-vt's own snapshot
codec (`ghostty_snapshot_encode`, exposed as
`GhosttyTerminal::encode_snapshot`), on built-in workloads and on replays of
real programs' PTY output.

```sh
cargo run --release -p baud-vt --features ghostty --example snapshot_size
cargo run --release -p baud-vt --features ghostty --example snapshot_size -- \
    --replay vim.bin 120x40      # a capture of real output, at its size
```

### What a libghostty-vt snapshot is

A record stream (snapshot format 1, versioned apart from the library and not
yet stable). In order: terminal state (modes, cursor, palette, title and the
like), each screen's active area as pages (cells, a style table, hyperlinks,
graphemes), Kitty image metadata and placements, the unfinished VT input
(continuation), then a READY marker. Everything up to READY is enough to draw
the terminal and keep parsing live output. After READY come image pixels
(on-screen images first) and the older scrollback, newest page first, then
FINISH. A decoder can stop at READY (`ghostty_snapshot_decoder_ready`) and
take the rest incrementally, or never.

Cells are 1 byte for a plain Latin-1 character, 2 for other BMP text, 4 for a
styled cell (up to 63 styles in a page) and 8 otherwise; trailing blank cells
are dropped. So a plain screen costs about its text, and a screen with many
styles about 8 bytes a cell plus 16 bytes per style.

Two properties matter for budgeting:

- **Whole pages.** libghostty-vt's unit is its internal page (a few hundred
  rows at 80 columns), and the part before READY holds every page the screen
  touches. Depending on where the page boundaries fall, up to a page of
  scrollback rides along. A program on the alternate screen also brings the
  primary screen's pages.
- **Everything.** `encode` always writes the whole terminal: all scrollback
  and all image pixels. A sender that wants only the part before READY still
  encodes the rest (fast, see below) and cuts the bytes at READY.

### Results

Release build, zstd level 3. "Before READY" is what a client needs to draw;
"pixels" and "history" come after it.

Each cell is the part before READY, raw / compressed, in KB.

Real programs, captured through a PTY at each size (vim on a Rust file with
syntax highlighting, `top`, a colored `git log -p` in `less`, then two that
scroll: `ls -la --color` of two big directories, about 2,500-3,500 lines, and
`git log --graph --stat`, about 2,100-2,200 lines):

| Program | 80x24 | 120x40 | 240x67 |
|---|---|---|---|
| vim (alternate screen) | 7.4 / 2.0 | 16.1 / 3.4 | 44.1 / 5.7 |
| top | 4.2 / 1.4 | 6.7 / 1.6 | 18.9 / 2.2 |
| less | 8.1 / 3.0 | 14.2 / 4.5 | 22.7 / 6.6 |
| ls -la --color | 84.9 / 11.2 | 61.9 / 8.3 | 51.3 / 7.0 |
| git log --graph --stat | 88.3 / 15.0 | 27.7 / 5.0 | 30.3 / 4.9 |

The two that scroll also have 300-570 KB of history after READY, about 60 KB
compressed for the whole snapshot: roughly 20-30 bytes a line, so 10,000
lines of real output would be on the order of 200-300 KB compressed.

Built-in workloads, screen only (no scrollback):

| Workload | 80x24 | 120x40 | 240x67 |
|---|---|---|---|
| shell: prompts and `ls -l`, 2 styles | 2.6 / 1.0 | 3.6 / 1.1 | 5.3 / 1.3 |
| build: compiler warnings, ~10 styles | 5.2 / 1.2 | 7.7 / 1.3 | 12.6 / 1.4 |
| unicode: CJK, emoji, combining marks | 9.7 / 1.2 | 22.7 / 1.4 | 68.3 / 1.9 |
| links: an OSC 8 hyperlink per line | 12.5 / 1.6 | 20.2 / 2.1 | 33.1 / 3.0 |
| dashboard: every cell set, 256 colours | 17.5 / 3.0 | 41.2 / 4.6 | 121.7 / 7.0 |
| truecolor: half-block art, a colour per cell | 50.0 / 22.8 | 123.3 / 55.8 | 409.8 / 166.6 |

The same workloads with the worst page boundary: the largest part before READY
over every scrollback length from 0 to 1,500 lines (step 5), with how many
rows it held:

| Workload | 80x24 | 120x40 | 240x67 |
|---|---|---|---|
| shell | 38.5 / 3.6 (596 rows) | 27.6 / 2.8 (422) | 17.4 / 2.2 (257) |
| build | 93.6 / 3.4 (591) | 76.4 / 3.2 (419) | 47.5 / 2.5 (257) |
| unicode | 218.4 / 4.2 (594) | 228.1 / 3.9 (420) | 259.0 / 3.6 (257) |
| links | 286.3 / 19.9 (596) | 203.0 / 14.4 (422) | 124.1 / 8.5 (257) |
| dashboard | 54.9 / 6.6 (620) | 67.7 / 7.4 (462) | 137.8 / 9.6 (324) |
| truecolor | 87.4 / 27.3 (620) | 149.7 / 57.4 (462) | 425.9 / 169.3 (324) |

Images: a Kitty image (RGBA, gradient plus noise) over half the screen adds
nothing much before READY (image metadata only, 2-3.4 KB in all) and 375 KB,
938 KB and 3.07 MB of pixels at the three sizes (0.3, 0.7 and 2.2 MB
compressed), sent right after READY. Pixels are stored raw: libghostty-vt
leaves compression to the transport. Images in scrollback come after their
history page.

Scrollback, 10,000 lines at 120x40: 0.6-5.3 MB raw, 35-150 KB compressed on
these repetitive workloads.

Encoding takes 0.01-0.6 ms for a screen and up to 5 ms with 10,000 lines of
scrollback, so it isn't a cost to budget.

The built-in workloads repeat themselves, so their compressed sizes, above
all their compressed history, are optimistic; the replays are the better
guide. Raw sizes grow with the page boundary much more than compressed ones:
the extra rows are scrollback, which compresses well.

### Budget

What the budget has to protect is recovery after snapshot-on-lag: on a slow
link a snapshot competes with the output that follows it. `sync_bench` (in
`crates/netsim`) takes the snapshot size as `--snap-kb`. Its gate, run once
per size (one seed), has one check that moves with the size: Ctrl-C to
prompt in the flooding pane on 3G (1 Mbit/s down), limit 1 s at p50 and 2 s
at worst:

| Snapshot | 8 KB | 16 KB | 24 KB | 32 KB | 48 KB | 64 KB | 160 KB |
|---|---|---|---|---|---|---|---|
| Ctrl-C p50 | 482 ms | 706 ms | 854 ms | 917 ms | 1106 ms | 2191 ms | 3083 ms |
| Ctrl-C max | 879 ms | 731 ms | 1126 ms | 1527 ms | 1502 ms | 3406 ms | 5116 ms |
| Gate | pass | pass | pass | pass | fail | fail | fail |

Typing in a quiet pane, the LAN client next to a 3G one and the server's
backlog peak (under 1 MB) pass at every size. Part of the cost of a large
snapshot in the bench is that its backlog cap is at least four snapshots, so
it also snapshots less often; in either case, a bigger snapshot on a slow
link means a later prompt.

Proposed budget (not yet a decision in the plan):

1. **A snapshot is the part before READY, compressed.** Raw, the replays
   already reach 28-88 KB once a program has scrolled, and text workloads
   reach 290 KB at the worst page boundary; zstd at level 3 brings every one
   of them under 20 KB. Compression isn't optional for snapshot frames.
2. **Target 16 KB compressed, ceiling 32 KB.** Every real program measured
   fits the target (15 KB at most), and so does every built-in text
   workload except hyperlinks at 80x24 at the worst page boundary (20 KB);
   all of them fit the ceiling, past which the 3G Ctrl-C gate fails. `sync_bench` now uses 16 KB instead of 8 KB.
3. **Not in the budget: image pixels and scrollback.** They come after READY
   and are large (0.4-3 MB of pixels for one image, hundreds of KB of
   compressed history), so they must never sit in front of the screen or of
   live output: send them after the snapshot, paced by the window and behind
   output, or let the client ask for them. A client recovering from lag
   usually holds them already.
4. **Known exception: a truecolor colour per cell** (image previews drawn
   with half blocks, `chafa`, `timg`) is 27-170 KB compressed, over the
   ceiling, so recovery from lag on 3G takes seconds while one is on screen.
   Accept that rather than design around it.

Open points for attach (#26) and snapshot-on-lag (#28):

- **FreeBSD.** Only libghostty-vt writes this format, and the FreeBSD server
  builds with the alacritty backend (the bindings' build script doesn't map
  FreeBSD). Shipping libghostty-vt snapshots means fixing that first, or a
  FreeBSD server that can't send snapshots.
- **No compatibility promise.** Format 1 may change in any libghostty-vt
  release, so server and clients must run the same libghostty-vt; the
  handshake has to check it.
- **Unfinished input.** A PTY read can stop inside an escape sequence. With
  `GHOSTTY_TERMINAL_OPT_CONTINUATION_MAX_BYTES` set on the server's
  terminals, the snapshot carries that state and a snapshot can be taken at
  any offset (the data plane spec's open question). Without it, as now,
  `encode_snapshot` fails until the parser is back at ground. Its cost to
  parse throughput isn't measured yet.
- **Restoring replaces the terminal.** Decoding gives a new terminal with
  only the scrollback that rode along before READY. After a snapshot-on-lag
  the client must keep its older history some other way.
- **Whole pages** put up to about 600 rows of scrollback before READY. It
  compresses well, but it's still decoded and sent; an encoder option to
  limit it would be an upstream change.
- **Frame size.** The part before READY reached 426 KB raw (truecolor at
  240x67) and compressed sizes stay far under the data plane's 1 MiB frame
  limit at these sizes; a much larger window of truecolor art could exceed
  it raw, so compress before checking the limit, or allow a snapshot to span
  frames.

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
  scrollback, pure Rust. No unknown-OSC hook, so it needs `OscTap`. Slower in
  this benchmark. Its `vte` processor buffers output during synchronized
  updates (mode 2026), which would delay engine state relative to OSC
  callbacks there. Apache-2.0, compatible with our MIT.
- **`vte`**: parser only. Its `osc_dispatch` sees every OSC, but we would
  write the whole screen model ourselves.
- **`termwiz`**: its parser reports unknown OSCs
  (`OperatingSystemCommand::Unspecified`), but WezTerm's screen model
  (`wezterm-term`) isn't published on crates.io.
- **`vt100`**: small, has an `unhandled_osc` callback, lower fidelity
  (no reflow).
