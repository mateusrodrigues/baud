#!/bin/sh
# Installs or removes the baud-server LaunchAgent for the current user.
#
#   install.sh install   [--name NAME] [--server PATH]
#   install.sh uninstall [--name NAME]
#   install.sh print     [--name NAME] [--server PATH]   (plist to stdout)
#
# See README.md next to this script.

set -eu

# No reverse-DNS prefix is decided for Baud yet; change it here when one is.
LABEL_PREFIX=baud.server
NAME=default
SERVER=
HERE=$(cd "$(dirname "$0")" && pwd)
TEMPLATE=$HERE/baud-server.plist.in

usage() {
	sed -n '2,8s/^# \{0,1\}//p' "$0" >&2
	exit 2
}

die() {
	echo "install.sh: $*" >&2
	exit 1
}

[ $# -ge 1 ] || usage
CMD=$1
shift
case $CMD in
install | uninstall | print) ;;
*) usage ;;
esac
while [ $# -gt 0 ]; do
	case $1 in
	--name)
		[ $# -ge 2 ] || usage
		NAME=$2
		shift 2
		;;
	--server)
		[ $# -ge 2 ] || usage
		SERVER=$2
		shift 2
		;;
	-h | --help) usage ;;
	*) usage ;;
	esac
done

# The same rule as baud_proto::local::is_valid_server_name.
case $NAME in
'' | .* | *[!A-Za-z0-9._-]*) die "invalid server name '$NAME'" ;;
esac
[ ${#NAME} -le 64 ] || die "server name '$NAME' is longer than 64 characters"

case ${HOME:-} in
/*) ;;
*) die "HOME must be set to an absolute path" ;;
esac

LABEL=$LABEL_PREFIX.$NAME
AGENTS_DIR=$HOME/Library/LaunchAgents
PLIST=$AGENTS_DIR/$LABEL.plist
# The server's state directory on macOS (see persist::paths::state_dir);
# the runtime directory sits inside it, like FreeBSD's, since macOS has no
# /run/user and $TMPDIR is swept of files nobody touched for days.
STATE_DIR="$HOME/Library/Application Support/baud"
RUNTIME_DIR=$STATE_DIR/run
LOG_DIR=$HOME/Library/Logs/baud
LOG_FILE=$LOG_DIR/$NAME.log
SOCKET=$RUNTIME_DIR/baud/$NAME.sock
DOMAIN=gui/$(id -u)

resolve_server() {
	if [ -z "$SERVER" ]; then
		SERVER=$(command -v baud-server) || die "baud-server is not on PATH; pass --server PATH"
	fi
	case $SERVER in
	/*) ;;
	*) die "--server must be an absolute path (launchd has no PATH to search)" ;;
	esac
	# sun_path on macOS holds 103 bytes and a NUL. Count bytes: ${#SOCKET}
	# counts characters in a UTF-8 locale under macOS's /bin/sh.
	socket_bytes=$(printf '%s' "$SOCKET" | wc -c)
	[ $((socket_bytes)) -le 103 ] || die "socket path $SOCKET is too long for a Unix socket"
}

render() {
	# Literal replacement (no regex, no & surprises), with XML escaping.
	# Values go through the environment: awk -v would expand backslash
	# escapes in them.
	R_LABEL=$LABEL R_SERVER=$SERVER R_NAME=$NAME R_RUNTIME=$RUNTIME_DIR R_LOG=$LOG_FILE awk '
		function xml(s) {
			gsub(/&/, "\\&amp;", s); gsub(/</, "\\&lt;", s); gsub(/>/, "\\&gt;", s)
			return s
		}
		function subst(line, key, val,   i, out) {
			out = ""
			while ((i = index(line, key)) > 0) {
				out = out substr(line, 1, i - 1) val
				line = substr(line, i + length(key))
			}
			return out line
		}
		{
			$0 = subst($0, "@LABEL@", xml(ENVIRON["R_LABEL"]))
			$0 = subst($0, "@BAUD_SERVER@", xml(ENVIRON["R_SERVER"]))
			$0 = subst($0, "@NAME@", xml(ENVIRON["R_NAME"]))
			$0 = subst($0, "@RUNTIME_DIR@", xml(ENVIRON["R_RUNTIME"]))
			$0 = subst($0, "@LOG_FILE@", xml(ENVIRON["R_LOG"]))
			print
		}' "$TEMPLATE"
}

require_macos() {
	[ "$(uname -s)" = Darwin ] || die "launchd agents are for macOS; use 'print' to render the plist elsewhere"
	# A LaunchAgent runs as whoever loads it. Never set one up for root.
	[ "$(id -u)" -ne 0 ] || die "run this as the user who will own the server, not as root"
}

bootout() {
	# Fails when the agent isn't loaded; that's fine.
	launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
}

case $CMD in
print)
	resolve_server
	render
	;;
install)
	require_macos
	resolve_server
	[ -f "$SERVER" ] && [ -x "$SERVER" ] || die "$SERVER is not an executable file"
	# Private directories: the server refuses a runtime directory others can
	# write to, and logs may hold paths and session names.
	umask 077
	mkdir -p "$RUNTIME_DIR" "$LOG_DIR" "$AGENTS_DIR"
	chmod 700 "$STATE_DIR" "$RUNTIME_DIR" "$LOG_DIR"
	tmp=$(mktemp "$AGENTS_DIR/.$LABEL.XXXXXX")
	trap 'rm -f "$tmp"' EXIT
	render >"$tmp"
	plutil -lint -s "$tmp" || die "the rendered plist does not lint"
	chmod 644 "$tmp"
	bootout
	mv -f "$tmp" "$PLIST"
	trap - EXIT
	launchctl enable "$DOMAIN/$LABEL"
	# Right after a bootout, launchd can still be tearing the old job down
	# and refuse the bootstrap for a moment.
	tries=0
	until launchctl bootstrap "$DOMAIN" "$PLIST"; do
		tries=$((tries + 1))
		[ $tries -lt 5 ] || die "launchctl bootstrap failed; see $LOG_FILE"
		sleep 1
	done
	cat <<EOF
Installed $PLIST and started $LABEL.
  socket: $SOCKET
  log:    $LOG_FILE
Clients find the server through XDG_RUNTIME_DIR. Add this to your shell
profile (~/.zprofile), or pass --runtime-dir to baud:
  export XDG_RUNTIME_DIR="$RUNTIME_DIR"
EOF
	;;
uninstall)
	require_macos
	bootout
	rm -f "$PLIST"
	echo "Stopped $LABEL and removed $PLIST."
	echo "Saved state in $STATE_DIR/servers/$NAME and logs in $LOG_DIR were kept."
	;;
esac
