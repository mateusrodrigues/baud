//! Runnable demo for issue #8: compares raw public keys with the
//! self-signed-certificate fallback.
//!
//! - TLS bytes on the wire for one full mutual handshake (in memory, so the
//!   numbers are exact and the same for QUIC CRYPTO frames and TLS/TCP),
//! - QUIC datagrams and UDP bytes for handshake + one echo over loopback,
//! - CPU time per in-memory handshake.
//!
//! cargo run --release --example rpk_demo

use std::sync::Arc;
use std::time::Instant;

use baud_spike_rustls_rpk::*;
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, ServerConnection};

const ITERS: u32 = 300;

struct Setup {
    server: Arc<rustls::ServerConfig>,
    client: Arc<rustls::ClientConfig>,
}

fn setup(provider: Provider, mode: Mode, alg: KeyAlg) -> Setup {
    let skey = DeviceKey::generate(alg);
    let ckey = DeviceKey::generate(alg);
    let spins = PinStore::new();
    let cpins = PinStore::new();
    spins.pin(ckey.spki()).unwrap();
    cpins.pin(skey.spki()).unwrap();
    let side = Side::new(provider, mode);
    let mut server = server_config(&side, &skey, spins).unwrap();
    // Measure the handshake alone, without session tickets.
    server.send_tls13_tickets = 0;
    Setup {
        server: Arc::new(server),
        client: Arc::new(client_config(&side, &ckey, cpins).unwrap()),
    }
}

/// Move all pending TLS records from one side to the other; return bytes moved.
fn pump(from: &mut rustls::Connection, to: &mut rustls::Connection) -> usize {
    let mut buf = Vec::new();
    while from.wants_write() {
        from.write_tls(&mut buf).unwrap();
    }
    let mut rd = &buf[..];
    while !rd.is_empty() {
        to.read_tls(&mut rd).unwrap();
        to.process_new_packets().unwrap();
    }
    buf.len()
}

/// One in-memory handshake; returns (client->server, server->client) bytes.
fn handshake(s: &Setup) -> (usize, usize) {
    let name = ServerName::try_from(SERVER_NAME).unwrap();
    let mut c = rustls::Connection::from(ClientConnection::new(s.client.clone(), name).unwrap());
    let mut sv = rustls::Connection::from(ServerConnection::new(s.server.clone()).unwrap());
    let (mut up, mut down) = (0, 0);
    loop {
        up += pump(&mut c, &mut sv);
        down += pump(&mut sv, &mut c);
        if !c.is_handshaking() && !sv.is_handshaking() && !c.wants_write() && !sv.wants_write() {
            return (up, down);
        }
    }
}

/// QUIC handshake + 4-byte echo over loopback; client-side UDP stats.
async fn quic_stats(s: &Setup) -> (u64, u64, u64, u64) {
    let server = quic::server_endpoint((*s.server).clone(), false).unwrap();
    let addr = server.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        let m = rx.read_to_end(16).await.unwrap();
        tx.write_all(&m).await.unwrap();
        tx.finish().unwrap();
        conn.closed().await;
    });
    let client = quic::client_endpoint((*s.client).clone()).unwrap();
    let conn = quic::connect(&client, addr).unwrap().await.unwrap();
    let (mut tx, mut rx) = conn.open_bi().await.unwrap();
    tx.write_all(b"ping").await.unwrap();
    tx.finish().unwrap();
    rx.read_to_end(16).await.unwrap();
    let st = conn.stats();
    conn.close(0u32.into(), b"");
    srv.await.unwrap();
    (
        st.udp_tx.datagrams,
        st.udp_tx.bytes,
        st.udp_rx.datagrams,
        st.udp_rx.bytes,
    )
}

#[tokio::main]
async fn main() {
    println!(
        "| provider | key | mode | TLS c->s B | TLS s->c B | QUIC tx dgrams/B | QUIC rx dgrams/B | CPU us/handshake |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    for provider in Provider::ALL {
        for alg in [KeyAlg::Ed25519, KeyAlg::P256] {
            for mode in [Mode::RawPublicKey, Mode::SelfSignedCert] {
                let s = setup(provider, mode, alg);
                let (up, down) = handshake(&s);
                let t = Instant::now();
                for _ in 0..ITERS {
                    handshake(&s);
                }
                let us = t.elapsed().as_micros() as f64 / f64::from(ITERS);
                let (txd, txb, rxd, rxb) = quic_stats(&s).await;
                let mode = match mode {
                    Mode::RawPublicKey => "RPK",
                    Mode::SelfSignedCert => "cert",
                };
                println!(
                    "| {provider:?} | {alg:?} | {mode} | {up} | {down} | {txd}/{txb} | {rxd}/{rxb} | {us:.0} |"
                );
            }
        }
    }
}
