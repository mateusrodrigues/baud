//! Key fingerprints in the form OpenSSH shows them.
//!
//! A fingerprint is SHA-256 over the key's OpenSSH wire-format blob (the
//! bytes inside the base64 of an authorized_devices line), written as
//! `SHA256:` and unpadded standard base64. That is what `ssh-keygen -lf`
//! prints, so a fingerprint shown by Baud can be checked against the file
//! with stock tools, and `baud devices revoke <fingerprint>` can take what
//! either printed.

use std::fmt;
use std::str::FromStr;

use sha2::{Digest, Sha256};

use crate::base64;
use crate::key::PublicKey;

const PREFIX: &str = "SHA256:";
/// Unpadded base64 of 32 bytes.
const B64_LEN: usize = 43;

/// A key's SHA-256 fingerprint.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fingerprint([u8; 32]);

/// Why a string isn't a fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FingerprintError;

impl fmt::Display for FingerprintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a fingerprint (expected SHA256: and 43 base64 characters)")
    }
}

impl std::error::Error for FingerprintError {}

impl Fingerprint {
    /// The fingerprint of `key`.
    pub fn of(key: &PublicKey) -> Self {
        Self(Sha256::digest(key.to_blob()).into())
    }

    /// The fingerprint whose SHA-256 digest is `digest`.
    pub fn from_bytes(digest: [u8; 32]) -> Self {
        Self(digest)
    }

    /// The 32-byte SHA-256 digest.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = base64::encode(&self.0);
        write!(f, "{PREFIX}{}", b.trim_end_matches('='))
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

impl FromStr for Fingerprint {
    type Err = FingerprintError;

    /// Parses `SHA256:<43 base64 characters>`, exactly as `Display`
    /// writes it: the prefix is case-sensitive and the base64 must be
    /// canonical, so each fingerprint has one accepted spelling.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let b64 = s.strip_prefix(PREFIX).ok_or(FingerprintError)?;
        if b64.len() != B64_LEN {
            return Err(FingerprintError);
        }
        // 43 characters plus one pad make a canonical padded group; the
        // strict decoder then refuses stray bits in the last character.
        let padded = format!("{b64}=");
        let bytes = base64::decode(padded.as_bytes()).ok_or(FingerprintError)?;
        Ok(Self(bytes.try_into().map_err(|_| FingerprintError)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each key with the fingerprint `ssh-keygen -lf` (OpenSSH 9.6p1) printed
    // for it.
    const VECTORS: &[(&str, &str)] = &[
        // RFC 8032 test 1's public key.
        (
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea",
            "SHA256:bbXpuKG6zhzdmnxq256TlqzFBzRl2f6OOg722cYNbU8",
        ),
        // The P-256 base point G.
        (
            "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=",
            "SHA256:SFMVDOrhOSBssOVH9hIcK/Z2XVf1oSVMjNCL8u2aICY",
        ),
        // RFC 6979 A.2.5's P-256 public key.
        (
            "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBGD+1LolWp0xyWHrdMY1bWjASbiSO2H6bOZpYi5g8p+2eQP+EAi4vJmkGunpVii8ZPLxsgwtfp9Rd6PClNRGIpk=",
            "SHA256:hfuNWmjIYvsBGZ6dpCLTTAEa5LxbZABRHHVoynAxFlo",
        ),
    ];

    fn key(line: &str) -> PublicKey {
        let (t, b) = line.split_once(' ').unwrap();
        PublicKey::from_openssh(t, b).unwrap()
    }

    #[test]
    fn matches_ssh_keygen() {
        for (line, fp) in VECTORS {
            let f = key(line).fingerprint();
            assert_eq!(f.to_string(), *fp, "{line}");
            assert_eq!(fp.parse::<Fingerprint>().unwrap(), f);
        }
    }

    #[test]
    fn parse_refuses_other_spellings() {
        let good = VECTORS[0].1;
        let b64 = good.strip_prefix(PREFIX).unwrap();
        for bad in [
            String::new(),
            b64.to_owned(),
            format!("sha256:{b64}"),
            format!("SHA256:{b64}="),
            format!("SHA256:{}", &b64[..42]),
            format!("{good}A"),
            format!(" {good}"),
            format!("MD5:{b64}"),
            // The last character carries 2 unused bits; they must be zero.
            format!("SHA256:{}V", &b64[..42]),
            format!("SHA256:{}-", &b64[..42]),
        ] {
            assert_eq!(bad.parse::<Fingerprint>(), Err(FingerprintError), "{bad:?}");
        }
    }

    #[test]
    fn distinct_keys_distinct_fingerprints() {
        let a = key(VECTORS[1].0).fingerprint();
        let b = key(VECTORS[2].0).fingerprint();
        assert_ne!(a, b);
        assert_eq!(format!("{a:?}"), format!("Fingerprint({})", VECTORS[1].1));
    }
}
