//! The pinning verifiers: each side accepts the other only if it presents
//! exactly one raw public key, Ed25519 or P-256, that it trusts.
//!
//! There are no certificate authorities. The client trusts the server keys
//! it pinned (from pairing); the server trusts the device keys in its
//! authorized_devices file, which it reaches through [`DeviceLookup`]. Both
//! verifiers advertise only Ed25519 and ECDSA P-256 with SHA-256 in
//! `signature_algorithms`, so a peer whose key can sign nothing else (P-384,
//! RSA) fails before its key is looked at.
//!
//! **Resumption skips these verifiers.** A resumed TLS 1.3 handshake doesn't
//! present the peer's key again: on the server, a device revoked while it
//! held a session ticket gets through TLS, so the server must re-check the
//! key the ticket restores on every connection before handling anything;
//! on the client, a cached ticket resumes to a server whose pin was
//! dropped, so the client builds a new config, with a fresh session cache,
//! whenever a server's pins change ([`crate::client::Connector`] does).

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use baud_auth::{Fingerprint, PublicKey};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, PeerIncompatible,
    SignatureScheme,
};

use crate::sign::scheme_for;

/// The TLS 1.3 signature schemes a Baud peer may sign the handshake with,
/// advertised in `signature_algorithms`.
pub const ALLOWED_SCHEMES: &[SignatureScheme] = &[
    SignatureScheme::ED25519,
    SignatureScheme::ECDSA_NISTP256_SHA256,
];

/// Why a verifier refused a peer's key. The handshake error carries it,
/// fingerprint included, so whoever logs the failed handshake logs which
/// key it was. Fingerprints are public; nothing here is secret.
#[derive(Clone, PartialEq, Eq)]
pub enum Reject {
    /// A key of an allowed type that the server doesn't authorize (on the
    /// server) or that isn't pinned for this server (on the client).
    NotTrusted(Fingerprint),
    /// The peer presented something that isn't an Ed25519 or P-256 key in
    /// the exact encoding Baud uses. Its length, for the log.
    KeyType { len: usize },
    /// More than one certificate was presented: a Baud peer sends one key.
    Chain,
    /// The handshake signature didn't verify, or used a scheme that doesn't
    /// match the key.
    BadSignature(Fingerprint),
}

impl Reject {
    /// The fingerprint of the key the peer presented, if it was a key Baud
    /// can name.
    pub fn fingerprint(&self) -> Option<&Fingerprint> {
        match self {
            Self::NotTrusted(f) | Self::BadSignature(f) => Some(f),
            Self::KeyType { .. } | Self::Chain => None,
        }
    }

    fn into_error(self) -> Error {
        Error::InvalidCertificate(CertificateError::Other(rustls::OtherError(Arc::new(self))))
    }
}

impl fmt::Display for Reject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotTrusted(fp) => write!(f, "key {fp} is not trusted"),
            Self::KeyType { len } => write!(
                f,
                "the peer's key ({len} bytes) is not an Ed25519 or P-256 key"
            ),
            Self::Chain => f.write_str("the peer sent a certificate chain, not one key"),
            Self::BadSignature(fp) => write!(f, "bad handshake signature from key {fp}"),
        }
    }
}

// rustls shows `OtherError` with `Debug`, so the handshake error reads the
// same as `Display`.
impl fmt::Debug for Reject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for Reject {}

/// The key a verifier here refused, from the handshake error's text: quinn
/// keeps nothing else of a [`Reject`].
pub(crate) fn refused_key(reason: &str) -> Option<Fingerprint> {
    let at = reason.find("SHA256:")?;
    reason[at..].split([' ', ')']).next()?.parse().ok()
}

/// The server's view of its trusted devices, as its client verifier sees
/// it. Implemented by the server over its authorized_devices file.
pub trait DeviceLookup: Send + Sync + fmt::Debug {
    /// Whether `key` may connect now.
    fn is_authorized(&self, key: &PublicKey) -> bool;

    /// Called for every key the verifier refuses, before the handshake
    /// fails (for counters; the handshake error carries `reject` too).
    fn refused(&self, reject: &Reject) {
        let _ = reject;
    }
}

/// What both verifiers check.
#[derive(Debug)]
struct Check {
    algs: WebPkiSupportedAlgorithms,
}

impl Check {
    fn new() -> Self {
        Self {
            algs: crate::provider().signature_verification_algorithms,
        }
    }

    /// The one key the peer presented.
    fn key(
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
    ) -> Result<PublicKey, Reject> {
        if !intermediates.is_empty() {
            return Err(Reject::Chain);
        }
        PublicKey::from_spki_der(end_entity).map_err(|_| Reject::KeyType {
            len: end_entity.len(),
        })
    }

    fn verify_tls13(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Reject> {
        let key = Self::key(cert, &[])?;
        // The scheme must be the one this key's type signs with, not just
        // any allowed one.
        if dss.scheme != scheme_for(key.algorithm()) {
            return Err(Reject::BadSignature(key.fingerprint()));
        }
        rustls::crypto::verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(cert.as_ref()),
            dss,
            &self.algs,
        )
        .map_err(|_| Reject::BadSignature(key.fingerprint()))
    }
}

/// Implements the parts of [`ServerCertVerifier`] every client verifier
/// here shares.
macro_rules! client_side_common {
    () => {
        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Err(tls12_refused())
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.check
                .verify_tls13(message, cert, dss)
                .map_err(Reject::into_error)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            ALLOWED_SCHEMES.to_vec()
        }

        fn requires_raw_public_keys(&self) -> bool {
            true
        }
    };
}

fn tls12_refused() -> Error {
    Error::PeerIncompatible(PeerIncompatible::Tls13RequiredForQuic)
}

/// Client side: accepts a server only if it presents one of `pins`.
#[derive(Debug)]
pub struct PinnedServerVerifier {
    pins: Vec<PublicKey>,
    check: Check,
}

impl PinnedServerVerifier {
    /// A verifier that trusts exactly `pins`.
    pub fn new(pins: Vec<PublicKey>) -> Self {
        Self {
            pins,
            check: Check::new(),
        }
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
        let key = Check::key(end_entity, intermediates).map_err(Reject::into_error)?;
        if !self.pins.contains(&key) {
            return Err(Reject::NotTrusted(key.fingerprint()).into_error());
        }
        Ok(ServerCertVerified::assertion())
    }

    client_side_common!();
}

/// Client side, while pairing: accepts the server whose key has the
/// fingerprint in the pairing link, or, when the person typed the code's
/// words and so has no fingerprint, any well-formed key. Then the server's
/// own proof of the code is what tells the client it is the right one
/// ([`crate::pairing`]); until it checks out the key is trusted for
/// nothing.
#[derive(Debug)]
pub(crate) struct PairingServerVerifier {
    host: Option<Fingerprint>,
    check: Check,
}

impl PairingServerVerifier {
    pub(crate) fn new(host: Option<Fingerprint>) -> Self {
        Self {
            host,
            check: Check::new(),
        }
    }
}

impl ServerCertVerifier for PairingServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let key = Check::key(end_entity, intermediates).map_err(Reject::into_error)?;
        let found = key.fingerprint();
        if self.host.is_some_and(|host| host != found) {
            return Err(Reject::NotTrusted(found).into_error());
        }
        Ok(ServerCertVerified::assertion())
    }

    client_side_common!();
}

/// Server side: client authentication is mandatory, and a device gets in
/// only if `lookup` authorizes its key.
#[derive(Debug)]
pub struct DeviceVerifier {
    lookup: Arc<dyn DeviceLookup>,
    check: Check,
}

impl DeviceVerifier {
    pub fn new(lookup: Arc<dyn DeviceLookup>) -> Self {
        Self {
            lookup,
            check: Check::new(),
        }
    }

    fn refuse(&self, reject: Reject) -> Error {
        self.lookup.refused(&reject);
        reject.into_error()
    }
}

impl ClientCertVerifier for DeviceVerifier {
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
        let key = Check::key(end_entity, intermediates).map_err(|r| self.refuse(r))?;
        if !self.lookup.is_authorized(&key) {
            return Err(self.refuse(Reject::NotTrusted(key.fingerprint())));
        }
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.check
            .verify_tls13(message, cert, dss)
            .map_err(|r| self.refuse(r))
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ALLOWED_SCHEMES.to_vec()
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

/// Server side, on a connection accepted while the server is pairing: as
/// [`DeviceVerifier`], but it also lets in a key nobody trusts yet if the
/// connection can only be a pairing one (`pairing`, which the config's
/// certificate resolver sets from the ClientHello's ALPN: see
/// [`crate::pairing`]). The handshake still proves that the client holds
/// the key.
#[derive(Debug)]
pub(crate) struct PairingDeviceVerifier {
    trusted: DeviceVerifier,
    pairing: Arc<AtomicBool>,
}

impl PairingDeviceVerifier {
    pub(crate) fn new(lookup: Arc<dyn DeviceLookup>, pairing: Arc<AtomicBool>) -> Self {
        Self {
            trusted: DeviceVerifier::new(lookup),
            pairing,
        }
    }
}

impl ClientCertVerifier for PairingDeviceVerifier {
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
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        if !self.pairing.load(Ordering::SeqCst) {
            return self
                .trusted
                .verify_client_cert(end_entity, intermediates, now);
        }
        Check::key(end_entity, intermediates).map_err(|r| self.trusted.refuse(r))?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.trusted.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ALLOWED_SCHEMES.to_vec()
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}
