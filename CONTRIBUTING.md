# Contributing to Baud

Thanks for your interest in Baud. The project is in early development: most
crates are still stubs and the design is moving quickly, so open an issue to
discuss anything larger than a small fix before you write it.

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

A Cargo workspace (edition 2024, resolver 3); every crate lives in `crates/`.

| Path | Contents |
|---|---|
| `crates/server` | `baud-server`: server daemon, including the PTY layer |
| `crates/client-core` | `baud-client-core`: client logic shared by every native shell |
| `crates/proto` | `baud-proto`: wire protocol types |
| `crates/auth` | `baud-auth`: device keys, pairing and access scopes |
| `crates/ffi` | `baud-ffi`: bindings that expose the client core to native shells |
| `crates/cli` | `baud-cli`: the `baud` binary |
| `crates/vt` | `baud-vt`: the terminal engine (libghostty-vt, with an `alacritty_terminal` fallback) ([README](crates/vt/README.md)) |
| `crates/render` | `baud-render`: the terminal renderer every shell embeds: wgpu, text shaping, font discovery ([README](crates/render/README.md)) |
| `crates/netsim` | `baud-netsim`: network simulator and the sync protocol bench ([README](crates/netsim/README.md)) |
| `crates/xtask` | `xtask`: the `cargo xtask` task runner |
| `apps/` | Native UI shells: `linux/` (GTK4/libadwaita), `macos-ios/` (SwiftUI), `android/` (Compose), `windows/` (WinUI 3) |
| `design/` | Design tokens and terminal themes, generated per platform |
| `spec/` | Wire protocol and OSC 7501/7577 docs, test vectors |
| `packaging/` | Build recipes only |

The mobile push relay and distro packaging live in separate repositories.

## Building and testing

Rust stable is pinned in `rust-toolchain.toml`; rustup picks it up.

`cargo xtask` runs the project's tasks per target. `cargo xtask --help`
lists them.

```sh
# Commands: build | test | fmt [--check] | lint | ci
# Targets:  server | core | netsim | all (default)
cargo xtask ci server      # exactly what CI runs for the server target
cargo xtask lint core      # clippy, warnings denied
cargo xtask fmt            # format the workspace
```

`cargo xtask ci <target>` runs `fmt --check` on the whole workspace, then
clippy with `-D warnings`, then the tests, then the target's extra gates. Run
the matching target before you push.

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

## CI

CI is one workflow, [`.github/workflows/ci.yml`](.github/workflows/ci.yml),
on Linux, for every pull request and every push to `main`. A `changes` job
diffs the pull request against its base and runs only the jobs whose paths
changed:

| Job | Runs | When these change |
|---|---|---|
| `server` | `cargo xtask ci server` | `crates/{server,proto,auth,cli}/` |
| `core` | `cargo xtask ci core` | `crates/{client-core,ffi,vt,proto}/` |
| `netsim` | `cargo xtask ci netsim` | `crates/netsim/` |
| `vt-ghostty` | the two ghostty commands above | `crates/vt/` |
| `xtask` | clippy and tests for xtask | `crates/xtask/` |

Changes to the shared files (`Cargo.toml`, `Cargo.lock`,
`rust-toolchain.toml`, `.cargo/`, `crates/xtask/` and the workflow) run every
job, and so does a push to `main`. The workflow file is the source of truth
for these patterns.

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
  `spec/`, `crates/netsim/results.md`) when the change affects them.
- Changes to the wire protocol or OSC handling should update `spec/` and its
  test vectors in the same pull request.
- Report security problems privately, as described in
  [SECURITY.md](SECURITY.md), not in a public issue or pull request.

## License

Baud is licensed under the [MIT License](LICENSE). By submitting a
contribution, you agree that it is licensed under the same terms, and that
you have the right to submit it under them.
