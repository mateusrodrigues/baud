//! CI gate for the real server's sync behaviour (#34): `baud-server` in
//! this process, each client behind a simulated LAN or 3G link
//! ([`baud_netsim::stream`]), speaking the data plane over the local socket.
//! Exits non-zero when one of the gate's checks fails; see the README.
//!
//! ```sh
//! cargo run --release -p baud-netsim --example server_gate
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
