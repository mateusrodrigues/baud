# shellcheck shell=sh
# What build.sh and build-gtk.sh share. Sourced from the repository's root,
# with $arch set; sets $pkg_arch, $version and SOURCE_DATE_EPOCH.

die() {
	echo "${0##*/}: $*" >&2
	exit 1
}

case $arch in
x86_64) pkg_arch=amd64 ;;
aarch64) pkg_arch=arm64 ;;
*) die "usage: ${0##*/} x86_64|aarch64" ;;
esac

need() {
	for tool in "$@"; do
		command -v "$tool" >/dev/null || die "$tool not found on PATH (see packaging/linux/README.md)"
	done
}

crate_version() {
	# path+file:///.../crates/server#baud-server@0.1.0, or ...#0.1.0. Not a
	# pipeline: sh has no pipefail, so a failed pkgid would pass as "".
	id=$(cargo pkgid --offline -p "$1")
	printf '%s\n' "${id##*[#@]}"
}

# Timestamps inside the tarball and packages: the last commit's, so two
# builds of one commit differ only where the compilers do.
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}
export SOURCE_DATE_EPOCH

# The packages are released together, so the crates have one version.
base=$(crate_version baud-server)
for crate in baud-cli baud-gtk; do
	v=$(crate_version "$crate")
	[ "$v" = "$base" ] ||
		die "baud-server is $base but $crate is $v; release them with one version"
done

# Without BAUD_VERSION: 0.1.0-git.<the commit's time, UTC>.g<its hash>, which
# is 0.1.0~git... in the packages. A later commit's package upgrades an
# earlier one's, and 0.1.0 itself upgrades them all.
version=${BAUD_VERSION:-}
if [ -z "$version" ]; then
	commit=$(git rev-parse --short=8 HEAD)
	version=$base-git.$(date -u -d "@$SOURCE_DATE_EPOCH" +%Y%m%d%H%M%S).g$commit
fi
[ "${version%%[-+]*}" = "$base" ] ||
	die "version $version doesn't match the crates' $base"

# Ship what CI tests: Zig's ReleaseSafe keeps libghostty-vt's safety checks
# (a bad index stops the program rather than corrupting memory), and is the
# mode every ghostty CI job runs. Cargo's release profile would otherwise
# pick ReleaseFast.
export LIBGHOSTTY_VT_SYS_OPTIMIZE="${LIBGHOSTTY_VT_SYS_OPTIMIZE:-ReleaseSafe}"

# packages NAME RECIPE: the deb and the rpm of $stage, in $dist. File names
# with the version as tagged: nfpm's own would carry Debian's and Fedora's
# 0.1.0~dogfood.1, and GitHub renames release assets whose names have
# special characters, which would break SHA256SUMS. The package metadata
# keeps the ~. Those of an earlier version go, so that the directory has one
# of each to install.
packages() {
	rm -f "$dist/$1"_*"_$pkg_arch.deb" "$dist/$1"-[0-9]*".$arch.rpm"
	for pkg in "deb $1_${version}_$pkg_arch.deb" "rpm $1-$version.$arch.rpm"; do
		file=${pkg#* }
		echo "==> $dist/$file"
		(cd "$stage" && BAUD_VERSION=$version BAUD_ARCH=$pkg_arch \
			nfpm package --config "$root/packaging/linux/$2" --packager "${pkg%% *}" \
			--target "$root/$dist/$file")
	done
}
