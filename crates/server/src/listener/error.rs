//! Errors from binding the local listener.

use std::fmt;
use std::io;
use std::path::PathBuf;

/// Why [`Listener::bind`](super::Listener::bind) refused to start.
///
/// Every variant but [`Io`](Self::Io) is a deliberate refusal: the server
/// found something it must not trust, and left it untouched.
#[derive(Debug)]
#[non_exhaustive]
pub enum BindError {
    /// `$XDG_RUNTIME_DIR` is unset, empty or not an absolute path.
    NoRuntimeDir,
    /// The runtime directory itself (`$XDG_RUNTIME_DIR`) isn't safe to build
    /// on: it isn't a directory, belongs to another user, or others can
    /// write to it.
    UnsafeRuntimeDir { path: PathBuf, reason: String },
    /// A path the server would use is a symbolic link.
    Symlink { path: PathBuf },
    /// The `baud` directory exists but isn't a directory.
    NotADirectory { path: PathBuf },
    /// A path the server would use belongs to another user.
    WrongOwner {
        path: PathBuf,
        owner: u32,
        expected: u32,
    },
    /// The `baud` directory grants access to group or others (mode isn't
    /// 0700 or stricter).
    LoosePermissions { path: PathBuf, mode: u32 },
    /// Something other than a socket sits where the socket goes. It is left
    /// alone rather than deleted.
    NotASocket { path: PathBuf },
    /// Another server already holds this socket.
    AlreadyRunning { path: PathBuf },
    /// The socket path doesn't fit in `sockaddr_un`.
    PathTooLong { path: PathBuf, max: usize },
    /// The socket a service manager passed in (socket activation) can't be
    /// used: it isn't a listening Unix stream socket at the server's path.
    InheritedSocket { reason: String },
    /// A system call failed.
    Io {
        context: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

impl BindError {
    pub(crate) fn io(context: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            context,
            path: path.into(),
            source,
        }
    }
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRuntimeDir => write!(
                f,
                "XDG_RUNTIME_DIR is not set to an absolute path; \
                 baud needs a per-user runtime directory for its socket"
            ),
            Self::UnsafeRuntimeDir { path, reason } => {
                write!(f, "refusing runtime directory {}: {reason}", path.display())
            }
            Self::Symlink { path } => {
                write!(f, "refusing {}: it is a symbolic link", path.display())
            }
            Self::NotADirectory { path } => {
                write!(f, "refusing {}: it is not a directory", path.display())
            }
            Self::WrongOwner {
                path,
                owner,
                expected,
            } => write!(
                f,
                "refusing {}: it is owned by uid {owner}, not by this server's uid {expected}",
                path.display()
            ),
            Self::LoosePermissions { path, mode } => write!(
                f,
                "refusing {}: mode {mode:04o} lets other users in; it must be 0700",
                path.display()
            ),
            Self::NotASocket { path } => write!(
                f,
                "refusing to start: {} exists and is not a socket; remove it by hand if it is not needed",
                path.display()
            ),
            Self::AlreadyRunning { path } => {
                write!(
                    f,
                    "a baud server is already listening on {}",
                    path.display()
                )
            }
            Self::PathTooLong { path, max } => write!(
                f,
                "socket path {} is longer than the {max} bytes a Unix socket address holds",
                path.display()
            ),
            Self::InheritedSocket { reason } => {
                write!(
                    f,
                    "refusing the socket passed by socket activation: {reason}"
                )
            }
            Self::Io {
                context,
                path,
                source,
            } => write!(f, "{context} {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for BindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
