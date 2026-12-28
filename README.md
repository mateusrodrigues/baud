# Baud

Baud is an open-source (MIT) terminal and multiplexer. A server keeps your
terminals alive, and native clients on Linux, macOS, Windows, iOS/iPadOS and
Android pick them up where you left off. The server and a shared client core are
written in Rust on libghostty-vt, with a native UI shell per platform. Baud is
in early development and not yet usable; Linux ships first.

## Layout

| Path | Contents |
|---|---|
| `crates/server` | `baud-server`: server daemon |
| `crates/client-core` | `baud-client-core`: client logic shared by every shell |
| `crates/proto` | `baud-proto`: wire protocol types |
| `crates/auth` | `baud-auth`: device keys, pairing and access scopes |
| `crates/ffi` | `baud-ffi`: bindings for native shells |
| `crates/cli` | `baud-cli`: the `baud` command |
| `crates/render` | `baud-render`: the terminal renderer (wgpu, text shaping, font discovery) ([README](crates/render/README.md)) |
| `crates/netsim` | `baud-netsim`: network simulator and sync protocol bench ([README](crates/netsim/README.md)) |
| `apps/` | Native UI shells: [Linux](apps/linux), [macOS and iOS](apps/macos-ios), [Android](apps/android), [Windows](apps/windows) |
| `design/` | Design tokens and terminal themes |
| `spec/` | Wire protocol and OSC 7501/7577 documentation, test vectors |
| `packaging/` | Build recipes (distro packaging lives in separate repos) |

## Building

Rust stable is pinned in `rust-toolchain.toml`.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Sync protocol CI gate (LAN and 3G, about 1-2 min)
cargo run --release -p baud-netsim --example sync_bench -- --gate
# Full suite (~15 min)
cargo run --release -p baud-netsim --example sync_bench
# Subset
cargo run --release -p baud-netsim --example sync_bench -- --only lan,3g --scenario typing,interrupt,mixed
```

Static Linux builds for trying Baud (tarball, deb, rpm), how to verify their
signatures, and how to build them yourself: [packaging/linux](packaging/linux).

## License

[MIT](LICENSE)
