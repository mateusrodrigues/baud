//! Finding and reading `~/.ssh/authorized_keys` safely, before
//! [`crate::authorized_keys::parse`] sees it.
//!
//! The checks follow sshd's `StrictModes`, which users' files already pass
//! if sshd accepts them:
//!
//! - The process must not be root ([`FileError::Root`]). The server reads
//!   only its own user's file, never another user's on their behalf, and a
//!   root server doesn't take SSH keys as Baud devices.
//! - The home directory is owned by the user (or root) and not writable by
//!   group or others; so is `~/.ssh`.
//! - Symlinks are followed, as sshd follows them (dotfile managers link the
//!   file), but the file they lead to is checked, and so is every directory
//!   on its real path: up to and including the real home directory if the
//!   file is inside it, else up to `/`. A link into a world-writable
//!   directory such as `/tmp` is refused.
//! - The file is a regular file, owned by the user (or root), and not
//!   writable by group or others. It is opened, checked again through the
//!   open handle (same device and inode, still a regular file), and read up
//!   to [`MAX_FILE_LEN`] bytes; a larger file is refused.
//!
//! What the server must do: read the file only when the config opts in;
//! call [`read_authorized_keys`] with its own home directory (from the
//! password database for its effective uid, or `$HOME` when that is the
//! same user); treat [`FileError::NotFound`] as an empty file and any other
//! error as "trust no key from this file", logging it; hand the bytes to
//! [`crate::trust::load`]; and read the file again, with the same checks,
//! whenever it reloads authorized_devices.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// The largest file read, in bytes. A personal authorized_keys is a few
/// kilobytes.
pub const MAX_FILE_LEN: u64 = 1 << 20;

/// `<home>/.ssh/authorized_keys`, the only file read (not
/// `authorized_keys2`, and not sshd's `AuthorizedKeysFile` setting).
pub fn authorized_keys_path(home: &Path) -> PathBuf {
    home.join(".ssh").join("authorized_keys")
}

/// Why the file wasn't read. Nothing from it may be trusted.
#[derive(Debug)]
pub enum FileError {
    /// The file doesn't exist: no keys, not a failure.
    NotFound,
    /// The process runs as root.
    Root,
    /// The home directory isn't an absolute path.
    RelativeHome(PathBuf),
    /// Reading a path's metadata, or the file, failed.
    Io { path: PathBuf, error: io::Error },
    /// The path isn't a regular file (or, for a directory on the way, a
    /// directory).
    WrongType(PathBuf),
    /// The path is owned by someone other than the user and root.
    BadOwner { path: PathBuf, uid: u32 },
    /// The path is writable by group or others.
    Writable { path: PathBuf, mode: u32 },
    /// The file is larger than [`MAX_FILE_LEN`].
    TooLarge,
    /// The file changed between the checks and the read.
    Changed,
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("authorized_keys not found"),
            Self::Root => f.write_str("refusing to read authorized_keys as root"),
            Self::RelativeHome(p) => write!(f, "home directory {p:?} is not absolute"),
            Self::Io { path, error } => write!(f, "{path:?}: {error}"),
            Self::WrongType(p) => write!(f, "{p:?} is not a regular file or directory"),
            Self::BadOwner { path, uid } => {
                write!(f, "{path:?} is owned by uid {uid}, not the user or root")
            }
            Self::Writable { path, mode } => write!(
                f,
                "{path:?} is writable by group or others (mode {:o})",
                mode & 0o7777
            ),
            Self::TooLarge => write!(f, "authorized_keys is larger than {MAX_FILE_LEN} bytes"),
            Self::Changed => f.write_str("authorized_keys changed while it was being read"),
        }
    }
}

impl std::error::Error for FileError {}

/// Reads `<home>/.ssh/authorized_keys` for the current user after the
/// checks in the module docs. Refuses to run as root.
#[cfg(unix)]
pub fn read_authorized_keys(home: &Path) -> Result<Vec<u8>, FileError> {
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 {
        return Err(FileError::Root);
    }
    read_checked(home, uid)
}

/// [`read_authorized_keys`] for the user `uid`, without the root check, so
/// tests that run as root can use it.
#[cfg(unix)]
pub(crate) fn read_checked(home: &Path, uid: u32) -> Result<Vec<u8>, FileError> {
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    if !home.is_absolute() {
        return Err(FileError::RelativeHome(home.to_owned()));
    }
    let io_err = |path: &Path| {
        let path = path.to_owned();
        move |error: io::Error| FileError::Io { path, error }
    };
    let path = authorized_keys_path(home);
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(FileError::NotFound),
        Err(e) => return Err(io_err(&path)(e)),
    }

    // The directories on the path as written: a link in them could be
    // swapped by whoever can write them.
    check_dir(home, uid)?;
    let ssh_dir = home.join(".ssh");
    check_dir(&ssh_dir, uid)?;

    // The real file, and the directories on its real path.
    let real = match fs::canonicalize(&path) {
        Ok(p) => p,
        // A dangling link: nothing to read.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(FileError::NotFound),
        Err(e) => return Err(io_err(&path)(e)),
    };
    let real_home = fs::canonicalize(home).map_err(io_err(home))?;
    let meta = fs::metadata(&real).map_err(io_err(&real))?;
    if !meta.file_type().is_file() {
        return Err(FileError::WrongType(real));
    }
    check_owner_and_mode(&real, meta.uid(), meta.mode(), uid)?;
    let stop_at = real.starts_with(&real_home).then_some(real_home.as_path());
    for dir in real.ancestors().skip(1) {
        check_dir(dir, uid)?;
        if Some(dir) == stop_at {
            break;
        }
    }

    // Read through a handle and make sure it is the file just checked.
    let file = fs::File::open(&real).map_err(io_err(&real))?;
    let opened = file.metadata().map_err(io_err(&real))?;
    if !opened.file_type().is_file() || opened.dev() != meta.dev() || opened.ino() != meta.ino() {
        return Err(FileError::Changed);
    }
    check_owner_and_mode(&real, opened.uid(), opened.mode(), uid)?;
    let mut contents = Vec::new();
    file.take(MAX_FILE_LEN + 1)
        .read_to_end(&mut contents)
        .map_err(io_err(&real))?;
    if contents.len() as u64 > MAX_FILE_LEN {
        return Err(FileError::TooLarge);
    }
    Ok(contents)
}

#[cfg(unix)]
fn check_dir(dir: &Path, uid: u32) -> Result<(), FileError> {
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::metadata(dir).map_err(|error| FileError::Io {
        path: dir.to_owned(),
        error,
    })?;
    if !meta.is_dir() {
        return Err(FileError::WrongType(dir.to_owned()));
    }
    check_owner_and_mode(dir, meta.uid(), meta.mode(), uid)
}

/// Owned by `uid` or root, and not writable by group or others.
#[cfg(unix)]
fn check_owner_and_mode(path: &Path, owner: u32, mode: u32, uid: u32) -> Result<(), FileError> {
    if owner != uid && owner != 0 {
        return Err(FileError::BadOwner {
            path: path.to_owned(),
            uid: owner,
        });
    }
    if mode & 0o022 != 0 {
        return Err(FileError::Writable {
            path: path.to_owned(),
            mode,
        });
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
