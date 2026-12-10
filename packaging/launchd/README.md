# launchd (macOS)

A per-user LaunchAgent that runs `baud-server` at login and restarts it if
it crashes. It runs as you, never as root: it is an agent in
`~/Library/LaunchAgents`, not a daemon in `/Library/LaunchDaemons`, and
`install.sh` refuses to run as root.

| File | What it is |
|---|---|
| `baud-server.plist.in` | The plist, with `@LABEL@`, `@BAUD_SERVER@`, `@NAME@`, `@RUNTIME_DIR@` and `@LOG_FILE@` placeholders |
| `install.sh` | Fills them in, installs the agent and loads it, or removes it |

## Install

Put `baud-server` somewhere stable first (`cargo install --path
crates/server`, say), then:

```sh
packaging/launchd/install.sh install                 # baud-server from PATH
packaging/launchd/install.sh install --server /opt/homebrew/bin/baud-server
packaging/launchd/install.sh install --name work     # a second server
```

This writes `~/Library/LaunchAgents/baud.server.<name>.plist`, then
`launchctl bootstrap`s it into your GUI login domain (`gui/<uid>`), which
starts the server now and at every login. Running it again replaces the
plist and restarts the server, which ends its terminals: there is no live
upgrade yet.

Clients need no setup: the socket is where `baud` and every other client
look on macOS when `XDG_RUNTIME_DIR` is unset.

## Where things go

| What | Path |
|---|---|
| Socket | `~/Library/Application Support/baud/run/baud/<name>.sock` |
| Saved state | `~/Library/Application Support/baud/hosts/<machine key>/servers/<name>` |
| Log (stdout and stderr) | `~/Library/Logs/baud/<name>.log` |

macOS has no `XDG_RUNTIME_DIR` and no `/run/user`, so the server and its
clients fall back to `run` in the state directory there (see
`baud_proto::local`). The agent sets `XDG_RUNTIME_DIR` to that same
directory, so the server uses it even if the variable is set elsewhere, and
shells in its panes inherit it. The server checks it like any runtime
directory: owned by you, not writable by others, `baud/` 0700, socket 0600.
A socket left behind by a crash or a reboot is removed when the server next
starts. Saved state is keyed by machine (a hash of the Mac's hardware
UUID), so a home shared between machines keeps their servers apart.

## Manage

```sh
launchctl print gui/$(id -u)/baud.server.default        # state, pid, last exit
launchctl kickstart -k gui/$(id -u)/baud.server.default # restart
launchctl kill TERM gui/$(id -u)/baud.server.default    # stop until next login
tail -f ~/Library/Logs/baud/default.log
```

The agent restarts the server only after a crash (`KeepAlive` with
`SuccessfulExit` false): SIGTERM makes the server exit cleanly, and it stays
stopped.

## Uninstall

```sh
packaging/launchd/install.sh uninstall                # or --name work
```

This stops the server (its terminals end) and removes the plist. Saved
state and logs stay; delete `~/Library/Application Support/baud` and
`~/Library/Logs/baud` to remove them too.

## Other packagers

`install.sh print [--name NAME] [--server PATH]` writes the filled-in plist
to stdout and works on any OS, for packagers that install the plist their
own way. Homebrew's `service` block generates its own plist; it should set
the same `XDG_RUNTIME_DIR` and pass `--name`.

## Not done here

- **Socket activation** (launchd's `Sockets` key). It would start the
  server on the first connection, but the server has to run anyway to keep
  terminals alive. The server adopts a passed socket only the systemd way
  (`LISTEN_PID` and `LISTEN_FDS`, see `packaging/systemd/`); launchd hands
  sockets over through `launch_activate_socket` instead, which the server
  doesn't call. The agent starts the server at login instead.
- **Running without a GUI login.** The agent loads into the `gui/<uid>`
  domain, which exists only while you are logged in at the screen. A Mac
  reached only over SSH has no such domain; start `baud-server` by hand
  there for now.
