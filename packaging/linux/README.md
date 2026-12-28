# Linux dogfood builds

Static musl builds of `baud-server` and `baud` on libghostty-vt, packaged as
a tarball, a deb and an rpm, for x86_64 and aarch64. They're for using Baud
day to day before there is a real release: CI builds them, and a
`server-v*` tag publishes them, signed, as a GitHub prerelease. The full
release pipeline (approval environments, reproducible builds, package
repositories, other platforms) is still to come (#83, #84).

| File | What it is |
|---|---|
| `build.sh` | Builds everything for one architecture into `target/dist/` |
| `nfpm.yaml` | The deb and rpm recipe ([nfpm](https://nfpm.goreleaser.com)), filled in by `build.sh` |
| `smoke-test.sh` | Starts a built server in a temporary directory, runs a program in a block through `baud`, and checks its output and exit status |

## What a build makes

For each architecture (`x86_64`, `aarch64`), in `target/dist/`:

- `baud-VERSION-ARCH-unknown-linux-musl.tar.gz`: `baud-server`, `baud`, the
  license, the README, and the systemd user units with their README.
- `baud_VERSION_DEBARCH.deb` and `baud-VERSION.ARCH.rpm` (`amd64` or
  `arm64` for the deb, as Debian names them): the binaries in
  `/usr/bin`, the user units in `/usr/lib/systemd/user`, docs in
  `/usr/share/doc/baud`. Nothing is enabled on install.
- `baud-server-VERSION-TARGET.cdx.json` and `baud-VERSION-TARGET.cdx.json`:
  CycloneDX 1.5 SBOMs.

The binaries are static: no program interpreter, no shared libraries, so
they run on any distribution and libc. `build.sh` checks that with
`readelf`. They link libghostty-vt built in Zig's `ReleaseSafe` mode, the
mode CI tests it in, which keeps Zig's safety checks.

The SBOMs come from Cargo's dependency graph for that target and those
features. They list every Rust crate linked in (the `alacritty_terminal`
fallback too, which is compiled in but unused), and `libghostty-vt-sys`, but
not what Zig builds into libghostty-vt: ghostty itself at the commit pinned
in `crates/vt/Cargo.toml` and its Zig and C packages.

## Installing a release

Download the files for your architecture from the prerelease, with
`SHA256SUMS` and the `.sigstore.json` bundle of each file you'll use, and
verify them with [cosign](https://docs.sigstore.dev/cosign/system_config/installation/)
3.x (the bundles are Sigstore's protobuf bundle format, which cosign 2.x
reads only with `--new-bundle-format`). The signature must come from this repository's release
workflow at the tag you downloaded:

```sh
TAG=server-v0.1.0-dogfood.1   # the release's tag
FILE=baud_0.1.0-dogfood.1_amd64.deb
cosign verify-blob --bundle "$FILE.sigstore.json" \
  --certificate-identity "https://github.com/mateusrodrigues/baud/.github/workflows/release.yml@refs/tags/$TAG" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  "$FILE"
```

Then install it:

```sh
sudo apt install ./baud_*.deb       # Debian, Ubuntu
sudo dnf install ./baud-*.rpm       # Fedora, RHEL and the like (see below)
# or, anywhere: put baud and baud-server from the tarball on your PATH, and
# the units in ~/.config/systemd/user (see ../systemd/README.md for
# ExecStart when the binary isn't in /usr/bin)
```

The rpm has no OpenPGP signature (that needs a signing key, which the full
release pipeline will hold): dnf installs it with a warning, and plain
`rpm -i` on recent Fedora refuses it without `--nosignature`. The Sigstore
bundle is what vouches for it.

And start the server for your user, on the first connection:

```sh
systemctl --user daemon-reload
systemctl --user enable --now baud-server.socket
baud session list
```

To keep it (and your terminals) running after you log out, turn on linger:
see [`../systemd/README.md`](../systemd/README.md).

Every push to `main` also builds these files, unsigned: they're the
`dist-x86_64` and `dist-aarch64` artifacts of that commit's `ci` run, kept
for 14 days.

## Publishing a prerelease

Push a tag `server-v<version>`, where the version's part before any suffix
is the one in `crates/server/Cargo.toml` and `crates/cli/Cargo.toml` (which
must agree):

```sh
git tag -a server-v0.1.0-dogfood.1 -m "Linux dogfood build"
git push origin server-v0.1.0-dogfood.1
```

`.github/workflows/release.yml` builds and smoke-tests both architectures
(through `dist.yml`), signs every file with keyless Sigstore (cosign and
GitHub's OIDC token: there's no key or secret to keep), writes
`SHA256SUMS`, and publishes them all as a GitHub prerelease. Each signature
is recorded in Sigstore's public transparency log, naming the repository,
workflow and tag.

## Building locally

On Linux, x86_64 or aarch64, either architecture from either:

- Rust (the toolchain in `rust-toolchain.toml`) with the musl target:
  `rustup target add x86_64-unknown-linux-musl` (or `aarch64-…`)
- Zig 0.17.x on `PATH` (see `crates/vt/README.md`); `cargo-zigbuild` links
  with it, so no musl cross toolchain is needed
- `cargo install cargo-zigbuild --version 0.25.1 --locked`
- `cargo install cargo-cyclonedx --version 0.5.10 --locked`
- [nfpm](https://github.com/goreleaser/nfpm/releases) 2.49.2 on `PATH`
- `readelf` (binutils), `tar`, `gzip`, `git`

```sh
packaging/linux/build.sh x86_64
packaging/linux/smoke-test.sh target/x86_64-unknown-linux-musl/release
BAUD_VERSION=0.1.0-dogfood.1 packaging/linux/build.sh aarch64
```

A cold build takes several minutes per architecture, most of it Zig
building libghostty-vt. CI pins the same tool versions in `dist.yml`; bump
them in both places.
