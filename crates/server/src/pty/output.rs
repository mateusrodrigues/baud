//! The output side of a PTY: a reader thread and the bounded buffer it fills.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, PipeReader, Read};
use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};

/// How many unread output bytes the reader thread buffers before it stops
/// reading from the PTY. Past this the child blocks on its next write, which
/// is the same backpressure a real terminal gives a program that outruns it.
pub(super) const BUFFER_CAP: usize = 256 * 1024;

/// Size of a single `read` from the PTY master.
const READ_CHUNK: usize = 16 * 1024;

/// State shared by the reader thread, the [`PtyOutput`] receiver and the
/// owning [`Pty`](super::Pty).
pub(super) struct Shared {
    state: Mutex<State>,
    /// Signalled when bytes arrive or the reader finishes.
    readable: Condvar,
    /// Signalled when the receiver drains the buffer, drops, or the `Pty`
    /// shuts the reader down.
    writable: Condvar,
    /// Called (outside `state`'s lock) whenever bytes arrive or EOF is
    /// reached; see [`PtyOutput::set_notify`].
    notify: Mutex<Option<Notify>>,
}

type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    /// Output read from the PTY and not yet received.
    buf: VecDeque<u8>,
    /// The reader thread has finished: no more bytes will arrive.
    eof: bool,
    /// The `Pty` was dropped and the reader must stop.
    shutdown: bool,
    /// The receiver was dropped, so output is read and discarded.
    receiver_gone: bool,
    /// The child was killed and is being reaped: output is read past
    /// [`BUFFER_CAP`]; see [`Shared::set_uncapped`].
    uncapped: bool,
}

impl Shared {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            readable: Condvar::new(),
            writable: Condvar::new(),
            notify: Mutex::new(None),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding this lock leaves the state consistent (every
        // update is a single assignment or append), so poisoning is ignored.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs the notify callback, if one is set.
    fn notify(&self) {
        let notify = self
            .notify
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(notify) = notify {
            notify();
        }
    }

    /// While `on`, the reader reads past [`BUFFER_CAP`] instead of waiting
    /// for room. For reaping a killed child: on macOS a process can't finish
    /// exiting while its terminal has output to drain, and whoever would
    /// make room may be the thread waiting for the exit. A killed child
    /// writes nothing more, so what this lets in is what its terminal held.
    pub(super) fn set_uncapped(&self, on: bool) {
        self.lock().uncapped = on;
        self.writable.notify_all();
    }

    /// Tells the reader thread to stop, waking it if it is waiting for room.
    /// The caller also writes to the wake pipe in case it is in `poll`.
    pub(super) fn shut_down(&self) {
        self.lock().shutdown = true;
        self.writable.notify_all();
    }
}

/// The reader thread body: copies PTY output into `shared` until EOF, an
/// error, or shutdown.
///
/// It waits in `poll` on both the master and `wake`, so the owning `Pty` can
/// always stop it, even while some background process still holds the slave
/// open and EOF would never come.
pub(super) fn reader_loop(mut master: File, wake: PipeReader, shared: Arc<Shared>) {
    let mut chunk = vec![0u8; READ_CHUNK];
    loop {
        let mut fds = [
            PollFd::new(&master, PollFlags::IN),
            PollFd::new(&wake, PollFlags::IN),
        ];
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
        }
        if !fds[1].revents().is_empty() {
            break;
        }
        if fds[0].revents().is_empty() {
            continue;
        }

        // Once every slave fd is closed, macOS and the BSDs read 0 bytes and
        // Linux fails with EIO; both mean EOF, as does any other error.
        let n = match master.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(_) => break,
        };

        let mut state = shared.lock();
        while state.buf.len() >= BUFFER_CAP
            && !state.shutdown
            && !state.receiver_gone
            && !state.uncapped
        {
            state = shared
                .writable
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        if state.shutdown {
            break;
        }
        if !state.receiver_gone {
            state.buf.extend(&chunk[..n]);
            drop(state);
            shared.readable.notify_all();
            shared.notify();
        }
    }

    shared.lock().eof = true;
    shared.readable.notify_all();
    shared.notify();
    // `master` and `wake` close here, after which only the `Pty`'s own fds
    // keep the master open.
}

/// Receives a PTY's output, which a dedicated reader thread collects.
///
/// Each receive returns everything buffered so far as one `Vec`, so a slow
/// consumer gets fewer, larger chunks rather than falling further behind. At
/// most [`BUFFER_CAP`] bytes wait unread; after that the reader stops reading
/// and the child blocks on output until this side catches up.
///
/// End of output (every process holding the slave has closed it, or the
/// owning [`Pty`](super::Pty) was dropped) shows up as `None` from
/// [`recv`](Self::recv) and as `Disconnected` from the other methods, only
/// after all buffered bytes have been received. EOF and child exit are
/// separate events: a background job can keep the PTY open after the child
/// exits, so call [`Pty::wait`](super::Pty::wait) or
/// [`Pty::try_wait`](super::Pty::try_wait) for the exit status.
///
/// Dropping the receiver makes the reader discard further output instead of
/// blocking the child.
pub struct PtyOutput {
    shared: Arc<Shared>,
}

impl PtyOutput {
    pub(super) fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    /// Blocks until output arrives, then returns all of it. Returns `None`
    /// at EOF.
    pub fn recv(&self) -> Option<Vec<u8>> {
        let mut state = self.shared.lock();
        loop {
            if let Some(bytes) = self.take(&mut state) {
                return Some(bytes);
            }
            if state.eof {
                return None;
            }
            state = self
                .shared
                .readable
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Like [`recv`](Self::recv), but gives up after `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        loop {
            if let Some(bytes) = self.take(&mut state) {
                return Ok(bytes);
            }
            if state.eof {
                return Err(RecvTimeoutError::Disconnected);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(RecvTimeoutError::Timeout);
            }
            state = self
                .shared
                .readable
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Returns whatever output is buffered without blocking.
    pub fn try_recv(&self) -> Result<Vec<u8>, TryRecvError> {
        self.try_recv_max(usize::MAX)
    }

    /// Like [`try_recv`](Self::try_recv), but takes at most `max` bytes (not
    /// 0), oldest first, and leaves the rest buffered. No new notification
    /// comes for what is left: take it with further calls.
    pub fn try_recv_max(&self, max: usize) -> Result<Vec<u8>, TryRecvError> {
        assert!(max > 0, "max must not be 0");
        let mut state = self.shared.lock();
        let bytes = if state.buf.len() > max {
            let bytes = state.buf.drain(..max).collect();
            self.shared.writable.notify_all();
            Some(bytes)
        } else {
            self.take(&mut state)
        };
        match bytes {
            Some(bytes) => Ok(bytes),
            None if state.eof => Err(TryRecvError::Disconnected),
            None => Err(TryRecvError::Empty),
        }
    }

    /// Sets a callback that runs whenever new output is buffered or EOF is
    /// reached, so a consumer that also waits on other things (a pane thread
    /// waiting for requests, say) can learn there is output to take with
    /// [`try_recv`](Self::try_recv) instead of polling. It runs on the reader
    /// thread, so it must be quick and must not block; sending on a channel
    /// is the intended use. Calls may be spurious (nothing left to take by
    /// the time the consumer looks), and several arrivals may share one
    /// call.
    ///
    /// If output is already buffered, or EOF already reached, it also runs
    /// once right away, on the calling thread. Replaces any earlier callback.
    pub fn set_notify(&self, notify: impl Fn() + Send + Sync + 'static) {
        *self.shared.notify.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(notify));
        let pending = {
            let state = self.shared.lock();
            state.eof || !state.buf.is_empty()
        };
        if pending {
            self.shared.notify();
        }
    }

    /// True once the reader has finished and every byte has been received.
    pub fn is_eof(&self) -> bool {
        let state = self.shared.lock();
        state.eof && state.buf.is_empty()
    }

    fn take(&self, state: &mut State) -> Option<Vec<u8>> {
        if state.buf.is_empty() {
            return None;
        }
        let bytes = Vec::from(std::mem::take(&mut state.buf));
        self.shared.writable.notify_all();
        Some(bytes)
    }
}

impl Iterator for PtyOutput {
    type Item = Vec<u8>;

    /// Same as [`PtyOutput::recv`]: ends at EOF.
    fn next(&mut self) -> Option<Vec<u8>> {
        self.recv()
    }
}

impl std::fmt::Debug for PtyOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.shared.lock();
        f.debug_struct("PtyOutput")
            .field("buffered", &state.buf.len())
            .field("eof", &state.eof)
            .finish()
    }
}

impl Drop for PtyOutput {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.receiver_gone = true;
        state.buf = VecDeque::new();
        drop(state);
        self.shared.writable.notify_all();
    }
}
