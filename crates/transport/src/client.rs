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

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use baud_auth::PublicKey;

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

/// Why [`Connector::connect`] couldn't start a connection.
#[derive(Debug)]
pub enum ConnectError {
    /// The TLS config couldn't be built (no pins, say).
    Config(String),
    /// quinn refused to start the connection.
    Quic(quinn::ConnectError),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(e) => f.write_str(e),
            Self::Quic(e) => e.fmt(f),
        }
    }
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

    /// Starts a connection to `server`. Its TLS config (and session cache)
    /// is rebuilt first if `server.pins` differ from the last call's.
    pub fn connect(&self, server: &Server<'_>) -> Result<quinn::Connecting, ConnectError> {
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
