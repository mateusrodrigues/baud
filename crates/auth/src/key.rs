//! Device public keys in the OpenSSH public-key format.
//!
//! Baud accepts two key types (plan, Decisions; server security model, Keys
//! and secrets): Ed25519 everywhere, and ECDSA P-256 where a hardware
//! keystore (Secure Enclave, StrongBox) can't hold Ed25519. Every other
//! OpenSSH key type, certificates and security-key (`sk-`) types included,
//! is refused.
//!
//! This module checks the key's encoding: the type name, the wire-format
//! blob inside the base64 and its lengths. It doesn't check that a P-256
//! point is on the curve; a key that isn't can never complete the TLS
//! handshake, where the peer proves it holds the private half.

use std::fmt;

use crate::base64;

/// The OpenSSH name of an Ed25519 key.
pub const ED25519: &str = "ssh-ed25519";
/// The OpenSSH name of an ECDSA P-256 key.
pub const ECDSA_P256: &str = "ecdsa-sha2-nistp256";

/// A device's public key.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PublicKey {
    /// A 32-byte Ed25519 public key.
    Ed25519([u8; 32]),
    /// A P-256 public key as an uncompressed SEC1 point (`0x04 || X || Y`).
    P256([u8; 65]),
}

/// Why a key's text isn't a supported device key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// The type name isn't one Baud accepts. Holds the name, shortened if
    /// long.
    UnsupportedType(String),
    /// The key's base64 isn't canonical padded base64.
    InvalidBase64,
    /// The decoded blob isn't a well-formed OpenSSH key of the named type.
    MalformedBlob(&'static str),
    /// The type inside the blob differs from the type name before it.
    TypeMismatch,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedType(t) => write!(
                f,
                "unsupported key type {t:?} (only {ED25519} and {ECDSA_P256} are accepted)"
            ),
            Self::InvalidBase64 => f.write_str("the key is not valid base64"),
            Self::MalformedBlob(why) => write!(f, "malformed key data: {why}"),
            Self::TypeMismatch => f.write_str("the key data is for a different key type"),
        }
    }
}

impl std::error::Error for KeyError {}

/// Reads one length-prefixed string from an OpenSSH wire blob.
fn take_string<'a>(blob: &mut &'a [u8]) -> Result<&'a [u8], KeyError> {
    let (len, rest) = blob
        .split_first_chunk::<4>()
        .ok_or(KeyError::MalformedBlob("truncated length"))?;
    let len = u32::from_be_bytes(*len) as usize;
    if rest.len() < len {
        return Err(KeyError::MalformedBlob("truncated field"));
    }
    let (s, rest) = rest.split_at(len);
    *blob = rest;
    Ok(s)
}

fn put_string(out: &mut Vec<u8>, s: &[u8]) {
    // Every field written here is a short constant or a fixed-size key.
    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
    out.extend_from_slice(s);
}

impl PublicKey {
    /// The key's OpenSSH type name.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Ed25519(_) => ED25519,
            Self::P256(_) => ECDSA_P256,
        }
    }

    /// The raw key bytes: 32 for Ed25519, the 65-byte SEC1 point for P-256.
    pub fn key_bytes(&self) -> &[u8] {
        match self {
            Self::Ed25519(k) => k,
            Self::P256(p) => p,
        }
    }

    /// Whether `name` is a key type Baud accepts.
    pub fn is_supported_type(name: &str) -> bool {
        name == ED25519 || name == ECDSA_P256
    }

    /// Parses the two OpenSSH fields `<type> <base64>`, given separately.
    pub fn from_openssh(type_name: &str, base64_text: &str) -> Result<Self, KeyError> {
        if !Self::is_supported_type(type_name) {
            return Err(KeyError::UnsupportedType(crate::shorten(type_name)));
        }
        let blob = base64::decode(base64_text.as_bytes()).ok_or(KeyError::InvalidBase64)?;
        Self::from_blob(type_name, &blob)
    }

    /// Parses an OpenSSH wire-format public key blob whose type must be
    /// `type_name`.
    fn from_blob(type_name: &str, blob: &[u8]) -> Result<Self, KeyError> {
        let mut rest = blob;
        let inner = take_string(&mut rest)?;
        if inner != type_name.as_bytes() {
            return Err(KeyError::TypeMismatch);
        }
        let key = match type_name {
            ED25519 => {
                let k = take_string(&mut rest)?;
                let k: [u8; 32] = k
                    .try_into()
                    .map_err(|_| KeyError::MalformedBlob("an Ed25519 key is 32 bytes"))?;
                Self::Ed25519(k)
            }
            ECDSA_P256 => {
                if take_string(&mut rest)? != b"nistp256" {
                    return Err(KeyError::MalformedBlob("the curve is not nistp256"));
                }
                let q = take_string(&mut rest)?;
                let q: [u8; 65] = q.try_into().map_err(|_| {
                    KeyError::MalformedBlob("a P-256 key is a 65-byte uncompressed point")
                })?;
                if q[0] != 0x04 {
                    return Err(KeyError::MalformedBlob(
                        "a P-256 key is a 65-byte uncompressed point",
                    ));
                }
                Self::P256(q)
            }
            _ => return Err(KeyError::UnsupportedType(crate::shorten(type_name))),
        };
        if !rest.is_empty() {
            return Err(KeyError::MalformedBlob("trailing bytes after the key"));
        }
        Ok(key)
    }

    /// The OpenSSH wire-format blob (what the base64 field encodes).
    pub fn to_blob(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(104);
        put_string(&mut out, self.type_name().as_bytes());
        match self {
            Self::Ed25519(k) => put_string(&mut out, k),
            Self::P256(q) => {
                put_string(&mut out, b"nistp256");
                put_string(&mut out, q);
            }
        }
        out
    }

    /// The `<type> <base64>` text, as in an authorized_keys line.
    pub fn to_openssh(&self) -> String {
        format!("{} {}", self.type_name(), base64::encode(&self.to_blob()))
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_openssh())
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.to_openssh())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 8032 test 1's public key.
    const ED_B64: &str = "AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea";
    // The P-256 base point G.
    const P256_B64: &str = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=";

    #[test]
    fn ed25519_round_trip() {
        let k = PublicKey::from_openssh(ED25519, ED_B64).unwrap();
        assert!(matches!(k, PublicKey::Ed25519(_)));
        assert_eq!(k.to_openssh(), format!("{ED25519} {ED_B64}"));
    }

    #[test]
    fn p256_round_trip() {
        let k = PublicKey::from_openssh(ECDSA_P256, P256_B64).unwrap();
        let PublicKey::P256(q) = &k else {
            panic!("not P-256: {k:?}")
        };
        assert_eq!(q[0], 4);
        assert_eq!(&q[1..4], &[0x6b, 0x17, 0xd1]);
        assert_eq!(k.to_openssh(), format!("{ECDSA_P256} {P256_B64}"));
    }

    #[test]
    fn p256_compressed_point_refused() {
        let mut blob = Vec::new();
        put_string(&mut blob, ECDSA_P256.as_bytes());
        put_string(&mut blob, b"nistp256");
        put_string(&mut blob, &[2u8; 33]);
        let b = base64::encode(&blob);
        assert!(matches!(
            PublicKey::from_openssh(ECDSA_P256, &b),
            Err(KeyError::MalformedBlob(_))
        ));
    }

    #[test]
    fn type_mismatch_refused() {
        // An Ed25519 blob labelled as P-256.
        assert_eq!(
            PublicKey::from_openssh(ECDSA_P256, ED_B64),
            Err(KeyError::TypeMismatch)
        );
    }

    #[test]
    fn trailing_bytes_refused() {
        let mut blob = PublicKey::Ed25519([1; 32]).to_blob();
        blob.push(0);
        let b = base64::encode(&blob);
        assert!(matches!(
            PublicKey::from_openssh(ED25519, &b),
            Err(KeyError::MalformedBlob(_))
        ));
    }

    #[test]
    fn huge_length_prefix_does_not_panic() {
        let mut blob = Vec::new();
        put_string(&mut blob, ED25519.as_bytes());
        blob.extend_from_slice(&u32::MAX.to_be_bytes());
        let b = base64::encode(&blob);
        assert!(PublicKey::from_openssh(ED25519, &b).is_err());
    }

    #[test]
    fn other_types_refused() {
        for t in [
            "ssh-rsa",
            "ssh-dss",
            "ecdsa-sha2-nistp384",
            "sk-ssh-ed25519@openssh.com",
            "ssh-ed25519-cert-v01@openssh.com",
        ] {
            assert!(matches!(
                PublicKey::from_openssh(t, ED_B64),
                Err(KeyError::UnsupportedType(_))
            ));
        }
    }
}
