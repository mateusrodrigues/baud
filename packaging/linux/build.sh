#!/bin/sh
# Builds Baud's Linux dogfood artifacts for one architecture: static musl
# baud-server and baud on libghostty-vt, a tarball of them, deb and rpm
# packages, and a CycloneDX SBOM per binary. Everything lands in
# target/dist/. See README.md for what it needs.
#
#   packaging/linux/build.sh x86_64|aarch64
#
# BAUD_VERSION sets the version (default: the crates', with the commit's time
# and hash, see common.sh). A prerelease suffix is fine (0.1.0-dogfood.1),
# but the part before it must be the version the crates carry, so a tag can't
# ship under a version the binaries don't report.
set -eu

arch=${1:-}
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
# shellcheck source=packaging/linux/common.sh
. packaging/linux/common.sh
need cargo-zigbuild zig nfpm cargo-cyclonedx readelf
target=$arch-unknown-linux-musl

# One cargo invocation for both binaries, so baud-vt is built once, with the
# ghostty backend (it takes over from the alacritty fallback when both are
# on). cargo-zigbuild links with Zig's musl, which makes static executables
# for both architectures without a musl cross toolchain, and compiles the C
# in aws-lc-sys with it too.
features=baud-server/ghostty,baud-client-core/ghostty
echo "==> building $version for $target"
cargo zigbuild --release --locked --target "$target" \
	-p baud-server -p baud-cli --features "$features"

bin=target/$target/release
for b in baud-server baud; do
	# No program interpreter and no shared libraries: runs on any Linux
	# kernel of the architecture, whatever its libc.
	if readelf -lW "$bin/$b" | grep -q INTERP ||
		readelf -dW "$bin/$b" | grep -q NEEDED; then
		readelf -lW -dW "$bin/$b" >&2
		die "$b is not a static executable"
	fi
done

dist=target/dist
name=baud-$version-$target
stage=$dist/stage/$name
rm -rf "$stage"
mkdir -p "$stage/systemd" "$dist"
cp "$bin/baud-server" "$bin/baud" "$stage/"
cp LICENSE README.md "$stage/"
cp packaging/systemd/baud-server.service packaging/systemd/baud-server.socket \
	packaging/systemd/README.md "$stage/systemd/"

echo "==> $dist/$name.tar.gz"
tar -C "$dist/stage" --sort=name --owner=0 --group=0 --numeric-owner \
	--mtime="@$SOURCE_DATE_EPOCH" -cf - "$name" | gzip -9n >"$dist/$name.tar.gz"

packages baud nfpm.yaml

# SBOMs from Cargo's view of each binary for this target and these features.
# They list every crate linked in, but not what Zig builds into
# libghostty-vt (ghostty's own Zig and C dependencies): see README.md.
# cargo-cyclonedx writes one file per workspace program and C library next to
# its Cargo.toml; keep the two we ship and drop the rest.
echo "==> SBOMs"
cargo cyclonedx --manifest-path Cargo.toml --target "$target" --features "$features" \
	--describe binaries --format json --spec-version 1.5 -q
mv crates/server/baud-server_bin.cdx.json "$dist/baud-server-$version-$target.cdx.json"
mv crates/cli/baud_bin.cdx.json "$dist/baud-$version-$target.cdx.json"
find crates apps -name '*.cdx.json' -delete

rm -rf "$dist/stage"
echo "==> done:"
ls -l "$dist"
