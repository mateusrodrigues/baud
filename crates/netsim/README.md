# baud-netsim

User-space network simulator for testing Baud's sync protocol on bad links.
Each client gets a UDP proxy that applies one-way delay, jitter, random loss,
a bandwidth cap and a drop-tail bottleneck buffer, separately per direction.
It needs no root and no `tc netem`, so it runs on stock CI runners, and a fixed
seed gives the same loss pattern on every run.

```rust
let proxy = baud_netsim::spawn_proxy(server_addr, profile, seed).await?;
// point the client at proxy.addr instead of server_addr
```

Built-in profiles: `lan`, `wifi`, `lte`, `3g`, `lossy` (see `profiles()`).

For a server that speaks one ordered byte stream (Baud's local socket; later
the SSH bridge and WebSocket), `stream::spawn_stream_proxy` does the same on
a Unix socket. It carries the bytes as TCP would over the link: segments
paced at the link's rate, then delayed. A lost segment can't vanish from a
stream: it arrives a retransmission later (one round trip, at least 200 ms),
and everything behind it waits. A full bottleneck buffer stops the proxy
reading, so the sender's writes block. It doesn't model TCP's congestion
window.

```rust
let proxy = baud_netsim::spawn_stream_proxy(&proxy_path, &server_socket, profile, seed).await?;
// connect the client to proxy.path instead of the server's socket
```

## sync_bench

`examples/sync_bench` is a QUIC (quinn) prototype of the wire protocol that
compares four designs while one pane floods 10 MB/s:

- `naive`: one ordered stream, every output byte forwarded.
- `streams`: separate input stream, one output stream per pane, every byte forwarded.
- `baud`: streams plus 16 ms output coalescing (skipped right after input),
  a per-pane window timed from app-level acks (delay-based, with slow start),
  snapshot-on-lag, and a per-client backlog cap.
- `baud+bbr`: `baud` with quinn's BBR instead of Cubic.

It measures keypress-to-echo latency in a quiet pane, Ctrl-C-to-prompt time in
the flooding pane, a fast and a slow client sharing one server, and, in the
`attach` scenario (`baud` only), the time from the handshake to an attach
snapshot's first screen and typing echo while the client reads scrollback
afterwards (#154), for attach snapshots of the sizes measured in
`crates/vt/README.md`. The pane is
a byte generator standing in for a PTY and terminal state; the snapshot is its
last 16 KB, the snapshot budget (`--snap-kb` to change it; measured
sizes in `crates/vt/README.md`).

```sh
cargo run --release --example sync_bench                 # full suite, ~15 min
cargo run --release --example sync_bench -- --gate       # CI gate, ~2 min
cargo run --release --example sync_bench -- --only lan,3g --scenario typing,interrupt,mixed
cargo run --release --example sync_bench -- --only 3g --scenario attach
cargo run --release --example sync_bench -- --gate --snap-kb 32   # another snapshot size
```

The gate runs the `baud` design and fails if, on 3G, typing under flood is more
than 100 ms slower than idle at p50, Ctrl-C takes over 1 s at p50 or 2 s at
worst, a LAN client next to a 3G client sees echo p99 over 10 ms, the server
holds more than 1 MB of backlog in any of those runs, an attach on 3G shows
its first screen (a 16 KB snapshot) later than 750 ms at p50, or reading
1,000 lines of scrollback after it in 4 KB reads slows typing echo by more
than 50 ms at p50.

`results.md` has the numbers from the last full run. Each cell is one run with
one seed; treat differences under about 30 ms as noise.

## server_gate

`examples/server_gate` is the CI gate for the real server's sync behaviour:
it starts `baud-server` in the process, puts each client behind
`spawn_stream_proxy` on the `lan` or `3g` profile, and speaks the data plane
over the local socket, acking every frame as it reads it. A shell pane prints
a prompt, then floods 10 MB/s of text until Ctrl-C (`--flood-mb` to change
it); an echo pane runs `cat` in raw mode, so each key typed comes back as one
byte. It takes about a minute, and fails if:

- on 3G, typing echo under flood is more than 150 ms slower than idle at p50
  (`sync_bench` allows 100 ms: see below);
- on 3G, Ctrl-C during the flood takes over 1 s to show the prompt at p50, or
  2 s at worst;
- a LAN client next to a 3G client, both following the flooding pane, sees
  echo p99 over 10 ms;
- in any of those, the server holds more than 1 MB of backlog for a client
  (output and snapshots queued and not yet written,
  `baud_server::daemon::DataStats`).

```sh
cargo run --release -p baud-netsim --example server_gate
```

With `--quic`, each client is a paired device instead: the server also
starts its QUIC listener on 127.0.0.1, with the client's key in
authorized_devices (scope full), and each client connects with
`baud-transport`'s `Connector` through `spawn_proxy` on the same profile.
Input and acks go on one input stream, and each pane's output comes on a
stream of its own (`spec/data-plane.md`, "Ordering per transport"). The
scenarios, checks and limits are the same as on the local socket, so both
transports are held to one bar. It also takes about a minute.

```sh
cargo run --release -p baud-netsim --example server_gate -- --quic
```

`cargo xtask ci netsim` (and so the `netsim` CI job) runs both, adding about
a minute to the job for QUIC (it took 3–5 minutes before, under the
`freebsd` and `macos` jobs that server changes also run). `results.md` has
the spread of ten runs of each, and what QUIC does better.

It runs only on Unix, as the server does. On a single stream, a lost segment
of flood output also holds up the echo behind it, which QUIC's separate
streams avoid: compare its numbers with `sync_bench`'s knowing that. Under
flood on 3G, echo runs 70–95 ms slower than idle at p50 here, against about
50 ms with the link's loss turned off (as `sync_bench` measures on QUIC), so
the typing limit is 150 ms rather than 100. A server whose window never
shrinks fails it by seconds.
