//! The local listener: a Unix socket in `$XDG_RUNTIME_DIR/baud/` that only
//! the server's own user can use.
//!
//! [`Listener::bind`] sets up the socket and refuses to start on anything it
//! can't trust:
//!
//! - The runtime directory (`$XDG_RUNTIME_DIR`) is resolved to its canonical
//!   path and must belong to the server's uid, with no group or other write
//!   bit. Every directory above it must be owned by root or the server's uid
//!   and, if others can write to it, be sticky (like `/tmp`), so no other
//!   user can redirect the path the socket is bound and probed through.
//! - `baud/` inside it is created with mode 0700, or, if it exists, must be a
//!   real directory (not a symlink) owned by the server's uid with mode 0700.
//!   It is opened with `O_NOFOLLOW` and checked with `fstat` on the open
//!   descriptor, so the checks and the use can't be split by a rename.
//! - An exclusive `flock` on `<name>.lock` marks a live server. A second
//!   server fails with [`BindError::AlreadyRunning`] instead of touching the
//!   socket.
//! - A socket left by a server that died is removed only after a connect to
//!   it is refused; one that answers means another server is live. Anything
//!   that isn't a socket is left alone and refused.
//! - The socket is set to mode 0600 once bound.
//!
//! [`Listener::accept`] reads each peer's credentials from the kernel
//! (`SO_PEERCRED` on Linux, `getpeereid` on macOS and the BSDs) and closes
//! the connection unless the peer's uid is the server's own. That holds for
//! root too: a server run by a user doesn't accept root, and a server run as
//! root accepts only root. [`Listener::serve`] hands each accepted
//! connection to a [`Handler`]; what is spoken over it is up to the handler.
//!
//! Dropping the [`Listener`] removes the socket and releases the lock.
//!
//! Under socket activation (a systemd `.socket` unit),
//! [`Listener::from_activated`] takes over the socket the service manager
//! bound instead: the same directory checks and lock, plus checks that the
//! inherited descriptor is a listening Unix stream socket at the path above
//! (never a network socket). That socket belongs to the service manager, so
//! dropping the listener leaves it in place. See [`activation`].
//!
//! ```no_run
//! use std::ops::ControlFlow;
//! use baud_server::listener::{Listener, ListenerConfig};
//!
//! let listener = Listener::bind(&ListenerConfig::from_env()?)?;
//! listener.serve(&mut |conn: baud_server::listener::Connection| {
//!     println!("client pid {:?}", conn.peer().pid);
//!     ControlFlow::Continue(())
//! })?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub mod activation;
mod error;
mod peer;
mod runtime_dir;

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::ops::ControlFlow;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use baud_proto::local;
use rustix::fs::{self as rfs, AtFlags, FileType, FlockOperation, Mode, OFlags};
use rustix::io::Errno;
use rustix::net::{self as rnet, AddressFamily, SocketAddrUnix, SocketType};

pub use baud_proto::local::DIR_NAME;
pub use error::BindError;
pub use peer::PeerCredentials;
use runtime_dir::{RuntimeDir, file_type, mode_bits};

/// The default server name: the socket is `default.sock`.
pub const DEFAULT_NAME: &str = local::DEFAULT_SERVER;

/// Longest socket path `sockaddr_un` holds, including the trailing NUL.
#[cfg(any(target_os = "linux", target_os = "android"))]
const SUN_PATH_MAX: usize = 108;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SUN_PATH_MAX: usize = 104;

/// Where the listener goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerConfig {
    runtime_dir: PathBuf,
    name: String,
}

impl ListenerConfig {
    /// A listener under `runtime_dir` (normally `$XDG_RUNTIME_DIR`), named
    /// [`DEFAULT_NAME`].
    pub fn new(runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            runtime_dir: runtime_dir.into(),
            name: DEFAULT_NAME.to_owned(),
        }
    }

    /// A listener under `$XDG_RUNTIME_DIR`. Fails if it is unset, empty or
    /// relative (the spec says to ignore a relative value).
    pub fn from_env() -> Result<Self, BindError> {
        Self::from_runtime_dir_var(std::env::var_os(local::RUNTIME_DIR_VAR))
    }

    fn from_runtime_dir_var(value: Option<OsString>) -> Result<Self, BindError> {
        local::runtime_dir_from(value)
            .map(Self::new)
            .ok_or(BindError::NoRuntimeDir)
    }

    /// Names the server, so several can run side by side: the socket is
    /// `<name>.sock` and the lock `<name>.lock`.
    ///
    /// # Panics
    ///
    /// If `name` is empty, starts with a dot, or holds a `/` or a NUL.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        assert!(
            !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\0']),
            "invalid server name {name:?}"
        );
        self.name = name;
        self
    }

    /// The runtime directory the `baud` directory goes in.
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    /// Where the socket will be: `<runtime dir>/baud/<name>.sock`.
    pub fn socket_path(&self) -> PathBuf {
        local::socket_path(&self.runtime_dir, &self.name)
    }
}

/// The bound, checked local socket.
pub struct Listener {
    inner: UnixListener,
    dir: RuntimeDir,
    socket_name: String,
    path: PathBuf,
    /// Held with an exclusive `flock` for the listener's life.
    _lock: OwnedFd,
    /// The only uid let in.
    allowed_uid: u32,
    /// Whether dropping the listener removes the socket: false for one a
    /// service manager bound, which keeps listening on it.
    owns_socket: bool,
}

impl fmt::Debug for Listener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listener")
            .field("path", &self.path)
            .field("allowed_uid", &self.allowed_uid)
            .finish_non_exhaustive()
    }
}

impl Listener {
    /// Creates the runtime directory if needed, checks it, and binds the
    /// socket. See the [module docs](self) for every check.
    pub fn bind(config: &ListenerConfig) -> Result<Self, BindError> {
        let uid = rustix::process::geteuid().as_raw();
        let dir = runtime_dir::open(&config.runtime_dir, uid)?;
        let socket_name = format!("{}.sock", config.name);
        let lock_name = format!("{}.lock", config.name);
        let path = dir.path.join(&socket_name);
        if path.as_os_str().len() >= SUN_PATH_MAX {
            return Err(BindError::PathTooLong {
                path,
                max: SUN_PATH_MAX - 1,
            });
        }

        let lock = take_lock(&dir, &lock_name, uid, &path)?;
        clear_stale_socket(&dir, &socket_name, &path, uid)?;

        let inner = UnixListener::bind(&path).map_err(|e| match e.kind() {
            io::ErrorKind::AddrInUse => BindError::AlreadyRunning { path: path.clone() },
            _ => BindError::io("cannot bind", &path, e),
        })?;
        // From here on, dropping `listener` unlinks the socket by name in the
        // directory we hold, so every early return cleans up.
        let listener = Self {
            inner,
            dir,
            socket_name,
            path,
            _lock: lock,
            allowed_uid: uid,
            owns_socket: true,
        };
        listener.check_bound(uid)?;
        Ok(listener)
    }

    /// Takes over a socket a service manager bound and passed in (see
    /// [`activation`]), instead of binding one.
    ///
    /// The runtime directory gets the same checks as in [`bind`](Self::bind)
    /// and the same lock is taken, so a server started by hand and one
    /// started by the service manager can't both run. Then `fd` must be a
    /// listening Unix stream socket bound at
    /// [`config.socket_path()`](ListenerConfig::socket_path) (directly or
    /// through a symlink to the runtime directory), owned by the server's
    /// uid. Its mode is set to 0600 and it is marked close-on-exec. Anything else, a network socket above all, is refused with
    /// [`BindError::InheritedSocket`].
    pub fn from_activated(fd: OwnedFd, config: &ListenerConfig) -> Result<Self, BindError> {
        let uid = rustix::process::geteuid().as_raw();
        let dir = runtime_dir::open(&config.runtime_dir, uid)?;
        let socket_name = format!("{}.sock", config.name);
        let lock_name = format!("{}.lock", config.name);
        let path = dir.path.join(&socket_name);
        check_inherited(&fd, &path)?;
        // Programs started in panes must not inherit the socket, whoever
        // passed it in.
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)
            .map_err(|e| BindError::io("cannot set close-on-exec on", &path, e.into()))?;
        let lock = take_lock(&dir, &lock_name, uid, &path)?;
        let listener = Self {
            inner: UnixListener::from(fd),
            dir,
            socket_name,
            path,
            _lock: lock,
            allowed_uid: uid,
            owns_socket: false,
        };
        listener.check_bound(uid)?;
        Ok(listener)
    }

    /// Checks the socket landed in the directory we checked, and sets its
    /// mode to 0600.
    fn check_bound(&self, uid: u32) -> Result<(), BindError> {
        let dir = &self.dir;
        // `bind` takes a path, so make sure the path still names the
        // directory we hold. Only our uid can rename entries in the runtime
        // directory, so this is a guard against our own mistakes more than
        // against attackers.
        let held =
            rfs::fstat(&dir.fd).map_err(|e| BindError::io("cannot stat", &dir.path, e.into()))?;
        let named = rfs::statat(rfs::CWD, &dir.path, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| BindError::io("cannot stat", &dir.path, e.into()))?;
        if (held.st_dev, held.st_ino) != (named.st_dev, named.st_ino) {
            return Err(BindError::UnsafeRuntimeDir {
                path: dir.path.clone(),
                reason: "it was replaced while the socket was being bound".into(),
            });
        }

        rfs::chmodat(
            &dir.fd,
            &self.socket_name,
            Mode::from_raw_mode(0o600),
            AtFlags::empty(),
        )
        .map_err(|e| BindError::io("cannot set mode on", &self.path, e.into()))?;
        let st = rfs::statat(&dir.fd, &self.socket_name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| BindError::io("cannot stat", &self.path, e.into()))?;
        if file_type(&st) != FileType::Socket {
            return Err(BindError::NotASocket {
                path: self.path.clone(),
            });
        }
        if st.st_uid != uid {
            return Err(BindError::WrongOwner {
                path: self.path.clone(),
                owner: st.st_uid,
                expected: uid,
            });
        }
        Ok(())
    }

    /// Path of the socket.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The only uid this listener lets in: the server's effective uid.
    pub fn allowed_uid(&self) -> u32 {
        self.allowed_uid
    }

    /// Waits for the next connection and checks its peer.
    ///
    /// A peer whose uid isn't [`allowed_uid`](Self::allowed_uid), or whose
    /// credentials can't be read, is disconnected and reported as
    /// [`AcceptError::Rejected`]; keep accepting after that.
    pub fn accept(&self) -> Result<Connection, AcceptError> {
        let (stream, _) = self.inner.accept().map_err(AcceptError::Io)?;
        let peer = match PeerCredentials::of(&stream) {
            Ok(peer) => peer,
            Err(e) => return Err(AcceptError::Rejected(Rejection::NoCredentials(e))),
        };
        authorize(peer, self.allowed_uid).map_err(AcceptError::Rejected)?;
        Ok(Connection { stream, peer })
    }

    /// Accepts connections and hands each one that passes the peer check
    /// to `handler`, until the handler returns [`ControlFlow::Break`] or
    /// `accept` fails with an error other than an aborted or interrupted
    /// connection.
    ///
    /// The handler runs on this thread, so it should hand the connection
    /// off (to a thread, a channel or an event loop) rather than serve it
    /// in place.
    pub fn serve<H: Handler + ?Sized>(&self, handler: &mut H) -> io::Result<()> {
        loop {
            let flow = match self.accept() {
                Ok(conn) => handler.connected(conn),
                Err(AcceptError::Rejected(rejection)) => handler.rejected(&rejection),
                Err(AcceptError::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted
                    ) =>
                {
                    ControlFlow::Continue(())
                }
                Err(AcceptError::Io(e)) => return Err(e),
            };
            if flow.is_break() {
                return Ok(());
            }
        }
    }

    /// Switches the socket between blocking and non-blocking `accept`, for
    /// callers that poll it from an event loop.
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.inner.set_nonblocking(nonblocking)
    }

    #[cfg(test)]
    pub(crate) fn set_allowed_uid_for_test(&mut self, uid: u32) {
        self.allowed_uid = uid;
    }
}

impl AsFd for Listener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.inner.as_fd()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if !self.owns_socket {
            return;
        }
        // We still hold the lock, so whatever socket has this name in the
        // directory we hold is ours. Best effort: nothing to do on failure.
        let _ = rfs::unlinkat(&self.dir.fd, &self.socket_name, AtFlags::empty());
    }
}

/// Checks that an inherited descriptor is a listening Unix stream socket
/// bound at `path`.
fn check_inherited(fd: &OwnedFd, path: &Path) -> Result<(), BindError> {
    let refuse = |reason: String| BindError::InheritedSocket { reason };
    let st = rfs::fstat(fd).map_err(|e| refuse(format!("cannot stat it: {e}")))?;
    if file_type(&st) != FileType::Socket {
        return Err(refuse("it is not a socket".into()));
    }
    let addr = rnet::getsockname(fd).map_err(|e| refuse(format!("getsockname failed: {e}")))?;
    let family = addr.address_family();
    if family != AddressFamily::UNIX {
        // The local listener trusts peer credentials only; a socket other
        // machines could reach would be a network listener without key
        // authentication.
        return Err(refuse(format!(
            "it is not a Unix socket (address family {}); baud-server only takes \
             over its local socket, never a network one",
            family.as_raw()
        )));
    }
    let ty = rnet::sockopt::socket_type(fd).map_err(|e| refuse(format!("SO_TYPE failed: {e}")))?;
    if ty != SocketType::STREAM {
        return Err(refuse("it is not a stream socket (ListenStream=)".into()));
    }
    // Apple platforms don't implement SO_ACCEPTCONN; there, a socket that
    // isn't listening fails at the first accept instead.
    #[cfg(not(target_vendor = "apple"))]
    if !rnet::sockopt::socket_acceptconn(fd)
        .map_err(|e| refuse(format!("SO_ACCEPTCONN failed: {e}")))?
    {
        return Err(refuse("it is not listening".into()));
    }
    let local = UnixListener::from(fd.try_clone().map_err(|e| refuse(e.to_string()))?)
        .local_addr()
        .map_err(|e| refuse(format!("cannot read its address: {e}")))?;
    // `path` is under the canonical runtime directory, while the address is
    // the path the manager bound through, which may cross a symlink (a
    // `/var/run` that points at `/run`, say). Same name in a directory that
    // resolves to ours is a match; `check_bound` then checks the entry
    // through the directory we hold.
    let matches = |bound: &Path| {
        bound == path
            || (bound.is_absolute()
                && bound.file_name() == path.file_name()
                && bound
                    .parent()
                    .and_then(|dir| std::fs::canonicalize(dir).ok())
                    .as_deref()
                    == path.parent())
    };
    match local.as_pathname() {
        Some(bound) if matches(bound) => Ok(()),
        Some(bound) => Err(refuse(format!(
            "it is bound at {}, but this server's socket is {}; \
             fix ListenStream= or the server's --name and --runtime-dir",
            bound.display(),
            path.display()
        ))),
        None => Err(refuse(format!(
            "it has no path (unnamed or abstract); it must be bound at {}",
            path.display()
        ))),
    }
}

/// Takes the exclusive lock that marks a live server.
fn take_lock(
    dir: &RuntimeDir,
    lock_name: &str,
    uid: u32,
    socket: &Path,
) -> Result<OwnedFd, BindError> {
    let lock_path = dir.path.join(lock_name);
    let lock = rfs::openat(
        &dir.fd,
        lock_name,
        // Read-only is enough for flock, and still opens a file that a
        // umask masking owner bits created as 0400.
        // NONBLOCK so a FIFO planted here fails the type check below
        // instead of blocking the open; it doesn't change flock on a file.
        OFlags::CREATE | OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|e| match e {
        Errno::LOOP | Errno::MLINK => BindError::Symlink {
            path: lock_path.clone(),
        },
        e => BindError::io("cannot open lock file", &lock_path, e.into()),
    })?;
    let st = rfs::fstat(&lock).map_err(|e| BindError::io("cannot stat", &lock_path, e.into()))?;
    if st.st_uid != uid {
        return Err(BindError::WrongOwner {
            path: lock_path,
            owner: st.st_uid,
            expected: uid,
        });
    }
    if file_type(&st) == FileType::RegularFile
        && mode_bits(&st) & 0o077 == 0
        && mode_bits(&st) != 0o600
    {
        // Created under a umask that masked owner bits; restore 0600 so
        // the next server can open it.
        rfs::fchmod(&lock, Mode::from_raw_mode(0o600))
            .map_err(|e| BindError::io("cannot set mode on", &lock_path, e.into()))?;
    }
    if file_type(&st) != FileType::RegularFile || mode_bits(&st) & 0o077 != 0 {
        // The directory is ours and 0700, so this is our own mess; still,
        // don't lock something odd.
        return Err(BindError::io(
            "lock file is not a private regular file:",
            &lock_path,
            io::Error::from(io::ErrorKind::InvalidData),
        ));
    }
    match rfs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(lock),
        Err(Errno::WOULDBLOCK) => Err(BindError::AlreadyRunning {
            path: socket.to_owned(),
        }),
        Err(e) => Err(BindError::io("cannot lock", &lock_path, e.into())),
    }
}

/// Removes a socket left behind by a server that died, after making sure
/// nobody answers on it. Refuses anything that isn't a socket.
fn clear_stale_socket(
    dir: &RuntimeDir,
    name: &str,
    path: &Path,
    uid: u32,
) -> Result<(), BindError> {
    let st = match rfs::statat(&dir.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(BindError::io("cannot stat", path, e.into())),
    };
    match file_type(&st) {
        FileType::Socket => {}
        FileType::Symlink => {
            return Err(BindError::Symlink {
                path: path.to_owned(),
            });
        }
        _ => {
            return Err(BindError::NotASocket {
                path: path.to_owned(),
            });
        }
    }
    if st.st_uid != uid {
        return Err(BindError::WrongOwner {
            path: path.to_owned(),
            owner: st.st_uid,
            expected: uid,
        });
    }
    if is_live(path)? {
        // Someone serves on it without holding the lock (an older or
        // foreign server). Leave it be.
        return Err(BindError::AlreadyRunning {
            path: path.to_owned(),
        });
    }
    match rfs::unlinkat(&dir.fd, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(BindError::io("cannot remove stale socket", path, e.into())),
    }
}

/// Whether something accepts connections on the socket at `path`. Uses a
/// non-blocking connect so a server that is alive but not accepting still
/// counts as alive, rather than hanging the probe.
fn is_live(path: &Path) -> Result<bool, BindError> {
    let addr =
        SocketAddrUnix::new(path).map_err(|e| BindError::io("bad socket path", path, e.into()))?;
    // Not `socket_with(.., NONBLOCK | CLOEXEC)`: macOS has neither flag.
    let probe = rnet::socket(AddressFamily::UNIX, SocketType::STREAM, None)
        .and_then(|fd| {
            rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
            rustix::io::ioctl_fionbio(&fd, true)?;
            Ok(fd)
        })
        .map_err(|e| BindError::io("cannot create probe socket for", path, e.into()))?;
    match rnet::connect(&probe, &addr) {
        Ok(()) | Err(Errno::AGAIN | Errno::INPROGRESS) => Ok(true),
        Err(Errno::CONNREFUSED | Errno::NOENT) => Ok(false),
        Err(e) => Err(BindError::io("cannot probe", path, e.into())),
    }
}

/// The peer check: same uid as the server, no exceptions.
fn authorize(peer: PeerCredentials, allowed_uid: u32) -> Result<(), Rejection> {
    if peer.uid == allowed_uid {
        Ok(())
    } else {
        Err(Rejection::WrongUid {
            peer,
            expected: allowed_uid,
        })
    }
}

/// An accepted connection from a peer running as the server's own uid.
#[derive(Debug)]
pub struct Connection {
    stream: UnixStream,
    peer: PeerCredentials,
}

impl Connection {
    /// The peer's credentials, read when it connected.
    pub fn peer(&self) -> PeerCredentials {
        self.peer
    }

    /// The stream, for reading and writing.
    pub fn stream(&self) -> &UnixStream {
        &self.stream
    }

    /// Splits into the stream and the peer's credentials.
    pub fn into_parts(self) -> (UnixStream, PeerCredentials) {
        (self.stream, self.peer)
    }
}

/// Why a connection was closed right after `accept`.
#[derive(Debug)]
#[non_exhaustive]
pub enum Rejection {
    /// The peer runs as another uid.
    WrongUid {
        peer: PeerCredentials,
        expected: u32,
    },
    /// The kernel wouldn't give the peer's credentials.
    NoCredentials(io::Error),
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongUid { peer, expected } => {
                write!(
                    f,
                    "peer uid {} is not the server's uid {expected}",
                    peer.uid
                )?;
                if let Some(pid) = peer.pid {
                    write!(f, " (pid {pid})")?;
                }
                Ok(())
            }
            Self::NoCredentials(e) => write!(f, "cannot read peer credentials: {e}"),
        }
    }
}

/// Why [`Listener::accept`] returned no connection.
#[derive(Debug)]
pub enum AcceptError {
    /// A peer connected and was turned away. The listener is fine.
    Rejected(Rejection),
    /// `accept` itself failed.
    Io(io::Error),
}

impl fmt::Display for AcceptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(r) => write!(f, "connection rejected: {r}"),
            Self::Io(e) => write!(f, "accept failed: {e}"),
        }
    }
}

impl std::error::Error for AcceptError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Rejected(Rejection::NoCredentials(e)) | Self::Io(e) => Some(e),
            Self::Rejected(_) => None,
        }
    }
}

/// Receives connections from [`Listener::serve`].
///
/// Implemented for closures `FnMut(Connection) -> ControlFlow<()>` and for
/// channel senders, which stop serving once the receiver is gone.
pub trait Handler {
    /// A peer passed the check. Return [`ControlFlow::Break`] to stop
    /// serving.
    fn connected(&mut self, conn: Connection) -> ControlFlow<()>;

    /// A peer was turned away (already disconnected). The default ignores
    /// it; override to log or audit.
    fn rejected(&mut self, rejection: &Rejection) -> ControlFlow<()> {
        let _ = rejection;
        ControlFlow::Continue(())
    }
}

impl<F: FnMut(Connection) -> ControlFlow<()>> Handler for F {
    fn connected(&mut self, conn: Connection) -> ControlFlow<()> {
        self(conn)
    }
}

impl Handler for mpsc::Sender<Connection> {
    fn connected(&mut self, conn: Connection) -> ControlFlow<()> {
        match self.send(conn) {
            Ok(()) => ControlFlow::Continue(()),
            Err(_) => ControlFlow::Break(()),
        }
    }
}

impl Handler for mpsc::SyncSender<Connection> {
    fn connected(&mut self, conn: Connection) -> ControlFlow<()> {
        match self.send(conn) {
            Ok(()) => ControlFlow::Continue(()),
            Err(_) => ControlFlow::Break(()),
        }
    }
}

/// Connects to a server's socket as a client, and checks that the server
/// runs as this process's own uid, so a socket planted by another user is
/// refused before anything is sent.
pub fn connect(path: impl AsRef<Path>) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    let uid = rustix::process::geteuid().as_raw();
    let server = PeerCredentials::of(&stream)?;
    if server.uid != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "server runs as uid {}, not as this user's uid {uid}",
                server.uid
            ),
        ));
    }
    Ok(stream)
}

#[cfg(test)]
mod tests;
