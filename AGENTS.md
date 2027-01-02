# Baud

Open-source (MIT) terminal and multiplexer. A server keeps terminals alive;
native clients on Linux, macOS, Windows, iOS/iPadOS and Android pick them up.

## Read the design docs first

Before design or architecture work (protocol, server, client core, any UI),
read the relevant docs. They live outside this repo: the written specs are
tabs of the Google Doc "Baud specs" (the source of truth for them), and the
designs are claude.ai artifacts:

| Doc | Link | How to read it |
|---|---|---|
| Plan (scope, architecture, **Decisions**) | https://docs.google.com/document/d/1qV1vjSMuMZ7NU20ThzbngR4ZD5KYaAwgY82zqBslXn8/edit?tab=t.0 | Google Docs connector (`read_doc`) |
| Monorepo memo | https://docs.google.com/document/d/1qV1vjSMuMZ7NU20ThzbngR4ZD5KYaAwgY82zqBslXn8/edit?tab=t.lupfkjfae6pq | Google Docs connector (`read_doc`) |
| Server security model | https://docs.google.com/document/d/1qV1vjSMuMZ7NU20ThzbngR4ZD5KYaAwgY82zqBslXn8/edit?tab=t.mg89t5u7dssa | Google Docs connector (`read_doc`) |
| OSC 7501/7577 note | https://docs.google.com/document/d/1qV1vjSMuMZ7NU20ThzbngR4ZD5KYaAwgY82zqBslXn8/edit?tab=t.y8vm2x2vw35k | Google Docs connector (`read_doc`) |
| Design system | https://claude.ai/artifact/Tx29uLeMXMLfAVuuntBLkE | claude.ai artifacts connector (`list_files`, then `read_file`) |
| Client designs | https://claude.ai/artifact/PhMyjGAEgLF3JoFfLqWDp9 | claude.ai artifacts connector (`list_files`, then `read_file`) |

- The plan's **Decisions** section is the source of truth for decisions. If
  code or an issue disagrees with it, flag the conflict instead of picking one.
  When a decision changes, the plan's Decisions section is updated too, and
  so are the sections of the plan and the other design docs that describe
  the old choice, so no doc keeps arguing for an option that was dropped.
- If the connectors aren't available, look in `.claude-docs/` for local copies
  (gitignored; may be stale). If neither works, say so rather than guess.
- This repo is public. Don't copy private plan content into code, commits,
  issues or PRs beyond what the change needs.

## Fixed constraints

- Implement OSC 7501 and OSC 7577 to spec.
- No network listener without key authentication.
- Resume trust rules are default-deny.
- Never resume a session as root.

Settled direction: Rust server and shared client core on libghostty-vt; native
UI shell per platform (SwiftUI, Compose, GTK4/libadwaita, WinUI 3); Linux ships
first; FreeBSD is a server target; live multi-user sharing comes after 1.0.

## Repo layout

Cargo workspace (edition 2024, resolver 3); every crate lives in `crates/*`,
but for the Linux app in `apps/linux`.
Push relay and distro packaging live in separate repos.

- `crates/server` (`baud-server`): server daemon: the PTY layer (`pty`),
  panes (`pane`: a PTY plus its `baud-vt` terminal on a pane thread), the
  local Unix socket listener (`listener`; it binds the socket or takes
  over one passed by systemd socket activation), the object model (`model`), its
  persistence across restarts (`persist`), the event bus (`events`), and the
  main loop that runs them as one daemon and serves the control plane and
  the data plane on the socket (`daemon`; one thread owns the model, others
  send it messages; pane output reaches connections without passing
  through it, `daemon::feed` forwards each event subscription to its
  connection, `daemon::layout_events` finds the layout, focus and label
  events by comparing the model with what was last published, and
  `daemon::admin` runs the `devices.*` calls, pairing included, and host
  key rotation), the
  QUIC network listener (off unless enabled; its
  config, the authorized_devices table it reloads and edits (a revoked or
  rescoped device's connections close before the call returns), the host
  key and its rotation, the open pairing (`network::pairing`: one at a
  time, its single-use code, its five minutes and five wrong proofs), each
  connection's `Authority` and the scope checker (`network::scopes`: what
  each scope grants every method's declared access; a local socket
  connection is `full`) are in `network`, the listener itself in
  `daemon::quic`, which bridges QUIC streams into the same connection
  code, serves a pairing connection's one request, and before the handshake
  completes lets 0-RTT data through only as
  far as a resync request), and OSC 7577 in the server (`resume`: each
  PTY's token, none as root, and checking a report's owner; the resume
  engine in its submodules: the trust rules, built-in and `resume.toml`
  (`rules`), the seven gates as a pure decision (`gates`), how a resumed
  program starts (`run`), the 0600 journal that keeps records across
  restarts, each entry sealed with ChaCha20-Poly1305 (`journal`), its key
  in the OS keystore (Secret Service, macOS keychain) or else a 0600 file
  (`key`), and the engine the daemon runs on restored blocks at startup,
  or once a locked keystore gives the key (`engine`)). It also acts on
  OSC 133 A, OSC 9;4, OSC 7 (opt-in) and OSC 52, whose writes
  `daemon::clipboard` relays to the active client (spec in
  `spec/sequences.md`). The `baud-server` binary (`src/main.rs`) starts it
  and stops on SIGTERM or SIGINT (`--quic` turns the listener on, `--osc7`
  the working directory reports, `--no-resume` program resume off,
  `--resume-key-file` the journal key in a file rather than the keystore).
  Feature `ghostty` switches it to libghostty-vt.
- `crates/client-core` (`baud-client-core`): client logic shared by every
  shell. `engine` is a client's whole state for one server, with no I/O and
  the clock passed in: a `baud-vt` terminal per watched pane, the sessions
  (`session`), program status, calls, input (encoded for the pane's modes,
  held while the connection is being made again), and what survives a lost
  connection. `client` runs it on threads, `connection` decides when to
  dial and back off, `link` is a connection past its handshake (the local
  socket in `link::local`, which the CLI connects with too; ssh to
  another machine in `link::ssh`, which runs `ssh host baud proxy` and
  talks through its stdio; a paired server over QUIC in `link::quic`,
  which joins the control stream and each pane's stream into one sequence
  of frames and saves a host key rotation; other transports plug in as a
  `Dial`), and
  `pane` is one pane's stream:
  snapshots, offsets, acks, input frames (`baud attach` runs on it too).
  `status` is program status: the view model clients build from the
  server's status events (per-block records, the block, window and session
  roll-ups behind badges, blocked prompts), the blocked notification policy
  and rate limiter (`Notifier`), when a pane counts as viewed
  (`ViewTracker`) and sanitizing program text; the engine runs both and
  tells the server what was viewed. `preedit` lays the text an input method
  is composing over a pane's screen, and `reading` is the screen as a
  screen reader reads it: its text, the units it is read in, and the edits
  from one screen to the next; every shell maps both to its platform.
  `pairing` pairs this device with a server from its link or words, and
  `servers` keeps this device's key and the servers it has paired with
  (files only the user can open, in the per-machine state directory). All
  of it but `link::local` builds on Windows. Its tests run a client
  against a daemon started in the test process (Unix only), and
  `tests/network.rs` pairs and connects on every platform, with a stand-in
  for the server. The `remote` example pairs with a real server and checks
  a connection to it, for platforms with no app or CLI yet. Feature
  `ghostty` switches it to libghostty-vt.
- `crates/proto` (`baud-proto`): wire protocol types. The control plane:
  the JSON-RPC envelope, error codes, methods (the handshake, introspection,
  the `session.*` methods (create, close, split, focus, label, move), the
  `block.*` methods to attach, capture, type and label, `events.*`
  subscriptions, `devices.*` and
  `server.rotate_host_key`, each declaring the access it needs,
  `Method::ACCESS`), the notifications the server sends
  (`client.set_clipboard`, `client.host_key_rotated`,
  `client.pairing_ended`, `events.event`, `events.lagged`), the one request
  of a pairing connection (`pairing`), versions,
  the JSON Schemas generated from them (spec in `spec/protocol.md`), and the
  local socket's path and the per-machine state directory (`local`: the
  `$XDG_RUNTIME_DIR`, `/run/user/<uid>`, state-directory fallback chain and
  the machine key for NFS homes), which server and clients share. The data
  plane's binary frames, snapshot header included (`frame`, spec in
  `spec/data-plane.md`).
- `crates/osc` (`baud-osc`): OSC 7501 (program status): the parser and
  the per-block `StatusTable` with roll-up; and OSC 7577 (program resume,
  `resume`): the token, the MAC check, the strict parser and the per-block
  `ResumeTable` of records. Also the parsers for OSC 9;4 progress
  (`status::parse_progress`), OSC 7 (`cwd`) and OSC 52 (`clipboard`).
  Pure, no I/O, hostile input never panics. The server parses them on
  each pane thread and publishes the tables' changes as `StatusChanged`
  and `ResumeChanged` events. Spec and vectors in `spec/osc-7501.md`,
  `spec/osc-7577.md`, `spec/sequences.md` and `spec/vectors/`.
- `crates/auth` (`baud-auth`): device keys, pairing and access scopes: the
  key and scope types, the files host and device keys are kept in
  (`key_file`), the pairing code with its proofs, link and words
  (`pairing`), the authorized_devices parser
  (`authorized_devices`) and its one-device edits
  (`authorized_devices::edit`), the opt-in `~/.ssh/authorized_keys` parser
  (`authorized_keys`, read-only unless config says full), the checked file
  reader for it (`ssh_file`: sshd-style owner and mode checks, never as
  root) and the merge of the two files (`trust`), with cargo-fuzz targets
  in `crates/auth/fuzz` (its own workspace, nightly; see its README).
- `crates/private-file` (`baud-private-file`): files and directories that
  only this user can open, for keys and the list of paired servers: creates
  them so, and checks an open file's owner and who else can reach it. Modes
  on Unix, ACLs on Windows.
- `crates/transport` (`baud-transport`): the network transport shared by
  server and clients: mutual TLS 1.3 with RFC 7250 raw public keys on
  aws-lc-rs, the pinning verifiers (Ed25519 and P-256 only), the rustls
  configs (ALPN `baud/1`, no SNI), the signer adapter for `baud-auth`
  keys, QUIC close codes and a close that gets out of a full congestion
  window (`close`; use it, not quinn's), the resync request, the one thing
  QUIC 0-RTT may carry (`resync`: its builder and the server's scanner), and
  the client
  `Connector` that rebuilds its config whenever a server's pins change,
  tries all of a server's addresses (`reach`, which pairing uses too) and
  sends early data only through `resync`, host key rotation
  (`rotation`: the statement the old key signs, and the client's check),
  and pairing connections (`pairing`: their own ALPN, `baud-pair/1`, on
  which alone an unknown key passes the handshake, what binds the proofs to
  the connection, and the client's side).
- `crates/ffi` (`baud-ffi`): the client core as native shells see it, through
  UniFFI: the servers this device has paired with, and a connection to one
  that reports its state and sessions to a listener. The WinUI 3 app uses it
  through uniffi-bindgen-cs, which supports one UniFFI version per release, so
  `uniffi` is pinned to that (see `apps/windows/README.md`). Text from
  programs and servers is made safe to show here.
- `crates/cli` (`baud-cli`): the `baud` binary, a client of the daemon's
  control plane: `run`, `wait`, `capture`, `send`, `events`,
  `api list|describe|call`, the `session` verbs, `devices` and
  `server rotate-key` (`devices`), and `pair` and `pair join` (`pair`: the
  QR code, link and words on the server, and this machine as the new
  device), and `hosts` (the servers this machine has paired with), with
  `--json` and the exit status
  contract (see its README); `--host` runs any of them against a server
  on another machine, over QUIC if it names a paired server and else
  through ssh, and `proxy` is the end that ssh runs
  there (`proxy`, passing bytes to the local socket); and `attach`,
  which shows a session's focused block in the current terminal (raw
  mode, viewport reports, a text view when the sizes differ). Its tests
  run the binary against a daemon started in the test process, `--host`
  through a stand-in for ssh.
- `crates/netsim` (`baud-netsim`): user-space network simulator (delay,
  jitter, loss, bandwidth cap per direction; no root needed), for UDP and
  for byte streams on a Unix socket (`stream`), plus two examples:
  `sync_bench`, a QUIC prototype of the sync protocol, and `server_gate`,
  the real server over simulated links. See its README.
- `crates/vt` (`baud-vt`): the VT engine behind the `Terminal` trait:
  libghostty-vt (feature `ghostty`, needs Zig) and the `alacritty_terminal`
  fallback (default). It also encodes a client's input (keys, mouse,
  pastes, focus) for the terminal's modes, selects text with the pointer
  (`select`, the same on both backends), and reads what a person sees
  with styles and the selection (`styled_screen`), the renderer's input.
  See its README.
- `crates/render` (`baud-render`): the terminal renderer every shell
  embeds, part of the client core but its own crate so the CLI doesn't
  build wgpu: draws a `StyledScreen` with wgpu into a texture view the
  shell gives it. Fonts found through the platform with fontique
  (fontconfig loaded at run time, CoreText, DirectWrite, Android), with
  fallback per script and for emoji (`font`); runs shaped with swash, so
  ligatures work (`shape`); glyphs rasterized with swash into a growing
  atlas (`raster`, `atlas`); one pipeline of instanced quads
  (`renderer`); the Baud Night and Day themes (`theme`); offscreen
  rendering read back as RGBA (`headless`), which its tests and the
  `render_png` example use. See its README.
- `crates/xtask` (`xtask`): the `cargo xtask` task runner (alias in
  `.cargo/config.toml`); `cargo xtask --help` lists commands and targets.

Outside the crates:

- `apps/`: native UI shells (`linux/`, `macos-ios/`, `android/`, `windows/`).
  `apps/linux` (`baud-gtk`) is the GTK4 and libadwaita app, a workspace
  member that builds to a stub off Linux: one process with windows that
  each show a session of the local server or of one this machine has
  paired with, with a tab for each of the session's windows (`app`) and
  a sidebar to switch, create, rename and close sessions (`sidebar`; the
  questions are in `dialogs`, what things are called in `names`), which
  it lists from one connection per server that is attached to no session
  (`host`, which also names the servers and picks how to dial each;
  `client` is the client core's, hanging up off the main thread), and a
  popover that finds sessions, tabs and actions (`picker`; what matches, and in which order,
  is in `search`). A tab shows the window's panes where
  the server has them and the dividers to drag (`panes`, over the pixel
  geometry in `layout`), a pane being the terminal widget (`terminal`: keys
  from scan codes (`keys`), the input method and the text it is composing
  (`compose`), the text screen readers read over AT-SPI (`reader`), the
  mouse, and selecting, copying and pasting), drawn offscreen with one
  `baud-render` renderer per window (`canvas`) and handed to GTK
  as a texture (`gpu`), the actions with their shortcuts and menus
  (`menus`), and the desktop's monospace font and dark style (`desktop`).
  Program status shows on the tabs and in the sidebar (`badge`; the icons
  and styles are in `data`, compiled in by `build.rs`), and as desktop
  notifications, decided once per server on its `host` connection
  (`notify`). How the connection is shows in the panes, as a chip over the
  dimmed last screen (`connection`). The preferences dialog (`prefs`)
  changes what `settings` keeps and every window follows; its page of hosts
  and devices (`hosts`) lists the paired servers and the devices the local
  server trusts, on a connection of its own, and pairs in both directions
  (`pair`).
  Building it needs the GTK 4 (4.14 or later) and libadwaita (1.5 or
  later) development files. See its README.
  `apps/windows` (`Baud.csproj`, no workspace member) is the WinUI 3 app in
  C#, so far a trial: one window with the sessions of every paired server
  (`MainWindow`, `ServerView`). Its build runs cargo for `baud-ffi` and
  generates the C# bindings. See its README.
- `design/`: design tokens and terminal themes, generated per platform.
- `docs/`: proposals, and the README's screenshots (`images/`, a light and a
  dark one of each). When an app's state or look changes, update the README's
  status table and these.
- `spec/`: wire protocol and OSC 7501/7577 docs, test vectors, and
  `scopes.md`, the table of every method against every scope, generated
  by `crates/server/tests/scopes.rs` (`BAUD_UPDATE_SCOPES=1` rewrites it).
- `packaging/`: build recipes only; `systemd/` has the server's user units
  (service and socket activation) and the linger guidance, `launchd/` the
  macOS LaunchAgent and its install script, `linux/` the dogfood builds as
  deb and rpm with CycloneDX SBOMs: the `baud` package, static musl binaries
  on libghostty-vt (`build.sh`, through cargo-zigbuild; `nfpm.yaml`), the
  `baud-gtk` package, the app on the system's GTK, with the desktop entry,
  icons and metadata in `apps/linux/data` (`build-gtk.sh`, `nfpm-gtk.yaml`),
  the version both get (`common.sh`: without a tag, one that sorts by the
  commit's time), and the smoke tests, run on the installed packages in clean
  containers (`install-test.sh`).
- `spikes/` (none at the moment): throwaway prototypes that answer a
  question with tests, each its own workspace outside the root one, deleted
  once what they found is ported into the crates.

## Commands

```sh
cargo fmt --all --check
cargo clippy -p baud-netsim --all-targets -- -D warnings
cargo test -p baud-netsim

# Sync protocol CI gate (LAN and 3G, about 1-2 min)
cargo run --release -p baud-netsim --example sync_bench -- --gate
# The real server's sync gate (LAN and 3G, about 1 min)
cargo run --release -p baud-netsim --example server_gate
# The same over the server's QUIC listener (about 1 min)
cargo run --release -p baud-netsim --example server_gate -- --quic
# Full suite (~15 min); update crates/netsim/results.md if numbers change
cargo run --release -p baud-netsim --example sync_bench
# Subset
cargo run --release -p baud-netsim --example sync_bench -- --only lan,3g --scenario typing,interrupt,mixed
```

```sh
# xtask: build | test | fmt [--check] | lint | ci, per target
# (server, core, render, linux, netsim, all; default all). `ci netsim` runs
# the six above. `all` builds the Linux app too, so it needs GTK on Linux.
# --features passes features to cargo (not to fmt or the extra gates).
cargo xtask ci netsim
cargo xtask ci server --features baud-server/ghostty

# Run a server in the foreground (Ctrl-C stops it); --help for options
cargo run -p baud-server
# Drive it with the CLI (--help lists verbs and exit codes)
cargo run -p baud-cli -- session list
# The Linux app, on that server (needs GTK 4 and libadwaita dev files)
cargo run -p baud-gtk
# The Windows app (needs the .NET 10 SDK); the first line once, for the
# generator of its bindings
dotnet msbuild apps/windows -t:InstallBindgen
dotnet run --project apps/windows
# Render terminal output to a PNG offscreen (any GPU adapter, software ones
# such as Mesa's lavapipe included); options at the top of the example
cargo run -p baud-render --example render_png -- out.png

# libghostty-vt backend (needs Zig 0.17.x on PATH, see crates/vt/README.md).
# CI builds it with LIBGHOSTTY_VT_SYS_OPTIMIZE=ReleaseSafe; set it locally
# too, or Debug libghostty-vt makes the server tests take minutes.
# If zig itself crashes, run crates/vt/fetch-aro.sh first (see that README).
cargo clippy -p baud-vt --features ghostty --all-targets -- -D warnings
cargo test -p baud-vt --features ghostty
cargo clippy -p baud-server --features ghostty --all-targets -- -D warnings
cargo test -p baud-server --features ghostty
cargo clippy -p baud-client-core --features ghostty --all-targets -- -D warnings
cargo test -p baud-client-core --features ghostty

# Linux dogfood artifacts (static musl binaries, deb, rpm, SBOMs) into
# target/dist; needs Zig, cargo-zigbuild, cargo-cyclonedx and nfpm (see
# packaging/linux/README.md)
packaging/linux/build.sh x86_64
packaging/linux/smoke-test.sh target/x86_64-unknown-linux-musl/release
# The app's packages (natively, on Ubuntu 24.04), then all of them as a
# person would install them
packaging/linux/build-gtk.sh
docker run --rm -v "$PWD:/src:ro" -w /src ubuntu:24.04 packaging/linux/install-test.sh target/dist
```

CI is one workflow, `.github/workflows/ci.yml`, for every PR and every push
to `main`. A `changes` job diffs the PR against its base and runs only the
jobs whose paths changed. On Linux: `server`, `core` and `netsim` (each runs
`cargo xtask ci <target>`), `render` (`cargo xtask ci render` with Mesa's
lavapipe for a GPU and `BAUD_REQUIRE_GPU` set, so its GPU tests fail
rather than skip without an adapter, on `crates/render/**` and
`crates/vt/**`), `linux` (`cargo xtask ci linux` on Ubuntu 24.04's GTK
and libadwaita, the oldest the app supports, with lavapipe the same way,
on `apps/linux/**` and the crates it depends on), `vt-ghostty` (the six ghostty commands above,
on `crates/vt/**`, `crates/server/**`, `crates/client-core/**`,
`crates/proto/**`, `crates/osc/**`, `crates/auth/**`,
`crates/private-file/**` and `crates/transport/**`), `xtask` (clippy and
tests for xtask itself) and `fuzz` (each cargo-fuzz target in
`crates/auth/fuzz` for 10 minutes on a pinned nightly, on `crates/auth/**`
and `crates/private-file/**`). On macOS: `macos` (`cargo xtask ci server`, `cargo xtask
ci core` and `cargo xtask ci render`, each on its own target's paths) and `vt-ghostty-macos` (the same
six ghostty commands, on the same paths). On Windows: `windows` (the same
three targets as `macos`; the daemon, the CLI and their tests are Unix only
and build to nothing there) and `windows-app` (builds the WinUI 3 app, on
`apps/windows/**`, `crates/ffi/**` and the crates that depends on). On
FreeBSD: `freebsd` runs
`cargo xtask ci server` in a FreeBSD VM (`vmactions/freebsd-vm`) on the
server's paths, with `--features baud-server/ghostty`, then `cargo test -p
baud-vt --features ghostty`: the server builds on libghostty-vt there too,
with Zig 0.17.1 from ziglang.org. netsim runs on Linux only; its job also
runs on server, proto, osc, auth, private-file, transport and vt changes, for
the real server's sync gate. `dist` calls the reusable `dist.yml` on
`packaging/linux/**`, `packaging/systemd/**`, `apps/linux/data/**` and the dist
and release workflows: it builds the Linux dogfood artifacts, the app's
included, for x86_64 and aarch64 (each on its own native runner), uploads
them, and installs, upgrades and smoke-tests the packages in Ubuntu, Debian
and Fedora containers. `release.yml` runs on
a `server-v*` tag: `dist.yml` again, then keyless Sigstore signatures
(cosign), `SHA256SUMS` and a GitHub prerelease (see
`packaging/linux/README.md`).

A target's paths are its crates, the workspace crates they depend on, and the
shared files (`.gitattributes`, `Cargo.toml`, `Cargo.lock`,
`rust-toolchain.toml`, `.cargo/`, `crates/xtask/`, the workflow). When a crate
gains a path dependency on another workspace crate, update the patterns in the
`changes` job. A push to `main` runs everything. Run the matching
`cargo xtask ci <target>` before pushing.

The `ci-ok` job is the one to make a required check in branch protection: it
always runs, fails if any other job failed or was cancelled, and passes when
they succeeded or were skipped. Add every new job to its `needs`.
