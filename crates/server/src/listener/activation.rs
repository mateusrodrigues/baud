//! Socket activation: taking over a listening socket that a service manager
//! (systemd's `.socket` units) bound and passed in, instead of binding one.
//!
//! The protocol is systemd's `sd_listen_fds`: the manager passes the
//! sockets as descriptors 3, 4, … and sets `LISTEN_PID` to the server's pid
//! and `LISTEN_FDS` to how many there are (and maybe `LISTEN_FDNAMES`). A
//! process whose pid isn't `LISTEN_PID` must ignore them: they were meant
//! for a parent that exec'd it with the variables still set.
//!
//! [`take_from_env`] reads the variables, removes them from the environment
//! (so the shells in panes, which inherit the server's environment, don't
//! see them), and hands over descriptor 3 marked close-on-exec. Baud has a
//! single socket, so more than one descriptor is an error.
//!
//! [`Listener::from_activated`](super::Listener::from_activated) then checks
//! the socket before serving on it: it must be a listening Unix stream
//! socket bound at the path the server would have bound itself, in a
//! runtime directory that passes the same checks as a self-bound one. A
//! network socket is refused outright, since the local listener
//! authenticates by peer credentials alone and no network listener may go
//! without key authentication.

use std::ffi::OsStr;
use std::fmt;
use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd, RawFd};

use rustix::io::FdFlags;

/// The first descriptor a service manager passes.
pub const LISTEN_FDS_START: RawFd = 3;

/// The variable holding the pid the descriptors are meant for.
pub const LISTEN_PID_VAR: &str = "LISTEN_PID";
/// The variable holding how many descriptors were passed.
pub const LISTEN_FDS_VAR: &str = "LISTEN_FDS";
/// The variable naming the descriptors (ignored, but removed with the rest).
pub const LISTEN_FDNAMES_VAR: &str = "LISTEN_FDNAMES";

/// Why the inherited socket can't be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationError {
    /// `LISTEN_PID` or `LISTEN_FDS` isn't a number.
    Malformed { var: &'static str, value: String },
    /// More than one socket was passed; baud listens on one.
    TooMany(usize),
    /// `LISTEN_FDS` names a descriptor that isn't open.
    NotOpen(RawFd),
}

impl fmt::Display for ActivationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed { var, value } => {
                write!(f, "socket activation: {var}={value:?} is not a number")
            }
            Self::TooMany(n) => write!(
                f,
                "socket activation passed {n} sockets; baud-server listens on exactly one \
                 (a single ListenStream= in the .socket unit)"
            ),
            Self::NotOpen(fd) => write!(
                f,
                "socket activation: descriptor {fd} was announced but is not open"
            ),
        }
    }
}

impl std::error::Error for ActivationError {}

/// How many descriptors the service manager passed to the process `pid`,
/// from the values of `LISTEN_PID` and `LISTEN_FDS`: 0 when either is
/// unset or the descriptors were meant for another process, as
/// `sd_listen_fds` does.
pub fn listen_fds(
    listen_pid: Option<&OsStr>,
    listen_fds: Option<&OsStr>,
    pid: u32,
) -> Result<usize, ActivationError> {
    let (Some(listen_pid), Some(listen_fds)) = (listen_pid, listen_fds) else {
        return Ok(0);
    };
    let number = |var: &'static str, value: &OsStr| {
        value
            .to_str()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| ActivationError::Malformed {
                var,
                value: value.to_string_lossy().into_owned(),
            })
    };
    if number(LISTEN_PID_VAR, listen_pid)? != u64::from(pid) {
        return Ok(0);
    }
    let n = number(LISTEN_FDS_VAR, listen_fds)?;
    usize::try_from(n).map_err(|_| ActivationError::TooMany(usize::MAX))
}

/// Takes the socket a service manager passed to this process, if any, and
/// removes the activation variables from the environment either way.
///
/// Returns `Ok(None)` when the process wasn't socket-activated (or the
/// variables were meant for another process).
///
/// # Safety
///
/// Call it once, at the start of `main`, before any other thread exists
/// (it changes the environment) and before anything else could have opened,
/// closed or taken ownership of descriptor 3.
pub unsafe fn take_from_env() -> Result<Option<OwnedFd>, ActivationError> {
    let pid = std::env::var_os(LISTEN_PID_VAR);
    let fds = std::env::var_os(LISTEN_FDS_VAR);
    // SAFETY: the caller promises no other thread is running.
    unsafe {
        std::env::remove_var(LISTEN_PID_VAR);
        std::env::remove_var(LISTEN_FDS_VAR);
        std::env::remove_var(LISTEN_FDNAMES_VAR);
    }
    match listen_fds(pid.as_deref(), fds.as_deref(), std::process::id())? {
        0 => Ok(None),
        1 => {
            // SAFETY: descriptor 3 stays open for the duration of this
            // borrow if it is open at all; F_GETFD on a closed one fails
            // with EBADF, which is all this asks.
            let borrowed = unsafe { BorrowedFd::borrow_raw(LISTEN_FDS_START) };
            rustix::io::fcntl_getfd(borrowed)
                .map_err(|_| ActivationError::NotOpen(LISTEN_FDS_START))?;
            // SAFETY: the descriptor is open, the manager passed it for
            // this process, and the caller promises nothing else owns it.
            let fd = unsafe { OwnedFd::from_raw_fd(LISTEN_FDS_START) };
            // Programs started in panes must not inherit the socket.
            rustix::io::fcntl_setfd(&fd, FdFlags::CLOEXEC)
                .map_err(|_| ActivationError::NotOpen(LISTEN_FDS_START))?;
            Ok(Some(fd))
        }
        n => Err(ActivationError::TooMany(n)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(pid: Option<&str>, fds: Option<&str>, our: u32) -> Result<usize, ActivationError> {
        listen_fds(pid.map(OsStr::new), fds.map(OsStr::new), our)
    }

    #[test]
    fn not_activated_without_both_variables() {
        assert_eq!(n(None, None, 42), Ok(0));
        assert_eq!(n(Some("42"), None, 42), Ok(0));
        assert_eq!(n(None, Some("1"), 42), Ok(0));
    }

    #[test]
    fn descriptors_for_another_process_are_ignored() {
        assert_eq!(n(Some("41"), Some("1"), 42), Ok(0));
    }

    #[test]
    fn counts_descriptors_for_this_process() {
        assert_eq!(n(Some("42"), Some("1"), 42), Ok(1));
        assert_eq!(n(Some("42"), Some("0"), 42), Ok(0));
        assert_eq!(n(Some("42"), Some("2"), 42), Ok(2));
    }

    #[test]
    fn malformed_values_are_errors() {
        assert!(matches!(
            n(Some("x"), Some("1"), 42),
            Err(ActivationError::Malformed {
                var: "LISTEN_PID",
                ..
            })
        ));
        assert!(matches!(
            n(Some("42"), Some("-1"), 42),
            Err(ActivationError::Malformed {
                var: "LISTEN_FDS",
                ..
            })
        ));
        assert!(matches!(
            n(Some("42"), Some(""), 42),
            Err(ActivationError::Malformed { .. })
        ));
    }
}
