# Data plane

Status: **skeleton**. See [protocol.md](protocol.md) for transports and the
handshake.

The data plane carries terminal I/O as binary frames: output from server to
client, keystrokes and resizes from client to server, and the acks that drive
flow control. It is built so that a client on a slow or lossy link never
stalls the server, the PTY or any other client, and so that typing and Ctrl-C
stay responsive while a pane floods output.

## Frames

Tracked in #25.

Every frame has a small fixed header followed by an optional payload. The
header names the frame type, the pane, a 64-bit position field whose meaning
depends on the type, and the payload length.

Frame types, by direction:

| Direction | Type | Position field | Payload |
|---|---|---|---|
| server → client | output | pane byte offset of the payload's first byte | raw PTY output |
| server → client | snapshot | pane byte offset the screen is current to | serialized screen state |
| client → server | input | — | keystrokes or pasted text |
| client → server | resize | — | new size |
| client → server | ack | see [Acks](#acks) | — |

- **TODO**: the exact header layout, byte order, type codes and maximum
  payload size. The netsim prototype used
  `[type u8][pane u8][position u64 LE][len u32 LE]`; a pane id needs more than
  one byte. (#25)
- **TODO**: how a frame names a pane: the full block id, or a short
  per-connection handle assigned at attach. (#25, #26)
- **TODO**: custom header or CBOR. (#25)
- **TODO**: snapshot encoding: what it carries from the server's terminal
  state (screen, styles, cursor, modes, images) and its size budget. (#26)
- **TODO**: whether resize belongs here or on the control plane. (#30)

## Ordering per transport

On QUIC, input has its own stream and each pane's output has its own stream,
so a flooding pane can't delay echo in another one.

On WebSocket and the SSH bridge (and the local socket), **all panes share one
ordered stream**, together with input and the control plane. There is no
per-pane transport stream to lean on, so:

- Flow control MUST work from app-level acks and per-pane windows alone (rules
  below), never from transport stream state.
- A sender SHOULD keep frames small enough that one pane's frame doesn't hold
  up another pane's for long.
- Within one pane, frames arrive in order on every transport. Across panes,
  only the single-stream transports guarantee an order, and receivers MUST NOT
  rely on it.

**TODO**: frame size limits and interleaving on single-stream transports.
(#25)

## Acks

Tracked in #25 and #27.

The client acks output and snapshot frames per pane. The server times each
frame from the moment it writes it to the transport to the moment the ack
arrives; that write-to-ack time is the RTT flow control uses (rule 1).

- **TODO**: ack contents: cumulative wire bytes received per pane (as in the
  prototype) or per-frame sequence numbers; ack frequency and delayed acks.
  (#25, #27)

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

**TODO**: initial window, minimum and maximum window, how the minimum RTT ages
out. (#27)

### 3. Send right away after input

Output is coalesced to about one frame (16 ms) so a flood doesn't turn into
thousands of tiny frames. But when the user has just typed into a pane, the
server sends that pane's output immediately instead of waiting for the next
frame tick; otherwise coalescing adds up to 16 ms to every echo and Ctrl-C.
Input travels on its own high-priority path (its own stream on QUIC).

- **TODO**: how long "just typed" lasts. (#29)

### 4. Cap the backlog, then snapshot

Each client's queued output for a pane is capped at about two windows. Past
that, the server drops the backlog and marks the pane for a snapshot: when the
window opens again, the client gets a fresh snapshot instead of the skipped
bytes. A slow client then costs well under 1 MB of server memory instead of
growing with the flood, and the PTY reader never blocks on a client.

- **TODO**: per-client versus per-pane caps when a client watches many panes.
  (#28)

## Attach

Tracked in #26.

On attach, the server sends a snapshot of the pane's visible screen plus
recent scrollback, serialized from its own terminal state, then streams output
frames with byte offsets that continue from the snapshot's.

A pane's byte offset counts the bytes of PTY output the server has fed to its
terminal, from 0 when the program starts. A snapshot at offset `n` reflects
output bytes `0..n` and nothing after, so the output frames that follow it
start at `n`. An offset is wherever a PTY read ended, so it can fall inside an
escape sequence or a UTF-8 character.

After a snapshot-on-lag the client has skipped output it never saw. It fetches
the skipped scrollback from the server on demand. The server reads scrollback
as a range of lines numbered from the oldest it still keeps, so numbers shift
as old lines are trimmed; each read reports the offset it was taken at and how
many lines there were.

- **TODO**: the attach and detach calls (control plane), how much scrollback
  an attach sends, and the scrollback fetch call. (#26)
- **TODO**: how a snapshot whose offset falls inside an escape sequence or a
  UTF-8 character carries the parser state, or whether the server only
  snapshots between sequences. (#26)
- **TODO**: how a client that reconnects resumes from its last offset instead
  of a full snapshot. (#26)

## Pane size

Tracked in #30. A pane has one size. By default the most recently active
client sets it; other clients letterbox or scale. The policy is configurable.

- **TODO**: what counts as "active", and how a client learns the size it
  should render at. (#30)
