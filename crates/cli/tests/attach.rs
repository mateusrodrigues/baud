//! `baud attach` end to end: a daemon in this process (blocks run `cat`),
//! and the `baud` binary run in a pseudo-terminal, as a person would run
//! it, typing into it and reading what it draws.

#![cfg(unix)]

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baud_server::daemon::{Daemon, DaemonConfig, ShutdownHandle, StartError};
use baud_server::network::NetworkConfig;
use baud_server::network::devices::create_empty;
use baud_server::pty::{Pty, PtyCommand, PtyOutput, PtySize};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A runtime and a state directory, and a daemon on them; all gone on
/// drop.
struct Server {
    root: PathBuf,
    shutdown: ShutdownHandle,
    thread: Option<JoinHandle<Result<(), StartError>>>,
}

impl Server {
    fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-attach-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b.create(&root).unwrap();
        b.create(root.join("run")).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let mut config =
            DaemonConfig::named("default", root.join("run"), &root.join("state")).unwrap();
        config.command = PtyCommand::new("cat");
        let devices = root.join("devices");
        create_empty(&devices).unwrap();
        let mut network = NetworkConfig::new(devices, root.join("host_key"));
        network.bind = "127.0.0.1:0".parse().unwrap();
        config.network = Some(network);
        let daemon = Daemon::start(config).unwrap();
        let shutdown = daemon.shutdown_handle();
        let thread = Some(thread::spawn(move || daemon.run()));
        Self {
            root,
            shutdown,
            thread,
        }
    }

    fn runtime(&self) -> PathBuf {
        self.root.join("run")
    }

    /// Runs `baud --json args...` without a terminal and returns its
    /// result.
    fn ok(&self, args: &[&str]) -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_baud"))
            .arg("--runtime-dir")
            .arg(self.runtime())
            .arg("--json")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// The first session's first window's size.
    fn window_size(&self) -> Value {
        self.ok(&["session", "list"])["sessions"][0]["windows"][0]["size"].clone()
    }

    /// Waits until the first window's size is `size`.
    fn wait_for_size(&self, size: Value) {
        let start = Instant::now();
        loop {
            let now = self.window_size();
            if now == size {
                return;
            }
            assert!(start.elapsed() < TIMEOUT, "the window stayed at {now}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Starts `baud --json attach args...` in a terminal of `size`.
    fn attach(&self, size: PtySize, args: &[&str]) -> Attached {
        let mut cmd = PtyCommand::new(env!("CARGO_BIN_EXE_baud"));
        cmd.arg("--runtime-dir")
            .arg(self.runtime())
            .arg("--json")
            .arg("attach")
            .args(args)
            .env_remove("XDG_RUNTIME_DIR")
            .size(size);
        let (pty, out) = Pty::spawn(&cmd).unwrap();
        Attached {
            pty,
            out,
            seen: Vec::new(),
        }
    }

    /// `baud --json args...` in a terminal of `size`, on another machine: it
    /// finds no server on its own, and has a stand-in for ssh that runs the
    /// remote command here.
    fn elsewhere(&self, size: PtySize, args: &[&str]) -> Attached {
        let ssh = self.root.join("ssh");
        std::fs::write(
            &ssh,
            format!(
                "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\n\
                 export XDG_RUNTIME_DIR='{}'\nexec sh -c \"exec $3\"\n",
                self.runtime().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A program in a terminal starts in its home directory.
        let home = self.root.join("laptop");
        std::fs::create_dir_all(&home).unwrap();
        let mut cmd = PtyCommand::new(env!("CARGO_BIN_EXE_baud"));
        cmd.arg("--json")
            .args(args)
            .env("BAUD_SSH", &ssh)
            .env("XDG_RUNTIME_DIR", self.root.join("nothing-here"))
            .env("XDG_STATE_HOME", &home)
            .env("HOME", &home)
            .size(size);
        let (pty, out) = Pty::spawn(&cmd).unwrap();
        Attached {
            pty,
            out,
            seen: Vec::new(),
        }
    }

    /// Starts `baud attach` and waits until it drew the block: the
    /// terminal is in raw mode by then, so keys go to the block.
    fn attach_ready(&self, size: PtySize, args: &[&str]) -> Attached {
        let mut a = self.attach(size, args);
        // The soft reset that comes before the first frame it draws.
        a.expect("\x1b[!p");
        a
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        if let Some(t) = self.thread.take() {
            t.join().unwrap().unwrap();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// `baud attach` running in a terminal.
struct Attached {
    pty: Pty,
    out: PtyOutput,
    /// Everything it wrote so far.
    seen: Vec<u8>,
}

impl Attached {
    /// Reads until what it wrote contains `needle`.
    fn expect(&mut self, needle: &str) {
        let start = Instant::now();
        while !contains(&self.seen, needle.as_bytes()) {
            let left = TIMEOUT.saturating_sub(start.elapsed());
            match self.out.recv_timeout(left) {
                Ok(bytes) => self.seen.extend_from_slice(&bytes),
                Err(_) => panic!("no {needle:?} in {:?}", String::from_utf8_lossy(&self.seen)),
            }
        }
    }

    fn type_(&self, keys: &[u8]) {
        self.pty.write_all(keys).unwrap();
    }

    /// Waits for it to exit; its exit code and everything it wrote.
    fn wait(mut self) -> (i32, String) {
        let start = Instant::now();
        let status = loop {
            if let Some(s) = self.pty.try_wait().unwrap() {
                break s;
            }
            assert!(start.elapsed() < TIMEOUT, "baud attach didn't exit");
            while let Ok(bytes) = self.out.try_recv() {
                self.seen.extend_from_slice(&bytes);
            }
            thread::sleep(Duration::from_millis(10));
        };
        while let Ok(bytes) = self.out.recv_timeout(Duration::from_millis(200)) {
            self.seen.extend_from_slice(&bytes);
        }
        (
            status.code().expect("exited, not killed"),
            String::from_utf8_lossy(&self.seen).into_owned(),
        )
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The last line of JSON in what `baud --json attach` wrote.
fn summary(out: &str) -> Value {
    let line = out
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .unwrap_or_else(|| panic!("no JSON in {out:?}"));
    serde_json::from_str(line.trim()).unwrap()
}

#[test]
fn attach_types_resizes_and_detaches() {
    let server = Server::start();
    let created = server.ok(&["session", "create", "--label", "work"]);
    let session = created["session"].as_str().unwrap().to_owned();
    let block = created["block"].as_str().unwrap().to_owned();

    let mut a = server.attach_ready(PtySize::new(100, 30), &[]);
    // The window takes the terminal's size.
    server.wait_for_size(json!({"cols": 100, "rows": 30}));
    // What's typed reaches `cat`, and its echo comes back.
    a.type_(b"hello\r");
    a.expect("hello\r\nhello\r\n");

    // A resize goes to the server as a new viewport.
    a.pty.resize(PtySize::new(90, 20)).unwrap();
    server.wait_for_size(json!({"cols": 90, "rows": 20}));
    a.type_(b"again\r");
    a.expect("again\r\nagain\r\n");

    // Ctrl-\ detaches, and the session keeps running.
    a.type_(b"\x1c");
    let (code, out) = a.wait();
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        summary(&out),
        json!({"session": session, "block": block, "ended": "detached"})
    );
    let list = server.ok(&["session", "list"]);
    assert_eq!(list["sessions"][0]["id"], json!(session));
}

const THROUGH_SSH: &[&str] = &[
    "--host",
    "far-away",
    "--remote-command",
    env!("CARGO_BIN_EXE_baud"),
];

/// Attaches to the only session with `baud args... attach` on another
/// machine, types, and detaches with `last` typed right before.
fn attach_from_elsewhere(server: &Server, args: &[&str], last: &str) {
    server.ok(&["session", "create"]);
    let mut a = server.elsewhere(PtySize::new(100, 30), &[args, &["attach"]].concat());
    a.expect("\x1b[!p");
    server.wait_for_size(json!({"cols": 100, "rows": 30}));
    a.type_(b"far\r");
    a.expect("far\r\nfar\r\n");
    a.type_(format!("{last}\x1c").as_bytes());
    let (code, out) = a.wait();
    assert_eq!(code, 0, "{out}");
    assert_eq!(summary(&out)["ended"], json!("detached"));
}

#[test]
fn attach_through_ssh() {
    attach_from_elsewhere(&Server::start(), THROUGH_SSH, "");
}

#[test]
fn attach_to_a_paired_server() {
    let server = Server::start();
    // Pairs through ssh, and needs it no more.
    let pair = [THROUGH_SSH, &["pair", "join", "--name", "desk"]].concat();
    let (code, out) = server.elsewhere(PtySize::new(200, 30), &pair).wait();
    assert_eq!(code, 0, "{out}");
    assert_eq!(summary(&out)["name"], "desk");
    attach_from_elsewhere(&server, &["--host", "desk"], "away\r");
    // What was typed last got there too.
    let block = &server.ok(&["session", "list"])["sessions"][0]["windows"][0]["blocks"][0]["id"];
    let start = Instant::now();
    loop {
        let screen = server.ok(&["capture", block.as_str().unwrap()])["text"].clone();
        if screen.as_str().unwrap().contains("away\naway") {
            break;
        }
        assert!(start.elapsed() < TIMEOUT, "the screen stays {screen}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn another_detach_key() {
    let server = Server::start();
    // Without ISIG in the block's terminal, so Ctrl-\ reaches `cat` as a
    // byte instead of stopping it with SIGQUIT.
    server.ok(&[
        "session",
        "create",
        "--",
        "sh",
        "-c",
        "stty -isig; echo ready; exec cat",
    ]);
    let mut a = server.attach_ready(PtySize::new(80, 24), &["--detach-key", "^b"]);
    server.wait_for_size(json!({"cols": 80, "rows": 24}));
    a.expect("ready");
    // Ctrl-\ is a key like any other now: `cat` gets it and echoes the
    // line back.
    a.type_(b"x\x1cy\r");
    a.expect("y\r\nx");
    a.type_(b"\x02");
    let (code, out) = a.wait();
    assert_eq!(code, 0, "{out}");
    assert_eq!(summary(&out)["ended"], json!("detached"));
}

#[test]
fn the_session_ending_ends_attach() {
    let server = Server::start();
    server.ok(&["session", "create"]);
    let mut a = server.attach_ready(PtySize::new(80, 24), &[]);
    a.type_(b"bye\r");
    a.expect("bye\r\nbye\r\n");
    // Ctrl-D ends `cat`, its block and the session.
    a.type_(b"\x04");
    let (code, out) = a.wait();
    assert_eq!(code, 0, "{out}");
    assert_eq!(summary(&out)["ended"], json!("closed"));
}

#[test]
fn a_closed_split_moves_to_the_focused_block() {
    let server = Server::start();
    let created = server.ok(&["session", "create"]);
    let first = created["block"].as_str().unwrap().to_owned();
    let second = server.ok(&["session", "new-split", &first, "--direction", "right"])["block"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut a = server.attach_ready(PtySize::new(80, 24), &[]);
    // The new split has the focus; it is half the terminal, so it shows as
    // text with a status line.
    a.expect("pane ");
    a.type_(b"one\r");
    a.expect("one");
    a.type_(b"\x04");
    // Its program exited, and the block closed: the other one is the whole
    // window now, the terminal's size, so its bytes go straight through,
    // starting with a clear screen.
    a.expect("\x1b[2J");
    a.type_(b"two\r");
    a.expect("two\r\ntwo\r\n");
    a.type_(b"\x1c");
    let (code, out) = a.wait();
    assert_eq!(code, 0, "{out}");
    let s = summary(&out);
    assert_eq!(s["ended"], json!("detached"));
    assert_eq!(
        s["block"],
        json!(first),
        "the split {second} closed: {out:?}"
    );
}

#[test]
fn sigint_exits_130_and_restores_the_terminal() {
    let server = Server::start();
    server.ok(&["session", "create"]);
    let mut a = server.attach_ready(PtySize::new(80, 24), &[]);
    a.type_(b"hi\r");
    a.expect("hi\r\nhi\r\n");
    // SAFETY: signalling a child process we started and haven't reaped.
    unsafe { libc::kill(a.pty.pid() as i32, libc::SIGINT) };
    let (code, out) = a.wait();
    assert_eq!(code, 130, "{out}");
    assert!(out.contains("interrupted"), "{out}");
    // The modes it may have changed are put back.
    assert!(out.contains("\x1b[?1049l"), "{out:?}");
}

#[test]
fn which_session() {
    let server = Server::start();
    // None yet: nothing to attach to (exit 1).
    let (code, out) = server.attach(PtySize::new(80, 24), &[]).wait();
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("baud session create"), "{out}");

    server.ok(&["session", "create", "--label", "a"]);
    server.ok(&["session", "create", "--label", "b"]);
    // Two: say which (exit 2).
    let (code, out) = server.attach(PtySize::new(80, 24), &[]).wait();
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("a, b"), "{out}");
    // A name that matches none (exit 3).
    let (code, out) = server.attach(PtySize::new(80, 24), &["nope"]).wait();
    assert_eq!(code, 3, "{out}");

    let mut a = server.attach_ready(PtySize::new(80, 24), &["b"]);
    a.type_(b"b!\r");
    a.expect("b!\r\nb!\r\n");
    a.type_(b"\x1c");
    assert_eq!(a.wait().0, 0);
}

#[test]
fn without_a_terminal() {
    let server = Server::start();
    server.ok(&["session", "create"]);
    let out = Command::new(env!("CARGO_BIN_EXE_baud"))
        .arg("--runtime-dir")
        .arg(server.runtime())
        .args(["--json", "attach"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["error"]["name"], json!("usage"));
}

#[test]
fn bad_detach_keys_are_usage_errors() {
    let out = Command::new(env!("CARGO_BIN_EXE_baud"))
        .args(["--json", "attach", "--detach-key", "x"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}
