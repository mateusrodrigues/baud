# Contributing to Baud

Thanks for your interest in Baud. The project is in early development and the
design still moves, so open an issue to discuss anything larger than a small
fix before you write it.

To find something to work on, look at the
[open issues](https://github.com/mateusrodrigues/baud/issues) and
[milestones](https://github.com/mateusrodrigues/baud/milestones). Labels say
which part an issue is about (`area:`, `client:`, `os:`). Say on the issue
that you are taking it, so two people don't write the same thing.

## Design decisions

Baud's scope, architecture and design decisions come from the maintainer's
project plan. Issues and pull requests here are expected to follow it. If you
want to change a decision (a protocol detail, a dependency, a platform
choice), open an issue that says what you'd change and why; please don't
settle it inside an unrelated pull request. When an issue, the code and a
decision disagree, point out the conflict rather than picking one.

These constraints are fixed:

- OSC 7501 and OSC 7577 are implemented to spec.
- No network listener without key authentication.
- Resume trust rules are default-deny.
- A session is never resumed as root.

## Repository layout

A Cargo workspace (edition 2024, resolver 3). Every crate lives in `crates/`,
except the Linux app in `apps/linux`.

| Path | Contents |
|---|---|
| `crates/server` | `baud-server`: the server daemon: PTYs, sessions, persistence, the listeners, program resume |
| `crates/client-core` | `baud-client-core`: client logic shared by every native app |
| `crates/render` | `baud-render`: the terminal renderer every app embeds ([README](crates/render/README.md)) |
| `crates/vt` | `baud-vt`: the terminal engine: libghostty-vt, with an `alacritty_terminal` fallback ([README](crates/vt/README.md)) |
| `crates/proto` | `baud-proto`: wire protocol types |
| `crates/osc` | `baud-osc`: parsers for OSC 7501 (program status), OSC 7577 (program resume) and others |
| `crates/auth` | `baud-auth`: device keys, pairing and access scopes |
| `crates/transport` | `baud-transport`: QUIC and TLS 1.3 with pinned keys |
| `crates/cli` | `baud-cli`: the `baud` command ([README](crates/cli/README.md)) |
| `crates/ffi` | `baud-ffi`: bindings that expose the client core to native apps (a stub so far) |
| `crates/netsim` | `baud-netsim`: network simulator and sync protocol bench ([README](crates/netsim/README.md)) |
| `crates/xtask` | `xtask`: the `cargo xtask` task runner |
| `apps/linux` | `baud-gtk`: the GTK 4 and libadwaita app ([README](apps/linux/README.md)) |
| `apps/` | Places for the other apps: `macos-ios/` (SwiftUI), `android/` (Compose), `windows/` (WinUI 3) |
| `design/` | Design tokens and terminal themes |
| `docs/` | Proposals, and the README's images |
| `spec/` | Wire protocol and OSC 7501/7577 docs, test vectors |
| `packaging/` | Build recipes and service units |

The mobile push relay and distro packaging live in separate repositories.

## Building and testing

The [README](README.md#build-and-run) has what to install and how to run Baud.
`rust-toolchain.toml` asks for Rust stable; rustup picks it up.

`cargo xtask` runs the project's tasks per target. `cargo xtask --help`
lists them.

```sh
# Commands: build | test | fmt [--check] | lint | ci
# Targets:  server | core | render | linux | netsim | all (default)
cargo xtask ci server      # exactly what CI runs for the server target
cargo xtask lint core      # clippy, warnings denied
cargo xtask fmt            # format the workspace
```

`cargo xtask ci <target>` runs `fmt --check` on the whole workspace, then
clippy with `-D warnings`, then the tests, then the target's extra gates. Run
the matching target before you push. `linux`, and so `all` on Linux, needs the
GTK 4 and libadwaita development files. The drawing tests of `render` and
`linux` skip without a GPU adapter; Mesa's lavapipe (`mesa-vulkan-drivers` on
Debian, Ubuntu and Fedora) is enough to run them.

### Sync protocol bench

`crates/netsim` simulates delay, jitter, loss and bandwidth caps in user
space (no root needed). `cargo xtask ci netsim` includes the gate.

```sh
# CI gate (LAN and 3G, about 1-2 min)
cargo run --release -p baud-netsim --example sync_bench -- --gate
# Full suite (~15 min); update crates/netsim/results.md if the numbers change
cargo run --release -p baud-netsim --example sync_bench
# A subset
cargo run --release -p baud-netsim --example sync_bench -- --only lan,3g --scenario typing,interrupt,mixed
```

### libghostty-vt backend

`baud-vt` builds its default `alacritty_terminal` backend without extra
tools. The libghostty-vt backend (feature `ghostty`) needs Zig 0.17.x on
`PATH`; see [`crates/vt/README.md`](crates/vt/README.md).

```sh
cargo clippy -p baud-vt --features ghostty --all-targets -- -D warnings
cargo test -p baud-vt --features ghostty
```

CI runs the same two commands for `baud-server` and `baud-client-core`. Set
`LIBGHOSTTY_VT_SYS_OPTIMIZE=ReleaseSafe` as CI does, or the server's tests
take minutes.

## CI

CI is one workflow, [`.github/workflows/ci.yml`](.github/workflows/ci.yml),
for every pull request and every push to `main`. A `changes` job diffs the
pull request against its base and runs only the jobs whose paths changed:

| Job | Runs |
|---|---|
| `server`, `core`, `render`, `linux`, `netsim` | `cargo xtask ci <target>` on Linux |
| `macos` | the `server`, `core` and `render` targets on macOS |
| `freebsd` | the `server` target and `baud-vt`'s tests on FreeBSD, with libghostty-vt |
| `vt-ghostty`, `vt-ghostty-macos` | clippy and tests with the `ghostty` feature |
| `xtask` | clippy and tests for xtask |
| `fuzz` | `baud-auth`'s fuzz targets, 10 minutes each |
| `dist` | the Linux packages, built and smoke-tested |

Changes to the shared files (`Cargo.toml`, `Cargo.lock`,
`rust-toolchain.toml`, `.cargo/`, `crates/xtask/` and the workflow) run every
job, and so does a push to `main`. The workflow file is the source of truth
for which paths run what.

- If your change adds a path dependency from one workspace crate on another,
  add the dependency's directory to the dependent target's pattern in the
  `changes` job.
- If you add a job, add it to the `needs` of `ci-ok`. `ci-ok` is the required
  check: it fails if any job failed or was cancelled, and passes when every
  job succeeded or was skipped.

## Commits and pull requests

- Branch from `main` and keep each pull request to one change. Split
  unrelated fixes and refactors into their own pull requests.
- Write commit subjects in the imperative mood, without a trailing period
  ("Add the PTY layer to baud-server"), with a body that says why when it
  isn't obvious.
- Reference the issue a pull request addresses (`Fixes #123`).
- Keep CI green: run `cargo xtask ci <target>` for what you touched. Don't
  skip, disable or loosen tests or lints to get a green run.
- Add or update tests with behavior changes, and update docs (READMEs,
  `spec/`, `crates/netsim/results.md`) when the change affects them. The
  README's status table and screenshots count too.
- Changes to the wire protocol or OSC handling should update `spec/` and its
  test vectors in the same pull request.
- Report security problems privately, as described in
  [SECURITY.md](SECURITY.md), not in a public issue or pull request.

## License

Baud is licensed under the [MIT License](LICENSE). By submitting a
contribution, you agree that it is licensed under the same terms, and that
you have the right to submit it under them.
