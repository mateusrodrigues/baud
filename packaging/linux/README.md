# Linux dogfood builds

Two packages, each as a deb and an rpm, for x86_64 and aarch64:

- **`baud`**: `baud-server` and `baud` on libghostty-vt, as static musl
  builds that run on any distribution. Also as a tarball.
- **`baud-gtk`**: the [Linux app](../../apps/linux), with its launcher entry
  and icon. It uses the system's GTK and libadwaita, so it needs Ubuntu 24.04,
  Debian 13, Fedora 40 or anything newer. It recommends `baud` but doesn't
  require it: it can show only other computers' sessions.

They're for using Baud day to day before there is a real release: CI builds
them, and a `server-v*` tag publishes them, signed, as a GitHub prerelease.
The full release pipeline (approval environments, reproducible builds,
package repositories, other platforms) is still to come (#83, #84).

| File | What it is |
|---|---|
| `build.sh` | Builds the server and `baud` for one architecture into `target/dist/` |
| `build-gtk.sh` | Builds the app for this machine's architecture, into the same place |
| `common.sh` | What the two share: the version, and running nfpm |
| `nfpm.yaml`, `nfpm-gtk.yaml` | The deb and rpm recipes ([nfpm](https://nfpm.goreleaser.com)) of `baud` and `baud-gtk`, filled in by the build scripts |
| `smoke-test.sh` | Starts a built server in a temporary directory, runs a program in a block through `baud`, and checks its output and exit status |
| `smoke-test-gtk.sh` | Opens the installed app on the installed server, and checks that its session outlives it |
| `install-test.sh` | In a clean container: installs the packages, upgrading an older build, runs both smoke tests and removes them |

## What a build makes

For each architecture (`x86_64`, `aarch64`), in `target/dist/`, from
`build.sh`:

- `baud-VERSION-ARCH-unknown-linux-musl.tar.gz`: `baud-server`, `baud`, the
  license, the README, and the systemd user units with their README.
- `baud_VERSION_DEBARCH.deb` and `baud-VERSION.ARCH.rpm` (`amd64` or
  `arm64` for the deb, as Debian names them): the binaries in
  `/usr/bin`, the user units in `/usr/lib/systemd/user`, docs in
  `/usr/share/doc/baud`. Nothing is enabled on install.
- `baud-server-VERSION-TARGET.cdx.json` and `baud-VERSION-TARGET.cdx.json`:
  CycloneDX 1.5 SBOMs.

And from `build-gtk.sh`:

- `baud-gtk_VERSION_DEBARCH.deb` and `baud-gtk-VERSION.ARCH.rpm`:
  `/usr/bin/baud-gtk`, its desktop entry, icons and AppStream metadata.
- `baud-gtk-VERSION-TARGET.cdx.json`: its SBOM.

The version is the tag's, or for any other build the crates' with the commit's
time (UTC) and hash, such as `0.1.0-git.20270102011516.g339eb41a`. In the
packages that is `0.1.0~git.…`, so apt and dnf see a later commit as an
upgrade, and `0.1.0` as an upgrade over them all. A `dogfood` prerelease of
the same version sorts before every such build.

The server and `baud` are static: no program interpreter, no shared
libraries, so they run on any distribution and libc. `build.sh` checks that
with `readelf`. `build-gtk.sh` checks that the app links nothing its package
doesn't depend on, and asks for no newer glibc than Ubuntu 24.04's. All three
link libghostty-vt built in Zig's `ReleaseSafe` mode, the mode CI tests it in,
which keeps Zig's safety checks.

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
sudo apt install ./baud_*.deb ./baud-gtk_*.deb        # Debian, Ubuntu
sudo dnf install ./baud-[0-9]*.rpm ./baud-gtk-*.rpm   # Fedora (see below)
# on a server, without a desktop: only baud_*.deb or baud-[0-9]*.rpm
# or, anywhere: put baud and baud-server from the tarball on your PATH, and
# the units in ~/.config/systemd/user (see ../systemd/README.md for
# ExecStart when the binary isn't in /usr/bin)
```

The rpm has no OpenPGP signature (that needs a signing key, which the full
release pipeline will hold): dnf installs it with a warning, and plain
`rpm -i` on recent Fedora refuses it without `--nosignature`. The Sigstore
bundle is what vouches for it.

Have the server start for your user on the first connection, once per
account:

```sh
systemctl --user daemon-reload
systemctl --user enable --now baud-server.socket
baud session list
```

Then open Baud from the app menu, or run `baud-gtk`. If you made a launcher
entry for a build from source, remove it, or it hides the package's:
`rm ~/.local/share/applications/io.github.mateusrodrigues.Baud.desktop`.

To keep the server (and your terminals) running after you log out, turn on linger:
see [`../systemd/README.md`](../systemd/README.md).

## Installing the latest build of `main`

Every push to `main` also builds these files, unsigned: they're the
`dist-x86_64` and `dist-gtk-x86_64` artifacts of that commit's `ci` run (and
the same for `aarch64`), kept for 14 days. With the
[GitHub CLI](https://cli.github.com), signed in:

```sh
run=$(gh run list -R mateusrodrigues/baud -w ci -b main -s success -L 1 --json databaseId -q '.[0].databaseId')
dir=$(mktemp -d)
gh run download "$run" -R mateusrodrigues/baud -p 'dist-*x86_64' -D "$dir"
chmod 755 "$dir"   # so that apt's own user can read them
sudo apt install "$dir"/*/baud_*.deb "$dir"/*/baud-gtk_*.deb
```

The same commands later upgrade to a newer build. An upgrade leaves a running
server alone, and its programs with it: it is the old version until
`systemctl --user restart baud-server`, which ends them. Close the app's
windows and open it again to use the new one.

Builds from before the version had the commit in it are all `0.1.0`, which
sorts after these: over one of those, apt asks before it "downgrades".

## Publishing a prerelease

Push a tag `server-v<version>`, where the version's part before any suffix
is the one in the `Cargo.toml` of `crates/server`, `crates/cli` and
`apps/linux` (which must agree):

```sh
git tag -a server-v0.1.0-dogfood.1 -m "Linux dogfood build"
git push origin server-v0.1.0-dogfood.1
```

`.github/workflows/release.yml` builds and tests both architectures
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

For the app, on the architecture it is for and on Ubuntu 24.04 (a newer
distribution's glibc is refused):

- Rust, Zig, cargo-cyclonedx, nfpm and binutils, as above
- `sudo apt install libgtk-4-dev libadwaita-1-dev desktop-file-utils appstream`

```sh
packaging/linux/build.sh x86_64
packaging/linux/build-gtk.sh
packaging/linux/smoke-test.sh target/x86_64-unknown-linux-musl/release
BAUD_VERSION=0.1.0-dogfood.1 packaging/linux/build.sh aarch64
# What was built, as a person would install it
docker run --rm -v "$PWD:/src:ro" -w /src ubuntu:24.04 \
  packaging/linux/install-test.sh target/dist
```

A cold build takes several minutes per architecture, most of it Zig
building libghostty-vt. CI pins the same tool versions in `dist.yml`; bump
them in both places.
