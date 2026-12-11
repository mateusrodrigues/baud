//! The devices the network listener trusts: the authorized_devices file,
//! loaded at start and re-read when it changes.
//!
//! Loading fails closed. The file must be a regular file owned by the
//! server's user that nobody else can write to (as sshd's StrictModes
//! checks authorized_keys), and at most [`MAX_FILE_LEN`] bytes. A line with
//! any error grants nothing (the parser's rule); the errors are logged with
//! their line numbers. At start a file that can't be read stops the
//! listener from starting; later, a file that can't be read or fails the
//! checks (deleted, made world-writable) leaves the table empty, so nobody
//! gets in until it is fixed.
//!
//! Changes are found by polling the file's metadata (device, inode, size,
//! modification and change times, mode, owner), so an in-place edit and a
//! rename over the file both count.

use std::collections::HashMap;
use std::fmt;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use baud_auth::PublicKey;
use baud_transport::{DeviceLookup, Reject};

use super::{Device, NetworkStats};
use crate::daemon::log;

/// The largest authorized_devices file read: 256 lines of the longest kind.
pub const MAX_FILE_LEN: u64 = 1 << 20;

/// Why authorized_devices couldn't be loaded.
#[derive(Debug)]
pub enum LoadError {
    Io(io::Error),
    /// The file is unsafe to trust, or not a file.
    Unsafe(String),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Unsafe(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for LoadError {}

type Table = HashMap<PublicKey, Device>;

/// What identifies one version of the file, for noticing changes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    mode: u32,
    uid: u32,
}

impl Stamp {
    fn of(m: &Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
            mode: m.mode(),
            uid: m.uid(),
        }
    }
}

/// The trusted devices, shared by the TLS verifier, the per-connection
/// re-check and the reload task.
pub struct Devices {
    path: PathBuf,
    table: RwLock<Arc<Table>>,
    /// The file as it was at the last load or attempt (`None`: missing),
    /// so an unchanged file, readable or not, isn't read again.
    seen: Mutex<Option<Stamp>>,
    stats: Arc<NetworkStats>,
    open: Mutex<HashMap<u64, OpenConn>>,
    next: AtomicU64,
}

struct OpenConn {
    device: Device,
    close: Box<dyn Fn() + Send + Sync>,
}

impl fmt::Debug for Devices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Devices")
            .field("path", &self.path)
            .field("devices", &self.read().len())
            .finish_non_exhaustive()
    }
}

impl Devices {
    /// Loads `path`. Fails if it can't be read or isn't safe to trust; a
    /// file with no valid lines loads, and lets nobody in.
    pub fn open(path: &Path, stats: Arc<NetworkStats>) -> Result<Self, LoadError> {
        let (table, stamp) = load(path)?;
        if table.is_empty() {
            log(format_args!(
                "{} lists no valid device: every network connection will be refused",
                path.display()
            ));
        }
        Ok(Self {
            path: path.to_owned(),
            table: RwLock::new(Arc::new(table)),
            seen: Mutex::new(Some(stamp)),
            stats,
            open: Mutex::new(HashMap::new()),
            next: AtomicU64::new(0),
        })
    }

    fn read(&self) -> Arc<Table> {
        Arc::clone(&self.table.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// The device `key` belongs to, if it is trusted now.
    pub fn get(&self, key: &PublicKey) -> Option<Device> {
        self.read().get(key).cloned()
    }

    /// How many devices are trusted now.
    pub fn len(&self) -> usize {
        self.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Re-reads the file if it changed since the last load or attempt
    /// (appeared, disappeared or was modified), then closes the open
    /// connections of devices that are gone or whose scope changed.
    /// Returns whether it reloaded.
    pub fn reload_if_changed(&self) -> bool {
        let now = std::fs::metadata(&self.path).ok().map(|m| Stamp::of(&m));
        {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            if *seen == now {
                return false;
            }
            *seen = now;
            let table = match load(&self.path) {
                Ok((table, loaded)) => {
                    *seen = Some(loaded);
                    log(format_args!(
                        "reloaded {}: {} trusted devices",
                        self.path.display(),
                        table.len()
                    ));
                    table
                }
                Err(e) => {
                    // Fail closed: nobody gets in until the file changes
                    // and loads.
                    log(format_args!(
                        "cannot reload {}: {e}; refusing every network connection until it is fixed",
                        self.path.display()
                    ));
                    Table::new()
                }
            };
            *self.table.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(table);
        }
        NetworkStats::bump(&self.stats.reloads);
        self.sweep();
        true
    }

    /// Records an open connection of `device`, closed with `close` if the
    /// device stops being trusted as it is. Register first and re-check
    /// after (see [`Registration::recheck`]), so a reload in between can't
    /// be missed.
    pub fn register(
        self: &Arc<Self>,
        device: Device,
        close: Box<dyn Fn() + Send + Sync>,
    ) -> Registration {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock_open().insert(id, OpenConn { device, close });
        Registration {
            devices: Arc::clone(self),
            id,
        }
    }

    fn lock_open(&self) -> std::sync::MutexGuard<'_, HashMap<u64, OpenConn>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Closes every open connection whose device isn't trusted as it was.
    fn sweep(&self) {
        let table = self.read();
        let mut open = self.lock_open();
        open.retain(|_, c| {
            let same = table
                .get(&c.device.key)
                .is_some_and(|d| d.scope == c.device.scope);
            if !same {
                log(format_args!(
                    "closing the connection of {:?}: no longer trusted with that scope",
                    c.device
                ));
                (c.close)();
                NetworkStats::bump(&self.stats.closed_by_reload);
            }
            same
        });
    }
}

impl DeviceLookup for Devices {
    fn is_authorized(&self, key: &PublicKey) -> bool {
        self.read().contains_key(key)
    }

    fn refused(&self, _reject: &Reject) {
        NetworkStats::bump(&self.stats.refused_by_verifier);
    }
}

/// An open connection in [`Devices`]' registry, removed on drop.
pub struct Registration {
    devices: Arc<Devices>,
    id: u64,
}

impl Registration {
    /// Whether the connection's device is still trusted with the scope it
    /// registered with.
    pub fn recheck(&self) -> bool {
        let open = self.devices.lock_open();
        let Some(c) = open.get(&self.id) else {
            // The sweep closed it already.
            return false;
        };
        self.devices
            .get(&c.device.key)
            .is_some_and(|d| d.scope == c.device.scope)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.devices.lock_open().remove(&self.id);
    }
}

/// Reads and parses the file, after checking it is safe to trust.
fn load(path: &Path) -> Result<(Table, Stamp), LoadError> {
    // Non-blocking, so a FIFO put in its place can't hang the open: the
    // check below refuses anything but a regular file, which reads the same
    // either way.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(LoadError::Io)?;
    // The checks run on the open file, so a swap after them can't matter.
    let meta = file.metadata().map_err(LoadError::Io)?;
    check_safe(path, &meta)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_LEN + 1)
        .read_to_end(&mut bytes)
        .map_err(LoadError::Io)?;
    if bytes.len() as u64 > MAX_FILE_LEN {
        return Err(LoadError::Unsafe(format!(
            "{} is longer than {MAX_FILE_LEN} bytes",
            path.display()
        )));
    }
    let parsed = baud_auth::authorized_devices::parse(&bytes);
    for e in &parsed.errors {
        log(format_args!(
            "{}: {e} (the line grants nothing)",
            path.display()
        ));
    }
    let table = parsed
        .entries
        .into_iter()
        .map(|e| {
            let device = Device {
                key: e.key.clone(),
                label: e.label.as_str().to_owned(),
                scope: e.scope,
            };
            (e.key, device)
        })
        .collect();
    Ok((table, Stamp::of(&meta)))
}

fn check_safe(path: &Path, meta: &Metadata) -> Result<(), LoadError> {
    if !meta.is_file() {
        return Err(LoadError::Unsafe(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let euid = rustix::process::geteuid().as_raw();
    if meta.uid() != euid {
        return Err(LoadError::Unsafe(format!(
            "{} is owned by uid {}, not by the server's user (uid {euid})",
            path.display(),
            meta.uid()
        )));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(LoadError::Unsafe(format!(
            "{} can be written by other users (mode {:o}); run chmod go-w on it",
            path.display(),
            meta.mode() & 0o7777
        )));
    }
    Ok(())
}
