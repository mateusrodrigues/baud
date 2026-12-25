# Other sequences the server acts on

Besides OSC 7501 ([osc-7501.md](osc-7501.md)) and OSC 7577
([osc-7577.md](osc-7577.md)), the server reads four sequences from each
pane's output: OSC 133 (prompts), OSC 9;4 (progress), OSC 7 (working
directory, opt-in) and OSC 52 (clipboard). Each pane's VT engine applies
whatever it understands of them as usual; the server also parses them on
the pane's thread (`crates/osc`: `status::parse_progress`, `cwd` and
`clipboard`), and only what passes reaches the main loop.

All four are taken only when terminated by BEL or ST. One cut short by
another escape sequence is not a report.

## OSC 133: prompts

`OSC 133 ; A` (with or without options after another `;`) is a new shell
prompt. It removes the block's idle, working and blocked status records,
as [osc-7501.md](osc-7501.md#status-table) says. Its other commands (`B`, `C`,
`D`, and the `N`, `P` and `L` extensions) change nothing on the server.

## OSC 9;4: progress

`OSC 9 ; 4 ; st ; pr`, ConEmu's progress report, drives the block's root
status record until the block's first OSC 7501 report, and is ignored from
then until RIS.

| `st` | Meaning | Root record |
|---|---|---|
| `0` | remove | removed |
| `1` | set to `pr` | working, `pr` percent (0 if absent) |
| `2` | error | error |
| `3` | indeterminate | working, no percentage |
| `4` | paused | working, `pr` percent if given |

`st` is one digit followed by `;` or the end; any other `st` is not a
report. A `pr` over 100 counts as 100; one that isn't digits makes the
progress indeterminate. Fields after `pr` are ignored. Other OSC 9
sequences (ConEmu's other commands, desktop notifications) are ignored.
Each change is published as a `StatusChanged` event, like an OSC 7501
report's.

## OSC 7: working directory (opt-in)

`OSC 7 ; file://host/path` reports a shell's working directory. The server
ignores it unless its config turns it on (`DaemonConfig::cwd_reports`, the
`--osc7` flag of `baud-server`). Then a report whose folder differs from
the block's last one is published as a `CwdChanged` event.

- The scheme is `file` (any case). The host is empty, or letters, digits,
  `-`, `.` and `_`, at most 253 bytes. The path is absolute.
- The host must name this machine: empty, `localhost`, or the machine's
  name (`uname -n`), ignoring case; a short name matches its fully
  qualified form. A report from a shell on another machine (over SSH) is
  ignored.
- The path is percent-decoded. Bytes shells leave unescaped (spaces, `#`,
  `?`, UTF-8) are taken as they are. A malformed `%` escape, a control
  character (raw or decoded, NUL included) or a decoded path over 4096
  bytes makes it invalid.

The folder is only reported. It is never used to start anything: resume
records never take their folder from OSC 7 (see the security model), and
the folder may not exist.

## OSC 52: clipboard

`OSC 52 ; Pc ; Pd` writes the clipboard (`Pd` is base64 data) or reads it
(`Pd` is `?`).

- `Pc` names the selections: `c` the clipboard, `p` and `s` the primary
  selection; `q` and `0` to `7` are accepted and ignored. An empty `Pc`
  means the clipboard. Any other character, or a `Pc` naming neither
  selection, makes the sequence invalid.
- `Pd` is standard base64, padding optional but correct if present, with
  no stray bits (as [osc-7577.md](osc-7577.md) reads base64). Empty data clears the
  selections.
- The whole sequence is at most 64 KiB (the OSC tap's limit), so at most
  about 48 KiB of data.

**Reads are never answered**, by the server or by clients: no program in
a pane reads a client's clipboard.

A write goes to one client, the person's **active client**, as a
`client.set_clipboard` notification
([control-plane.md](control-plane.md#notifications-from-the-server)):

- The active client is the connection that most recently sent an input
  frame, for any pane, among those that may receive clipboard writes. A
  write that comes before any such connection has sent input goes nowhere.
- Who may receive them: a connection whose scope may read the block's
  output ([scopes.md](scopes.md), "Read output"), since what a program
  copies is something it printed. The local socket and `full`, `input`
  and `read-only` devices may receive writes from any block; a per-session
  grant only from blocks in its own session, never what a program in
  another session copied. A connection that can't send input is never
  active, so in practice it gets nothing.
- Only frames connections receive it, in a control frame. A connection
  that hasn't sent the last write yet keeps only the newest one, so a
  program that copies in a loop can't grow a slow client's queue.
- The data never goes on the event bus or into logs.

The OSC 52 sequence itself stays in the pane's output, so every client
streaming the block sees it too. **Clients must ignore OSC 52 in pane
output** and follow only the notification; otherwise every attached
device would take the write, and a client would answer reads.

## Not done yet

- RIS isn't reported by the OSC tap, so once a block has had an OSC 7501
  report, OSC 9;4 stays ignored for the rest of its life.
- Clients don't ignore OSC 52 in pane output yet: there is no client
  terminal in `crates/client-core` so far.
- `CwdChanged` and the status events reach clients through event
  subscriptions (`cwd_changed`, `status_changed`; see
  [control-plane.md](control-plane.md#events)), but reading a block's
  whole status table, for a client that attaches or lagged, is not in the
  protocol yet.
