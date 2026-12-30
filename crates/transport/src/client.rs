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
//! [`Connector::reach`] takes every address a server may be at.
//!
//! QUIC 0-RTT is used for one thing: a resync request
//! ([`crate::resync`]), sent by [`Connector::resync`]. [`Connector::connect`]
//! returns only once the handshake has completed, so nothing else can go
//! out as early data.

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use baud_auth::PublicKey;
use baud_auth::pairing::Address;

pub use crate::reach::Unreached;
use crate::reach::{self, Endpoints};
use crate::resync::Resync;
use crate::{KeySigner, SERVER_NAME, client_config, close, quic_client_crypto};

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

/// Why [`Connector::reach`] failed.
#[derive(Debug)]
pub enum ReachError {
    /// The TLS config couldn't be built (no pins, say).
    Config(String),
    /// No address led to the server. Why, for each.
    Unreached(Vec<(Address, Unreached)>),
}

/// Why a connection past its handshake ended, as the client sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The server doesn't trust this device. In TLS 1.3 the client's side of
    /// the handshake is over before the server has looked at the device's
    /// key, so a refusal only shows on the first use of the connection.
    Untrusted,
    /// The server closed it because it revoked the device, or changed what
    /// the device may do.
    Revoked,
    ShuttingDown,
    /// The server was done with it.
    Done,
    /// The link is dead: nothing came for too long.
    TimedOut,
    Other(String),
}

impl From<&quinn::ConnectionError> for Ended {
    fn from(e: &quinn::ConnectionError) -> Self {
        use quinn::ConnectionError as E;
        match e {
            E::ConnectionClosed(c) if reach::is_crypto(c.error_code) => Self::Untrusted,
            E::ApplicationClosed(c) => match u32::try_from(c.error_code.into_inner()) {
                Ok(close::UNAUTHORIZED) => Self::Untrusted,
                Ok(close::REVOKED) => Self::Revoked,
                Ok(close::SHUTDOWN) => Self::ShuttingDown,
                Ok(close::NORMAL) => Self::Done,
                _ => Self::Other(reach::plain(&e.to_string())),
            },
            E::TimedOut => Self::TimedOut,
            e => Self::Other(reach::plain(&e.to_string())),
        }
    }
}

impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Untrusted => "the server doesn't trust this device",
            Self::Revoked => "the server revoked this device, or changed what it may do",
            Self::ShuttingDown => "the server is shutting down",
            Self::Done => "the server closed the connection",
            Self::TimedOut => "no answer from the server",
            Self::Other(e) => e,
        })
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

/// How often an idle client says that it is still there. The server drops a
/// connection that is silent for 30 seconds, and so does the client: this
/// is how both keep one that is only quiet, and how the client notices a
/// dead link.
const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// How many streams the server may have open to a client: one for each pane
/// it watches. The server waits, with everything it has to send, once they
/// are used up.
const MAX_PANE_STREAMS: u32 = 1024;

/// How much longer [`Connector::reach`] gives each address than the next:
/// the first is the one most likely to work.
const HEAD_START: Duration = Duration::from_millis(250);

/// A client QUIC endpoint with a device key.
pub struct Connector {
    endpoints: Endpoints,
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
        Self::on(endpoint.into(), device)
    }

    /// A connector for servers at any address, on UDP sockets of its own.
    /// Must be called within a Tokio runtime.
    pub fn bind_any(device: Arc<dyn KeySigner>) -> std::io::Result<Self> {
        Ok(Self::on(Endpoints::bind()?, device))
    }

    fn on(endpoints: Endpoints, device: Arc<dyn KeySigner>) -> Self {
        Self {
            endpoints,
            device,
            configs: Mutex::new(HashMap::new()),
        }
    }

    /// A connector on a new UDP socket bound to `local` (`0.0.0.0:0` or
    /// `[::]:0` for any). Must be called within a Tokio runtime.
    pub fn bind(local: SocketAddr, device: Arc<dyn KeySigner>) -> std::io::Result<Self> {
        Ok(Self::new(quinn::Endpoint::client(local)?, device))
    }

    /// Waits until the last packets of every connection that was closed are
    /// out.
    pub async fn wait_idle(&self) {
        self.endpoints.idle().await;
    }

    /// Connects to the server `id`, which has one of the keys `pins` and is
    /// at one of `addresses` (the likeliest first): the first address to
    /// complete a handshake wins. No early data. Returns the address too.
    pub async fn reach(
        &self,
        id: &str,
        pins: &[PublicKey],
        addresses: &[Address],
    ) -> Result<(quinn::Connection, Address), ReachError> {
        let config = self.config_for(id, pins).map_err(ReachError::Config)?;
        reach::first(&self.endpoints, &config, addresses, HEAD_START)
            .await
            .map_err(ReachError::Unreached)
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
        let config = self
            .config_for(server.id, server.pins)
            .map_err(ConnectError::Config)?;
        self.endpoints
            .for_address(&server.addr)
            .map_err(ConnectError::Config)?
            .connect_with(config, server.addr, SERVER_NAME)
            .map_err(ConnectError::Quic)
    }

    /// Drops the cached config for `id`, and with it the server's session
    /// tickets: the next connection makes a full handshake.
    pub fn forget(&self, id: &str) {
        self.lock().remove(id);
    }

    fn config_for(&self, id: &str, pins: &[PublicKey]) -> Result<quinn::ClientConfig, String> {
        let mut pins = pins.to_vec();
        pins.sort_by_key(PublicKey::to_spki_der);
        pins.dedup();
        let mut configs = self.lock();
        if let Some(cached) = configs.get(id)
            && cached.pins == pins
        {
            return Ok(cached.config.clone());
        }
        let tls =
            client_config(Arc::clone(&self.device), pins.clone()).map_err(|e| e.to_string())?;
        let mut config = quinn::ClientConfig::new(Arc::new(quic_client_crypto(tls)?));
        let mut transport = quinn::TransportConfig::default();
        transport.keep_alive_interval(Some(KEEP_ALIVE));
        transport.max_concurrent_uni_streams(MAX_PANE_STREAMS.into());
        config.transport_config(Arc::new(transport));
        configs.insert(
            id.to_owned(),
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
