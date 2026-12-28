#!/bin/sh
# Checks that a built baud-server and baud work together: starts the server
# in a throwaway runtime and state directory, runs a program in a block,
# reads its screen back, waits for its exit status, and stops the server.
#
#   packaging/linux/smoke-test.sh [DIR]
#
# DIR holds baud-server and baud; without it, they're looked up on PATH (as
# after installing a package).
set -eu

die() {
	echo "smoke-test: $*" >&2
	exit 1
}

if [ $# -gt 0 ]; then
	server=$1/baud-server
	baud=$1/baud
else
	server=$(command -v baud-server) || die "baud-server not on PATH"
	baud=$(command -v baud) || die "baud not on PATH"
fi

"$server" --version
"$baud" --version

tmp=$(mktemp -d)
pid=
cleanup() {
	if [ -n "$pid" ]; then
		kill "$pid" 2>/dev/null || :
		wait "$pid" 2>/dev/null || :
	fi
	rm -rf "$tmp"
}
# cleanup runs once, on exit; a signal exits with its status.
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -m 0700 "$tmp/run" "$tmp/state"
# --no-resume: CI runs as root in some containers, where the server refuses
# program resume anyway, and nothing here needs it.
"$server" --runtime-dir "$tmp/run" --state-dir "$tmp/state" --no-resume \
	>"$tmp/server.log" 2>&1 &
pid=$!

b() {
	"$baud" --runtime-dir "$tmp/run" "$@"
}

# Wait for the socket (up to 10 s).
i=0
until b session list >/dev/null 2>&1; do
	i=$((i + 1))
	if [ $i -ge 100 ] || ! kill -0 "$pid" 2>/dev/null; then
		cat "$tmp/server.log" >&2
		die "the server didn't start"
	fi
	sleep 0.1
done

# The program prints a line, then exits with 7 a moment after it is sent
# a line of its own (the moment lets `baud wait` connect first: a block
# whose program has exited is gone).
# shellcheck disable=SC2016 # the $((...)) is for the shell in the block
block=$(b run -- sh -c 'echo "smoke $((6 * 7))"; read -r _; sleep 1; exit 7' |
	sed -n 's/^block://p')
[ -n "$block" ] || die "baud run printed no block"

i=0
until b capture "$block" | grep -q 'smoke 42'; do
	i=$((i + 1))
	[ $i -lt 100 ] || {
		b capture "$block" >&2 || :
		die "the block's screen never showed the program's output"
	}
	sleep 0.1
done

b wait "$block" &
waiter=$!
b send --enter "$block" finish
status=0
wait "$waiter" || status=$?
[ "$status" -eq 7 ] || die "baud wait exited $status, expected the program's 7"

kill "$pid"
wait "$pid" || :
pid=
grep -q 'baud-server: stopped' "$tmp/server.log" || {
	cat "$tmp/server.log" >&2
	die "the server didn't stop cleanly"
}
echo "smoke-test: ok"
