//! The client side: a QUIC endpoint that connects to Baud servers with a
//! device key, trusting each server only through its pins.
//!
//! [`Connector`] keeps one TLS config per server, and with it that
//! server's session cache. A resumed TLS 1.3 handshake doesn't run the
//! pinning verifier, so a cached ticket would still resume to a server
//! whose pin was dropped (a rotated or compromised host key). The connector
//! therefore builds a new config, with a fresh session cache, whenever the
//! pins it is given for a server differ from the ones its config was built
//! with.
//!
//! QUIC 0-RTT is used for one thing: a resync request
//! ([`crate::resync`]), sent by [`Connector::resync`]. [`Connector::connect`]
//! returns only once the handshake has completed, so nothing else can go
//! out as early data.

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use baud_auth::PublicKey;

use crate::resync::Resync;
use crate::{KeySigner, SERVER_NAME, client_config, quic_client_crypto};

/// A server to connect to.
#[derive(Clone, Debug)]
pub struct Server<'a> {
    /// What the client calls the server: its configs are cached under it.
    pub id: &'a str,
    pub addr: SocketAddr,
    /// The host keys the client trusts for it, from pairing. Never empty.
    pub pins: &'a [PublicKey],
}

/// Why [`Connector::connect`] or [`Connector::resync`] failed.
#[derive(Debug)]
pub enum ConnectError {
    /// The TLS config couldn't be built (no pins, say).
    Config(String),
    /// quinn refused to start the connection.
    Quic(quinn::ConnectError),
    /// The handshake failed, or the connection ended.
    Connection(quinn::ConnectionError),
    /// The resync request couldn't be sent.
    Write(quinn::WriteError),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(e) => f.write_str(e),
            Self::Quic(e) => e.fmt(f),
            Self::Connection(e) => e.fmt(f),
            Self::Write(e) => e.fmt(f),
        }
    }
}

/// A connection made by [`Connector::resync`].
#[derive(Debug)]
pub struct Resynced {
    /// The connection; its handshake has completed successfully.
    pub connection: quinn::Connection,
    /// The control stream, with the resync request written to it. Its
    /// replies come on `recv`: the handshake's line, then a control frame
    /// per subscribe (request ids in [`Resync`]).
    pub send: quinn::SendStream,
    pub recv: quinn::RecvStream,
    /// Whether the request went out as 0-RTT and the server took it. If
    /// not (no ticket, or the server refused early data), it was sent
    /// after the handshake instead, with the same effect.
    pub early: bool,
}

impl std::error::Error for ConnectError {}

/// A client QUIC endpoint with a device key.
pub struct Connector {
    endpoint: quinn::Endpoint,
    device: Arc<dyn KeySigner>,
    configs: Mutex<HashMap<String, Cached>>,
}

struct Cached {
    /// Sorted, without duplicates, so the order pins come in doesn't
    /// matter.
    pins: Vec<PublicKey>,
    config: quinn::ClientConfig,
}

impl fmt::Debug for Connector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connector")
            .field("device", &self.device.public_key().fingerprint())
            .finish_non_exhaustive()
    }
}

impl Connector {
    /// A connector on `endpoint` (a client endpoint: [`Connector::bind`]
    /// makes one).
    pub fn new(endpoint: quinn::Endpoint, device: Arc<dyn KeySigner>) -> Self {
        Self {
            endpoint,
            device,
            configs: Mutex::new(HashMap::new()),
        }
    }

    /// A connector on a new UDP socket bound to `local` (`0.0.0.0:0` or
    /// `[::]:0` for any). Must be called within a Tokio runtime.
    pub fn bind(local: SocketAddr, device: Arc<dyn KeySigner>) -> std::io::Result<Self> {
        Ok(Self::new(quinn::Endpoint::client(local)?, device))
    }

    /// The endpoint, to close or wait on.
    pub fn endpoint(&self) -> &quinn::Endpoint {
        &self.endpoint
    }

    /// Connects to `server` and returns once the handshake has completed:
    /// no early data. Its TLS config (and session cache) is rebuilt first
    /// if `server.pins` differ from the last call's.
    pub async fn connect(&self, server: &Server<'_>) -> Result<quinn::Connection, ConnectError> {
        self.start(server)?.await.map_err(ConnectError::Connection)
    }

    /// Connects to `server` and sends `request` on the control stream: as
    /// 0-RTT early data if the client holds a ticket from the server,
    /// otherwise right after the handshake. Nothing else is sent before
    /// the handshake has completed, and this returns only after it has, so
    /// the caller's next call or input can't go out as early data.
    ///
    /// The server answers the request either way; a server that refused
    /// the early data never saw it, and gets it again after the handshake.
    pub async fn resync(
        &self,
        server: &Server<'_>,
        request: &Resync,
    ) -> Result<Resynced, ConnectError> {
        let connecting = self.start(server)?;
        let connection = match connecting.into_0rtt() {
            Ok((connection, accepted)) => {
                let sent = send_request(&connection, request).await;
                // On a client this resolves once the handshake is done,
                // true if the server took the early data.
                let accepted = accepted.await;
                if let Some(e) = connection.close_reason() {
                    return Err(ConnectError::Connection(e));
                }
                match (sent, accepted) {
                    (Ok((send, recv)), true) => {
                        return Ok(Resynced {
                            connection,
                            send,
                            recv,
                            early: true,
                        });
                    }
                    // The handshake ended, refusing the early data, before
                    // the stream was opened: it is a live 1-RTT stream, and
                    // the request already went out on it. (On a client,
                    // `is_0rtt()` says whether the stream was opened before
                    // the handshake completed.)
                    (Ok((send, recv)), false) if !recv.is_0rtt() => {
                        return Ok(Resynced {
                            connection,
                            send,
                            recv,
                            early: false,
                        });
                    }
                    (Err(e), true) => return Err(e),
                    // The server refused the early data, and quinn dropped
                    // the streams opened in it: send it again.
                    (_, false) => connection,
                }
            }
            // No ticket for 0-RTT: a full handshake first.
            Err(connecting) => connecting.await.map_err(ConnectError::Connection)?,
        };
        let (send, recv) = send_request(&connection, request).await?;
        Ok(Resynced {
            connection,
            send,
            recv,
            early: false,
        })
    }

    /// Starts a connection, without turning it into a 0-RTT one.
    fn start(&self, server: &Server<'_>) -> Result<quinn::Connecting, ConnectError> {
        let config = self.config_for(server)?;
        self.endpoint
            .connect_with(config, server.addr, SERVER_NAME)
            .map_err(ConnectError::Quic)
    }

    /// Drops the cached config for `id`, and with it the server's session
    /// tickets: the next connection makes a full handshake.
    pub fn forget(&self, id: &str) {
        self.lock().remove(id);
    }

    fn config_for(&self, server: &Server<'_>) -> Result<quinn::ClientConfig, ConnectError> {
        let mut pins = server.pins.to_vec();
        pins.sort_by_key(PublicKey::to_spki_der);
        pins.dedup();
        let mut configs = self.lock();
        if let Some(cached) = configs.get(server.id)
            && cached.pins == pins
        {
            return Ok(cached.config.clone());
        }
        let tls = client_config(Arc::clone(&self.device), pins.clone())
            .map_err(|e| ConnectError::Config(e.to_string()))?;
        let crypto = quic_client_crypto(tls).map_err(ConnectError::Config)?;
        let config = quinn::ClientConfig::new(Arc::new(crypto));
        configs.insert(
            server.id.to_owned(),
            Cached {
                pins,
                config: config.clone(),
            },
        );
        Ok(config)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Cached>> {
        self.configs.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Opens the control stream and writes `request` to it.
async fn send_request(
    connection: &quinn::Connection,
    request: &Resync,
) -> Result<(quinn::SendStream, quinn::RecvStream), ConnectError> {
    let (mut send, recv) = connection
        .open_bi()
        .await
        .map_err(ConnectError::Connection)?;
    send.write_all(request.as_bytes())
        .await
        .map_err(ConnectError::Write)?;
    Ok((send, recv))
}
