# Baud wire protocol

Status: **skeleton**. Sections marked **TODO** are not decided yet; each links
the issue that tracks it. Nothing here is stable until protocol version 1.

This is the protocol between a Baud server and its clients (the native apps,
the `baud` CLI and anything else that speaks it). It has two planes:

- The **control plane** ([control-plane.md](control-plane.md)): JSON-RPC 2.0
  calls and notifications, for everything that isn't terminal I/O: the
  handshake, sessions, windows, layout, events, the API itself.
- The **data plane** ([data-plane.md](data-plane.md)): binary frames for
  terminal output, keystrokes and resizes, with per-frame acks that drive flow
  control.

The JSON Schemas for the control plane are generated from the Rust types in
`crates/proto` (`baud-proto`) and checked in under [schemas/](schemas/).

## Terms

- **Server**: the daemon that owns the PTYs and the terminal state. It is the
  source of truth for every screen.
- **Client**: anything connected to a server. A client parses output into its
  own terminal state; it never owns a terminal.
- **Pane**: one terminal. In the object model a pane is a *block* (ids like
  `block:<uuid>`); the protocol says pane when it means a terminal block.
- **Connection**: one authenticated transport session between a client and a
  server. It carries one control plane and one data plane.

The words MUST, SHOULD and MAY are used as in RFC 2119.

## Transports

| Transport | Used for | Streams | Authentication |
|---|---|---|---|
| Unix socket (`$XDG_RUNTIME_DIR`) / named pipe | local clients | one ordered byte stream | peer credentials |
| QUIC | remote, primary | many: control, input, one per pane for output | mutual TLS 1.3, pinned device keys |
| WebSocket over HTTPS | remote when UDP is blocked; a future web client | one ordered stream of messages | mutual TLS 1.3, pinned device keys |
| SSH bridge (`ssh host baud proxy`) | remote over the user's SSH | one ordered byte stream (stdio, bridged to the local socket) | SSH, then the local socket's rules |

A server MUST NOT accept connections on a network listener without key
authentication. The one connection it takes from a key it doesn't trust yet
is a [pairing](#pairing) one, which proves a single-use code and can do
nothing but ask for that key to be trusted.

Only QUIC gives each pane its own stream. On every other transport all panes,
the input and the control plane share **one ordered stream**, so nothing in
flow control may rely on per-pane transport streams (see
[data-plane.md](data-plane.md#ordering-per-transport)).

On single-stream transports the control plane and the data plane share the
stream: the handshake is a line, and a client that asks for frames in it gets
frames in both directions from then on, the control plane in control frames
([data-plane.md](data-plane.md#single-stream-framing)). The same section
sketches the WebSocket and QUIC mappings.

### QUIC

The server listens on UDP port 19200 by default, only when configured to,
and on loopback unless given an address.

- **TLS**: TLS 1.3 only. Both sides present an Ed25519 or P-256 key as an
  RFC 7250 raw public key, never a certificate, and sign the handshake with
  `ed25519` or `ecdsa_secp256r1_sha256`, the only two schemes either side
  advertises. The client accepts only a server key it pinned; the server only
  a device key its authorized_devices file lists. ALPN is `baud/1` and
  required ([pairing](#pairing) has its own). The client sends no SNI.
- **Resumption**: a resumed session skips both sides' key checks, so the
  server looks the key restored from the ticket up again on every connection
  before reading any stream (as soon as the ClientHello is in), and a client
  builds a new TLS config (and session cache) whenever the keys it pins for
  a server change. A refused resumed session is closed once its handshake is
  over, with close code 1, or after 10 seconds if it isn't over by then
  (that close carries no code); nothing it sent is read. Tickets live in the
  server's memory and each one works once: after a server restart a client
  makes a full handshake. Stateless tickets, which would survive a restart,
  are ruled out: they make early data replayable against the same server,
  and rustls refuses early data with them.
- **0-RTT**: a resumed connection may send one thing as early data: a
  **resync request** on the control stream, which is exactly the handshake
  line (`server.hello` with `"framing": "frames"`, a JSON object with nothing
  before it), then 1 to 16 control frames, each a `block.subscribe` request
  (with an id) whose params carry `resume` and optionally `scrollback` and
  `input_stream`, nothing else; 16 KiB at most. One subscribe per pane: a client resyncing
  more than 16 panes subscribes to the rest after the handshake. The request
  relies on pipelining (the subscribes follow the hello without waiting for
  its answer). See
  [data-plane.md](data-plane.md#resuming). Early data is replayable, so
  until the handshake has completed successfully the server acts on that
  request and nothing else: the rest of the control stream waits, and the
  input stream isn't accepted. If the handshake fails, what waited is
  dropped unread. Once it has succeeded, what waited is handled as if it had
  come after: the server can't tell early bytes from later ones then, and
  doesn't need to, since a replayed flight never completes a handshake.
  Clients send nothing but the resync request early. A replayed resync is
  harmless: `server.hello` and `block.subscribe` only add state to their
  connection, which a replay never completes, and change no pane, session
  or size. An `input_stream` is only read: only input makes a stream
  ([data-plane.md](data-plane.md#input-acks)). Besides, the server hands each ticket out once for early data.
- **Streams**: the client opens one bidirectional stream, the control
  stream: the handshake as a line each way, then control frames both ways
  (or lines, if the client didn't ask for frames). The client sends input,
  ack and viewport frames on a unidirectional stream it opens (one at a
  time). Input acks come on the control stream. The server opens a
  unidirectional stream per subscribed pane, on the pane's first frame, for
  its snapshot, output, `resized` and `closed` frames, and finishes
  it after the `closed` frame or the `block.unsubscribe` response. A server
  allows the client one bidirectional and one unidirectional stream at a
  time.
- **Close codes** (application error codes): 0 done, 1 the device's key is
  not trusted (a resumed session of a revoked device, refused before any
  request), 2 the device was revoked or its scope changed while connected,
  3 the server is shutting down. A key refused in the handshake itself ends
  with a TLS alert instead, which a client can't tell from other handshake
  failures.
- **Closing**: the end of the client's control stream ends the connection:
  the server reads the input that has arrived to the end of its stream (for
  at most 2 seconds, if that stream is left open), finishes what it is
  sending on the control stream and closes with code 0. A client that wants
  its last input to arrive finishes the input stream first, and the control
  stream once the input stream was acknowledged.
- **Keeping it open**: a connection with nothing on it for 30 seconds ends,
  on either side. A client sends a keep-alive every 10 seconds, so it keeps a
  quiet connection and notices a dead one.
- **Addresses**: a client may know several addresses for a server. It may
  try them side by side: the first to complete a handshake with a pinned key
  is the one it uses, and it sends nothing on the others.
- **Connection migration** is allowed: the device key, not the address, is
  the identity.

#### Host key rotation

A client trusts a new host key only when the key it pinned signed it. The
server sends the signature to every connected frames client in a
`client.host_key_rotated` notification ([control-plane.md](control-plane.md#devices-and-the-host-key)):
`previous` and `key` in OpenSSH form, and `signature`, the standard padded
base64 of `previous`'s 64-byte Ed25519 signature over the *rotation
statement*:

```text
"baud host key rotation v1" 0x00
u16 big-endian length, then previous's DER SubjectPublicKeyInfo
u16 big-endian length, then key's DER SubjectPublicKeyInfo
```

The client checks that `previous` is one of the keys it pinned for that
server and that both keys are Ed25519, verifies the signature (strict
RFC 8032), then adds `key` to the server's pins, and may drop `previous`
once it has connected with `key`. It ignores a notification that fails any
check. A pin change means a new TLS config (see Resumption).
`baud_transport::rotation` implements both sides.

A client that was offline during the rotation sees an unknown key in its
next handshake and has no statement to check: it must refuse the key, show
the fingerprint change in place, and [pair](#pairing) again.

#### Pairing

Pairing gets a new device's key into the server's authorized_devices, and
the server's host key into the device's pins, without either being typed.
Someone who may manage the server's devices opens a pairing
(`devices.pair`, [control-plane.md](control-plane.md#pairing-a-device);
`baud pair` is its CLI) and gives the device what it shows: a link, usually
as a QR code, or a server address and twelve words. Either carries the
**pairing code**, 128 random bits that work once, for five minutes.

**The link** is ASCII text:

```text
baud://pair?v=1&a=192.168.1.5:19200&a=desk.example:19200&k=<fingerprint>&c=<code>
```

| Parameter | Value |
|---|---|
| `v` | `1`. A device refuses a version it doesn't know |
| `a` | 1 to 8 times, best first: an address of the server, `host:port`. An IPv6 address is in brackets, percent-encoded (`%5B2001:db8::1%5D:19200`) |
| `k` | the host key's fingerprint: the SHA-256 digest of its OpenSSH wire blob, in unpadded URL-safe base64 |
| `c` | the code's 16 bytes, in unpadded URL-safe base64 |

A parameter a device doesn't know is ignored; one of these missing, or `v`,
`k` or `c` repeated, makes the link invalid. A link is at most 4096 bytes.

**The words** are the code in the BIP 39 English word list: its 128 bits,
then the first 4 bits of their SHA-256 digest, in groups of 11 bits, the
most significant first. Each word may be cut to its first four letters. A
device with the words and an address, but no fingerprint, is as safe as one
with the link: the server's proof below tells it that it reached the right
server.

**The connection** is QUIC on the server's usual port with the usual TLS
rules, except that its ALPN is `baud-pair/1` and:

- The device presents the key it wants trusted as its TLS key, so the
  handshake proves that it holds it.
- The server offers `baud-pair/1` only while a pairing is open; otherwise
  the handshake fails with TLS's `no_application_protocol`. It lets an
  untrusted key through only if the ClientHello offers `baud-pair/1` and
  nothing else, so such a key never gets a `baud/1` connection.
- With the link, the device accepts only the host key `k` names. With the
  words it accepts any, provisionally, until the server's proof.
- Neither side resumes it, and nothing is sent as early data.

**Enrolling** is one request and its answer, a line each (at most 4096
bytes), on the first bidirectional stream the device opens. The request is
JSON-RPC, `pairing.enroll` ([params](schemas/pairing/pairing.enroll.params.json),
[result](schemas/pairing/pairing.enroll.result.json)): the device's `label`
and its `proof`. The result has the server's own `proof`, the label and
scope the device was given, and what the server calls itself. Then the
server closes the connection with code 0, and the device connects again
with `baud/1`, like any other.

The code itself is never sent. A proof is

```text
HMAC-SHA-256(key = code, message =
  "baud pairing v1 device" 0x00     (the device's proof)
  "baud pairing v1 server" 0x00     (the server's)
  channel                           32 bytes
  host key's fingerprint            32 bytes, the SHA-256 digest
  device key's fingerprint          32 bytes, the SHA-256 digest
)
```

in standard padded base64, with one of the first two lines, and `channel`
32 bytes of TLS exported keying material (RFC 8446, section 7.5) with the
label `EXPORTER-baud-pairing` and an empty context. Both sides
compare proofs in constant time. A proof is worth nothing on another
connection or between other keys, so someone relaying the connection gains
nothing. The device MUST check the server's proof before it keeps the host
key.

**Confirmation digits.** Once paired, both ends show the same six digits,
as `042 917`: 8 bytes exported with the label
`EXPORTER-baud-pairing-confirmation` and both fingerprints, the host's
first, as the context, read as a big-endian integer, modulo 1,000,000. They
let a person see that the device the server just trusted is the one in
their hand, and not one that read the code over their shoulder.

**Limits.** The server has one pairing open at a time. The code is used up
by the first right proof, before the device's key is written, whatever
happens to that write. The pairing also ends after five minutes, after five
wrong proofs, when the connection that opened it ends or may no longer
manage devices, and when the host key is replaced. A device gets 10 seconds
to send its request. The errors:

| Error | Meaning |
|---|---|
| `permission_denied` | the proof is wrong |
| `not_found` | no pairing is open any more: the code was used, expired, or was closed |
| `invalid_params` | the label can't be used; the code isn't used up |
| `internal_error` | the code was right, but the server couldn't save the key; the code is used up |

A code isn't guessable, so the limit on wrong proofs is there to make
someone trying visible. The cost is that anyone who can reach the port while
a pairing is open can end it with five wrong proofs; the person then starts
another. `baud_transport::pairing` and `baud_auth::pairing` implement both
sides.

### Local socket

A server named `NAME` (default `default`) listens on
`<runtime dir>/baud/NAME.sock`; both the server and local clients take
another runtime directory as an option. Without one, both use the first of:

1. `$XDG_RUNTIME_DIR`, if set to an absolute path;
2. `/run/user/<uid>`, if it is a directory owned by the user that nobody
   else can write to (not on macOS);
3. `<state dir>/hosts/<machine key>/run`, created 0700 by the server, for
   containers and systems without logind. The state directory is
   `$XDG_STATE_HOME/baud` or `~/.local/state/baud`. Hosts sharing a home
   over NFS get separate sockets, because the machine key differs. On
   macOS it is `~/Library/Application Support/baud/run` instead, not keyed
   by machine: with the key, the socket path would leave room for usernames
   of only 18 characters within `sockaddr_un`'s 103 bytes; without it, about
   41. The launchd agent uses the same directory. Never `/tmp`.

The machine key, which also names the per-machine state directory
`<state dir>/hosts/<machine key>`, is derived like this:

1. The machine ID is the first usable of `/etc/machine-id`,
   `/var/lib/dbus/machine-id`, FreeBSD's `/etc/hostid` and macOS's hardware
   UUID (gethostuuid(2), as 32 hex digits). Each is normalized by trimming
   surrounding whitespace (the trailing newline included), lowercasing ASCII
   letters and removing every `-`. A value is unusable if, after that, it
   is shorter than 8 characters, holds anything but hex digits (systemd's
   `uninitialized` placeholder, a binary 4-byte `/etc/hostid`), or is all
   zeros.
2. With none usable, the machine ID is `host:` followed by the host name,
   trimmed and with ASCII letters lowercased. With no host name either,
   there is no key: the server needs `--runtime-dir` and `--state-dir`, and
   a client `--runtime-dir`.
3. The key is the first 8 bytes of SHA-256 over the bytes
   `baud machine key v1`, one zero byte, then the machine ID in UTF-8,
   written as 16 lowercase hex digits. For the ID
   `4c4c4544004d3110804bb4c04f4a4d32` it is `e6607ba132a1d0b8`.

The `baud` directory has mode 0700 and the socket 0600. Each side checks
the other's uid from the kernel's peer credentials and refuses a peer
running as another user. Names are 1 to 64 ASCII letters, digits, `-`, `_`
and `.`, not starting with a dot.
`baud_proto::local` builds the path for both sides.

### Local socket framing

Every connection starts with lines, and a connection that doesn't ask for
frames in the handshake stays on them (control plane only).

On the local Unix socket each control plane message is one line: a JSON
text with no newline inside it (JSON escapes newlines in strings, so compact
JSON never has one), followed by `\n`. Empty lines are ignored. A line
longer than 1 MiB is a `parse_error` (with a `null` id), after which the
server closes the connection. A connection that asked for frames in
`server.hello` switches to [frames](data-plane.md#single-stream-framing)
right after the handshake's response line; the SSH bridge carries the same
bytes.

### SSH bridge

A client reaches a server on another machine through the user's own ssh: it
runs `ssh [options] -- [user@]host '<command> proxy'`, where `<command>`
starts Baud's CLI there (`baud` unless the client is told otherwise), with
`--server=NAME` added for a server other than `default`. `baud proxy`
connects to that machine's local socket, checks the server's uid as any
local client does, and passes bytes between it and its own stdin and stdout,
both ways, without reading them. The client then does the version handshake
with the server through it, as on the local socket: the bytes are the same.

- ssh authenticates the person; Baud adds nothing to it. The server sees a
  local client of the user ssh logged in as, so that connection has `full`
  access.
- The destination comes after `--`, and a client MUST refuse one that
  starts with `-` (in the user part or the host part), so it can never be
  read as an ssh option.
- The client asks for no terminal (`-T`). Anything a shell startup file
  prints on stdout there comes before the handshake's answer and breaks
  it; clients say so.
- `baud proxy` ends when the server closes the socket. When its stdin
  ends, it shuts the socket's write side and waits for the server to close,
  so answers to what came last still get out. It prints nothing of its own
  on stdout; failures go to stderr with the CLI's exit codes (4: no server
  listening there).
- Clients tell failures that dialing again won't fix (ssh refused the login
  or the host key, exit status 126 or 127 for a `baud` that is missing or
  can't run, text before the handshake) from those that may pass (no
  server running yet, a dropped network), and stop dialing on the former.

## Connection lifecycle

1. The transport connects and authenticates (or, locally, the server checks
   peer credentials).
2. The client sends the version handshake (below). Nothing else takes
   effect until it succeeds, but a client may send its next messages right
   behind it without waiting for the answer (pipelining; see the rules
   below).
3. The client attaches to panes (`block.subscribe`) and receives a snapshot
   of each, then their output, on the data plane. See
   [data-plane.md](data-plane.md#attach).
4. Either side closes the transport. Panes keep running on the server.
   When a client closes it, the server still handles every call and frame
   that reached it before, though their answers go nowhere. A transport may
   throw away what is still on its way when it closes (killing ssh does),
   so a client that has just sent input SHOULD wait briefly for its
   [input acks](data-plane.md#input-acks) first.

A client that reconnects passes the output offset its terminal is at
(`resume`) when it subscribes again, and carries on from there without a
snapshot if the server still has the output since
([data-plane.md](data-plane.md#resuming)).

- **TODO**: reconnecting after a network change on QUIC (connection
  migration may keep the connection, so no resume is needed).
- **TODO**: keepalives and idle timeouts, but for QUIC's
  ([QUIC](#quic)).

## Version handshake

Tracked in #31.

A protocol version is a single non-negative integer. It goes up on every
incompatible change. Version **0** is the unstable development protocol:
until version 1, any change may break it and both sides must run the same
build line. Which changes count as compatible takes effect when the protocol
freezes for version 1 (#106). A new method is compatible; peers discover it
with `api.list`.

**TODO** (#106): whether adding an optional field is compatible. Today every
decoder rejects unknown fields, so a new field in a result would break an
older client. Two options:

- Lenient (recommended): decoders ignore unknown fields in results, error
  `data` and server notifications, and those schemas allow extra members.
  Params stay strict; a client checks `api.describe` before sending a new
  optional param. Adding a field is then compatible.
- Strict: keep every object closed and count any added field as an
  incompatible change that raises the version.

The handshake is the control plane method `server.hello`, the client's first
call on every connection:

```json
{"jsonrpc": "2.0", "id": 1, "method": "server.hello",
 "params": {"protocol": {"min": 0, "max": 0},
            "client": {"name": "baud-gtk", "version": "0.1.0"}}}
```

The server picks the highest version in both its range and the client's:

```json
{"jsonrpc": "2.0", "id": 1,
 "result": {"protocol": 0, "server": {"name": "baud-server", "version": "0.1.0"},
            "scope": "full",
            "instance": "7f0c6a52-6a0f-4f0e-9d3c-2f1b8f0f7a11"}}
```

If the ranges don't overlap, the server answers with `unsupported_version`
(-32001), puts its own range in `data`
([schema](schemas/errors/unsupported_version.data.json)), and closes the
connection:

```json
{"jsonrpc": "2.0", "id": 1,
 "error": {"code": -32001, "message": "Unsupported protocol version",
           "data": {"supported": {"min": 2, "max": 3}}}}
```

Rules:

- The client MUST send `server.hello` before anything else, and only once.
- The client MAY pipeline: send further messages right after the hello,
  without waiting for its response, on any transport. The server handles them
  in order after the hello, in the framing the hello asked for. QUIC 0-RTT
  depends on this ([QUIC](#quic)).
- If the hello fails, the server closes the connection after its error when
  the failure is `unsupported_version`, and pipelined messages get no answer.
  On any other failure the connection stays on lines: a pipelined request
  gets `handshake_required`, and pipelined frames, which aren't lines, get
  `parse_error`. A client that pipelined SHOULD close the connection on a
  failed hello.
- The server MUST answer any other request before a successful handshake with
  `handshake_required` (-32000), and MUST ignore notifications sent before it.
- The server sends nothing on the data plane before the handshake succeeds.
- `name` and `version` are informational (logs, the client list). Neither side
  may decide compatibility from them.
- The handshake has to be readable before the peers agree on a version, so
  its framing never changes: on single-stream transports it is one line each
  way, whatever comes after it.
- The result's `scope` is the connection's access scope (`full`, `input`,
  `read-only`, `session:<uuid>:read-only` or `session:<uuid>:input`; `full`
  on the local socket), so a client can hide what it can't do, such as
  typing on a read-only connection. It is informational: the server checks
  every call and frame against the scope whatever the client shows
  ([control-plane.md](control-plane.md#access-scopes)).
- The result's `instance` names this run of the server: an opaque string,
  made when it starts and never used again. A client that reconnects compares it with
  the one it had: only if they are equal may it resume panes from the
  offsets it has, or send input it held back while disconnected
  ([data-plane.md](data-plane.md#resuming)). It is optional; a missing one
  counts as different.
- The optional `framing` param (`"lines"`, the default, or `"frames"`) picks
  how the connection is framed after the handshake
  ([data-plane.md](data-plane.md#single-stream-framing)).

Open:

- **TODO**: capability flags for optional features, or whether `api.list` is
  enough. (#31)
- **TODO**: whether the server may support several versions at once, and for
  how long after a bump. (#31)
- **TODO**: the method name. `server.hello` is a placeholder. (#31)

## Related issues

| Issue | Topic |
|---|---|
| #24 | Control plane: JSON-RPC 2.0 with JSON Schemas generated from Rust types |
| #25 | Data plane: binary frames with per-frame acks |
| #26 | Attach: snapshot, scrollback and sequenced output |
| #27 | Downstream flow control from app-level acks |
| #28 | Snapshot-on-lag with a bounded client backlog |
| #29 | Input stream, output coalescing and flush on input |
| #30 | Pane size policy for multiple clients |
| #31 | Protocol version handshake |
| #54 | Pairing a new device |
| #56 | Key rotation, revocation and local recovery |
