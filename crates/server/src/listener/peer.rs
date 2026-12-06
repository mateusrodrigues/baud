//! Peer credentials of a connected Unix socket.

use std::io;
use std::os::fd::AsFd;

/// Who is on the other end of a local socket, as the kernel reports it.
///
/// These are the credentials the peer had when it called `connect`, so a
/// peer can't change them afterwards by switching uid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PeerCredentials {
    /// Effective uid of the peer.
    pub uid: u32,
    /// Effective gid of the peer.
    pub gid: u32,
    /// Process id of the peer, where the platform reports it (Linux, via
    /// `SO_PEERCRED`). `None` elsewhere.
    pub pid: Option<i32>,
}

impl PeerCredentials {
    /// Reads the peer credentials of a connected Unix socket: `SO_PEERCRED`
    /// on Linux and Android, `getpeereid` (`LOCAL_PEERCRED`) on macOS and
    /// the BSDs.
    pub fn of(socket: impl AsFd) -> io::Result<Self> {
        imp::peer_credentials(socket.as_fd())
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use super::PeerCredentials;
    use rustix::process::Pid;
    use std::io;
    use std::os::fd::BorrowedFd;

    pub(super) fn peer_credentials(fd: BorrowedFd<'_>) -> io::Result<PeerCredentials> {
        let cred = rustix::net::sockopt::socket_peercred(fd)?;
        let pid = Pid::as_raw(Some(cred.pid));
        Ok(PeerCredentials {
            uid: cred.uid.as_raw(),
            gid: cred.gid.as_raw(),
            pid: Some(pid),
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod imp {
    use super::PeerCredentials;
    use std::io;
    use std::os::fd::{AsRawFd, BorrowedFd};

    pub(super) fn peer_credentials(fd: BorrowedFd<'_>) -> io::Result<PeerCredentials> {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: `fd` is a valid descriptor for the borrow's lifetime, and
        // `uid`/`gid` are valid out-pointers.
        let rc = unsafe { libc::getpeereid(fd.as_raw_fd(), &mut uid, &mut gid) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(PeerCredentials {
            uid,
            gid,
            pid: None,
        })
    }
}
