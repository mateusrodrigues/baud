# baud-cli

The `baud` command: a client of a local Baud server's control plane, for
people and for scripts and agents.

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
| 130 | interrupted | SIGINT (no verb blocks long enough to catch it yet; the shell reports 130) |

With `--json`, a failure prints nothing on stdout and one line on stderr:

```json
{"error": {"name": "not_found", "message": "no object matches \"nope\"", "code": -32003}}
```

`name` is the protocol's error name for a server error (with its `code`
and any `data`), or `usage`, `unreachable` or `failed` for errors found on
this side.

## Not yet

`run`, `wait`, `capture`, `send` and `events` need the data plane, attach
and an event subscription method on the server (#25, #26); they come with
those (#36).

## Tests

`tests/cli.rs` starts a daemon in the test process on a scratch runtime
directory and runs the `baud` binary against it.
