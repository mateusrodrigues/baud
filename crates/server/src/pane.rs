//! Panes: a program in a PTY plus the terminal that holds its screen.
//!
//! A [`Pane`] is the server's live state for one block. [`Pane::spawn`]
//! starts the program with [`Pty::spawn`], then starts a pane thread that
//! owns the PTY and a [`baud_vt`] terminal ([`DefaultTerminal`]: libghostty-vt
//! with the `ghostty` feature, `alacritty_terminal` otherwise). VT engines
//! can't be shared between threads, so the terminal never leaves that
//! thread: the [`Pane`] handle talks to it through a channel, and everything
//! that reads the screen ([`Pane::snapshot`], [`Pane::scrollback`],
//! [`Pane::inspect`], and a [`PaneReader`]'s reads) is a request the pane
//! thread answers.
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
//! - **Stream position**: the pane thread counts the output bytes it has
//!   fed to the terminal. That count is the pane's *output offset*: byte `n`
//!   of the program's output (from 0, as read from the PTY, before the
//!   terminal parses it) is at offset `n`. A read tagged with offset `n`
//!   ([`PaneSnapshot`], [`PaneScrollback`], [`PaneReplay`]) reflects output
//!   bytes `0..n`, all of them, and none after. Attach builds on this: send
//!   a replay taken at `n`, then the output from offset `n` on, and the
//!   client's terminal sees every byte once. Offsets only grow; resizes,
//!   reads and input don't change them. An offset can fall inside an escape
//!   sequence or a UTF-8 character (it is wherever a PTY read ended); a
//!   replay ends with the bytes of that unfinished sequence, so the client's
//!   parser is in the same state when the output from `n` arrives.
//! - **Input**: [`Pane::write`] queues bytes for a separate input thread, as
//!   do the engine's own replies to queries. Queueing never blocks, so a
//!   program that stops reading input while it floods output (or the
//!   reverse) can't deadlock the pane. The queue is bounded
//!   ([`INPUT_QUEUE_LIMIT`]): past it, `write` fails with
//!   [`io::ErrorKind::WouldBlock`] and the caller decides what to drop.
//! - **Resize**: [`Pane::resize`] resizes the PTY and the terminal in one
//!   step on the pane thread, so the terminal never sees output produced for
//!   a size it doesn't have yet.
//! - **Events**: the sink given to [`Pane::spawn`] receives every complete
//!   OSC sequence ([`PaneEvent::Osc`], raw, unparsed) and the child's exit
//!   ([`PaneEvent::Exited`]). It runs on the pane thread, in stream order:
//!   when it sees an OSC, the terminal has processed exactly the output up
//!   to and including it. The OSC 7501 and 7577 handlers and the event bus
//!   build on this hook. The pane itself answers the OSC 7501 support query
//!   (`OSC 7501 ; ?`, [`OSC_7501_SUPPORT_REPLY`] and the query's
//!   terminator) from the same hook, ahead
//!   of the engine's replies to what follows it, and still reports the OSC.
//! - **Output tap**: [`Pane::spawn_with_output`] also takes an
//!   [`OutputSink`] that receives every chunk of output, on the pane thread,
//!   in order, right after the terminal has been fed it. The data plane
//!   forwards output to clients from there, and
//!   [`PaneReader::at_offset`] runs a job between two chunks, so it can
//!   read the terminal and start forwarding at the same offset.
//!
//! The pane outlives its program: after [`PaneEvent::Exited`] the screen can
//! still be read until the [`Pane`] is dropped. Dropping it kills the program
//! if it is still running (see [`Pty`]'s drop) and stops the pane thread.
//!
//! This layer carries no policy (who may write, resume rules); like
//! [`Pty::spawn`], it runs what it is given.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use baud_vt::{DefaultTerminal, OscTerminator, Replay, Row, Size, Snapshot, Terminal};

use crate::pty::{ExitStatus, Pty, PtyCommand, PtyInput, PtyInputCanceller, PtyOutput, PtySize};

/// How often a pane checks whether its program exited while the PTY is
/// still open. Programs usually close the PTY as they exit, which is noticed
/// right away; this only bounds how late an exit is seen when a background
/// process keeps the PTY open.
const EXIT_POLL: Duration = Duration::from_millis(500);

/// Once the program has been reaped, how long output must stay quiet before
/// the exit is reported without PTY EOF. Reporting at EOF keeps
/// [`PaneEvent::Exited`] after the program's last output; this covers a
/// background process holding the PTY open.
const EXIT_GRACE: Duration = Duration::from_millis(500);

/// The longest an exit report waits for EOF or quiet output, for a
/// background process that holds the PTY open and keeps printing.
const EXIT_GRACE_MAX: Duration = Duration::from_secs(5);

/// How often to check for quiet output while an exit waits to be reported.
const EXIT_GRACE_POLL: Duration = Duration::from_millis(50);

/// How many bytes of input [`Pane::write`] queues before it refuses more.
/// A write into an empty queue is always taken, whatever its size.
pub const INPUT_QUEUE_LIMIT: usize = 1024 * 1024;

/// Extra room the engine's own replies (to DSR, DA and similar queries) get
/// past [`INPUT_QUEUE_LIMIT`]. Replies that don't fit are dropped: the
/// program has stopped reading input, so it isn't reading them either.
const REPLY_ALLOWANCE: usize = 64 * 1024;

/// The answer to the OSC 7501 support query (`OSC 7501 ; ?`): the states
/// and kinds the server accepts. The pane ends it with the query's own
/// terminator ([`baud_vt::Osc::reply_terminator`]: BEL for BEL, ST
/// otherwise), as xterm does for its replies.
pub const OSC_7501_SUPPORT_REPLY: &[u8] = baud_osc::status::SUPPORT_REPLY;

/// Whether `osc` is the OSC 7501 support query, which the pane answers
/// itself: neither engine does (the libghostty-vt backend leaves
/// the engine's own OSC 7501 handling off), so programs get one answer on
/// either backend.
fn is_osc_7501_query(osc: &baud_vt::Osc<'_>) -> bool {
    osc.number() == Some(7501) && osc.payload() == b"?"
}

/// After EOF, how long to wait before the first check for the program's exit
/// status; the wait doubles up to [`EXIT_POLL`]. The program normally exits
/// right after it closes the PTY, but may not be reapable yet when EOF
/// arrives.
const EOF_POLL_START: Duration = Duration::from_millis(1);

/// The most output the pane thread feeds its terminal at once. Between two
/// slices it runs the jobs that came meanwhile, so a flood of output (up to
/// the PTY's whole buffer, slow to feed in a debug build of an engine) never
/// keeps a snapshot or an attach waiting for long.
const FEED_SLICE: usize = 4 * 1024;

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

/// A copy of a pane's screen and the output offset it was taken at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneSnapshot {
    /// The output offset (see the [module docs](self)) the screen is
    /// current to: it reflects every output byte before this offset and
    /// none from it on. The output after the snapshot starts here.
    pub offset: u64,
    /// The screen: text, layout, cursor and how many lines of scrollback
    /// were above it. [`Snapshot`] lists what it doesn't have yet.
    pub screen: Snapshot,
}

/// Lines read from a pane's scrollback and the output offset they were read
/// at. See [`Terminal::scrollback`] for how lines are numbered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneScrollback {
    /// The output offset (see the [module docs](self)) the scrollback was
    /// read at, as for [`PaneSnapshot::offset`].
    pub offset: u64,
    /// Lines of scrollback the pane held at that offset; the lines were
    /// numbered `0..scrollback_len`.
    pub scrollback_len: usize,
    /// The number of the first line in `rows`: the start of the requested
    /// range, or `scrollback_len` if that was past the end.
    pub start: usize,
    /// The lines, oldest first. Fewer than requested if the range reached
    /// past the end.
    pub rows: Vec<Row>,
}

/// A pane's terminal state as VT bytes ([`Terminal::replay`]) and the
/// output offset it was taken at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneReplay {
    /// The output offset, as for [`PaneSnapshot::offset`]. The replay ends
    /// with the parser's unfinished sequence, if any, so the output from
    /// this offset on parses the same way after it as in the pane.
    pub offset: u64,
    pub replay: Replay,
}

/// Lines of a pane's scrollback as VT bytes ([`Terminal::scrollback_vt`])
/// and the output offset they were read at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneScrollbackVt {
    /// The output offset, as for [`PaneScrollback::offset`].
    pub offset: u64,
    /// Lines of scrollback the pane held at that offset.
    pub scrollback_len: usize,
    /// The number of the first line read: the start of the requested range,
    /// or `scrollback_len` if that was past the end.
    pub start: usize,
    /// How many lines `vt` holds.
    pub lines: usize,
    pub vt: Vec<u8>,
}

/// Receives a pane's [`PaneEvent`]s on the pane thread. It must not block
/// for long (output stops while it runs) and must not call the pane's own
/// methods (they would wait for the thread it is running on, so they fail
/// instead). Forwarding to a channel is the intended use.
pub type EventSink = Box<dyn FnMut(PaneEvent) + Send>;

/// Receives a pane's raw output on the pane thread: every chunk, in order,
/// once the terminal has been fed it (so OSC events from a chunk come before
/// the chunk). The same rules as for an [`EventSink`] apply: it must not
/// block, and must not call the pane's own methods.
pub type OutputSink = Box<dyn FnMut(Vec<u8>) + Send>;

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
    jobs: Jobs,
    input: Arc<InputQueue>,
    thread: Option<JoinHandle<()>>,
    pid: u32,
}

/// Sends jobs to a pane thread and waits for their results.
#[derive(Clone)]
struct Jobs {
    requests: Sender<Msg>,
    /// The pane thread, which must never wait for itself.
    thread: ThreadId,
}

impl Jobs {
    fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut PaneState) -> R + Send + 'static,
    ) -> io::Result<R> {
        if self.thread == thread::current().id() {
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

    /// Queues `f` to run on the pane thread and returns without waiting, so
    /// any thread may call it, the pane thread included. If the thread has
    /// stopped, or stops before it gets to `f`, `f` is dropped unrun.
    fn post(&self, f: impl FnOnce(&mut PaneState) + Send + 'static) {
        let _ = self.requests.send(Msg::Run(Box::new(f)));
    }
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
        Self::start(cmd, config, Box::new(events), None)
    }

    /// Like [`spawn`](Self::spawn), and `output` receives every chunk of the
    /// program's output after the terminal has been fed it; see
    /// [`OutputSink`].
    pub fn spawn_with_output(
        cmd: &PtyCommand,
        config: PaneConfig,
        events: impl FnMut(PaneEvent) + Send + 'static,
        output: impl FnMut(Vec<u8>) + Send + 'static,
    ) -> io::Result<Pane> {
        Self::start(cmd, config, Box::new(events), Some(Box::new(output)))
    }

    fn start(
        cmd: &PtyCommand,
        config: PaneConfig,
        events: EventSink,
        output_sink: Option<OutputSink>,
    ) -> io::Result<Pane> {
        let size = cmd.initial_size();
        check_size(size)?;
        // Any early return below drops `pty`, which kills the child, and
        // `input`, whose drop guard closes the queue and so stops the input
        // thread.
        let (pty, output) = Pty::spawn(cmd)?;
        let pid = pty.pid();

        let pty_input = pty.input()?;
        let input = Arc::new(InputQueue::new(pty_input.canceller()));
        let input_guard = CloseOnDrop(&input);
        {
            let input = Arc::clone(&input);
            thread::Builder::new()
                .name(format!("pane-in-{pid}"))
                .spawn(move || input_loop(pty_input, &input))?;
        }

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

        let replies = Arc::clone(&input);
        let thread = thread::Builder::new()
            .name(format!("pane-{pid}"))
            .spawn(move || {
                PaneState::new(pty, output, size, config, events, replies, pending)
                    .with_output_sink(output_sink)
                    .run(rx)
            })?;

        std::mem::forget(input_guard);
        Ok(Pane {
            jobs: Jobs {
                requests,
                thread: thread.thread().id(),
            },
            input,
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
    /// it is queued. Never blocks.
    ///
    /// Fails with [`io::ErrorKind::WouldBlock`], queueing nothing, if
    /// [`INPUT_QUEUE_LIMIT`] bytes are already waiting (the program isn't
    /// reading its input); try again later or drop the input. Fails with
    /// [`io::ErrorKind::BrokenPipe`] once the PTY no longer accepts input
    /// (nothing holds its other side open).
    pub fn write(&self, bytes: impl Into<Vec<u8>>) -> io::Result<()> {
        self.input.push(bytes.into(), INPUT_QUEUE_LIMIT)
    }

    /// A handle that queues input like [`write`](Self::write), for threads
    /// that don't hold the pane. It doesn't keep the pane alive: once the
    /// pane is dropped, its writes fail with [`io::ErrorKind::BrokenPipe`].
    pub fn input(&self) -> PaneInput {
        PaneInput(Arc::clone(&self.input))
    }

    /// Resizes the PTY (the program gets SIGWINCH) and the terminal together.
    /// Output the pane has already received is fed to the terminal at the
    /// old size first. If the PTY can't be resized, neither is the terminal.
    /// Zero dimensions are rejected.
    pub fn resize(&self, size: PtySize) -> io::Result<()> {
        check_size(size)?;
        self.call(move |s| s.resize(size))?
    }

    /// Like [`resize`](Self::resize), and once the resize is done, runs
    /// `then` on the pane thread with the output offset the new size
    /// starts at: the output before it was fed to the terminal at the old
    /// size, and the output from it on is fed at the new one. Like an
    /// [`OutputSink`], `then` runs between two chunks of output, so a tap
    /// can mark the resize in its stream. Not run if the resize fails.
    pub fn resize_then(
        &self,
        size: PtySize,
        then: impl FnOnce(u64) + Send + 'static,
    ) -> io::Result<()> {
        check_size(size)?;
        self.call(move |s| {
            s.resize(size)?;
            then(s.fed);
            Ok(())
        })?
    }

    /// The terminal's size in cells.
    pub fn size(&self) -> io::Result<Size> {
        self.call(|s| s.terminal.size())
    }

    /// A copy of the visible screen (text, layout and cursor), as of every
    /// byte the pane has fed so far, and the output offset that is.
    ///
    /// The screen is the [`Terminal::snapshot`] of the pane's engine, so it
    /// has what that has: no styles yet, for one. The scrollback above it is
    /// read with [`scrollback`](Self::scrollback).
    pub fn snapshot(&self) -> io::Result<PaneSnapshot> {
        self.call(|s| PaneSnapshot {
            offset: s.fed,
            screen: s.terminal.snapshot(),
        })
    }

    /// Copies the scrollback lines in `range` (oldest first), as of every
    /// byte the pane has fed so far, and the output offset that is.
    ///
    /// Lines are numbered as [`Terminal::scrollback`] numbers them: from 0,
    /// the oldest kept, to the one just above the screen. The terminal keeps
    /// at most [`PaneConfig::scrollback_lines`]. The part of `range` past
    /// the end is ignored.
    pub fn scrollback(&self, range: Range<usize>) -> io::Result<PaneScrollback> {
        self.call(move |s| {
            let scrollback_len = s.terminal.scrollback_len();
            PaneScrollback {
                offset: s.fed,
                scrollback_len,
                start: range.start.min(scrollback_len),
                rows: s.terminal.scrollback(range),
            }
        })
    }

    /// Runs `f` on the pane thread with read access to the terminal and
    /// returns its result. This is the general way to read terminal state
    /// from outside; `f` must be quick, since output waits while it runs.
    /// Unlike [`snapshot`](Self::snapshot), it doesn't report the output
    /// offset.
    pub fn inspect<R: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn Terminal) -> R + Send + 'static,
    ) -> io::Result<R> {
        self.call(move |s| f(&s.terminal))
    }

    /// A handle that reads the terminal like this one, for threads that don't
    /// hold the pane. It doesn't keep the pane alive: once the pane is
    /// dropped, its reads fail with [`io::ErrorKind::BrokenPipe`].
    pub fn reader(&self) -> PaneReader {
        PaneReader(self.jobs.clone())
    }

    /// Kills the program (SIGHUP, then SIGKILL after about 200 ms, see
    /// [`Pty::kill`]) and returns its exit status. Does nothing but return
    /// the status if it has already exited. The exit is reported to the
    /// event sink as usual.
    pub fn kill(&self) -> io::Result<ExitStatus> {
        self.call(|s| s.kill_program())?
    }

    fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut PaneState) -> R + Send + 'static,
    ) -> io::Result<R> {
        self.jobs.call(f)
    }
}

/// Reads a pane's terminal from any thread; see [`Pane::reader`]. Cheap to
/// clone. Its methods fail as the [`Pane`]'s do.
#[derive(Clone)]
pub struct PaneReader(Jobs);

impl PaneReader {
    /// The terminal's state as VT bytes, with up to `scrollback` lines of
    /// scrollback ([`Terminal::replay`]), as of every byte the pane has fed
    /// so far, and the output offset that is.
    pub fn replay(&self, scrollback: usize) -> io::Result<PaneReplay> {
        self.0.call(move |s| PaneReplay {
            offset: s.fed,
            replay: s.terminal.replay(scrollback),
        })
    }

    /// The scrollback lines in `range` as VT bytes
    /// ([`Terminal::scrollback_vt`]), as of every byte the pane has fed so
    /// far, and the output offset that is. Lines are numbered as for
    /// [`Pane::scrollback`]. Fewer lines are read if they would take more
    /// than `max_bytes`, but always at least one if there is one.
    pub fn scrollback_vt(
        &self,
        range: Range<usize>,
        max_bytes: usize,
    ) -> io::Result<PaneScrollbackVt> {
        self.0.call(move |s| {
            let scrollback_len = s.terminal.scrollback_len();
            let start = range.start.min(scrollback_len);
            let mut lines = range.end.clamp(start, scrollback_len) - start;
            loop {
                let vt = s.terminal.scrollback_vt(start..start + lines);
                if vt.len() <= max_bytes || lines <= 1 {
                    return PaneScrollbackVt {
                        offset: s.fed,
                        scrollback_len,
                        start,
                        lines,
                        vt,
                    };
                }
                // Lines take different room: shrink in proportion, and
                // again if that's still too much.
                lines = (lines * max_bytes / vt.len()).clamp(1, lines - 1);
            }
        })
    }

    /// Runs `f` on the pane thread between two chunks of output, with the
    /// output offset and the terminal as of that offset, and returns its
    /// result. Output after the offset reaches the pane's output sink only
    /// once `f` returns, so `f` can read the terminal and start forwarding
    /// output at the same offset. Like [`Pane::inspect`], `f` must be quick.
    pub fn at_offset<R: Send + 'static>(
        &self,
        f: impl FnOnce(u64, &dyn Terminal) -> R + Send + 'static,
    ) -> io::Result<R> {
        self.0.call(move |s| f(s.fed, &s.terminal))
    }

    /// Like [`at_offset`](Self::at_offset), but returns at once instead of
    /// waiting for `f`, so it may be called from anywhere, the pane's own
    /// sinks included (`f` then runs after the current chunk). If the pane
    /// thread has stopped, or stops first, `f` is dropped without running:
    /// whatever it owns is dropped then, on whichever thread that happens.
    pub fn post_at_offset(&self, f: impl FnOnce(u64, &dyn Terminal) + Send + 'static) {
        self.0.post(move |s| f(s.fed, &s.terminal));
    }
}

impl fmt::Debug for PaneReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PaneReader").finish_non_exhaustive()
    }
}

/// Queues input for a pane's program; see [`Pane::input`]. Cheap to clone.
#[derive(Clone)]
pub struct PaneInput(Arc<InputQueue>);

impl PaneInput {
    /// The same as [`Pane::write`].
    pub fn write(&self, bytes: impl Into<Vec<u8>>) -> io::Result<()> {
        self.0.push(bytes.into(), INPUT_QUEUE_LIMIT)
    }

    /// How many bytes of input stream `stream` the pane has dealt with
    /// (queued, dropped or refused): where a client that names it resumes.
    /// 0 for a stream it hasn't seen, or has forgotten (it keeps the
    /// [`MAX_INPUT_STREAMS`] used last). Only input makes a stream, so
    /// watching never pushes another one out.
    pub fn stream_offset(&self, stream: &str) -> u64 {
        let mut state = self.0.lock();
        state.known_stream(stream).map_or(0, |s| s.done)
    }

    /// Writes the bytes at input offset `offset` of `stream` that the pane
    /// hasn't dealt with yet, like [`write`](Self::write), and counts them
    /// dealt with whatever becomes of them. Bytes it has dealt with are
    /// skipped, so input sent again after a lost connection, on another
    /// connection, isn't typed twice. Succeeds if nothing was left to write.
    pub fn write_stream(&self, stream: &str, offset: u64, bytes: Vec<u8>) -> io::Result<()> {
        let end = offset + bytes.len() as u64;
        let mut state = self.0.lock();
        let entry = state.stream(stream);
        let skip = entry.done.saturating_sub(offset);
        entry.done = entry.done.max(end);
        if skip >= bytes.len() as u64 {
            return Ok(());
        }
        let mut bytes = bytes;
        bytes.drain(..skip as usize);
        let pushed = push_locked(&mut state, bytes, INPUT_QUEUE_LIMIT);
        drop(state);
        if pushed.is_ok() {
            self.0.ready.notify_one();
        }
        pushed
    }

    /// Counts input of `stream` up to `end` dealt with without writing it:
    /// input the connection may not send. A stream the pane doesn't know
    /// isn't made for it, so refused input pushes no other stream out.
    pub fn skip_stream(&self, stream: &str, end: u64) {
        let mut state = self.0.lock();
        if let Some(entry) = state.known_stream(stream) {
            entry.done = entry.done.max(end);
        }
    }
}

/// How many input streams a pane keeps track of: past this, the one used
/// least recently is forgotten, and a client that names it again starts
/// from 0. A client keeps one per pane, so few are ever in use.
pub const MAX_INPUT_STREAMS: usize = 64;

impl fmt::Debug for PaneInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PaneInput").finish_non_exhaustive()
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
        // Queued input is discarded: the program is about to be killed.
        self.input.close();
        let _ = self.jobs.requests.send(Msg::Shutdown);
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            // The pane thread drops the `Pty`, which kills the program and
            // stops the PTY reader. Closing the input queue (above) stopped
            // the input thread, cancelling any write it was waiting on.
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
/// or a write fails (which closes it).
fn input_loop(pty: PtyInput, queue: &InputQueue) {
    while let Some(bytes) = queue.pop() {
        if pty.write_all(&bytes).is_err() {
            break;
        }
    }
    queue.close();
}

/// Input waiting for the input thread, bounded in bytes. Pushing never
/// blocks; popping blocks until there is input or the queue is closed.
/// Closing it also cancels the input thread's current write.
struct InputQueue {
    state: Mutex<InputState>,
    ready: Condvar,
    cancel: PtyInputCanceller,
}

#[derive(Default)]
struct InputState {
    chunks: VecDeque<Vec<u8>>,
    /// Bytes in `chunks`.
    bytes: usize,
    closed: bool,
    /// Input streams by name ([`PaneInput::write_stream`]).
    streams: HashMap<String, InputStream>,
    /// Counts stream uses, to forget the one used least recently.
    uses: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct InputStream {
    /// Bytes of the stream dealt with.
    done: u64,
    /// When it was last used, from [`InputState::uses`].
    used: u64,
}

impl InputState {
    /// The stream named `name`, if the pane knows it, marked used.
    fn known_stream(&mut self, name: &str) -> Option<&mut InputStream> {
        let entry = self.streams.get_mut(name)?;
        self.uses += 1;
        entry.used = self.uses;
        Some(entry)
    }

    /// The stream named `name`, made if it is new.
    fn stream(&mut self, name: &str) -> &mut InputStream {
        self.uses += 1;
        let used = self.uses;
        if !self.streams.contains_key(name) && self.streams.len() >= MAX_INPUT_STREAMS {
            let oldest = self
                .streams
                .iter()
                .min_by_key(|(_, s)| s.used)
                .map(|(n, _)| n.clone());
            if let Some(oldest) = oldest {
                self.streams.remove(&oldest);
            }
        }
        let entry = self.streams.entry(name.to_owned()).or_default();
        entry.used = used;
        entry
    }
}

/// [`InputQueue::push`] with the lock held; the caller wakes the reader.
fn push_locked(state: &mut InputState, bytes: Vec<u8>, limit: usize) -> io::Result<()> {
    if state.closed {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "the pane's input is closed",
        ));
    }
    if bytes.is_empty() {
        return Ok(());
    }
    if state.bytes > 0 && state.bytes + bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "the pane's input queue is full",
        ));
    }
    state.bytes += bytes.len();
    state.chunks.push_back(bytes);
    Ok(())
}

impl InputQueue {
    fn new(cancel: PtyInputCanceller) -> Self {
        Self {
            state: Mutex::default(),
            ready: Condvar::new(),
            cancel,
        }
    }

    fn lock(&self) -> MutexGuard<'_, InputState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues `bytes` unless that would take the queue past `limit` bytes.
    /// A push into an empty queue always fits.
    fn push(&self, bytes: Vec<u8>, limit: usize) -> io::Result<()> {
        let mut state = self.lock();
        push_locked(&mut state, bytes, limit)?;
        drop(state);
        self.ready.notify_one();
        Ok(())
    }

    /// Takes the oldest chunk, waiting for one. `None` once closed.
    fn pop(&self) -> Option<Vec<u8>> {
        let mut state = self.lock();
        loop {
            if state.closed {
                return None;
            }
            if let Some(bytes) = state.chunks.pop_front() {
                state.bytes -= bytes.len();
                return Some(bytes);
            }
            state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Discards queued input, refuses more, and cancels the write in
    /// progress, if any.
    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        state.chunks.clear();
        state.bytes = 0;
        drop(state);
        self.ready.notify_all();
        self.cancel.cancel();
    }
}

/// Closes an input queue when dropped, unless forgotten.
struct CloseOnDrop<'a>(&'a InputQueue);

impl Drop for CloseOnDrop<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Everything the pane thread owns. Not `Send` (the terminal isn't), so it
/// is built on the pane thread.
struct PaneState {
    pty: Pty,
    output: PtyOutput,
    terminal: DefaultTerminal,
    /// The output offset: bytes of output fed to `terminal` so far.
    fed: u64,
    events: Rc<RefCell<EventSink>>,
    /// Closed when the pane thread ends, however it ends (a panic in a job
    /// or the event sink included), so the input thread stops with it.
    input: Arc<InputQueue>,
    /// Set by the PTY reader when it queues a [`Msg::Output`].
    pending: Arc<AtomicBool>,
    /// The PTY reached EOF and everything before it was fed.
    eof: bool,
    /// When EOF came without an exit status yet, the next wait before
    /// checking again.
    eof_poll: Duration,
    /// The program's exit status and when it was seen, once reaped.
    exit: Option<(ExitStatus, Instant)>,
    /// When output last arrived.
    last_output: Instant,
    exit_reported: bool,
    /// Receives each chunk of output after the terminal, if set.
    output_sink: Option<OutputSink>,
}

impl PaneState {
    fn new(
        pty: Pty,
        output: PtyOutput,
        size: PtySize,
        config: PaneConfig,
        events: EventSink,
        replies: Arc<InputQueue>,
        pending: Arc<AtomicBool>,
    ) -> Self {
        let mut terminal = DefaultTerminal::new(baud_vt::Config {
            size: Size::new(size.cols, size.rows),
            scrollback_lines: config.scrollback_lines,
        });
        let events = Rc::new(RefCell::new(events));
        {
            let events = Rc::clone(&events);
            let replies = Arc::clone(&replies);
            terminal.set_osc_handler(Box::new(move |osc| {
                if is_osc_7501_query(osc) {
                    // Queued now, on the pane thread, so it goes ahead of
                    // the engine's replies to whatever follows (a CSI c).
                    let reply = [OSC_7501_SUPPORT_REPLY, osc.reply_terminator()].concat();
                    let _ = replies.push(reply, INPUT_QUEUE_LIMIT + REPLY_ALLOWANCE);
                }
                (events.borrow_mut())(PaneEvent::Osc {
                    data: osc.data.to_vec(),
                    terminator: osc.terminator,
                });
            }));
        }
        let input = Arc::clone(&replies);
        terminal.set_pty_writer(Box::new(move |bytes| {
            // Dropped if the queue is that full; see REPLY_ALLOWANCE.
            let _ = replies.push(bytes.to_vec(), INPUT_QUEUE_LIMIT + REPLY_ALLOWANCE);
        }));
        Self {
            pty,
            output,
            terminal,
            fed: 0,
            events,
            input,
            pending,
            eof: false,
            eof_poll: EOF_POLL_START,
            exit: None,
            last_output: Instant::now(),
            exit_reported: false,
            output_sink: None,
        }
    }

    fn with_output_sink(mut self, sink: Option<OutputSink>) -> Self {
        self.output_sink = sink;
        self
    }

    fn run(mut self, rx: Receiver<Msg>) {
        // Output is buffered that no wakeup will report: feed it a slice at
        // a time, between messages.
        let mut backlog = false;
        loop {
            let msg = if backlog {
                match rx.try_recv() {
                    Ok(msg) => Ok(msg),
                    Err(TryRecvError::Empty) => {
                        backlog = self.feed_slice();
                        self.check_exit();
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => Err(RecvTimeoutError::Disconnected),
                }
            } else {
                match self.wait_limit() {
                    None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    Some(limit) => rx.recv_timeout(limit),
                }
            };
            match msg {
                Ok(Msg::Output) => {
                    self.pending.store(false, Ordering::Release);
                    backlog = self.feed_slice();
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
            (false, Some(_), _) => Some(EXIT_GRACE_POLL),
            (false, None, true) => Some(self.eof_poll),
            (false, None, false) => Some(EXIT_POLL),
        }
    }

    /// Feeds whatever output is buffered to the terminal.
    fn feed_available(&mut self) {
        while self.feed_slice() {}
    }

    /// Feeds up to [`FEED_SLICE`] bytes of buffered output to the terminal.
    /// Returns whether there was any.
    fn feed_slice(&mut self) -> bool {
        match self.output.try_recv_max(FEED_SLICE) {
            Ok(bytes) => {
                self.last_output = Instant::now();
                self.terminal.feed(&bytes);
                self.fed += bytes.len() as u64;
                // EOF may have come with these bytes, its wakeup merged
                // with theirs, so no later wakeup will report it.
                if self.output.is_eof() {
                    self.eof = true;
                }
                if let Some(sink) = &mut self.output_sink {
                    sink(bytes);
                }
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.eof = true;
                false
            }
        }
    }

    /// Reaps the program if it exited, and reports the exit once its output
    /// is all in: at EOF, or (when something else holds the PTY open) once
    /// output has been quiet for [`EXIT_GRACE`], or at most
    /// [`EXIT_GRACE_MAX`] after the exit.
    fn check_exit(&mut self) {
        if self.exit_reported {
            return;
        }
        if self.exit.is_none()
            && let Ok(Some(status)) = self.pty.try_wait()
        {
            self.exit = Some((status, Instant::now()));
        }
        let Some((status, seen)) = self.exit else {
            return;
        };
        if !self.eof {
            if seen.elapsed() < EXIT_GRACE {
                return;
            }
            // Output already read comes before the exit.
            self.feed_available();
            if !self.eof
                && self.last_output.elapsed() < EXIT_GRACE
                && seen.elapsed() < EXIT_GRACE_MAX
            {
                return;
            }
        }
        self.exit_reported = true;
        (self.events.borrow_mut())(PaneEvent::Exited(status));
    }

    fn resize(&mut self, size: PtySize) -> io::Result<()> {
        // Output already read was produced for the old size.
        self.feed_available();
        self.pty.resize(size)?;
        self.terminal.resize(Size::new(size.cols, size.rows));
        Ok(())
    }

    fn kill_program(&mut self) -> io::Result<ExitStatus> {
        let status = self.pty.kill()?;
        if self.exit.is_none() {
            self.exit = Some((status, Instant::now()));
        }
        Ok(status)
    }
}

impl Drop for PaneState {
    fn drop(&mut self) {
        // Runs before the fields drop (and so before the `Pty` kills the
        // program), on a normal stop and while unwinding from a panic alike.
        self.input.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_input_makes_streams_or_pushes_them_out() {
        let mut state = InputState::default();
        state.stream("typed").done = 5;
        // Looking streams up, as subscribes and refused input do, makes
        // none, so however many there are, "typed" stays.
        for i in 0..MAX_INPUT_STREAMS * 2 {
            assert!(state.known_stream(&format!("watch-{i}")).is_none());
        }
        assert_eq!(state.streams.len(), 1);
        assert_eq!(state.known_stream("typed").map(|s| s.done), Some(5));
        // Input to as many other streams pushes the one used least
        // recently out.
        for i in 0..MAX_INPUT_STREAMS {
            state.stream(&format!("other-{i}"));
        }
        assert_eq!(state.streams.len(), MAX_INPUT_STREAMS);
        assert!(state.known_stream("typed").is_none());
    }
}
