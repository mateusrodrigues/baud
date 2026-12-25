# baud-cli

The `baud` command: a client of a local Baud server's control plane, for
people and for scripts and agents, and a terminal client (`baud attach`)
until the native shells land.

Every verb connects to the server's Unix socket,
`<runtime dir>/baud/<name>.sock`, checks that the server runs as the same
user, does the `server.hello` handshake and makes one control plane call
(see `spec/control-plane.md`).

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

## Attaching

`baud attach [SESSION]` uses a session in the terminal it runs in, until
you detach. `SESSION` defaults to the only session there is.

```sh
baud attach work                      # Ctrl-\ detaches
baud attach --detach-key ^b           # another key: ^ and a letter, or one of @[\]^_?
baud attach --detach-key none         # no key: end it by closing the terminal
```

It connects with frames, attaches to the session (`session.attach`), and
shows the active window's focused block: its snapshot, then its output.
Keys go to the block as typed (raw mode, so Ctrl-C and Ctrl-Z reach the
program). The terminal's size goes to the server as the client's
viewport, at the start and on every resize, so the window follows it
under the default size policy (see `spec/data-plane.md`, "Pane size").

- When the block's size is the terminal's, its bytes go straight through:
  colors, the alternate screen, mouse and the terminal's own scrollback
  work. Queries a program makes (cursor position, device attributes,
  colors, modes) are held back, since the server's terminal already
  answers them, and so are window operations and OSC 52; clipboard writes
  arrive as `client.set_clipboard` and are passed on as OSC 52.
- When the sizes differ (another client set the window's size, or the
  window is split, so the block is a part of it), it draws the block's
  text without colors: the part that fits, following the cursor, framed
  where the block ends, with a status line that says so.
- When the block's program exits, it moves to the session's focused block,
  and ends once the session is gone.

It ends with status 0 on detach (`[detached from session work]`) or when
the session closes; with `--json`, it then prints
`{"session", "block", "ended": "detached"|"closed"}`. Losing the server, or
SIGTERM, SIGHUP or SIGQUIT, exits 1, and SIGINT 130. The terminal is put
back on every one of them. Without a terminal on stdin and stdout it's a
usage error.

One block at a time so far: switching blocks and windows waits on the
calls in #196.

## Exit status

| Code | Meaning | From |
|---|---|---|
| 0 | success | |
| 1 | failed | any other server error (`internal_error`, `no_space`, `unsupported_version`, ...), or the connection broke after the handshake |
| 2 | bad usage | arguments the CLI rejects, `api call` params that aren't a JSON object, `invalid_params`, `method_not_found` |
| 3 | target not found or ambiguous | `not_found`, `ambiguous` |
| 4 | server unreachable | no runtime directory, nothing listening on the socket, a server running as another user, or a failed handshake |
| 130 | interrupted | SIGINT (`attach` catches it to put the terminal back; other verbs don't block long enough to, and the shell reports 130) |

With `--json`, a failure prints nothing on stdout and one line on stderr:

```json
{"error": {"name": "not_found", "message": "no object matches \"nope\"", "code": -32003}}
```

`name` is the protocol's error name for a server error (with its `code`
and any `data`), or `usage`, `unreachable`, `failed` or `interrupted` for
errors found on this side.

## Not yet

`run`, `wait`, `capture`, `send` and `events` need the data plane, attach
and an event subscription method on the server (#25, #26); they come with
those (#36).

## Tests

`tests/cli.rs` starts a daemon in the test process on a scratch runtime
directory and runs the `baud` binary against it. `tests/attach.rs` does the
same for `baud attach`, run in a pseudo-terminal, typing into it and
resizing it.
