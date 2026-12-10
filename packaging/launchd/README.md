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

Then tell clients where the socket is. Add this to `~/.zprofile` (the
installer prints it with your path):

```sh
export XDG_RUNTIME_DIR="$HOME/Library/Application Support/baud/run"
```

or pass `--runtime-dir` to `baud`. Shells inside the server's own panes
already have it, since the agent sets it for the server.

## Where things go

| What | Path |
|---|---|
| Socket | `~/Library/Application Support/baud/run/baud/<name>.sock` |
| Saved state | `~/Library/Application Support/baud/servers/<name>` |
| Log (stdout and stderr) | `~/Library/Logs/baud/<name>.log` |

macOS has no `XDG_RUNTIME_DIR` and no `/run/user`, so the agent sets
`XDG_RUNTIME_DIR` to a private directory (0700) inside the server's state
directory, as FreeBSD does. The server checks it like any runtime
directory: owned by you, not writable by others, `baud/` 0700, socket 0600.
`$TMPDIR` would also be private, but macOS deletes files there that nobody
has touched for a few days, which would take the socket away from a
long-running server. A socket left behind by a crash or a reboot is removed
when the server next starts.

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
