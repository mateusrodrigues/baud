//! The terminal `baud attach` runs in: raw mode, its size, the signals it
//! follows, and waiting on several descriptors at once.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicI32, Ordering};

use baud_proto::methods::session::CellSize;
use rustix::termios::{self, OptionalActions, Termios};

/// Whether both stdin and stdout are terminals.
pub fn is_terminal() -> bool {
    termios::isatty(io::stdin()) && termios::isatty(io::stdout())
}

/// The terminal's size, from stdout. `None` when the terminal doesn't say
/// (a size of 0).
pub fn size() -> Option<CellSize> {
    let ws = termios::tcgetwinsize(io::stdout()).ok()?;
    (ws.ws_col > 0 && ws.ws_row > 0).then_some(CellSize {
        cols: ws.ws_col,
        rows: ws.ws_row,
    })
}

/// The terminal in raw mode until this is dropped: keys come byte by byte,
/// unechoed, and Ctrl-C, Ctrl-Z and the like are bytes for the program
/// rather than signals.
pub struct RawMode {
    saved: Termios,
}

impl RawMode {
    pub fn enter() -> io::Result<Self> {
        let saved = termios::tcgetattr(io::stdin())?;
        let mut raw = saved.clone();
        raw.make_raw();
        // Now, not Flush: keys typed while it started still count.
        termios::tcsetattr(io::stdin(), OptionalActions::Now, &raw)?;
        Ok(Self { saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(io::stdin(), OptionalActions::Now, &self.saved);
    }
}

/// A pipe whose ends don't block and aren't inherited: one thread or a
/// signal handler writes a byte to wake another that polls the read end.
pub struct Pipe {
    pub read: OwnedFd,
    pub write: OwnedFd,
}

impl Pipe {
    pub fn new() -> io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid out-pointer for two descriptors.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pipe() just returned these two descriptors, owned by no
        // one else.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        for fd in [&read, &write] {
            set_flags(fd.as_raw_fd())?;
        }
        Ok(Self { read, write })
    }

    /// Writes one byte; a full pipe already wakes the reader.
    pub fn wake(&self, byte: u8) {
        // SAFETY: the descriptor is open while `self` lives, and the buffer
        // is one valid byte.
        unsafe { libc::write(self.write.as_raw_fd(), (&byte as *const u8).cast(), 1) };
    }

    /// Reads every byte waiting.
    pub fn drain(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: the descriptor is open while `self` lives, and `buf`
            // is valid for its length.
            let n =
                unsafe { libc::read(self.read.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                return out;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
    }
}

fn set_flags(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on a descriptor we own, with integer arguments.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl < 0 || libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags < 0 || libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Where the signal handler writes: the write end of [`Signals`]' pipe, or
/// -1 when none is installed.
static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = SIGNAL_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    // write() may set errno; the code the signal interrupted may be about
    // to read it.
    let errno = errno_location();
    // SAFETY: errno's location is valid for this thread; write() is
    // async-signal-safe and the buffer is one valid byte.
    unsafe {
        let saved = *errno;
        let byte = sig as u8;
        libc::write(fd, (&byte as *const u8).cast(), 1);
        *errno = saved;
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: always returns this thread's errno.
    unsafe { libc::__errno_location() }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: always returns this thread's errno.
    unsafe { libc::__error() }
}

#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: always returns this thread's errno.
    unsafe { libc::__errno() }
}

/// Signals delivered as bytes on a pipe (the signal's number) while this
/// lives; the previous handlers come back on drop.
pub struct Signals {
    pipe: Pipe,
    old: Vec<(libc::c_int, libc::sigaction)>,
}

impl Signals {
    pub fn install(signals: &[libc::c_int]) -> io::Result<Self> {
        let pipe = Pipe::new()?;
        SIGNAL_FD.store(pipe.write.as_raw_fd(), Ordering::Relaxed);
        let mut this = Self {
            pipe,
            old: Vec::new(),
        };
        for &sig in signals {
            // SAFETY: a zeroed sigaction is a valid starting point; the
            // handler only does async-signal-safe work.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, &action, &mut old) != 0 {
                    return Err(io::Error::last_os_error());
                }
                this.old.push((sig, old));
            }
        }
        Ok(this)
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.pipe.read.as_fd()
    }

    /// The signals that came since the last call, in order.
    pub fn take(&self) -> Vec<libc::c_int> {
        self.pipe
            .drain()
            .into_iter()
            .map(libc::c_int::from)
            .collect()
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for (sig, old) in self.old.drain(..).rev() {
            // SAFETY: restoring an action sigaction() gave us.
            unsafe { libc::sigaction(sig, &old, std::ptr::null_mut()) };
        }
        SIGNAL_FD.store(-1, Ordering::Relaxed);
    }
}

/// Waits until one of `fds` can be read (or has hung up), and says which.
pub fn poll(fds: &[BorrowedFd<'_>]) -> io::Result<Vec<bool>> {
    let mut pfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    loop {
        // SAFETY: `pfds` is valid for its length.
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if n >= 0 {
            return Ok(pfds.iter().map(|p| p.revents != 0).collect());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Reads what stdin has, without the standard library's buffer (which
/// would hide bytes from [`poll`]). `Ok(0)` at end of input.
pub fn read_stdin(buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: fd 0 and a buffer valid for its length.
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}
