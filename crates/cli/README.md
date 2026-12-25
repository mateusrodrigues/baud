# baud-cli

The `baud` command: a client of a local Baud server's control plane, for
people and for scripts and agents.

Every verb connects to the server's Unix socket,
`<runtime dir>/baud/<name>.sock`, checks that the server runs as the same
user, does the `server.hello` handshake and makes its control plane calls
(see `spec/control-plane.md`).

For scripts and agents:

```sh
baud run --label tests -- make test           # a new session running it; prints its IDs
baud run --block <block> --split below -- make test   # or split a block (left, right, up/above, down/below)
baud run --session work -- htop               # or add a window to a session
baud run --wait -- make test                  # wait for it, and exit with its status

baud wait <block>                             # wait for a block's program; exit with its status
baud capture <block>                          # its screen as text
baud capture <block> --scrollback all         # with the scrollback above it (or a number of lines)
baud send <block> 'git status' --enter        # type into it; - reads the text from stdin
baud events                                   # every event, one line each, until Ctrl-C
baud events --session work --kind block_closed -n 1   # one session's, of one kind, then stop
```

```sh
baud api list                               # every method the server offers
baud api describe session.new_split         # one method's params and result
baud api call session.list '{}'             # any method, params as JSON (or - for stdin)

baud session create --label work -- make test
baud session list                           # alias: ls
baud session new-window work --label logs -- tail -f build.log
baud session new-split <block> --direction right -- htop
baud session resize-block <block> --direction left --delta 0.1
baud session close-block <block>
baud session close work
```

Targets (`<block>`, `work`) resolve on the server: full ID, then label, then
1-based position, then ID suffix.

The devices the server trusts over the network, and its host key (these
need the server's network listener, `--quic`):

```sh
baud devices list                           # alias: ls
baud devices add "ssh-ed25519 AAAA... me@laptop" --label Laptop --scope full
baud devices revoke Laptop                  # or SHA256:<fingerprint>
baud devices set-scope Laptop read-only
baud server rotate-key
```

`revoke` and `set-scope` close the device's open connections before they
return. A device is named by its fingerprint (as `ssh-keygen -lf` prints
it) or its label; a label several devices share fails with exit status 3
and lists their fingerprints. Run from a shell on the server, these work
even when every paired device is lost: that is how to recover.

Options for every verb:

- `--json`: print the result as one line of JSON on stdout, exactly the
  method's result as `baud api describe --json <method>` documents it, and
  errors as one line of JSON on stderr. Without it, output is for people
  and may change.
- `--server NAME`: which server (default `default`).
- `--runtime-dir DIR`: where the socket directory is (default
  `$XDG_RUNTIME_DIR`, else `/run/user/<uid>`, else
  `<state dir>/hosts/<machine key>/run`, or
  `~/Library/Application Support/baud/run` on macOS, as the server picks
  it; see `baud_proto::local`).

## Exit status

| Code | Meaning | From |
|---|---|---|
| 0 | success | |
| 1 | failed | any other server error (`internal_error`, `no_space`, `unsupported_version`, ...), or the connection broke after the handshake |
| 2 | bad usage | arguments the CLI rejects, `api call` params that aren't a JSON object, `invalid_params`, `method_not_found` |
| 3 | target not found or ambiguous | `not_found`, `ambiguous` |
| 4 | server unreachable | no runtime directory, nothing listening on the socket, a server running as another user, or a failed handshake |
| 130 | interrupted | SIGINT, while `wait`, `events` or `run --wait` waits (the default action ends the CLI; the shell reports 130) |

`wait` and `run --wait` exit with the program's status when it exits: its
exit code, or 128 plus the signal that ended it, as a shell reports it.
Those overlap the codes above, so a script that must tell a failed `wait`
from a program that exited 3 uses `--json`: the program's status comes as
`{"block": ..., "code": 3}` on stdout (or `"signal"`), a failure of the CLI
as an error on stderr. A block closed by a call before its program exits
is a failure (1), and so is a block with no running program (restored
after a restart without its program).

`events --json` prints one line per event, `{"seq": 12, "event": {...}}`
(the `seq` and `event` of the `events.event` notification), and
`{"missed": 40}` when it fell behind and lost events. Without `--json`
each event is `seq kind field=value ...`. `run --json` prints what it made,
with `"exit"` added under `--wait`; `wait --json` prints the block and its
program's `code` or `signal`; `send` prints nothing without `--json`.

With `--json`, a failure prints nothing on stdout and one line on stderr:

```json
{"error": {"name": "not_found", "message": "no object matches \"nope\"", "code": -32003}}
```

`name` is the protocol's error name for a server error (with its `code`
and any `data`), or `usage`, `unreachable` or `failed` for errors found on
this side.

`wait`, `events` and `run --wait` ask for frames in the handshake, since
the server streams events only on a frames connection; the other verbs
keep to one JSON message per line.

## Not yet

- The server doesn't tell a pane's programs which block they run in, so
  `run --split` needs `--block`: there is no "here" default yet.
- `wait` can only see a program exit while its block is open: a block
  closes when its program exits, so waiting on one that already exited is
  `not_found` (3).

## Tests

`tests/cli.rs` starts a daemon in the test process on a scratch runtime
directory and runs the `baud` binary against it.
