# systemd user units

`baud-server.service` and `baud-server.socket` run the default Baud server as
a systemd **user** service: one server per account, under that account,
with its socket at `$XDG_RUNTIME_DIR/baud/default.sock`, where the `baud`
CLI and the native clients look for it.

| File | Goes in | What it does |
|---|---|---|
| `baud-server.socket` | `/usr/lib/systemd/user/` (packages) or `~/.config/systemd/user/` | systemd binds the socket and starts the server on the first connection |
| `baud-server.service` | the same | runs `baud-server` in the foreground; SIGTERM stops it cleanly |

The service runs `/usr/bin/baud-server`. For a binary somewhere else (say
from `cargo install`), override `ExecStart` with
`systemctl --user edit baud-server.service`:

```ini
[Service]
ExecStart=
ExecStart=%h/.cargo/bin/baud-server
```

## Enabling it

On demand (recommended): the server starts when a client first connects.

```sh
systemctl --user daemon-reload
systemctl --user enable --now baud-server.socket
```

At login instead, so the server is up (and its saved layout restored)
before anyone connects. Enabling the service enables the socket too:

```sh
systemctl --user enable --now baud-server.service
```

`journalctl --user -u baud-server` shows the server's log;
`systemctl --user stop baud-server` stops it (and every program in it) and
leaves the socket to start it again.

## Keeping it running after logout: linger

A user's service manager, and every user service with it, stops when the
user's last login session ends, unless the account has *linger* on. Without
linger, logging out of the last SSH session or desktop stops the Baud
server and every terminal in it. That is rarely what you want from a
server meant to keep terminals alive, so turn linger on:

```sh
loginctl enable-linger            # for yourself (polkit may ask for a password)
sudo loginctl enable-linger USER  # for another account
loginctl show-user "$USER" --property=Linger   # Linger=yes
```

With linger the user's service manager also starts at boot, so an enabled
`baud-server.service` (or `.socket`) is up before anyone logs in, and
`$XDG_RUNTIME_DIR` (`/run/user/UID`) exists from boot to shutdown.
`loginctl disable-linger` turns it off again.

Linger only keeps the user's own service manager alive. Programs started
from a login shell outside the server still end at logout if logind's
`KillUserProcesses=yes` is set; the ones running inside Baud's panes belong
to `baud-server.service` and are not affected.

## Socket activation

systemd passes the socket as descriptor 3 with `LISTEN_PID` and
`LISTEN_FDS` set (`sd_listen_fds`). `baud-server` takes it over only if it
is a listening Unix stream socket at exactly the path it would bind itself
(`<runtime dir>/baud/NAME.sock`), in a `baud/` directory that passes the
same ownership and 0700 checks as when it binds the socket itself. It
refuses anything else, a network socket above all: the local socket
authenticates by peer credentials alone, and Baud never has a network
listener without key authentication. Started by hand, without those
variables, it binds the socket itself as before.

The socket belongs to systemd: when the server stops, the socket stays and
queues connections until the next start.

A server started by hand and one started by systemd can't run at once:
both take the same lock, and the one that comes second exits with
"already listening". Stop the units before running `baud-server` by hand
under the same name.

## Named servers

For a second server (`baud-server --name work`), copy both units under new
names (`baud-work.socket`, `baud-work.service`), set
`ListenStream=%t/baud/work.sock` in the socket, and in the service set
`ExecStart=/usr/bin/baud-server --name work` and point `Requires=`, `After=`
and `Also=` at the new socket. A copy that keeps `Also=baud-server.socket`
enables (and disables) the default server's socket with the new service.

## Root

Both units carry `ConditionUser=!root`, so root's user manager doesn't run
a Baud server. Baud never resumes sessions as root, whatever the config
says; shared and login servers for several accounts will be system units
of their own, later.

## Checking the units

```sh
systemd-analyze verify --user packaging/systemd/baud-server.socket packaging/systemd/baud-server.service
# The activation protocol without installing anything:
systemd-socket-activate -l "$XDG_RUNTIME_DIR/baud/default.sock" baud-server
```

(`systemd-socket-activate` doesn't create `baud/`; make it with mode 0700
first.)
