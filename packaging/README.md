# packaging

Build recipes only. Distro packaging that upstreams own (nixpkgs, the FreeBSD
ports tree, Debian and Ubuntu, Homebrew core) lives in separate repos.

- `systemd/`: user units for the server (`baud-server.service`, and
  `baud-server.socket` for socket activation) and how to keep the server
  running after logout with linger. See its README.
- `linux/`: deb and rpm packages for dogfooding, with SBOMs: `baud`, static
  musl builds of `baud-server` and `baud` (a tarball too), and `baud-gtk`, the
  Linux app. CI builds them and a `server-v*` tag publishes them signed (see
  its README).
- `launchd/`: the macOS LaunchAgent for `baud-server`, with an install
  script (see its README).
