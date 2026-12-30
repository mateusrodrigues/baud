# baud-cli

The `baud` command: a client of a Baud server's control plane, for
people and for scripts and agents, and a terminal client (`baud attach`)
until the native shells land.

Every verb connects to the server's Unix socket,
`<runtime dir>/baud/<name>.sock`, checks that the server runs as the same
user, does the `server.hello` handshake and makes its control plane calls
(see `spec/control-plane.md`). With `--host`, it reaches a server on
another machine through ssh instead (see [Other machines](#other-machines)).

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
- `--host TARGET`, `-H`: the server on another machine: one this machine
  has [paired](#pairing) with, by its name, or any other [through
  ssh](#other-machines-through-ssh).

## Pairing

A device reaches the server's network listener with its own key, which the
server has to trust first. On the server:

```sh
baud pair                                   # any device, scope full
baud pair --scope read-only --label Phone
baud pair --address desk.example            # where the device can reach it
```

It shows a link as a QR code and as text, and the same code as twelve
words. It works once, for 5 minutes, and only while the command runs. On
the new device:

```sh
baud pair join                              # asks for the link
baud pair join desk.example                 # asks for the twelve words
baud -H me@desk pair join                   # does both ends, through ssh
```

Both ends then show the same six digits. If they differ, some other device
used the code: revoke it with the command `baud pair` prints.

- `join` reads the link or the words from the terminal or stdin and never
  takes them as arguments, which other users can see.
- The device's key and the servers it has paired with are 0600 files in
  `<state dir>/hosts/<machine key>/client/` (`device_key`, `servers.json`).
  `--name` chooses what the server is called there (default: its host
  name), `--label` what the server calls this machine.
- Pairing again with a server replaces what was saved for it. After its
  host key changed, pass `--name NAME` with the name it has here: without
  it, the new key is saved as another server, such as `NAME-2`.
- With `--json`, `baud pair` prints two lines: the pairing's link and
  words at once, and how it ended.

From then on `--host` with the server's name runs any verb there, `attach`
included, over the network and without ssh:

```sh
baud --host desk session list
baud -H desk attach work
baud hosts list                             # the servers paired with
baud hosts remove desk                      # forget one
```

- Both ends prove their keys on every connection (QUIC with TLS 1.3), so
  there is nothing to type. The device can do what its scope there allows.
- A name saved here wins over a machine that ssh knows by the same name:
  `--host ssh://desk` goes through ssh. `--server` and `--remote-command`
  are for ssh only; the network listener belongs to one server.
- The address that worked last is tried first, and the others a quarter of a
  second apart. If the server is somewhere new, pair again.
- When the server replaces its host key (`baud server rotate-key`), a
  connection open at the time learns the new one. Without one, `--host`
  refuses the new key and shows its fingerprint, and this machine pairs
  again.
- `hosts remove` only forgets the server here. It still trusts this
  machine until someone revokes it there (`baud devices revoke`).
- It needs a UDP path to the server's listener (port 19200 unless it was
  given another). `--quic` alone listens on that machine only; `--quic-listen
  0.0.0.0` on every address.

## Other machines through ssh

`--host` also runs every verb, `attach` included, against a server this
machine hasn't paired with, through your own ssh:

```sh
baud --host me@build-box session list
baud -H ssh://me@build-box:2222 attach work
baud -H build-box --server work run -- make test     # a named server there
baud -H build-box --remote-command ~/.cargo/bin/baud session list
```

Here `TARGET` is `ssh://[user@]host[:port]` or `[user@]host`, where `host` may be
a `Host` alias from `~/.ssh/config`. baud runs `ssh -T ... -- TARGET 'baud
proxy'`, and `baud proxy` on the other machine passes the bytes to its local
server; that server sees a local client of whoever ssh logged in as. ssh
does all the authenticating, with your keys, agent and config, and may ask
for a password or passphrase on the terminal. Nothing needs pairing.

- baud must be on the PATH of non-interactive shells there (or name it with
  `--remote-command`), and a server must be running there (its systemd
  socket unit starts one on demand).
- ssh gets `-o ConnectTimeout=10 -o ServerAliveInterval=10 -o
  ServerAliveCountMax=3`, so a dead link is noticed within about 30 s;
  these override `~/.ssh/config`. `BAUD_SSH` names another ssh program.
- `--runtime-dir` is refused with `--host`: baud there finds its own.
- A shell startup file that prints to stdout there breaks the stream;
  baud says so.
- Any failure to reach the server, ssh's own included, exits 4, with ssh's
  or the proxy's last line of stderr in the message.

`baud proxy` is that other end: it connects to the local server's socket and
passes stdin and stdout through, unread, until the server closes the
connection. It isn't meant to be run by hand.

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

One block at a time so far: it doesn't switch blocks or windows yet, nor
follow the focus when another client moves it.

## Exit status

| Code | Meaning | From |
|---|---|---|
| 0 | success | |
| 1 | failed | any other server error (`internal_error`, `no_space`, `unsupported_version`, ...), or the connection broke after the handshake |
| 2 | bad usage | arguments the CLI rejects, `api call` params that aren't a JSON object, `invalid_params`, `method_not_found` |
| 3 | target not found or ambiguous | `not_found`, `ambiguous`; `hosts remove` with a name nobody has |
| 4 | server unreachable | no runtime directory, nothing listening on the socket, a server running as another user, no address of a paired server answering, a device or host key that isn't trusted, or a failed handshake |
| 130 | interrupted | SIGINT, while `wait`, `events` or `run --wait` waits (the default action ends the CLI; the shell reports 130), or while `attach` runs (it catches it to put the terminal back) |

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
and any `data`), or `usage`, `unreachable`, `failed` or `interrupted` for
errors found on this side.

`wait`, `events` and `run --wait` ask for frames in the handshake, since
the server streams events only on a frames connection, and so does
`attach`; the other verbs keep to one JSON message per line. To a paired
server every verb uses frames, so that each hears of a new host key.

## Not yet

- The server doesn't tell a pane's programs which block they run in, so
  `run --split` needs `--block`: there is no "here" default yet.
- `wait` can only see a program exit while its block is open: a block
  closes when its program exits, so waiting on one that already exited is
  `not_found` (3).

## Tests

`tests/cli.rs` starts a daemon in the test process on a scratch runtime
directory and runs the `baud` binary against it. `tests/attach.rs` does the
same for `baud attach`, run in a pseudo-terminal, typing into it and
resizing it.
