# Data plane

Status: **draft**. Frames, acks, attach, the send window, output
coalescing, snapshot-on-lag and pane sizes are settled for protocol
version 0. See
[protocol.md](protocol.md) for transports and the handshake.

The data plane carries terminal I/O as binary frames: output and pane
sizes from server to client, keystrokes and viewport sizes from client to
server, and the acks that drive flow control. It is built so that a client on a slow or lossy link never
stalls the server, the PTY or any other client, and so that typing and Ctrl-C
stay responsive while a pane floods output.

## Frames

Tracked in #25. `baud_proto::frame` implements this section.

Every frame is an 18-byte header followed by a payload. Integers are
little-endian.

| Bytes | Field | Meaning |
|---|---|---|
| 0 | `type` | the frame type (table below) |
| 1 | `flags` | bit 0 is `more` on a snapshot frame ([Snapshots](#snapshots)); every other bit, and every bit on other types, is 0 |
| 2–5 | `pane` | u32: the pane handle, or 0 for a frame that isn't about a pane |
| 6–13 | `seq` | u64: the sequence number; its meaning depends on the type |
| 14–17 | `len` | u32: the payload's length in bytes, at most 1 MiB (1,048,576) |
| 18– | payload | `len` bytes |

A custom header rather than CBOR: every field has a fixed place and size, so
a receiver checks the header before it reads (or allocates for) the payload,
and an output frame's payload is the PTY bytes as they are.

Frame types:

| Code | Type | Sent by | `pane` | `seq` | Payload |
|---|---|---|---|---|---|
| `0x01` | control | both | 0 | 0 | one JSON-RPC message: UTF-8 JSON text with no newline, not empty |
| `0x10` | output | server | handle | pane output offset of the payload's first byte | PTY output, not empty |
| `0x11` | snapshot | server | handle | pane output offset the snapshot was taken at | a part of the snapshot ([Snapshots](#snapshots)), not empty |
| `0x12` | closed | server | handle | pane output offset the stream ended at | empty |
| `0x13` | resized | server | handle | pane output offset the new size starts at | 4 bytes: `cols`, `rows` (u16 each, not 0) |
| `0x14` | input_ack | server | handle | the input offset the server has dealt with input up to: the end of an input frame | 1 byte: what became of it, 0 taken, 1 dropped, 2 refused ([Input acks](#input-acks)) |
| `0x20` | input | client | handle | input offset of the payload's first byte | keystrokes or pasted text, not empty |
| `0x21` | viewport | client | 0 | 0 | 5 bytes: `cols`, `rows` (u16 each; both 0 for none), then the cause (1 the user, 0 not) |
| `0x22` | ack | client | handle | the acked frame's `seq` | 1 byte: the acked frame's type code |

A receiver MUST reject a frame that breaks any of these rules: an unknown
type, a `flags` bit the type doesn't define, a `pane` of 0 where the table names a handle
or nonzero where it says 0, a nonzero `seq` where the table says 0, a `len` over
1 MiB or outside what the type allows, a control payload that isn't UTF-8 or
holds a newline, an ack whose payload names a type that isn't acked (only
output and snapshot), an input ack whose outcome isn't 0, 1 or 2, a resized
frame with a 0 in its size, a viewport frame
with one of `cols` and `rows` 0 but not both or a cause other than 0 or 1, or a
frame from the wrong side. A stream can't be
resynchronized after a bad frame, so the receiver closes the connection; a
server first sends a control frame with a JSON-RPC error response (`null`
id): `parse_error` for bytes that aren't a valid frame, `invalid_request` for
a valid frame that breaks the rules below (an ack for a frame never sent, an
input offset out of step, a handle never given out).

Because decoding is strict, every valid frame has exactly one encoding.

Sizes travel as frames rather than control plane calls: a viewport report
goes with input, on the high-priority path (its own stream on QUIC), and a
pane's new size is marked in its output stream at the byte it applies from
([Pane size](#pane-size)).

### Panes and offsets

- **Pane handles.** A frame names a pane by a per-connection *handle*, a
  nonzero u32 the server gives out when the client subscribes to the pane
  (`block.subscribe`, see [control-plane.md](control-plane.md)), not by its
  16-byte block id. A handle stays valid until its block closes (the server
  then sends a `closed` frame for it) or the response to `block.unsubscribe`;
  it is never reused on the same connection.
  Frames for a retired handle that were already in flight (acks, input) are
  ignored; frames for a handle the server never gave out are a protocol error.
- **Output offsets.** An output frame's `seq` is the pane's byte offset of its
  first payload byte: bytes of PTY output since the program started, the same
  numbering snapshots use ([Attach](#attach)). Within one pane, each output
  frame starts where the previous one ended, or where the snapshot before it
  was taken ([Snapshot-on-lag](#snapshot-on-lag)). The plan's "per-block
  sequence numbers" are these offsets.
- **Input offsets.** An input frame's `seq` counts the input bytes sent to
  the pane before it: from the subscribe result's `input_offset` on, which
  is 0 unless the subscribe named an input stream
  ([Input acks](#input-acks)). Each input frame MUST start where the
  previous one ended, so the server can tell lost or repeated input from new
  input.

### Subscribing

After `block.subscribe` answers, frames for the new handle follow on the
same connection: the snapshot frames if the result says `"snapshot": true`,
then output frames starting at the result's `offset` ([Attach](#attach));
none comes before the response. If the client falls behind, a
[snapshot-on-lag](#snapshot-on-lag) can come at any point after that, even
before the first output frame: after a resume, in place of the rest of the
replay. Resized frames come between output frames, at the offsets where
the pane's size changed ([Pane size](#pane-size)); a stream that resumes
without a snapshot starts with one. After `block.unsubscribe` answers, none follows. When the block
closes (its program exited, or a client closed it), the server sends the rest
of its output, then a `closed` frame, and retires the handle.

The server writes input frames to the pane's program in order. If the
program has stopped reading and its input queue is full, the server drops the
frame. Either way it acks it ([Input acks](#input-acks)).

Input frames need a scope that may send input to the pane's session
([control-plane.md](control-plane.md#access-scopes)): `read-only` and
`session:<uuid>:read-only` may subscribe and ack, but not type. The server
drops a refused input frame without writing any of it, and the first time
on each pane handle answers with a `permission_denied` error response
(`null` id) on the control plane. It acks every refused frame as refused. The connection stays open and the
subscription keeps streaming, so a viewer that sends a key stays attached.

### Input acks

Tracked in #203. The server acks every input frame with an `input_ack`
frame: the pane's handle, the input offset the frame ended at, and what
became of it: 0, taken (queued for the program, which gets it unless it
exits first); 1, dropped (the program isn't reading and its queue is full,
or its block is closing); 2, refused (the connection may not type into the
pane). A client keeps input until it is acked. Input acks go with control
frames, ahead of output, and never wait for a pane's send window; on QUIC
they come on the control stream. They aren't acked, and a client ignores
one for a handle it retired.

Acks alone don't tell a client that lost its connection what became of
input it sent just before: its acks may have been lost too. An *input
stream* does. A client names one in `block.subscribe` (`input_stream`: 1
to 64 ASCII letters, digits, `-` and `_`, random, say 16 bytes in hex, one
per pane it follows, kept while it holds input for the pane). Input offsets
then count the bytes of that stream across connections: the server
remembers, per pane, how much of each stream it has dealt with (taken,
dropped or refused), and the result's `input_offset` says where this
subscription starts. The client sends again what it sent from there on,
then what it held while disconnected. The server skips input of a stream it
has dealt with already, so input that a dropped connection did deliver
isn't typed twice, even if the old connection is still sending. A stream
starts with the first input to it that the connection may type: naming it
in a subscribe, or input that is refused, makes none, so watching never
pushes another client's stream out. A pane remembers its 64 most recently
used streams; a stream it forgot starts again at 0. A client that gets an `input_offset` below the input it still
holds can't tell what reached the program, and sends none of it again
rather than risk typing it twice. Streams live as long as the server's
run: after a restart (another `instance`), every stream starts at 0, and
the client drops what it held ([Resuming](#resuming)).

The resync request a client may send as QUIC early data may name the
pane's `input_stream` too ([protocol.md](protocol.md#quic)), so a pane
resumed that way learns where the server stands and its unacked input is
sent again as on any other connection. Naming a stream only reads it; the
input itself waits for the handshake.

### Snapshot-on-lag

The server never lets a client hold up a pane. When a client falls too far
behind a pane ([rule 4](#4-cap-the-backlog-then-snapshot)), the server skips
the output it hasn't sent it and sends a snapshot of the pane instead, then
output from the snapshot's offset on. So a snapshot can come in the middle
of a pane's stream, not only first: its offset is past the end of the
output before it, and the client replaces its terminal for the pane with
one rebuilt from the snapshot, as on attach.

A snapshot-on-lag carries the screen only: its `lines` is 0, and its
`scrollback` says how many lines the server holds, so the client can read
the scrollback it skipped with `block.scrollback`
([Scrollback on demand](#scrollback-on-demand)). It is acked like any
snapshot.

If the server can't take the snapshot (the pane's terminal stopped), the
pane's next output frame starts past the end of the previous one, with no
snapshot between: the client missed that output.

When a block closes while a client lags behind it, the server takes that
client's snapshot right away, before the pane's terminal goes, so the client
still sees how the pane ended. Its `closed` frame follows the snapshot, at
the snapshot's offset (which can be past the last output the server
forwarded, if the program printed while it was being stopped). A snapshot
still on its way when the block closes (the attach snapshot, say) is sent
whole first; the client acks it before the one taken at the close comes.

## Single-stream framing

On the local socket and the SSH bridge, one ordered byte stream carries
everything. It starts with line framing (one JSON-RPC message per line,
[protocol.md](protocol.md#local-socket-framing)), which is all the handshake
ever uses. In `server.hello` the client picks what follows:

- `"framing": "lines"` (the default): lines, and only the control plane.
  The `baud` CLI uses this; so can a person with `socat`.
- `"framing": "frames"`: right after the handshake's response line, both
  sides switch to frames, and every control plane message after it travels in
  a control frame.

A client asking for frames SHOULD wait for the handshake's response before
sending anything else: if the handshake fails, the connection stays on lines
(or closes, for `unsupported_version`), and bytes it sent as frames would be
read as a line. The server sends nothing on the connection between its
response line and the first frame.

Other transports, sketched so the format fits them; their issues settle the
details:

- **WebSocket**: the handshake as one text message, then one frame per binary
  message, header included.
- **QUIC** (#60; the layout in full is in
  [protocol.md](protocol.md#quic)): the handshake as one line on the first
  bidirectional stream, which then carries control frames; input and acks on
  a client unidirectional stream; each subscribed pane's output (and its
  `closed` frame) on its own server unidirectional stream. The frames are the
  same, and the `pane` field still names the pane, so nothing depends on
  which stream a frame came on.

## Ordering per transport

On QUIC, input has its own stream and each pane's output has its own stream,
so a flooding pane can't delay echo in another one.

On WebSocket and the SSH bridge (and the local socket), **all panes share one
ordered stream**, together with input and the control plane. There is no
per-pane transport stream to lean on, so:

- Flow control MUST work from app-level acks and per-pane windows alone (rules
  below), never from transport stream state.
- A sender SHOULD keep frames small enough that one pane's frame doesn't hold
  up another pane's for long. The server puts at most 64 KiB of output in a
  frame and takes turns between panes, one frame each, with control frames
  first.
- Within one pane, frames arrive in order on every transport. Across panes,
  only the single-stream transports guarantee an order, and receivers MUST NOT
  rely on it.

## Acks

Tracked in #25 and #27.

The client acks every output frame, and every snapshot once, per pane: an
ack frame with the frame's handle, its type code as the payload, and its
`seq`. A snapshot sent in several frames is acked once, after its last frame
(the one without `more`), with the snapshot's `seq`; the server counts it in
flight, all its frames' bytes, from when it writes that last frame. An ack also
covers every earlier frame of that pane, so a client MAY ack only the last of
several frames it read together; the server matches an ack to the oldest
unacked frame of that pane with that type and `seq`. An ack that matches no
unacked frame is a protocol error.

Acks are app-level, the same on every transport: the server times each frame
from the moment it writes the frame to the transport to the moment its ack
arrives, and that write-to-ack time is the RTT flow control uses (rule 1).
The server tracks, per connection and pane, the frames and bytes in flight and
the latest and minimum RTT, and builds the pane's window on them (rule 2).

A client acks output as soon as it has handed it to its terminal: at least
the last frame of each pane it read, every time it reads from the transport.
It MUST NOT hold acks back to batch them on a timer. The write-to-ack time is
the window's clock, so a delayed ack reads as a queue in the network and
shrinks the window.

## Flow control

Decided; tracked in #27, #28 and #29. These four rules come from a QUIC
prototype run on a simulated network (`crates/netsim`, whose CI gate checks
them on simulated LAN and 3G links).

### 1. Time the window from app-level acks

Each pane's send window is timed from app-level acks (frame written to frame
acked), **not** from the transport's RTT. Queueing inside the transport's own
send buffer (QUIC's included) never shows up in the transport RTT, while
write-to-ack time sees every queue. App-level acks also work the same on
WebSocket and the SSH bridge.

### 2. Size the window by delay

The per-pane window is delay-based, not sized from an estimated delivery rate
(a rate estimate gets stuck once snapshots start):

- Slow start: the window doubles while it is the limit.
- Then it grows by 1/8 per RTT while the RTT stays near its minimum.
- It shrinks by 1/4 when the RTT rises more than about 50 ms above its
  minimum.

In detail (the server's choices; a client sees only their effect):

- **Bytes.** The window counts wire bytes, frame headers included, of every
  output frame and snapshot sent on the pane's stream and not yet acked.
  Each connection has its own window per pane.
- **Bounds.** It starts at 32 KiB, shrinks to no less than 16 KiB and grows
  to no more than 4 MiB.
- **Sending.** A pane sends an output frame only while its bytes in flight
  are under its window, and cuts the frame to the room left, but not below
  4 KiB of output: a frame can go up to 4 KiB past the window. Panes whose
  window is full wait for an ack; the others go on. Control frames and
  `closed` frames don't wait for any window.
- **Snapshots.** A snapshot waits until the window has room, then goes out
  whole, even past the window: it is acked only once its last frame is in.
- **The limit.** The window is the limit when the pane has more ready to
  send (output queued, or a snapshot) than the window has room for. A pane
  whose program writes less than its window allows keeps the window it has.
- **RTT.** The RTT is the latest write-to-ack time, or the age of the oldest
  unacked frame if that is longer: a frame out for long shows a queue
  before its ack comes back.
- **Minimum RTT.** The smallest RTT of the last two minute-long periods that
  had acks, so that after the path gets slower (a laptop moving from Wi-Fi
  to a phone's hotspot) the old minimum ages out within two minutes.
- **Adjusting.** The window changes at most once per RTT, and at most once
  per 16 ms; an ack that changes nothing doesn't count. An ack's RTT can
  shrink it once, when the ack arrives. Between acks, only an unacked
  frame's age can shrink it. Growing needs an ack, since only an ack shows
  that output got through.

### 3. Send right away after input

Output is coalesced to about one frame (16 ms) so a flood doesn't turn into
thousands of tiny frames. But when the user has just typed into a pane, the
server sends that pane's output immediately instead of waiting for the next
frame tick; otherwise coalescing adds up to 16 ms to every echo and Ctrl-C.
Input travels on its own high-priority path (its own stream on QUIC).

In detail (the server's choices; a client sees only their effect):

- **Coalescing.** Per connection and pane: output that comes within 16 ms
  of the last frame that emptied the pane's queue waits until those 16 ms
  are up, then goes out together. A program that writes a little at a time
  sends about one frame per 16 ms, not one per write. Output that comes
  after a quiet spell goes at once, and a pane whose queue never empties (a
  flood) sends frame after frame as its window allows.
- **Just typed.** For 50 ms after an input frame for a pane, that pane's
  output on the same connection is not coalesced, so the echo and a quick
  redraw go out as they come. Output the input finds waiting goes at once.
  Other clients watching the pane still get it coalesced.
- **No wait** either when a whole frame of output is queued (what the
  pane's window lets one frame carry, at most 64 KiB: held output stays well
  under the backlog cap, which is 64 KiB at the smallest windows), or once
  the block has closed: the rest of its output and its `closed` frame go
  out without delay. Nor does the rest of a burst that one frame couldn't
  carry: only output after the queue was emptied waits.

### 4. Cap the backlog, then snapshot

Each client's queued output for a pane is capped at about two windows. Past
that, the server drops the backlog and marks the pane for a snapshot: when the
window opens again, the client gets a fresh snapshot instead of the skipped
bytes. A slow client then costs well under 1 MB of server memory instead of
growing with the flood, and the PTY reader never blocks on a client.

In detail:

- **The cap.** Output queued for the client and not yet sent, per connection
  and pane: two of that pane's windows, and never less than 64 KiB (below
  that a backlog costs less to send than the 16 KB snapshot that would
  replace it). Output in flight doesn't count; the window bounds that.
- **Per pane.** Each pane has its own cap, as it has its own window; there
  is no separate cap per client. A pane's window only grows while the client
  keeps up with it, so a client watching many panes over a slow link has
  small windows, and small caps, on all of them.
- **Lagging.** Past the cap, the server drops the backlog and forwards none
  of the pane's output to that client until the snapshot. A snapshot
  already queued (an attach's, or an earlier snapshot-on-lag) still goes
  first; dropping it could starve the pane, if each new one were overtaken
  before it went out. The client then gets a fresh one too.
- **The snapshot.** Once the window has room, the server takes the snapshot
  at the pane's current offset and sends it
  ([Snapshot-on-lag](#snapshot-on-lag)). Taking it then, not when the
  backlog was dropped, makes it as fresh as it can be when it goes out.

## Attach

Tracked in #26.

On attach (`block.subscribe`, see [control-plane.md](control-plane.md)), the
server sends a snapshot of the pane: its screen, plus as much recent
scrollback as the client asks for (none by default), serialized from its
own terminal state. Output frames follow, with byte
offsets that continue from the snapshot's. A client that resumes from an
offset its terminal is already at gets the output from there instead, if the
server still has it ([Resuming](#resuming)).

A pane's byte offset counts the bytes of PTY output the server has fed to its
terminal, from 0 when the program starts. A snapshot at offset `n` reflects
output bytes `0..n` and nothing after, so the output frames that follow it
start at `n`. An offset is wherever a PTY read ended, so it can fall inside an
escape sequence or a UTF-8 character; the snapshot carries that state too.

### Snapshots

A snapshot is one message, sent in snapshot frames of at most 64 KiB of
payload each, like output. Every frame has the snapshot's offset as its
`seq`, and every frame but the last sets `more` (flags bit 0). The client
joins the payloads in order; once a frame without `more` arrives it has the
whole snapshot, and acks it once. No other frame for that pane comes between
a snapshot's frames.

The joined payload is a 12-byte header, then VT bytes. Integers are
little-endian.

| Bytes | Field | Meaning |
|---|---|---|
| 0–1 | `cols` | u16: the pane's width in cells, not 0 |
| 2–3 | `rows` | u16: the pane's height in cells, not 0 |
| 4–7 | `lines` | u32: lines of scrollback the VT bytes rebuild above the screen |
| 8–11 | `scrollback` | u32: lines of scrollback the pane held at the snapshot's offset, `lines` of them included |
| 12– | VT bytes | the terminal's state, as bytes to feed a terminal |

Fed to a new terminal of `cols` by `rows` (with room for at least `lines`
lines of scrollback), the VT bytes rebuild the pane's terminal as of the
snapshot's offset:

- the newest `lines` lines of scrollback, then the screen, with their text,
  styles, hyperlinks and soft wraps;
- the cursor (position, style, visibility, and a pending wrap at the right
  margin);
- the terminal modes (application cursor keys and keypad, bracketed paste,
  mouse reporting, auto-wrap, focus reporting and the like), including the
  alternate screen;
- the parser's state: if the offset falls inside an escape sequence or a
  UTF-8 character, the bytes of it received so far come last, so the output
  frames that follow finish it. A sequence that is still open past 64 KiB is
  cut back to its introducer.

What isn't rebuilt yet: the palette (OSC 4/10/11 changes) and the window
title, images, and while the alternate screen is active, the primary screen
behind it (only the alternate screen and its cursor are rebuilt). Exactly
which minor state (scroll region, tab stops, character sets) a snapshot
carries can differ between server builds; a client MUST NOT depend on more
than the list above.

The VT bytes are ordinary terminal output, so a client feeds them to the same
terminal engine as output frames, and needs no parser of its own. They
carry no title or OSC 7501/7577 sequences; the control plane reports those.

`block.subscribe` takes `scrollback`, the most lines the snapshot carries
(default 0: the screen only). Lines it leaves out, numbered
`0..scrollback - lines` from the oldest the server keeps, can be read later
with `block.scrollback`.

- Size budget (#33): 16 KB per snapshot, at most 32 KB, so that a
  snapshot shows quickly on a slow link, whether it is an attach or a
  recovery from snapshot-on-lag (#28). Snapshots are not compressed. The
  screen alone fits: real programs measured at most about 16 KB, text
  workloads under 30 KB; truecolor art drawn with a colour per cell (up to
  665 KB) is an accepted exception. Scrollback doesn't fit: 1,000 lines are
  55-207 KB (62-117 KB for real programs). Measurements in
  [crates/vt/README.md](../crates/vt/README.md#snapshot-sizes-issue-33).
- Screen first (#154). Scrollback comes before the screen in a snapshot's
  VT bytes, so a client can show nothing until the whole snapshot is in:
  on a 3G link (1 Mbit/s down), the network simulator (`crates/netsim`)
  shows the first screen after about 2 s with 1,000 lines and 0.3-0.5 s
  with the screen alone. So an attach carries the screen only unless the
  client asks for more, and the client reads the scrollback afterwards
  with `block.scrollback` ([Scrollback on demand](#scrollback-on-demand)).
  A client on a fast link (the local socket) MAY pass a `scrollback` at
  subscribe instead.

### Scrollback on demand

A client fetches scrollback the snapshot left out with `block.scrollback`,
also after a snapshot-on-lag (#28), when it has skipped output it never saw.
The server reads scrollback as a range of lines numbered from the oldest it
still keeps, so numbers shift as old lines are trimmed; each read reports the
offset it was taken at and how many lines there were. A read returns up to
1,000 lines, and stops early rather than return more than 128 KiB, so the
response fits in one control frame; a client reads on from where it stopped.
It returns the lines as VT bytes (in a JSON string) that, fed to a new
terminal of the pane's width, write them one per line, styles included,
starting at the cursor; the lines' order and soft wraps are kept.

A read's answer takes the link while it is in flight, and on the
single-stream transports a control frame goes ahead of output, so a large
read delays echo. On a slow link a client SHOULD read a few KB at a time (a
`count` of a few dozen lines: a real line is 60-110 bytes of VT text), one
read in flight, newest lines first, or only as the user scrolls toward
them. On 3G, reading 1,000 lines in 4 KB reads left typing echo as it was
without them; in 16 KB reads, or in one read of all of them (117 KB), echo
was 50-90 ms slower at p50 while they loaded. On the local socket, reads of 1,000 lines are
fine.

### Resuming

A client that already has the pane's terminal up to offset `k` (it lost its
connection, or unsubscribed for a while) passes `resume: k` to
`block.subscribe`. If the server still has the pane's output from `k` on, the
result says `"snapshot": false` and `offset: k`, and output frames follow
from `k`: the client's terminal carries on as if it had never left. Otherwise
the server sends a snapshot as on any attach, and the result's `offset` is
the snapshot's. A `resume` past the pane's current offset is an error
(`invalid_params`).

The server keeps at least the last 64 KiB of each pane's output for this,
and resumes from no further back than 64 KiB: that is the backlog cap of a
new subscription ([rule 4](#4-cap-the-backlog-then-snapshot)), so a longer
replay would be dropped for a snapshot at once. A client further behind gets
a snapshot, which on a slow link also shows the current screen sooner.
On QUIC a reconnecting client can send its handshake and these
subscribes as 0-RTT early data, before the TLS handshake completes, so the
output since `k` starts coming back one round trip sooner. That resync
request is the only thing early data may carry
([protocol.md](protocol.md#quic)).

An offset only means something for one run of the block's program: a
client resumes only from an offset it got from this server since that
program started. A server restart starts every program again, and gives
`server.hello` another `instance` ([protocol.md](protocol.md#version-handshake)):
a client that finds another one there subscribes without `resume`, and
throws away input it was holding for the old programs, telling the person,
rather than type it into the new ones. How a client tells runs apart once a
block's program can be restarted while the server runs is left to #69.

## Pane size

Tracked in #30 and #195. A pane has one size, so a window has one size in
cells, shared by every client that shows it; all windows of a session
share it too. The session's *size policy* picks it from the viewports of
the clients attached to the session; a client whose viewport is another
size letterboxes or scales the window.

### Attaching and viewports

A client shows a session by attaching to it (`session.attach`, see
[control-plane.md](control-plane.md#sizes-and-attaching)), on a
connection that asked for frames. A connection is attached to one session
at a time. It reports its *viewport*, the cells it has to show a window
in, with a viewport frame: `cols` and `rows`, or both 0 while it shows
none (minimized, or in the background). It sends one when it attaches
(before or after the call), and again whenever the viewport changes. The
frame's cause says whether the person caused the change (dragging a
desktop window, a "take over size" action) or the system did (rotation,
an on-screen keyboard coming up, a window getting focus). A viewport
the server has received before the attach call takes effect on attach.
On one stream (the local socket) a viewport frame sent before the call
always arrives first. Over QUIC it travels on the input stream and the
call on the control stream, so it may arrive after the call, and
`session.attach` can still return the old sizes; the windows then resize
when it lands. Either way a client follows sizes from its panes' resized
frames (and `layout_changed` events), not from the attach result alone.

A viewport frame needs a scope that may send input
([control-plane.md](control-plane.md#access-scopes)): through the policy it
can change the size of the session's programs, which a viewer may not. The
server drops a refused one, and the first time answers with a
`permission_denied` error response (`null` id); the connection stays open.

### The policy

- **Latest active** (the default): the attached client that acted most
  recently sets the size. Acting is attaching, sending input (an input
  frame for any pane: keys, pastes, mouse), and a viewport change the user
  caused. A change the system caused is recorded but isn't activity, so a
  phone's keyboard coming up doesn't take the size from the desktop being
  typed on. Focus alone isn't activity either.
- **Smallest**: each dimension's minimum across attached clients'
  viewports, so every client shows the whole window.
- **Fixed**: always one size, whoever is attached.

Clients with no viewport don't count. When no attached client has one
(under latest active or smallest), the windows keep the size they have;
a new session starts at 80x24 (or the fixed size), and a new window takes
its session's size. Whatever the policy picks is held to the largest pane: at
most 4096 cells a side and 4,194,304 (2^22) in all. Past that, each side is
cut to 4096, then the rows to what the cell limit leaves for the columns
(a 65535x65535 viewport gives 4096x1024 windows). The server clamps rather
than refuse the frame, so the client gets the largest window there is and
scales it; a terminal that size would take all the memory there is. A
client refuses a pane past these limits (`CellSize::fits` in `baud-proto`). The server's default policy comes from its config; a
per-session override is saved with the session (no call sets it yet).

### What a client renders at

- **Panes.** A pane's size is in its snapshot's header, and every change
  after that comes as a resized frame in the pane's stream, at the output
  offset the new size starts at: output before it was produced for the old
  size, output from it on for the new one. The client resizes its terminal
  for the pane between the two, so nothing is drawn at a size it wasn't
  written for. Resized frames aren't acked and don't wait for the window,
  but never overtake the pane's earlier output. A client waiting for a
  snapshot-on-lag gets no resized frames until it: the snapshot's header
  carries the size. A stream that resumes without a snapshot starts with a
  resized frame giving the pane's size at the resume offset, then any
  resizes since.
- **Windows.** `session.list` and `session.attach` give each window's
  `size`, its `effective_size` (the size, grown where its layout needs more
  to give every block 2x1 cells) and each block's cell rect within it.
  Clients draw these rects rather than round the layout themselves.
  Window sizes change for every attached client at once, and splits,
  closes and dividers move the rects: a client follows both with the
  `layout_changed` event ([control-plane.md](control-plane.md#events)).
- **Who sets it.** A client sets the size when the window's size is its
  viewport. Otherwise it letterboxes a smaller window (draws it at its
  real size, centered, on the theme background) or scales a larger one
  (the font down to a readable floor, about 70%, then pans to follow the
  cursor). A text client in another terminal can't scale: it shows the
  part that fits, or a frame around the part it has.
