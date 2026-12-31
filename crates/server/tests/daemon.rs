//! The daemon end to end: a server on a scratch runtime and state
//! directory, driven over its socket with the control plane, as a client
//! would. Blocks run `cat` (which waits quietly) or `sh` scripts, so these
//! need a Unix system with both on `PATH`.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baud_proto::frame::{self, Frame, FrameType, InputOutcome, PaneHandle, SnapshotHeader};
use baud_proto::methods::block::{ScrollbackResult, SubscribeResult};
use baud_proto::methods::session::{
    CellSize, Closed, SessionCreateResult, SessionInfo, SessionListResult,
};
use baud_proto::{ErrorCode, PROTOCOL_VERSION};
use baud_server::daemon::{Daemon, DaemonConfig, ShutdownHandle, StartError};
use baud_server::events::{Delivery, Event, EventBus, Filter, Subscription};
use baud_server::listener::{BindError, ListenerConfig, connect};
use baud_server::model::{Model, Size, SizePolicy};
use baud_server::persist::{self, JOURNAL_FILE, Store};
use baud_server::pty::PtyCommand;
use baud_vt::{Config as VtConfig, DefaultTerminal, Size as VtSize, Terminal};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

// ---- Scratch directories ----

/// A runtime directory and a state directory, removed on drop.
struct Dirs {
    root: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-daemon-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b.create(&root).unwrap();
        b.create(root.join("run")).unwrap();
        // The listener works on the resolved path (macOS's temp dir sits
        // behind a symlink).
        Self {
            root: std::fs::canonicalize(root).unwrap(),
        }
    }

    fn runtime(&self) -> PathBuf {
        self.root.join("run")
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn server_state(&self) -> PathBuf {
        persist::paths::server_dir(&self.state(), "default").unwrap()
    }

    fn socket(&self) -> PathBuf {
        ListenerConfig::new(self.runtime()).socket_path()
    }

    fn config(&self) -> DaemonConfig {
        let mut config = DaemonConfig::named("default", self.runtime(), &self.state()).unwrap();
        config.command = PtyCommand::new("cat");
        config
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ---- A running server ----

struct Server {
    shutdown: ShutdownHandle,
    events: EventBus,
    thread: Option<JoinHandle<Result<(), StartError>>>,
    /// Dropped after the server stops (fields drop after `drop` runs).
    _watchdog: Watchdog,
}

impl Server {
    fn start(config: DaemonConfig) -> Self {
        let daemon = Daemon::start(config).unwrap();
        let shutdown = daemon.shutdown_handle();
        let events = daemon.events();
        let thread = thread::spawn(move || daemon.run());
        Self {
            shutdown,
            events,
            thread: Some(thread),
            _watchdog: Watchdog::start(),
        }
    }

    fn stop(mut self) {
        self.shutdown.shutdown();
        self.thread.take().unwrap().join().unwrap().unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(t) = self.thread.take() {
            self.shutdown.shutdown();
            let _ = t.join();
        }
    }
}

/// How long a test may run with its server, its stop included.
const WATCHDOG: Duration = Duration::from_secs(120);

/// Fails a test that hangs, instead of leaving CI to time the job out with
/// nothing to show: if it isn't dropped within [`WATCHDOG`], it prints every
/// thread's stack (with `sample` on macOS, `gdb` elsewhere, where they can
/// attach) and aborts the test binary.
struct Watchdog {
    /// Dropping it tells the watchdog thread the test is done.
    _done: mpsc::Sender<()>,
}

impl Watchdog {
    fn start() -> Self {
        let test = thread::current().name().unwrap_or("a test").to_owned();
        let (done, wait) = mpsc::channel::<()>();
        thread::spawn(move || {
            if let Err(RecvTimeoutError::Timeout) = wait.recv_timeout(WATCHDOG) {
                dump_stacks_and_abort(&test);
            }
        });
        Self { _done: done }
    }
}

fn dump_stacks_and_abort(test: &str) -> ! {
    // Only the first test to hang dumps and aborts: another one's dump would
    // race it for the same process, and could abort before it is printed.
    static DUMPING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = DUMPING.lock().unwrap_or_else(|e| e.into_inner());
    // Straight to stderr: the test harness captures `eprintln!`, and the
    // abort below would lose what it captured.
    let mut err = std::io::stderr();
    let _ = writeln!(
        err,
        "{test} still running after {WATCHDOG:?}; thread stacks:"
    );
    let pid = std::process::id().to_string();
    let out = if cfg!(target_os = "macos") {
        let file = std::env::temp_dir().join(format!("baud-hang-{pid}.txt"));
        Command::new("sample")
            .args([pid.as_str(), "1", "-file"])
            .arg(&file)
            .output()
            .and_then(|o| {
                let _ = err.write_all(&o.stderr);
                std::fs::read(&file)
            })
    } else {
        Command::new("gdb")
            .args(["-p", &pid, "-batch", "-ex", "thread apply all bt"])
            .output()
            .map(|o| [o.stdout, o.stderr].concat())
    };
    match out {
        Ok(text) => {
            let _ = err.write_all(&text);
        }
        Err(e) => {
            let _ = writeln!(err, "(can't get them: {e})");
        }
    }
    std::process::abort()
}

// ---- A client ----

struct Client {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: i64,
}

impl Client {
    fn connect(path: &Path) -> Self {
        let stream = connect(path).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        Self {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
            next_id: 1,
        }
    }

    /// Connects and does the handshake.
    fn hello(path: &Path) -> Self {
        let mut c = Self::connect(path);
        let r = c.call(
            "server.hello",
            hello_params(PROTOCOL_VERSION, PROTOCOL_VERSION),
        );
        assert_eq!(r["result"]["protocol"], json!(PROTOCOL_VERSION), "{r}");
        assert_eq!(r["result"]["server"]["name"], "baud-server");
        c
    }

    fn send_line(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.write_all(b"\n").unwrap();
    }

    /// The next message from the server, or `None` at EOF.
    fn read(&mut self) -> Option<Value> {
        let mut line = String::new();
        if self.reader.read_line(&mut line).unwrap() == 0 {
            return None;
        }
        Some(serde_json::from_str(&line).unwrap())
    }

    /// Sends a request and returns the whole response.
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send_line(&req.to_string());
        let r = self.read().expect("a response");
        assert_eq!(r["id"], json!(id), "{r}");
        r
    }

    /// Calls a method that must succeed and returns its result.
    fn ok(&mut self, method: &str, params: Value) -> Value {
        let r = self.call(method, params);
        assert!(r.get("error").is_none(), "{method} failed: {r}");
        r["result"].clone()
    }

    /// Calls a method that must fail and returns its error code.
    fn err(&mut self, method: &str, params: Value) -> i64 {
        let r = self.call(method, params);
        r["error"]["code"]
            .as_i64()
            .unwrap_or_else(|| panic!("{method} should fail: {r}"))
    }

    fn list(&mut self) -> SessionListResult {
        serde_json::from_value(self.ok("session.list", json!({}))).unwrap()
    }
}

fn hello_params(min: u32, max: u32) -> Value {
    json!({"protocol": {"min": min, "max": max},
           "client": {"name": "baud-test", "version": "0"}})
}

fn code(c: ErrorCode) -> i64 {
    c.code().into()
}

// ---- Events ----

/// Waits for the next event matching `pred`, skipping others.
fn wait_for(sub: &Subscription, what: &str, mut pred: impl FnMut(&Event) -> bool) -> Event {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match sub.recv_timeout(left) {
            Ok(Delivery::Event(e)) if pred(&e.event) => return e.event,
            Ok(_) => {}
            Err(e) => panic!("no {what} event: {e}"),
        }
    }
}

fn drain(sub: &Subscription) -> Vec<Event> {
    std::iter::from_fn(|| sub.try_recv().ok())
        .filter_map(|d| match d {
            Delivery::Event(e) => Some(e.event),
            Delivery::Lagged { .. } => None,
        })
        .collect()
}

/// Starts a server again after stopping one in this process. Other tests
/// spawn programs, and a child holds a copy of every open file until it
/// execs, so the stopped server's lock may stay held for a moment.
fn restart(config: DaemonConfig) -> Daemon {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match Daemon::start(config.clone()) {
            Err(StartError::Bind(BindError::AlreadyRunning { .. }))
                if Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            r => return r.unwrap(),
        }
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

// ---- Tests ----

#[test]
fn creates_lists_and_closes_a_session() {
    let dirs = Dirs::new();
    let server = Server::start(dirs.config());
    let events = server.events.subscribe(Filter::all());
    let journal = dirs.server_state().join(JOURNAL_FILE);
    let journal_len = || std::fs::metadata(&journal).unwrap().len();
    let empty_journal = journal_len();

    let mut c = Client::hello(&dirs.socket());
    let methods = c.ok("api.list", json!({}));
    let names: Vec<&str> = methods["methods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    for m in ["session.create", "session.list", "session.close"] {
        assert!(names.contains(&m), "{names:?}");
    }
    let described = c.ok("api.describe", json!({"method": "session.create"}));
    assert_eq!(described["name"], "session.create");

    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({"label": "work"}))).unwrap();
    assert!(new.session.starts_with("session:"), "{new:?}");
    // Durable before the answer came back.
    assert!(journal_len() > empty_journal);

    let list = c.list();
    assert_eq!(list.sessions.len(), 1);
    let s = &list.sessions[0];
    assert_eq!(
        (s.id.as_str(), s.label.as_deref()),
        (&*new.session, Some("work"))
    );
    assert_eq!(s.active_window, new.window);
    assert_eq!(s.windows.len(), 1);
    let w = &s.windows[0];
    assert_eq!((w.size.cols, w.size.rows), (80, 24));
    assert_eq!(w.focused, new.block);
    assert_eq!(w.blocks.len(), 1);
    let b = &w.blocks[0];
    assert_eq!(b.id, new.block);
    assert!(b.running);
    assert_eq!(
        (b.area.col, b.area.row, b.area.cols, b.area.rows),
        (0, 0, 80, 24)
    );

    // Close it by label.
    let closed: Closed =
        serde_json::from_value(c.ok("session.close", json!({"session": "work"}))).unwrap();
    assert_eq!(closed.sessions, std::slice::from_ref(&new.session));
    assert_eq!(closed.windows, std::slice::from_ref(&new.window));
    assert_eq!(closed.blocks, std::slice::from_ref(&new.block));
    assert!(c.list().sessions.is_empty());

    drop(c);
    let mut seen = Vec::new();
    wait_for(&events, "ClientDisconnected", |e| {
        seen.push(format!("{:?}", e.kind()));
        matches!(e, Event::ClientDisconnected { .. })
    });
    server.stop();
    assert_eq!(drain(&events), []);

    let kinds = seen;
    assert_eq!(
        kinds,
        [
            "ClientConnected",
            "SessionCreated",
            "WindowCreated",
            "BlockCreated",
            // The new session's first label, layout, focus and active
            // window.
            "LabelChanged",
            "LayoutChanged",
            "FocusChanged",
            "ActiveWindowChanged",
            "BlockClosed",
            "WindowClosed",
            "SessionClosed",
            "ClientDisconnected",
        ]
    );

    // The journal holds both changes, and replays to an empty model.
    let (store, model) =
        Store::open::<()>(dirs.server_state(), persist::Options::default()).unwrap();
    assert!(!store.recovery().created);
    assert!(
        store.recovery().records_replayed >= 2,
        "{:?}",
        store.recovery()
    );
    assert_eq!(model.sessions().count(), 0);
}

#[test]
fn handshake_comes_first() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = Client::connect(&dirs.socket());

    assert_eq!(
        c.err("session.list", json!({})),
        code(ErrorCode::HandshakeRequired)
    );
    assert_eq!(
        c.err("no.such", json!({})),
        code(ErrorCode::HandshakeRequired)
    );
    // Notifications before the handshake are ignored: the next thing read
    // is the answer to the request after it.
    c.send_line(r#"{"jsonrpc": "2.0", "method": "api.list"}"#);
    assert_eq!(
        c.err("server.hello", json!({"protocol": {"min": 0}})),
        code(ErrorCode::InvalidParams)
    );
    c.ok("server.hello", hello_params(0, 5));
    assert_eq!(
        c.err("server.hello", hello_params(0, 0)),
        code(ErrorCode::InvalidRequest)
    );
    c.ok("session.list", json!({}));
}

#[test]
fn unsupported_version_closes_the_connection() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = Client::connect(&dirs.socket());
    let r = c.call(
        "server.hello",
        hello_params(PROTOCOL_VERSION + 1, PROTOCOL_VERSION + 3),
    );
    assert_eq!(
        r["error"]["code"],
        json!(code(ErrorCode::UnsupportedVersion))
    );
    assert_eq!(
        r["error"]["data"]["supported"],
        json!({"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION})
    );
    assert_eq!(c.read(), None);
}

#[test]
fn bad_messages_get_spec_errors() {
    let dirs = Dirs::new();
    let mut config = dirs.config();
    // A window just big enough for one split side by side.
    config.size_policy = SizePolicy::Fixed(Size::new(4, 2));
    let _server = Server::start(config);
    let mut c = Client::hello(&dirs.socket());

    c.send_line("{not json");
    let r = c.read().unwrap();
    assert_eq!(r["error"]["code"], json!(code(ErrorCode::ParseError)));
    assert_eq!(r["id"], Value::Null);

    c.send_line(r#"{"jsonrpc": "2.0", "id": 9, "method": 5}"#);
    let r = c.read().unwrap();
    assert_eq!(r["error"]["code"], json!(code(ErrorCode::InvalidRequest)));

    assert_eq!(
        c.err("session.nope", json!({})),
        code(ErrorCode::MethodNotFound)
    );
    assert_eq!(
        c.err("session.list", json!({"extra": 1})),
        code(ErrorCode::InvalidParams)
    );
    assert_eq!(
        c.err("session.create", json!({"label": "no spaces"})),
        code(ErrorCode::InvalidParams)
    );
    assert_eq!(
        c.err("session.create", json!({"command": []})),
        code(ErrorCode::InvalidParams)
    );
    assert_eq!(
        c.err("api.describe", json!({"method": "no.such"})),
        code(ErrorCode::InvalidParams)
    );
    assert_eq!(
        c.err("session.close", json!({"session": "nothing"})),
        code(ErrorCode::NotFound)
    );

    // Two sessions with one label: ambiguous.
    for _ in 0..2 {
        c.ok("session.create", json!({"label": "twin"}));
    }
    assert_eq!(
        c.err("session.close", json!({"session": "twin"})),
        code(ErrorCode::Ambiguous)
    );

    // A program that can't start fails the call and leaves nothing behind.
    let before = c.list();
    assert_eq!(
        c.err(
            "session.create",
            json!({"command": ["/nonexistent/baud-test-program"]})
        ),
        code(ErrorCode::InternalError)
    );
    assert_eq!(c.list(), before);

    // 4x2 cells: one split side by side fits, a second doesn't.
    let block = before.sessions[0].windows[0].blocks[0].id.clone();
    let half = c.ok(
        "session.new_split",
        json!({"block": block, "direction": "right"}),
    );
    assert_eq!(
        c.err(
            "session.new_split",
            json!({"block": half["block"], "direction": "right"})
        ),
        code(ErrorCode::NoSpace)
    );
    // No divider above a block that fills its window's height.
    assert_eq!(
        c.err(
            "session.resize_block",
            json!({"block": block, "direction": "up", "delta": 0.1})
        ),
        code(ErrorCode::InvalidParams)
    );
}

#[test]
fn windows_splits_resizes_and_closes() {
    let dirs = Dirs::new();
    let server = Server::start(dirs.config());
    let events = server.events.subscribe(Filter::all());
    let mut c = Client::hello(&dirs.socket());

    let s: SessionCreateResult = serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
    let w2 = c.ok(
        "session.new_window",
        json!({"session": s.session, "label": "logs"}),
    );
    let right = c.ok(
        "session.new_split",
        json!({"block": s.block, "direction": "right", "label": "side"}),
    )["block"]
        .as_str()
        .unwrap()
        .to_owned();

    let list = c.list();
    let session = &list.sessions[0];
    // A new window becomes active; a split doesn't change that.
    assert_eq!(session.active_window, w2["window"].as_str().unwrap());
    let first = &session.windows[0];
    assert_eq!(first.focused, right);
    let areas: Vec<_> = first
        .blocks
        .iter()
        .map(|b| (b.id.as_str(), b.area.col, b.area.cols, b.running))
        .collect();
    assert_eq!(
        areas,
        [(&*s.block, 0, 40, true), (right.as_str(), 40, 40, true)]
    );
    assert_eq!(session.windows[1].label.as_deref(), Some("logs"));

    let r = c.ok(
        "session.resize_block",
        json!({"block": "side", "direction": "left", "delta": 0.25}),
    );
    assert_eq!(r["ratio"], json!(0.25));
    let cols: Vec<u16> = c.list().sessions[0].windows[0]
        .blocks
        .iter()
        .map(|b| b.area.cols)
        .collect();
    assert_eq!(cols, [20, 60]);
    // To a column, as a dragged divider goes.
    c.ok(
        "session.resize_block",
        json!({"block": s.block, "direction": "right", "to": 33}),
    );
    assert_eq!(c.list().sessions[0].windows[0].blocks[1].area.col, 33);
    for params in [
        json!({"block": "side", "direction": "left"}),
        json!({"block": "side", "direction": "left", "delta": 0.1, "to": 3}),
    ] {
        assert_eq!(
            c.err("session.resize_block", params),
            code(ErrorCode::InvalidParams)
        );
    }

    // Closing the window's other block leaves the split block alone in it;
    // closing that closes the window but not the session.
    let closed: Closed =
        serde_json::from_value(c.ok("session.close_block", json!({"block": s.block}))).unwrap();
    assert_eq!(closed.blocks, std::slice::from_ref(&s.block));
    assert!(closed.windows.is_empty());
    let closed: Closed =
        serde_json::from_value(c.ok("session.close_block", json!({"block": right}))).unwrap();
    assert_eq!(closed.windows, std::slice::from_ref(&s.window));
    assert!(closed.sessions.is_empty());
    assert_eq!(c.list().sessions[0].windows.len(), 1);

    let created: Vec<Event> = drain(&events)
        .into_iter()
        .filter(|e| matches!(e, Event::BlockCreated { .. } | Event::WindowCreated { .. }))
        .collect();
    assert_eq!(created.len(), 5, "{created:?}");
}

#[test]
fn a_programs_exit_flows_back_to_the_model_and_the_bus() {
    let dirs = Dirs::new();
    let server = Server::start(dirs.config());
    let events = server.events.subscribe(Filter::all());
    let mut c = Client::hello(&dirs.socket());

    // The block's program waits for a go-ahead file (created once the
    // session filter below is in place), sets a title, then waits for input
    // that never comes.
    let go = dirs.root.join("go");
    let script =
        r#"while [ ! -e "$1" ]; do sleep 0.01; done; printf '\033]2;busy\007'; read line; exit 3"#;
    let s: SessionCreateResult = serde_json::from_value(c.ok(
        "session.create",
        json!({"command": ["sh", "-c", script, "sh", go]}),
    ))
    .unwrap();
    let ids = |e: &Event| match *e {
        Event::TitleChanged {
            session,
            window,
            block,
            ..
        }
        | Event::ProcessExited {
            session,
            window,
            block,
            ..
        } => Some((session.to_string(), window.to_string(), block.to_string())),
        _ => None,
    };
    let here = Some((s.session.clone(), s.window.clone(), s.block.clone()));
    // A session filter sees the block's pane events.
    let by_session = server.events.subscribe(Filter::all().object(
        baud_server::model::ObjectId::SessionId(s.session.parse().unwrap()),
    ));
    std::fs::write(&go, "").unwrap();

    let title = wait_for(&events, "title", |e| {
        matches!(e, Event::TitleChanged { .. })
    });
    assert!(
        matches!(&title, Event::TitleChanged { title, .. } if title == "busy"),
        "{title:?}"
    );
    assert_eq!(ids(&title), here);
    assert!(c.list().sessions[0].windows[0].blocks[0].running);

    // A program that exits on its own closes its block, window and session.
    let s2: SessionCreateResult = serde_json::from_value(c.ok(
        "session.create",
        json!({"command": ["sh", "-c", "sleep 0.2; exit 3"]}),
    ))
    .unwrap();
    let exited = wait_for(
        &events,
        "exit",
        |e| matches!(e, Event::ProcessExited { block, .. } if block.to_string() == s2.block),
    );
    let Event::ProcessExited { exit, .. } = exited else {
        unreachable!()
    };
    assert_eq!((exit.code, exit.signal), (Some(3), None));
    assert_eq!(
        ids(&exited),
        Some((s2.session.clone(), s2.window.clone(), s2.block.clone()))
    );
    for kind in ["BlockClosed", "WindowClosed", "SessionClosed"] {
        let e = wait_for(&events, kind, |_| true);
        assert_eq!(format!("{:?}", e.kind()), kind, "{e:?}");
    }
    // The exited session is gone; the other remains.
    let left: Vec<String> = c.list().sessions.into_iter().map(|s| s.id).collect();
    assert_eq!(left, std::slice::from_ref(&s.session));

    // Nothing from the other session reached the session filter.
    let seen = drain(&by_session);
    assert!(
        seen.iter().any(|e| matches!(e, Event::TitleChanged { .. })),
        "{seen:?}"
    );
    for e in seen {
        assert!(
            e.objects().any(|o| o.to_string() == s.session),
            "{e:?} doesn't name {}",
            s.session
        );
    }
}

#[test]
fn restart_recovers_the_layout_without_processes() {
    let dirs = Dirs::new();
    let server = Server::start(dirs.config());
    let mut c = Client::hello(&dirs.socket());
    let s: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({"label": "keep"}))).unwrap();
    c.ok(
        "session.new_split",
        json!({"block": s.block, "direction": "down"}),
    );
    c.ok(
        "session.resize_block",
        json!({"block": s.block, "direction": "down", "delta": 0.25}),
    );
    c.ok(
        "session.set_window_label",
        json!({"window": s.window, "label": "kept"}),
    );
    c.ok("session.focus_block", json!({"block": s.block}));
    let before = c.list();
    assert_eq!(before.sessions[0].windows[0].focused, s.block);
    drop(c);
    server.stop();
    // Stopping removed the socket.
    assert!(!dirs.socket().exists());

    let daemon = restart(dirs.config());
    assert!(!daemon.recovery().created);
    let server = {
        let shutdown = daemon.shutdown_handle();
        let events = daemon.events();
        Server {
            shutdown,
            events,
            thread: Some(thread::spawn(move || daemon.run())),
            _watchdog: Watchdog::start(),
        }
    };
    let mut c = Client::hello(&dirs.socket());
    let after = c.list();

    // Same objects, same layout; nothing running, and a new run's events.
    let mut expected = before.clone();
    for b in expected.sessions[0].windows[0].blocks.iter_mut() {
        b.running = false;
    }
    expected.event_seq = after.event_seq;
    assert_eq!(after, expected);

    // A restored block can be split, and its new half runs.
    let new = c.ok(
        "session.new_split",
        json!({"block": s.block, "direction": "right"}),
    );
    let list = c.list();
    let running: Vec<(String, bool)> = list.sessions[0].windows[0]
        .blocks
        .iter()
        .map(|b| (b.id.clone(), b.running))
        .collect();
    assert!(running.contains(&(new["block"].as_str().unwrap().to_owned(), true)));
    assert_eq!(running.iter().filter(|(_, r)| *r).count(), 1);

    c.ok("session.close", json!({"session": "keep"}));
    drop(c);
    server.stop();

    // A model with no handles reads the same state.
    let (_, model) = Store::open::<()>(dirs.server_state(), persist::Options::default()).unwrap();
    let model: Model = model;
    assert_eq!(model.sessions().count(), 0);
}

#[test]
fn hello_names_the_run_of_the_server() {
    let dirs = Dirs::new();
    let hello = |socket: &Path| {
        let r = Client::connect(socket).ok("server.hello", hello_params(0, 0));
        r["instance"].as_str().unwrap().to_owned()
    };
    let server = Server::start(dirs.config());
    let first = hello(&dirs.socket());
    assert_eq!(hello(&dirs.socket()), first);
    server.stop();
    let daemon = restart(dirs.config());
    let shutdown = daemon.shutdown_handle();
    let thread = thread::spawn(move || daemon.run());
    assert_ne!(hello(&dirs.socket()), first);
    shutdown.shutdown();
    thread.join().unwrap().unwrap();
}

#[test]
fn a_second_server_is_refused_before_touching_state() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = Client::hello(&dirs.socket());
    c.ok("session.create", json!({}));
    let journal = dirs.server_state().join(JOURNAL_FILE);
    let before = std::fs::read(&journal).unwrap();

    match Daemon::start(dirs.config()) {
        Err(StartError::Bind(BindError::AlreadyRunning { .. })) => {}
        other => panic!("expected AlreadyRunning, got {other:?}"),
    }
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    // The first server still answers.
    assert_eq!(c.list().sessions.len(), 1);
}

#[test]
fn shutdown_ends_open_connections() {
    let dirs = Dirs::new();
    let server = Server::start(dirs.config());
    let mut idle = Client::hello(&dirs.socket());
    let mut fresh = Client::connect(&dirs.socket());
    // Make sure the server has picked up the second connection.
    fresh.ok("server.hello", hello_params(0, 0));
    server.stop();
    assert_eq!(idle.read(), None);
    assert_eq!(fresh.read(), None);
    assert!(!dirs.socket().exists());
}

#[test]
fn the_binary_serves_until_sigterm() {
    let dirs = Dirs::new();
    // The journal key in a file: tests never touch the user's keystore.
    let mut child = Command::new(env!("CARGO_BIN_EXE_baud-server"))
        .arg("--resume-key-file")
        .arg("--runtime-dir")
        .arg(dirs.runtime())
        .arg("--state-dir")
        .arg(dirs.state())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Not just the file: binding creates it before the socket listens, and
    // a connect in between is refused.
    wait_until("the socket", || connect(dirs.socket()).is_ok());
    let mut c = Client::hello(&dirs.socket());
    c.ok("session.list", json!({}));

    rustix::process::kill_process(
        rustix::process::Pid::from_child(&child),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    let out = wait_with_timeout(&mut child);
    assert!(out.success(), "exit status {out:?}");
    assert_eq!(c.read(), None);
    assert!(!dirs.socket().exists());
    assert!(dirs.server_state().join(JOURNAL_FILE).exists());
}

#[test]
fn the_binary_rejects_bad_arguments() {
    let out = Command::new(env!("CARGO_BIN_EXE_baud-server"))
        .arg("--bogus")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let out = Command::new(env!("CARGO_BIN_EXE_baud-server"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("baud-server "));
}

fn wait_with_timeout(child: &mut std::process::Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("baud-server didn't stop");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// A block whose program writes its terminal's size (`rows cols`, from
/// `stty size`) to a file every 50 ms, so a test can see the PTY's real size.
fn size_reporter(file: &Path) -> Value {
    let f = file.display();
    let script =
        format!("while :; do stty size > '{f}.tmp' && mv '{f}.tmp' '{f}'; sleep 0.05; done");
    json!(["sh", "-c", script])
}

/// Waits until `file` says the terminal is `cols` x `rows`.
fn wait_for_size(file: &Path, cols: u16, rows: u16) {
    let want = format!("{rows} {cols}");
    let mut last = String::new();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(s) = std::fs::read_to_string(file) {
            last = s.trim().to_owned();
            if last == want {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "{} reports {last:?}, not {want:?}",
            file.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn layout_changes_resize_the_programs_terminals() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = Client::hello(&dirs.socket());
    let (left, right) = (dirs.root.join("left"), dirs.root.join("right"));

    let s: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({"command": size_reporter(&left)})))
            .unwrap();
    wait_for_size(&left, 80, 24);

    // A split starts the new program at its half and shrinks the old one.
    let new = c.ok(
        "session.new_split",
        json!({"block": s.block, "direction": "right", "command": size_reporter(&right)}),
    );
    wait_for_size(&right, 40, 24);
    wait_for_size(&left, 40, 24);

    // Moving the divider resizes both.
    c.ok(
        "session.resize_block",
        json!({"block": s.block, "direction": "right", "delta": -0.25}),
    );
    wait_for_size(&left, 20, 24);
    wait_for_size(&right, 60, 24);

    // Closing one gives the other the whole window back.
    c.ok("session.close_block", json!({"block": new["block"]}));
    wait_for_size(&left, 80, 24);
}

#[test]
fn a_window_smaller_than_a_block_still_runs_one() {
    let dirs = Dirs::new();
    let mut config = dirs.config();
    config.size_policy = SizePolicy::Fixed(Size::new(0, 0));
    let _server = Server::start(config);
    let mut c = Client::hello(&dirs.socket());
    let s: SessionCreateResult = serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
    c.ok("session.new_window", json!({"session": s.session}));
    let list = c.list();
    for w in &list.sessions[0].windows {
        let b = &w.blocks[0];
        // Laid out at the minimum block size, 2x1.
        assert_eq!((b.area.cols, b.area.rows, b.running), (2, 1, true), "{w:?}");
    }
}

/// The size of every window of `session`, from `session.list`, with its
/// effective size.
fn window_sizes(c: &mut Client, session: &str) -> Vec<((u16, u16), (u16, u16))> {
    let list = c.list();
    let s = list.sessions.iter().find(|s| s.id == session).unwrap();
    s.windows
        .iter()
        .map(|w| {
            (
                (w.size.cols, w.size.rows),
                (w.effective_size.cols, w.effective_size.rows),
            )
        })
        .collect()
}

fn viewport(cols: u16, rows: u16, user: bool) -> Frame {
    Frame::Viewport {
        size: Some(CellSize { cols, rows }),
        user,
    }
}

/// Clients attach to a session and report their viewports; the default
/// policy gives the windows the size of the client that acted last
/// (attached, typed, or was resized by its user), and the programs' PTYs
/// follow. A viewport change the user didn't make doesn't take the size.
#[test]
fn attached_viewports_size_the_windows() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = Client::hello(&dirs.socket());
    let (left, right) = (dirs.root.join("left"), dirs.root.join("right"));
    let s: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({"command": size_reporter(&left)})))
            .unwrap();
    c.ok(
        "session.new_split",
        json!({"block": s.block, "direction": "right", "command": size_reporter(&right)}),
    );
    c.ok("session.new_window", json!({"session": s.session}));
    wait_for_size(&left, 40, 24);

    // A desktop client attaches; with no viewport yet nothing changes.
    let mut desk = FrameClient::hello(&dirs.socket());
    let attached = desk.ok("session.attach", json!({"session": s.session}));
    let info: SessionInfo = serde_json::from_value(attached["session"].clone()).unwrap();
    assert_eq!(info.id, s.session);
    assert_eq!(
        (info.windows[0].size.cols, info.windows[0].size.rows),
        (80, 24)
    );
    let mut f = desk.follow(&s.block);
    // Its user drags its window: every window of the session takes the
    // size, and the panes split it.
    desk.send(&viewport(100, 30, true));
    wait_for_size(&left, 50, 30);
    wait_for_size(&right, 50, 30);
    assert_eq!(
        window_sizes(&mut c, &s.session),
        [((100, 30), (100, 30)); 2]
    );
    // The subscriber's stream says so, at the offset the size changed.
    while !f
        .resizes
        .iter()
        .any(|&(_, cols, rows)| (cols, rows) == (50, 30))
    {
        assert!(desk.step(&mut f), "the stream closed");
    }

    // A phone attaches with a smaller viewport: attaching is activity, so
    // it takes the size.
    let mut phone = FrameClient::hello(&dirs.socket());
    phone.send(&viewport(60, 20, false));
    phone.ok("session.attach", json!({"session": s.session}));
    wait_for_size(&left, 30, 20);
    assert_eq!(window_sizes(&mut c, &s.session), [((60, 20), (60, 20)); 2]);

    // Typing on the desktop takes it back.
    desk.send(&input(f.pane, 0, b"x"));
    wait_for_size(&left, 50, 30);

    // The phone's keyboard comes up: a change its user didn't make
    // doesn't take the size from the desktop being typed on.
    phone.send(&viewport(60, 12, false));
    phone.ok("session.list", json!({}));
    assert_eq!(
        window_sizes(&mut c, &s.session),
        [((100, 30), (100, 30)); 2]
    );
    // Until the phone's user makes one.
    phone.send(&viewport(64, 12, true));
    wait_for_size(&left, 32, 12);

    // The phone leaves: the size goes back to the desktop. Detaching says
    // where it was attached.
    let detached = phone.ok("session.detach", json!({}));
    assert_eq!(detached["session"], json!(s.session));
    assert_eq!(phone.ok("session.detach", json!({})), json!({}));
    wait_for_size(&left, 50, 30);

    // A minimized desktop has no viewport; with no attached client that
    // has one, the windows keep their size.
    desk.send(&Frame::Viewport {
        size: None,
        user: false,
    });
    desk.ok("session.list", json!({}));
    assert_eq!(
        window_sizes(&mut c, &s.session),
        [((100, 30), (100, 30)); 2]
    );
}

/// `session.attach` and `session.detach` need a frames connection (the
/// viewport travels on the data plane), and the target is resolved as
/// usual.
#[test]
fn attaching_needs_frames_and_a_session() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = Client::hello(&dirs.socket());
    let s: SessionCreateResult = serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
    for (method, params) in [
        ("session.attach", json!({"session": s.session})),
        ("session.detach", json!({})),
    ] {
        assert_eq!(c.err(method, params), code(ErrorCode::MethodNotFound));
    }
    let mut f = FrameClient::hello(&dirs.socket());
    assert_eq!(
        f.err("session.attach", json!({"session": "nothing"})),
        code(ErrorCode::NotFound)
    );
    assert_eq!(f.ok("session.detach", json!({})), json!({}));
    // Attaching to another session moves the attachment.
    let t: SessionCreateResult = serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
    f.ok("session.attach", json!({"session": s.session}));
    f.ok("session.attach", json!({"session": t.session}));
    assert_eq!(
        f.ok("session.detach", json!({}))["session"],
        json!(t.session)
    );
}

/// `no_space` and `too_large` carry their fields as `data`.
#[test]
fn layout_errors_carry_their_fields() {
    let dirs = Dirs::new();
    let mut config = dirs.config();
    config.size_policy = SizePolicy::Fixed(Size::new(3, 1));
    let _server = Server::start(config);
    let mut c = Client::hello(&dirs.socket());
    let s: SessionCreateResult = serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
    let r = c.call(
        "session.new_split",
        json!({"block": s.block, "direction": "right"}),
    );
    assert_eq!(r["error"]["code"], json!(code(ErrorCode::NoSpace)), "{r}");
    assert_eq!(
        r["error"]["data"],
        json!({"block": s.block, "orientation": "horizontal", "have": 3, "need": 4}),
        "{r}"
    );
}

#[test]
fn overlong_lines_and_bad_utf8_are_parse_errors() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());

    let mut c = Client::hello(&dirs.socket());
    c.writer.write_all(b"{\"jsonrpc\": \"2.0\xff\"}\n").unwrap();
    let r = c.read().unwrap();
    assert_eq!(r["error"]["code"], json!(code(ErrorCode::ParseError)));
    assert_eq!(r["id"], Value::Null);
    // The connection survives that.
    c.ok("session.list", json!({}));

    // One byte over the limit: answered, then closed. The server may close
    // before reading everything, so a failed write is fine.
    let mut c = Client::hello(&dirs.socket());
    let line = vec![b' '; (1 << 20) + 1];
    let _ = c.writer.write_all(&line);
    let r = c.read().unwrap();
    assert_eq!(r["error"]["code"], json!(code(ErrorCode::ParseError)));
    assert_eq!(r["id"], Value::Null);
    assert_eq!(c.read(), None);

    // Exactly at the limit is fine (blank, so ignored).
    let mut c = Client::hello(&dirs.socket());
    let mut line = vec![b' '; 1 << 20];
    line.push(b'\n');
    c.writer.write_all(&line).unwrap();
    c.ok("session.list", json!({}));
}

#[test]
fn server_names_are_checked() {
    let dirs = Dirs::new();
    for name in [".hidden", "", "a/b", ".."] {
        match DaemonConfig::named(name, dirs.runtime(), &dirs.state()) {
            Err(StartError::Config(_)) => {}
            other => panic!("{name:?}: expected a config error, got {other:?}"),
        }
    }
    let out = Command::new(env!("CARGO_BIN_EXE_baud-server"))
        .args(["--name", ".hidden", "--runtime-dir"])
        .arg(dirs.runtime())
        .arg("--state-dir")
        .arg(dirs.state())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid server name"));
}

// ---- The data plane ----

/// A client that asks for frames in the handshake.
struct FrameClient {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: i64,
    /// Frames read while waiting for a response.
    pending: std::collections::VecDeque<Frame>,
    /// Notifications read while waiting for a response.
    notes: std::collections::VecDeque<Value>,
    /// Input acks, as they came: pane, offset, outcome.
    acks: Vec<(PaneHandle, u64, InputOutcome)>,
}

impl FrameClient {
    fn hello(path: &Path) -> Self {
        let mut lines = Client::connect(path);
        let mut params = hello_params(PROTOCOL_VERSION, PROTOCOL_VERSION);
        params["framing"] = json!("frames");
        let r = lines.call("server.hello", params);
        assert_eq!(r["result"]["protocol"], json!(PROTOCOL_VERSION), "{r}");
        let Client { writer, reader, .. } = lines;
        Self {
            writer,
            reader,
            next_id: 1,
            pending: Default::default(),
            notes: Default::default(),
            acks: Vec::new(),
        }
    }

    fn send(&mut self, frame: &Frame) {
        self.writer.write_all(&frame.to_bytes().unwrap()).unwrap();
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
    }

    /// The next frame from the server, or `None` at EOF. Input acks are
    /// kept in `acks` instead.
    fn read(&mut self) -> Option<Frame> {
        if let Some(f) = self.pending.pop_front() {
            return Some(f);
        }
        loop {
            match frame::read_frame(&mut self.reader).unwrap()? {
                Frame::InputAck {
                    pane,
                    offset,
                    outcome,
                } => self.acks.push((pane, offset, outcome)),
                f => return Some(f),
            }
        }
    }

    /// The next control message, keeping other frames for [`read`] and
    /// input acks in `acks`.
    fn read_control(&mut self) -> Option<Value> {
        loop {
            match frame::read_frame(&mut self.reader).unwrap()? {
                Frame::Control(text) => return Some(serde_json::from_str(&text).unwrap()),
                Frame::InputAck {
                    pane,
                    offset,
                    outcome,
                } => self.acks.push((pane, offset, outcome)),
                other => self.pending.push_back(other),
            }
        }
    }

    /// Reads until the server has acked `pane`'s input up to `offset`, and
    /// returns that ack's outcome.
    fn input_acked(&mut self, pane: PaneHandle, offset: u64) -> InputOutcome {
        loop {
            if let Some(&(_, _, outcome)) = self.acks.iter().find(|a| a.0 == pane && a.1 == offset)
            {
                return outcome;
            }
            // Calls nothing: a cheap way to read whatever comes first.
            match frame::read_frame(&mut self.reader).unwrap() {
                Some(Frame::InputAck {
                    pane,
                    offset,
                    outcome,
                }) => self.acks.push((pane, offset, outcome)),
                Some(other) => self.pending.push_back(other),
                None => panic!("the connection closed before the ack"),
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&Frame::Control(req.to_string()));
        loop {
            let r = self.read_control().expect("a response");
            if r.get("method").is_some() && r.get("id").is_none() {
                self.notes.push_back(r);
                continue;
            }
            assert_eq!(r["id"], json!(id), "{r}");
            return r;
        }
    }

    /// The next notification from the server, keeping other frames.
    fn note(&mut self) -> Value {
        if let Some(n) = self.notes.pop_front() {
            return n;
        }
        let n = self.read_control().expect("a notification");
        assert!(n.get("method").is_some() && n.get("id").is_none(), "{n}");
        n
    }

    /// The next `events.event` notification's params, skipping lag notices.
    fn event(&mut self) -> Value {
        loop {
            let n = self.note();
            if n["method"] == "events.event" {
                return n["params"].clone();
            }
            assert_eq!(n["method"], "events.lagged", "{n}");
        }
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let r = self.call(method, params);
        assert!(r.get("error").is_none(), "{method} failed: {r}");
        r["result"].clone()
    }

    fn err(&mut self, method: &str, params: Value) -> i64 {
        let r = self.call(method, params);
        r["error"]["code"]
            .as_i64()
            .unwrap_or_else(|| panic!("{method} should fail: {r}"))
    }

    /// Subscribes to `block` and reads its snapshot; returns the handle and
    /// the offset its output starts at.
    fn subscribe(&mut self, block: &str) -> (PaneHandle, u64) {
        let (r, snapshot) = self.attach(json!({"block": block}));
        assert!(
            snapshot.is_some(),
            "a fresh subscription starts with a snapshot"
        );
        (PaneHandle::new(r.pane).unwrap(), r.offset)
    }

    /// Calls `block.subscribe` with `params`, then reads the snapshot if
    /// one comes, joining its frames and acking it.
    fn attach(&mut self, params: Value) -> (SubscribeResult, Option<Vec<u8>>) {
        let r: SubscribeResult =
            serde_json::from_value(self.ok("block.subscribe", params.clone())).unwrap();
        assert_eq!(json!(r.block), params["block"]);
        if !r.snapshot {
            return (r, None);
        }
        let pane = PaneHandle::new(r.pane).unwrap();
        let mut data = Vec::new();
        loop {
            match self.read() {
                Some(Frame::Snapshot {
                    pane: p,
                    offset,
                    more,
                    data: part,
                }) if p == pane => {
                    assert_eq!(offset, r.offset, "a snapshot's seq is its offset");
                    assert!(part.len() <= 64 * 1024, "a frame of {} bytes", part.len());
                    data.extend_from_slice(&part);
                    if !more {
                        break;
                    }
                }
                Some(other @ Frame::Output { pane: p, .. }) if p != pane => {
                    self.pending.push_back(other);
                }
                other => panic!("waiting for a snapshot of {pane}, got {other:?}"),
            }
        }
        self.send(&Frame::Ack {
            pane,
            acked: FrameType::Snapshot,
            seq: r.offset,
        });
        (r, Some(data))
    }

    /// Reads `pane`'s output frames, checking that each starts where the
    /// last ended and acking each, until the output so far contains `want`.
    /// Returns the output.
    fn read_output_until(&mut self, pane: PaneHandle, start: u64, want: &str) -> Vec<u8> {
        let mut out = Vec::new();
        while !String::from_utf8_lossy(&out).contains(want) {
            match self.read() {
                Some(Frame::Output {
                    pane: p,
                    offset,
                    data,
                }) if p == pane => {
                    assert_eq!(offset, start + out.len() as u64, "a gap in the output");
                    assert!(data.len() <= 64 * 1024, "a frame of {} bytes", data.len());
                    out.extend_from_slice(&data);
                    self.send(&Frame::Ack {
                        pane,
                        acked: FrameType::Output,
                        seq: offset,
                    });
                }
                // A resumed stream starts with the pane's size, and any
                // resize comes between the output before and after it.
                Some(Frame::Resized {
                    pane: p, offset, ..
                }) if p == pane => {
                    assert_eq!(offset, start + out.len() as u64, "a resize out of place");
                }
                other => panic!(
                    "waiting for {want:?} in {:?}, got {other:?}",
                    String::from_utf8_lossy(&out)
                ),
            }
        }
        out
    }

    /// Expects an error response with a `null` id, then the end of the
    /// connection, and returns the error's code.
    fn protocol_error(&mut self) -> i64 {
        let r = self.read_control().expect("an error before the close");
        assert_eq!(r["id"], Value::Null, "{r}");
        let code = r["error"]["code"].as_i64().unwrap();
        assert_eq!(frame::read_frame(&mut self.reader).ok().flatten(), None);
        code
    }
}

/// A pane's stream as a client follows it: a terminal rebuilt from each
/// snapshot and fed each output frame. A client that falls behind a flood
/// gets a snapshot-on-lag in place of output it missed (#28), so only this
/// view, not the bytes, is the same however fast the client reads.
struct Follow {
    pane: PaneHandle,
    term: DefaultTerminal,
    /// The offset the terminal is at.
    offset: u64,
    /// Output fed since the last snapshot, or since the attach.
    out: Vec<u8>,
    /// Snapshots-on-lag seen.
    lags: usize,
    /// Resized frames seen: offset, cols, rows.
    resizes: Vec<(u64, u16, u16)>,
}

impl Follow {
    fn screen(&self) -> String {
        let snap = self.term.snapshot();
        let rows: Vec<String> = snap.rows.iter().map(|r| r.text()).collect();
        rows.join("\n")
    }
}

impl FrameClient {
    /// Subscribes to `block` and starts following its stream.
    fn follow(&mut self, block: &str) -> Follow {
        let (r, snapshot) = self.attach(json!({"block": block}));
        let snapshot = snapshot.expect("a fresh subscription starts with a snapshot");
        let (header, vt) = SnapshotHeader::parse(&snapshot).unwrap();
        let mut term = term_of(&header);
        term.feed(vt);
        Follow {
            pane: PaneHandle::new(r.pane).unwrap(),
            term,
            offset: r.offset,
            out: Vec::new(),
            lags: 0,
            resizes: Vec::new(),
        }
    }

    /// Reads, checks and acks `f`'s next frame. Returns false at its
    /// `closed` frame.
    fn step(&mut self, f: &mut Follow) -> bool {
        let mut snapshot: Option<(u64, Vec<u8>)> = None;
        loop {
            match self.read() {
                Some(Frame::Output { pane, offset, data }) if pane == f.pane => {
                    assert!(snapshot.is_none(), "output inside a snapshot");
                    assert_eq!(offset, f.offset, "a gap in the output");
                    assert!(data.len() <= 64 * 1024, "a frame of {} bytes", data.len());
                    f.term.feed(&data);
                    f.offset += data.len() as u64;
                    f.out.extend_from_slice(&data);
                    self.send(&Frame::Ack {
                        pane,
                        acked: FrameType::Output,
                        seq: offset,
                    });
                    return true;
                }
                Some(Frame::Snapshot {
                    pane,
                    offset,
                    more,
                    data,
                }) if pane == f.pane => {
                    assert!(offset >= f.offset, "a snapshot from the past");
                    assert!(data.len() <= 64 * 1024, "a frame of {} bytes", data.len());
                    let part = snapshot.get_or_insert_with(|| (offset, Vec::new()));
                    assert_eq!(part.0, offset, "a snapshot's frames share its offset");
                    part.1.extend_from_slice(&data);
                    if more {
                        continue;
                    }
                    let (header, vt) = SnapshotHeader::parse(&part.1).unwrap();
                    assert_eq!(header.lines, 0, "a snapshot-on-lag is the screen only");
                    f.term = term_of(&header);
                    f.term.feed(vt);
                    f.offset = offset;
                    f.out.clear();
                    f.lags += 1;
                    self.send(&Frame::Ack {
                        pane,
                        acked: FrameType::Snapshot,
                        seq: offset,
                    });
                    return true;
                }
                Some(Frame::Resized { pane, offset, size }) if pane == f.pane => {
                    assert!(snapshot.is_none(), "a resize inside a snapshot");
                    assert_eq!(offset, f.offset, "a resize out of place");
                    f.term.resize(VtSize::new(size.cols, size.rows));
                    f.resizes.push((offset, size.cols, size.rows));
                    return true;
                }
                Some(Frame::Closed { pane, offset }) if pane == f.pane => {
                    assert!(snapshot.is_none(), "closed inside a snapshot");
                    assert_eq!(offset, f.offset, "the stream ends where its output did");
                    return false;
                }
                other => panic!("following {}, got {other:?}", f.pane),
            }
        }
    }

    /// Follows `f` until its screen shows `want`.
    fn follow_until(&mut self, f: &mut Follow, want: &str) {
        while !f.screen().contains(want) {
            assert!(self.step(f), "the stream closed before {want:?}");
        }
    }

    /// Follows `f` until its terminal is at `offset`.
    fn follow_to(&mut self, f: &mut Follow, offset: u64) {
        while f.offset < offset {
            assert!(self.step(f), "the stream closed before {offset}");
        }
        assert_eq!(f.offset, offset);
    }
}

fn input(pane: PaneHandle, offset: u64, data: &[u8]) -> Frame {
    Frame::Input {
        pane,
        offset,
        data: data.to_vec(),
    }
}

/// Output coalescing (#29): a program that writes a byte every couple of
/// milliseconds reaches the client in about one frame per 16 ms, not one per
/// write.
#[test]
fn a_trickle_of_output_is_coalesced_to_about_one_frame_per_interval() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = FrameClient::hello(&dirs.socket());
    // It waits for a line, so nothing is missed before the subscription,
    // then out of the input's no-coalescing window.
    let script = "read x; sleep 0.2; i=0; \
        while [ $i -lt 60 ]; do printf x; sleep 0.002; i=$((i+1)); done";
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({"command": ["sh", "-c", script]})))
            .unwrap();
    let (pane, _) = c.subscribe(&new.block);
    c.send(&input(pane, 0, b"\n"));

    let mut received = Vec::new();
    let mut xs = 0;
    while xs < 60 {
        match c.read() {
            Some(Frame::Output {
                pane: p,
                offset,
                data,
            }) if p == pane => {
                c.send(&Frame::Ack {
                    pane,
                    acked: FrameType::Output,
                    seq: offset,
                });
                let n = data.iter().filter(|&&b| b == b'x').count();
                if n > 0 {
                    received.push(Instant::now());
                    xs += n;
                }
            }
            other => panic!("expected output, got {other:?}"),
        }
    }
    // Each frame after the first left at least 16 ms after the one before;
    // a few may arrive closer together (the client read late), hence the
    // slack. One frame per write would be 60.
    let span = *received.last().unwrap() - received[0];
    let most = span.as_millis() / 16 + 1 + 5;
    assert!(
        received.len() as u128 <= most,
        "{} frames over {span:?}, at most {most} expected",
        received.len()
    );
}

#[test]
fn typed_input_comes_back_as_acked_output_frames() {
    let dirs = Dirs::new();
    let server = Server::start(dirs.config());
    let mut c = FrameClient::hello(&dirs.socket());
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
    let (pane, start) = c.subscribe(&new.block);
    assert_eq!(start, 0, "cat prints nothing until it reads");

    // A second connection watches the same pane, under its own handle.
    let mut watcher = FrameClient::hello(&dirs.socket());
    let (watched, watch_start) = watcher.subscribe(&new.block);

    // The terminal echoes the line, then cat prints it.
    c.send(&input(pane, 0, b"hello\n"));
    let out = c.read_output_until(pane, start, "hello\r\nhello\r\n");
    assert_eq!(out, b"hello\r\nhello\r\n");
    c.send(&input(pane, 6, b"again\n"));
    let more = c.read_output_until(pane, start + out.len() as u64, "again\r\nagain\r\n");
    let seen = watcher.read_output_until(watched, watch_start, "again\r\nagain\r\n");
    assert_eq!(seen, [out.clone(), more.clone()].concat());

    // The acks were all in order: the connection still serves calls.
    assert_eq!(c.list_len(), 1);

    // Closing the block ends both streams where the output ended.
    let end = (out.len() + more.len()) as u64;
    c.ok("session.close_block", json!({"block": new.block}));
    assert_eq!(c.read(), Some(Frame::Closed { pane, offset: end }));
    assert_eq!(
        watcher.read(),
        Some(Frame::Closed {
            pane: watched,
            offset: end
        })
    );
    // Its handle is retired: unsubscribing it is an error, and late input
    // and acks for it are ignored.
    assert_eq!(
        c.err("block.unsubscribe", json!({"pane": pane.get()})),
        code(ErrorCode::InvalidParams)
    );
    c.send(&input(pane, 12, b"late\n"));
    c.send(&Frame::Ack {
        pane,
        acked: FrameType::Output,
        seq: 0,
    });
    assert_eq!(c.list_len(), 0);
    assert!(c.pending.is_empty(), "{:?}", c.pending);
    // Shutdown ends a framed connection like any other.
    server.stop();
    assert_eq!(c.read(), None);
}

/// Input is acked, and an input stream named at subscribe carries its
/// offsets across connections: input sent again on a new connection is
/// typed once.
#[test]
fn input_streams_type_what_is_sent_again_once() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = FrameClient::hello(&dirs.socket());
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
    let (r, _) = c.attach(json!({"block": new.block, "input_stream": "s-1"}));
    assert_eq!(r.input_offset, 0);
    let pane = PaneHandle::new(r.pane).unwrap();
    c.send(&input(pane, 0, b"one\n"));
    assert_eq!(c.input_acked(pane, 4), InputOutcome::Taken);
    // Each line's echo is read before the next is sent, so the terminal's
    // echo of one line can't come between another's echo and cat's copy.
    let mut out = c.read_output_until(pane, r.offset, "one\r\none\r\n");

    // A second connection takes the stream over where the server stands,
    // while the first one still sends.
    let mut again = FrameClient::hello(&dirs.socket());
    let (r2, _) = again.attach(json!({"block": new.block, "input_stream": "s-1"}));
    assert_eq!(r2.input_offset, 4);
    let pane2 = PaneHandle::new(r2.pane).unwrap();
    c.send(&input(pane, 4, b"two\n"));
    assert_eq!(c.input_acked(pane, 8), InputOutcome::Taken);
    let at = r.offset + out.len() as u64;
    out.extend(c.read_output_until(pane, at, "two\r\ntwo\r\n"));
    // It sends "two" again, not knowing the first connection got it in.
    again.send(&input(pane2, 4, b"two\nthree\n"));
    assert_eq!(again.input_acked(pane2, 14), InputOutcome::Taken);
    let at = r.offset + out.len() as u64;
    out.extend(c.read_output_until(pane, at, "three\r\nthree\r\n"));
    assert_eq!(
        String::from_utf8_lossy(&out),
        "one\r\none\r\ntwo\r\ntwo\r\nthree\r\nthree\r\n"
    );

    // Without a stream, offsets start at 0; a bad name is refused.
    let mut third = FrameClient::hello(&dirs.socket());
    let (r3, _) = third.attach(json!({"block": new.block}));
    assert_eq!(r3.input_offset, 0);
    let mut fourth = FrameClient::hello(&dirs.socket());
    let (r4, _) = fourth.attach(json!({"block": new.block, "input_stream": "s-1"}));
    assert_eq!(r4.input_offset, 14);
    for bad in ["", "a b", &"x".repeat(65)] {
        let mut c = FrameClient::hello(&dirs.socket());
        assert_eq!(
            c.err(
                "block.subscribe",
                json!({"block": new.block, "input_stream": bad})
            ),
            code(ErrorCode::InvalidParams)
        );
    }
}

/// Waits until `block`'s screen shows `want`, looking through a connection
/// of its own.
fn wait_captured(dirs: &Dirs, block: &str, want: &str) {
    let mut c = FrameClient::hello(&dirs.socket());
    let mut text = String::new();
    let deadline = Instant::now() + TIMEOUT;
    while text != want {
        assert!(Instant::now() < deadline, "the screen stays {text:?}");
        let r = c.ok("block.capture", json!({"block": block}));
        text = r["text"].as_str().unwrap().to_owned();
        thread::sleep(Duration::from_millis(10));
    }
}

/// What a client sent before it closed the connection is handled to the
/// end, though the answers can't reach it any more.
#[test]
fn input_sent_just_before_closing_is_typed() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let list = |id| {
        let call = json!({"jsonrpc": "2.0", "id": id, "method": "session.list"});
        Frame::Control(call.to_string())
    };
    let mut c = FrameClient::hello(&dirs.socket());
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
    let (pane, _) = c.subscribe(&new.block);
    // The client no longer reads, so the server's next write to it fails.
    c.writer.shutdown(std::net::Shutdown::Read).unwrap();
    c.send(&list(100));
    thread::sleep(Duration::from_millis(200));
    c.send(&list(101));
    c.send(&input(pane, 0, b"last words\n"));
    drop(c);
    wait_captured(&dirs, &new.block, "last words\nlast words\n");

    // The same without frames.
    let mut c = Client::hello(&dirs.socket());
    c.writer.shutdown(std::net::Shutdown::Read).unwrap();
    c.send_line(r#"{"jsonrpc": "2.0", "id": 1, "method": "session.list"}"#);
    thread::sleep(Duration::from_millis(200));
    let text = json!({"block": new.block, "text": "more\n"});
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "block.send", "params": text});
    c.send_line(&call.to_string());
    drop(c);
    wait_captured(&dirs, &new.block, "last words\nlast words\nmore\nmore\n");
}

#[test]
fn a_flood_arrives_in_bounded_frames_whole_or_after_a_snapshot() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = FrameClient::hello(&dirs.socket());
    // Waits for a line, so the subscription sees all of the flood.
    let script = "read x; head -c 300000 /dev/zero | tr '\\0' x; echo; echo END";
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({"command": ["sh", "-c", script]})))
            .unwrap();
    let mut f = c.follow(&new.block);
    c.send(&input(f.pane, 0, b"\n"));
    // Frames are checked as they come: bounded, and each output frame
    // where the last one, or the snapshot before it, left off.
    c.follow_until(&mut f, "END");
    while c.step(&mut f) {}
    if f.lags == 0 {
        // A client that kept up got every byte.
        let xs = f.out.iter().filter(|&&b| b == b'x').count();
        assert_eq!(xs, 300_000);
    }
    assert!(f.screen().contains("xxxx\nEND"), "{}", f.screen());
}

#[test]
fn subscriptions_start_and_stop_cleanly() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = FrameClient::hello(&dirs.socket());
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
    assert_eq!(
        c.err("block.subscribe", json!({"block": "nope"})),
        code(ErrorCode::NotFound)
    );
    let (pane, start) = c.subscribe(&new.block);
    assert_eq!(pane.get(), 1, "a failed subscribe uses up no handle");
    assert_eq!(
        c.err("block.subscribe", json!({"block": new.block})),
        code(ErrorCode::InvalidParams)
    );
    c.send(&input(pane, 0, b"one\n"));
    c.read_output_until(pane, start, "one\r\none\r\n");
    c.ok("block.unsubscribe", json!({"pane": pane.get()}));
    assert_eq!(
        c.err("block.unsubscribe", json!({"pane": pane.get()})),
        code(ErrorCode::InvalidParams)
    );
    // Input to the retired handle is dropped; nothing more arrives for it.
    c.send(&input(pane, 4, b"two\n"));
    // Subscribing again gives a new handle, starting where the output is.
    let (again, offset) = c.subscribe(&new.block);
    assert_ne!(again, pane);
    assert_eq!(offset, 10);
    c.send(&input(again, 0, b"three\n"));
    c.read_output_until(again, offset, "three\r\nthree\r\n");
    assert!(c.pending.is_empty(), "{:?}", c.pending);
}

#[test]
fn line_connections_have_no_data_plane() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = Client::hello(&dirs.socket());
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
    assert_eq!(
        c.err("block.subscribe", json!({"block": new.block})),
        code(ErrorCode::MethodNotFound)
    );
    assert_eq!(
        c.err("block.unsubscribe", json!({"pane": 1})),
        code(ErrorCode::MethodNotFound)
    );
}

#[test]
fn bad_frames_close_the_connection_with_an_error() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let block = {
        let mut c = Client::hello(&dirs.socket());
        let new: SessionCreateResult =
            serde_json::from_value(c.ok("session.create", json!({}))).unwrap();
        new.block
    };
    let one = PaneHandle::new(1).unwrap();
    let ack = move |seq| Frame::Ack {
        pane: one,
        acked: FrameType::Output,
        seq,
    };
    // Bytes that aren't a frame.
    let mut c = FrameClient::hello(&dirs.socket());
    c.send_raw(b"{\"jsonrpc\": \"2.0\"}\n");
    assert_eq!(c.protocol_error(), code(ErrorCode::ParseError));

    type Case = Box<dyn Fn(&mut FrameClient, PaneHandle)>;
    let cases: Vec<(&str, Case)> = vec![
        (
            "a handle never given out",
            Box::new(move |c, _| c.send(&input(one, 0, b"x"))),
        ),
        (
            "an ack for a handle never given out",
            Box::new(move |c, _| c.send(&ack(0))),
        ),
        (
            "an ack for a frame never sent",
            Box::new(move |c, p| {
                c.send(&Frame::Ack {
                    pane: p,
                    acked: FrameType::Output,
                    seq: 1000,
                })
            }),
        ),
        (
            "input out of step",
            Box::new(|c, p| c.send(&input(p, 5, b"x"))),
        ),
        (
            "a frame only the server sends",
            Box::new(|c, p| {
                c.send(&Frame::Closed { pane: p, offset: 0 });
            }),
        ),
        (
            "a snapshot from the client",
            Box::new(|c, p| {
                c.send(&Frame::Snapshot {
                    pane: p,
                    offset: 0,
                    more: false,
                    data: vec![0; 12],
                });
            }),
        ),
    ];
    for (what, case) in cases {
        let mut c = FrameClient::hello(&dirs.socket());
        let pane = if what.contains("never given out") {
            one
        } else {
            c.subscribe(&block).0
        };
        case(&mut c, pane);
        assert_eq!(
            c.protocol_error(),
            code(ErrorCode::InvalidRequest),
            "{what}"
        );
    }
}

/// Runs a program that prints 60 styled, numbered lines once it reads a
/// line (then echoes what it reads), and a client that streams it from the
/// start. Returns the client,
/// its handle, the block and all its output.
fn sixty_lines(dirs: &Dirs) -> (FrameClient, PaneHandle, String, Vec<u8>) {
    let script = r#"read x; i=1; while [ $i -le 60 ]; do printf '\033[1;3%dmline %d\033[0m\n' $((i % 8)) $i; i=$((i + 1)); done; printf '\033[?25l\033]8;id=x;https://example.com/\033\\done'; cat"#;
    let mut c = FrameClient::hello(&dirs.socket());
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({"command": ["sh", "-c", script]})))
            .unwrap();
    let (pane, start) = c.subscribe(&new.block);
    assert_eq!(start, 0);
    c.send(&input(pane, 0, b"\n"));
    let out = c.read_output_until(pane, 0, "done");
    (c, pane, new.block, out)
}

/// Asserts that `a` and `b` show the same screen and cursor.
fn assert_same_screen(a: &DefaultTerminal, b: &DefaultTerminal) {
    let (a, b) = (a.snapshot(), b.snapshot());
    assert_eq!((a.size, a.cursor), (b.size, b.cursor));
    assert_eq!(a.rows, b.rows);
}

fn term_of(header: &SnapshotHeader) -> DefaultTerminal {
    DefaultTerminal::new(VtConfig {
        size: VtSize::new(header.cols, header.rows),
        ..VtConfig::default()
    })
}

#[test]
fn a_snapshot_is_the_screen_unless_asked_for_scrollback() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let (_c, _, block, out) = sixty_lines(&dirs);

    // Without `scrollback`, the snapshot rebuilds the screen and no lines
    // above it (issue #154); its header still counts the pane's scrollback,
    // for `block.scrollback`.
    let mut late = FrameClient::hello(&dirs.socket());
    let (r, snapshot) = late.attach(json!({"block": block}));
    let snapshot = snapshot.unwrap();
    let (header, vt) = SnapshotHeader::parse(&snapshot).unwrap();
    let mut whole = term_of(&header);
    whole.feed(&out);
    assert_eq!(r.offset, out.len() as u64);
    assert_eq!(header.lines, 0);
    assert!(header.scrollback > 0);
    assert_eq!(header.scrollback as usize, whole.scrollback_len());
    let mut rebuilt = term_of(&header);
    rebuilt.feed(vt);
    assert_same_screen(&rebuilt, &whole);
    assert_eq!(rebuilt.scrollback_len(), 0);
}

#[test]
fn a_snapshot_rebuilds_the_terminal() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let (_c, _, block, out) = sixty_lines(&dirs);

    // A second client attaches after the output: its snapshot, fed to a new
    // terminal, shows what a terminal fed the whole output shows.
    let mut late = FrameClient::hello(&dirs.socket());
    let (r, snapshot) = late.attach(json!({"block": block, "scrollback": 10}));
    assert!(r.snapshot);
    assert_eq!(r.offset, out.len() as u64);
    let snapshot = snapshot.unwrap();
    let (header, vt) = SnapshotHeader::parse(&snapshot).unwrap();
    let mut whole = term_of(&header);
    whole.feed(&out);
    assert_eq!(header.lines, 10);
    assert_eq!(header.scrollback as usize, whole.scrollback_len());
    let mut rebuilt = term_of(&header);
    rebuilt.feed(vt);
    assert_same_screen(&rebuilt, &whole);
    assert_eq!(rebuilt.scrollback_len(), 10);
    let len = whole.scrollback_len();
    assert_eq!(rebuilt.scrollback(0..10), whole.scrollback(len - 10..len));
    assert_eq!(
        String::from_utf8_lossy(&rebuilt.replay(10).bytes),
        String::from_utf8_lossy(&whole.replay(10).bytes)
    );

    // Lines the snapshot left out can be read as VT, here and on a line
    // connection alike.
    let read: ScrollbackResult = serde_json::from_value(late.ok(
        "block.scrollback",
        json!({"block": block, "start": 0, "count": 5}),
    ))
    .unwrap();
    assert_eq!(
        (read.offset, read.scrollback, read.start, read.lines),
        (r.offset, header.scrollback, 0, 5)
    );
    let mut lines = term_of(&header);
    lines.feed(read.vt.as_bytes());
    let mut want = term_of(&header);
    want.feed(&whole.scrollback_vt(0..5));
    assert_same_screen(&lines, &want);
    assert!(
        read.vt.contains("line 1\x1b") || read.vt.contains("line 1\r"),
        "{:?}",
        read.vt
    );
    let mut plain = Client::hello(&dirs.socket());
    let past_end = plain.ok(
        "block.scrollback",
        json!({"block": block, "start": header.scrollback + 5, "count": 5}),
    );
    assert_eq!(
        (past_end["lines"].as_u64(), past_end["vt"].as_str()),
        (Some(0), Some(""))
    );
    assert_eq!(
        plain.err(
            "block.scrollback",
            json!({"block": block, "start": 0, "count": 1001}),
        ),
        code(ErrorCode::InvalidParams)
    );
}

#[test]
fn a_client_resumes_from_retained_output() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let (mut c, pane, block, out) = sixty_lines(&dirs);
    c.ok("block.unsubscribe", json!({"pane": pane.get()}));
    // Output the client misses while it is away.
    let mut other = FrameClient::hello(&dirs.socket());
    let (watching, at) = other.subscribe(&block);
    assert_eq!(at, out.len() as u64);
    other.send(&input(watching, 0, b"more\n"));
    let missed = other.read_output_until(watching, at, "more\r\nmore\r\n");

    // It comes back where its terminal is: no snapshot, and the output from
    // there on.
    let from = 100;
    let (r, snapshot) = c.attach(json!({"block": block, "resume": from}));
    assert_eq!((r.offset, snapshot), (from, None));
    let pane = PaneHandle::new(r.pane).unwrap();
    let rest = c.read_output_until(pane, from, "more\r\nmore\r\n");
    assert_eq!(rest, [&out[from as usize..], &missed[..]].concat());

    // At the end of the output is fine too; past it is an error.
    let end = (out.len() + missed.len()) as u64;
    let mut fresh = FrameClient::hello(&dirs.socket());
    let (r, snapshot) = fresh.attach(json!({"block": block, "resume": end}));
    assert_eq!((r.offset, snapshot), (end, None));
    let mut ahead = FrameClient::hello(&dirs.socket());
    assert_eq!(
        ahead.err(
            "block.subscribe",
            json!({"block": block, "resume": end + 1})
        ),
        code(ErrorCode::InvalidParams)
    );
    let (r, _) = ahead.attach(json!({"block": block}));
    assert!(r.snapshot, "the failed subscribe left nothing behind");
}

#[test]
fn a_resume_from_output_no_longer_retained_gets_a_snapshot() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = FrameClient::hello(&dirs.socket());
    // More output than the server keeps for resuming.
    let script = "read x; head -c 600000 /dev/zero | tr '\\0' x; echo; echo END; read y";
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({"command": ["sh", "-c", script]})))
            .unwrap();
    let mut f = c.follow(&new.block);
    c.send(&input(f.pane, 0, b"\n"));
    c.follow_until(&mut f, "END");
    let mut again = FrameClient::hello(&dirs.socket());
    let (r, snapshot) = again.attach(json!({"block": new.block, "resume": 10}));
    assert!(r.snapshot);
    // The program now waits, so that is where the first client ends up too
    // (it may have had a snapshot-on-lag on the way).
    c.follow_to(&mut f, r.offset);
    let snapshot = snapshot.unwrap();
    let (header, vt) = SnapshotHeader::parse(&snapshot).unwrap();
    let mut rebuilt = term_of(&header);
    rebuilt.feed(vt);
    assert_same_screen(&rebuilt, &f.term);
}

impl FrameClient {
    fn list_len(&mut self) -> usize {
        let list: SessionListResult =
            serde_json::from_value(self.ok("session.list", json!({}))).unwrap();
        list.sessions.len()
    }
}

/// A client that stops reading while its pane floods leaves the writer
/// thread blocked in a write. Ending the connection must not wait on it.
#[test]
fn a_client_that_stops_reading_doesnt_hold_its_connection_open() {
    let dirs = Dirs::new();
    let server = Server::start(dirs.config());
    let events = server.events.subscribe(Filter::all());
    for bad in [false, true] {
        let mut c = FrameClient::hello(&dirs.socket());
        let new: SessionCreateResult =
            serde_json::from_value(c.ok("session.create", json!({"command": ["yes"]}))).unwrap();
        c.subscribe(&new.block);
        // Don't read: the socket's buffers fill and the writer blocks.
        thread::sleep(Duration::from_millis(300));
        if bad {
            // A protocol error the server can't deliver: it gives up after
            // its drain timeout.
            c.send_raw(&[0xff; 18]);
        } else {
            // The client is done sending.
            c.writer.shutdown(std::net::Shutdown::Write).unwrap();
        }
        wait_for(&events, "client disconnected", |e| {
            matches!(e, Event::ClientDisconnected { .. })
        });
    }
}

impl FrameClient {
    /// Reads `pane`'s output and snapshot frames without acking them until
    /// none comes for a while.
    fn read_unacked(&mut self, pane: PaneHandle) -> Vec<Frame> {
        let socket = self.reader.get_ref();
        socket
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut frames = Vec::new();
        loop {
            match frame::read_frame(&mut self.reader) {
                Ok(Some(f @ (Frame::Output { pane: p, .. } | Frame::Snapshot { pane: p, .. })))
                    if p == pane =>
                {
                    frames.push(f)
                }
                Ok(Some(Frame::InputAck {
                    pane,
                    offset,
                    outcome,
                })) => self.acks.push((pane, offset, outcome)),
                Ok(other) => panic!("expected output of {pane}, got {other:?}"),
                // Frames are written whole, so a timeout falls between two.
                Err(frame::ReadError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e) => panic!("{e}"),
            }
        }
        self.reader.get_ref().set_read_timeout(None).unwrap();
        frames
    }
}

/// Subscribes to a new block that runs `yes` once it reads a line, then
/// sends the line. The subscribe's snapshot ack goes before it, so the
/// window has taken it before the flood starts.
fn flood_after_subscribe(c: &mut FrameClient) -> (PaneHandle, u64) {
    let script = "read x; exec yes";
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({"command": ["sh", "-c", script]})))
            .unwrap();
    let (pane, start) = c.subscribe(&new.block);
    c.send(&input(pane, 0, b"\n"));
    (pane, start)
}

/// Flow control (#27): a pane sends only while its unacked output fits in
/// its window, so a client that stops acking gets about one window of a
/// flood, and an ack lets more through.
#[test]
fn output_past_the_window_waits_for_acks() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = FrameClient::hello(&dirs.socket());
    let (pane, _) = flood_after_subscribe(&mut c);

    // If `yes` outruns the writer, the backlog can pass its cap before the
    // first window is sent, and a snapshot-on-lag comes among these frames
    // (the window had room when it was asked for). Only output counts here.
    let unacked = c.read_unacked(pane);
    let bytes: usize = unacked
        .iter()
        .filter(|f| f.frame_type() == FrameType::Output)
        .map(wire_len)
        .sum();
    // The window starts at 32 KiB and may double once, on the snapshot's
    // ack; the last frame can carry 4 KiB of output (plus its header) past
    // it.
    assert!(
        bytes > 0 && bytes <= 68 * 1024 + frame::HEADER_LEN,
        "{bytes} bytes in {} frames before any ack",
        unacked.len()
    );
    // An ack for the last frame covers all of them, and opens the window.
    let end = c.ack_all(pane, &unacked);
    let more = c.read_unacked(pane);
    assert!(!more.is_empty(), "nothing after the ack");
    let (Frame::Output { offset: at, .. } | Frame::Snapshot { offset: at, .. }) = more[0] else {
        unreachable!("read_unacked reads only these")
    };
    assert!(at >= end, "the stream goes on after the acked frames");
}

fn wire_len(f: &Frame) -> usize {
    f.to_bytes().unwrap().len()
}

impl FrameClient {
    /// Acks the last of `frames` (output, or the last frame of a snapshot),
    /// which covers the rest, and returns the offset after them.
    fn ack_all(&mut self, pane: PaneHandle, frames: &[Frame]) -> u64 {
        let (acked, seq, end) = match frames.last() {
            Some(Frame::Output { offset, data, .. }) => {
                (FrameType::Output, *offset, offset + data.len() as u64)
            }
            Some(Frame::Snapshot {
                offset,
                more: false,
                ..
            }) => (FrameType::Snapshot, *offset, *offset),
            other => panic!("nothing to ack at the end: {other:?}"),
        };
        self.send(&Frame::Ack { pane, acked, seq });
        end
    }
}

/// Snapshot-on-lag (#28): a client that falls more than two windows behind
/// a flood gets a snapshot of the screen in place of the output it missed,
/// then output from the snapshot's offset on, with no gap.
#[test]
fn a_client_that_falls_behind_gets_a_snapshot_instead_of_the_backlog() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = FrameClient::hello(&dirs.socket());
    let (pane, _) = flood_after_subscribe(&mut c);
    // The window fills, and while the client doesn't ack, the backlog goes
    // past its cap: `yes` writes far more than 64 KiB in the half second
    // read_unacked waits.
    let unacked = c.read_unacked(pane);
    let end = c.ack_all(pane, &unacked);

    let frames = c.read_unacked(pane);
    let Some(Frame::Snapshot {
        offset: at,
        more: false,
        data,
        ..
    }) = frames.first()
    else {
        panic!("expected a snapshot first, got {:?}", frames.first())
    };
    assert!(*at > end, "the snapshot skips the backlog: {at} vs {end}");
    let (header, vt) = SnapshotHeader::parse(data).unwrap();
    assert_eq!((header.cols, header.rows), (80, 24));
    assert_eq!(header.lines, 0, "a snapshot-on-lag is the screen only");
    assert!(
        header.scrollback > 0,
        "it says how much scrollback there is"
    );
    assert!(String::from_utf8_lossy(vt).contains("y\r\ny"));
    // Output follows from the snapshot's offset, each frame where the last
    // one ended. The flood can outrun the writer again before the window
    // fills, so another snapshot-on-lag may come; output then goes on from
    // its offset.
    let mut next = *at;
    let mut outputs = 0;
    for f in &frames[1..] {
        match f {
            Frame::Output { offset, data, .. } => {
                assert_eq!(*offset, next, "a gap after the snapshot");
                next += data.len() as u64;
                outputs += 1;
            }
            Frame::Snapshot { offset, .. } => {
                assert!(*offset >= next, "a snapshot from the past");
                next = *offset;
            }
            other => panic!("expected output or a snapshot, got {other:?}"),
        }
    }
    assert!(outputs > 0, "no output after the snapshot");
}

// ---- Event subscriptions, capture and send ----

/// A frames connection subscribes to events and sees a block's life: made,
/// typed into, its program's exit and its close, in the bus's order. A
/// block filter, bad params, unsubscribing, and line-framed connections.
#[test]
fn event_subscriptions_follow_a_block_to_its_exit() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut lines = Client::hello(&dirs.socket());
    let mut c = FrameClient::hello(&dirs.socket());

    // Events need frames, like block.subscribe.
    assert_eq!(
        lines.err("events.subscribe", json!({})),
        code(ErrorCode::MethodNotFound)
    );
    let r = c.ok(
        "events.subscribe",
        json!({"kinds": ["block_created", "process_exited", "block_closed"]}),
    );
    assert_eq!(r, json!({"subscription": 1}));

    let s: SessionCreateResult = serde_json::from_value(lines.ok(
        "session.create",
        json!({"label": "job", "command": ["sh", "-c", "read line; exit 7"]}),
    ))
    .unwrap();
    let created = c.event();
    assert_eq!(created["subscription"], 1);
    assert_eq!(
        created["event"],
        json!({"kind": "block_created", "session": s.session, "window": s.window,
               "block": s.block})
    );

    // A block filter on it, resolved by ID suffix.
    let suffix = &s.block[s.block.len() - 8..];
    let r = c.ok(
        "events.subscribe",
        json!({"block": suffix, "kinds": ["process_exited"]}),
    );
    assert_eq!(r, json!({"subscription": 2, "block": s.block}));

    // block.send types into it, on a line-framed connection.
    let sent = lines.ok("block.send", json!({"block": s.block, "text": "go\n"}));
    assert_eq!(sent, json!({"block": s.block}));
    let mut seen = Vec::new();
    while seen.len() < 3 {
        seen.push(c.event());
    }
    let exited = json!({"kind": "process_exited", "session": s.session, "window": s.window,
                        "block": s.block, "code": 7});
    // Both subscriptions get the exit, with one sequence number; the block
    // closes after it. Each subscription's events come in order; two
    // subscriptions' may interleave.
    let of = |sub: u64| -> Vec<&Value> {
        seen.iter()
            .filter(|e| e["subscription"] == json!(sub))
            .collect()
    };
    let (one, two) = (of(1), of(2));
    assert_eq!((one.len(), two.len()), (2, 1), "{seen:?}");
    assert_eq!(one[0]["event"], exited);
    assert_eq!(two[0]["event"], exited);
    assert_eq!(one[0]["seq"], two[0]["seq"]);
    assert_eq!(one[1]["event"]["kind"], "block_closed");
    assert!(one[1]["seq"].as_u64() > one[0]["seq"].as_u64());
    assert!(created["seq"].as_u64() < one[0]["seq"].as_u64());

    // Bad params.
    for params in [json!({"block": "nope"}), json!({"session": "nope"})] {
        assert_eq!(c.err("events.subscribe", params), code(ErrorCode::NotFound));
    }
    for params in [
        json!({"session": "1", "block": "1"}),
        json!({"kinds": []}),
        json!({"kinds": ["block_closed", "block_closed"]}),
        json!({"kinds": ["no_such_kind"]}),
    ] {
        assert_eq!(
            c.err("events.subscribe", params.clone()),
            code(ErrorCode::InvalidParams),
            "{params}"
        );
    }

    // After unsubscribing, nothing more comes for subscription 1: a new
    // subscription's first event is the next notification.
    c.ok("events.unsubscribe", json!({"subscription": 1}));
    assert_eq!(
        c.err("events.unsubscribe", json!({"subscription": 1})),
        code(ErrorCode::InvalidParams)
    );
    let r = c.ok("events.subscribe", json!({"kinds": ["session_created"]}));
    assert_eq!(r["subscription"], 3, "numbers aren't reused");
    let s2: SessionCreateResult =
        serde_json::from_value(lines.ok("session.create", json!({}))).unwrap();
    let next = c.event();
    assert_eq!(next["subscription"], 3, "{next}");
    assert_eq!(
        next["event"],
        json!({"kind": "session_created", "session": s2.session})
    );
    assert!(c.notes.is_empty(), "{:?}", c.notes);
    assert!(c.pending.is_empty(), "{:?}", c.pending);
}

/// A client that follows a session's events after reading it once ends up
/// with what `session.list` says, through every call that changes the
/// layout, the focus, the active window and labels, and through a program's
/// exit and a client's resize.
#[test]
fn events_follow_layout_focus_and_labels() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut lines = Client::hello(&dirs.socket());
    let s: SessionCreateResult =
        serde_json::from_value(lines.ok("session.create", json!({"label": "work"}))).unwrap();

    let mut c = FrameClient::hello(&dirs.socket());
    c.ok(
        "events.subscribe",
        json!({"session": s.session, "kinds": ["layout_changed", "focus_changed",
               "active_window_changed", "window_order_changed", "label_changed"]}),
    );
    let mut next = || {
        let mut e = c.event()["event"].take();
        assert_eq!(e["session"], json!(s.session), "{e}");
        e.as_object_mut().unwrap().remove("session");
        e
    };
    let area = |block: &str, col: u16, row: u16, cols: u16, rows: u16| json!({"block": block, "area": {"col": col, "row": row, "cols": cols, "rows": rows}});
    let layout = |window: &str, blocks: Value| {
        json!({"kind": "layout_changed", "window": window,
               "size": {"cols": 80, "rows": 24},
               "effective_size": {"cols": 80, "rows": 24}, "blocks": blocks})
    };
    let focus = |window: &str, block: &str| json!({"kind": "focus_changed", "window": window, "block": block});
    let active = |window: &str| json!({"kind": "active_window_changed", "window": window});
    let id = |v: &Value| v.as_str().unwrap().to_owned();

    // A split: the new block's label, the window's whole layout, and the
    // focus on the new block.
    let r = lines.ok(
        "session.new_split",
        json!({"block": s.block, "direction": "right", "label": "side",
               "command": ["sh", "-c", "read line"]}),
    );
    let side = id(&r["block"]);
    assert_eq!(
        next(),
        json!({"kind": "label_changed", "object": side, "label": "side"})
    );
    assert_eq!(
        next(),
        layout(
            &s.window,
            json!([area(&s.block, 0, 0, 40, 24), area(&side, 40, 0, 40, 24)])
        )
    );
    assert_eq!(next(), focus(&s.window, &side));

    // A divider.
    lines.ok(
        "session.resize_block",
        json!({"block": side, "direction": "left", "delta": 0.25}),
    );
    assert_eq!(
        next(),
        layout(
            &s.window,
            json!([area(&s.block, 0, 0, 20, 24), area(&side, 20, 0, 60, 24)])
        )
    );

    // A second window becomes active; selecting the first goes back.
    let w2 = lines.ok("session.new_window", json!({"session": "work"}));
    let (window2, block2) = (id(&w2["window"]), id(&w2["block"]));
    assert_eq!(
        next(),
        layout(&window2, json!([area(&block2, 0, 0, 80, 24)]))
    );
    assert_eq!(next(), focus(&window2, &block2));
    assert_eq!(next(), active(&window2));
    // Selecting it again changes nothing and sends nothing.
    lines.ok("session.select_window", json!({"window": window2}));
    let r = lines.ok("session.select_window", json!({"window": "1"}));
    assert_eq!(r, json!({"session": s.session, "window": s.window}));
    assert_eq!(next(), active(&s.window));

    // Focusing a block makes its window active, too.
    let r = lines.ok("session.focus_block", json!({"block": block2}));
    assert_eq!(
        r,
        json!({"session": s.session, "window": window2, "block": block2})
    );
    assert_eq!(next(), active(&window2));
    lines.ok("session.focus_block", json!({"block": s.block}));
    assert_eq!(next(), focus(&s.window, &s.block));
    assert_eq!(next(), active(&s.window));

    // A window's place among the tabs. Past the end is last.
    let order = |windows: [&str; 2]| json!({"session": s.session, "windows": windows});
    let r = lines.ok("session.move_window", json!({"window": window2, "to": 1}));
    assert_eq!(r, order([&window2, &s.window]));
    assert_eq!(
        next(),
        json!({"kind": "window_order_changed", "windows": [window2, s.window]})
    );
    let r = lines.ok("session.move_window", json!({"window": window2, "to": 1}));
    assert_eq!(r, order([&window2, &s.window]), "no change, no event");
    lines.ok("session.move_window", json!({"window": window2, "to": 9}));
    assert_eq!(
        next(),
        json!({"kind": "window_order_changed", "windows": [s.window, window2]})
    );
    let e = lines.err("session.move_window", json!({"window": window2, "to": 0}));
    assert_eq!(e, code(ErrorCode::InvalidParams));

    // Labels: set, found by, cleared.
    let label = |object: &str, label: Option<&str>| {
        let mut e = json!({"kind": "label_changed", "object": object});
        if let Some(l) = label {
            e["label"] = json!(l);
        }
        e
    };
    let r = lines.ok(
        "session.set_window_label",
        json!({"window": window2, "label": "logs"}),
    );
    assert_eq!(r, json!({"window": window2}));
    assert_eq!(next(), label(&window2, Some("logs")));
    let r = lines.ok("block.set_label", json!({"block": block2, "label": "tail"}));
    assert_eq!(r, json!({"block": block2}));
    assert_eq!(next(), label(&block2, Some("tail")));
    lines.ok("session.set_window_label", json!({"window": "logs"}));
    assert_eq!(next(), label(&window2, None));
    lines.ok("block.set_label", json!({"block": "tail"}));
    assert_eq!(next(), label(&block2, None));
    let r = lines.ok(
        "session.set_label",
        json!({"session": "work", "label": "play"}),
    );
    assert_eq!(r, json!({"session": s.session}));
    assert_eq!(next(), label(&s.session, Some("play")));

    // Bad targets and labels change nothing.
    for (method, params, want) in [
        (
            "session.select_window",
            json!({"window": "no"}),
            ErrorCode::NotFound,
        ),
        (
            "session.move_window",
            json!({"window": "no", "to": 1}),
            ErrorCode::NotFound,
        ),
        (
            "session.focus_block",
            json!({"block": "no"}),
            ErrorCode::NotFound,
        ),
        (
            "session.set_label",
            json!({"session": "no"}),
            ErrorCode::NotFound,
        ),
        (
            "session.set_window_label",
            json!({"window": "no"}),
            ErrorCode::NotFound,
        ),
        (
            "block.set_label",
            json!({"block": "no"}),
            ErrorCode::NotFound,
        ),
        (
            "block.mark_viewed",
            json!({"block": "no"}),
            ErrorCode::NotFound,
        ),
        (
            "session.set_label",
            json!({"session": "play", "label": "12"}),
            ErrorCode::InvalidParams,
        ),
        (
            "block.set_label",
            json!({"block": block2, "label": "a b"}),
            ErrorCode::InvalidParams,
        ),
    ] {
        assert_eq!(lines.err(method, params), code(want), "{method}");
    }

    // A program's exit gives its room to its sibling.
    lines.ok("block.send", json!({"block": side, "text": "go\n"}));
    assert_eq!(
        next(),
        layout(&s.window, json!([area(&s.block, 0, 0, 80, 24)]))
    );

    // Closing the active window's last block makes the other one active.
    lines.ok("session.close_block", json!({"block": s.block}));
    assert_eq!(next(), active(&window2));

    // A client's viewport lays the windows out again.
    let mut desk = FrameClient::hello(&dirs.socket());
    desk.send(&viewport(100, 30, true));
    desk.ok("session.attach", json!({"session": s.session}));
    let e = next();
    assert_eq!(e["kind"], "layout_changed");
    assert_eq!(e["size"], json!({"cols": 100, "rows": 30}));
    assert_eq!(e["blocks"], json!([area(&block2, 0, 0, 100, 30)]));

    let list = lines.list();
    let session = &list.sessions[0];
    assert_eq!(session.label.as_deref(), Some("play"));
    assert_eq!(session.active_window, window2);
    assert_eq!(session.windows[0].focused, block2);
}

/// `block.capture` reads the screen and the newest scrollback as text,
/// soft-wrapped rows joined into one line; `block.send` refuses too much
/// text.
#[test]
fn capture_reads_the_screen_and_scrollback_as_text() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut c = Client::hello(&dirs.socket());
    let script = r#"printf '%0100d\n' 0; i=1; while [ $i -le 40 ]; do echo line$i; i=$((i+1)); done; exec cat"#;
    let s: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({"command": ["sh", "-c", script]})))
            .unwrap();
    let mut screen = Value::Null;
    wait_until("the last line on screen", || {
        screen = c.ok("block.capture", json!({"block": s.block}));
        screen["text"].as_str().unwrap().ends_with("line40\n")
    });
    assert_eq!(screen["block"], json!(s.block));
    assert_eq!(
        (screen["cols"].clone(), screen["rows"].clone()),
        (json!(80), json!(24))
    );
    assert_eq!(screen["lines"], 0);
    let text = screen["text"].as_str().unwrap();
    // 42 rows of output (the long line takes two), then the cursor's
    // blank row: 19 rows went to scrollback, and the screen starts with
    // line18.
    assert_eq!(screen["scrollback"], 19);
    assert!(text.starts_with("line18\n"), "{text}");
    assert_eq!(text.lines().count(), 23);

    let all = c.ok(
        "block.capture",
        json!({"block": s.block, "scrollback": 1000}),
    );
    assert_eq!(all["lines"], 19);
    let all_text = all["text"].as_str().unwrap();
    let mut want = format!("{}\n", "0".repeat(100));
    for i in 1..=40 {
        want.push_str(&format!("line{i}\n"));
    }
    assert_eq!(all_text, want);
    assert!(all["offset"].as_u64().unwrap() > 0);

    let two = c.ok("block.capture", json!({"block": s.block, "scrollback": 2}));
    assert_eq!(two["lines"], 2);
    assert!(
        two["text"]
            .as_str()
            .unwrap()
            .starts_with("line16\nline17\nline18\n")
    );

    assert_eq!(
        c.err(
            "block.send",
            json!({"block": s.block, "text": "x".repeat(64 * 1024 + 1)})
        ),
        code(ErrorCode::InvalidParams)
    );
    assert_eq!(
        c.err("block.capture", json!({"block": "nope"})),
        code(ErrorCode::NotFound)
    );
}
