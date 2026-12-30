//! A client against a real server: a daemon in this process, over its
//! local socket. The link between them can be cut, and new ones refused,
//! without either knowing. Blocks run `cat` and `sh`. [`quic`] has the same
//! client on the server's network listener.

#![cfg(unix)]

#[path = "client/quic.rs"]
mod quic;

use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baud_client_core::BlockId;
use baud_client_core::client::Client;
use baud_client_core::connection::{ConnectionState, DialError, RetryPolicy};
use baud_client_core::engine::{EngineConfig, Event, PaneState, Refused};
use baud_client_core::link::local::LocalDialer;
use baud_client_core::link::{Dial, Link};
use baud_client_core::vt::{Key, KeyEvent, Mods, Terminal};
use baud_proto::methods::Software;
use baud_proto::methods::session::{
    CellSize, SessionCreate, SessionCreateParams, SessionCreateResult,
};
use baud_server::daemon::{Daemon, DaemonConfig, ShutdownHandle, StartError};
use baud_server::listener::{BindError, ListenerConfig};
use baud_server::network::NetworkConfig;
use baud_server::pty::PtyCommand;

const TIMEOUT: Duration = Duration::from_secs(20);

/// A server on scratch directories, which can be stopped and started
/// again.
struct Server {
    root: PathBuf,
    /// Where its network listener is, if it has one: the port it got the
    /// first time, every time.
    network: Option<SocketAddr>,
    running: Option<(ShutdownHandle, JoinHandle<Result<(), StartError>>)>,
}

impl Server {
    fn start() -> Self {
        Self::start_on(None)
    }

    fn start_on(network: Option<SocketAddr>) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-core-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b.create(&root).unwrap();
        // The listener works on the resolved path (macOS's temp dir sits
        // behind a symlink).
        let root = std::fs::canonicalize(root).unwrap();
        b.create(root.join("run")).unwrap();
        let mut s = Self {
            root,
            network,
            running: None,
        };
        s.resume();
        s
    }

    fn resume(&mut self) {
        let run = self.root.join("run");
        let mut config = DaemonConfig::named("default", run, &self.root.join("state")).unwrap();
        config.command = PtyCommand::new("cat");
        config.network = self.network.map(|bind| {
            let mut network =
                NetworkConfig::new(self.root.join("devices"), self.root.join("host_key"));
            network.bind = bind;
            network.reload_interval = Duration::from_millis(20);
            network
        });
        // A program another test is just spawning may hold a copy of the
        // old server's lock until it execs.
        let deadline = Instant::now() + TIMEOUT;
        let daemon = loop {
            match Daemon::start(config.clone()) {
                Err(StartError::Bind(BindError::AlreadyRunning { .. }))
                    if Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                r => break r.unwrap(),
            }
        };
        if self.network.is_some() {
            self.network = Some(daemon.network_addr().unwrap());
        }
        let shutdown = daemon.shutdown_handle();
        self.running = Some((shutdown, thread::spawn(move || daemon.run())));
    }

    fn stop(&mut self) {
        if let Some((shutdown, thread)) = self.running.take() {
            shutdown.shutdown();
            thread.join().unwrap().unwrap();
        }
    }

    fn dialer(&self) -> LocalDialer {
        LocalDialer {
            path: ListenerConfig::new(self.root.join("run")).socket_path(),
            client: Software {
                name: "core-test".into(),
                version: "0".into(),
            },
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some((shutdown, thread)) = self.running.take() {
            shutdown.shutdown();
            let _ = thread.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

type Stop = Arc<dyn Fn() + Send + Sync>;

/// The network between the client and the server.
#[derive(Clone)]
struct Cable {
    dialer: LocalDialer,
    /// The connection up now, and whether new ones are refused.
    state: Arc<Mutex<(Option<Stop>, bool)>>,
}

impl Cable {
    fn new(server: &Server) -> Self {
        Self {
            dialer: server.dialer(),
            state: Arc::default(),
        }
    }

    fn cut(&self) {
        let mut s = self.state.lock().unwrap();
        s.1 = true;
        if let Some(stop) = s.0.take() {
            stop();
        }
    }

    fn mend(&self) {
        self.state.lock().unwrap().1 = false;
    }
}

impl Dial for Cable {
    fn dial(&self) -> Result<Link, DialError> {
        let mut s = self.state.lock().unwrap();
        if s.1 {
            return Err(DialError {
                message: "the cable is cut".into(),
                fatal: false,
            });
        }
        let mut link = self.dialer.dial()?;
        let stop: Stop = Arc::from(std::mem::replace(&mut link.stop, Box::new(|| {})));
        s.0 = Some(Arc::clone(&stop));
        link.stop = Box::new(move || stop());
        Ok(link)
    }
}

/// A client and what it said so far.
struct Shell {
    client: Client,
    events: Receiver<Event>,
    seen: Vec<Event>,
}

impl Shell {
    fn start(dialer: impl Dial + 'static, retry: RetryPolicy) -> Self {
        let (tx, events) = mpsc::channel();
        let config = EngineConfig {
            retry,
            ..EngineConfig::default()
        };
        let client = Client::start(dialer, config, move |e| {
            let _ = tx.send(e);
        });
        Self {
            client,
            events,
            seen: Vec::new(),
        }
    }

    /// Waits for an event that `f` takes, dropping those before it.
    #[track_caller]
    fn wait<R>(&mut self, what: &str, mut f: impl FnMut(&Event) -> Option<R>) -> R {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(event) = self.events.recv_timeout(left) else {
                panic!("no {what}; before it: {:?}", self.seen);
            };
            let found = f(&event);
            self.seen.push(event);
            if let Some(r) = found {
                self.seen.clear();
                return r;
            }
        }
    }

    fn wait_state(&mut self, what: &str, f: impl Fn(&ConnectionState) -> bool) {
        self.wait(what, |e| match e {
            Event::Connection(s) if f(s) => Some(()),
            _ => None,
        });
    }

    fn connected(&mut self) {
        self.wait_state("connection", |s| *s == ConnectionState::Connected);
    }

    fn create(&self, command: Option<&str>) -> SessionCreateResult {
        let (tx, rx) = mpsc::channel();
        let params = SessionCreateParams {
            label: None,
            command: command.map(|c| vec!["sh".into(), "-c".into(), c.into()]),
        };
        self.client.call::<SessionCreate>(params, move |r| {
            let _ = tx.send(r);
        });
        rx.recv_timeout(TIMEOUT).unwrap().unwrap()
    }

    /// Starts a session and follows its block until it is live.
    fn open(&mut self, command: Option<&str>) -> BlockId {
        let made = self.create(command);
        self.client.attach(made.session);
        let block = BlockId::from(made.block);
        self.client.watch(block.clone());
        self.wait_pane(&block, |s| *s == PaneState::Live);
        block
    }

    fn wait_pane(&mut self, block: &BlockId, f: impl Fn(&PaneState) -> bool) {
        self.wait("pane state", |e| match e {
            Event::Pane { block: b, state } if b == block && f(state) => Some(()),
            _ => None,
        });
    }

    fn screen(&self, block: &BlockId) -> String {
        let block = block.clone();
        self.client.with(move |e| {
            let view = e.pane(&block).unwrap();
            let rows = view.terminal.map(|t| t.snapshot().rows);
            let texts: Vec<String> = rows.iter().flatten().map(|r| r.text()).collect();
            texts.join("\n").trim_end().to_owned()
        })
    }

    #[track_caller]
    fn wait_screen(&mut self, block: &BlockId, f: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let screen = self.screen(block);
            if f(&screen) {
                return screen;
            }
            assert!(Instant::now() < deadline, "the screen stays {screen:?}");
            // Any event may be the one that changed it.
            self.seen
                .extend(self.events.recv_timeout(Duration::from_millis(200)));
        }
    }

    fn type_text(&self, block: &BlockId, text: &str) {
        for c in text.chars() {
            let key = match c {
                '\n' => KeyEvent::press(Key::Enter, Mods::NONE),
                c => KeyEvent::text(c.to_string()),
            };
            self.client.key(block.clone(), key);
        }
    }
}

fn quick() -> RetryPolicy {
    RetryPolicy {
        max_delay: Duration::from_millis(100),
        ..RetryPolicy::default()
    }
}

#[test]
fn typing_shows_up_on_the_screen() {
    let server = Server::start();
    let mut shell = Shell::start(server.dialer(), quick());
    shell.connected();
    let block = shell.open(None);
    shell.type_text(&block, "hello\n");
    // Echoed by the terminal, then by cat.
    shell.wait_screen(&block, |s| s == "hello\nhello");
    // The sessions are listed again after the pane is live, maybe later.
    let deadline = Instant::now() + TIMEOUT;
    let listed = loop {
        let listed = shell.client.with({
            let block = block.clone();
            move |e| {
                let (session, _, b) = e.sessions().block(&block)?;
                Some((Some(&session.id) == e.attached(), b.running))
            }
        });
        if listed.is_some() || Instant::now() > deadline {
            break listed;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(listed, Some((true, true)));
}

#[test]
fn keys_follow_the_modes_the_program_set() {
    let server = Server::start();
    let mut shell = Shell::start(server.dialer(), quick());
    shell.connected();
    let block = shell.open(Some(
        r"stty raw -echo; printf '\033[?1h\033[?2004hready\r\n'; cat -v",
    ));
    shell.wait_screen(&block, |s| s.contains("ready"));
    let up = KeyEvent::press(Key::ArrowUp, Mods::NONE);
    shell.client.key(block.clone(), up);
    shell.client.paste(block.clone(), "a\nb");
    shell.wait_screen(&block, |s| {
        s.contains("^[OA^[[200~a") && s.contains("b^[[201~")
    });
}

#[test]
fn windows_fit_the_viewport() {
    let server = Server::start();
    let mut shell = Shell::start(server.dialer(), quick());
    shell.client.set_viewport(
        Some(CellSize {
            cols: 100,
            rows: 30,
        }),
        false,
    );
    shell.connected();
    let block = shell.open(None);
    let size = |shell: &Shell| {
        let block = block.clone();
        shell.client.with(move |e| {
            e.pane(&block)?
                .terminal
                .map(|t| (t.size().cols, t.size().rows))
        })
    };
    let until = |shell: &mut Shell, want| {
        let deadline = Instant::now() + TIMEOUT;
        while size(shell) != Some(want) {
            assert!(Instant::now() < deadline, "still {:?}", size(shell));
            let _ = shell.events.recv_timeout(Duration::from_millis(50));
        }
    };
    until(&mut shell, (100, 30));
    let smaller = CellSize { cols: 60, rows: 20 };
    shell.client.set_viewport(Some(smaller), true);
    until(&mut shell, (60, 20));
    // The model hears of it too.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let id = block.clone();
        let window = shell
            .client
            .with(move |e| e.sessions().block(&id).map(|(_, w, _)| w.size));
        if window == Some(smaller) {
            break;
        }
        assert!(Instant::now() < deadline, "still {window:?}");
        let _ = shell.events.recv_timeout(Duration::from_millis(50));
    }
}

#[test]
fn what_is_typed_and_printed_while_the_link_is_cut_arrives() {
    let server = Server::start();
    let cable = Cable::new(&server);
    let mut shell = Shell::start(cable.clone(), quick());
    shell.connected();
    // Prints on its own while the client is away.
    let block = shell.open(Some("echo up; read x; echo \"got $x\"; exec cat"));
    shell.wait_screen(&block, |s| s == "up");
    cable.cut();
    shell.wait_state("loss", |s| {
        matches!(s, ConnectionState::Reconnecting { .. })
    });
    shell.type_text(&block, "one\n");
    // It is still there to look at.
    assert_eq!(shell.screen(&block), "up");
    cable.mend();
    shell.connected();
    shell.wait_pane(&block, |s| *s == PaneState::Live);
    shell.wait_screen(&block, |s| s == "up\none\ngot one");

    // Many times over.
    for i in 0..10 {
        cable.cut();
        // What is typed before the client notices may be lost: the server
        // doesn't say what input it got.
        shell.wait_state("loss", |s| {
            matches!(s, ConnectionState::Reconnecting { .. })
        });
        shell.type_text(&block, &format!("line{i}\n"));
        cable.mend();
        shell.connected();
        shell.wait_screen(&block, |s| s.matches(&format!("line{i}\n")).count() >= 1);
    }
}

#[test]
fn a_restarted_server_does_not_get_old_keys() {
    let mut server = Server::start();
    let mut shell = Shell::start(server.dialer(), quick());
    shell.connected();
    let block = shell.open(None);
    shell.type_text(&block, "before\n");
    shell.wait_screen(&block, |s| s == "before\nbefore");
    server.stop();
    shell.wait_state("loss", |s| {
        matches!(s, ConnectionState::Reconnecting { .. })
    });
    shell.type_text(&block, "y\n");
    server.resume();
    let count = shell.wait("discard", |e| match e {
        Event::InputDiscarded { count, .. } => Some(*count),
        _ => None,
    });
    assert_eq!(count, 2);
    shell.wait_pane(&block, |s| *s == PaneState::NotRunning);
    // Its last screen stays, and typing says it goes nowhere.
    assert_eq!(shell.screen(&block), "before\nbefore");
    shell.type_text(&block, "z");
    let why = shell.wait("refusal", |e| match e {
        Event::InputRefused { why, .. } => Some(*why),
        _ => None,
    });
    assert_eq!(why, Refused::NoProgram);
}

#[test]
fn without_a_server_it_is_offline_and_keeps_trying() {
    let mut server = Server::start();
    server.stop();
    let mut shell = Shell::start(server.dialer(), quick());
    let reason = shell.wait("offline", |e| match e {
        Event::Connection(ConnectionState::Offline {
            reason,
            retrying: true,
        }) => Some(reason.clone()),
        _ => None,
    });
    assert!(reason.contains("no server is listening"), "{reason}");
    let block = BlockId::from("block:1");
    shell.client.watch(block.clone());
    shell.type_text(&block, "x");
    let why = shell.wait("refusal", |e| match e {
        Event::InputRefused { why, .. } => Some(*why),
        _ => None,
    });
    assert_eq!(why, Refused::Offline);
    server.resume();
    shell.connected();
    shell.wait_pane(&block, |s| *s == PaneState::Closed);
}

#[test]
fn a_flood_is_acked_to_the_end() {
    let server = Server::start();
    let mut shell = Shell::start(server.dialer(), quick());
    shell.connected();
    let block = shell.open(Some(
        "read x; i=0; while [ $i -lt 40000 ]; do \
         echo \"line $i of a flood that outruns any window\"; i=$((i+1)); done; \
         echo the end; exec cat",
    ));
    shell.type_text(&block, "\n");
    shell.wait_screen(&block, |s| s.ends_with("the end"));
    // The connection is the same one, and echo still works.
    shell.type_text(&block, "ok\n");
    shell.wait_screen(&block, |s| s.ends_with("the end\nok\nok"));
    shell.seen.extend(shell.events.try_iter());
    let reconnected = |e: &Event| matches!(e, Event::Connection(_));
    assert!(!shell.seen.iter().any(reconnected), "{:?}", shell.seen);
}

#[test]
fn a_program_that_exits_closes_its_pane() {
    let server = Server::start();
    let mut shell = Shell::start(server.dialer(), quick());
    shell.connected();
    let block = shell.open(Some("read x; echo bye; exit 3"));
    shell.type_text(&block, "\n");
    // The exit and the stream's end come in either order.
    let (mut code, mut closed, mut detached) = (None, false, false);
    shell.wait("exit, close and detach", |e| {
        match e {
            Event::Exited {
                block: b, code: c, ..
            } if *b == block => code = Some(*c),
            Event::Pane {
                state: PaneState::Closed,
                ..
            } => closed = true,
            // It was the session's only block.
            Event::Attached(None) => detached = true,
            _ => {}
        }
        (code.is_some() && closed && detached).then_some(())
    });
    assert_eq!(code, Some(Some(3)));
    assert!(shell.screen(&block).ends_with("bye"));
}

#[test]
fn dropping_a_client_sends_what_was_typed() {
    let server = Server::start();
    let mut first = Shell::start(server.dialer(), quick());
    first.connected();
    let block = first.open(None);
    first.type_text(&block, "last words\n");
    drop(first);
    let mut second = Shell::start(server.dialer(), quick());
    second.client.watch(block.clone());
    second.wait_pane(&block, |s| *s == PaneState::Live);
    second.wait_screen(&block, |s| s == "last words\nlast words");
}
