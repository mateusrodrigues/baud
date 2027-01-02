# Baud

A terminal and multiplexer. A server keeps your terminals alive, and native
apps pick them up where you left off, on the same machine or another one.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/linux-dark.png">
  <img src="docs/images/linux-light.png" alt="Baud's Linux app: a sidebar with four sessions, one of them waiting for an answer, next to a tab split into three panes">
</picture>

- **Nothing is lost when you disconnect.** Sessions, tabs and splits live in
  the server. Close the app or lose the network, and your programs keep
  running.
- **It shows which program needs you.** Programs can report that they are
  working, done or blocked, and only a blocked one interrupts you.
- **Other machines, securely.** Reach them through ssh, or pair a device and
  connect directly over QUIC. There is no network access without a key.
- **Scriptable.** The `baud` command runs, reads and types into terminals, with
  JSON output and dependable exit codes.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/linux-picker-dark.png">
  <img src="docs/images/linux-picker-light.png" alt="The session picker, with the session that needs an answer first, then the other sessions and common actions">
</picture>

## Status

Baud is in early development: there is no release yet, and things still
change. Linux comes first. The [milestones](https://github.com/mateusrodrigues/baud/milestones)
show what is next.

| Platform | App | Server and `baud` command |
|---|---|---|
| Linux | 🚧 In progress: [usable](apps/linux), with [packages of the latest build](packaging/linux) (GTK 4) | 🚧 In progress: usable |
| macOS | ⬜ To do (SwiftUI) | 🚧 In progress: builds and passes its tests |
| Windows | 🚧 In progress: [a first trial](apps/windows) (WinUI 3) | ⬜ To do |
| iOS and iPadOS | ⬜ To do (SwiftUI) | – |
| Android | ⬜ To do (Jetpack Compose) | – |
| FreeBSD | – | 🚧 In progress: builds and passes its tests |

## Build and run

For Linux, [packaging/linux](packaging/linux) has how to install the latest
build as a deb or rpm instead.

You need [Rust](https://rustup.rs) and a C compiler. The Linux app also needs
GTK 4.14 and libadwaita 1.5 or later:

```sh
sudo apt install build-essential libgtk-4-dev libadwaita-1-dev   # Debian, Ubuntu
sudo dnf install gcc gtk4-devel libadwaita-devel                 # Fedora
```

Start the server, then the app:

```sh
git clone https://github.com/mateusrodrigues/baud
cd baud
cargo run --release -p baud-server   # leave it running
cargo run --release -p baud-gtk      # in another terminal
```

On macOS, or without the app, use a session from the terminal you are in:

```sh
cargo run --release -p baud-cli -- session create --label work
cargo run --release -p baud-cli -- attach work     # Ctrl-\ detaches
```

More on the [Linux app](apps/linux), the [`baud` command](crates/cli),
[running the server with systemd](packaging/systemd) and
[building Linux packages](packaging/linux).

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) has how the repository is laid out, how to
test a change and what a pull request needs. Report security problems as
[SECURITY.md](SECURITY.md) says, not in a public issue.

## License

[MIT](LICENSE)
