#!/bin/sh
# Builds Baud's Linux dogfood artifacts for one architecture: static musl
# baud-server and baud on libghostty-vt, a tarball of them, deb and rpm
# packages, and a CycloneDX SBOM per binary. Everything lands in
# target/dist/. See README.md for what it needs.
#
#   packaging/linux/build.sh x86_64|aarch64
#
# BAUD_VERSION sets the version (default: baud-server's, from Cargo.toml).
# A prerelease suffix is fine (0.1.0-dogfood.1), but the part before it must
# be the version both crates carry, so a tag can't ship under a version the
# binaries don't report.
set -eu

die() {
	echo "build.sh: $*" >&2
	exit 1
}

arch=${1:-}
case $arch in
x86_64) pkg_arch=amd64 ;;
aarch64) pkg_arch=arm64 ;;
*) die "usage: build.sh x86_64|aarch64" ;;
esac
target=$arch-unknown-linux-musl

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

for tool in cargo-zigbuild zig nfpm cargo-cyclonedx readelf; do
	command -v "$tool" >/dev/null || die "$tool not found on PATH (see packaging/linux/README.md)"
done

crate_version() {
	# path+file:///.../crates/server#baud-server@0.1.0, or ...#0.1.0. Not a
	# pipeline: sh has no pipefail, so a failed pkgid would pass as "".
	id=$(cargo pkgid --offline -p "$1")
	printf '%s\n' "${id##*[#@]}"
}
server_version=$(crate_version baud-server)
cli_version=$(crate_version baud-cli)
[ "$server_version" = "$cli_version" ] ||
	die "baud-server is $server_version but baud-cli is $cli_version; release them with one version"
version=${BAUD_VERSION:-$server_version}
base=${version%%[-+]*}
[ "$base" = "$server_version" ] ||
	die "version $version doesn't match the crates' $server_version"

# Timestamps inside the tarball and packages: the last commit's, so two
# builds of one commit differ only where the compilers do.
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}
export SOURCE_DATE_EPOCH

# Ship what CI tests: Zig's ReleaseSafe keeps libghostty-vt's safety checks
# (a bad index stops the server rather than corrupting memory), and is the
# mode every ghostty CI job runs. Cargo's release profile would otherwise
# pick ReleaseFast.
export LIBGHOSTTY_VT_SYS_OPTIMIZE="${LIBGHOSTTY_VT_SYS_OPTIMIZE:-ReleaseSafe}"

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

# File names with the version as tagged: nfpm's own would carry Debian's and
# Fedora's 0.1.0~dogfood.1, and GitHub renames release assets whose names
# have special characters, which would break SHA256SUMS. The package
# metadata keeps the ~.
for pkg in "deb baud_${version}_$pkg_arch.deb" "rpm baud-$version.$arch.rpm"; do
	packager=${pkg%% *}
	file=${pkg#* }
	echo "==> $dist/$file"
	(cd "$stage" && BAUD_VERSION=$version BAUD_ARCH=$pkg_arch \
		nfpm package --config "$root/packaging/linux/nfpm.yaml" --packager "$packager" \
		--target "$root/$dist/$file")
done

# SBOMs from Cargo's view of each binary for this target and these features.
# They list every crate linked in, but not what Zig builds into
# libghostty-vt (ghostty's own Zig and C dependencies): see README.md.
# cargo-cyclonedx writes one file per workspace binary next to its
# Cargo.toml (the Linux app's too); keep the two we ship and drop the rest.
echo "==> SBOMs"
cargo cyclonedx --manifest-path Cargo.toml --target "$target" --features "$features" \
	--describe binaries --format json --spec-version 1.5 -q
mv crates/server/baud-server_bin.cdx.json "$dist/baud-server-$version-$target.cdx.json"
mv crates/cli/baud_bin.cdx.json "$dist/baud-$version-$target.cdx.json"
find crates apps -name '*_bin.cdx.json' -delete

rm -rf "$dist/stage"
echo "==> done:"
ls -l "$dist"
