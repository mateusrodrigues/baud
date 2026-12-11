//! Signing the TLS handshake with a Baud key.
//!
//! rustls signs the handshake through its own `SigningKey` trait. This
//! module adapts any [`KeySigner`] to it: [`baud_auth::SigningKey`] (a key
//! in memory) today, and later a key that never leaves a hardware keystore
//! (Secure Enclave, StrongBox, a TPM), which can only be asked to sign.
//! The key is presented as an RFC 7250 raw public key: a `CertifiedKey`
//! whose single "certificate" is the key's SubjectPublicKeyInfo.

use std::fmt;
use std::sync::Arc;

use baud_auth::{KeyAlgorithm, PublicKey, Signature};
use rustls::pki_types::{CertificateDer, SubjectPublicKeyInfoDer};
use rustls::sign::CertifiedKey;
use rustls::{SignatureAlgorithm, SignatureScheme};

/// A key that can sign the TLS handshake: a server's host key or a
/// client's device key.
///
/// Ed25519 signs the message itself; P-256 is ECDSA with SHA-256 over the
/// message, as [`baud_auth::SigningKey::sign`] does.
pub trait KeySigner: Send + Sync + 'static {
    /// The public half, presented to the peer.
    fn public_key(&self) -> &PublicKey;
    /// Signs `message`. An error fails the handshake.
    fn sign(&self, message: &[u8]) -> Result<Signature, SignError>;
}

impl KeySigner for baud_auth::SigningKey {
    fn public_key(&self) -> &PublicKey {
        baud_auth::SigningKey::public_key(self)
    }

    fn sign(&self, message: &[u8]) -> Result<Signature, SignError> {
        Ok(baud_auth::SigningKey::sign(self, message))
    }
}

/// A [`KeySigner`] couldn't sign (a keystore refused, say).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignError(pub String);

impl fmt::Display for SignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot sign the handshake: {}", self.0)
    }
}

impl std::error::Error for SignError {}

/// The TLS 1.3 signature scheme a key of `algorithm` signs with.
pub(crate) fn scheme_for(algorithm: KeyAlgorithm) -> SignatureScheme {
    match algorithm {
        KeyAlgorithm::Ed25519 => SignatureScheme::ED25519,
        KeyAlgorithm::P256 => SignatureScheme::ECDSA_NISTP256_SHA256,
    }
}

/// `signer` as the raw public key rustls presents in the handshake.
pub fn certified_key(signer: Arc<dyn KeySigner>) -> Arc<CertifiedKey> {
    let spki = signer.public_key().to_spki_der();
    Arc::new(CertifiedKey::new(
        vec![CertificateDer::from(spki)],
        Arc::new(RustlsKey(signer)),
    ))
}

/// The rustls side of a [`KeySigner`].
struct RustlsKey(Arc<dyn KeySigner>);

impl fmt::Debug for RustlsKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The fingerprint only: never anything secret.
        write!(f, "RustlsKey({})", self.0.public_key().fingerprint())
    }
}

impl rustls::sign::SigningKey for RustlsKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn rustls::sign::Signer>> {
        let scheme = scheme_for(self.0.public_key().algorithm());
        offered.contains(&scheme).then(|| {
            Box::new(RustlsSigner {
                key: Arc::clone(&self.0),
                scheme,
            }) as Box<dyn rustls::sign::Signer>
        })
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(SubjectPublicKeyInfoDer::from(
            self.0.public_key().to_spki_der(),
        ))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        match self.0.public_key().algorithm() {
            KeyAlgorithm::Ed25519 => SignatureAlgorithm::ED25519,
            KeyAlgorithm::P256 => SignatureAlgorithm::ECDSA,
        }
    }
}

struct RustlsSigner {
    key: Arc<dyn KeySigner>,
    scheme: SignatureScheme,
}

impl fmt::Debug for RustlsSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RustlsSigner({}, {:?})",
            self.key.public_key().fingerprint(),
            self.scheme
        )
    }
}

impl rustls::sign::Signer for RustlsSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        let signature = self
            .key
            .sign(message)
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        match (self.scheme, signature) {
            (SignatureScheme::ED25519, Signature::Ed25519(s)) => Ok(s.to_vec()),
            // TLS carries ECDSA signatures in DER.
            (SignatureScheme::ECDSA_NISTP256_SHA256, Signature::P256(s)) => Ok(ecdsa_der(&s)),
            _ => Err(rustls::Error::General(
                "the key signed with the wrong algorithm".into(),
            )),
        }
    }

    fn scheme(&self) -> SignatureScheme {
        self.scheme
    }
}

/// An ECDSA signature `r || s` (32 bytes each, big-endian) as DER:
/// `SEQUENCE { INTEGER r, INTEGER s }`.
fn ecdsa_der(rs: &[u8; 64]) -> Vec<u8> {
    fn integer(out: &mut Vec<u8>, n: &[u8]) {
        let start = n.iter().position(|&b| b != 0).unwrap_or(n.len() - 1);
        let n = &n[start..];
        let pad = n[0] & 0x80 != 0;
        out.push(0x02);
        out.push((n.len() + usize::from(pad)) as u8);
        if pad {
            out.push(0);
        }
        out.extend_from_slice(n);
    }
    let mut body = Vec::with_capacity(70);
    integer(&mut body, &rs[..32]);
    integer(&mut body, &rs[32..]);
    // At most 2 * 35 = 70 bytes, so a one-byte length.
    let mut der = vec![0x30, body.len() as u8];
    der.extend_from_slice(&body);
    der
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecdsa_der_encodes_minimal_integers() {
        let mut rs = [0u8; 64];
        rs[31] = 1; // r = 1
        rs[32] = 0x80; // s has its top bit set: needs a zero pad
        let der = ecdsa_der(&rs);
        assert_eq!(&der[..5], &[0x30, 3 + 35, 0x02, 0x01, 0x01]);
        assert_eq!(&der[5..8], &[0x02, 33, 0x00]);
        assert_eq!(der.len(), 2 + 3 + 35);
    }

    #[test]
    fn ecdsa_der_of_zero_is_one_byte() {
        let der = ecdsa_der(&[0u8; 64]);
        assert_eq!(der, [0x30, 6, 0x02, 1, 0, 0x02, 1, 0]);
    }
}
