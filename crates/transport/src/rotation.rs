//! Host key rotation: the old host key signs the new one, so a client that
//! pinned the old key can move its pin without pairing again.
//!
//! The server signs a *rotation statement* with its old key and sends it to
//! connected clients in a `client.host_key_rotated` notification. A client
//! checks it with [`Rotation::verify`] against the pins it holds for that
//! server, then adds the new key to them. A new key that arrives any other
//! way (an unknown key in a handshake) is never trusted.
//!
//! The statement is these bytes, which the old key signs with Ed25519:
//!
//! ```text
//! "baud host key rotation v1" 0x00
//! u16 (big-endian) length, then the old key's DER SubjectPublicKeyInfo
//! u16 (big-endian) length, then the new key's DER SubjectPublicKeyInfo
//! ```
//!
//! The context string keeps a statement from being taken for any other
//! signed message, and the lengths keep the two keys apart. Host keys are
//! Ed25519 only, old and new.

use std::fmt;

use baud_auth::{KeyAlgorithm, PublicKey, Signature, SigningKey};
use baud_proto::methods::client::HostKeyRotatedParams;

/// The statement's first bytes.
pub const CONTEXT: &[u8] = b"baud host key rotation v1\0";

/// Why a rotation wasn't accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RotationError {
    /// A key or the signature isn't in the expected form.
    Malformed(&'static str),
    /// A key isn't Ed25519.
    NotEd25519,
    /// The old key isn't one the client pinned for this server.
    NotPinned,
    /// The new key is the old one.
    Unchanged,
    /// The signature doesn't verify.
    BadSignature,
}

impl fmt::Display for RotationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(what) => write!(f, "malformed host key rotation: {what}"),
            Self::NotEd25519 => f.write_str("host keys must be Ed25519"),
            Self::NotPinned => f.write_str("the rotation is signed by a key that isn't pinned"),
            Self::Unchanged => f.write_str("the new host key is the old one"),
            Self::BadSignature => f.write_str("the rotation's signature doesn't verify"),
        }
    }
}

impl std::error::Error for RotationError {}

/// The bytes the old key signs.
pub fn statement(previous: &PublicKey, key: &PublicKey) -> Vec<u8> {
    let mut out = CONTEXT.to_vec();
    for k in [previous, key] {
        let spki = k.to_spki_der();
        let len = u16::try_from(spki.len()).expect("an SPKI is far shorter than 64 KiB");
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&spki);
    }
    out
}

/// A signed move from one host key to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rotation {
    pub previous: PublicKey,
    pub key: PublicKey,
    pub signature: Signature,
}

impl Rotation {
    /// The server's side: `previous` signs the move to `key`.
    pub fn sign(previous: &SigningKey, key: PublicKey) -> Result<Self, RotationError> {
        let old = previous.public_key();
        if old.algorithm() != KeyAlgorithm::Ed25519 || key.algorithm() != KeyAlgorithm::Ed25519 {
            return Err(RotationError::NotEd25519);
        }
        if *old == key {
            return Err(RotationError::Unchanged);
        }
        let signature = previous.sign(&statement(old, &key));
        Ok(Self {
            previous: old.clone(),
            key,
            signature,
        })
    }

    /// Parses the notification's params. Checks the form only; call
    /// [`verify`](Self::verify) before trusting anything in it.
    pub fn from_params(p: &HostKeyRotatedParams) -> Result<Self, RotationError> {
        let key = |text: &str| -> Result<PublicKey, RotationError> {
            let (type_name, b64) = text
                .split_once(' ')
                .ok_or(RotationError::Malformed("a key is not `<type> <base64>`"))?;
            PublicKey::from_openssh(type_name, b64)
                .map_err(|_| RotationError::Malformed("a key is not a supported public key"))
        };
        Ok(Self {
            previous: key(&p.previous)?,
            key: key(&p.key)?,
            signature: Signature::ed25519_from_base64(&p.signature).ok_or(
                RotationError::Malformed("the signature is not base64 of 64 bytes"),
            )?,
        })
    }

    /// The notification's params.
    pub fn to_params(&self) -> HostKeyRotatedParams {
        HostKeyRotatedParams {
            previous: self.previous.to_openssh(),
            key: self.key.to_openssh(),
            signature: self.signature.to_base64(),
        }
    }

    /// The client's side: whether a client holding `pins` for this server
    /// may trust the new key. If so, returns it, to add to the pins.
    pub fn verify(&self, pins: &[PublicKey]) -> Result<&PublicKey, RotationError> {
        if self.previous.algorithm() != KeyAlgorithm::Ed25519
            || self.key.algorithm() != KeyAlgorithm::Ed25519
            || self.signature.algorithm() != KeyAlgorithm::Ed25519
        {
            return Err(RotationError::NotEd25519);
        }
        if !pins.contains(&self.previous) {
            return Err(RotationError::NotPinned);
        }
        if self.previous == self.key {
            return Err(RotationError::Unchanged);
        }
        self.previous
            .verify(&statement(&self.previous, &self.key), &self.signature)
            .map_err(|_| RotationError::BadSignature)?;
        Ok(&self.key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed() -> SigningKey {
        SigningKey::generate(KeyAlgorithm::Ed25519).unwrap()
    }

    #[test]
    fn a_signed_rotation_verifies_against_the_old_pin() {
        let (old, new) = (ed(), ed());
        let r = Rotation::sign(&old, new.public_key().clone()).unwrap();
        let back = Rotation::from_params(&r.to_params()).unwrap();
        assert_eq!(back, r);
        let pins = [old.public_key().clone()];
        assert_eq!(back.verify(&pins), Ok(new.public_key()));
    }

    #[test]
    fn rotations_that_must_not_verify() {
        let (old, new, other) = (ed(), ed(), ed());
        let r = Rotation::sign(&old, new.public_key().clone()).unwrap();
        let pins = [old.public_key().clone()];

        // Signed by a key the client didn't pin.
        assert_eq!(
            r.verify(&[other.public_key().clone()]),
            Err(RotationError::NotPinned)
        );
        assert_eq!(r.verify(&[]), Err(RotationError::NotPinned));
        // Another new key under the same signature.
        let mut swapped = r.clone();
        swapped.key = other.public_key().clone();
        assert_eq!(swapped.verify(&pins), Err(RotationError::BadSignature));
        // A statement signed by the new key itself.
        let mut self_signed = r.clone();
        self_signed.signature = new.sign(&statement(old.public_key(), new.public_key()));
        assert_eq!(self_signed.verify(&pins), Err(RotationError::BadSignature));
        // The bare keys signed without the context.
        let mut no_context = r.clone();
        no_context.signature =
            old.sign(&statement(old.public_key(), new.public_key())[CONTEXT.len()..]);
        assert_eq!(no_context.verify(&pins), Err(RotationError::BadSignature));
        // A flipped bit.
        let mut bytes = *r.signature.as_bytes();
        bytes[10] ^= 1;
        let mut flipped = r.clone();
        flipped.signature = Signature::Ed25519(bytes);
        assert_eq!(flipped.verify(&pins), Err(RotationError::BadSignature));
        // To itself.
        assert_eq!(
            Rotation::sign(&old, old.public_key().clone()),
            Err(RotationError::Unchanged)
        );
        // A P-256 key on either side.
        let p256 = SigningKey::generate(KeyAlgorithm::P256).unwrap();
        assert_eq!(
            Rotation::sign(&old, p256.public_key().clone()),
            Err(RotationError::NotEd25519)
        );
        assert_eq!(
            Rotation::sign(&p256, new.public_key().clone()),
            Err(RotationError::NotEd25519)
        );
        let mut p256_new = r.clone();
        p256_new.key = p256.public_key().clone();
        assert_eq!(p256_new.verify(&pins), Err(RotationError::NotEd25519));
    }

    #[test]
    fn malformed_params_are_refused() {
        let (old, new) = (ed(), ed());
        let good = Rotation::sign(&old, new.public_key().clone())
            .unwrap()
            .to_params();
        let mut p = good.clone();
        p.key = "ssh-ed25519".into();
        assert!(Rotation::from_params(&p).is_err());
        let mut p = good.clone();
        p.previous = "ssh-rsa AAAAB3NzaC1yc2E=".into();
        assert!(Rotation::from_params(&p).is_err());
        let mut p = good.clone();
        p.signature = p.signature.trim_end_matches('=').into();
        assert!(Rotation::from_params(&p).is_err());
        let mut p = good;
        p.signature = "AAAA".into();
        assert!(Rotation::from_params(&p).is_err());
    }

    /// The statement's layout, pinned so a client in another language can
    /// build the same bytes.
    #[test]
    fn statement_layout() {
        let a = PublicKey::Ed25519([1; 32]);
        let b = PublicKey::Ed25519([2; 32]);
        let s = statement(&a, &b);
        let spki = a.to_spki_der();
        assert_eq!(spki.len(), 44);
        assert_eq!(&s[..CONTEXT.len()], b"baud host key rotation v1\0");
        let rest = &s[CONTEXT.len()..];
        assert_eq!(&rest[..2], &[0, 44]);
        assert_eq!(&rest[2..46], &spki[..]);
        assert_eq!(&rest[46..48], &[0, 44]);
        assert_eq!(&rest[48..], &b.to_spki_der()[..]);
    }
}
