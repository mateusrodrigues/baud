# Control plane

Status: **skeleton**. Tracked in #24. See [protocol.md](protocol.md) for
transports, the connection lifecycle and the version handshake.

The control plane is [JSON-RPC 2.0](https://www.jsonrpc.org/specification).
It carries everything that isn't terminal I/O. The API describes itself:
every method has a JSON Schema for its params and its result, generated from
the Rust types in `crates/proto` and checked in under [schemas/](schemas/).

## Envelope

Three kinds of message, each a JSON object:

| Kind | Members | Answer |
|---|---|---|
| Request | `jsonrpc`, `id`, `method`, optional `params` | exactly one response with the same `id` |
| Notification | `jsonrpc`, `method`, optional `params` (no `id`) | none |
| Response | `jsonrpc`, `id`, and exactly one of `result` or `error` | — |

Schemas: [request](schemas/jsonrpc/request.json),
[notification](schemas/jsonrpc/notification.json),
[response](schemas/jsonrpc/response.json),
[error](schemas/jsonrpc/error.json).

Baud's rules on top of JSON-RPC 2.0:

- `jsonrpc` MUST be exactly `"2.0"`.
- `id` is a string or an integer. Fractional numbers and `null` are not valid
  request ids. A response's `id` is `null` only when the request's id couldn't
  be read (for a parse error or an invalid request).
- `params`, when present, is an object or an array. Baud's methods take an
  object (named params); a method with no params accepts `{}` or no `params`
  member.
- Wherever a schema says object, only an object is accepted: params, results
  and error members given as positional arrays are invalid.
- `"error": null` and a missing `id` don't make a valid response: an error
  response has an `error` object and an `id` member, which may be `null`.
- Unknown members in the envelope are an invalid request. Inside `params`,
  unknown fields are rejected as invalid params unless a method's schema says
  otherwise.
- Both sides may send requests and notifications. The server uses
  notifications to push events.

Receivers classify a message by its members: `method` and `id` make a request,
`method` alone a notification, anything else a response.

- **TODO**: batches (a top-level array). JSON-RPC allows them; Baud may reject
  them with `invalid_request` instead. (#24)
- Delimiting: on the local socket and the SSH bridge each message is one
  line ([protocol.md](protocol.md#local-socket-framing)), or, on a
  connection that asked for frames in the handshake, one control frame
  ([data-plane.md](data-plane.md#single-stream-framing)).
- **TODO**: request ids: whether each side picks its own freely, limits on
  in-flight requests, cancellation of a long call. (#24)

## Method naming

`family.verb`, lowercase, words joined with `_`: `session.new_split`,
`block.set_label`. A name has at least two dot-separated segments; each starts
with a lowercase letter and contains only lowercase ASCII letters, digits and
`_`. Methods specific to a kind of block nest one level deeper, such as
`block.terminal.title`, so non-terminal blocks can add their own.

Families:

| Family | For |
|---|---|
| `server.*` | the server itself: handshake, info |
| `api.*` | introspection: list and describe methods |
| `session.*` | sessions, windows and layout |
| `block.*` | panes and other blocks |
| `client.*` | connected clients |
| `events.*` | event subscriptions |

- **TODO**: the methods in each family beyond the placeholders below.

## Methods so far

Their shapes may change until protocol version 1.

| Method | Params | Result | What it does |
|---|---|---|---|
| `server.hello` | [params](schemas/methods/server.hello.params.json) | [result](schemas/methods/server.hello.result.json) | the version handshake ([protocol.md](protocol.md#version-handshake)) |
| `api.list` | [params](schemas/methods/api.list.params.json) | [result](schemas/methods/api.list.result.json) | every method the server offers, with a one-line summary |
| `api.describe` | [params](schemas/methods/api.describe.params.json) | [result](schemas/methods/api.describe.result.json) | one method's params and result schemas |
| `session.create` | [params](schemas/methods/session.create.params.json) | [result](schemas/methods/session.create.result.json) | a new session with one window and one block running a program |
| `session.list` | [params](schemas/methods/session.list.params.json) | [result](schemas/methods/session.list.result.json) | every session with its windows and blocks |
| `session.attach` | [params](schemas/methods/session.attach.params.json) | [result](schemas/methods/session.attach.result.json) | attach this connection to a session, so its windows fit the client's viewport |
| `session.detach` | [params](schemas/methods/session.detach.params.json) | [result](schemas/methods/session.detach.result.json) | detach this connection from its session |
| `session.close` | [params](schemas/methods/session.close.params.json) | [result](schemas/methods/session.close.result.json) | close a session and stop its programs |
| `session.new_window` | [params](schemas/methods/session.new_window.params.json) | [result](schemas/methods/session.new_window.result.json) | add a window (tab) running a program, and make it active |
| `session.select_window` | [params](schemas/methods/session.select_window.params.json) | [result](schemas/methods/session.select_window.result.json) | make a window its session's active one |
| `session.move_window` | [params](schemas/methods/session.move_window.params.json) | [result](schemas/methods/session.move_window.result.json) | move a window to another place among its session's tabs |
| `session.focus_block` | [params](schemas/methods/session.focus_block.params.json) | [result](schemas/methods/session.focus_block.result.json) | focus a block, and make its window active |
| `session.set_label` | [params](schemas/methods/session.set_label.params.json) | [result](schemas/methods/session.set_label.result.json) | set or clear a session's label |
| `session.set_window_label` | [params](schemas/methods/session.set_window_label.params.json) | [result](schemas/methods/session.set_window_label.result.json) | set or clear a window's label |
| `session.new_split` | [params](schemas/methods/session.new_split.params.json) | [result](schemas/methods/session.new_split.result.json) | split a block; the new half runs a program and takes the window's focus |
| `session.resize_block` | [params](schemas/methods/session.resize_block.params.json) | [result](schemas/methods/session.resize_block.result.json) | move the divider on one side of a block, by a fraction of its split or to a column or row |
| `session.close_block` | [params](schemas/methods/session.close_block.params.json) | [result](schemas/methods/session.close_block.result.json) | close a block and stop its program |
| `block.subscribe` | [params](schemas/methods/block.subscribe.params.json) | [result](schemas/methods/block.subscribe.result.json) | attach: stream a block's snapshot and output to this connection; returns its pane handle and starting offset |
| `block.unsubscribe` | [params](schemas/methods/block.unsubscribe.params.json) | [result](schemas/methods/block.unsubscribe.result.json) | stop streaming a block's output |
| `block.scrollback` | [params](schemas/methods/block.scrollback.params.json) | [result](schemas/methods/block.scrollback.result.json) | read a range of a block's scrollback lines as VT bytes |
| `block.capture` | [params](schemas/methods/block.capture.params.json) | [result](schemas/methods/block.capture.result.json) | read a block's screen, and optionally its newest scrollback, as plain text |
| `block.send` | [params](schemas/methods/block.send.params.json) | [result](schemas/methods/block.send.result.json) | type text into a block, as if from its keyboard |
| `block.set_label` | [params](schemas/methods/block.set_label.params.json) | [result](schemas/methods/block.set_label.result.json) | set or clear a block's label |
| `events.subscribe` | [params](schemas/methods/events.subscribe.params.json) | [result](schemas/methods/events.subscribe.result.json) | stream the server's events to this connection, optionally for one session or block |
| `events.unsubscribe` | [params](schemas/methods/events.unsubscribe.params.json) | [result](schemas/methods/events.unsubscribe.result.json) | end an event subscription |
| `devices.list` | [params](schemas/methods/devices.list.params.json) | [result](schemas/methods/devices.list.result.json) | the devices the server trusts, with their open connections |
| `devices.add` | [params](schemas/methods/devices.add.params.json) | [result](schemas/methods/devices.add.result.json) | trust a device key with a label and a scope |
| `devices.pair` | [params](schemas/methods/devices.pair.params.json) | [result](schemas/methods/devices.pair.result.json) | open a pairing for one new device, with a single-use code |
| `devices.cancel_pairing` | [params](schemas/methods/devices.cancel_pairing.params.json) | [result](schemas/methods/devices.cancel_pairing.result.json) | close the pairing this connection opened |
| `devices.revoke` | [params](schemas/methods/devices.revoke.params.json) | [result](schemas/methods/devices.revoke.result.json) | stop trusting a device and close its connections |
| `devices.set_scope` | [params](schemas/methods/devices.set_scope.params.json) | [result](schemas/methods/devices.set_scope.result.json) | change a device's scope; its connections reconnect with it |
| `server.rotate_host_key` | [params](schemas/methods/server.rotate_host_key.params.json) | [result](schemas/methods/server.rotate_host_key.result.json) | replace the host key, signed by the old one, and tell connected clients |

`api.list` and `api.describe` back `baud api list` and `baud api describe`.
`api.describe` returns the same schemas as the files under `schemas/methods/`.

### Sessions, windows and blocks

The `session.*` family covers everything that makes, removes or lays out
sessions, windows and blocks. `block.*` is left for a block itself and what
happens inside it (its label, input, capture, title).

- **IDs.** Objects are named by their ID's text form, `<kind>:<uuid>`, such
  as `block:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a`. IDs are UUIDv7, never
  reused, so they sort in creation order.
- **Targets.** A param that picks an existing object (`session`, `window`,
  `block`)
  is a target string, resolved like the CLI's targets: full ID (with or
  without the `<kind>:` prefix), then label, then 1-based position across
  the server, then a suffix of the ID. No match is `not_found`; more than one
  match at the first step that matches anything is `ambiguous`.
- **Programs.** Every method that makes a block starts a program in it:
  `command` as an argv array (looked up on `PATH` unless it holds a `/`), or
  by default the user's login shell. A program that can't start fails the
  call with `internal_error` and changes nothing. When a block's program
  exits, the server closes the block, which may close its window and
  session (see the events below).
- **Labels.** 1 to 64 ASCII letters, digits, `-`, `_` and `.`, starting with
  a letter, digit or `_`, and not all digits. Anything else is
  `invalid_params`. `session.set_label`, `session.set_window_label` and
  `block.set_label` set one, or clear it when `label` is left out. Labels
  needn't be unique.
- **Focus.** Each window has one focused block, and each session one active
  window; both are the server's, shared by every client of the session, and
  survive a restart. `session.select_window` changes the active window.
  `session.focus_block` focuses a block in its window and makes that window
  active. A new window becomes active and a new split takes its window's
  focus, but a split doesn't change the active window. When the focused
  block closes, a neighbour takes the focus; when the active window
  closes, the tab that takes its place becomes active. Neither call counts
  as activity for the size policy, and calls that change nothing succeed.
- **Tab order.** A session's windows are in the order they were made until
  `session.move_window` gives one another place: `to` counts from 1, and
  past the last place means last. The others keep their order, the active
  window stays active, and the order is every client's and survives a
  restart. Positions, as targets, follow it.
- **Sizes.** Every window of a session has the same size in cells, set by
  the session's size policy from the viewports of the clients attached to
  it ([Sizes and attaching](#sizes-and-attaching)); blocks split it with
  no cells for dividers. A split that would leave a block smaller than 2×1
  cells fails with `no_space`. A new session's windows are 80×24, or the
  server's fixed size if its policy is fixed, until an attached client
  reports a viewport.
- **Closing.** `session.close` and `session.close_block` stop the programs
  they remove and return what they removed (`blocks`, `windows`,
  `sessions`): closing a window's last block closes the window, and a
  session's last window the session.
- **Restarts.** Sessions, windows, layouts and labels survive a server
  restart; programs don't. With program resume on (the default), the
  server starts a program in each restored block before it serves anyone:
  the program a resume record names, if it passes the trust rules, else
  the default command (see [osc-7577.md](osc-7577.md#resume-engine)).
  With resume off, a restored block lists as `"running": false`.
  Splitting it, or making a new window, starts programs as usual.

### Sizes and attaching

`session.attach` takes a session target and attaches the connection to
it: from then on the connection's viewport, which it reports in viewport
frames on the data plane, counts towards the size of the session's
windows under the session's size policy, and attaching counts as
activity, so under the default policy (latest active) a client that has
reported a viewport takes the size. A connection is attached to one
session at a time; attaching to another detaches it from the first. It
answers with the session as `session.list` describes it, after the
attach: if the client took the size, the windows already have it.
`session.detach` takes no params and answers with the session it
detached from, if any; that session's windows may resize to the clients
still attached. Closing the connection detaches it too. Both need a
connection that asked for frames; on a line-framed connection they fail
with `method_not_found`. Attaching publishes `client_attached` (and
`client_detached` for a session it leaves) on the event bus, and every
size change `window_resized`.

In `session.list` and `session.attach`, each window has its `size` (what
the policy picked), its `effective_size` (the size it is laid out at:
`size`, grown in either dimension where the layout needs more to give
every block 2×1 cells) and each block's `area`, its cell rect within the
effective size in the server's rounding, which is its pane's size. The
policy, the viewport frame and how a client learns each pane's size (the
`resized` frame) are in [data-plane.md](data-plane.md#pane-size).

Each block also has what its program last reported, for a client that
connects, reconnects or lagged: its `title` (OSC 0 or 2) if it set one,
its `cwd` (OSC 7, when the server reports them) and its program status
table (OSC 7501) as `status`: the rolled-up `state` and every record in id
order (`id` and `record`, as `status_changed` gives them, `seq` included),
left out when it has no records. `block.mark_viewed` says a person viewed
the block: its done and error records go, which reaches every client as a
`status_changed` event if there were any, and the call succeeds either way.
It is the only thing a client can change about program status, and doesn't
count as activity for the size policy. Clients call it once the pane counts
as viewed ([osc-7501.md](osc-7501.md#clients)). Resume records (OSC 7577)
stay on the server. Both results carry `event_seq`, the `seq` of the last event the
server published before it read them. A client that subscribed first can
skip events at or below it, which the answer already includes, and should
keep what events above it set even if they came before the answer.

- **TODO**: moving and swapping blocks, moving focus in a direction.
- **TODO**: whether a block whose program exited may stay open (like
  tmux's `remain-on-exit`) instead of closing.

### Streaming output

`block.subscribe` and `block.unsubscribe` need a connection that asked for
frames in the handshake; on a line-framed connection they fail with
`method_not_found`. `block.subscribe` takes a block target, and optionally
`scrollback` (the most lines of scrollback the snapshot carries, default
0: the screen only), `resume` (an output offset the client's terminal is
already at) and `input_stream` (names the client's input to the block, so
input offsets carry across connections).
It answers with the block's ID, a pane handle for data plane frames, the
output offset the stream starts at, `snapshot`: whether a snapshot comes
first (it does unless the server could resume from `resume`), and
`input_offset`: where its input starts, how much of the named input stream
the server has dealt with, or 0
([data-plane.md](data-plane.md#input-acks)). A
client that falls behind later gets a snapshot-on-lag, which can also cut a
resume's replay short ([data-plane.md](data-plane.md#snapshot-on-lag)).
Subscribing twice to one block on one connection is `invalid_params`, as is
a block with no running program (restored, not yet resumed), a `resume`
past the pane's current offset, and an `input_stream` that isn't 1 to 64
ASCII letters, digits, `-` and `_`. Unsubscribing a handle that is retired,
because it was already unsubscribed or its block closed, is
`invalid_params`; a block that closed still gets its `closed` frame. See
[data-plane.md](data-plane.md#attach) for what follows on the data plane.

`block.scrollback` takes a block target, `start` (the first line, numbered
from the oldest line of scrollback the server keeps) and `count` (at most
1,000, else `invalid_params`). It works on any connection, line-framed
included. It answers with the output offset it read at, how many lines of
scrollback there were (`scrollback`), the `start` and number of `lines` it
returns (cut short at the end of the scrollback, or once the lines would
take more than 128 KiB of VT text, though never below one line; `start` is
clamped to the end),
and `vt`: the lines as VT bytes in a JSON string. Bytes that aren't UTF-8
become U+FFFD. See [data-plane.md](data-plane.md#scrollback-on-demand).

### Capture and typing

For scripts and agents, which want text rather than a terminal to feed,
two calls work on any connection, line-framed included, and need no
subscription.

`block.capture` takes a block target and optionally `scrollback`, the most
lines of scrollback to include above the screen, newest first (default 0:
the screen only). It answers with the block's ID, the output offset it read
at, the screen's `cols` and `rows`, how many lines of scrollback the pane
held (`scrollback`), how many of them it included (`lines`) and `text`: the
scrollback lines, then the screen, without styles, one line per row, each
ending with a newline and without trailing blanks. A row that soft-wraps
runs on into the next without a newline, so a long line comes back whole.
Blank rows at the bottom of the screen are left out. The text stays under
512 KiB written as a JSON string, escapes counted, so the answer fits in
one control frame: scrollback lines are left out, oldest first, to fit,
and the screen is cut only if it alone takes more. While the
alternate screen is active it is captured, with no scrollback.

`block.send` takes a block target and `text` (UTF-8, at most 64 KiB, else
`invalid_params`) and writes it to the block's program as if typed: Enter
is a carriage return (`\r`), and escape sequences pass through as they
are. It needs input access, like an input frame
([Access scopes](#access-scopes)). A program that has stopped reading its
input, with its input queue full, makes the call fail with
`internal_error` and nothing typed (an input frame is dropped quietly
instead). A block with no running program is `invalid_params`, as for
`block.subscribe`.

### Events

`events.subscribe` streams the server's state changes to the connection
that calls it, as `events.event` notifications. Like `block.subscribe` it
needs a connection that asked for frames in the handshake; on a
line-framed connection it fails with `method_not_found`.

It takes, all optional:

- `session`: a session target. Only events about that session: the
  session itself, its windows and blocks, and pane events of the blocks in
  it when they happen, including blocks that moved in after the
  subscription was made.
- `block`: a block target. Only events about that block. Not with
  `session` (`invalid_params`).
- `kinds`: event kinds, at least one, each once. Only events of these
  kinds. An unknown kind is `invalid_params`.

Targets resolve when the call runs, and a target that matches nothing is
`not_found` (or `ambiguous`). The subscription sees every event published
after its targets resolved, so a client can subscribe to a block and then
check its state without missing a change in between. The result names the
subscription (`subscription`, a number from 1, never reused on the
connection) and what `session` or `block` resolved to. A connection may
hold 16 subscriptions; another is `invalid_params`. `events.unsubscribe`
takes the number and ends it: no notification for it follows the
response. An unknown or ended number is `invalid_params`. Closing the
connection ends them all.

Each `events.event` notification carries `subscription`, `seq` and `event`.
`seq` is the event's place in the server's order: one more per event the
server publishes, from 1, across every subscription and connection, so
every subscriber sees the same order and a filtered one sees gaps. A
subscription's notifications come in `seq` order; two subscriptions on one
connection may interleave theirs. `event`
is an object whose `kind` says what happened; its other members name the
objects involved by ID, as of when it happened:

| Kind | Members | When |
|---|---|---|
| `session_created`, `session_closed` | `session` | a session was made or closed; a new session's window and block follow |
| `window_created`, `window_closed` | `session`, `window` | a window was made or closed |
| `window_resized` | `session`, `window`, `size` (`cols`, `rows`) | the window's size changed; `layout_changed` follows |
| `layout_changed` | `session`, `window`, `size`, `effective_size`, `blocks` (each `block`, `area`) | where the window's blocks sit changed: a split, a close, a divider, a resize |
| `focus_changed` | `session`, `window`, `block` | the window's focus moved to `block` |
| `active_window_changed` | `session`, `window` | the session's active window is now `window` |
| `window_order_changed` | `session`, `windows` | the session's windows changed places; `windows` is all of them in tab order. Not sent for a window that was made, which comes last, or closed |
| `block_created` | `session`, `window`, `block` | a block was made |
| `block_closed` | `session`, `window`, `block` | a block was closed: its program exited, or a call closed it |
| `block_moved` | `block`, `from_session`, `from_window`, `session`, `window` | a block moved (no call moves blocks yet) |
| `block_restarted` | `session`, `window`, `block`, `resumed`, `reason`? | a restored block got a program again after a restart ([osc-7577.md](osc-7577.md#resume-engine)) |
| `label_changed` | `session`, `object`, `label`? | the label of `object` (a session, window or block in `session`) was set, or cleared |
| `title_changed` | `session`, `window`, `block`, `title` | the terminal title changed (OSC 0 or 2) |
| `status_changed` | `session`, `window`, `block`, `changes`, `state`? | OSC 7501 records changed; `state` is the block's roll-up after them. Each change has the record's `id`, and the `record` it was set to (`state`, `kind`?, `progress`?, `app`?, `title`?, `msg`?, `seq`), left out when it was removed. `seq` is the record's number in the block's table: higher for every report that sets a record, for one run of the server; a quick reply names it |
| `resume_changed` | `session`, `window`, `block`, `changes` | OSC 7577 records changed; only their owners (`pid`, `start_time`) and whether each was set |
| `cwd_changed` | `session`, `window`, `block`, `cwd` | the working directory changed (OSC 7, when the server turns it on) |
| `process_exited` | `session`, `window`, `block`, `code`? or `signal`? | the block's program exited; `block_closed` follows |
| `client_connected`, `client_disconnected` | `client` | a client finished its handshake, or left |
| `client_attached`, `client_detached` | `client`, `session` | a client attached to or detached from a session |

`layout_changed`, `focus_changed`, `active_window_changed`,
`window_order_changed` and `label_changed` say how things are now, whatever changed them, and are
sent only when something did change:

- `layout_changed` carries the window's whole layout as `session.list`
  gives it: its `size`, its `effective_size` and every block's `area`, in
  reading order. It replaces what the client had. Clients draw these rects
  rather than work out their own.
- A new object gets them too, right after its `_created` events: a new
  window its layout and focus, a new session its active window, and an
  object made with a label its label. So a client that subscribes, reads
  `session.list` once and then applies the events in order stays up to
  date without reading it again, unless it lags. Events from before the
  read may still arrive after its answer; the ones after them put the
  client right. One that arrives while the read is under way may be newer
  than its answer, so the client then reads once more.
- One call's events come together, in this order: objects closed or made,
  window sizes, then for each session its label, each window's label,
  blocks' labels, layout and focus, and last its active window.
- A subscription to one block gets `focus_changed` when the block gains the
  focus, not when it loses it, and no `layout_changed`, which is about the
  window.

A layout says where each pane is drawn. The moment a pane's own output
switches to its new size is in its stream, as a resized frame
([data-plane.md](data-plane.md#pane-size)).

The [events.event schema](schemas/notifications/events.event.params.json)
has every member. Program text (titles, status `title` and `msg`) arrives
as the program sent it: show it sanitized. A resume record's command and
folder never leave the server this way. A client ignores kinds and members
it doesn't know: the server adds both.

A subscriber that falls behind never slows the server. Each subscription
queues at most 1,024 events on the server; when it overflows, its backlog
is dropped and it gets one `events.lagged` notification with how many
events it `missed`, then the events after them. It should read the state
again (`session.list`, which includes titles, directories and program
status) rather than replay. The connection queues few
notifications at a time, so a client that doesn't read lags this way
rather than growing a queue on the server.

A block's program exiting closes the block, so a block that exited is gone
by the time anyone asks: to learn a program's exit status, subscribe to its
block (or to every `process_exited`) before it exits.

### Devices and the host key

The `devices.*` methods manage the server's authorized_devices file, the
devices it trusts over the network; `baud devices` is their CLI. All of
them, and `server.rotate_host_key`, need scope `full`. Without the network
listener the server trusts no device and has no host key, so they fail
with `method_not_found`.

- **Device targets.** `devices.revoke` and `devices.set_scope` take a
  `device`: a key fingerprint as `ssh-keygen -lf` prints it (`SHA256:`
  and 43 base64 characters), or a label. A fingerprint wins over a label
  with the same text, so any device can be named by its fingerprint. Only
  trusted devices can be named: a key the file refuses (on a rejected
  line, or on several lines) is already trusted by no one, and is cleaned
  up by editing the file. Labels may repeat: a label more
  than one device has is `ambiguous`, and the error's `data`
  ([schema](schemas/errors/ambiguous_device.data.json)) lists their
  fingerprints. No match is `not_found`.
- **Writing the file.** Each change rewrites only the device's own lines:
  comments and other lines stay as they were. The new file is written next
  to the old one and renamed over it, so a crash leaves one or the other.
  Just before the rename the server checks that nobody changed the file
  since it read it, and starts again from the new file if someone did, so
  a hand edit made meanwhile is kept.
- **Adding.** `devices.add` takes a key in OpenSSH form (`<type>
  <base64>`, Ed25519 or P-256, optionally followed by a comment as in a
  `.pub` file), a label and a scope, and dates the line today (UTC). A key
  the file already mentions, on any line, is `invalid_params`.
  [Pairing](#pairing-a-device) (`baud pair`) is the usual way in; this is
  for a device that can't pair, and for recovery.
- **Revoking.** `devices.revoke` removes the device's line, then closes
  its open connections with QUIC close code 2 before it answers. The result counts them (`closed`).
  What a revoked connection sent that the server hadn't handled yet is
  dropped, so its input can't reach a pane after the revocation.
- **Rescoping.** `devices.set_scope` rewrites the device's line with the
  new scope and closes its connections the same way; it reconnects with
  the new scope. Its current scope changes nothing and closes nothing.
- **Recovery.** A user whose only `full` device is lost revokes it and adds
  a new one from a shell on the server, since the local socket has scope
  `full`.
- **Host key rotation.** `server.rotate_host_key` makes a new Ed25519 host
  key, has the old key sign it, saves it in place of the old one, and from
  then on presents it to new connections; open connections keep theirs.
  Every frames connection gets a `client.host_key_rotated` notification
  with the signature ([protocol.md](protocol.md#host-key-rotation)). A
  client that wasn't connected sees an unknown key next time and must not
  trust it: it shows the fingerprint change, and the device pairs again.

### Pairing a device

`devices.pair` opens a pairing, so that one new device can enroll its own
key by proving that it knows a single-use code. The result has the code
twice, as a link to show as a QR code and as twelve words;
[protocol.md](protocol.md#pairing) says what they are and what the device
does with them. Like the other `devices.*` methods it needs scope `full`,
and it needs a frames connection, for the notification below.

- The caller chooses the device's `scope`, and may choose its `label`;
  otherwise the device names itself. `addresses` are where the device can
  reach the server. Left out, the server gives the address it listens on,
  or, if that is every address (`0.0.0.0`, `::`), up to four of its
  interfaces' addresses.
- One pairing at a time: while one is open, `devices.pair` is
  `invalid_request`.
- The pairing belongs to the connection that opened it, and ends with it.
  `devices.cancel_pairing` closes it sooner; from any other connection it
  is `not_found`.
- When the pairing ends while that connection is open, it gets one
  `client.pairing_ended` notification, whose `outcome` is `paired` (with
  the `device` and the `confirmation` digits it shows too), `expired`,
  `too_many_failures`, `cancelled` or `failed`.
- A device that is already trusted may pair again, which is how it learns a
  host key that changed: it gets the pairing's scope and keeps its label.
  If its scope changed, its open connections close, as with
  `devices.set_scope`.

## Notifications from the server

The server sends notifications of its own: JSON-RPC notifications (no
`id`, no response) that clients don't call and `api.list` doesn't list.
Their params schemas are under
[schemas/notifications/](schemas/notifications/). A client ignores a
notification it doesn't know.

| Notification | Params | What it means |
|---|---|---|
| `client.set_clipboard` | [params](schemas/notifications/client.set_clipboard.params.json) | a program wrote the clipboard with OSC 52: put `data` (base64) in the named `selections` |
| `client.host_key_rotated` | [params](schemas/notifications/client.host_key_rotated.params.json) | the server's host key is now `key`; `previous` signed it ([protocol.md](protocol.md#host-key-rotation)) |
| `client.pairing_ended` | [params](schemas/notifications/client.pairing_ended.params.json) | the pairing this connection opened is over ([Pairing a device](#pairing-a-device)) |
| `events.event` | [params](schemas/notifications/events.event.params.json) | an event for one of the connection's subscriptions ([Events](#events)) |
| `events.lagged` | [params](schemas/notifications/events.lagged.params.json) | a subscription fell behind and lost `missed` events: read the state again |

`client.set_clipboard` goes to one connection, the person's active client,
and only on frames connections. [sequences.md](sequences.md#osc-52-clipboard)
says who that is and why clients must ignore OSC 52 in pane output.
`client.host_key_rotated` goes to every frames connection, once.

## Access scopes

Every connection has an access scope, and the server checks every request
against it before the method runs; the client never does. The
`server.hello` result reports it, so a client can hide what it can't do
([protocol.md](protocol.md#version-handshake)). A network
connection has its device's scope from authorized_devices. A local socket
connection has scope `full`: its peer credentials already matched the
server's user, who could run anything anyway.

| Scope | Read output | Send input | Start or kill sessions | Server API and config |
|---|---|---|---|---|
| `full` | yes | yes | yes | yes |
| `input` | yes | yes | no | no |
| `read-only` | yes | no | no | no |
| `session:<uuid>:input` | that session only | that session only | no | no |
| `session:<uuid>:read-only` | that session only | no | no | no |

Only `full` may pair or revoke devices or change their scopes.

Each method declares what it needs (`Method::ACCESS` in `crates/proto`):
a connection only (the handshake and introspection, which reveal nothing
about sessions), reading output, sending input, starting or killing
sessions, the server API and config, or managing devices. Reading and
input also say which session the call touches, which is what a
per-session grant is checked against. A method can't be defined without
one: the declaration has no default, so it doesn't compile, and
[scopes.md](scopes.md), the table of every method against every scope, is
generated from the declarations, with a test that fails if it is stale or
misses a method that has schemas. A method the server doesn't list is
`method_not_found`; a call the scope doesn't allow is `permission_denied`.
Layout changes (`session.new_split`, `session.resize_block`,
`session.close_block`, `session.move_window`) count as starting or killing sessions. So do labels,
because scripts find blocks by them: whoever may set one can point another
client's `block.send` somewhere else. Changing the focus or the active
window (`session.focus_block`, `session.select_window`) counts as sending
input, like a viewport frame: it changes what every client of the session
shows, which a viewer may not, and someone who types into a session needs
it. So does `block.mark_viewed`, which clears badges for every client.

A per-session grant reaches its own session and nothing else:

- **Targets.** A `block` or `window` target is resolved among the
  session's own only, so a label, a position or an ID suffix counts within
  the session, and what it finds must be in it. A target that names a block
  or window elsewhere,
  or nothing at all, is `permission_denied`, the same either way, so the
  error tells nothing about objects outside the grant. (An `ambiguous`
  error lists only the session's own.)
- **Lists.** `session.list` leaves every other session out.
- **Frames.** Input and ack frames are checked per frame, against the
  session of the pane's block ([data-plane.md](data-plane.md#panes-and-offsets)).
  Viewport frames need input too: through the size policy they can resize
  the attached session's programs ([data-plane.md](data-plane.md#attaching-and-viewports)).
- **Attaching.** `session.attach` resolves its target within the grant's
  session, as `block` targets are.
- **Events.** `events.subscribe` needs read access over every session,
  filtered: a per-session grant gets only events about its own session,
  and none of the server-wide ones (clients connecting, disconnecting,
  attaching or detaching, nor an event that also names another session,
  such as a block moving between sessions). Its `session` and `block`
  targets resolve within the grant like any target, and anything outside
  it is `permission_denied`.

The scope is fixed for a connection's life. When a device is revoked or its
scope changes, the server closes its connections with QUIC close code 2
([protocol.md](protocol.md)), and the device reconnects with the new scope
if it still has one. Through `devices.revoke` or `devices.set_scope` the
connections are closed before the call answers; a hand edit of
authorized_devices is noticed within 250 ms (the server polls the file).

## Errors

An error response's `error` member has an integer `code`, a short `message`,
and optional `data` whose shape depends on the code. Clients match on `code`,
never on `message`. Codes -32768 to -32000 are reserved by JSON-RPC; Baud's
own codes use the server-error range -32099 to -32000. A receiver MUST accept
codes it doesn't know.

| Code | Name | Meaning | `data` |
|---|---|---|---|
| -32700 | `parse_error` | the message isn't valid JSON | — |
| -32600 | `invalid_request` | valid JSON, not a valid message | — |
| -32601 | `method_not_found` | no such method, or not available on this connection | — |
| -32602 | `invalid_params` | params don't match the method's schema | — |
| -32603 | `internal_error` | the server failed handling a valid call | — |
| -32000 | `handshake_required` | a call came before `server.hello` succeeded | — |
| -32001 | `unsupported_version` | no protocol version in common | [`{"supported": {"min", "max"}}`](schemas/errors/unsupported_version.data.json) |
| -32002 | `permission_denied` | the connection's access scope doesn't allow this call, or its target is outside a per-session grant ([Access scopes](#access-scopes)) | — |
| -32003 | `not_found` | the target session, window, block or client doesn't exist | — |
| -32004 | `ambiguous` | the target matches more than one object | — |
| -32005 | `no_space` | the window has no room: a block would get smaller than the minimum (2×1 cells) | [`{"block", "orientation", "have", "need"}`](schemas/errors/no_space.data.json) |
| -32006 | `too_large` | the layout would need more than 65,535 cells either way to give every block the minimum | [`{"orientation", "need"}`](schemas/errors/too_large.data.json) |

The names are stable and are what logs and the CLI's `--json` output show.
The Baud codes (-32000 and below) are provisional until the methods that
return them exist. A test in `crates/proto` checks that this table lists every
code `baud-proto` defines.

- **TODO**: whether `data` carries the name, so clients can show it without a
  code table. (#24)

The `baud` CLI turns these into its exit status: `not_found` and
`ambiguous` exit 3 (target not found or ambiguous), `invalid_params` and
`method_not_found` exit 2 (bad usage), and every other code exits 1
(failed). `--json` prints the error's name, message, code and data. See
`crates/cli/README.md` for the whole exit status table.

## Schemas

[schemas/](schemas/) holds JSON Schema (draft 2020-12) files generated from
the Rust types with `schemars`:

- `jsonrpc/`: the envelope.
- `methods/<method>.params.json` and `methods/<method>.result.json`: one pair
  per method.
- `notifications/<name>.params.json`: the notifications the server sends.
- `errors/<name>.data.json`: the `data` of errors that carry any.
- `pairing/`: `pairing.enroll`, the one request of a pairing connection
  ([protocol.md](protocol.md#pairing)).

Don't edit them by hand. After changing a type in `crates/proto`, regenerate:

```sh
BAUD_UPDATE_SCHEMAS=1 cargo test -p baud-proto --test schemas
```

Without the variable, that test fails when a checked-in file is missing,
stale, or no longer generated, so CI catches a type change that forgot the
schemas.
