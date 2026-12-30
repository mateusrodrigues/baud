//! Baud's network transport: mutual TLS 1.3 with pinned raw public keys
//! (RFC 7250), over QUIC.
//!
//! The server security model's Transport section is the source: both sides
//! present an Ed25519 or P-256 key as a raw public key, never a
//! certificate, and each checks it against its own pin list instead of a
//! CA. The server trusts the device keys in its authorized_devices file;
//! a client trusts the server host keys it pinned when it paired. The
//! rules, from the rustls spike (issue #8, PR #132; its code was removed
//! once these crates had its tests):
//!
//! - TLS 1.3 only, on the aws-lc-rs provider; no certificate fallback can
//!   be negotiated (a raw-public-key peer offers no other type).
//! - The pinning verifiers ([`verify`]) accept only Ed25519 or P-256 keys,
//!   and `signature_algorithms` names only those two.
//! - ALPN [`ALPN`] (`baud/1`), mandatory; SNI off: the server name in
//!   rustls is the placeholder [`SERVER_NAME`], never sent nor checked.
//! - QUIC 0-RTT carries a resync request and nothing else ([`resync`]).
//!   Both configs allow early data, but a client sends it only through
//!   [`client::Connector::resync`], and the server acts on nothing but a
//!   resync request until the handshake has completed successfully.
//! - Resumption skips the verifiers on both sides. The server re-checks the
//!   key restored from the ticket on every connection (see
//!   [`peer_key`]); clients rebuild their config, and so their session
//!   cache, whenever a server's pins change ([`client::Connector`]).
//!
//! - A host key changes only through a rotation the old key signed
//!   ([`rotation`]); a client never trusts a new key otherwise.
//! - A key nobody trusts yet gets through only to pair ([`pairing`]): on
//!   ALPN [`pairing::PAIR_ALPN`], and only while the server is pairing.
//!
//! The server's listener is in `baud-server` (`network`); the client side,
//! shared by every client, is [`client`]. The WebSocket fallback (#62)
//! builds on the same rustls configs.

#![forbid(unsafe_code)]

pub mod client;
pub mod pairing;
mod reach;
pub mod resync;
pub mod rotation;
pub mod sign;
pub mod verify;

use std::sync::Arc;

use baud_auth::PublicKey;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::AlwaysResolvesClientRawPublicKeys;
use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::CertificateDer;
use rustls::server::danger::ClientCertVerifier;
use rustls::server::{AlwaysResolvesServerRawPublicKeys, ResolvesServerCert};

pub use crate::sign::{KeySigner, SignError, certified_key};
pub use crate::verify::{
    ALLOWED_SCHEMES, DeviceLookup, DeviceVerifier, PinnedServerVerifier, Reject,
};

/// The ALPN protocol every Baud connection negotiates, but for pairing's
/// ([`pairing::PAIR_ALPN`]).
pub const ALPN: &[u8] = b"baud/1";

/// The default port: UDP for QUIC, TCP for the WebSocket fallback (decided
/// 2026-12-10).
pub const DEFAULT_PORT: u16 = 19200;

/// The server name clients give rustls. SNI is off and the pin is the
/// identity, so it never leaves the machine and is never checked.
pub const SERVER_NAME: &str = "baud.invalid";

/// QUIC application error codes a Baud server closes a connection with.
/// The client reads them from `quinn::ConnectionError::ApplicationClosed`.
pub mod close {
    /// The connection is done (either side).
    pub const NORMAL: u32 = 0;
    /// The device's key isn't trusted: a resumed session of a device that
    /// was revoked meanwhile, refused before any request.
    pub const UNAUTHORIZED: u32 = 1;
    /// The device was revoked, or its scope changed, while connected.
    pub const REVOKED: u32 = 2;
    /// The server is shutting down.
    pub const SHUTDOWN: u32 = 3;
}

/// The crypto provider both sides use: aws-lc-rs, with its default key
/// exchange (X25519MLKEM768 first, a post-quantum hybrid).
pub fn provider() -> CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// The server's TLS config: TLS 1.3 only, its host key as a raw public
/// key, mandatory client keys checked by `devices`, ALPN `baud/1`, early
/// data allowed on resumed connections (QUIC 0-RTT).
///
/// Resumption stays on (tickets save a full handshake) but skips
/// `devices`: whoever uses this config must re-check [`peer_key`] on every
/// connection before acting on any request, and before the handshake has
/// completed successfully act on nothing but a resync request
/// ([`resync`]).
///
/// Tickets stay in rustls's stateful session cache (no ticketer): rustls
/// accepts early data only on those, and takes each ticket out of the
/// cache when it is used, so one ticket's early data is decrypted at most
/// once per server process.
pub fn server_config(
    host: Arc<dyn KeySigner>,
    devices: Arc<dyn DeviceLookup>,
) -> Result<rustls::ServerConfig, rustls::Error> {
    server_config_with(
        Arc::new(DeviceVerifier::new(devices)),
        Arc::new(AlwaysResolvesServerRawPublicKeys::new(certified_key(host))),
    )
}

/// What every server config has in common.
fn server_config_with(
    devices: Arc<dyn ClientCertVerifier>,
    host: Arc<dyn ResolvesServerCert>,
) -> Result<rustls::ServerConfig, rustls::Error> {
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(devices)
        .with_cert_resolver(host);
    config.alpn_protocols = vec![ALPN.to_vec()];
    // QUIC allows only 0 or u32::MAX here, and quinn keeps the value as
    // given (only its own `with_single_cert` sets u32::MAX), so 0-RTT is on
    // only because of this line.
    config.max_early_data_size = u32::MAX;
    Ok(config)
}

/// A client's TLS config for one server: TLS 1.3 only, the device key as a
/// raw public key, the server trusted only if it presents one of `pins`,
/// ALPN `baud/1`, no SNI, early data allowed (only
/// [`client::Connector::resync`] sends any).
///
/// The config owns the session cache, and resumption skips the pin check:
/// build a new one whenever `pins` change. An empty pin list is refused.
pub fn client_config(
    device: Arc<dyn KeySigner>,
    pins: Vec<PublicKey>,
) -> Result<rustls::ClientConfig, rustls::Error> {
    if pins.is_empty() {
        return Err(rustls::Error::General(
            "no pinned key for the server: refusing to connect".into(),
        ));
    }
    let mut config = client_config_with(device, Arc::new(PinnedServerVerifier::new(pins)))?;
    config.alpn_protocols = vec![ALPN.to_vec()];
    // Offering early data needs a ticket from a server that allows it.
    // quinn sends none unless the connection is turned into a 0-RTT one,
    // which only `Connector::resync` does, with a resync request.
    config.enable_early_data = true;
    Ok(config)
}

/// What every client config has in common. No ALPN and no early data yet.
fn client_config_with(
    device: Arc<dyn KeySigner>,
    server: Arc<dyn ServerCertVerifier>,
) -> Result<rustls::ClientConfig, rustls::Error> {
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(server)
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(
            certified_key(device),
        )));
    config.enable_sni = false;
    Ok(config)
}

/// [`server_config`] for quinn.
pub fn quic_server_crypto(config: rustls::ServerConfig) -> Result<QuicServerConfig, String> {
    QuicServerConfig::try_from(config).map_err(|e| e.to_string())
}

/// [`client_config`] for quinn.
pub fn quic_client_crypto(config: rustls::ClientConfig) -> Result<QuicClientConfig, String> {
    QuicClientConfig::try_from(config).map_err(|e| e.to_string())
}

/// The key a QUIC peer authenticated with: verified in a full handshake,
/// or restored from the session ticket on a resumed one (which no verifier
/// saw, so the caller must check it against its trust list again).
pub fn peer_key(connection: &quinn::Connection) -> Option<PublicKey> {
    let identity = connection.peer_identity()?;
    let chain = identity.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    match chain.as_slice() {
        [key] => PublicKey::from_spki_der(key).ok(),
        _ => None,
    }
}

/// The ALPN protocol a QUIC connection negotiated.
pub fn alpn(connection: &quinn::Connection) -> Option<Vec<u8>> {
    connection
        .handshake_data()?
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .ok()?
        .protocol
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_auth::{KeyAlgorithm, SigningKey};

    fn signer(alg: KeyAlgorithm) -> Arc<dyn KeySigner> {
        Arc::new(SigningKey::generate(alg).unwrap())
    }

    #[test]
    fn client_config_needs_a_pin() {
        assert!(client_config(signer(KeyAlgorithm::Ed25519), vec![]).is_err());
    }

    #[test]
    fn configs_keep_the_rules() {
        let server_key = signer(KeyAlgorithm::Ed25519);
        let pin = server_key.public_key().clone();
        let client = client_config(signer(KeyAlgorithm::P256), vec![pin]).unwrap();
        assert_eq!(client.alpn_protocols, [ALPN.to_vec()]);
        assert!(!client.enable_sni);
        assert!(client.enable_early_data);

        #[derive(Debug)]
        struct Nobody;
        impl DeviceLookup for Nobody {
            fn is_authorized(&self, _: &PublicKey) -> bool {
                false
            }
        }
        let server = server_config(server_key, Arc::new(Nobody)).unwrap();
        assert_eq!(server.alpn_protocols, [ALPN.to_vec()]);
        assert_eq!(server.max_early_data_size, u32::MAX);
        // Early data needs the stateful cache, whose tickets are single use.
        assert!(!server.ticketer.enabled());
        quic_server_crypto(server).unwrap();
        quic_client_crypto(client).unwrap();
    }
}
