//! Device signing keys: generation, signing and verification for the two
//! algorithms Baud accepts.
//!
//! Secrets live only in memory for now. Both inner key types zero their
//! secret on drop, and every buffer this module fills with secret bytes is
//! wrapped in [`Zeroizing`]. Moves and temporary copies the compiler makes
//! can still leave bytes on the stack; that is a limit of zeroizing in
//! Rust, not something this module can close. Keystore-backed keys (Secure
//! Enclave, StrongBox, TPM) never reach this type: they sign through the
//! platform and only their [`PublicKey`] is used here.
//!
//! No secret is ever formatted: [`SigningKey`]'s `Debug` shows the
//! algorithm and the public key's fingerprint, and there is no `Display`
//! and no way to read the secret back out.

use std::fmt;

// ed25519-dalek and p256 share these traits (the `signature` crate).
use p256::ecdsa::signature::{Signer as _, Verifier as _};
use zeroize::Zeroizing;

use crate::key::{KeyAlgorithm, PublicKey};

/// A signature from a device key.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Signature {
    /// An Ed25519 signature (RFC 8032), 64 bytes `R || S`.
    Ed25519([u8; 64]),
    /// An ECDSA P-256 SHA-256 signature in fixed-size form: 32-byte
    /// big-endian `r` then `s` (IEEE P1363). TLS and hardware keystores
    /// use DER instead; converting is left to their callers.
    P256([u8; 64]),
}

impl Signature {
    /// The algorithm that made this signature.
    pub fn algorithm(&self) -> KeyAlgorithm {
        match self {
            Self::Ed25519(_) => KeyAlgorithm::Ed25519,
            Self::P256(_) => KeyAlgorithm::P256,
        }
    }

    /// The 64 signature bytes.
    pub fn as_bytes(&self) -> &[u8; 64] {
        match self {
            Self::Ed25519(b) | Self::P256(b) => b,
        }
    }

    /// The 64 bytes as canonical padded standard base64.
    pub fn to_base64(&self) -> String {
        crate::base64::encode(self.as_bytes())
    }

    /// An Ed25519 signature from the canonical padded standard base64 of
    /// its 64 bytes, as [`to_base64`](Self::to_base64) writes it.
    pub fn ed25519_from_base64(text: &str) -> Option<Self> {
        let bytes = crate::base64::decode(text.as_bytes())?;
        Some(Self::Ed25519(bytes.try_into().ok()?))
    }
}

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Signature({:?}, ", self.algorithm())?;
        for b in self.as_bytes() {
            write!(f, "{b:02x}")?;
        }
        f.write_str(")")
    }
}

/// Why a signature didn't verify. Deliberately carries no detail: a caller
/// learns only that the signature is not valid for that key and message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignatureError;

impl fmt::Display for SignatureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("signature verification failed")
    }
}

impl std::error::Error for SignatureError {}

/// Why a signing key couldn't be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigningKeyError {
    /// The operating system's random number generator failed.
    Rng,
    /// The secret bytes aren't a valid P-256 scalar (zero, or not below the
    /// group order).
    InvalidSecret,
}

impl fmt::Display for SigningKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rng => f.write_str("the system random number generator failed"),
            Self::InvalidSecret => f.write_str("the secret is not a valid P-256 scalar"),
        }
    }
}

impl std::error::Error for SigningKeyError {}

enum Inner {
    Ed25519(ed25519_dalek::SigningKey),
    P256(p256::ecdsa::SigningKey),
}

/// A device's private key, held in memory.
///
/// Not `Clone`, so a secret has one owner; it is zeroed when dropped.
pub struct SigningKey {
    inner: Inner,
    public: PublicKey,
}

impl SigningKey {
    /// A new random key from the operating system's generator.
    pub fn generate(algorithm: KeyAlgorithm) -> Result<Self, SigningKeyError> {
        // A random P-256 scalar is out of range with probability about
        // 2^-32, so this loop almost never runs twice; the bound only keeps
        // a broken generator from spinning forever.
        for _ in 0..64 {
            let mut secret = Zeroizing::new([0u8; 32]);
            getrandom::fill(&mut secret[..]).map_err(|_| SigningKeyError::Rng)?;
            match Self::from_secret_bytes(algorithm, &secret) {
                Err(SigningKeyError::InvalidSecret) => continue,
                other => return other,
            }
        }
        Err(SigningKeyError::Rng)
    }

    /// A key from its 32 secret bytes: the RFC 8032 seed for Ed25519, the
    /// big-endian scalar for P-256. The caller should zero its copy.
    pub fn from_secret_bytes(
        algorithm: KeyAlgorithm,
        secret: &[u8; 32],
    ) -> Result<Self, SigningKeyError> {
        let (inner, public) = match algorithm {
            KeyAlgorithm::Ed25519 => {
                let k = ed25519_dalek::SigningKey::from_bytes(secret);
                let public = PublicKey::Ed25519(k.verifying_key().to_bytes());
                (Inner::Ed25519(k), public)
            }
            KeyAlgorithm::P256 => {
                let k = p256::ecdsa::SigningKey::from_slice(secret)
                    .map_err(|_| SigningKeyError::InvalidSecret)?;
                let point = k.verifying_key().to_sec1_point(false);
                let q: [u8; 65] = point
                    .as_bytes()
                    .try_into()
                    .expect("an uncompressed P-256 point is 65 bytes");
                (Inner::P256(k), PublicKey::P256(q))
            }
        };
        Ok(Self { inner, public })
    }

    /// The key's algorithm.
    pub fn algorithm(&self) -> KeyAlgorithm {
        self.public.algorithm()
    }

    /// The public half.
    pub fn public_key(&self) -> &PublicKey {
        &self.public
    }

    /// Signs `message`. Both algorithms are deterministic: Ed25519 by
    /// design, P-256 with RFC 6979 nonces, so a weak generator at signing
    /// time can't leak the key.
    pub fn sign(&self, message: &[u8]) -> Signature {
        match &self.inner {
            Inner::Ed25519(k) => Signature::Ed25519(k.sign(message).to_bytes()),
            Inner::P256(k) => {
                let s: p256::ecdsa::Signature = k.sign(message);
                Signature::P256(s.to_bytes().into())
            }
        }
    }
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SigningKey({:?}, {})",
            self.algorithm(),
            self.public.fingerprint()
        )
    }
}

pub(crate) fn verify(
    key: &PublicKey,
    message: &[u8],
    signature: &Signature,
) -> Result<(), SignatureError> {
    match (key, signature) {
        (PublicKey::Ed25519(k), Signature::Ed25519(s)) => {
            let vk = ed25519_dalek::VerifyingKey::from_bytes(k).map_err(|_| SignatureError)?;
            let sig = ed25519_dalek::Signature::from_bytes(s);
            vk.verify_strict(message, &sig).map_err(|_| SignatureError)
        }
        (PublicKey::P256(q), Signature::P256(s)) => {
            let vk = p256::ecdsa::VerifyingKey::from_sec1_bytes(q).map_err(|_| SignatureError)?;
            let sig = p256::ecdsa::Signature::from_slice(s).map_err(|_| SignatureError)?;
            vk.verify(message, &sig).map_err(|_| SignatureError)
        }
        _ => Err(SignatureError),
    }
}

#[cfg(test)]
mod tests;
