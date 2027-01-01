//! A file that keeps one Ed25519 secret key: a server's host key, or a
//! client's device key where no OS keystore holds it.
//!
//! The file is one line: a [`Kind`]'s name, `ed25519`, then the 32-byte
//! secret seed in lowercase hex. It is created on first use, for this user
//! only (mode 0600, or an ACL on Windows; see [`baud_private_file`]): written
//! in full to a temporary file next to it, then linked into place, so a crash
//! or a full disk never leaves a partial key. Loading refuses a file that
//! another user owns or can open, and a key of another kind. [`replace`]
//! writes a new key the same way and renames it over the old one.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use baud_private_file::{self as private_file, Others, Refused};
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
    match private_file::open(path) {
        Ok(file) => load(path, kind, file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match create(path, kind) {
            // Someone else created it meanwhile: use that one.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                load(path, kind, private_file::open(path)?)
            }
            created => created,
        },
        Err(e) => Err(e),
    }
}

fn load(path: &Path, kind: Kind, file: File) -> io::Result<SigningKey> {
    let invalid = |why: &dyn std::fmt::Display| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} {}: {why}", kind.name(), path.display()),
        )
    };
    private_file::check(&file, Others::Nothing).map_err(|e| match e {
        Refused::Io(e) => e,
        Refused::Untrusted(why) => invalid(&why),
    })?;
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
    let mut file = private_file::create_new(&tmp)?;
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
    private_file::sync_dir(dir)?;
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

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("baud-key-file-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Whether nobody else can open the file.
    fn is_private(path: &Path) -> bool {
        let file = private_file::open(path).unwrap();
        private_file::check(&file, Others::Nothing).is_ok()
    }

    fn names_in(dir: &Path) -> Vec<std::ffi::OsString> {
        let entries = std::fs::read_dir(dir).unwrap();
        entries.map(|e| e.unwrap().file_name()).collect()
    }

    #[cfg(unix)]
    fn let_others_read(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// `*S-1-1-0` is everyone, whatever the system's language.
    #[cfg(windows)]
    fn let_others_read(path: &Path) {
        let out = std::process::Command::new("icacls")
            .arg(path)
            .args(["/grant", "*S-1-1-0:R"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    #[test]
    fn created_once_then_loaded() {
        let dir = scratch("roundtrip");
        let path = dir.join("host_key");
        let a = load_or_create(&path, Kind::Host).unwrap();
        assert!(is_private(&path));
        assert_eq!(names_in(&dir), ["host_key"]);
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
        assert!(is_private(&path));
        assert_eq!(names_in(&dir), ["host_key"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_fifo() {
        let dir = scratch("fifo");
        let path = dir.join("host_key");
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
        let write = |key: &str| {
            let _ = std::fs::remove_file(&path);
            let mut file = private_file::create_new(&path).unwrap();
            writeln!(file, "baud-host-key ed25519 {key}").unwrap();
        };
        let good = "07".repeat(32);
        write(&good);
        assert!(load_or_create(&path, Kind::Host).is_ok());
        let_others_read(&path);
        assert!(load_or_create(&path, Kind::Host).is_err());
        write("zz");
        assert!(load_or_create(&path, Kind::Host).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
