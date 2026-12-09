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
