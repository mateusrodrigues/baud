#!/bin/sh
# Checks that the installed baud-gtk works with the installed server: opens
# its window, which makes a session on the server, and checks that the session
# is still there once the app is gone. Needs an X display, a session bus and
# xwininfo:
#
#   xvfb-run -a dbus-run-session -- packaging/linux/smoke-test-gtk.sh
set -eu

die() {
	echo "smoke-test-gtk: $*" >&2
	for log in server app; do
		echo "--- $log:" >&2
		cat "$tmp/$log.log" >&2 || :
	done
	exit 1
}

tmp=$(mktemp -d)
server=
app=
cleanup() {
	for pid in $app $server; do
		kill "$pid" 2>/dev/null || :
		wait "$pid" 2>/dev/null || :
	done
	rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -m 0700 "$tmp/run" "$tmp/home"
# Where the app looks for the server, and nothing of the caller's.
export XDG_RUNTIME_DIR="$tmp/run" HOME="$tmp/home"
unset XDG_STATE_HOME XDG_CONFIG_HOME XDG_CACHE_HOME WAYLAND_DISPLAY

baud-gtk --version
baud-server --no-resume >"$tmp/server.log" 2>&1 &
server=$!

# until_ok WHAT COMMAND...: waits up to 30 s for COMMAND to succeed.
until_ok() {
	what=$1
	shift
	i=0
	until "$@" >/dev/null 2>&1; do
		i=$((i + 1))
		[ $i -lt 300 ] || die "$what"
		[ -z "$app" ] || kill -0 "$app" 2>/dev/null || die "the app stopped"
		sleep 0.1
	done
}
has_session() {
	baud session list --json | grep -q '"session:'
}
has_window() {
	# Not the 1x1 one GTK keeps besides.
	xwininfo -root -tree | grep -q '("baud-gtk" "baud-gtk") *[0-9][0-9]'
}

until_ok "the server didn't start" baud session list
if has_session; then die "the server has a session already"; fi

baud-gtk >"$tmp/app.log" 2>&1 &
app=$!
until_ok "the app opened no window" has_window
until_ok "the app made no session" has_session
# Time to draw the session: a crash there ends it.
sleep 2
kill -0 "$app" 2>/dev/null || die "the app stopped"

kill "$app"
wait "$app" || :
app=
has_session || die "the session went with the app"
cat "$tmp/app.log"
echo "smoke-test-gtk: ok"
