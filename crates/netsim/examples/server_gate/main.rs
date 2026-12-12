//! CI gate for the real server's sync behaviour (#34): `baud-server` in
//! this process, each client behind a simulated LAN or 3G link, speaking
//! the data plane over the local socket ([`baud_netsim::stream`]) or, with
//! `--quic`, as a paired device over the server's QUIC listener
//! ([`baud_netsim::spawn_proxy`], #180). Exits non-zero when one of the
//! gate's checks fails; see the README.
//!
//! ```sh
//! cargo run --release -p baud-netsim --example server_gate
//! cargo run --release -p baud-netsim --example server_gate -- --quic
//! cargo run --release -p baud-netsim --example server_gate -- --flood-mb 5
//! ```

#[cfg(unix)]
mod gate;

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    gate::main()
}

#[cfg(not(unix))]
fn main() {
    eprintln!("server_gate needs a Unix system: the server runs only there");
}
