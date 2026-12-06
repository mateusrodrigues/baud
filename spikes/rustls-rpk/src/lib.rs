//! Spike for issue #8: mutual TLS 1.3 with RFC 7250 raw public keys in
//! rustls, used through quinn (QUIC) and through tokio-rustls +
//! tokio-tungstenite (WebSocket over TLS).
//!
//! Everything here is throwaway prototype code. It answers questions with
//! tests; it is not the shape of `baud-auth`. See `README.md` for findings.
//!
//! The pieces:
//! - [`DeviceKey`]: an Ed25519 or P-256 key (P-384 only for negative tests).
//! - [`PinStore`]: the set of pinned peer keys, stored as SPKI DER.
//! - [`PinnedServerVerifier`] / [`PinnedClientVerifier`]: rustls verifiers
//!   that accept a peer only if its SPKI is pinned and its key type is allowed.
//! - [`client_config`] / [`server_config`]: one rustls config per side, used
//!   unchanged by both the QUIC and the WebSocket paths.
//! - [`quic`] and [`ws`]: loopback-only helpers for the two transports.

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, RwLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer,
    UnixTime,
};
use rustls::server::ParsedCertificate;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::sign::CertifiedKey;
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, PeerIncompatible,
    SignatureScheme,
};

/// ALPN for the QUIC listener, from the server security model.
pub const ALPN: &[u8] = b"baud/1";

/// Server name the client puts in its rustls `ServerName`. It is never
/// checked (the pin is the identity) and SNI is turned off, so it never
/// leaves the machine.
pub const SERVER_NAME: &str = "baud.invalid";

/// SPKI DER prefix of an Ed25519 key (RFC 8410): SEQ { SEQ { OID 1.3.101.112 }, BIT STRING (32 bytes) }.
const ED25519_SPKI_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
/// SPKI DER prefix of an uncompressed P-256 key (RFC 5480): id-ecPublicKey + prime256v1.
const P256_SPKI_PREFIX: &[u8] = &[
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04,
];

/// TLS 1.3 signature schemes a Baud peer may sign the handshake with. This
/// is advertised in `signature_algorithms`, so a peer whose key can only make
/// other signatures (P-384, RSA) fails before its key is even looked at.
pub const ALLOWED_SCHEMES: &[SignatureScheme] = &[
    SignatureScheme::ED25519,
    SignatureScheme::ECDSA_NISTP256_SHA256,
];

/// Which crypto provider to build configs with. Both are compiled in so the
/// tests can run every case against both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Ring,
    AwsLcRs,
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::Ring, Provider::AwsLcRs];

    pub fn get(self) -> Arc<CryptoProvider> {
        Arc::new(match self {
            // Deprecated in rustls 0.23.48: ring has no post-quantum key exchange.
            #[allow(deprecated)]
            Provider::Ring => rustls::crypto::ring::default_provider(),
            Provider::AwsLcRs => rustls::crypto::aws_lc_rs::default_provider(),
        })
    }
}

/// Device key algorithm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAlg {
    Ed25519,
    P256,
    /// Not allowed for Baud devices; used to check that it is rejected.
    P384,
}

impl KeyAlg {
    fn rcgen(self) -> &'static rcgen::SignatureAlgorithm {
        match self {
            KeyAlg::Ed25519 => &rcgen::PKCS_ED25519,
            KeyAlg::P256 => &rcgen::PKCS_ECDSA_P256_SHA256,
            KeyAlg::P384 => &rcgen::PKCS_ECDSA_P384_SHA384,
        }
    }

    /// The key type of an SPKI, if it is one Baud allows.
    pub fn allowed_from_spki(spki: &[u8]) -> Option<KeyAlg> {
        if spki.len() == ED25519_SPKI_PREFIX.len() + 32 && spki.starts_with(ED25519_SPKI_PREFIX) {
            Some(KeyAlg::Ed25519)
        } else if spki.len() == P256_SPKI_PREFIX.len() + 64 && spki.starts_with(P256_SPKI_PREFIX) {
            Some(KeyAlg::P256)
        } else {
            None
        }
    }
}

/// How a side presents its key in the handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// RFC 7250 raw public key: the Certificate message carries the bare SPKI.
    RawPublicKey,
    /// Fallback: a self-signed X.509 certificate wrapping the same key; the
    /// peer pins the certificate's SPKI and ignores everything else in it.
    SelfSignedCert,
}

/// A device (or server host) key. Software keys only; see
/// `tests/external_signer.rs` for a key that never leaves a "keystore".
pub struct DeviceKey {
    pub alg: KeyAlg,
    pkcs8: Vec<u8>,
    spki: Vec<u8>,
}

impl fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceKey")
            .field("alg", &self.alg)
            .finish_non_exhaustive()
    }
}

impl DeviceKey {
    pub fn generate(alg: KeyAlg) -> Self {
        use rcgen::PublicKeyData;
        let kp = rcgen::KeyPair::generate_for(alg.rcgen()).expect("key generation");
        Self {
            alg,
            pkcs8: kp.serialize_der(),
            spki: kp.subject_public_key_info(),
        }
    }

    /// SubjectPublicKeyInfo DER: what is pinned and what RFC 7250 sends.
    pub fn spki(&self) -> &[u8] {
        &self.spki
    }

    fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.pkcs8.clone()))
    }

    /// The key as an RFC 7250 raw public key: a `CertifiedKey` whose single
    /// "certificate" is the SPKI DER.
    pub fn raw_public_key(&self, provider: &CryptoProvider) -> Result<Arc<CertifiedKey>, Error> {
        let signer = provider.key_provider.load_private_key(self.private_key())?;
        Ok(Arc::new(CertifiedKey::new(
            vec![CertificateDer::from(self.spki.clone())],
            signer,
        )))
    }

    /// The fallback: a self-signed certificate wrapping this key. Subject,
    /// validity and extensions are ignored by the verifiers below.
    pub fn self_signed_cert(&self) -> CertificateDer<'static> {
        let kp = rcgen::KeyPair::from_pkcs8_der_and_sign_algo(
            &PrivatePkcs8KeyDer::from(self.pkcs8.as_slice()),
            self.alg.rcgen(),
        )
        .expect("parse own key");
        let params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
        params.self_signed(&kp).expect("self-sign").into()
    }
}

/// Why a verifier refused a peer. Carried inside rustls'
/// `CertificateError::Other`, so it shows in the handshake error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    /// The key is well-formed and allowed, but not in the pin list.
    NotPinned,
    /// The key is not Ed25519 or P-256.
    KeyType,
    /// More than one certificate was presented.
    Chain,
}

impl fmt::Display for Reject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Reject::NotPinned => "baud: peer key is not pinned",
            Reject::KeyType => "baud: peer key type is not Ed25519 or P-256",
            Reject::Chain => "baud: peer sent a certificate chain",
        })
    }
}

impl std::error::Error for Reject {}

impl Reject {
    fn into_error(self) -> Error {
        Error::InvalidCertificate(CertificateError::Other(rustls::OtherError(Arc::new(self))))
    }
}

/// Pinned peer keys (SPKI DER). Shared and mutable so a test can revoke a
/// device while the server runs, as `baud devices` would.
#[derive(Debug, Default)]
pub struct PinStore {
    pins: RwLock<HashSet<Vec<u8>>>,
}

impl PinStore {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Pin a key. Refuses key types Baud doesn't allow, so a wrong key type
    /// can't be enrolled in the first place.
    pub fn pin(&self, spki: &[u8]) -> Result<KeyAlg, Error> {
        let alg = KeyAlg::allowed_from_spki(spki).ok_or(Reject::KeyType.into_error())?;
        self.pins.write().unwrap().insert(spki.to_vec());
        Ok(alg)
    }

    /// Pin without the key-type check, so tests can prove the verifier's own
    /// check (defence in depth) rejects a key that slipped into the store.
    #[doc(hidden)]
    pub fn pin_unchecked(&self, spki: &[u8]) {
        self.pins.write().unwrap().insert(spki.to_vec());
    }

    pub fn unpin(&self, spki: &[u8]) {
        self.pins.write().unwrap().remove(spki);
    }

    pub fn is_pinned(&self, spki: &[u8]) -> bool {
        self.pins.read().unwrap().contains(spki)
    }
}

/// Shared check for both verifier directions. Returns the peer's SPKI.
#[derive(Debug)]
struct PinCheck {
    pins: Arc<PinStore>,
    mode: Mode,
    algs: WebPkiSupportedAlgorithms,
}

impl PinCheck {
    fn new(pins: Arc<PinStore>, mode: Mode, provider: &CryptoProvider) -> Self {
        Self {
            pins,
            mode,
            algs: provider.signature_verification_algorithms,
        }
    }

    /// Extract the SPKI the peer presented, in either mode.
    fn spki_of(&self, end_entity: &CertificateDer<'_>) -> Result<Vec<u8>, Error> {
        match self.mode {
            Mode::RawPublicKey => Ok(end_entity.to_vec()),
            Mode::SelfSignedCert => {
                let parsed = ParsedCertificate::try_from(end_entity)?;
                Ok(parsed.subject_public_key_info().to_vec())
            }
        }
    }

    fn check(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
    ) -> Result<(), Error> {
        if !intermediates.is_empty() {
            // A Baud peer presents exactly one key.
            return Err(Reject::Chain.into_error());
        }
        let spki = self.spki_of(end_entity)?;
        if KeyAlg::allowed_from_spki(&spki).is_none() {
            return Err(Reject::KeyType.into_error());
        }
        if !self.pins.is_pinned(&spki) {
            return Err(Reject::NotPinned.into_error());
        }
        Ok(())
    }

    fn verify_tls13(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        if !ALLOWED_SCHEMES.contains(&dss.scheme) {
            return Err(Error::PeerMisbehaved(
                rustls::PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme,
            ));
        }
        match self.mode {
            Mode::RawPublicKey => rustls::crypto::verify_tls13_signature_with_raw_key(
                message,
                &SubjectPublicKeyInfoDer::from(cert.as_ref()),
                dss,
                &self.algs,
            ),
            Mode::SelfSignedCert => {
                rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
            }
        }
    }
}

/// Client side: verifies the server's key against the pins.
#[derive(Debug)]
pub struct PinnedServerVerifier(PinCheck);

impl PinnedServerVerifier {
    pub fn new(pins: Arc<PinStore>, mode: Mode, provider: &CryptoProvider) -> Self {
        Self(PinCheck::new(pins, mode, provider))
    }
}

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.0.check(end_entity, intermediates)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::PeerIncompatible(
            PeerIncompatible::Tls13RequiredForQuic,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ALLOWED_SCHEMES.to_vec()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.0.mode == Mode::RawPublicKey
    }
}

/// Server side: verifies the client's device key against the pins. Client
/// auth is mandatory.
#[derive(Debug)]
pub struct PinnedClientVerifier(PinCheck);

impl PinnedClientVerifier {
    pub fn new(pins: Arc<PinStore>, mode: Mode, provider: &CryptoProvider) -> Self {
        Self(PinCheck::new(pins, mode, provider))
    }
}

impl ClientCertVerifier for PinnedClientVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.0.check(end_entity, intermediates)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::PeerIncompatible(
            PeerIncompatible::Tls13RequiredForQuic,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ALLOWED_SCHEMES.to_vec()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.0.mode == Mode::RawPublicKey
    }
}

/// One side's TLS settings.
#[derive(Clone, Debug)]
pub struct Side {
    pub provider: Provider,
    pub mode: Mode,
    pub alpn: Vec<Vec<u8>>,
}

impl Side {
    pub fn new(provider: Provider, mode: Mode) -> Self {
        Self {
            provider,
            mode,
            alpn: vec![ALPN.to_vec()],
        }
    }
}

/// The client's rustls config: TLS 1.3 only, pinned server key, the device
/// key as client auth, no SNI, early data on (quinn needs it for 0-RTT).
///
/// The config owns the TLS session cache. Resumption skips
/// `verify_server_cert`, so a cached ticket would still resume (and send
/// 0-RTT) to a server whose key has since been unpinned. Build a new config
/// whenever `server_pins` changes for that server.
pub fn client_config(
    side: &Side,
    key: &DeviceKey,
    server_pins: Arc<PinStore>,
) -> Result<rustls::ClientConfig, Error> {
    match side.mode {
        Mode::RawPublicKey => {
            let ck = key.raw_public_key(&side.provider.get())?;
            client_config_rpk(side, ck, server_pins)
        }
        Mode::SelfSignedCert => {
            let mut cfg = client_builder(side, server_pins)?
                .with_client_auth_cert(vec![key.self_signed_cert()], key.private_key())?;
            finish_client(side, &mut cfg);
            Ok(cfg)
        }
    }
}

/// RPK client config from any `CertifiedKey`, including one whose signing
/// key lives in a hardware keystore (see `tests/external_signer.rs`).
pub fn client_config_rpk(
    side: &Side,
    key: Arc<CertifiedKey>,
    server_pins: Arc<PinStore>,
) -> Result<rustls::ClientConfig, Error> {
    assert_eq!(side.mode, Mode::RawPublicKey);
    let mut cfg = client_builder(side, server_pins)?.with_client_cert_resolver(Arc::new(
        rustls::client::AlwaysResolvesClientRawPublicKeys::new(key),
    ));
    finish_client(side, &mut cfg);
    Ok(cfg)
}

fn client_builder(
    side: &Side,
    server_pins: Arc<PinStore>,
) -> Result<rustls::ConfigBuilder<rustls::ClientConfig, rustls::client::WantsClientCert>, Error> {
    let provider = side.provider.get();
    let verifier = Arc::new(PinnedServerVerifier::new(server_pins, side.mode, &provider));
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier))
}

fn finish_client(side: &Side, cfg: &mut rustls::ClientConfig) {
    cfg.alpn_protocols = side.alpn.clone();
    cfg.enable_sni = false;
    cfg.enable_early_data = true;
}

/// The server's rustls config: TLS 1.3 only, mandatory pinned client key.
/// `max_early_data_size` stays 0 (no TLS early data on the TCP path);
/// [`quic::server_endpoint`] turns it on for QUIC.
pub fn server_config(
    side: &Side,
    key: &DeviceKey,
    client_pins: Arc<PinStore>,
) -> Result<rustls::ServerConfig, Error> {
    let provider = side.provider.get();
    let verifier = Arc::new(PinnedClientVerifier::new(client_pins, side.mode, &provider));
    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier);
    let mut cfg = match side.mode {
        Mode::RawPublicKey => builder.with_cert_resolver(Arc::new(
            rustls::server::AlwaysResolvesServerRawPublicKeys::new(key.raw_public_key(&provider)?),
        )),
        Mode::SelfSignedCert => {
            builder.with_single_cert(vec![key.self_signed_cert()], key.private_key())?
        }
    };
    cfg.alpn_protocols = side.alpn.clone();
    Ok(cfg)
}

/// The SPKI a peer authenticated with, from the chain rustls exposes after
/// the handshake (`peer_certificates()` / quinn's `peer_identity()`). The
/// server maps this to a device and its scope.
pub fn peer_spki(mode: Mode, chain: &[CertificateDer<'_>]) -> Option<Vec<u8>> {
    let ee = chain.first()?;
    match mode {
        Mode::RawPublicKey => Some(ee.to_vec()),
        Mode::SelfSignedCert => ParsedCertificate::try_from(ee)
            .ok()
            .map(|p| p.subject_public_key_info().to_vec()),
    }
}

/// QUIC (quinn) helpers. Every listener binds 127.0.0.1 only and always
/// carries the pinned client verifier.
pub mod quic {
    use super::*;
    use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
    use std::net::SocketAddr;

    /// QUIC server on 127.0.0.1 with the given (pinned, client-auth) config.
    ///
    /// `zero_rtt`: quinn's `QuicServerConfig::try_from` keeps the rustls
    /// `max_early_data_size` as given (0 by default), so a custom rustls
    /// config never issues 0-RTT-capable tickets unless it is set to
    /// `u32::MAX` here. QUIC allows no other value.
    pub fn server_endpoint(
        mut cfg: rustls::ServerConfig,
        zero_rtt: bool,
    ) -> anyhow::Result<quinn::Endpoint> {
        cfg.max_early_data_size = if zero_rtt { u32::MAX } else { 0 };
        let crypto = QuicServerConfig::try_from(cfg)?;
        let sc = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        Ok(quinn::Endpoint::server(sc, "127.0.0.1:0".parse()?)?)
    }

    pub fn client_endpoint(cfg: rustls::ClientConfig) -> anyhow::Result<quinn::Endpoint> {
        let crypto = QuicClientConfig::try_from(cfg)?;
        let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
        ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        Ok(ep)
    }

    pub fn connect(ep: &quinn::Endpoint, addr: SocketAddr) -> anyhow::Result<quinn::Connecting> {
        Ok(ep.connect(addr, SERVER_NAME)?)
    }

    /// The peer's SPKI as quinn reports it.
    pub fn peer_spki(mode: Mode, conn: &quinn::Connection) -> Option<Vec<u8>> {
        let any = conn.peer_identity()?;
        let chain = any.downcast::<Vec<CertificateDer<'static>>>().ok()?;
        super::peer_spki(mode, &chain)
    }
}

/// WebSocket over TLS (tokio-rustls + tokio-tungstenite), using the very
/// same rustls configs. Loopback only.
pub mod ws {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    pub type ServerWs =
        tokio_tungstenite::WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>;
    pub type ClientWs =
        tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;

    pub async fn listener() -> anyhow::Result<TcpListener> {
        Ok(TcpListener::bind("127.0.0.1:0").await?)
    }

    /// Accept one TCP connection, run the TLS handshake (pins checked here,
    /// before any HTTP is parsed), then the WebSocket upgrade.
    pub async fn accept(
        listener: &TcpListener,
        cfg: Arc<rustls::ServerConfig>,
    ) -> anyhow::Result<ServerWs> {
        let (tcp, _) = listener.accept().await?;
        let tls = TlsAcceptor::from(cfg).accept(tcp).await?;
        Ok(tokio_tungstenite::accept_async(tls).await?)
    }

    pub async fn connect(
        addr: std::net::SocketAddr,
        cfg: Arc<rustls::ClientConfig>,
    ) -> anyhow::Result<ClientWs> {
        let tcp = TcpStream::connect(addr).await?;
        let name = ServerName::try_from(SERVER_NAME)?.to_owned();
        let tls = TlsConnector::from(cfg).connect(name, tcp).await?;
        let (ws, _resp) = tokio_tungstenite::client_async("wss://baud.invalid/", tls).await?;
        Ok(ws)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spki_classification() {
        assert_eq!(
            KeyAlg::allowed_from_spki(DeviceKey::generate(KeyAlg::Ed25519).spki()),
            Some(KeyAlg::Ed25519)
        );
        assert_eq!(
            KeyAlg::allowed_from_spki(DeviceKey::generate(KeyAlg::P256).spki()),
            Some(KeyAlg::P256)
        );
        assert_eq!(
            KeyAlg::allowed_from_spki(DeviceKey::generate(KeyAlg::P384).spki()),
            None
        );
    }

    #[test]
    fn pin_store_refuses_disallowed_key_types() {
        let pins = PinStore::new();
        assert!(pins.pin(DeviceKey::generate(KeyAlg::P384).spki()).is_err());
        assert!(
            pins.pin(DeviceKey::generate(KeyAlg::Ed25519).spki())
                .is_ok()
        );
    }
}
