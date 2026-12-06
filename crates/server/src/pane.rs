//! Panes: a program in a PTY plus the terminal that holds its screen.
//!
//! A [`Pane`] is the server's live state for one block. [`Pane::spawn`]
//! starts the program with [`Pty::spawn`], then starts a pane thread that
//! owns the PTY and a [`baud_vt`] terminal ([`DefaultTerminal`]: libghostty-vt
//! with the `ghostty` feature, `alacritty_terminal` otherwise). VT engines
//! can't be shared between threads, so the terminal never leaves that
//! thread: the [`Pane`] handle talks to it through a channel, and everything
//! that reads the screen ([`Pane::snapshot`], [`Pane::inspect`]) is a request
//! the pane thread answers.
//!
//! ```text
//!  PTY reader thread ──output──▶ pane thread ──▶ terminal.feed()
//!                                  ▲   │            │ OSCs, exit
//!  Pane (any thread) ──requests────┘   │            ▼
//!          │                           │       event sink (PaneEvent)
//!          └──input──▶ input thread ◀──┘ engine replies (DSR, DA, ...)
//!                          │
//!                          ▼ PTY
//! ```
//!
//! - **Output**: the pane thread feeds everything the program prints into
//!   the terminal, in order. Backpressure is the PTY layer's: if the pane
//!   thread falls behind, the program blocks on output.
//! - **Input**: [`Pane::write`] queues bytes for a separate input thread, as
//!   do the engine's own replies to queries. Writes never block the pane
//!   thread, so a program that stops reading input while it floods output
//!   (or the reverse) can't deadlock the pane.
//! - **Resize**: [`Pane::resize`] resizes the PTY and the terminal in one
//!   step on the pane thread, so the terminal never sees output produced for
//!   a size it doesn't have yet.
//! - **Events**: the sink given to [`Pane::spawn`] receives every complete
//!   OSC sequence ([`PaneEvent::Osc`], raw, unparsed) and the child's exit
//!   ([`PaneEvent::Exited`]). It runs on the pane thread, in stream order:
//!   when it sees an OSC, the terminal has processed exactly the output up
//!   to and including it. The OSC 7501 and 7577 handlers and the event bus
//!   build on this hook.
//!
//! The pane outlives its program: after [`PaneEvent::Exited`] the screen can
//! still be read until the [`Pane`] is dropped. Dropping it kills the program
//! if it is still running (see [`Pty`]'s drop) and stops the pane thread.
//!
//! This layer carries no policy (who may write, resume rules); like
//! [`Pty::spawn`], it runs what it is given.

use std::cell::RefCell;
use std::fmt;
use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baud_vt::{DefaultTerminal, OscTerminator, Size, Snapshot, Terminal};

use crate::pty::{ExitStatus, Pty, PtyCommand, PtyInput, PtyOutput, PtySize};

/// How often a pane checks whether its program exited while the PTY is
/// still open. Programs usually close the PTY as they exit, which is noticed
/// right away; this only bounds how late an exit is seen when a background
/// process keeps the PTY open.
const EXIT_POLL: Duration = Duration::from_millis(500);

/// Once the program has been reaped, how long to wait for the rest of its
/// output (PTY EOF) before reporting the exit anyway. Reporting at EOF keeps
/// [`PaneEvent::Exited`] after the program's last output; the limit covers a
/// background process holding the PTY open.
const EXIT_GRACE: Duration = Duration::from_millis(500);

/// After EOF, how long to wait before the first check for the program's exit
/// status; the wait doubles up to [`EXIT_POLL`]. The program normally exits
/// right after it closes the PTY, but may not be reapable yet when EOF
/// arrives.
const EOF_POLL_START: Duration = Duration::from_millis(1);

/// Options for a new pane. The initial size comes from the [`PtyCommand`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneConfig {
    /// Lines of scrollback the terminal keeps.
    pub scrollback_lines: usize,
}

impl Default for PaneConfig {
    fn default() -> Self {
        Self {
            scrollback_lines: baud_vt::Config::default().scrollback_lines,
        }
    }
}

/// Something a pane reports to its event sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneEvent {
    /// A complete OSC sequence from the program's output, whether or not the
    /// terminal also acted on it. `data` is everything between `ESC ]` and
    /// the terminator, unparsed; [`baud_vt::Osc`] has helpers for the number
    /// and payload.
    Osc {
        data: Vec<u8>,
        terminator: OscTerminator,
    },
    /// The program exited. Sent once, after all of its output has been fed to
    /// the terminal (unless a background process keeps the PTY open, in
    /// which case it comes shortly after the exit). Later output from such
    /// processes still reaches the terminal.
    Exited(ExitStatus),
}

impl PaneEvent {
    /// For an OSC event, the borrowed form [`baud_vt::Osc`] (command number
    /// and payload helpers).
    pub fn as_osc(&self) -> Option<baud_vt::Osc<'_>> {
        match self {
            PaneEvent::Osc { data, terminator } => Some(baud_vt::Osc {
                data,
                terminator: *terminator,
            }),
            PaneEvent::Exited(_) => None,
        }
    }
}

/// Receives a pane's [`PaneEvent`]s on the pane thread. It must not block
/// for long (output stops while it runs) and must not call the pane's own
/// methods (they would wait for the thread it is running on, so they fail
/// instead). Forwarding to a channel is the intended use.
pub type EventSink = Box<dyn FnMut(PaneEvent) + Send>;

/// A job the pane thread runs against its state.
type Job = Box<dyn FnOnce(&mut PaneState) + Send>;

enum Msg {
    /// The PTY has output (or reached EOF).
    Output,
    Run(Job),
    Shutdown,
}

/// A running pane: a program in a PTY and the terminal fed by its output, on
/// a dedicated thread. See the [module docs](self).
///
/// Every method takes `&self` and the handle is `Send` and `Sync`. Methods
/// that read or change the terminal wait for the pane thread to answer, so
/// they see every byte the pane has fed so far (not output still in transit
/// from the PTY). They fail with [`io::ErrorKind::BrokenPipe`] if the pane
/// thread has stopped (it panicked) and with [`io::ErrorKind::Deadlock`] if
/// called from the pane's own event sink.
pub struct Pane {
    requests: Sender<Msg>,
    input: Sender<Vec<u8>>,
    thread: Option<JoinHandle<()>>,
    pid: u32,
}

impl Pane {
    /// Starts `cmd` in a new PTY, with a terminal of the same size, and
    /// returns its handle. `events` receives OSC sequences and the exit; see
    /// [`EventSink`] for what it may do.
    ///
    /// Fails as [`Pty::spawn`] does, if the size has a zero dimension, or if
    /// a thread can't be started. On failure nothing is left running.
    pub fn spawn(
        cmd: &PtyCommand,
        config: PaneConfig,
        events: impl FnMut(PaneEvent) + Send + 'static,
    ) -> io::Result<Pane> {
        let size = cmd.initial_size();
        check_size(size)?;
        // Any early return below drops `pty`, which kills the child, and the
        // channel ends, which stops the input thread.
        let (pty, output) = Pty::spawn(cmd)?;
        let pid = pty.pid();

        let (input_tx, input_rx) = mpsc::channel();
        let pty_input = pty.input()?;
        thread::Builder::new()
            .name(format!("pane-in-{pid}"))
            .spawn(move || input_loop(pty_input, input_rx))?;

        let (requests, rx) = mpsc::channel();
        let pending = Arc::new(AtomicBool::new(false));
        {
            // Wake the pane thread when output arrives; `pending` keeps a
            // flood of output from queueing more than one wakeup at a time.
            let requests = requests.clone();
            let pending = Arc::clone(&pending);
            output.set_notify(move || {
                if !pending.swap(true, Ordering::AcqRel) {
                    let _ = requests.send(Msg::Output);
                }
            });
        }

        let replies = input_tx.clone();
        let events: EventSink = Box::new(events);
        let thread = thread::Builder::new()
            .name(format!("pane-{pid}"))
            .spawn(move || {
                PaneState::new(pty, output, size, config, events, replies, pending).run(rx)
            })?;

        Ok(Pane {
            requests,
            input: input_tx,
            thread: Some(thread),
            pid,
        })
    }

    /// The program's process id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Queues input (keystrokes, a paste) for the program and returns
    /// without waiting for it to be written. Input is written in the order
    /// it is queued. Fails once the PTY no longer accepts input (nothing
    /// holds its other side open), after which later input is dropped.
    pub fn write(&self, bytes: impl Into<Vec<u8>>) -> io::Result<()> {
        let bytes = bytes.into();
        if bytes.is_empty() {
            return Ok(());
        }
        self.input
            .send(bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the pane's input is closed"))
    }

    /// Resizes the PTY (the program gets SIGWINCH) and the terminal together.
    /// Output the pane has already received is fed to the terminal at the
    /// old size first. If the PTY can't be resized, neither is the terminal.
    /// Zero dimensions are rejected.
    pub fn resize(&self, size: PtySize) -> io::Result<()> {
        check_size(size)?;
        self.call(move |s| s.resize(size))?
    }

    /// The terminal's size in cells.
    pub fn size(&self) -> io::Result<Size> {
        self.call(|s| s.terminal.size())
    }

    /// A copy of the visible screen (text, layout and cursor), as of every
    /// byte the pane has fed so far.
    ///
    /// This is the [`Terminal::snapshot`] of the pane's engine, so it has
    /// what that has: no styles or scrollback yet. The terminal keeps
    /// [`PaneConfig::scrollback_lines`] of scrollback; reading it needs the
    /// [`Terminal`] trait to grow a way to, after which [`inspect`] can.
    ///
    /// [`inspect`]: Self::inspect
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        self.call(|s| s.terminal.snapshot())
    }

    /// Runs `f` on the pane thread with read access to the terminal and
    /// returns its result. This is the general way to read terminal state
    /// from outside; `f` must be quick, since output waits while it runs.
    pub fn inspect<R: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn Terminal) -> R + Send + 'static,
    ) -> io::Result<R> {
        self.call(move |s| f(&s.terminal))
    }

    /// Kills the program (SIGHUP, then SIGKILL after about 200 ms, see
    /// [`Pty::kill`]) and returns its exit status. Does nothing but return
    /// the status if it has already exited. The exit is reported to the
    /// event sink as usual.
    pub fn kill(&self) -> io::Result<ExitStatus> {
        self.call(|s| s.kill())?
    }

    fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut PaneState) -> R + Send + 'static,
    ) -> io::Result<R> {
        if self.on_pane_thread() {
            return Err(io::Error::new(
                io::ErrorKind::Deadlock,
                "a pane can't wait for itself (called from its event sink)",
            ));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |state| {
            let _ = tx.send(f(state));
        });
        let stopped = || io::Error::new(io::ErrorKind::BrokenPipe, "the pane thread has stopped");
        self.requests.send(Msg::Run(job)).map_err(|_| stopped())?;
        rx.recv().map_err(|_| stopped())
    }

    fn on_pane_thread(&self) -> bool {
        self.thread
            .as_ref()
            .is_some_and(|t| t.thread().id() == thread::current().id())
    }
}

impl fmt::Debug for Pane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pane")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        let _ = self.requests.send(Msg::Shutdown);
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            // The pane thread drops the `Pty`, which kills the program and
            // stops the PTY reader. The input thread isn't joined: it stops
            // once its queue is empty and both senders are gone, or once a
            // write fails because the PTY was hung up.
            let _ = thread.join();
        }
    }
}

fn check_size(size: PtySize) -> io::Result<()> {
    if size.cols == 0 || size.rows == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("pane size {}x{} has a zero dimension", size.cols, size.rows),
        ));
    }
    Ok(())
}

/// The input thread: writes queued input to the PTY until the queue closes
/// or a write fails.
fn input_loop(input: PtyInput, rx: Receiver<Vec<u8>>) {
    for bytes in rx {
        if input.write_all(&bytes).is_err() {
            break;
        }
    }
}

/// Everything the pane thread owns. Not `Send` (the terminal isn't), so it
/// is built on the pane thread.
struct PaneState {
    pty: Pty,
    output: PtyOutput,
    terminal: DefaultTerminal,
    events: Rc<RefCell<EventSink>>,
    /// Set by the PTY reader when it queues a [`Msg::Output`].
    pending: Arc<AtomicBool>,
    /// The PTY reached EOF and everything before it was fed.
    eof: bool,
    /// When EOF came without an exit status yet, the next wait before
    /// checking again.
    eof_poll: Duration,
    /// The program's exit status and when it was seen, once reaped.
    exit: Option<(ExitStatus, Instant)>,
    exit_reported: bool,
}

impl PaneState {
    fn new(
        pty: Pty,
        output: PtyOutput,
        size: PtySize,
        config: PaneConfig,
        events: EventSink,
        replies: Sender<Vec<u8>>,
        pending: Arc<AtomicBool>,
    ) -> Self {
        let mut terminal = DefaultTerminal::new(baud_vt::Config {
            size: Size::new(size.cols, size.rows),
            scrollback_lines: config.scrollback_lines,
        });
        let events = Rc::new(RefCell::new(events));
        {
            let events = Rc::clone(&events);
            terminal.set_osc_handler(Box::new(move |osc| {
                (events.borrow_mut())(PaneEvent::Osc {
                    data: osc.data.to_vec(),
                    terminator: osc.terminator,
                });
            }));
        }
        terminal.set_pty_writer(Box::new(move |bytes| {
            let _ = replies.send(bytes.to_vec());
        }));
        Self {
            pty,
            output,
            terminal,
            events,
            pending,
            eof: false,
            eof_poll: EOF_POLL_START,
            exit: None,
            exit_reported: false,
        }
    }

    fn run(mut self, rx: Receiver<Msg>) {
        loop {
            let msg = match self.wait_limit() {
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(limit) => rx.recv_timeout(limit),
            };
            match msg {
                Ok(Msg::Output) => {
                    self.pending.store(false, Ordering::Release);
                    self.feed_available();
                }
                Ok(Msg::Run(job)) => job(&mut self),
                Ok(Msg::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    if self.eof && self.exit.is_none() {
                        self.eof_poll = (self.eof_poll * 2).min(EXIT_POLL);
                    }
                }
            }
            self.check_exit();
        }
    }

    /// How long to wait for a message before checking on the program again,
    /// or `None` to wait as long as it takes.
    fn wait_limit(&self) -> Option<Duration> {
        match (self.exit_reported, self.exit, self.eof) {
            (true, _, _) => None,
            (false, Some((_, seen)), _) => Some(EXIT_GRACE.saturating_sub(seen.elapsed())),
            (false, None, true) => Some(self.eof_poll),
            (false, None, false) => Some(EXIT_POLL),
        }
    }

    /// Feeds whatever output is buffered to the terminal.
    fn feed_available(&mut self) {
        match self.output.try_recv() {
            Ok(bytes) => self.terminal.feed(&bytes),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.eof = true,
        }
    }

    /// Reaps the program if it exited, and reports the exit once its output
    /// is all in (EOF) or the grace period is over.
    fn check_exit(&mut self) {
        if self.exit_reported {
            return;
        }
        if self.exit.is_none()
            && let Ok(Some(status)) = self.pty.try_wait()
        {
            self.exit = Some((status, Instant::now()));
        }
        if let Some((status, seen)) = self.exit
            && (self.eof || seen.elapsed() >= EXIT_GRACE)
        {
            self.exit_reported = true;
            (self.events.borrow_mut())(PaneEvent::Exited(status));
        }
    }

    fn resize(&mut self, size: PtySize) -> io::Result<()> {
        // Output already read was produced for the old size.
        self.feed_available();
        self.pty.resize(size)?;
        self.terminal.resize(Size::new(size.cols, size.rows));
        Ok(())
    }

    fn kill(&mut self) -> io::Result<ExitStatus> {
        let status = self.pty.kill()?;
        if self.exit.is_none() {
            self.exit = Some((status, Instant::now()));
        }
        Ok(status)
    }
}
