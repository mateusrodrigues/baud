//! Reaching a server that may be at any of several addresses: the first to
//! complete a handshake wins, and the others are dropped before anything is
//! sent on them. The TLS config decides who may win.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use baud_auth::Fingerprint;
use baud_auth::pairing::Address;
use quinn::{ConnectionError, TransportErrorCode};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::SERVER_NAME;
use crate::verify::refused_key;

/// How long an address may take, name lookup included.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Why an address didn't lead to the server.
#[derive(Clone, Debug)]
pub enum Unreached {
    /// The server there has a host key the client doesn't trust: this one,
    /// if it is a key at all.
    OtherHost(Option<Fingerprint>),
    /// Nothing answered in time.
    Timeout,
    /// The handshake failed for another reason.
    Connection(ConnectionError),
    /// Anything else, a failed name lookup included.
    Other(String),
}

impl fmt::Display for Unreached {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherHost(Some(key)) => {
                write!(f, "the server there has another host key, {key}")
            }
            Self::OtherHost(None) => f.write_str("the server there has no key Baud knows"),
            Self::Timeout => f.write_str("no answer"),
            Self::Connection(e) => f.write_str(&plain(&e.to_string())),
            Self::Other(e) => f.write_str(e),
        }
    }
}

impl From<ConnectionError> for Unreached {
    fn from(e: ConnectionError) -> Self {
        match e {
            // The verifier refuses only a key that isn't trusted, or no
            // Baud key at all.
            ConnectionError::TransportError(e) if is_crypto(e.code) => {
                Self::OtherHost(refused_key(&e.reason))
            }
            ConnectionError::TimedOut => Self::Timeout,
            e => Self::Connection(e),
        }
    }
}

/// Text the other end had a hand in, fit to show: it may be anyone, and
/// what it says may end up on a terminal.
pub(crate) fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(300).collect()
}

/// Whether `code` is a TLS alert.
pub(crate) fn is_crypto(code: TransportErrorCode) -> bool {
    (0x100..0x200).contains(&u64::from(code))
}

/// A client endpoint per IP version; a machine may lack either.
#[derive(Clone)]
pub(crate) struct Endpoints {
    v4: Result<quinn::Endpoint, Arc<str>>,
    v6: Result<quinn::Endpoint, Arc<str>>,
}

impl Endpoints {
    /// On new UDP sockets. Fails if neither IP version has one.
    pub(crate) fn bind() -> io::Result<Self> {
        let v4 = quinn::Endpoint::client((Ipv4Addr::UNSPECIFIED, 0).into());
        let v6 = quinn::Endpoint::client((Ipv6Addr::UNSPECIFIED, 0).into());
        match (v4, v6) {
            (Err(e), Err(_)) => Err(e),
            (v4, v6) => {
                let why = |e: io::Error| Arc::from(format!("cannot open a UDP socket: {e}"));
                Ok(Self {
                    v4: v4.map_err(why),
                    v6: v6.map_err(why),
                })
            }
        }
    }

    pub(crate) fn for_address(&self, addr: &SocketAddr) -> Result<&quinn::Endpoint, String> {
        match addr {
            SocketAddr::V4(_) => self.v4.as_ref(),
            SocketAddr::V6(_) => self.v6.as_ref(),
        }
        .map_err(|e| e.to_string())
    }

    fn all(&self) -> impl Iterator<Item = &quinn::Endpoint> {
        [&self.v4, &self.v6].into_iter().flatten()
    }

    /// Waits until every connection's last packets are out.
    pub(crate) async fn idle(&self) {
        for endpoint in self.all() {
            endpoint.wait_idle().await;
        }
    }
}

impl From<quinn::Endpoint> for Endpoints {
    /// One endpoint for every address; it says itself which it can't reach.
    fn from(endpoint: quinn::Endpoint) -> Self {
        Self {
            v4: Ok(endpoint.clone()),
            v6: Ok(endpoint),
        }
    }
}

/// Connects to the first of `addresses` that completes a handshake. They
/// are tried in order, each `head_start` after the one before or once all
/// those under way have failed; without a head start all at once.
///
/// If none does, says why for each, in the order given.
pub(crate) async fn first(
    endpoints: &Endpoints,
    config: &quinn::ClientConfig,
    addresses: &[Address],
    head_start: Duration,
) -> Result<(quinn::Connection, Address), Vec<(Address, Unreached)>> {
    let mut attempts = JoinSet::new();
    let mut failed: Vec<Option<Unreached>> = vec![None; addresses.len()];
    let mut next = 0;
    loop {
        if next < addresses.len() {
            let (endpoints, config) = (endpoints.clone(), config.clone());
            let (i, address) = (next, addresses[next].clone());
            attempts.spawn(async move {
                let reached = connect_one(&endpoints, &config, &address, CONNECT_TIMEOUT);
                (i, reached.await)
            });
            next += 1;
            if head_start.is_zero() && next < addresses.len() {
                continue;
            }
        }
        // Until the next address is due, or there is nothing to wait for.
        let due = tokio::time::sleep(head_start);
        tokio::pin!(due);
        loop {
            let done = tokio::select! {
                done = attempts.join_next() => done,
                () = &mut due, if next < addresses.len() => break,
            };
            match done {
                Some(Ok((i, Ok(connection)))) => return Ok((connection, addresses[i].clone())),
                Some(Ok((i, Err(why)))) => failed[i] = Some(why),
                // An attempt neither panics nor is cancelled; its address
                // gets a reason below all the same.
                Some(Err(_)) => {}
                None if next < addresses.len() => break,
                None => {
                    let why = |f: Option<Unreached>| {
                        f.unwrap_or_else(|| Unreached::Other("the attempt broke off".into()))
                    };
                    return Err(addresses
                        .iter()
                        .cloned()
                        .zip(failed.into_iter().map(why))
                        .collect());
                }
            }
        }
    }
}

/// Connects to one address, within `limit`: to every IP address its name
/// has, at once.
async fn connect_one(
    endpoints: &Endpoints,
    config: &quinn::ClientConfig,
    address: &Address,
    limit: Duration,
) -> Result<quinn::Connection, Unreached> {
    let deadline = Instant::now() + limit;
    let lookup = tokio::net::lookup_host((address.host(), address.port()));
    let found: Vec<SocketAddr> = tokio::time::timeout_at(deadline, lookup)
        .await
        .map_err(|_| Unreached::Timeout)?
        .map_err(|e| Unreached::Other(format!("cannot look it up: {e}")))?
        .collect();
    connect_any(endpoints, config, found, deadline).await
}

/// Connects to the first of `found` that completes a handshake. If none
/// does, says why for the last to fail, unless another host answered at one
/// of them: that says more than silence at the others, whichever came first.
async fn connect_any(
    endpoints: &Endpoints,
    config: &quinn::ClientConfig,
    found: Vec<SocketAddr>,
    deadline: Instant,
) -> Result<quinn::Connection, Unreached> {
    let mut failure = Unreached::Other("the name has no address".into());
    let mut attempts = JoinSet::new();
    for addr in found {
        let connecting = endpoints.for_address(&addr).and_then(|endpoint| {
            endpoint
                .connect_with(config.clone(), addr, SERVER_NAME)
                .map_err(|e| e.to_string())
        });
        match connecting {
            Ok(c) => drop(attempts.spawn(c)),
            Err(e) => failure = Unreached::Other(e),
        }
    }
    loop {
        let done = tokio::time::timeout_at(deadline, attempts.join_next()).await;
        let (why, last) = match done {
            Ok(None) => return Err(failure),
            Ok(Some(Ok(Ok(connection)))) => return Ok(connection),
            Ok(Some(Ok(Err(e)))) => (e.into(), false),
            Ok(Some(Err(e))) => (Unreached::Other(e.to_string()), false),
            Err(_) => (Unreached::Timeout, true),
        };
        if !matches!(failure, Unreached::OtherHost(_)) {
            failure = why;
        }
        if last {
            return Err(failure);
        }
    }
}

#[cfg(test)]
mod tests {
    use baud_auth::{KeyAlgorithm, PublicKey, SigningKey};

    use super::*;
    use crate::{DeviceLookup, KeySigner, client_config, quic_client_crypto, quic_server_crypto};

    fn signer() -> Arc<dyn KeySigner> {
        Arc::new(SigningKey::generate(KeyAlgorithm::Ed25519).unwrap())
    }

    #[derive(Debug)]
    struct Nobody;

    impl DeviceLookup for Nobody {
        fn is_authorized(&self, _: &PublicKey) -> bool {
            false
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn silence_at_one_address_does_not_hide_another_host_at_the_other() {
        let host = signer();
        let key = host.public_key().fingerprint();
        let tls = crate::server_config(host, Arc::new(Nobody)).unwrap();
        let config = quinn::ServerConfig::with_crypto(Arc::new(quic_server_crypto(tls).unwrap()));
        let server = quinn::Endpoint::server(config, (Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let other = server.local_addr().unwrap();
        tokio::spawn(async move {
            while let Some(incoming) = server.accept().await {
                let _ = incoming.await;
            }
        });
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let silent = socket.local_addr().unwrap();

        let pinned = signer().public_key().clone();
        let tls = client_config(signer(), vec![pinned]).unwrap();
        let config = quinn::ClientConfig::new(Arc::new(quic_client_crypto(tls).unwrap()));
        let endpoints = Endpoints::bind().unwrap();
        let reach = async |found: Vec<SocketAddr>| {
            let deadline = Instant::now() + Duration::from_secs(2);
            connect_any(&endpoints, &config, found, deadline)
                .await
                .expect_err("connected")
        };
        for found in [vec![silent, other], vec![other, silent]] {
            let why = reach(found).await;
            assert!(
                matches!(&why, Unreached::OtherHost(Some(k)) if *k == key),
                "{why}"
            );
        }
        assert!(matches!(reach(vec![silent]).await, Unreached::Timeout));
    }
}
