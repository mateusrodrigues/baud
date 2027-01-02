#!/bin/sh
# Builds the Linux app's packages for this machine's architecture: baud-gtk
# on libghostty-vt as a deb and an rpm, with its desktop entry, icons and
# AppStream metadata, and a CycloneDX SBOM. Everything lands in target/dist/,
# next to what build.sh makes. See README.md for what it needs.
#
#   packaging/linux/build-gtk.sh [x86_64|aarch64]
#
# The app links the system's GTK and libadwaita, so it is built natively, and
# on the oldest distribution it is for: Ubuntu 24.04. BAUD_VERSION sets the
# version, as for build.sh.
set -eu

arch=${1:-$(uname -m)}
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
# shellcheck source=packaging/linux/common.sh
. packaging/linux/common.sh
[ "$arch" = "$(uname -m)" ] || die "baud-gtk can't be cross-compiled: build it on $arch"
need zig nfpm cargo-cyclonedx readelf strip desktop-file-validate appstreamcli
target=$(rustc -vV | sed -n 's/^host: //p')

# The newest glibc the binary may ask for: Ubuntu 24.04's, as nfpm-gtk.yaml
# says in the packages.
max_glibc=2.39

id=io.github.mateusrodrigues.Baud
data=apps/linux/data
desktop-file-validate "$data/$id.desktop"
appstreamcli validate --no-net "$data/$id.metainfo.xml"

features=baud-gtk/ghostty
echo "==> building baud-gtk $version for $target"
cargo build --release --locked -p baud-gtk --features "$features"

dist=target/dist
stage=$dist/stage-gtk
rm -rf "$stage"
mkdir -p "$stage"
strip --strip-debug -o "$stage/baud-gtk" target/release/baud-gtk

# Every library must be in a package nfpm-gtk.yaml depends on.
for lib in $(readelf -dW "$stage/baud-gtk" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p'); do
	case $lib in
	libgtk-4.so.1 | libadwaita-1.so.0) ;;
	# What GTK itself depends on.
	libgio-2.0.so.0 | libgobject-2.0.so.0 | libglib-2.0.so.0 | \
		libgdk_pixbuf-2.0.so.0 | libgraphene-1.0.so.0 | libcairo.so.2 | \
		libcairo-gobject.so.2 | libpango-1.0.so.0 | libpangocairo-1.0.so.0) ;;
	libc.so.6 | libm.so.6 | libgcc_s.so.1 | ld-linux-*.so.*) ;;
	*) die "baud-gtk links $lib: add its package to nfpm-gtk.yaml, and it here" ;;
	esac
done
glibc=$(readelf -VW "$stage/baud-gtk" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -n 1)
[ "$(printf '%s\n' "$glibc" "$max_glibc" | sort -V | tail -n 1)" = "$max_glibc" ] ||
	die "baud-gtk needs glibc $glibc; build it on Ubuntu 24.04 (glibc $max_glibc)"

cp "$data/$id.desktop" "$data/$id.metainfo.xml" \
	"$data/icons/scalable/apps/$id.svg" "$data/icons/symbolic/apps/$id-symbolic.svg" \
	LICENSE "$stage/"
cp apps/linux/README.md "$stage/README.md"
packages baud-gtk nfpm-gtk.yaml

# As build.sh's: every crate linked in, but not what Zig builds into
# libghostty-vt, nor the system's GTK.
echo "==> SBOM"
cargo cyclonedx --manifest-path Cargo.toml --target "$target" --features "$features" \
	--describe binaries --format json --spec-version 1.5 -q
mv apps/linux/baud-gtk_bin.cdx.json "$dist/baud-gtk-$version-$target.cdx.json"
find crates apps -name '*.cdx.json' -delete

rm -rf "$stage"
echo "==> done:"
ls -l "$dist"
