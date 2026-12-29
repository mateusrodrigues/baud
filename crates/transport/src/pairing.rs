//! Pairing over the network: how a device whose key nobody trusts yet
//! reaches a server that is pairing, proves that it has the code, and
//! learns the server's host key. The code, its proofs and the link are
//! `baud_auth::pairing`; the message is `baud_proto::pairing`; what the
//! server does with it is in `baud-server`.
//!
//! A pairing connection is QUIC on the server's usual port, with the same
//! TLS rules as any other (TLS 1.3, raw public keys, Ed25519 or P-256) but
//! its own ALPN protocol, [`PAIR_ALPN`]. The device presents the key it
//! wants trusted as its TLS client key, so the handshake proves that it
//! holds it.
//!
//! # The server
//!
//! While no pairing is open the server's config doesn't offer
//! [`PAIR_ALPN`], so a pairing connection fails in the handshake
//! (`no_application_protocol`) before the server looks at its key. While
//! one is open, each connection is accepted with a config of its own from
//! [`server_config`]. Its certificate resolver sees the ClientHello, and
//! only if that offers [`PAIR_ALPN`] and nothing else does the connection's
//! verifier let an untrusted key through. rustls then can't negotiate
//! `baud/1` on it, and the server serves nothing but `pairing.enroll` on
//! it. Any other connection meets the normal verifier.
//!
//! # The client
//!
//! [`pair`] tries every address at once and pairs over the first that
//! completes a handshake. It keeps no session ticket, sends no early data,
//! and gives back the server's key only after the server has proved the
//! code.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use baud_auth::authorized_devices::Label;
use baud_auth::pairing::{Address, Binding, Code, Confirmation, Link, Proof, Side};
use baud_auth::{Fingerprint, PublicKey, Scope};
use baud_proto::pairing::{Enroll, EnrollParams, EnrollResult, MAX_LINE};
use baud_proto::{ErrorCode, Message, Request};
use quinn::{ConnectionError, TransportErrorCode};
use rustls::client::Resumption;
use rustls::server::{ClientHello, ResolvesServerCert, StoresServerSessions};
use rustls::sign::CertifiedKey;
use tokio::task::JoinSet;

use crate::verify::{PairingDeviceVerifier, PairingServerVerifier};
use crate::{
    ALPN, DeviceLookup, KeySigner, SERVER_NAME, certified_key, client_config_with, close, peer_key,
    quic_client_crypto, server_config_with,
};

/// The ALPN protocol of a pairing connection.
pub const PAIR_ALPN: &[u8] = b"baud-pair/1";

/// The exporter labels: what binds the proofs to the connection, and the
/// digits both sides show.
const CHANNEL_LABEL: &[u8] = b"EXPORTER-baud-pairing";
const CONFIRMATION_LABEL: &[u8] = b"EXPORTER-baud-pairing-confirmation";

/// TLS's `no_application_protocol` alert: what a server that isn't pairing
/// answers a pairing connection with.
const NO_APPLICATION_PROTOCOL: u8 = 120;

/// How long the client waits for a handshake, name lookup included.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long it waits for the answer to its request.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long it waits for its last packets to go out.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);

/// What a pairing connection's proofs are bound to: the connection, and the
/// host's and the device's keys. Both ends get the same one, and only they
/// do. The handshake must have completed.
pub fn binding(
    connection: &quinn::Connection,
    host: Fingerprint,
    device: Fingerprint,
) -> Result<Binding, ExportError> {
    let mut channel = [0u8; 32];
    connection
        .export_keying_material(&mut channel, CHANNEL_LABEL, b"")
        .map_err(|_| ExportError)?;
    Ok(Binding {
        channel,
        host,
        device,
    })
}

/// The digits both ends show after pairing on `connection`.
pub fn confirmation(
    connection: &quinn::Connection,
    binding: &Binding,
) -> Result<Confirmation, ExportError> {
    let mut context = [0u8; 64];
    context[..32].copy_from_slice(binding.host.as_bytes());
    context[32..].copy_from_slice(binding.device.as_bytes());
    let mut bytes = [0u8; 8];
    connection
        .export_keying_material(&mut bytes, CONFIRMATION_LABEL, &context)
        .map_err(|_| ExportError)?;
    Ok(Confirmation::from_exported(bytes))
}

/// TLS exported no keying material.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportError;

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the connection exported no keying material")
    }
}

impl std::error::Error for ExportError {}

// ---- The server ----

/// The TLS config for **one** connection accepted while the server is
/// pairing: [`crate::server_config`]'s, but it also takes a pairing
/// connection, from any key (see the module's docs). Never use it for a
/// second connection: what the first one's ClientHello offered decides what
/// its verifier lets through.
///
/// `sessions` is the normal config's session cache, so that devices
/// connecting meanwhile still resume. A pairing connection neither puts a
/// session in it nor resumes one.
pub fn server_config(
    host: Arc<dyn KeySigner>,
    devices: Arc<dyn DeviceLookup>,
    sessions: Arc<dyn StoresServerSessions>,
) -> Result<rustls::ServerConfig, rustls::Error> {
    let pairing = Arc::new(AtomicBool::new(false));
    let mut config = server_config_with(
        Arc::new(PairingDeviceVerifier::new(devices, Arc::clone(&pairing))),
        Arc::new(NotingResolver {
            host: certified_key(host),
            pairing: Arc::clone(&pairing),
        }),
    )?;
    config.alpn_protocols = vec![ALPN.to_vec(), PAIR_ALPN.to_vec()];
    config.session_storage = Arc::new(NormalSessions { sessions, pairing });
    Ok(config)
}

/// The normal session cache, closed to a pairing connection: a session of
/// a key nobody trusts must not be there to resume, nor push out those of
/// trusted devices.
#[derive(Debug)]
struct NormalSessions {
    sessions: Arc<dyn StoresServerSessions>,
    /// Set by [`NotingResolver`], which rustls asks for the host key before
    /// it looks at any ticket.
    pairing: Arc<AtomicBool>,
}

impl NormalSessions {
    fn open(&self) -> bool {
        !self.pairing.load(Ordering::SeqCst)
    }
}

impl StoresServerSessions for NormalSessions {
    /// False makes rustls issue no ticket.
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> bool {
        self.open() && self.sessions.put(key, value)
    }

    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.open().then(|| self.sessions.get(key)).flatten()
    }

    fn take(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.open().then(|| self.sessions.take(key)).flatten()
    }

    fn can_cache(&self) -> bool {
        self.open() && self.sessions.can_cache()
    }
}

/// Presents the host key, and notes for the verifier whether the client
/// offers [`PAIR_ALPN`] and nothing else.
#[derive(Debug)]
struct NotingResolver {
    host: Arc<CertifiedKey>,
    pairing: Arc<AtomicBool>,
}

impl ResolvesServerCert for NotingResolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let only_pairing = hello.alpn().is_some_and(|offered| {
            let mut offered = offered.peekable();
            offered.peek().is_some() && offered.all(|p| p == PAIR_ALPN)
        });
        // Stored whatever it is, not only set: after a HelloRetryRequest
        // this runs again, for the ClientHello that counts.
        self.pairing.store(only_pairing, Ordering::SeqCst);
        Some(Arc::clone(&self.host))
    }

    fn only_raw_public_keys(&self) -> bool {
        true
    }
}

// ---- The client ----

/// What a person got from the server they want to pair with.
#[derive(Clone, Debug)]
pub struct Invitation {
    /// Where to look for it.
    pub addresses: Vec<Address>,
    /// Its host key, if the link said. Without it (the code was typed as
    /// words) the server's proof alone tells it apart.
    pub host: Option<Fingerprint>,
    pub code: Code,
}

impl From<Link> for Invitation {
    fn from(link: Link) -> Self {
        Self {
            addresses: link.addresses,
            host: Some(link.host),
            code: link.code,
        }
    }
}

/// A server that trusts this device now, and proved that it is the one the
/// code came from.
#[derive(Clone, Debug)]
pub struct Paired {
    /// The host key to pin.
    pub host: PublicKey,
    /// The address that worked.
    pub address: Address,
    /// The label the server gave the device.
    pub label: Label,
    /// The scope it gave it.
    pub scope: Scope,
    /// What the server calls itself, without control characters. A hint.
    pub server: String,
    /// The digits to show; the server shows the same ones.
    pub confirmation: Confirmation,
}

/// Why [`pair`] failed.
#[derive(Debug)]
pub enum PairError {
    /// The TLS config or the UDP socket couldn't be made.
    Setup(String),
    /// No address led to the server. Why, for each.
    Connect(Vec<(Address, ConnectFailure)>),
    /// The server says the code is wrong.
    WrongCode,
    /// The pairing ended before the server got the request.
    Closed,
    /// The server refused for another reason.
    Refused(String),
    /// The server didn't prove that it knows the code. Its key is not to
    /// be trusted.
    Impostor,
    /// The connection was lost once the request was out, so the server may
    /// have trusted the device without it knowing.
    Lost(String),
}

/// Why an address didn't lead to the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectFailure {
    /// There is a Baud server, but no pairing is open.
    NotPairing,
    /// The server there has another host key than the link says.
    OtherHost,
    /// Nothing answered in time.
    Timeout,
    /// Anything else, a failed name lookup included.
    Other(String),
}

impl fmt::Display for ConnectFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPairing => {
                f.write_str("the server there isn't pairing (run `baud pair` on it first)")
            }
            Self::OtherHost => f.write_str("the server there isn't the one in the link"),
            Self::Timeout => f.write_str("no answer"),
            Self::Other(e) => f.write_str(e),
        }
    }
}

impl fmt::Display for PairError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Setup(e) => f.write_str(e),
            Self::Connect(tried) => {
                f.write_str("cannot reach the server")?;
                for (i, (address, why)) in tried.iter().enumerate() {
                    f.write_str(if i == 0 { ": " } else { "; " })?;
                    write!(f, "{address}: {why}")?;
                }
                Ok(())
            }
            Self::WrongCode => f.write_str("the server says the pairing code is wrong"),
            Self::Closed => f.write_str(
                "the server is no longer pairing: the code was used already, or it expired",
            ),
            Self::Refused(e) => write!(f, "the server refused to pair: {e}"),
            Self::Impostor => f.write_str(
                "the server didn't prove that it knows the pairing code: \
                 it isn't the one the code came from",
            ),
            Self::Lost(e) => write!(
                f,
                "the connection was lost before the server answered ({e}); \
                 it may trust this device already (check `baud devices list` on it)"
            ),
        }
    }
}

impl std::error::Error for PairError {}

/// The TLS config of a pairing connection: `device`'s key, no session
/// tickets and no early data.
fn client_config(
    device: Arc<dyn KeySigner>,
    host: Option<Fingerprint>,
) -> Result<quinn::ClientConfig, String> {
    let mut tls = client_config_with(device, Arc::new(PairingServerVerifier::new(host)))
        .map_err(|e| e.to_string())?;
    tls.alpn_protocols = vec![PAIR_ALPN.to_vec()];
    tls.resumption = Resumption::disabled();
    Ok(quinn::ClientConfig::new(Arc::new(quic_client_crypto(tls)?)))
}

/// Pairs `device` with the server `invitation` came from, asking to be
/// called `label`. Returns only once the server trusts the device and has
/// proved that it knows the code. Must be called within a Tokio runtime.
pub async fn pair(
    device: Arc<dyn KeySigner>,
    invitation: &Invitation,
    label: &str,
) -> Result<Paired, PairError> {
    let config = client_config(Arc::clone(&device), invitation.host).map_err(PairError::Setup)?;
    let endpoints = Endpoints::bind()?;
    let paired = async {
        let (connection, address) = connect(&endpoints, &config, &invitation.addresses).await?;
        let paired = enroll(
            &connection,
            address,
            device.public_key().fingerprint(),
            &invitation.code,
            label,
        )
        .await;
        connection.close(close::NORMAL.into(), b"");
        paired
    }
    .await;
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, endpoints.idle()).await;
    paired
}

/// A client endpoint per IP version; a machine may lack either.
struct Endpoints {
    v4: Result<quinn::Endpoint, String>,
    v6: Result<quinn::Endpoint, String>,
}

impl Endpoints {
    fn bind() -> Result<Self, PairError> {
        let bind = |local: SocketAddr| quinn::Endpoint::client(local).map_err(|e| e.to_string());
        let v4 = bind((Ipv4Addr::UNSPECIFIED, 0).into());
        let v6 = bind((Ipv6Addr::UNSPECIFIED, 0).into());
        if let (Err(e), Err(_)) = (&v4, &v6) {
            return Err(PairError::Setup(format!("cannot open a UDP socket: {e}")));
        }
        Ok(Self { v4, v6 })
    }

    fn for_address(&self, addr: &SocketAddr) -> Result<quinn::Endpoint, String> {
        match addr {
            SocketAddr::V4(_) => self.v4.clone(),
            SocketAddr::V6(_) => self.v6.clone(),
        }
    }

    async fn idle(&self) {
        for endpoint in [&self.v4, &self.v6].into_iter().flatten() {
            endpoint.wait_idle().await;
        }
    }
}

/// Connects to every address at once. The first to complete a handshake
/// wins, and the others are dropped before anything is sent on them. With
/// the host key's fingerprint only the right server can win.
async fn connect(
    endpoints: &Endpoints,
    config: &quinn::ClientConfig,
    addresses: &[Address],
) -> Result<(quinn::Connection, Address), PairError> {
    let mut attempts = JoinSet::new();
    for (i, address) in addresses.iter().enumerate() {
        let (address, config) = (address.clone(), config.clone());
        let endpoints = [endpoints.v4.clone(), endpoints.v6.clone()];
        attempts.spawn(async move {
            let [v4, v6] = endpoints;
            let reached = tokio::time::timeout(
                CONNECT_TIMEOUT,
                connect_one(&Endpoints { v4, v6 }, &config, &address),
            )
            .await
            .unwrap_or(Err(ConnectFailure::Timeout));
            (i, address, reached)
        });
    }
    let mut failed = Vec::new();
    while let Some(done) = attempts.join_next().await {
        match done {
            Ok((_, address, Ok(connection))) => return Ok((connection, address)),
            Ok((i, address, Err(why))) => failed.push((i, address, why)),
            Err(e) => return Err(PairError::Setup(e.to_string())),
        }
    }
    failed.sort_by_key(|(i, ..)| *i);
    Err(PairError::Connect(
        failed.into_iter().map(|(_, a, why)| (a, why)).collect(),
    ))
}

/// Connects to one address: to every IP address its name has, at once.
async fn connect_one(
    endpoints: &Endpoints,
    config: &quinn::ClientConfig,
    address: &Address,
) -> Result<quinn::Connection, ConnectFailure> {
    let found: Vec<SocketAddr> = tokio::net::lookup_host((address.host(), address.port()))
        .await
        .map_err(|e| ConnectFailure::Other(format!("cannot look it up: {e}")))?
        .collect();
    let mut failure = ConnectFailure::Other("the name has no address".into());
    let mut attempts = JoinSet::new();
    for addr in found {
        let connecting = endpoints.for_address(&addr).and_then(|endpoint| {
            endpoint
                .connect_with(config.clone(), addr, SERVER_NAME)
                .map_err(|e| e.to_string())
        });
        match connecting {
            Ok(c) => drop(attempts.spawn(c)),
            Err(e) => failure = ConnectFailure::Other(e),
        }
    }
    while let Some(done) = attempts.join_next().await {
        match done {
            Ok(Ok(connection)) => return Ok(connection),
            Ok(Err(e)) => failure = classify(&e),
            Err(e) => failure = ConnectFailure::Other(e.to_string()),
        }
    }
    Err(failure)
}

fn classify(e: &ConnectionError) -> ConnectFailure {
    match e {
        ConnectionError::ConnectionClosed(close)
            if close.error_code == TransportErrorCode::crypto(NO_APPLICATION_PROTOCOL) =>
        {
            ConnectFailure::NotPairing
        }
        // The verifier refuses only a key that isn't the link's, or no
        // Baud key at all.
        ConnectionError::TransportError(e) if is_crypto(e.code) => ConnectFailure::OtherHost,
        ConnectionError::TimedOut => ConnectFailure::Timeout,
        e => ConnectFailure::Other(plain(&e.to_string())),
    }
}

/// Text the other end had a hand in, fit to show: it may be anyone, and
/// what it says may end up on a terminal.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(300).collect()
}

fn is_crypto(code: TransportErrorCode) -> bool {
    (0x100..0x200).contains(&u64::from(code))
}

/// Sends the request and checks the answer.
async fn enroll(
    connection: &quinn::Connection,
    address: Address,
    device: Fingerprint,
    code: &Code,
    label: &str,
) -> Result<Paired, PairError> {
    let host = peer_key(connection)
        .ok_or_else(|| PairError::Setup("the server presented no key".into()))?;
    let binding = binding(connection, host.fingerprint(), device)
        .map_err(|e| PairError::Setup(e.to_string()))?;
    let confirmation =
        confirmation(connection, &binding).map_err(|e| PairError::Setup(e.to_string()))?;
    let request = Request::call::<Enroll>(
        1,
        &EnrollParams {
            label: label.to_owned(),
            proof: code.proof(Side::Device, &binding).to_base64(),
        },
    );
    let mut line = serde_json::to_vec(&request).expect("a request serializes");
    line.push(b'\n');

    let answer = tokio::time::timeout(ANSWER_TIMEOUT, async {
        let (mut send, mut recv) = connection.open_bi().await.map_err(|e| e.to_string())?;
        send.write_all(&line).await.map_err(|e| e.to_string())?;
        let _ = send.finish();
        recv.read_to_end(MAX_LINE + 1)
            .await
            .map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|_| Err("no answer in time".into()))
    .map_err(|e| PairError::Lost(plain(&e)))?;
    let result = parse(&answer)?;

    let proved = Proof::from_base64(&result.proof)
        .is_some_and(|proof| code.verify(Side::Server, &binding, &proof));
    if !proved {
        return Err(PairError::Impostor);
    }
    let bad = |what: &str| PairError::Lost(format!("the answer has a bad {what}"));
    Ok(Paired {
        host,
        address,
        label: Label::new(result.label).map_err(|_| bad("label"))?,
        scope: result.scope.parse().map_err(|_| bad("scope"))?,
        server: plain(&result.server),
        confirmation,
    })
}

fn parse(answer: &[u8]) -> Result<EnrollResult, PairError> {
    let bad = |e: String| PairError::Lost(format!("not an answer: {}", plain(&e)));
    let text = std::str::from_utf8(answer).map_err(|e| bad(e.to_string()))?;
    let Message::Response(response) =
        Message::parse(text.trim_end()).map_err(|(_, e)| bad(e.message))?
    else {
        return Err(bad("another kind of message".into()));
    };
    response.into_result::<Enroll>().map_err(|e| match e.code {
        ErrorCode::PermissionDenied => PairError::WrongCode,
        ErrorCode::NotFound => PairError::Closed,
        _ => PairError::Refused(plain(&e.message)),
    })
}

#[cfg(test)]
mod tests;
