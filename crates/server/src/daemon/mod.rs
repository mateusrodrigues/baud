//! The server main loop: the [listener](crate::listener), the
//! [model](crate::model), [panes](crate::pane), [persistence](crate::persist)
//! and the [event bus](crate::events) run together as one daemon.
//!
//! [`Daemon::start`] binds the local socket, opens the state directory,
//! recovers the model and, if [`DaemonConfig::network`] asks for it, starts
//! the QUIC listener (see [`crate::network`]); [`Daemon::run`] serves until [`ShutdownHandle::shutdown`]
//! is called or, with [`DaemonConfig::stop_on_signals`], SIGTERM or SIGINT
//! arrives. The `baud-server` binary is a thin wrapper around this.
//!
//! # Ownership and threads
//!
//! One thread owns the model: the thread that calls [`Daemon::run`], the
//! *main loop*. It also owns the [`Store`] and every block's [`Pane`]
//! handle, and it is the only publisher on the [`EventBus`]. Every other
//! thread reaches the model by sending the main loop a message on one
//! channel and, if it needs an answer, waiting for the reply:
//!
//! ```text
//!   acceptor thread ──spawns──▶ connection threads ──calls──┐
//!        │ (poll: socket + wake-up)                         ▼
//!        └──shutdown──────────────────────────────▶ main loop ──▶ model, store
//!   pane threads ──title, status, exit──────────────────────▲          │
//!                                                           event bus ◀┘
//! ```
//!
//! - **Connection threads**, one per client (local or QUIC: a QUIC
//!   connection's streams are bridged to the same code, see `quic`),
//!   read requests, check each against the connection's
//!   [`Authority`](crate::network::Authority) and the access its method
//!   declares (the [scope checker](crate::network::scopes)), answer the
//!   handshake and introspection calls themselves, and send everything that
//!   reads or changes the model to the main loop as a typed call, and the
//!   calls on the network listener too (`devices.*` and the host key
//!   rotation, see `admin`), since a rotation tells every connection. A
//!   connection that asked for frames in the handshake also has a writer
//!   thread, and carries the data plane (see [below](self#the-data-plane)).
//! - **Pane threads** report what the main loop needs (title changes from
//!   OSC 0 and 2, OSC 7501 status reports, new prompts from OSC 133 A, OSC
//!   9;4 progress, OSC 7 working directories when
//!   [`DaemonConfig::cwd_reports`] is on, OSC 52 clipboard writes, and the
//!   program's exit) through each pane's event sink, which only sends a
//!   message and so never blocks the pane. OSC 7501 is parsed there, on the
//!   pane thread, so only valid reports reach the main loop; the support
//!   query was already answered by the pane and is dropped. OSC 7577 is
//!   checked there too (MAC, time, strict parse, a lookup of the reported
//!   pid), so only authenticated reports reach the main loop. OSC 7, 52 and
//!   9;4 are parsed there as well; OSC 52 reads are dropped, never
//!   answered. Other OSC sequences are dropped.
//!   Nothing runs inside the VT engine's callbacks but that parse and send.
//! - **The main loop** handles one message at a time. A model change is
//!   recorded with [`Store::record`] (durable before anyone hears of it),
//!   then its events are published, then the panes whose size changed are
//!   resized. Layout, focus, active window and label events come from
//!   comparing the model with what was last published (see
//!   `layout_events`), so no operation can forget one. Pane events are placed in their block's current session and
//!   window as they are published ([`Event::pane`]).
//!
//! Messages rather than a lock on the model: the pane threads must never
//! wait for a model operation (which may wait for an fsync), every event is
//! published in the order its change was made, and the model never has two
//! writers. The price is that a slow operation delays the others, which a
//! single local user doesn't notice.
//!
//! # Panes
//!
//! A method that makes a block starts its program first, at the size the
//! block will have, and only then changes the model, so a program that can't
//! start fails the call and leaves nothing behind. When a program exits,
//! the main loop publishes [`Event::ProcessExited`] and closes its block (and
//! so maybe its window and session). Closed blocks' panes are dropped on
//! their own threads, since killing a program can take a moment.
//!
//! Each running block keeps its program status table (OSC 7501) next to its
//! pane, in memory only, and every change to it is published as one
//! [`Event::StatusChanged`]. The table goes with the block when its program
//! exits; saving done and error records across restarts is not done yet.
//! Its program resume table (OSC 7577) sits next to it; each change is
//! published as one [`Event::ResumeChanged`] naming only the records'
//! owners. The main loop checks each report's owner (the server's user, in
//! the pane's session) before the table takes it. Each pane's first process
//! gets a fresh token, unless the server runs as root (see
//! [`crate::resume`]).
//!
//! OSC 9;4 progress drives the root status record until the block's first
//! OSC 7501 report. OSC 7 reports, when the config turns them on, are
//! published as [`Event::CwdChanged`] when the folder changes; a report
//! naming another machine is ignored. An OSC 52 write goes to one
//! connection only, the person's active client (see `clipboard`), as a
//! `client.set_clipboard` notification, and never on the bus.
//!
//! Blocks restored from a previous run have no pane: they keep their place
//! in the layout and list as not running. With program resume on
//! ([`DaemonConfig::resume`]), [`Daemon::run`] starts a program for each
//! before it serves anyone: the program a resume record names, if one
//! passes the trust rules and the gates of [`crate::resume::gates`], else
//! the default command; each gets an [`Event::BlockRestarted`]. Resume
//! records then go to the resume journal as they change, fsynced before
//! their event is published, and a record is marked as tried, durably,
//! before its program starts. The journal is sealed under a key from the
//! OS keystore; while the keystore is locked, restored blocks stay not
//! running, and get their programs once it gives the key.
//!
//! [`Event::BlockRestarted`]: crate::events::Event::BlockRestarted
//!
//! # The data plane
//!
//! Pane output doesn't pass through the main loop. Each pane has a tap that
//! its output sink feeds on the pane thread, and that keeps the latest
//! output for clients that resume. A connection that subscribes to a block
//! (`block.subscribe`) asks the main loop only to find the pane, then
//! attaches to its tap on the pane thread, between two chunks of output: the
//! tap queues a snapshot of the terminal (or, for a resume, the retained
//! output from the client's offset) in the connection's outbox, and from
//! then on the pane's output. The connection's writer thread sends them as
//! snapshot and output frames, and the connection thread matches the
//! client's acks to them; output is coalesced to about one frame per 16 ms,
//! but not just after the client types into the pane. Each pane sends only
//! while its unacked output fits in its window, which the acks time and
//! size, and a client that falls more
//! than about two windows behind gets a snapshot of the screen, taken on the
//! pane thread, instead of the output it missed. `block.scrollback` reads
//! older lines the same way, on the pane thread. Input frames go
//! straight from the connection thread to the pane's input queue. When a
//! block closes, the main loop closes its tap, which ends each subscriber's
//! stream with a closed frame. The `data` module has the details.
//!
//! # Shutdown
//!
//! In this order: stop accepting connections (on the socket and on QUIC),
//! close the open ones, stop
//! every program (their exits are not recorded, so the layout survives the
//! restart), record the model a last time, then remove the socket (unless
//! a service manager bound it: under socket activation it stays, for the
//! next start) and release the lock, so a new server can't start before
//! this one is done with the state directory.
//!
//! [`Store`]: crate::persist::Store
//! [`Store::record`]: crate::persist::Store::record
//! [`Pane`]: crate::pane::Pane
//! [`EventBus`]: crate::events::EventBus
//! [`Event::pane`]: crate::events::Event::pane
//! [`Event::ProcessExited`]: crate::events::Event::ProcessExited
//! [`Event::CwdChanged`]: crate::events::Event::CwdChanged

mod admin;
mod clipboard;
mod conn;
mod core;
mod data;
mod feed;
mod layout_events;
mod quic;

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, poll};

use crate::events::EventBus;
use crate::listener::{AcceptError, BindError, Listener, ListenerConfig};
use crate::model::SizePolicy;
use crate::network::{NetworkConfig, NetworkStats};
use crate::pane::PaneConfig;
use crate::persist::{self, PersistError, Recovery, Store};
use crate::pty::PtyCommand;
use crate::resume::ResumeConfig;
use crate::resume::engine::Engine;

use self::core::{Core, Msg};
pub use self::data::DataStats;
use self::quic::Network;
use baud_auth::PublicKey;

/// The name the server gives in the handshake.
pub const SERVER_NAME: &str = "baud-server";

/// Everything [`Daemon::start`] needs.
#[derive(Clone, Debug)]
pub struct DaemonConfig {
    /// Where the local socket goes.
    pub listener: ListenerConfig,
    /// This server's own state directory, which holds its snapshot and
    /// journal (`servers/<name>` under the state directory, see
    /// [`persist::paths`]).
    pub state_dir: PathBuf,
    /// What a new block runs when the call doesn't name a program: the
    /// user's login shell by default. Its size is ignored; each block's
    /// program starts at the block's size.
    pub command: PtyCommand,
    pub pane: PaneConfig,
    /// The default size policy for sessions that don't set their own.
    pub size_policy: SizePolicy,
    pub persist: persist::Options,
    /// Make SIGTERM and SIGINT shut the server down cleanly. The handlers
    /// go in before anything else [`Daemon::start`] does, so a signal that
    /// comes while the socket is bound or the journal replayed still ends in
    /// a clean shutdown (as soon as [`Daemon::run`] starts). They only write
    /// a byte to the main loop's wake-up socket, and are removed when the
    /// daemon is done. Off by default: a process has one set of signal
    /// handlers, so only the program that owns the process should ask.
    pub stop_on_signals: bool,
    /// Act on OSC 7 working directory reports: publish each change as
    /// [`Event::CwdChanged`](crate::events::Event::CwdChanged). Off by
    /// default; a report that names another machine (a shell over SSH) is
    /// ignored either way.
    pub cwd_reports: bool,
    /// The QUIC listener, off (`None`) by default. When set, the daemon
    /// doesn't start unless the listener can: its host key, its
    /// authorized_devices file and its UDP socket.
    pub network: Option<NetworkConfig>,
    /// Program resume, off (`None`) by default. When set, each block's
    /// resume records are kept in the resume journal, and when the daemon
    /// runs, every block restored from a previous run gets a program
    /// again: its resumed program if a record passes the trust rules, else
    /// [`command`](Self::command). Off, restored blocks stay not running.
    pub resume: Option<ResumeConfig>,
}

impl DaemonConfig {
    /// A config with the defaults for everything but the two places.
    pub fn new(listener: ListenerConfig, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            listener,
            state_dir: state_dir.into(),
            command: PtyCommand::login_shell(),
            pane: PaneConfig::default(),
            size_policy: SizePolicy::default(),
            persist: persist::Options::default(),
            stop_on_signals: false,
            cwd_reports: false,
            network: None,
            resume: None,
        }
    }

    /// The server named `name`: its socket under `runtime_dir` (normally
    /// `$XDG_RUNTIME_DIR`) and its state in `servers/<name>` under
    /// `state_dir` (normally [`persist::paths::state_dir`]).
    pub fn named(
        name: &str,
        runtime_dir: impl Into<PathBuf>,
        state_dir: &Path,
    ) -> Result<Self, StartError> {
        // The state directory allows a leading dot; the socket name doesn't.
        if name.starts_with('.') {
            return Err(StartError::Config(format!(
                "invalid server name {name:?}: it can't start with a dot"
            )));
        }
        let server_dir = persist::paths::server_dir(state_dir, name)
            .map_err(|e| StartError::Config(e.to_string()))?;
        let listener = ListenerConfig::new(runtime_dir).name(name);
        Ok(Self::new(listener, server_dir))
    }
}

/// Why [`Daemon::start`] or [`Daemon::run`] failed.
#[derive(Debug)]
pub enum StartError {
    /// The configuration doesn't make sense (a bad server name, say).
    Config(String),
    /// The socket couldn't be set up, or another server holds it.
    Bind(BindError),
    /// The saved state couldn't be read or repaired.
    Persist(PersistError),
    /// The network listener couldn't start.
    Network(String),
    Io(io::Error),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(e) => f.write_str(e),
            Self::Bind(e) => e.fmt(f),
            Self::Persist(e) => write!(f, "cannot load saved state: {e}"),
            Self::Network(e) => write!(f, "cannot start the network listener: {e}"),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(_) | Self::Network(_) => None,
            Self::Bind(e) => Some(e),
            Self::Persist(e) => Some(e),
            Self::Io(e) => Some(e),
        }
    }
}

impl From<io::Error> for StartError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// A started server, ready to [`run`](Self::run).
pub struct Daemon {
    listener: Listener,
    core: Core,
    rx: Receiver<Msg>,
    tx: Sender<Msg>,
    bus: EventBus,
    recovery: Recovery,
    stats: Arc<DataStats>,
    network: Option<Network>,
    wake: Wake,
    _signals: Signals,
}

impl fmt::Debug for Daemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Daemon")
            .field("listener", &self.listener)
            .field("recovery", &self.recovery)
            .finish_non_exhaustive()
    }
}

impl Daemon {
    /// Binds the socket, then opens the state directory and recovers the
    /// model. Binding first takes the server's lock, so a second server with
    /// the same name fails with [`BindError::AlreadyRunning`] before it
    /// touches the state directory.
    pub fn start(config: DaemonConfig) -> Result<Self, StartError> {
        Self::start_with(config, Listener::bind)
    }

    /// As [`start`](Self::start), but serves on `socket`, a listening socket
    /// a service manager bound and passed in (socket activation), instead of
    /// binding one. It must be a Unix stream socket at
    /// `config.listener`'s path; see [`Listener::from_activated`]. The
    /// socket stays in place when the daemon stops, so the service manager
    /// can start it again on the next connection.
    pub fn start_activated(config: DaemonConfig, socket: OwnedFd) -> Result<Self, StartError> {
        Self::start_with(config, |listener| {
            Listener::from_activated(socket, listener)
        })
    }

    fn start_with(
        config: DaemonConfig,
        listen: impl FnOnce(&ListenerConfig) -> Result<Listener, BindError>,
    ) -> Result<Self, StartError> {
        let wake = Wake::new()?;
        let signals = if config.stop_on_signals {
            Signals::register(&wake)?
        } else {
            Signals::default()
        };
        let listener = listen(&config.listener).map_err(StartError::Bind)?;
        // Polled by the acceptor; accepting must never block once polled.
        listener.set_nonblocking(true)?;
        let (store, model) =
            Store::open(&config.state_dir, config.persist.clone()).map_err(StartError::Persist)?;
        let recovery = store.recovery().clone();
        let resume = match &config.resume {
            Some(c) => {
                let (engine, notes) = Engine::start(c, &config.state_dir)?;
                for note in notes {
                    log(format_args!("{note}"));
                }
                Some(engine)
            }
            None => None,
        };
        let network = config.network.as_ref().map(Network::start).transpose()?;
        let bus = EventBus::new();
        let (tx, rx) = mpsc::channel();
        let admin = network.as_ref().map(Network::admin);
        let core = Core::new(
            model,
            store,
            bus.clone(),
            tx.clone(),
            &config,
            resume,
            admin,
        );
        Ok(Self {
            listener,
            core,
            rx,
            tx,
            bus,
            recovery,
            stats: Arc::default(),
            network,
            wake,
            _signals: signals,
        })
    }

    /// The socket clients connect to.
    pub fn socket_path(&self) -> &Path {
        self.listener.path()
    }

    /// What opening the state directory found and repaired.
    pub fn recovery(&self) -> &Recovery {
        &self.recovery
    }

    /// The bus every change is published on, for in-process subscribers.
    pub fn events(&self) -> EventBus {
        self.bus.clone()
    }

    /// What the data plane has cost so far, as it runs.
    pub fn data_stats(&self) -> Arc<DataStats> {
        Arc::clone(&self.stats)
    }

    /// The UDP address the QUIC listener is bound to, if it runs.
    pub fn network_addr(&self) -> Option<SocketAddr> {
        self.network.as_ref().and_then(|n| n.local_addr().ok())
    }

    /// The server's host key, which clients pin, if the QUIC listener
    /// runs: the one new connections get (`server.rotate_host_key`
    /// changes it).
    pub fn host_key(&self) -> Option<PublicKey> {
        self.network.as_ref().map(|n| n.admin().host_key())
    }

    /// What the QUIC listener has done so far, if it runs.
    pub fn network_stats(&self) -> Option<Arc<NetworkStats>> {
        self.network.as_ref().map(Network::stats)
    }

    /// A handle that stops [`run`](Self::run) from any thread.
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            wake: Arc::clone(&self.wake.write),
        }
    }

    /// Serves clients until shut down, then cleans up as the
    /// [module docs](self#shutdown) describe.
    pub fn run(self) -> Result<(), StartError> {
        let Self {
            listener,
            mut core,
            rx,
            tx,
            bus: _,
            recovery: _,
            stats,
            network,
            wake,
            _signals,
        } = self;
        // Restored blocks get their programs back before anyone connects,
        // unless the journal key isn't here yet: then a thread waits for it.
        core.watch_resume_key(&tx)?;
        core.restart_restored();
        let conns = Connections {
            stats,
            ..Connections::default()
        };
        if let Some(network) = &network {
            network.serve(tx.clone(), conns.clone(), Arc::clone(&conns.stats));
        }
        let acceptor = {
            let conns = conns.clone();
            thread::Builder::new()
                .name("baud-accept".into())
                .spawn(move || accept_loop(listener, &wake.read, &tx, &conns))?
        };

        while let Ok(msg) = rx.recv() {
            if core.handle(msg).is_break() {
                break;
            }
        }

        // Calls still queued are dropped with the channel, which wakes their
        // connection threads.
        drop(rx);
        let listener = acceptor.join();
        let threads = conns.close_all();
        if let Some(network) = &network {
            network.stop_accepting();
        }
        for thread in threads {
            let _ = thread.join();
        }
        if let Some(network) = network {
            network.shutdown();
        }
        let listener = listener.map_err(|_| io::Error::other("the accept thread panicked"))?;
        core.shutdown();
        drop(listener);
        Ok(())
    }
}

/// Stops a running [`Daemon`]. Cheap to clone; any thread may call it.
#[derive(Clone, Debug)]
pub struct ShutdownHandle {
    wake: Arc<UnixStream>,
}

impl ShutdownHandle {
    /// Asks the daemon to shut down. Returns at once; [`Daemon::run`]
    /// returns when the shutdown is done.
    pub fn shutdown(&self) {
        // Non-blocking: if the socket is full, a wake-up is already pending.
        let _ = (&*self.wake).write(&[1]);
    }
}

/// A socket pair the acceptor polls next to the listener: writing a byte
/// (from a signal handler or a [`ShutdownHandle`]) stops it.
struct Wake {
    read: UnixStream,
    write: Arc<UnixStream>,
}

impl Wake {
    fn new() -> io::Result<Self> {
        let (read, write) = UnixStream::pair()?;
        write.set_nonblocking(true)?;
        Ok(Self {
            read,
            write: Arc::new(write),
        })
    }
}

/// Signal handlers that write to the wake-up socket, removed on drop.
#[derive(Default)]
struct Signals(Vec<signal_hook::SigId>);

impl Signals {
    fn register(wake: &Wake) -> io::Result<Self> {
        let mut signals = Self::default();
        for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            let write = wake.write.try_clone()?;
            // On failure, `signals` unregisters what went in already.
            signals
                .0
                .push(signal_hook::low_level::pipe::register(signal, write)?);
        }
        Ok(signals)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for id in self.0.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

/// The open connections, so shutdown can close them and wait for their
/// threads.
#[derive(Clone, Default)]
struct Connections {
    inner: Arc<Mutex<ConnState>>,
    stats: Arc<DataStats>,
}

/// Ends a connection's transport, so its thread's blocked read fails.
type Closer = Box<dyn Fn() + Send>;

#[derive(Default)]
struct ConnState {
    next: u64,
    open: HashMap<u64, (Closer, JoinHandle<()>)>,
    closing: bool,
}

impl Connections {
    fn lock(&self) -> std::sync::MutexGuard<'_, ConnState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Serves `stream` on a new thread.
    fn spawn(&self, stream: UnixStream, tx: Sender<Msg>) -> io::Result<()> {
        let handle = stream.try_clone()?;
        let stats = Arc::clone(&self.stats);
        self.spawn_with(
            Box::new(move || {
                let _ = handle.shutdown(std::net::Shutdown::Both);
            }),
            move || conn::serve(stream, &tx, &stats),
        )
    }

    /// Runs `serve` on a new connection thread; `close` ends its
    /// transport at shutdown. Once shutdown has begun, closes it at once
    /// instead.
    fn spawn_with(&self, close: Closer, serve: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let mut state = self.lock();
        if state.closing {
            close();
            return Ok(());
        }
        let id = state.next;
        state.next += 1;
        let this = self.clone();
        let thread = thread::Builder::new()
            .name(format!("baud-conn-{id}"))
            .spawn(move || {
                serve();
                // Forget it unless shutdown has taken it to join.
                this.lock().open.remove(&id);
            })?;
        state.open.insert(id, (close, thread));
        Ok(())
    }

    /// Ends every connection's transport, which ends its thread's read.
    /// Returns the threads, to wait for.
    fn close_all(&self) -> Vec<JoinHandle<()>> {
        let open = {
            let mut state = self.lock();
            state.closing = true;
            std::mem::take(&mut state.open)
        };
        for (close, _) in open.values() {
            close();
        }
        open.into_values().map(|(_, thread)| thread).collect()
    }
}

/// The acceptor thread: hands each connection that passes the peer check to
/// its own thread, until the wake-up socket is readable. Returns the
/// listener, so the socket stays bound (and the lock held) until the main
/// loop has finished with the state directory.
fn accept_loop(
    listener: Listener,
    wake: &UnixStream,
    tx: &Sender<Msg>,
    conns: &Connections,
) -> Listener {
    /// Tells the main loop to shut down however this thread ends: the main
    /// loop's channel never disconnects (it holds a sender itself), so a
    /// panic here must not leave it waiting.
    struct NotifyShutdown<'a>(&'a Sender<Msg>);
    impl Drop for NotifyShutdown<'_> {
        fn drop(&mut self) {
            let _ = self.0.send(Msg::Shutdown);
        }
    }
    let _shutdown = NotifyShutdown(tx);
    loop {
        let mut fds = [
            PollFd::new(&listener, PollFlags::IN),
            PollFd::new(wake, PollFlags::IN),
        ];
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => {
                log(format_args!("cannot wait for connections: {e}"));
                break;
            }
        }
        if !fds[1].revents().is_empty() {
            break;
        }
        if fds[0].revents().is_empty() {
            continue;
        }
        match listener.accept() {
            Ok(conn) => {
                let (stream, _peer) = conn.into_parts();
                // Accepted sockets inherit O_NONBLOCK on macOS and the BSDs.
                let served = stream
                    .set_nonblocking(false)
                    .and_then(|()| conns.spawn(stream, tx.clone()));
                if let Err(e) = served {
                    log(format_args!("cannot serve a connection: {e}"));
                }
            }
            Err(AcceptError::Rejected(r)) => log(format_args!("{r}")),
            Err(AcceptError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionAborted
                ) => {}
            Err(AcceptError::Io(e)) => {
                // Out of file descriptors, say: don't spin on it.
                log(format_args!("accept failed: {e}"));
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    listener
}

/// Logs to stderr, which the service manager collects.
pub(crate) fn log(args: fmt::Arguments<'_>) {
    eprintln!("{SERVER_NAME}: {args}");
}
