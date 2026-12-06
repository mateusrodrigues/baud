//! Opening `$XDG_RUNTIME_DIR/baud` without trusting paths.
//!
//! Every check runs on a descriptor the server already holds (`fstat` on the
//! opened directory), never on a path that could be swapped between the
//! check and the use. The `baud` directory is opened with `O_NOFOLLOW`
//! relative to the runtime directory's descriptor, so a symlink planted
//! there is refused rather than followed.

use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};

use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;

use super::BindError;

/// Name of the directory created inside `$XDG_RUNTIME_DIR`.
pub const DIR_NAME: &str = "baud";

/// The server's private runtime directory, held open.
#[derive(Debug)]
pub(crate) struct RuntimeDir {
    /// `$XDG_RUNTIME_DIR/baud`.
    pub path: PathBuf,
    /// Descriptor for that directory, checked after opening.
    pub fd: OwnedFd,
}

/// The mode bits of a `Stat`, without the file type.
pub(crate) fn mode_bits(st: &Stat) -> u32 {
    #[allow(clippy::unnecessary_cast)] // `st_mode` is u16 on some platforms.
    let mode = st.st_mode as u32;
    mode & 0o7777
}

pub(crate) fn file_type(st: &Stat) -> FileType {
    #[allow(clippy::unnecessary_cast)]
    FileType::from_raw_mode(st.st_mode as _)
}

fn stat_fd(fd: impl AsFd, path: &Path) -> Result<Stat, BindError> {
    fs::fstat(fd).map_err(|e| BindError::io("cannot stat", path, e.into()))
}

/// Opens (creating it if needed) `<base>/baud` for a server running as
/// `uid`, and checks it.
///
/// `base` must be a directory owned by `uid` that nobody else can write to,
/// as the XDG Base Directory spec requires of `$XDG_RUNTIME_DIR`; otherwise
/// another user could rename our directory away and put theirs in its place.
/// The `baud` directory must be a real directory (not a symlink), owned by
/// `uid`, with no group or other permission bits.
pub(crate) fn open(base: &Path, uid: u32) -> Result<RuntimeDir, BindError> {
    if !base.is_absolute() {
        return Err(BindError::NoRuntimeDir);
    }
    // Resolve symlinks once, then make sure nobody else can change what the
    // resolved path names. Later steps (the liveness probe, bind, the
    // post-bind check) go through this path, so it must not be redirectable
    // between those steps and the checks on the held descriptors.
    let base = &std::fs::canonicalize(base).map_err(|e| match e.raw_os_error() {
        Some(code) if code == Errno::NOTDIR.raw_os_error() => BindError::UnsafeRuntimeDir {
            path: base.to_owned(),
            reason: "it is not a directory".into(),
        },
        _ => BindError::io("cannot resolve runtime directory", base, e),
    })?;
    check_ancestors(base, uid)?;
    let base_fd = fs::open(
        base,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| match e {
        Errno::NOTDIR => BindError::UnsafeRuntimeDir {
            path: base.to_owned(),
            reason: "it is not a directory".into(),
        },
        e => BindError::io("cannot open runtime directory", base, e.into()),
    })?;
    let st = stat_fd(&base_fd, base)?;
    if st.st_uid != uid {
        return Err(BindError::UnsafeRuntimeDir {
            path: base.to_owned(),
            reason: format!("it is owned by uid {}, not by uid {uid}", st.st_uid),
        });
    }
    let mode = mode_bits(&st);
    if mode & 0o022 != 0 {
        return Err(BindError::UnsafeRuntimeDir {
            path: base.to_owned(),
            reason: format!("mode {mode:04o} lets other users write to it"),
        });
    }

    let path = base.join(DIR_NAME);
    let (fd, created) = open_or_create(&base_fd, &path)?;
    let st = stat_fd(&fd, &path)?;
    if !file_type(&st).is_dir() {
        return Err(BindError::NotADirectory { path });
    }
    if st.st_uid != uid {
        return Err(BindError::WrongOwner {
            path,
            owner: st.st_uid,
            expected: uid,
        });
    }
    let mode = mode_bits(&st);
    if created && mode != 0o700 {
        // A restrictive umask may have taken bits we need; we just made this
        // directory, so set its mode exactly.
        fs::fchmod(&fd, Mode::from_raw_mode(0o700))
            .map_err(|e| BindError::io("cannot set mode on", &path, e.into()))?;
    } else if mode & 0o077 != 0 {
        return Err(BindError::LoosePermissions { path, mode });
    }
    Ok(RuntimeDir { path, fd })
}

/// Checks every directory above `base` (a canonical path): each must be
/// owned by root or `uid`, and if group or others can write to it, it must be
/// sticky (like `/tmp`), so nobody else can rename or replace the entry
/// leading to `base`.
fn check_ancestors(base: &Path, uid: u32) -> Result<(), BindError> {
    for dir in base.ancestors().skip(1) {
        let st = fs::statat(fs::CWD, dir, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| BindError::io("cannot stat", dir, e.into()))?;
        let unsafe_dir = |reason: String| BindError::UnsafeRuntimeDir {
            path: base.to_owned(),
            reason: format!("its parent {} {reason}", dir.display()),
        };
        if st.st_uid != 0 && st.st_uid != uid {
            return Err(unsafe_dir(format!("is owned by uid {}", st.st_uid)));
        }
        let mode = mode_bits(&st);
        if mode & 0o022 != 0 && mode & 0o1000 == 0 {
            return Err(unsafe_dir(format!(
                "has mode {mode:04o}: other users can write to it and it is not sticky"
            )));
        }
    }
    Ok(())
}

/// Opens `baud` under `base_fd` without following a symlink, creating it
/// (mode 0700) if it doesn't exist. Returns whether this call created it.
fn open_or_create(base_fd: &OwnedFd, path: &Path) -> Result<(OwnedFd, bool), BindError> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut created = false;
    // Two rounds cover a race with another server creating it at the same
    // time; a third failure means something keeps changing the directory.
    for _ in 0..3 {
        match fs::openat(base_fd, DIR_NAME, flags, Mode::empty()) {
            Ok(fd) => return Ok((fd, created)),
            Err(Errno::NOENT) => match fs::mkdirat(base_fd, DIR_NAME, Mode::from_raw_mode(0o700)) {
                Ok(()) => {
                    // A umask that masks owner bits (0400, say) would leave
                    // the new directory unreadable to the open below, so
                    // set its mode by name first. Only our uid can write to
                    // the runtime directory, so nobody can swap the name
                    // between the mkdirat and this call.
                    fs::chmodat(
                        base_fd,
                        DIR_NAME,
                        Mode::from_raw_mode(0o700),
                        AtFlags::empty(),
                    )
                    .map_err(|e| BindError::io("cannot set mode on", path, e.into()))?;
                    created = true;
                }
                Err(Errno::EXIST) => {}
                Err(e) => return Err(BindError::io("cannot create", path, e.into())),
            },
            // O_NOFOLLOW on a symlink fails with ELOOP (EMLINK on FreeBSD);
            // O_DIRECTORY on anything else that isn't a directory, ENOTDIR.
            Err(e @ (Errno::LOOP | Errno::MLINK | Errno::NOTDIR)) => {
                let st = fs::statat(base_fd, DIR_NAME, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(|e| BindError::io("cannot stat", path, e.into()))?;
                return Err(match file_type(&st) {
                    FileType::Symlink => BindError::Symlink {
                        path: path.to_owned(),
                    },
                    FileType::Directory => BindError::io("cannot open", path, e.into()),
                    _ => BindError::NotADirectory {
                        path: path.to_owned(),
                    },
                });
            }
            Err(e) => return Err(BindError::io("cannot open", path, e.into())),
        }
    }
    Err(BindError::io(
        "kept changing while opening",
        path,
        std::io::Error::from(std::io::ErrorKind::Interrupted),
    ))
}
