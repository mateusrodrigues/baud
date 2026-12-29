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
//!
//! The `devices.*` methods change the file through [`Devices::add`],
//! [`Devices::revoke`] and [`Devices::set_scope`]: each reads the file,
//! changes the one device's lines (`baud_auth::authorized_devices::edit`),
//! writes the result next to it and renames it into place, then loads it
//! and closes the connections it no longer allows, all before it returns.
//! So a revoked device is cut off as soon as the call is answered, without
//! waiting for the next poll. Edits and reloads take turns: a poll can't
//! slip in between an edit and its sweep. Just before the rename, a call
//! checks that nobody changed the file since it read it, and starts again
//! from the new file if someone did, so a hand edit made meanwhile is kept
//! (unless it lands in the instant between that check and the rename).

use std::collections::HashMap;
use std::fmt;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use baud_auth::authorized_devices::edit::{self, EditError};
use baud_auth::{Entry, Fingerprint, PublicKey, Scope};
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

/// Why a change to the file wasn't made.
#[derive(Debug)]
pub enum ChangeError {
    /// The file couldn't be read, or isn't safe to trust.
    Load(LoadError),
    /// The change doesn't apply: the key is already there, or isn't.
    Edit(EditError),
    /// The new file couldn't be written.
    Write(io::Error),
    /// The file kept changing under the edit.
    Busy,
}

impl fmt::Display for ChangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(e) => e.fmt(f),
            Self::Edit(e) => e.fmt(f),
            Self::Write(e) => write!(f, "cannot write the new file: {e}"),
            Self::Busy => f.write_str("the file kept changing; try again"),
        }
    }
}

impl std::error::Error for ChangeError {}

/// Why a device target matched no single device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindError {
    NotFound,
    /// A label several devices share: their fingerprints.
    Ambiguous(Vec<Fingerprint>),
}

/// A trusted device as the file lists it, and its open connections.
#[derive(Clone, Debug)]
pub struct Listed {
    pub entry: Entry,
    pub connections: u32,
}

type Table = HashMap<PublicKey, Device>;

/// The file as last loaded.
#[derive(Default)]
struct Loaded {
    table: Table,
    /// The valid entries, in file order.
    entries: Vec<Entry>,
}

/// How many times an edit starts again when the file changes under it.
const EDIT_ATTEMPTS: usize = 3;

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
    loaded: RwLock<Arc<Loaded>>,
    /// The file as it was at the last load or attempt (`None`: missing),
    /// so an unchanged file, readable or not, isn't read again. Held for
    /// a whole reload or edit, sweep included, so they take turns.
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
            .field("devices", &self.len())
            .finish_non_exhaustive()
    }
}

impl Devices {
    /// Loads `path`. Fails if it can't be read or isn't safe to trust; a
    /// file with no valid lines loads, and lets nobody in.
    pub fn open(path: &Path, stats: Arc<NetworkStats>) -> Result<Self, LoadError> {
        let (loaded, stamp) = load(path)?;
        if loaded.table.is_empty() {
            log(format_args!(
                "{} lists no valid device: every network connection will be refused until one is \
                 added (`baud pair`)",
                path.display()
            ));
        }
        Ok(Self {
            path: path.to_owned(),
            loaded: RwLock::new(Arc::new(loaded)),
            seen: Mutex::new(Some(stamp)),
            stats,
            open: Mutex::new(HashMap::new()),
            next: AtomicU64::new(0),
        })
    }

    fn loaded(&self) -> Arc<Loaded> {
        Arc::clone(&self.loaded.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// The device `key` belongs to, if it is trusted now.
    pub fn get(&self, key: &PublicKey) -> Option<Device> {
        self.loaded().table.get(key).cloned()
    }

    /// How many devices are trusted now.
    pub fn len(&self) -> usize {
        self.loaded().table.len()
    }

    /// Every trusted device, in file order, with its open connections.
    pub fn list(&self) -> Vec<Listed> {
        let loaded = self.loaded();
        let open = self.lock_open();
        loaded
            .entries
            .iter()
            .map(|e| Listed {
                entry: e.clone(),
                connections: count(&open, &e.key),
            })
            .collect()
    }

    /// The open connections of the device with `key`.
    pub fn connections(&self, key: &PublicKey) -> u32 {
        count(&self.lock_open(), key)
    }

    /// The trusted device `target` names: its key's fingerprint, or else
    /// its label if no other device has it. A fingerprint wins over a
    /// label that happens to be the same text (a label may look like a
    /// fingerprint), so a device can always be named by its fingerprint.
    pub fn find(&self, target: &str) -> Result<Entry, FindError> {
        let loaded = self.loaded();
        if let Ok(fp) = target.parse::<Fingerprint>()
            && let Some(entry) = loaded.entries.iter().find(|e| e.key.fingerprint() == fp)
        {
            return Ok(entry.clone());
        }
        let found: Vec<&Entry> = loaded
            .entries
            .iter()
            .filter(|e| e.label == target)
            .collect();
        match found[..] {
            [] => Err(FindError::NotFound),
            [one] => Ok(one.clone()),
            _ => Err(FindError::Ambiguous(
                found.iter().map(|e| e.key.fingerprint()).collect(),
            )),
        }
    }

    /// The valid entry of the device with `key`.
    pub fn entry(&self, key: &PublicKey) -> Option<Entry> {
        self.loaded()
            .entries
            .iter()
            .find(|e| e.key == *key)
            .cloned()
    }

    /// Trusts a device that paired. One that is trusted already gets the
    /// new scope (its connections are closed if that changes it) and keeps
    /// its label and the rest of its line. Returns its entry as it is now.
    pub fn enroll(&self, entry: Entry) -> Result<Entry, ChangeError> {
        let Some(mut known) = self.entry(&entry.key) else {
            self.add(&entry)?;
            return Ok(entry);
        };
        self.set_scope(&known.key, entry.scope)?;
        known.scope = entry.scope;
        Ok(known)
    }

    /// Trusts `entry`'s key, appending its line to the file. A key the
    /// file already mentions is refused.
    pub fn add(&self, entry: &Entry) -> Result<(), ChangeError> {
        self.change(|bytes| edit::add(bytes, entry)).map(drop)
    }

    /// Stops trusting `key`: every line that mentions it goes, and its
    /// open connections are closed. Returns how many were.
    pub fn revoke(&self, key: &PublicKey) -> Result<usize, ChangeError> {
        let closed = self.change(|bytes| edit::remove(bytes, key))?;
        Ok(closed.iter().filter(|d| d.key == *key).count())
    }

    /// Gives `key` a new scope, and closes its open connections (they
    /// reconnect with it). The scope it has already changes nothing.
    /// Returns how many connections were closed.
    pub fn set_scope(&self, key: &PublicKey, scope: Scope) -> Result<usize, ChangeError> {
        if self.get(key).is_some_and(|d| d.scope == scope) {
            return Ok(0);
        }
        let closed = self.change(|bytes| edit::set_scope(bytes, key, scope))?;
        Ok(closed.iter().filter(|d| d.key == *key).count())
    }

    /// Applies `edit` to the file, writes the result in its place, loads
    /// it and closes what it no longer allows; returns the devices whose
    /// connections were closed.
    fn change(
        &self,
        edit: impl Fn(&[u8]) -> Result<Vec<u8>, EditError>,
    ) -> Result<Vec<Device>, ChangeError> {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        // The file itself, so a symlinked authorized_devices stays a link.
        let path =
            std::fs::canonicalize(&self.path).map_err(|e| ChangeError::Load(LoadError::Io(e)))?;
        for _ in 0..EDIT_ATTEMPTS {
            let (bytes, meta) = read(&path).map_err(ChangeError::Load)?;
            let new = edit(&bytes).map_err(ChangeError::Edit)?;
            if new.len() as u64 > MAX_FILE_LEN {
                return Err(ChangeError::Load(LoadError::Unsafe(format!(
                    "{} would be longer than {MAX_FILE_LEN} bytes",
                    path.display()
                ))));
            }
            // Group and others keep read access if they had it; never write.
            let mode = meta.mode() & 0o644;
            let tmp = write_temp(&path, &new, mode).map_err(ChangeError::Write)?;
            // Changed since it was read (a hand edit)? Start again from it.
            let now = std::fs::metadata(&path).ok().map(|m| Stamp::of(&m));
            if now != Some(Stamp::of(&meta)) {
                let _ = std::fs::remove_file(&tmp);
                continue;
            }
            let renamed = std::fs::rename(&tmp, &path);
            if let Err(e) = renamed {
                let _ = std::fs::remove_file(&tmp);
                return Err(ChangeError::Write(e));
            }
            // The file is in place: apply it even if the sync fails.
            let synced = sync_dir(&path);
            let closed = self.reload_locked(&mut seen);
            synced.map_err(ChangeError::Write)?;
            return Ok(closed);
        }
        Err(ChangeError::Busy)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Re-reads the file if it changed since the last load or attempt
    /// (appeared, disappeared or was modified), then closes the open
    /// connections of devices that are gone or whose scope changed.
    /// Returns whether it reloaded.
    pub fn reload_if_changed(&self) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let now = std::fs::metadata(&self.path).ok().map(|m| Stamp::of(&m));
        if *seen == now {
            return false;
        }
        *seen = now;
        self.reload_locked(&mut seen);
        true
    }

    /// Loads the file, makes it the table and sweeps; returns the devices
    /// whose connections were closed. The caller holds `seen`.
    fn reload_locked(&self, seen: &mut Option<Stamp>) -> Vec<Device> {
        let loaded = match load(&self.path) {
            Ok((loaded, stamp)) => {
                *seen = Some(stamp);
                log(format_args!(
                    "reloaded {}: {} trusted devices",
                    self.path.display(),
                    loaded.table.len()
                ));
                loaded
            }
            Err(e) => {
                // Fail closed: nobody gets in until the file changes and
                // loads.
                log(format_args!(
                    "cannot reload {}: {e}; refusing every network connection until it is fixed",
                    self.path.display()
                ));
                Loaded::default()
            }
        };
        *self.loaded.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(loaded);
        NetworkStats::bump(&self.stats.reloads);
        self.sweep()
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

    fn lock_open(&self) -> MutexGuard<'_, HashMap<u64, OpenConn>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Closes every open connection whose device isn't trusted as it was;
    /// returns their devices.
    fn sweep(&self) -> Vec<Device> {
        let loaded = self.loaded();
        let mut closed = Vec::new();
        self.lock_open().retain(|_, c| {
            let same = loaded
                .table
                .get(&c.device.key)
                .is_some_and(|d| d.scope == c.device.scope);
            if !same {
                log(format_args!(
                    "closing the connection of {:?}: no longer trusted with that scope",
                    c.device
                ));
                (c.close)();
                NetworkStats::bump(&self.stats.closed_by_reload);
                closed.push(c.device.clone());
            }
            same
        });
        closed
    }
}

impl DeviceLookup for Devices {
    fn is_authorized(&self, key: &PublicKey) -> bool {
        self.loaded().table.contains_key(key)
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

fn count(open: &HashMap<u64, OpenConn>, key: &PublicKey) -> u32 {
    let n = open.values().filter(|c| c.device.key == *key).count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Creates an empty authorized_devices at `path`, and its directory, if
/// there is nothing there: it trusts nobody, and pairing can add to it.
/// Returns whether it did.
pub fn create_empty(path: &Path) -> io::Result<bool> {
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
    match created {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// Reads the file, after checking it is safe to trust.
fn read(path: &Path) -> Result<(Vec<u8>, Metadata), LoadError> {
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
    Ok((bytes, meta))
}

/// Reads and parses the file.
fn load(path: &Path) -> Result<(Loaded, Stamp), LoadError> {
    let (bytes, meta) = read(path)?;
    let parsed = baud_auth::authorized_devices::parse(&bytes);
    for e in &parsed.errors {
        log(format_args!(
            "{}: {e} (the line grants nothing)",
            path.display()
        ));
    }
    let table = parsed
        .entries
        .iter()
        .map(|e| {
            let device = Device {
                key: e.key.clone(),
                label: e.label.as_str().to_owned(),
                scope: e.scope,
            };
            (e.key.clone(), device)
        })
        .collect();
    let loaded = Loaded {
        table,
        entries: parsed.entries,
    };
    Ok((loaded, Stamp::of(&meta)))
}

/// Writes `bytes` to a new file next to `path`, synced, with `mode`;
/// returns its path.
fn write_temp(path: &Path, bytes: &[u8], mode: u32) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file path"))?;
    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix).map_err(|e| io::Error::other(format!("no randomness: {e}")))?;
    let mut tmp_name = name.to_os_string();
    tmp_name.push(format!(".tmp.{:016x}", u64::from_le_bytes(suffix)));
    let tmp = path.with_file_name(tmp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

fn sync_dir(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => File::open(dir)?.sync_all(),
        _ => Ok(()),
    }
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
