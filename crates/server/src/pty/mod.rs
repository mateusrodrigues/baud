//! The PTY layer: runs a program in a new pseudo-terminal and moves bytes in
//! and out of it.
//!
//! [`Pty::spawn`] opens a PTY with [`portable_pty`] (`openpty` plus a
//! `setsid`/`TIOCSCTTY` child on Unix), starts a [`PtyCommand`] in it, and
//! returns two halves:
//!
//! - [`Pty`], the control handle: write input, resize, wait for or poll the
//!   exit status, kill. Dropping it kills the child (if still running) and
//!   stops the reader thread. One per pane.
//! - [`PtyOutput`], the receiver for everything the program prints, filled by
//!   a dedicated reader thread so the blocking reads never run on the
//!   caller's thread. It can move to whichever thread consumes the output.
//!
//! Nothing here depends on an async runtime; an async caller can wrap the
//! blocking calls (`recv`, `wait`) in its own blocking-task facility.
//!
//! This layer carries no policy: it doesn't know about sessions, users or
//! resume. Unix only for now; ConPTY support comes with the Windows server.
//!
//! ```
//! use baud_server::pty::{Pty, PtyCommand, PtySize};
//!
//! let (mut pty, output) =
//!     Pty::spawn(PtyCommand::new("echo").arg("hi").size(PtySize::new(80, 24)))?;
//! let printed: Vec<u8> = output.flatten().collect(); // until EOF
//! assert_eq!(printed, b"hi\r\n");
//! assert!(pty.wait()?.success());
//! # Ok::<(), std::io::Error>(())
//! ```

mod output;

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Write};
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, native_pty_system};
use rustix::event::{PollFd, PollFlags, poll};

pub use output::PtyOutput;
/// The exit status of a PTY's child. On Unix, see
/// [`ExitStatusExt`](std::os::unix::process::ExitStatusExt) for the signal
/// that ended it.
pub use std::process::ExitStatus;

/// A terminal size: character cells, plus the pixel size of the whole text
/// area if the client knows it (zero if not).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
    pub pixel_width: u16,
    pub pixel_height: u16,
}

impl PtySize {
    /// A size in cells, with no pixel size.
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols,
            rows,
            pixel_width: 0,
            pixel_height: 0,
        }
    }

    /// Sets the pixel size of the text area.
    pub const fn with_pixels(mut self, width: u16, height: u16) -> Self {
        self.pixel_width = width;
        self.pixel_height = height;
        self
    }
}

impl Default for PtySize {
    /// 80 columns by 24 rows.
    fn default() -> Self {
        Self::new(80, 24)
    }
}

impl From<PtySize> for portable_pty::PtySize {
    fn from(s: PtySize) -> Self {
        Self {
            cols: s.cols,
            rows: s.rows,
            pixel_width: s.pixel_width,
            pixel_height: s.pixel_height,
        }
    }
}

impl From<portable_pty::PtySize> for PtySize {
    fn from(s: portable_pty::PtySize) -> Self {
        Self {
            cols: s.cols,
            rows: s.rows,
            pixel_width: s.pixel_width,
            pixel_height: s.pixel_height,
        }
    }
}

/// What to run in a new PTY, built like [`std::process::Command`].
///
/// Defaults: the server's environment (plus `SHELL`, which the child always
/// gets), the working directory `$HOME` (from the child's environment, else
/// the passwd entry), and an 80×24 window. The program is looked up on the
/// child's `PATH` unless it contains a `/`.
#[derive(Clone, Debug)]
pub struct PtyCommand {
    /// `None` runs the user's login shell.
    program: Option<OsString>,
    args: Vec<OsString>,
    env: Vec<EnvOp>,
    cwd: Option<PathBuf>,
    size: PtySize,
}

#[derive(Clone, Debug)]
enum EnvOp {
    Set(OsString, OsString),
    Remove(OsString),
    Clear,
}

impl PtyCommand {
    /// Runs `program` with no arguments yet.
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self::with_program(Some(program.as_ref().to_owned()))
    }

    /// Runs the user's shell as a login shell (`argv[0]` is `-` plus the
    /// shell's name, as `login` and tmux do). The shell is `$SHELL` from the
    /// child's environment if it is executable, else the passwd entry's
    /// shell, else `/bin/sh`. A login shell takes no arguments.
    pub fn login_shell() -> Self {
        Self::with_program(None)
    }

    fn with_program(program: Option<OsString>) -> Self {
        Self {
            program,
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            size: PtySize::default(),
        }
    }

    /// True if this runs the login shell rather than a given program.
    pub fn is_login_shell(&self) -> bool {
        self.program.is_none()
    }

    /// Appends an argument.
    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    /// Appends arguments.
    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_owned()));
        self
    }

    /// Sets an environment variable for the child.
    pub fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
        self.env.push(EnvOp::Set(
            key.as_ref().to_owned(),
            value.as_ref().to_owned(),
        ));
        self
    }

    /// Removes an environment variable from the child's environment.
    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        self.env.push(EnvOp::Remove(key.as_ref().to_owned()));
        self
    }

    /// Starts the child from an empty environment instead of the server's.
    /// Variables set after this call still apply. Without `PATH`, give the
    /// program as a path.
    pub fn env_clear(&mut self) -> &mut Self {
        self.env.push(EnvOp::Clear);
        self
    }

    /// Sets the working directory, which must exist.
    pub fn cwd(&mut self, dir: impl Into<PathBuf>) -> &mut Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Sets the initial window size.
    pub fn size(&mut self, size: PtySize) -> &mut Self {
        self.size = size;
        self
    }

    /// The initial window size set with [`size`](Self::size).
    pub fn initial_size(&self) -> PtySize {
        self.size
    }

    fn to_builder(&self) -> CommandBuilder {
        let mut builder = match &self.program {
            None => CommandBuilder::new_default_prog(),
            Some(program) => {
                let mut builder = CommandBuilder::new(program);
                builder.args(&self.args);
                builder
            }
        };
        for op in &self.env {
            match op {
                EnvOp::Set(key, value) => builder.env(key, value),
                EnvOp::Remove(key) => builder.env_remove(key),
                EnvOp::Clear => builder.env_clear(),
            }
        }
        if let Some(cwd) = &self.cwd {
            builder.cwd(cwd);
        }
        builder
    }
}

/// A program running in a PTY: the control half of what [`Pty::spawn`]
/// returns. The other half, [`PtyOutput`], receives its output.
///
/// `write_all`, `resize` and `size` take `&self` and `Pty` is `Sync`, so a
/// pane can share it; waiting and killing take `&mut self`.
///
/// Dropping a `Pty` kills the child if it is still running (as
/// [`kill`](Self::kill) does), reaps it, stops the reader thread and closes
/// every fd it opened. The output receiver then reports EOF. Processes that
/// left the child's session or ignore SIGHUP may outlive it.
pub struct Pty {
    master: Mutex<Box<dyn MasterPty + Send>>,
    /// A dup of the master fd used for input. Writing through our own fd
    /// (rather than `MasterPty::take_writer`) avoids that writer's
    /// send-EOF-on-drop, which can block in `drop` if the child stops
    /// reading.
    input: File,
    child: std::process::Child,
    /// Set once the child is reaped; after that its pid must not be
    /// signalled, since the kernel may have reused it.
    status: Option<ExitStatus>,
    reader: Option<JoinHandle<()>>,
    /// Dropping this wakes the reader thread out of `poll`.
    wake: Option<PipeWriter>,
    shared: Arc<output::Shared>,
}

impl Pty {
    /// Starts `cmd` in a new PTY of `cmd`'s size.
    ///
    /// Fails if the working directory doesn't exist, the program can't be
    /// found or run, a login shell was given arguments, or the PTY or reader
    /// thread can't be created. On failure nothing is left running.
    pub fn spawn(cmd: &PtyCommand) -> io::Result<(Pty, PtyOutput)> {
        // Policy hangs off this call, not inside it. The program-resume
        // engine (OSC 7577) will rebuild a saved command and call `spawn`
        // with it; its trust checks, including "never resume a session as
        // root", run in the resume engine just before that call. Keep this
        // function policy-free so every spawn path shares one mechanism.
        if cmd.is_login_shell() && !cmd.args.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a login shell takes no arguments",
            ));
        }
        // portable-pty quietly falls back to $HOME for a missing directory;
        // a pane should fail loudly instead.
        if let Some(cwd) = &cmd.cwd
            && !cwd.is_dir()
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("working directory {} is not a directory", cwd.display()),
            ));
        }

        let pair = native_pty_system()
            .openpty(cmd.size.into())
            .map_err(io::Error::other)?;

        // Everything that can fail is set up before the child exists, so a
        // failure here leaves nothing to clean up. These fds are
        // close-on-exec, so neither this child nor a concurrent spawn
        // inherits them.
        let raw = pair
            .master
            .as_raw_fd()
            .ok_or_else(|| io::Error::other("PTY master has no file descriptor"))?;
        // SAFETY: `raw` is owned by `pair.master`, which outlives this borrow.
        let master_fd = unsafe { BorrowedFd::borrow_raw(raw) };
        let input = File::from(master_fd.try_clone_to_owned()?);
        let reader_fd = File::from(master_fd.try_clone_to_owned()?);
        // Non-blocking for every user of the master (the flag belongs to the
        // open file, shared by these dups): the reader already waits in
        // `poll`, and writers wait in `poll` too, so a write stuck on a
        // program that never reads input can be cancelled (see `PtyInput`).
        rustix::io::ioctl_fionbio(&input, true)?;
        let (wake_rx, wake_tx) = io::pipe()?;
        let shared = output::Shared::new();

        let child = pair
            .slave
            .spawn_command(cmd.to_builder())
            .map_err(io::Error::other)?;
        // Close our copy of the slave so the reader sees EOF once the child
        // side is gone.
        drop(pair.slave);

        let child: Box<dyn portable_pty::Child> = child;
        let mut child = match child.downcast::<std::process::Child>() {
            Ok(child) => *child,
            Err(mut other) => {
                let _ = other.kill();
                let _ = other.wait();
                return Err(io::Error::other(
                    "portable-pty returned an unknown child type",
                ));
            }
        };

        let reader = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name(format!("pty-reader-{}", child.id()))
                .spawn(move || output::reader_loop(reader_fd, wake_rx, shared))
        };
        let reader = match reader {
            Ok(reader) => reader,
            Err(e) => {
                let _ = ChildKiller::kill(&mut child);
                let _ = child.wait();
                return Err(e);
            }
        };

        let pty = Pty {
            master: Mutex::new(pair.master),
            input,
            child,
            status: None,
            reader: Some(reader),
            wake: Some(wake_tx),
            shared: Arc::clone(&shared),
        };
        Ok((pty, PtyOutput::new(shared)))
    }

    /// The child's process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Writes input (keystrokes, pastes) to the program, blocking until the
    /// kernel takes all of it. Blocks if the program stops reading input and
    /// the PTY's input queue fills up.
    pub fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        write_all_polled(&self.input, bytes, None)
    }

    /// A second handle for writing input, which can move to another thread
    /// (for example one that does nothing but write, so a blocked write never
    /// stalls whoever reads the output). It writes through its own dup of the
    /// master fd, so it keeps the PTY open until it is dropped as well. Its
    /// writes can be cancelled from another thread; see
    /// [`PtyInput::canceller`].
    pub fn input(&self) -> io::Result<PtyInput> {
        let (cancel_rx, cancel_tx) = io::pipe()?;
        Ok(PtyInput {
            file: self.input.try_clone()?,
            cancel_rx,
            cancel_tx: Arc::new(Mutex::new(Some(cancel_tx))),
        })
    }

    /// Sets the window size; the kernel sends the program SIGWINCH.
    pub fn resize(&self, size: PtySize) -> io::Result<()> {
        self.master_lock()
            .resize(size.into())
            .map_err(io::Error::other)
    }

    /// The window size as the kernel has it.
    pub fn size(&self) -> io::Result<PtySize> {
        self.master_lock()
            .get_size()
            .map(Into::into)
            .map_err(io::Error::other)
    }

    /// Returns the exit status if the child has exited, without blocking.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.status.is_none() {
            self.status = self.child.try_wait()?;
        }
        Ok(self.status)
    }

    /// Blocks until the child exits and returns its status. Output may still
    /// be buffered in [`PtyOutput`] afterwards.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        match self.status {
            Some(status) => Ok(status),
            None => {
                let status = self.child.wait()?;
                self.status = Some(status);
                Ok(status)
            }
        }
    }

    /// Kills the child and returns its exit status. Sends SIGHUP (as a
    /// closing terminal would), waits up to about 200 ms, then sends
    /// SIGKILL. Does nothing if it has already exited.
    pub fn kill(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.try_wait()? {
            return Ok(status);
        }
        // Only this handle reaps the child, so until `wait` succeeds its pid
        // can't be reused and signalling it is safe.
        ChildKiller::kill(&mut self.child)?;
        self.wait()
    }

    fn master_lock(&self) -> std::sync::MutexGuard<'_, Box<dyn MasterPty + Send>> {
        self.master.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Writes input to a PTY's program from any thread; see [`Pty::input`].
#[derive(Debug)]
pub struct PtyInput {
    file: File,
    /// Becomes readable (hung up) once the write end is dropped.
    cancel_rx: PipeReader,
    cancel_tx: Arc<Mutex<Option<PipeWriter>>>,
}

impl PtyInput {
    /// Same as [`Pty::write_all`]. Fails (usually with EIO) once nothing
    /// holds the terminal's other side open, and with
    /// [`io::ErrorKind::Interrupted`] once cancelled. Some of the bytes may
    /// have been written when it fails.
    pub fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        write_all_polled(&self.file, bytes, Some(&self.cancel_rx))
    }

    /// A handle that cancels this input's writes from another thread: the
    /// one waiting now, if any, and every later one that would have to wait.
    /// A program that never reads its input (while something keeps the PTY
    /// open) would otherwise block a writer forever.
    pub fn canceller(&self) -> PtyInputCanceller {
        PtyInputCanceller(Arc::clone(&self.cancel_tx))
    }
}

/// Cancels a [`PtyInput`]'s writes; see [`PtyInput::canceller`].
#[derive(Clone, Debug)]
pub struct PtyInputCanceller(Arc<Mutex<Option<PipeWriter>>>);

impl PtyInputCanceller {
    /// Cancels for good. Idempotent.
    pub fn cancel(&self) {
        // Closing the pipe's write end wakes the writer's `poll`.
        drop(self.0.lock().unwrap_or_else(|e| e.into_inner()).take());
    }
}

/// `write_all` for the non-blocking master: waits in `poll` whenever the
/// PTY's input queue is full, and gives up if `cancel` becomes readable.
fn write_all_polled(file: &File, mut bytes: &[u8], cancel: Option<&PipeReader>) -> io::Result<()> {
    while !bytes.is_empty() {
        match (&*file).write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait_writable(file, cancel)?,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Waits until `file` may take more input (or has hung up, which the next
/// write reports), or `cancel` is readable.
fn wait_writable(file: &File, cancel: Option<&PipeReader>) -> io::Result<()> {
    let mut fds = vec![PollFd::new(file, PollFlags::OUT)];
    if let Some(cancel) = cancel {
        fds.push(PollFd::new(cancel, PollFlags::IN));
    }
    loop {
        match poll(&mut fds, None) {
            Ok(_) => break,
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    if fds.get(1).is_some_and(|c| !c.revents().is_empty()) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "PTY write cancelled",
        ));
    }
    Ok(())
}

impl std::fmt::Debug for Pty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pty")
            .field("pid", &self.child.id())
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.kill();
        // Stop the reader whether it is waiting for room in the buffer or in
        // `poll` (a process outside the child may still hold the slave open,
        // so EOF might never come).
        self.shared.shut_down();
        drop(self.wake.take());
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        // The master and input fds close as the fields drop, which hangs up
        // the terminal for anything still attached to it.
    }
}
