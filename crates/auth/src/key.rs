//! Device public keys in the OpenSSH public-key format.
//!
//! Baud accepts two key types (plan, Decisions; server security model, Keys
//! and secrets): Ed25519 everywhere, and ECDSA P-256 where a hardware
//! keystore (Secure Enclave, StrongBox) can't hold Ed25519. Every other
//! OpenSSH key type, certificates and security-key (`sk-`) types included,
//! is refused.
//!
//! Parsing checks the key's encoding (the type name, the wire-format blob
//! inside the base64 and its lengths) and, for P-256, that the point is on
//! the curve: an off-curve point, the identity or a coordinate outside the
//! field is refused, as OpenSSH refuses it. An Ed25519 key is 32 bytes
//! taken as they are; [`PublicKey::verify`] refuses one that isn't a valid
//! point.
//!
//! The same keys are what TLS pins (RFC 7250 raw public keys):
//! [`PublicKey::to_spki_der`] and [`PublicKey::from_spki_der`] convert to
//! and from the SubjectPublicKeyInfo a peer presents.

use std::fmt;

use crate::base64;
use crate::fingerprint::Fingerprint;
use crate::signing::{Signature, SignatureError};

/// The OpenSSH name of an Ed25519 key.
pub const ED25519: &str = "ssh-ed25519";
/// The OpenSSH name of an ECDSA P-256 key.
pub const ECDSA_P256: &str = "ecdsa-sha2-nistp256";

/// A key algorithm Baud accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum KeyAlgorithm {
    /// Ed25519 (RFC 8032), the default everywhere.
    Ed25519,
    /// ECDSA on NIST P-256 with SHA-256, for hardware keystores that can't
    /// hold Ed25519.
    P256,
}

/// A device's public key.
///
/// Every P-256 `PublicKey` that comes out of a parser
/// ([`PublicKey::from_openssh`], [`PublicKey::from_spki_der`], the
/// authorized_devices parser) or from a [`SigningKey`](crate::SigningKey) is
/// a point on the curve. Parsed Ed25519 keys are 32 bytes taken as they are,
/// not checked to be a valid point. The variants are public, so code that
/// builds one by hand can make an invalid key of either type. Don't rely on
/// parsing to validate an Ed25519 key: [`PublicKey::verify`] refuses invalid
/// keys of both types.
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
    /// The P-256 point is well formed but not a point on the curve (or is
    /// the identity).
    InvalidPoint,
    /// The SubjectPublicKeyInfo isn't an Ed25519 or uncompressed P-256 key.
    InvalidSpki,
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
            Self::InvalidPoint => f.write_str("the P-256 key is not a point on the curve"),
            Self::InvalidSpki => {
                f.write_str("the SubjectPublicKeyInfo is not an Ed25519 or P-256 key")
            }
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

/// SPKI DER prefix of an Ed25519 key (RFC 8410): SEQUENCE { SEQUENCE { OID
/// 1.3.101.112 }, BIT STRING (32 bytes) }.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// SPKI DER prefix of an uncompressed P-256 key (RFC 5480): SEQUENCE {
/// SEQUENCE { OID id-ecPublicKey, OID prime256v1 }, BIT STRING (65 bytes) }.
const P256_SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

impl PublicKey {
    /// A P-256 key from an uncompressed SEC1 point, if the point is on the
    /// curve and isn't the identity.
    pub fn from_p256_point(point: [u8; 65]) -> Result<Self, KeyError> {
        // from_sec1_bytes checks the tag, that both coordinates are below
        // the field prime and that the point satisfies the curve equation.
        // The identity has no uncompressed encoding, so it can't pass.
        if point[0] != 0x04 || p256::ecdsa::VerifyingKey::from_sec1_bytes(&point).is_err() {
            return Err(KeyError::InvalidPoint);
        }
        Ok(Self::P256(point))
    }

    /// The key's algorithm.
    pub fn algorithm(&self) -> KeyAlgorithm {
        match self {
            Self::Ed25519(_) => KeyAlgorithm::Ed25519,
            Self::P256(_) => KeyAlgorithm::P256,
        }
    }

    /// The key's SHA-256 fingerprint, as `ssh-keygen -lf` shows it.
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(self)
    }

    /// Checks `signature` over `message` with this key. Ed25519 uses
    /// strict verification (RFC 8032 with canonical encodings, small-order
    /// keys refused); P-256 is ECDSA with SHA-256 over `message`.
    pub fn verify(&self, message: &[u8], signature: &Signature) -> Result<(), SignatureError> {
        crate::signing::verify(self, message, signature)
    }

    /// The DER SubjectPublicKeyInfo: what a TLS peer presents as its raw
    /// public key (RFC 7250) and what a pin list holds.
    pub fn to_spki_der(&self) -> Vec<u8> {
        match self {
            Self::Ed25519(k) => [&ED25519_SPKI_PREFIX[..], k].concat(),
            Self::P256(q) => [&P256_SPKI_PREFIX[..], q].concat(),
        }
    }

    /// Parses a DER SubjectPublicKeyInfo, accepting only the exact
    /// encodings [`to_spki_der`](Self::to_spki_der) writes. A P-256 point
    /// must be on the curve.
    pub fn from_spki_der(spki: &[u8]) -> Result<Self, KeyError> {
        if let Some(k) = spki.strip_prefix(&ED25519_SPKI_PREFIX[..]) {
            let k: [u8; 32] = k.try_into().map_err(|_| KeyError::InvalidSpki)?;
            Ok(Self::Ed25519(k))
        } else if let Some(q) = spki.strip_prefix(&P256_SPKI_PREFIX[..]) {
            let q: [u8; 65] = q.try_into().map_err(|_| KeyError::InvalidSpki)?;
            Self::from_p256_point(q)
        } else {
            Err(KeyError::InvalidSpki)
        }
    }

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
                Self::from_p256_point(q)?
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

    fn p256_text(q: &[u8]) -> String {
        let mut blob = Vec::new();
        put_string(&mut blob, ECDSA_P256.as_bytes());
        put_string(&mut blob, b"nistp256");
        put_string(&mut blob, q);
        base64::encode(&blob)
    }

    fn base_point() -> [u8; 65] {
        let PublicKey::P256(q) = PublicKey::from_openssh(ECDSA_P256, P256_B64).unwrap() else {
            unreachable!()
        };
        q
    }

    #[test]
    fn p256_off_curve_refused() {
        // G with the last bit of y flipped: y no longer satisfies the curve
        // equation (ssh-keygen -lf refuses this key too).
        let mut q = base_point();
        q[64] ^= 1;
        assert_eq!(
            PublicKey::from_openssh(ECDSA_P256, &p256_text(&q)),
            Err(KeyError::InvalidPoint)
        );
        // -G = (Gx, p - Gy) is on the curve and accepted: only the bit
        // flip broke the first one.
        let mut neg = base_point();
        neg[33..].copy_from_slice(&[
            0xb0, 0x1c, 0xbd, 0x1c, 0x01, 0xe5, 0x80, 0x65, 0x71, 0x18, 0x14, 0xb5, 0x83, 0xf0,
            0x61, 0xe9, 0xd4, 0x31, 0xcc, 0xa9, 0x94, 0xce, 0xa1, 0x31, 0x34, 0x49, 0xbf, 0x97,
            0xc8, 0x40, 0xae, 0x0a,
        ]);
        assert!(PublicKey::from_openssh(ECDSA_P256, &p256_text(&neg)).is_ok());
    }

    #[test]
    fn p256_identity_refused() {
        // (0, 0), the usual stand-in for the point at infinity: not on the
        // curve, since b != 0.
        let mut q = [0u8; 65];
        q[0] = 4;
        assert_eq!(
            PublicKey::from_openssh(ECDSA_P256, &p256_text(&q)),
            Err(KeyError::InvalidPoint)
        );
        // SEC1's own encoding of the identity, a single zero byte.
        assert!(matches!(
            PublicKey::from_openssh(ECDSA_P256, &p256_text(&[0])),
            Err(KeyError::MalformedBlob(_))
        ));
        assert_eq!(PublicKey::from_p256_point(q), Err(KeyError::InvalidPoint));
    }

    #[test]
    fn p256_coordinate_outside_field_refused() {
        // x = 2^256 - 1 and y = 2^256 - 1 are not field elements.
        for (x, y) in [([0xffu8; 32], [0u8; 32]), ([0u8; 32], [0xff; 32])] {
            let q: [u8; 65] = [&[4u8][..], &x, &y].concat().try_into().unwrap();
            assert_eq!(PublicKey::from_p256_point(q), Err(KeyError::InvalidPoint));
        }
        // Any tag other than 0x04 is refused by the checked constructor too.
        let mut q = base_point();
        q[0] = 6;
        assert_eq!(PublicKey::from_p256_point(q), Err(KeyError::InvalidPoint));
    }

    #[test]
    fn spki_round_trip() {
        let ed = PublicKey::from_openssh(ED25519, ED_B64).unwrap();
        let p = PublicKey::from_openssh(ECDSA_P256, P256_B64).unwrap();
        assert_eq!(ed.to_spki_der().len(), 44);
        assert_eq!(p.to_spki_der().len(), 91);
        for k in [ed, p] {
            assert_eq!(PublicKey::from_spki_der(&k.to_spki_der()).unwrap(), k);
        }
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
