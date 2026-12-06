//! Question 2 of issue #8: QUIC 0-RTT with raw public keys, and what
//! session resumption means for pinning and revocation (QUIC and TCP).

mod common;

use std::sync::Arc;

use baud_spike_rustls_rpk::*;
use common::*;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// What the server saw on one connection's first uni stream.
#[derive(Debug)]
struct Seen {
    data: Vec<u8>,
    /// The stream arrived as 0-RTT (replayable) data.
    is_0rtt: bool,
    /// The client's SPKI, read when the stream arrived (possibly before the
    /// handshake completed).
    peer_spki_early: Option<Vec<u8>>,
    /// Whether that SPKI is in the pin store right now.
    still_pinned: bool,
    /// Whether the handshake had finished when the server handled the
    /// request (read it and decided). False means it acted mid-handshake.
    established_when_handled: bool,
}

/// Accept connections forever, accepting 0-RTT, and report the first uni
/// stream of each.
fn spawn_server(
    endpoint: quinn::Endpoint,
    pins: Arc<PinStore>,
    mode: Mode,
) -> mpsc::UnboundedReceiver<Result<Seen, String>> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let tx = tx.clone();
            let pins = pins.clone();
            tokio::spawn(async move {
                let r = async {
                    let connecting = incoming.accept().map_err(|e| e.to_string())?;
                    // Server side: always Ok; lets streams opened in 0-RTT through.
                    let (conn, mut established) = connecting
                        .into_0rtt()
                        .map_err(|_| "into_0rtt failed".to_string())?;
                    let (mut send, mut recv) = conn.accept_bi().await.map_err(|e| e.to_string())?;
                    let is_0rtt = recv.is_0rtt();
                    let peer_spki_early = quic::peer_spki(mode, &conn);
                    let data = recv.read_to_end(64).await.map_err(|e| e.to_string())?;
                    // The app-level check a Baud server must make on every
                    // connection, resumed or not, before acting on a request.
                    let still_pinned = peer_spki_early
                        .as_deref()
                        .is_some_and(|k| pins.is_pinned(k));
                    let established_when_handled =
                        futures_util::FutureExt::now_or_never(&mut established).is_some();
                    if still_pinned {
                        send.write_all(b"ok").await.map_err(|e| e.to_string())?;
                        send.finish().map_err(|e| e.to_string())?;
                    } else {
                        conn.close(1u32.into(), b"revoked");
                    }
                    Ok((
                        conn,
                        Seen {
                            data,
                            is_0rtt,
                            peer_spki_early,
                            still_pinned,
                            established_when_handled,
                        },
                    ))
                }
                .await;
                let r = match r {
                    Ok((conn, seen)) => {
                        let _ = tx.send(Ok(seen));
                        // Let the client close, so its handshake can finish.
                        let _ = timeout(LIMIT, conn.closed()).await;
                        return;
                    }
                    Err(e) => Err(e),
                };
                let _ = tx.send(r);
            });
        }
    });
    rx
}

/// Send one request on a bidi stream and read the reply (the reply also
/// guarantees the server's session tickets have arrived).
async fn request(conn: &quinn::Connection, body: &[u8]) -> Result<Vec<u8>, String> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
    send.write_all(body).await.map_err(|e| e.to_string())?;
    send.finish().map_err(|e| e.to_string())?;
    timeout(LIMIT, recv.read_to_end(64))
        .await
        .map_err(|_| "timeout".to_string())?
        .map_err(|e| e.to_string())
}

/// First connection: full handshake, so the client gets a session ticket.
async fn full_handshake(client: &quinn::Endpoint, addr: std::net::SocketAddr) {
    let conn = quic::connect(client, addr).unwrap().await.unwrap();
    assert_eq!(request(&conn, b"hello").await.unwrap(), b"ok");
    conn.close(0u32.into(), b"");
}

/// 0-RTT works with raw public keys on both providers and both key types;
/// ALPN is unchanged; the server knows which device sent the early data
/// before the handshake finishes (from the ticket), and can tell early
/// streams apart, which is what #61 needs to allow only resync requests.
#[tokio::test]
async fn zero_rtt_with_raw_public_keys() {
    for provider in Provider::ALL {
        for alg in [KeyAlg::Ed25519, KeyAlg::P256] {
            let what = format!("{provider:?} {alg:?}");
            let pair = Pair::new(alg, alg);
            let side = Side::new(provider, Mode::RawPublicKey);
            let server = quic::server_endpoint(pair.server_config(&side), true).unwrap();
            let gate = Gate::new(server.local_addr().unwrap()).await;
            let addr = gate.addr;
            let mut seen =
                spawn_server(server.clone(), pair.server_pins.clone(), Mode::RawPublicKey);
            let client = quic::client_endpoint(pair.client_config(&side)).unwrap();

            // No ticket yet: 0-RTT is not possible.
            assert!(
                quic::connect(&client, addr).unwrap().into_0rtt().is_err(),
                "{what}: 0-RTT without a ticket"
            );
            seen.recv().await.unwrap().unwrap_err(); // that attempt was dropped

            full_handshake(&client, addr).await;
            let first = seen.recv().await.unwrap().unwrap();
            assert!(!first.is_0rtt, "{what}");

            // Second connection: resync request in 0-RTT. The gate holds the
            // client's Finished, so the server handles the request while the
            // handshake is still in progress.
            gate.hold();
            let (conn, accepted) = quic::connect(&client, addr)
                .unwrap()
                .into_0rtt()
                .unwrap_or_else(|_| panic!("{what}: no 0-RTT after a ticket"));
            let reply = request(&conn, b"resync 42").await;
            assert_eq!(reply.as_deref(), Ok(&b"ok"[..]), "{what}");
            let early = seen.recv().await.unwrap().unwrap();
            assert!(
                !early.established_when_handled,
                "{what}: server's handshake finished while the gate held the client's Finished"
            );
            gate.release();
            assert!(accepted.await, "{what}: server refused 0-RTT");
            let alpn = conn
                .handshake_data()
                .unwrap()
                .downcast::<quinn::crypto::rustls::HandshakeData>()
                .unwrap()
                .protocol;
            assert_eq!(alpn.as_deref(), Some(ALPN), "{what}");
            // The server's key is still known on the resumed connection.
            assert_eq!(
                quic::peer_spki(Mode::RawPublicKey, &conn).as_deref(),
                Some(pair.server_key.spki()),
                "{what}"
            );

            assert_eq!(early.data, b"resync 42", "{what}");
            assert!(early.is_0rtt, "{what}: stream not flagged as 0-RTT");
            assert_eq!(
                early.peer_spki_early.as_deref(),
                Some(pair.client_key.spki()),
                "{what}: server can't see the device key during 0-RTT"
            );
            conn.close(0u32.into(), b"");
            server.close(0u32.into(), b"");
        }
    }
}

/// With `max_early_data_size` left at 0 the client resumes but can't send
/// 0-RTT: the configuration switch is the server's to make.
#[tokio::test]
async fn zero_rtt_off_by_default() {
    let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
    let side = Side::new(Provider::AwsLcRs, Mode::RawPublicKey);
    let server = quic::server_endpoint(pair.server_config(&side), false).unwrap();
    let addr = server.local_addr().unwrap();
    let mut seen = spawn_server(server.clone(), pair.server_pins.clone(), Mode::RawPublicKey);
    let client = quic::client_endpoint(pair.client_config(&side)).unwrap();
    full_handshake(&client, addr).await;
    seen.recv().await.unwrap().unwrap();
    // A ticket was issued (the connection resumes), but without early data.
    assert!(quic::connect(&client, addr).unwrap().into_0rtt().is_err());
    server.close(0u32.into(), b"");
}

/// Revoke a device while it holds a session ticket. TLS 1.3 resumption
/// doesn't run the client verifier again, so the resumed handshake (and its
/// 0-RTT data) is accepted at the TLS layer. The server must re-check the
/// pin store on every connection, using the identity restored from the
/// ticket, or disable tickets.
#[tokio::test]
async fn revoked_device_resumes_unless_server_rechecks() {
    for provider in Provider::ALL {
        let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
        let side = Side::new(provider, Mode::RawPublicKey);
        let server = quic::server_endpoint(pair.server_config(&side), true).unwrap();
        let gate = Gate::new(server.local_addr().unwrap()).await;
        let addr = gate.addr;
        let mut seen = spawn_server(server.clone(), pair.server_pins.clone(), Mode::RawPublicKey);
        let client = quic::client_endpoint(pair.client_config(&side)).unwrap();

        full_handshake(&client, addr).await;
        seen.recv().await.unwrap().unwrap();

        pair.server_pins.unpin(pair.client_key.spki());

        // Hold the client's Finished: the server sees the 0-RTT request and
        // closes while the handshake is still in progress.
        gate.hold();

        // Resumed + 0-RTT: the TLS layer lets it through, and the early data
        // reaches the application before anyone has looked at the pin store.
        let (conn, _accepted) = quic::connect(&client, addr)
            .unwrap()
            .into_0rtt()
            .unwrap_or_else(|_| panic!("no 0-RTT"));
        let reply = request(&conn, b"resync 7").await;
        let early = seen.recv().await.unwrap().unwrap();
        assert!(early.is_0rtt && !early.established_when_handled);
        assert_eq!(early.data, b"resync 7");
        assert_eq!(
            early.peer_spki_early.as_deref(),
            Some(pair.client_key.spki())
        );
        assert!(
            !early.still_pinned,
            "the app-level re-check is what catches the revoked key"
        );
        // ...which closes the connection. The request fails (quinn reports
        // the stream as "0-RTT rejected", since the handshake never finished).
        // An application close during the handshake goes out as a bare
        // APPLICATION_ERROR (RFC 9000 section 10.2.3), so the client never
        // learns the reason: the server can't tell a revoked device why.
        assert!(reply.is_err(), "{reply:?}");
        let closed = timeout(LIMIT, conn.closed()).await.unwrap().to_string();
        assert!(closed.contains("during the handshake"), "{closed}");
        gate.release();

        // A fresh client config (no ticket) is refused by the verifier.
        let fresh = quic::client_endpoint(pair.client_config(&side)).unwrap();
        if let Ok(c) = quic::connect(&fresh, addr).unwrap().await {
            request(&c, b"x").await.unwrap_err();
        }
        let refused = seen.recv().await.unwrap().unwrap_err();
        assert!(refused.contains("NotPinned"), "{refused}");
        server.close(0u32.into(), b"");
    }
}

/// The same holds on the TCP path: a resumed TLS 1.3 session skips the
/// client verifier, and `peer_certificates()` still returns the device key.
#[tokio::test]
async fn tcp_resumption_skips_verifier_too() {
    use rustls::HandshakeKind;
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    for provider in Provider::ALL {
        let pair = Pair::new(KeyAlg::P256, KeyAlg::Ed25519);
        let side = Side::new(provider, Mode::RawPublicKey);
        let acceptor = TlsAcceptor::from(Arc::new(pair.server_config(&side)));
        let connector = TlsConnector::from(Arc::new(pair.client_config(&side)));
        let listener = ws::listener().await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut out = vec![];
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut tls = acceptor.accept(tcp).await.unwrap();
                // Read so the server sends its tickets and sees the client finish.
                let mut b = [0u8; 1];
                tokio::io::AsyncReadExt::read_exact(&mut tls, &mut b)
                    .await
                    .unwrap();
                let (_, c) = tls.get_ref();
                out.push((
                    c.handshake_kind(),
                    peer_spki(Mode::RawPublicKey, c.peer_certificates().unwrap()),
                ));
            }
            out
        });

        for i in 0..2 {
            if i == 1 {
                pair.server_pins.unpin(pair.client_key.spki());
            }
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from(SERVER_NAME).unwrap();
            let mut tls = connector.connect(name, tcp).await.unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut tls, b"x")
                .await
                .unwrap();
            // Give the client time to read the server's tickets.
            let mut b = [0u8; 1];
            let _ = timeout(
                std::time::Duration::from_millis(100),
                tokio::io::AsyncReadExt::read(&mut tls, &mut b),
            )
            .await;
        }

        let out = srv.await.unwrap();
        assert_eq!(out[0].0, Some(HandshakeKind::Full));
        assert_eq!(
            out[1].0,
            Some(HandshakeKind::Resumed),
            "second connection resumed although the key was unpinned"
        );
        assert_eq!(out[1].1.as_deref(), Some(pair.client_key.spki()));
    }
}

/// Review of #132: on the server, quinn's `RecvStream::is_0rtt()` is
/// `is_handshaking()` at the moment the application *accepts* the stream,
/// not whether its data arrived in 0-RTT packets. A stream the client sent
/// as 0-RTT, accepted after the handshake completes, reports `false`.
///
/// That is safe once the handshake has *succeeded* (a replayed 0-RTT flight
/// can never complete it), but the #61 rule has to be keyed on successful
/// establishment, not on the stream flag: act only on resync before it, and
/// after awaiting `ZeroRttAccepted` check `close_reason()`, since on the
/// server that future also resolves when the handshake fails.
#[tokio::test]
async fn is_0rtt_reflects_accept_time() {
    let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
    let side = Side::new(Provider::AwsLcRs, Mode::RawPublicKey);
    let server = quic::server_endpoint(pair.server_config(&side), true).unwrap();
    let addr = server.local_addr().unwrap();
    let ep = server.clone();
    let srv = tokio::spawn(async move {
        let mut flags = vec![];
        for _ in 0..2 {
            let incoming = ep.accept().await.unwrap();
            let (conn, established) = incoming.accept().unwrap().into_0rtt().unwrap();
            // Wait for the handshake before accepting the stream.
            // On the server this future also resolves if the handshake
            // fails (its bool is meaningless), so check the connection.
            established.await;
            assert!(conn.close_reason().is_none(), "handshake failed");
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            flags.push(recv.is_0rtt());
            recv.read_to_end(64).await.unwrap();
            send.write_all(b"ok").await.unwrap();
            send.finish().unwrap();
            let _ = timeout(LIMIT, conn.closed()).await;
        }
        flags
    });

    let client = quic::client_endpoint(pair.client_config(&side)).unwrap();
    full_handshake(&client, addr).await;
    let (conn, accepted) = quic::connect(&client, addr)
        .unwrap()
        .into_0rtt()
        .unwrap_or_else(|_| panic!("no 0-RTT"));
    // Written before the handshake: this goes out as 0-RTT.
    assert_eq!(request(&conn, b"resync 1").await.unwrap(), b"ok");
    assert!(accepted.await, "server accepted the 0-RTT data");
    conn.close(0u32.into(), b"");

    let flags = srv.await.unwrap();
    assert_eq!(
        flags,
        [false, false],
        "early data accepted after the handshake is not flagged"
    );
    server.close(0u32.into(), b"");
}

/// Review of #132: the client side has the same resumption gap. A client
/// that unpins a server but keeps its `ClientConfig` (and so its session
/// cache) still resumes to that server and sends 0-RTT data, because TLS 1.3
/// resumption doesn't run `verify_server_cert`. Building a new
/// `ClientConfig` (fresh session cache) on every pin change closes it.
#[tokio::test]
async fn client_resumes_to_unpinned_server_unless_config_rebuilt() {
    for provider in Provider::ALL {
        let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::P256);
        let side = Side::new(provider, Mode::RawPublicKey);
        let server = quic::server_endpoint(pair.server_config(&side), true).unwrap();
        let gate = Gate::new(server.local_addr().unwrap()).await;
        let addr = gate.addr;
        let mut seen = spawn_server(server.clone(), pair.server_pins.clone(), Mode::RawPublicKey);
        let client = quic::client_endpoint(pair.client_config(&side)).unwrap();

        full_handshake(&client, addr).await;
        seen.recv().await.unwrap().unwrap();

        pair.client_pins.unpin(pair.server_key.spki());
        gate.hold();

        // Same config: resumes, and the 0-RTT request reaches the server.
        let (conn, accepted) = quic::connect(&client, addr)
            .unwrap()
            .into_0rtt()
            .unwrap_or_else(|_| panic!("{provider:?}: no 0-RTT"));
        assert_eq!(request(&conn, b"resync 9").await.unwrap(), b"ok");
        let early = seen.recv().await.unwrap().unwrap();
        assert!(
            early.is_0rtt && !early.established_when_handled && early.data == b"resync 9",
            "{provider:?}"
        );
        gate.release();
        assert!(
            accepted.await,
            "{provider:?}: resumed to an unpinned server"
        );
        conn.close(0u32.into(), b"");

        // Rebuilt config (fresh session cache): the verifier runs and refuses.
        let fresh = quic::client_endpoint(pair.client_config(&side)).unwrap();
        let err = quic::connect(&fresh, addr).unwrap().await.unwrap_err();
        assert!(err.to_string().contains("NotPinned"), "{provider:?}: {err}");
        server.close(0u32.into(), b"");
    }
}
