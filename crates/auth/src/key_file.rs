//! A file that keeps one Ed25519 secret key: a server's host key, or a
//! client's device key where no OS keystore holds it.
//!
//! The file is one line: a [`Kind`]'s name, `ed25519`, then the 32-byte
//! secret seed in lowercase hex. It is created on first use with mode 0600:
//! written in full to a temporary file next to it, then linked into place,
//! so a crash or a full disk never leaves a partial key. Loading refuses a
//! file another user owns or that group or others can read or write, and a
//! key of another kind. [`replace`] writes a new key the same way and
//! renames it over the old one.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use rustix::fs::OFlags;
use zeroize::Zeroizing;

use crate::{KeyAlgorithm, SigningKey};

/// What a key file's key is for. Its name starts the file, so one kind is
/// never taken for the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A server's host key, which clients pin.
    Host,
    /// A client's device key, which servers list in authorized_devices.
    Device,
}

impl Kind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Host => "baud-host-key ed25519 ",
            Self::Device => "baud-device-key ed25519 ",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Host => "host key",
            Self::Device => "device key",
        }
    }
}

/// Loads the key at `path`, creating a new one if there is none.
pub fn load_or_create(path: &Path, kind: Kind) -> io::Result<SigningKey> {
    match open(path) {
        Ok(file) => load(path, kind, file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match create(path, kind) {
            // Someone else created it meanwhile: use that one.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => load(path, kind, open(path)?),
            created => created,
        },
        Err(e) => Err(e),
    }
}

/// Opens for reading without blocking, so a FIFO in the key's place can't
/// hang the caller; `load` refuses anything but a regular file.
fn open(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(OFlags::NONBLOCK.bits() as i32)
        .open(path)
}

fn load(path: &Path, kind: Kind, file: File) -> io::Result<SigningKey> {
    let invalid = |why: &dyn std::fmt::Display| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} {}: {why}", kind.name(), path.display()),
        )
    };
    let meta = file.metadata()?;
    let euid = rustix::process::geteuid().as_raw();
    if !meta.is_file() {
        return Err(invalid(&"not a regular file"));
    }
    if meta.uid() != euid {
        return Err(invalid(&format!("owned by uid {}, not {euid}", meta.uid())));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(invalid(&format!(
            "mode {:o}: other users can reach it; it must be 0600",
            meta.mode() & 0o7777
        )));
    }
    let mut text = Zeroizing::new(String::new());
    file.take(256).read_to_string(&mut text)?;
    let hex = text
        .strip_prefix(kind.prefix())
        .map(|rest| rest.trim_end_matches('\n'))
        .ok_or_else(|| invalid(&format!("not a Baud {}", kind.name())))?;
    let seed = decode_hex(hex).ok_or_else(|| invalid(&"malformed key"))?;
    SigningKey::from_secret_bytes(KeyAlgorithm::Ed25519, &seed).map_err(|e| invalid(&e))
}

fn create(path: &Path, kind: Kind) -> io::Result<SigningKey> {
    write_new(path, kind, Place::Link)
}

/// Replaces the key at `path` with a new one, as a host key rotation does:
/// the new key is written in full next to it, then renamed over it,
/// so the file holds the old key or the new one, never a mix. The old
/// secret is gone once this returns.
pub fn replace(path: &Path, kind: Kind) -> io::Result<SigningKey> {
    write_new(path, kind, Place::Rename)
}

/// How a new key file takes its place.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Linked, so it never replaces a key someone else put there.
    Link,
    /// Renamed over whatever is there.
    Rename,
}

fn write_new(path: &Path, kind: Kind, place: Place) -> io::Result<SigningKey> {
    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut seed[..]).map_err(|e| io::Error::other(format!("no randomness: {e}")))?;
    let key = SigningKey::from_secret_bytes(KeyAlgorithm::Ed25519, &seed)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let prefix = kind.prefix();
    let mut line = Zeroizing::new(String::with_capacity(prefix.len() + 65));
    line.push_str(prefix);
    for b in seed.iter() {
        line.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
        line.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
    }
    line.push('\n');
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file path"))?;
    // A random suffix: a stale file left by a crash (a container restarts
    // with the same PID) or a concurrent call can't collide with this one.
    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix).map_err(|e| io::Error::other(format!("no randomness: {e}")))?;
    let mut tmp_name = name.to_os_string();
    tmp_name.push(format!(".tmp.{:016x}", u64::from_le_bytes(suffix)));
    let tmp = dir.join(tmp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    // From here the temporary file is this call's to remove.
    let written = (|| {
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        match place {
            // A link never replaces a key someone else put there meanwhile.
            Place::Link => std::fs::hard_link(&tmp, path),
            Place::Rename => std::fs::rename(&tmp, path),
        }
    })();
    let _ = std::fs::remove_file(&tmp);
    written?;
    File::open(dir)?.sync_all()?;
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
        let dir = std::env::temp_dir().join(format!("baud-key-file-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn created_once_then_loaded() {
        let dir = scratch("roundtrip");
        let path = dir.join("host_key");
        let a = load_or_create(&path, Kind::Host).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let b = load_or_create(&path, Kind::Host).unwrap();
        assert_eq!(a.public_key(), b.public_key());
        assert_eq!(a.algorithm(), KeyAlgorithm::Ed25519);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_key_has_one_kind() {
        let dir = scratch("kind");
        let path = dir.join("device_key");
        let key = load_or_create(&path, Kind::Device).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("baud-device-key ed25519 "));
        let e = load_or_create(&path, Kind::Host).unwrap_err();
        assert!(e.to_string().ends_with("not a Baud host key"), "{e}");
        let again = load_or_create(&path, Kind::Device).unwrap();
        assert_eq!(key.public_key(), again.public_key());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replace_writes_a_new_key_in_place() {
        let dir = scratch("replace");
        let path = dir.join("host_key");
        let old = load_or_create(&path, Kind::Host).unwrap();
        let new = replace(&path, Kind::Host).unwrap();
        assert_ne!(old.public_key(), new.public_key());
        let loaded = load_or_create(&path, Kind::Host).unwrap();
        assert_eq!(loaded.public_key(), new.public_key());
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["host_key"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn leaves_no_temporary_file_and_refuses_a_fifo() {
        let dir = scratch("tmp");
        let path = dir.join("host_key");
        load_or_create(&path, Kind::Host).unwrap();
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["host_key"]);
        std::fs::remove_file(&path).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        // Returns (refused) instead of blocking on the FIFO.
        assert!(load_or_create(&path, Kind::Host).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_a_readable_or_malformed_file() {
        let dir = scratch("refuse");
        let path = dir.join("host_key");
        load_or_create(&path, Kind::Host).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_or_create(&path, Kind::Host).is_err());
        std::fs::write(&path, "baud-host-key ed25519 zz\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load_or_create(&path, Kind::Host).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
