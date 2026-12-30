//! The `baud` binary end to end: a daemon on a scratch runtime and state
//! directory, in this process, and the CLI run against it as a script
//! would, checking `--json` output and exit codes. Blocks run `cat`, so
//! these need a Unix system with it on `PATH`.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};

use baud_server::daemon::{Daemon, DaemonConfig, ShutdownHandle, StartError};
use baud_server::events::EventBus;
use baud_server::network::NetworkConfig;
use baud_server::pty::PtyCommand;
use serde_json::{Value, json};

// ---- Scratch directories and a server ----

/// A runtime directory and a state directory, removed on drop.
struct Dirs {
    root: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-cli-{}-{}",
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
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A daemon named `name` running on its own thread, stopped on drop.
struct Server {
    shutdown: ShutdownHandle,
    thread: Option<JoinHandle<Result<(), StartError>>>,
    events: EventBus,
}

impl Server {
    fn start(dirs: &Dirs, name: &str) -> Self {
        Self::start_with(dirs, name, |_| {})
    }

    fn start_with(dirs: &Dirs, name: &str, tweak: impl FnOnce(&mut DaemonConfig)) -> Self {
        let mut config = DaemonConfig::named(name, dirs.runtime(), &dirs.state()).unwrap();
        config.command = PtyCommand::new("cat");
        tweak(&mut config);
        let daemon = Daemon::start(config).unwrap();
        let shutdown = daemon.shutdown_handle();
        let events = daemon.events();
        let thread = Some(thread::spawn(move || daemon.run()));
        Self {
            shutdown,
            thread,
            events,
        }
    }

    /// Spawns `baud args` once no event subscription is left from an
    /// earlier run, and returns once it has subscribed.
    fn spawn_subscribed(&self, dirs: &Dirs, args: &[&str]) -> std::process::Child {
        eventually("earlier subscriptions gone", || {
            self.events.subscriber_count() == 0
        });
        let child = spawn(dirs, args);
        eventually("subscribed", || self.events.subscriber_count() > 0);
        child
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        if let Some(t) = self.thread.take() {
            t.join().unwrap().unwrap();
        }
    }
}

// ---- Running the CLI ----

/// What a run of `baud` gave.
struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    fn from(out: Output) -> Self {
        Run {
            code: out
                .status
                .code()
                .expect("baud exited, not killed by a signal"),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        }
    }

    /// The single line of JSON a `--json` success prints.
    fn json(&self) -> Value {
        assert_eq!(self.code, 0, "baud failed: {}", self.stderr);
        assert!(self.stderr.is_empty(), "stderr: {}", self.stderr);
        assert_eq!(self.stdout.lines().count(), 1, "{}", self.stdout);
        serde_json::from_str(&self.stdout).unwrap()
    }

    /// The error a `--json` failure prints on stderr, checked against the
    /// exit code. Nothing goes to stdout.
    fn json_error(&self, code: i32) -> Value {
        assert_eq!(
            self.code, code,
            "stdout: {}\nstderr: {}",
            self.stdout, self.stderr
        );
        assert!(self.stdout.is_empty(), "stdout: {}", self.stdout);
        assert_eq!(self.stderr.lines().count(), 1, "{}", self.stderr);
        let v: Value = serde_json::from_str(&self.stderr).unwrap();
        assert!(v["error"]["message"].is_string(), "{v}");
        v["error"].clone()
    }
}

fn baud() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_baud"));
    // Never reach the real server of whoever runs the tests: no
    // $XDG_RUNTIME_DIR, and no home to find a state directory in. (A real
    // /run/user/<uid> is still found; tests that rely on its absence check
    // with `has_run_user`.)
    c.env_remove("XDG_RUNTIME_DIR");
    c.env_remove("XDG_STATE_HOME");
    c.env_remove("HOME");
    c.stdin(Stdio::null());
    c
}

/// Runs `baud --runtime-dir <dirs' runtime dir> args...`.
fn run(dirs: &Dirs, args: &[&str]) -> Run {
    Run::from(
        baud()
            .arg("--runtime-dir")
            .arg(dirs.runtime())
            .args(args)
            .output()
            .unwrap(),
    )
}

/// Runs with `--json` and returns the result.
fn ok(dirs: &Dirs, args: &[&str]) -> Value {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    run(dirs, &all).json()
}

/// Runs with `--json`, expects exit status `code`, and returns the error.
fn fails(dirs: &Dirs, code: i32, args: &[&str]) -> Value {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    run(dirs, &all).json_error(code)
}

fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

// ---- devices and the host key ----

// RFC 8032 test 1's public key, and the P-256 base point.
const ED: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea";
const P256: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=";

/// A server with its network listener on loopback, trusting no device yet.
fn network_server(dirs: &Dirs) -> Server {
    use std::os::unix::fs::PermissionsExt;
    let devices = dirs.root.join("authorized_devices");
    std::fs::write(&devices, "# my devices\n").unwrap();
    std::fs::set_permissions(&devices, std::fs::Permissions::from_mode(0o600)).unwrap();
    Server::start_with(dirs, "default", |config| {
        let mut network = NetworkConfig::new(devices, dirs.root.join("host_key"));
        network.bind = "127.0.0.1:0".parse().unwrap();
        config.network = Some(network);
    })
}

#[test]
fn devices_verbs() {
    let dirs = Dirs::new();
    let _server = network_server(&dirs);

    assert_eq!(ok(&dirs, &["devices", "list"]), json!({"devices": []}));
    let laptop = ok(
        &dirs,
        &[
            "devices",
            "add",
            &format!("{ED} me@laptop"),
            "--label",
            "Laptop",
            "--scope",
            "full",
        ],
    );
    let ed_fp = str_of(&laptop["device"]["fingerprint"]).to_owned();
    assert_eq!(laptop["device"]["key"], ED);
    assert_eq!(laptop["device"]["scope"], "full");
    let phone = ok(
        &dirs,
        &["devices", "add", P256, "-l", "Laptop", "-s", "read-only"],
    );
    let p_fp = str_of(&phone["device"]["fingerprint"]).to_owned();

    // The same key twice is bad usage; so is a bad scope.
    let e = fails(
        &dirs,
        2,
        &["devices", "add", ED, "-l", "Again", "-s", "full"],
    );
    assert_eq!(e["name"], "invalid_params");
    let e = fails(&dirs, 2, &["devices", "set-scope", &p_fp, "admin"]);
    assert_eq!(e["name"], "invalid_params");

    // A shared label names nobody: exit 3, with both fingerprints.
    let e = fails(&dirs, 3, &["devices", "revoke", "Laptop"]);
    assert_eq!(e["name"], "ambiguous");
    let mut fps: Vec<&str> = e["data"]["fingerprints"]
        .as_array()
        .unwrap()
        .iter()
        .map(str_of)
        .collect();
    fps.sort_unstable();
    let mut want = [ed_fp.as_str(), p_fp.as_str()];
    want.sort_unstable();
    assert_eq!(fps, want);

    let r = ok(&dirs, &["devices", "set-scope", &p_fp, "input"]);
    assert_eq!(r["device"]["scope"], "input");
    assert_eq!(r["closed"], 0);
    let r = ok(&dirs, &["devices", "revoke", &ed_fp]);
    assert_eq!(r["device"]["label"], "Laptop");
    assert_eq!(r["closed"], 0);
    let e = fails(&dirs, 3, &["devices", "revoke", &ed_fp]);
    assert_eq!(e["name"], "not_found");

    let list = run(&dirs, &["devices", "ls"]);
    assert_eq!(list.code, 0, "{}", list.stderr);
    assert!(
        list.stdout.contains("Laptop") && list.stdout.contains(&p_fp),
        "{}",
        list.stdout
    );
    assert!(!list.stdout.contains(&ed_fp), "{}", list.stdout);
    let file = std::fs::read_to_string(dirs.root.join("authorized_devices")).unwrap();
    assert!(file.starts_with("# my devices\n"), "{file}");
    assert!(file.contains(P256) && !file.contains(ED), "{file}");

    let r = ok(&dirs, &["server", "rotate-key"]);
    assert_ne!(r["fingerprint"], r["previous_fingerprint"]);
    assert_eq!(r["notified"], 0);
    let again = ok(&dirs, &["server", "rotate-key"]);
    assert_eq!(again["previous"], r["key"]);
}

#[test]
fn devices_need_the_network_listener() {
    let dirs = Dirs::new();
    let _server = Server::start(&dirs, "default");
    let e = fails(&dirs, 2, &["devices", "list"]);
    assert_eq!(e["name"], "method_not_found");
    assert!(str_of(&e["message"]).contains("--quic"), "{e}");
}

// ---- pairing ----

/// A `baud pair` that is waiting for a device.
struct Pairing {
    child: std::process::Child,
    stdout: BufReader<std::process::ChildStdout>,
    offer: Value,
}

impl Pairing {
    fn open(dirs: &Dirs, args: &[&str]) -> Self {
        let mut all = vec!["--json", "pair"];
        all.extend_from_slice(args);
        let mut child = spawn(dirs, &all);
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let offer = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        Self {
            child,
            stdout,
            offer,
        }
    }

    /// Waits for it to end: its exit status, and the rest of its output.
    fn end(mut self) -> (i32, String) {
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut self.stdout, &mut rest).unwrap();
        (self.child.wait().unwrap().code().unwrap(), rest)
    }
}

/// `baud pair join args` as a machine whose state is in `state`, with
/// `input` on stdin.
fn join(dirs: &Dirs, state: &str, args: &[&str], input: &str) -> Run {
    let mut child = baud()
        .env("XDG_STATE_HOME", dirs.root.join(state))
        .env("HOME", dirs.root.join(state))
        .args(["--json", "pair", "join"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // It may be gone before it reads anything.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    Run::from(child.wait_with_output().unwrap())
}

#[test]
fn pair_and_join() {
    let dirs = Dirs::new();
    let _server = network_server(&dirs);

    // With the link.
    let pairing = Pairing::open(&dirs, &["--scope", "input"]);
    let link = str_of(&pairing.offer["link"]).to_owned();
    assert!(link.starts_with("baud://pair?v=1&a=127.0.0.1:"), "{link}");
    let joined = join(&dirs, "laptop", &["--label", "Laptop", "-n", "desk"], &link).json();
    let (code, rest) = pairing.end();
    assert_eq!(code, 0, "{rest}");
    let ended: Value = serde_json::from_str(&rest).unwrap();
    assert_eq!(ended["outcome"], "paired");
    assert_eq!(ended["confirmation"], joined["confirmation"]);
    assert_eq!(ended["device"]["fingerprint"], joined["device"]);
    assert_eq!(ended["device"]["label"], "Laptop");
    assert_eq!(
        (&joined["name"], &joined["scope"]),
        (&json!("desk"), &json!("input"))
    );
    let first = ok(&dirs, &["devices", "list"]);
    assert_eq!(first["devices"][0]["fingerprint"], joined["device"]);

    // The code is used up: the server isn't there for pairing any more.
    let e = join(&dirs, "phone", &[], &link).json_error(4);
    assert!(str_of(&e["message"]).contains("isn't pairing"), "{e}");

    // With the address and the words, one a line.
    let pairing = Pairing::open(&dirs, &["--label", "Tablet"]);
    let address = str_of(&pairing.offer["addresses"][0]).to_owned();
    let words = str_of(&pairing.offer["words"]).to_owned();
    // A wrong code first: the right words of nobody's pairing.
    let wrong = "zoo ".repeat(11) + "wrong";
    let e = join(&dirs, "phone", &[&address], &wrong).json_error(1);
    assert!(str_of(&e["message"]).contains("code is wrong"), "{e}");
    let joined = join(&dirs, "phone", &[&address], &words.replace(' ', "\n")).json();
    assert_eq!(
        (&joined["label"], &joined["scope"]),
        (&json!("Tablet"), &json!("full"))
    );
    assert_eq!(joined["addresses"], json!([address]));
    assert_eq!(pairing.end().0, 0);

    // The same machine again: the same key, so still two devices, and one
    // saved server, under the name it had.
    let pairing = Pairing::open(&dirs, &[]);
    let link = str_of(&pairing.offer["link"]).to_owned();
    let again = join(&dirs, "laptop", &[], &link).json();
    assert_eq!(
        (&again["name"], &again["label"]),
        (&json!("desk"), &json!("Laptop"))
    );
    assert_eq!(pairing.end().0, 0);
    let devices = ok(&dirs, &["devices", "list"]);
    assert_eq!(devices["devices"].as_array().unwrap().len(), 2);
    assert_eq!(devices["devices"][0]["scope"], "full");
}

/// `baud --json args` on another machine, whose state is in `state`: it
/// has no server of its own.
fn elsewhere(dirs: &Dirs, state: &str, args: &[&str]) -> Run {
    // Nothing answers here: a connection through ssh would fail.
    let no_ssh = dirs.root.join("no-ssh");
    Run::from(
        baud()
            .env("XDG_STATE_HOME", dirs.root.join(state))
            .env("HOME", dirs.root.join(state))
            .env("BAUD_SSH", no_ssh)
            .arg("--json")
            .args(args)
            .output()
            .unwrap(),
    )
}

/// Every kind of verb against a paired server by its name, with no ssh.
#[test]
fn a_paired_server_is_a_host() {
    let dirs = Dirs::new();
    let _server = network_server(&dirs);
    let laptop = |args: &[&str]| elsewhere(&dirs, "laptop", args);
    let desk = |args: &[&str]| laptop(&[&["--host", "desk"], args].concat());

    assert_eq!(laptop(&["hosts", "list"]).json(), json!({"hosts": []}));
    let e = desk(&["session", "list"]).json_error(4);
    assert!(str_of(&e["message"]).contains("no-ssh"), "{e}");

    let pairing = Pairing::open(&dirs, &[]);
    let link = str_of(&pairing.offer["link"]).to_owned();
    let joined = join(&dirs, "laptop", &["-n", "desk", "-l", "Laptop"], &link).json();
    assert_eq!(pairing.end().0, 0);
    let host = json!({
        "name": "desk",
        "addresses": joined["addresses"],
        "fingerprints": [joined["fingerprint"]],
    });
    assert_eq!(laptop(&["hosts", "list"]).json(), json!({"hosts": [host]}));

    // One call, events, a program's status, and a pairing.
    let made = desk(&["session", "create", "--label", "work"]).json();
    // The server knows at once that it is gone.
    let start = std::time::Instant::now();
    eventually("the connection closed", || {
        ok(&dirs, &["devices", "list"])["devices"][0]["connections"] == 0
    });
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    assert_eq!(
        ok(&dirs, &["session", "list"])["sessions"][0]["id"],
        made["session"]
    );
    let block = str_of(&made["block"]);
    desk(&["send", block, "hello", "--enter"]).json();
    eventually("the text on the screen", || {
        str_of(&desk(&["capture", block]).json()["text"]).contains("hello\nhello")
    });
    let r = desk(&["run", "--wait", "--", "sh", "-c", "exit 7"]);
    assert_eq!(r.code, 7, "{}", r.stderr);
    let again = desk(&["pair", "join", "--scope", "full"]).json();
    assert_eq!(
        (&again["name"], &again["label"]),
        (&json!("desk"), &json!("Laptop"))
    );
    let e = desk(&["session", "close", "nothing"]).json_error(3);
    assert_eq!(e["name"], "not_found");

    // It replaces the host key, and is the one client that hears of it.
    let r = desk(&["server", "rotate-key"]).json();
    assert_eq!(r["notified"], 1);
    let keys = |hosts: Value| hosts["hosts"][0]["fingerprints"].clone();
    assert_eq!(
        keys(laptop(&["hosts", "list"]).json()),
        json!([r["previous_fingerprint"], r["fingerprint"]])
    );
    desk(&["session", "list"]).json();
    assert_eq!(
        keys(laptop(&["hosts", "list"]).json()),
        json!([r["fingerprint"]])
    );

    // Options and verbs that make no sense there.
    for args in [
        &["--host", "desk", "--server", "other", "session", "list"][..],
        &["--host", "desk", "--remote-command", "x", "session", "list"],
        &["--host", "desk", "hosts", "list"],
    ] {
        laptop(args).json_error(2);
    }
    // ssh all the same, if it is asked for.
    let e = laptop(&["--host", "ssh://desk", "session", "list"]).json_error(4);
    assert!(str_of(&e["message"]).contains("no-ssh"), "{e}");

    // Revoked there, then forgotten here.
    ok(&dirs, &["devices", "revoke", "Laptop"]);
    let e = desk(&["session", "list"]).json_error(4);
    assert!(str_of(&e["message"]).contains("doesn't trust this"), "{e}");
    assert_eq!(laptop(&["hosts", "remove", "desk"]).json()["name"], "desk");
    let e = laptop(&["hosts", "remove", "desk"]).json_error(3);
    assert_eq!(e["name"], "not_found");
}

#[test]
fn a_pairing_ends_with_its_command() {
    let dirs = Dirs::new();
    let _server = network_server(&dirs);
    let mut pairing = Pairing::open(&dirs, &[]);
    let link = str_of(&pairing.offer["link"]).to_owned();
    let e = fails(&dirs, 1, &["pair"]);
    assert!(str_of(&e["message"]).contains("another pairing"), "{e}");
    pairing.child.kill().unwrap();
    pairing.child.wait().unwrap();
    // Once the server has noticed, another may start.
    eventually("the pairing closed", || {
        join(&dirs, "phone", &[], &link).code == 4
    });
    let mut next = Pairing::open(&dirs, &[]);
    next.child.kill().unwrap();
    next.child.wait().unwrap();
    assert_eq!(ok(&dirs, &["devices", "list"]), json!({"devices": []}));
}

#[test]
fn pairing_usage() {
    let dirs = Dirs::new();
    let _server = network_server(&dirs);
    for args in [
        &["pair", "--scope", "root"][..],
        &["pair", "--address", "not an address"],
        &["pair", "join", "baud://pair?v=1"],
        &["pair", "join", "desk", "--name", "../desk"],
        &["pair", "join", "--scope", "full"],
        &["pair", "join", "not an address"],
        // stdin is empty.
        &["pair", "join"],
        &["pair", "join", "desk"],
    ] {
        fails(&dirs, 2, args);
    }
    // For people: the link, the words and the address, and no QR code
    // where nobody sees it.
    let mut child = spawn(&dirs, &["pair"]);
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut text = String::new();
    while !text.contains("Ctrl-C") {
        assert_ne!(stdout.read_line(&mut text).unwrap(), 0, "{text}");
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(text.contains("  baud://pair?v=1&a=127.0.0.1:"), "{text}");
    assert!(text.contains("baud pair join 127.0.0.1:"), "{text}");
    assert!(!text.contains('\x1b'), "{text}");
}

// ---- api ----

#[test]
fn api_list_and_describe() {
    let dirs = Dirs::new();
    let _server = Server::start(&dirs, "default");

    let list = ok(&dirs, &["api", "list"]);
    let names: Vec<&str> = list["methods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| str_of(&m["name"]))
        .collect();
    for m in ["api.list", "api.describe", "session.create", "session.list"] {
        assert!(names.contains(&m), "{m} missing from {names:?}");
    }

    let human = run(&dirs, &["api", "list"]);
    assert_eq!(human.code, 0, "{}", human.stderr);
    assert!(
        human.stdout.contains("session.create  "),
        "{}",
        human.stdout
    );

    // --json is the whole description, schemas and all, as the server has
    // it in baud-proto.
    let d = ok(&dirs, &["api", "describe", "session.create"]);
    let want = baud_proto::methods::find("session.create")
        .unwrap()
        .describe();
    assert_eq!(d, serde_json::to_value(want).unwrap());

    let human = run(&dirs, &["api", "describe", "session.create"]);
    assert_eq!(human.code, 0, "{}", human.stderr);
    assert!(human.stdout.contains("label?"), "{}", human.stdout);

    // The server says invalid_params for a method it doesn't know.
    let e = fails(&dirs, 2, &["api", "describe", "no.such_method"]);
    assert_eq!(e["name"], "invalid_params");
    assert_eq!(e["code"], -32602);
}

#[test]
fn api_call() {
    let dirs = Dirs::new();
    let _server = Server::start(&dirs, "default");

    // No params, params as an argument, and params from stdin.
    let list = ok(&dirs, &["api", "call", "session.list"]);
    assert_eq!(list["sessions"], json!([]));
    assert!(list["event_seq"].is_u64(), "{list}");
    let created = ok(
        &dirs,
        &["api", "call", "session.create", r#"{"label": "a"}"#],
    );
    let session = str_of(&created["session"]);
    assert!(session.starts_with("session:"), "{created}");

    let mut child = baud()
        .args(["--json", "--runtime-dir"])
        .arg(dirs.runtime())
        .args(["api", "call", "session.close", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"session": "a"}"#)
        .unwrap();
    let closed = Run::from(child.wait_with_output().unwrap()).json();
    assert_eq!(closed["sessions"], json!([session]));

    // Bad params, caught here or by the server, and unknown methods are
    // usage errors.
    let e = fails(&dirs, 2, &["api", "call", "session.list", "{"]);
    assert_eq!(e["name"], "usage");
    let e = fails(&dirs, 2, &["api", "call", "session.list", "[]"]);
    assert_eq!(e["name"], "usage");
    let e = fails(&dirs, 2, &["api", "call", "session.list", r#"{"x": 1}"#]);
    assert_eq!(e["name"], "invalid_params");
    let e = fails(&dirs, 2, &["api", "call", "no.such_method"]);
    assert_eq!(e["name"], "method_not_found");
    assert_eq!(e["code"], -32601);

    // A target that matches nothing.
    let e = fails(
        &dirs,
        3,
        &["api", "call", "session.close", r#"{"session": "nope"}"#],
    );
    assert_eq!(e["name"], "not_found");
}

// ---- session ----

#[test]
fn session_verbs() {
    let dirs = Dirs::new();
    let _server = Server::start(&dirs, "default");

    let human = run(&dirs, &["session", "list"]);
    assert_eq!((human.code, human.stdout.as_str()), (0, "No sessions.\n"));

    // create, with a label and a program.
    let c = ok(
        &dirs,
        &["session", "create", "--label", "work", "--", "cat"],
    );
    let (session, window, first) = (
        str_of(&c["session"]).to_owned(),
        str_of(&c["window"]).to_owned(),
        str_of(&c["block"]).to_owned(),
    );

    // new-window by label, new-split by ID suffix.
    let w = ok(&dirs, &["session", "new-window", "work", "-l", "logs"]);
    let window2 = str_of(&w["window"]).to_owned();
    let suffix = &first[first.len() - 12..];
    let s = ok(
        &dirs,
        &[
            "session",
            "new-split",
            suffix,
            "--direction",
            "right",
            "--",
            "cat",
        ],
    );
    let split = str_of(&s["block"]).to_owned();

    // resize-block: grow the new right half to the left.
    let r = ok(
        &dirs,
        &[
            "session",
            "resize-block",
            &split,
            "-d",
            "left",
            "--delta",
            "0.1",
        ],
    );
    let ratio = r["ratio"].as_f64().unwrap();
    assert!((ratio - 0.4).abs() < 1e-9, "{r}");

    // list, in both forms.
    let list = ok(&dirs, &["session", "list"]);
    let sessions = list["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{list}");
    let s0 = &sessions[0];
    assert_eq!(
        (s0["id"].as_str(), s0["label"].as_str()),
        (Some(&*session), Some("work"))
    );
    assert_eq!(s0["active_window"], json!(window2));
    let windows = s0["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0]["id"], json!(window));
    let blocks: Vec<&str> = windows[0]["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| str_of(&b["id"]))
        .collect();
    assert_eq!(blocks, [first.as_str(), split.as_str()]);

    let human = run(&dirs, &["session", "ls"]);
    assert_eq!(human.code, 0, "{}", human.stderr);
    assert!(
        human.stdout.starts_with(&format!("{session} (work)\n")),
        "{}",
        human.stdout
    );
    assert!(
        human
            .stdout
            .contains(&format!("{window2} (logs)  80x24  active"))
    );

    // close-block, then close the session.
    let closed = ok(&dirs, &["session", "close-block", &split]);
    assert_eq!(
        closed,
        json!({"blocks": [split], "windows": [], "sessions": []})
    );
    let human = run(&dirs, &["session", "close", "work"]);
    assert_eq!(human.code, 0, "{}", human.stderr);
    assert!(
        human.stdout.ends_with(&format!("closed {session}\n")),
        "{}",
        human.stdout
    );
    assert_eq!(ok(&dirs, &["session", "list"])["sessions"], json!([]));
}

#[test]
fn session_errors_and_exit_codes() {
    let dirs = Dirs::new();
    let _server = Server::start(&dirs, "default");

    // 3: no such target, or more than one.
    let e = fails(&dirs, 3, &["session", "close", "nope"]);
    assert_eq!(
        (e["name"].as_str(), e["code"].as_i64()),
        (Some("not_found"), Some(-32003))
    );
    for _ in 0..2 {
        ok(&dirs, &["session", "create", "--label", "twin"]);
    }
    let e = fails(&dirs, 3, &["session", "close", "twin"]);
    assert_eq!(e["name"], "ambiguous");

    // Without --json, the error is one line of text on stderr.
    let human = run(&dirs, &["session", "close-block", "nope"]);
    assert_eq!(human.code, 3);
    assert!(human.stdout.is_empty());
    assert!(human.stderr.starts_with("baud: ") && human.stderr.ends_with("(not_found)\n"));

    // 2: a label the server refuses.
    let e = fails(&dirs, 2, &["session", "create", "--label", "123"]);
    assert_eq!(e["name"], "invalid_params");

    // 1: the server can't do it. Halving the 80-column block keeps the
    // new half focused and named by position; it ends with no_space.
    let c = ok(&dirs, &["session", "create", "--label", "narrow"]);
    let mut block = str_of(&c["block"]).to_owned();
    let error = loop {
        let r = run(
            &dirs,
            &["--json", "session", "new-split", &block, "-d", "right"],
        );
        if r.code != 0 {
            break r.json_error(1);
        }
        block = str_of(&r.json()["block"]).to_owned();
    };
    assert_eq!(error["name"], "no_space");

    // 1: a program that can't start.
    let e = fails(
        &dirs,
        1,
        &["session", "create", "--", "/nonexistent/baud-test-program"],
    );
    assert_eq!(e["name"], "internal_error");
}

// ---- Finding the server ----

#[test]
fn unreachable_server() {
    let dirs = Dirs::new();

    // Nothing listening.
    let e = fails(&dirs, 4, &["session", "list"]);
    assert_eq!(e["name"], "unreachable");
    assert!(e.get("code").is_none(), "{e}");
    let human = run(&dirs, &["api", "list"]);
    assert_eq!(human.code, 4);
    assert!(
        human.stderr.contains("no server is listening"),
        "{}",
        human.stderr
    );

    // No runtime directory to look in.
    if !has_run_user() {
        let r = Run::from(baud().args(["--json", "api", "list"]).output().unwrap());
        let e = r.json_error(4);
        assert!(str_of(&e["message"]).contains("XDG_RUNTIME_DIR"), "{e}");
    }

    // A server under another name isn't the default one.
    let _other = Server::start(&dirs, "other");
    fails(&dirs, 4, &["api", "list"]);
    ok(&dirs, &["--server", "other", "api", "list"]);
}

/// A fake server on the default socket that answers `server.hello` with
/// `error`, then hangs up.
fn refuse_hello(dirs: &Dirs, error: Value) -> JoinHandle<()> {
    let mut b = std::fs::DirBuilder::new();
    b.mode(0o700);
    b.create(dirs.runtime().join("baud")).unwrap();
    let listener = UnixListener::bind(dirs.runtime().join("baud/default.sock")).unwrap();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let hello: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(hello["method"], "server.hello");
        let reply = json!({"jsonrpc": "2.0", "id": hello["id"], "error": error});
        (&stream)
            .write_all(format!("{reply}\n").as_bytes())
            .unwrap();
    })
}

#[test]
fn handshake_errors() {
    // No version in common: the server is there but can't be used, 1.
    let dirs = Dirs::new();
    let server = refuse_hello(
        &dirs,
        json!({"code": -32001, "message": "Unsupported protocol version",
               "data": {"supported": {"min": 7, "max": 9}}}),
    );
    let e = fails(&dirs, 1, &["api", "list"]);
    assert_eq!(e["name"], "unsupported_version");
    assert_eq!(e["data"], json!({"supported": {"min": 7, "max": 9}}));
    server.join().unwrap();

    // Any other failed handshake (a server shutting down, say): 4.
    let dirs = Dirs::new();
    let server = refuse_hello(&dirs, json!({"code": -32603, "message": "shutting down"}));
    let e = fails(&dirs, 4, &["api", "list"]);
    assert_eq!(e["name"], "unreachable");
    assert!(str_of(&e["message"]).contains("handshake failed"), "{e}");
    server.join().unwrap();
}

#[test]
fn runtime_dir_from_the_environment() {
    let dirs = Dirs::new();
    let _server = Server::start(&dirs, "default");
    let r = Run::from(
        baud()
            .env("XDG_RUNTIME_DIR", dirs.runtime())
            .args(["--json", "session", "list"])
            .output()
            .unwrap(),
    );
    assert_eq!(r.json()["sessions"], json!([]));
}

/// Whether this machine has a usable `/run/user/<uid>`, which the CLI
/// prefers to the state directory when `$XDG_RUNTIME_DIR` is unset.
fn has_run_user() -> bool {
    let uid = euid();
    baud_proto::local::is_private_dir(&PathBuf::from(format!("/run/user/{uid}")), uid)
}

fn euid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    // The owner of a directory this process just made is its euid.
    let dirs = Dirs::new();
    std::fs::metadata(dirs.runtime()).unwrap().uid()
}

#[test]
fn runtime_dir_falls_back_to_the_state_dir() {
    // A container: no $XDG_RUNTIME_DIR and no /run/user. The server and the
    // CLI both land on <state home>/baud/hosts/<machine key>/run.
    if has_run_user() || cfg!(target_os = "macos") {
        // macOS's state base is under $HOME, not $XDG_STATE_HOME, and its
        // fallback is covered by baud_proto::local's tests.
        eprintln!("skipped: /run/user/<uid> exists, or this is macOS");
        return;
    }
    let dirs = Dirs::new();
    let state_home = dirs.root.join("state-home");
    let runtime = baud_proto::local::state_runtime_dir(
        &state_home.join("baud"),
        baud_proto::local::machine_key,
    )
    .unwrap();
    // What baud-server does before binding.
    baud_server::persist::paths::create_runtime_dir(&baud_proto::local::RuntimeDir {
        path: runtime.clone(),
        source: baud_proto::local::RuntimeDirSource::StateDir,
    })
    .unwrap();
    let mut config = DaemonConfig::named("default", &runtime, &dirs.state()).unwrap();
    config.command = PtyCommand::new("cat");
    let daemon = Daemon::start(config).unwrap();
    let _server = Server {
        shutdown: daemon.shutdown_handle(),
        events: daemon.events(),
        thread: Some(thread::spawn(move || daemon.run())),
    };
    let r = Run::from(
        baud()
            .env("XDG_STATE_HOME", &state_home)
            .args(["--json", "session", "list"])
            .output()
            .unwrap(),
    );
    assert_eq!(r.json()["sessions"], json!([]));
}

#[test]
fn usage_errors() {
    let dirs = Dirs::new();

    // Caught by the argument parser: 2, as JSON when --json is anywhere
    // before `--`.
    let e = fails(&dirs, 2, &["session", "bogus"]);
    assert_eq!(e["name"], "usage");
    let r = run(&dirs, &["session", "bogus", "--json"]);
    assert_eq!(r.json_error(2)["name"], "usage");
    let r = run(&dirs, &["session", "new-split", "1"]);
    assert_eq!(r.code, 2);
    assert!(r.stderr.contains("--direction"), "{}", r.stderr);
    let r = run(&dirs, &[]);
    assert_eq!(r.code, 2);
    for args in [&["--json"][..], &["--json", "session"]] {
        let e = run(&dirs, args).json_error(2);
        assert!(
            str_of(&e["message"]).contains("subcommand"),
            "{args:?}: {e}"
        );
    }
    // Not a finite number, caught before connecting (which would be 4).
    for delta in ["NaN", "inf", "x"] {
        let args = [
            "session",
            "resize-block",
            "1",
            "-d",
            "left",
            "--delta",
            delta,
        ];
        assert_eq!(fails(&dirs, 2, &args)["name"], "usage", "{delta}");
    }

    // Caught before connecting (no server runs here, which would be 4).
    let e = fails(&dirs, 2, &["--server", "../x", "api", "list"]);
    assert!(str_of(&e["message"]).contains("server name"), "{e}");
    let r = Run::from(
        baud()
            .args(["--json", "--runtime-dir", "relative", "api", "list"])
            .output()
            .unwrap(),
    );
    assert_eq!(r.json_error(2)["name"], "usage");

    // Help and version succeed.
    for args in [&["--help"][..], &["session", "--help"], &["--version"]] {
        let r = Run::from(baud().args(args).output().unwrap());
        assert_eq!(r.code, 0, "{args:?}: {}", r.stderr);
        assert!(!r.stdout.is_empty());
    }
    let r = Run::from(baud().arg("--help").output().unwrap());
    assert!(r.stdout.contains("Exit status:"), "{}", r.stdout);
}

// ---- run, wait, capture, send, events ----

/// Runs `baud --runtime-dir <dirs' runtime dir> args...` in the background,
/// its output piped.
fn spawn(dirs: &Dirs, args: &[&str]) -> std::process::Child {
    baud()
        .arg("--runtime-dir")
        .arg(dirs.runtime())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Polls `done` until it says yes, for up to 10 seconds.
fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Waits for a background run to end, killing it after 10 seconds.
fn finish(mut child: std::process::Child) -> Run {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            panic!("baud didn't finish: {:?}", child.wait_with_output());
        }
        thread::sleep(std::time::Duration::from_millis(20));
    }
    Run::from(child.wait_with_output().unwrap())
}

#[test]
fn run_capture_send_and_wait() {
    let dirs = Dirs::new();
    let server = Server::start(&dirs, "default");

    // run --wait exits with the program's status, and --json adds it to
    // what was made.
    let r = run(
        &dirs,
        &["--json", "run", "--wait", "--", "sh", "-c", "exit 5"],
    );
    assert_eq!(r.code, 5, "{}", r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert!(str_of(&v["session"]).starts_with("session:"), "{v}");
    assert!(str_of(&v["block"]).starts_with("block:"), "{v}");
    assert_eq!(v["exit"], json!({"code": 5}));
    // A program a signal ends: 128 + the signal, as a shell says.
    let r = run(
        &dirs,
        &["--json", "run", "-w", "--", "sh", "-c", "kill -TERM $$"],
    );
    assert_eq!(r.code, 128 + 15, "{}", r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(v["exit"], json!({"signal": 15}));
    // Without --json, the IDs come first, then nothing more.
    let r = run(&dirs, &["run", "--wait", "--", "true"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(r.stdout.lines().count(), 3, "{}", r.stdout);

    // A program that prints, then waits for a line.
    let made = ok(
        &dirs,
        &[
            "run",
            "--label",
            "job",
            "--",
            "sh",
            "-c",
            "echo hello; read line; echo got $line; exit 3",
        ],
    );
    let block = str_of(&made["block"]).to_owned();
    eventually("hello on screen", || {
        run(&dirs, &["capture", &block]).stdout == "hello\n"
    });
    let c = ok(&dirs, &["capture", &block, "--scrollback", "all"]);
    assert_eq!(c["block"], json!(block));
    assert_eq!(c["text"], "hello\n");
    assert_eq!(
        (c["cols"].clone(), c["rows"].clone()),
        (json!(80), json!(24))
    );

    // wait follows it in the background; send types the line it reads.
    let waiting = server.spawn_subscribed(&dirs, &["--json", "wait", &block]);
    let r = run(&dirs, &["send", &block, "go", "--enter"]);
    assert_eq!((r.code, r.stdout.as_str()), (0, ""), "{}", r.stderr);
    let w = finish(waiting);
    assert_eq!(w.code, 3, "{}", w.stderr);
    assert_eq!(
        serde_json::from_str::<Value>(&w.stdout).unwrap(),
        json!({"block": block, "code": 3})
    );

    // A split, with the old names for the sides.
    let host = ok(&dirs, &["run", "-l", "host", "--", "cat"]);
    let host = str_of(&host["block"]).to_owned();
    let split = ok(
        &dirs,
        &[
            "run", "--block", &host, "--split", "below", "-l", "logs", "--", "cat",
        ],
    );
    let split = str_of(&split["block"]).to_owned();
    assert_eq!(split.split(':').next(), Some("block"));
    // send with --json, from stdin.
    let mut child = baud()
        .args(["--json", "--runtime-dir"])
        .arg(dirs.runtime())
        .args(["send", "logs", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"from stdin\n")
        .unwrap();
    let sent = Run::from(child.wait_with_output().unwrap()).json();
    assert_eq!(sent, json!({"block": split}));
    eventually("the typed line echoed", || {
        run(&dirs, &["capture", "logs"]).stdout == "from stdin\nfrom stdin\n"
    });
    // A window in a session.
    let w = ok(&dirs, &["run", "--session", "host", "--", "cat"]);
    assert!(str_of(&w["window"]).starts_with("window:"), "{w}");

    // Errors.
    let e = fails(&dirs, 3, &["wait", "nope"]);
    assert_eq!(e["name"], "not_found");
    let e = fails(&dirs, 3, &["capture", "nope"]);
    assert_eq!(e["name"], "not_found");
    let e = fails(&dirs, 3, &["send", "nope", "x"]);
    assert_eq!(e["name"], "not_found");
    for args in [
        &["run", "--split", "below", "--", "cat"][..],
        &["run", "--block", "1", "--", "cat"],
        &["run", "--block", "1", "--split", "left", "--session", "1"],
        &["capture", "1", "--scrollback", "lots"],
    ] {
        assert_eq!(fails(&dirs, 2, args)["name"], "usage", "{args:?}");
    }
    // A block that a call closes before its program exits.
    let doomed = ok(&dirs, &["run", "--", "cat"]);
    let doomed = str_of(&doomed["block"]).to_owned();
    let waiting = server.spawn_subscribed(&dirs, &["--json", "wait", &doomed]);
    ok(&dirs, &["session", "close-block", &doomed]);
    let e = finish(waiting).json_error(1);
    assert!(str_of(&e["message"]).contains("closed"), "{e}");
}

#[test]
fn events_stream_one_line_each() {
    let dirs = Dirs::new();
    let server = Server::start(&dirs, "default");

    // Two block_created events as JSON lines, then it stops. Sessions are
    // made until it has seen two, since it may not have subscribed yet.
    let events = spawn(
        &dirs,
        &["--json", "events", "--kind", "block_created", "-n", "2"],
    );
    let mut child = Some(events);
    let mut made = Vec::new();
    let mut out = None;
    eventually("two events", || {
        let c = child.as_mut().unwrap();
        if c.try_wait().unwrap().is_some() {
            out = Some(Run::from(child.take().unwrap().wait_with_output().unwrap()));
            return true;
        }
        made.push(ok(&dirs, &["session", "create"]));
        thread::sleep(std::time::Duration::from_millis(50));
        false
    });
    let out = out.unwrap();
    assert_eq!(out.code, 0, "{}", out.stderr);
    let lines: Vec<Value> = out
        .stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{}", out.stdout);
    let blocks: Vec<&Value> = made.iter().map(|m| &m["block"]).collect();
    for l in &lines {
        assert!(l["seq"].as_u64().unwrap() > 0, "{l}");
        assert_eq!(l["event"]["kind"], "block_created", "{l}");
        assert!(blocks.contains(&&l["event"]["block"]), "{l}");
        assert_eq!(l.as_object().unwrap().len(), 2, "{l}");
    }
    assert!(lines[0]["seq"].as_u64() < lines[1]["seq"].as_u64());

    // For people, one session's events, until its block closes.
    let s = ok(&dirs, &["session", "create", "-l", "watched", "--", "cat"]);
    let events = server.spawn_subscribed(
        &dirs,
        &[
            "events",
            "--session",
            "watched",
            "-k",
            "block_closed",
            "-n",
            "1",
        ],
    );
    ok(&dirs, &["session", "close", "watched"]);
    let out = finish(events);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let line = out.stdout.trim_end();
    let (seq, rest) = line.split_once(' ').unwrap();
    assert!(seq.parse::<u64>().is_ok(), "{line}");
    assert_eq!(
        rest,
        format!(
            "block_closed session={} window={} block={}",
            str_of(&s["session"]),
            str_of(&s["window"]),
            str_of(&s["block"])
        )
    );

    // Bad kinds and targets.
    let e = fails(&dirs, 2, &["events", "--kind", "nope"]);
    assert_eq!(e["name"], "usage");
    let e = fails(&dirs, 3, &["events", "--block", "nope"]);
    assert_eq!(e["name"], "not_found");
    let e = fails(&dirs, 2, &["events", "-s", "1", "-b", "1"]);
    assert_eq!(e["name"], "usage");
}
