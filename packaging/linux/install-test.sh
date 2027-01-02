#!/bin/sh
# Installs the packages in a directory as a person would, on a machine that
# may have nothing of Baud's yet: both with apt or dnf, upgrading an older
# build with apt, then runs the smoke tests on what is installed, and removes
# it. For a clean container, as root: it installs packages.
#
#   docker run --rm -v "$PWD:/src:ro" -w /src ubuntu:24.04 \
#     packaging/linux/install-test.sh target/dist
set -eu

die() {
	echo "install-test: $*" >&2
	exit 1
}

# Absolute: apt and dnf take a path without a / or ./ before it for a name.
dist=$(cd "${1:?usage: install-test.sh DIR}" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
. /etc/os-release
echo "==> $PRETTY_NAME"

if command -v apt-get >/dev/null; then
	export DEBIAN_FRONTEND=noninteractive
	apt-get update -q
	# The directory may have the packages of both architectures.
	arch=$(dpkg --print-architecture)
	set -- "$dist"/baud_*_"$arch".deb "$dist"/baud-gtk_*_"$arch".deb
	old=$(mktemp -d)
	chmod 755 "$old"
	for deb in "$@"; do
		name=$(dpkg-deb -f "$deb" Package)
		version=$(dpkg-deb -f "$deb" Version)
		# The same package from a commit a second older, or for a tag's
		# version, from something older than any.
		case $version in
		*~git.*)
			time=${version#*~git.}
			time=${time%%.*}
			older=${version%%~*}~git.$((time - 1)).gffffffff-1
			;;
		*) older=${version%%[~-]*}~0-1 ;;
		esac
		dpkg-deb -R "$deb" "$old/$name"
		sed -i "s/^Version: .*/Version: $older/" "$old/$name/DEBIAN/control"
		dpkg-deb -b "$old/$name" "$old/$name.deb"
	done
	apt-get install -y -q "$old/baud.deb" "$old/baud-gtk.deb"
	# A person's `apt install`: it would refuse a downgrade.
	apt-get install -y -q "$@"
	for deb in "$@"; do
		name=$(dpkg-deb -f "$deb" Package)
		want=$(dpkg-deb -f "$deb" Version)
		# shellcheck disable=SC2016 # dpkg-query's own variable
		is=$(dpkg-query -W -f '${Version}' "$name")
		[ "$is" = "$want" ] || die "$name is $is after the upgrade, not $want"
	done
	# The driver comes with the app, the rest is for the tests.
	dpkg -s mesa-vulkan-drivers >/dev/null || die "the app brought no Vulkan driver"
	apt-get install -y -q --no-install-recommends xvfb xauth dbus x11-utils
	dpkg -L baud baud-gtk
	remove="apt-get remove -y -q baud baud-gtk"
else
	# dnf installs a local package without an OpenPGP signature (with a
	# warning); plain `rpm -i` refuses it on Fedora 45's rpm unless given
	# --nosignature.
	arch=$(uname -m)
	dnf install -y -q "$dist"/baud-[0-9]*."$arch".rpm "$dist"/baud-gtk-[0-9]*."$arch".rpm
	rpm -q mesa-vulkan-drivers || die "the app brought no Vulkan driver"
	dnf install -y -q xorg-x11-server-Xvfb xorg-x11-xauth dbus-daemon xwininfo
	rpm -ql baud baud-gtk
	remove="rpm -e baud baud-gtk"
fi

"$here/smoke-test.sh"
xvfb-run -a dbus-run-session -- "$here/smoke-test-gtk.sh"

$remove
for f in /usr/bin/baud-server /usr/bin/baud-gtk \
	/usr/share/applications/io.github.mateusrodrigues.Baud.desktop; do
	[ ! -e "$f" ] || die "$f is still there"
done
echo "install-test: ok"
