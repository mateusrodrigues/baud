//! Shared test harness: run one handshake over QUIC or WebSocket and report
//! what each side saw.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use baud_spike_rustls_rpk::*;
use futures_util::{SinkExt, StreamExt};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

pub const LIMIT: Duration = Duration::from_secs(5);
pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-baud-pairing";

/// A server and a client that have pinned each other.
pub struct Pair {
    pub server_key: DeviceKey,
    pub client_key: DeviceKey,
    /// Client keys the server trusts (`authorized_devices`).
    pub server_pins: Arc<PinStore>,
    /// Server keys the client trusts (from the pairing QR code).
    pub client_pins: Arc<PinStore>,
}

impl Pair {
    pub fn new(server: KeyAlg, client: KeyAlg) -> Self {
        let server_key = DeviceKey::generate(server);
        let client_key = DeviceKey::generate(client);
        let server_pins = PinStore::new();
        let client_pins = PinStore::new();
        server_pins.pin(client_key.spki()).unwrap();
        client_pins.pin(server_key.spki()).unwrap();
        Self {
            server_key,
            client_key,
            server_pins,
            client_pins,
        }
    }

    pub fn server_config(&self, side: &Side) -> rustls::ServerConfig {
        server_config(side, &self.server_key, self.server_pins.clone()).unwrap()
    }

    pub fn client_config(&self, side: &Side) -> rustls::ClientConfig {
        client_config(side, &self.client_key, self.client_pins.clone()).unwrap()
    }
}

/// What one side knows after a successful handshake and one echo.
#[derive(Debug)]
pub struct Connected {
    pub peer_spki: Vec<u8>,
    pub alpn: Option<Vec<u8>>,
    pub exporter: [u8; 32],
}

#[derive(Debug)]
pub struct Outcome {
    pub client: Result<Connected, String>,
    pub server: Result<Connected, String>,
}

impl Outcome {
    pub fn assert_ok(&self) -> (&Connected, &Connected) {
        match (&self.client, &self.server) {
            (Ok(c), Ok(s)) => (c, s),
            _ => panic!("expected success, got {self:#?}"),
        }
    }

    /// Both sides must fail; at least one must mention `needle`.
    pub fn assert_rejected(&self, needle: &str) {
        let (c, s) = match (&self.client, &self.server) {
            (Err(c), Err(s)) => (c, s),
            _ => panic!("expected both sides to fail, got {self:#?}"),
        };
        assert!(
            c.contains(needle) || s.contains(needle),
            "expected {needle:?} in\n  client: {c}\n  server: {s}"
        );
    }
}

fn err(e: impl std::fmt::Display) -> String {
    format!("{e:#}")
}

async fn limited<T>(
    what: &str,
    f: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    timeout(LIMIT, f)
        .await
        .unwrap_or_else(|_| Err(format!("{what}: timed out")))
}

// ---------------------------------------------------------------- QUIC

fn quic_info(mode: Mode, conn: &quinn::Connection) -> Result<Connected, String> {
    let alpn = conn
        .handshake_data()
        .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|d| d.protocol.clone());
    let mut exporter = [0u8; 32];
    conn.export_keying_material(&mut exporter, EXPORTER_LABEL, b"")
        .map_err(|e| format!("exporter: {e:?}"))?;
    Ok(Connected {
        peer_spki: quic::peer_spki(mode, conn).ok_or("no peer identity")?,
        alpn,
        exporter,
    })
}

/// One QUIC handshake plus a bidirectional echo.
pub async fn quic_run(
    mode: Mode,
    scfg: rustls::ServerConfig,
    ccfg: rustls::ClientConfig,
) -> Outcome {
    let server = quic::server_endpoint(scfg, true).unwrap();
    let addr = server.local_addr().unwrap();
    assert!(addr.ip().is_loopback());

    let srv = tokio::spawn(async move {
        let r = limited("server", async {
            let incoming = server.accept().await.ok_or("endpoint closed")?;
            let conn = incoming.await.map_err(err)?;
            let (mut send, mut recv) = conn.accept_bi().await.map_err(err)?;
            let msg = recv.read_to_end(64).await.map_err(err)?;
            send.write_all(&msg).await.map_err(err)?;
            send.finish().map_err(err)?;
            let info = quic_info(mode, &conn)?;
            conn.closed().await;
            Ok(info)
        })
        .await;
        server.close(0u32.into(), b"");
        r
    });

    let client = quic::client_endpoint(ccfg).unwrap();
    let cli = limited("client", async {
        let conn = quic::connect(&client, addr)
            .map_err(err)?
            .await
            .map_err(err)?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(err)?;
        send.write_all(b"ping").await.map_err(err)?;
        send.finish().map_err(err)?;
        let echo = recv.read_to_end(64).await.map_err(err)?;
        if echo != b"ping" {
            return Err("bad echo".into());
        }
        let info = quic_info(mode, &conn)?;
        conn.close(0u32.into(), b"done");
        Ok(info)
    })
    .await;
    client.wait_idle().await;

    Outcome {
        client: cli,
        server: srv.await.unwrap(),
    }
}

// ----------------------------------------------------------- WebSocket

fn tls_info(mode: Mode, conn: &rustls::CommonState) -> Result<Connected, String> {
    let chain = conn.peer_certificates().ok_or("no peer identity")?;
    Ok(Connected {
        peer_spki: peer_spki(mode, chain).ok_or("bad peer identity")?,
        alpn: conn.alpn_protocol().map(|p| p.to_vec()),
        exporter: [0; 32],
    })
}

/// One TLS handshake, WebSocket upgrade and a message echo over TCP.
pub async fn ws_run(mode: Mode, scfg: rustls::ServerConfig, ccfg: rustls::ClientConfig) -> Outcome {
    let listener = ws::listener().await.unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    let scfg = Arc::new(scfg);

    let srv = tokio::spawn(async move {
        limited("server", async {
            let mut ws = ws::accept(&listener, scfg).await.map_err(err)?;
            let msg = ws
                .next()
                .await
                .ok_or("closed before message")?
                .map_err(err)?;
            ws.send(msg).await.map_err(err)?;
            let (_, conn) = ws.get_ref().get_ref();
            let mut info = tls_info(mode, conn)?;
            conn.export_keying_material(&mut info.exporter, EXPORTER_LABEL, None)
                .map_err(err)?;
            let _ = ws.close(None).await;
            Ok(info)
        })
        .await
    });

    let cli = limited("client", async {
        let mut ws = ws::connect(addr, Arc::new(ccfg)).await.map_err(err)?;
        ws.send(Message::binary(b"ping".to_vec()))
            .await
            .map_err(err)?;
        let echo = ws.next().await.ok_or("closed before echo")?.map_err(err)?;
        if echo.into_data().as_ref() != b"ping" {
            return Err("bad echo".into());
        }
        let (_, conn) = ws.get_ref().get_ref();
        let mut info = tls_info(mode, conn)?;
        conn.export_keying_material(&mut info.exporter, EXPORTER_LABEL, None)
            .map_err(err)?;
        Ok(info)
    })
    .await;

    Outcome {
        client: cli,
        server: srv.await.unwrap(),
    }
}

/// Which transport a negative case runs over.
#[derive(Clone, Copy, Debug)]
pub enum Transport {
    Quic,
    WebSocket,
}

impl Transport {
    pub const ALL: [Transport; 2] = [Transport::Quic, Transport::WebSocket];

    pub async fn run(
        self,
        mode: Mode,
        scfg: rustls::ServerConfig,
        ccfg: rustls::ClientConfig,
    ) -> Outcome {
        match self {
            Transport::Quic => quic_run(mode, scfg, ccfg).await,
            Transport::WebSocket => ws_run(mode, scfg, ccfg).await,
        }
    }
}
