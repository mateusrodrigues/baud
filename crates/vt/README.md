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
