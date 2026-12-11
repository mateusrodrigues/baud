//! The server's host key: the Ed25519 key it presents to every client,
//! which clients pin when they pair.
//!
//! It lives in the server's state directory as `host_key`, created on first
//! use with mode 0600. The file is one line: `baud-host-key ed25519 `, then
//! the 32-byte secret seed in lowercase hex. Loading refuses a file another
//! user owns or that group or others can read or write. Sealing it with the
//! OS keystore, and rotation (signed by the old key), come later.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use baud_auth::{KeyAlgorithm, SigningKey};
use zeroize::Zeroizing;

/// The name of the file in the server's state directory.
pub const FILE_NAME: &str = "host_key";

const PREFIX: &str = "baud-host-key ed25519 ";

/// Loads the host key at `path`, creating a new one if there is none.
pub fn load_or_create(path: &Path) -> io::Result<SigningKey> {
    match File::open(path) {
        Ok(file) => load(path, file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => create(path),
        Err(e) => Err(e),
    }
}

fn invalid(path: &Path, why: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("host key {}: {why}", path.display()),
    )
}

fn load(path: &Path, file: File) -> io::Result<SigningKey> {
    let meta = file.metadata()?;
    let euid = rustix::process::geteuid().as_raw();
    if !meta.is_file() {
        return Err(invalid(path, "not a regular file"));
    }
    if meta.uid() != euid {
        return Err(invalid(
            path,
            format!("owned by uid {}, not {euid}", meta.uid()),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(invalid(
            path,
            format!(
                "mode {:o}: other users can reach it; it must be 0600",
                meta.mode() & 0o7777
            ),
        ));
    }
    let mut text = Zeroizing::new(String::new());
    file.take(256).read_to_string(&mut text)?;
    let hex = text
        .strip_prefix(PREFIX)
        .map(|rest| rest.trim_end_matches('\n'))
        .ok_or_else(|| invalid(path, "not a Baud host key"))?;
    let seed = decode_hex(hex).ok_or_else(|| invalid(path, "malformed key"))?;
    SigningKey::from_secret_bytes(KeyAlgorithm::Ed25519, &seed).map_err(|e| invalid(path, e))
}

fn create(path: &Path) -> io::Result<SigningKey> {
    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut seed[..]).map_err(|e| io::Error::other(format!("no randomness: {e}")))?;
    let key = SigningKey::from_secret_bytes(KeyAlgorithm::Ed25519, &seed)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let mut line = Zeroizing::new(String::with_capacity(PREFIX.len() + 65));
    line.push_str(PREFIX);
    for b in seed.iter() {
        line.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
        line.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
    }
    line.push('\n');
    // create_new: never overwrite a key another start wrote meanwhile.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(key)
}

fn decode_hex(hex: &str) -> Option<Zeroizing<[u8; 32]>> {
    let b = hex.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = Zeroizing::new([0u8; 32]);
    for (i, [hi, lo]) in b.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (digit(*hi)? << 4) | digit(*lo)?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("baud-host-key-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn created_once_then_loaded() {
        let dir = scratch("roundtrip");
        let path = dir.join(FILE_NAME);
        let a = load_or_create(&path).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let b = load_or_create(&path).unwrap();
        assert_eq!(a.public_key(), b.public_key());
        assert_eq!(a.algorithm(), KeyAlgorithm::Ed25519);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_a_readable_or_malformed_file() {
        let dir = scratch("refuse");
        let path = dir.join(FILE_NAME);
        load_or_create(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_or_create(&path).is_err());
        std::fs::write(&path, "baud-host-key ed25519 zz\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load_or_create(&path).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
