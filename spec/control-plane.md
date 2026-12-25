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
- **TODO**: event notifications (state changes from the server's event bus):
  subscription, names and payloads.
- **TODO**: pane size: which control plane calls carry it and how the
  "most recently active client sets the size" policy is expressed. (#30)

## Methods so far

Their shapes may change until protocol version 1.

| Method | Params | Result | What it does |
|---|---|---|---|
| `server.hello` | [params](schemas/methods/server.hello.params.json) | [result](schemas/methods/server.hello.result.json) | the version handshake ([protocol.md](protocol.md#version-handshake)) |
| `api.list` | [params](schemas/methods/api.list.params.json) | [result](schemas/methods/api.list.result.json) | every method the server offers, with a one-line summary |
| `api.describe` | [params](schemas/methods/api.describe.params.json) | [result](schemas/methods/api.describe.result.json) | one method's params and result schemas |
| `session.create` | [params](schemas/methods/session.create.params.json) | [result](schemas/methods/session.create.result.json) | a new session with one window and one block running a program |
| `session.list` | [params](schemas/methods/session.list.params.json) | [result](schemas/methods/session.list.result.json) | every session with its windows and blocks |
| `session.close` | [params](schemas/methods/session.close.params.json) | [result](schemas/methods/session.close.result.json) | close a session and stop its programs |
| `session.new_window` | [params](schemas/methods/session.new_window.params.json) | [result](schemas/methods/session.new_window.result.json) | add a window (tab) running a program, and make it active |
| `session.new_split` | [params](schemas/methods/session.new_split.params.json) | [result](schemas/methods/session.new_split.result.json) | split a block; the new half runs a program and takes the window's focus |
| `session.resize_block` | [params](schemas/methods/session.resize_block.params.json) | [result](schemas/methods/session.resize_block.result.json) | move the divider on one side of a block |
| `session.close_block` | [params](schemas/methods/session.close_block.params.json) | [result](schemas/methods/session.close_block.result.json) | close a block and stop its program |
| `block.subscribe` | [params](schemas/methods/block.subscribe.params.json) | [result](schemas/methods/block.subscribe.result.json) | attach: stream a block's snapshot and output to this connection; returns its pane handle and starting offset |
| `block.unsubscribe` | [params](schemas/methods/block.unsubscribe.params.json) | [result](schemas/methods/block.unsubscribe.result.json) | stop streaming a block's output |
| `block.scrollback` | [params](schemas/methods/block.scrollback.params.json) | [result](schemas/methods/block.scrollback.result.json) | read a range of a block's scrollback lines as VT bytes |

`api.list` and `api.describe` back `baud api list` and `baud api describe`.
`api.describe` returns the same schemas as the files under `schemas/methods/`.

### Sessions, windows and blocks

The `session.*` family covers everything that makes, removes or lays out
sessions, windows and blocks. `block.*` is left for what happens inside a
block (input, capture, title).

- **IDs.** Objects are named by their ID's text form, `<kind>:<uuid>`, such
  as `block:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a`. IDs are UUIDv7, never
  reused, so they sort in creation order.
- **Targets.** A param that picks an existing object (`session`, `block`)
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
  `invalid_params`.
- **Sizes.** Every window of a session has the same size in cells, set by
  the session's size policy; blocks split it with no cells for dividers. A
  split that would leave a block smaller than 2×1 cells fails with
  `no_space`. Until clients report their size (#30), windows
  are 80×24, or the server's fixed size if its policy is fixed.
- **Closing.** `session.close` and `session.close_block` stop the programs
  they remove and return what they removed (`blocks`, `windows`,
  `sessions`): closing a window's last block closes the window, and a
  session's last window the session.
- **Restarts.** Sessions, windows, layouts and labels survive a server
  restart; programs don't. A restored block lists as `"running": false`
  until resume (#69) brings programs back. Splitting it, or making a new
  window, starts programs as usual.

- **TODO**: `session.select_window`, focus, labels, moves and swaps.
- **TODO**: whether a block whose program exited may stay open (like
  tmux's `remain-on-exit`) instead of closing.

### Streaming output

`block.subscribe` and `block.unsubscribe` need a connection that asked for
frames in the handshake; on a line-framed connection they fail with
`method_not_found`. `block.subscribe` takes a block target, and optionally
`scrollback` (the most lines of scrollback the snapshot carries, default
0: the screen only) and `resume` (an output offset the client's terminal is already at).
It answers with the block's ID, a pane handle for data plane frames, the
output offset the stream starts at, and `snapshot`: whether a snapshot
comes first (it does unless the server could resume from `resume`). A
client that falls behind later gets a snapshot-on-lag, which can also cut a
resume's replay short ([data-plane.md](data-plane.md#snapshot-on-lag)).
Subscribing twice to one block on one connection is `invalid_params`, as is
a block with no running program (restored, not yet resumed) and a `resume`
past the pane's current offset. Unsubscribing a handle that is retired,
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

## Notifications from the server

The server sends notifications of its own: JSON-RPC notifications (no
`id`, no response) that clients don't call and `api.list` doesn't list.
Their params schemas are under
[schemas/notifications/](schemas/notifications/). A client ignores a
notification it doesn't know.

| Notification | Params | What it means |
|---|---|---|
| `client.set_clipboard` | [params](schemas/notifications/client.set_clipboard.params.json) | a program wrote the clipboard with OSC 52: put `data` (base64) in the named `selections` |

`client.set_clipboard` goes to one connection, the person's active client,
and only on frames connections. [sequences.md](sequences.md#osc-52-clipboard)
says who that is and why clients must ignore OSC 52 in pane output.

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
| -32002 | `permission_denied` | the connection's access scope doesn't allow this call | — |
| -32003 | `not_found` | the target session, window, block or client doesn't exist | — |
| -32004 | `ambiguous` | the target matches more than one object | — |
| -32005 | `no_space` | the window has no room: a block would get smaller than the minimum (2×1 cells) | — |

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
- `errors/<name>.data.json`: the `data` of errors that carry any.

Don't edit them by hand. After changing a type in `crates/proto`, regenerate:

```sh
BAUD_UPDATE_SCHEMAS=1 cargo test -p baud-proto --test schemas
```

Without the variable, that test fails when a checked-in file is missing,
stale, or no longer generated, so CI catches a type change that forgot the
schemas.
