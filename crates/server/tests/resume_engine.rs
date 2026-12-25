//! The resume engine through the whole server: a program that registers a
//! resume command comes back after the server restarts if a trust rule
//! lets it, with its arguments as they were (less dropped flags), in its
//! folder; it is tried once; and anything the gates refuse gets a fresh
//! program instead. The gates themselves are unit-tested in
//! `baud_server::resume::gates`.
//!
//! Records exist only where the server accepts OSC 7577 reports (Linux,
//! not as root). Elsewhere these tests check that restored blocks get a
//! fresh program and nothing is resumed.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use baud_osc::resume::Owner;
use baud_proto::PROTOCOL_VERSION;
use baud_proto::methods::session::{SessionCreateResult, SessionListResult};
use baud_server::daemon::{Daemon, DaemonConfig, ShutdownHandle, StartError};
use baud_server::events::{Delivery, Event, Filter, Subscription};
use baud_server::listener::{BindError, ListenerConfig, connect};
use baud_server::model::BlockId;
use baud_server::pty::PtyCommand;
use baud_server::resume::journal::{Entry, JOURNAL_FILE, Journal};
use baud_server::resume::{ResumeConfig, is_root, server_uid};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

fn accepts_reports() -> bool {
    cfg!(any(target_os = "linux", target_os = "android")) && !is_root()
}

/// A scratch tree, removed on drop: `run`, `state`, `work` (where the
/// program runs), `bin` (with the `probe` program) and `resume.toml`.
struct Dirs(PathBuf);

impl Dirs {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-engine-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut b = fs::DirBuilder::new();
        b.mode(0o700);
        b.create(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        for d in ["run", "work", "bin"] {
            b.create(root.join(d)).unwrap();
        }
        // Writes its folder and arguments, one per line, to `ran` there,
        // says so in the title, then waits.
        let probe = root.join("bin").join("probe");
        fs::write(
            &probe,
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$@\" > ran\nprintf '\\033]2;resumed\\007'\nexec cat\n",
        )
        .unwrap();
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();
        Self(root)
    }

    fn work(&self) -> PathBuf {
        self.0.join("work")
    }

    fn probe(&self) -> PathBuf {
        self.0.join("bin").join("probe")
    }

    fn rules(&self) -> PathBuf {
        self.0.join("resume.toml")
    }

    fn write_rules(&self, mode: u32, text: &str) {
        let _ = fs::remove_file(self.rules());
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(self.rules())
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        fs::set_permissions(self.rules(), fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Trusts `probe` in `work`, allowing `--keep` and dropping
    /// `--drop-me`.
    fn trust_probe(&self) {
        self.write_rules(
            0o600,
            &format!(
                "builtin = false\n[program.probe]\ndirs = [{:?}]\nallow = [\"--keep\"]\ndrop = [\"--drop-me\"]\n",
                self.work().display().to_string()
            ),
        );
    }

    fn config(&self) -> DaemonConfig {
        let mut config =
            DaemonConfig::named("default", self.0.join("run"), &self.0.join("state")).unwrap();
        config.command = PtyCommand::new("cat");
        config.resume = Some(ResumeConfig {
            rules: Some(self.rules()),
            shell: Some("/bin/sh".into()),
        });
        config
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    events: Subscription,
    shutdown: ShutdownHandle,
    thread: thread::JoinHandle<Result<(), StartError>>,
    next_id: i64,
}

impl Server {
    fn start(dirs: &Dirs) -> Self {
        let socket = ListenerConfig::new(dirs.0.join("run")).socket_path();
        // Other tests spawn programs, and a child holds a copy of every
        // open file until it execs, so a stopped server's lock may stay
        // held for a moment.
        let deadline = Instant::now() + TIMEOUT;
        let daemon = loop {
            match Daemon::start(dirs.config()) {
                Err(StartError::Bind(BindError::AlreadyRunning { .. }))
                    if Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                r => break r.unwrap(),
            }
        };
        let shutdown = daemon.shutdown_handle();
        // Before `run`, which restarts restored blocks.
        let events = daemon.events().subscribe(Filter::all());
        let thread = thread::spawn(move || daemon.run());
        let stream = connect(&socket).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        let mut s = Self {
            stream,
            reader,
            events,
            shutdown,
            thread,
            next_id: 1,
        };
        s.call(
            "server.hello",
            json!({"protocol": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION},
                   "client": {"name": "baud-test", "version": "0"}}),
        );
        s
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.stream
            .write_all(format!("{req}\n").as_bytes())
            .unwrap();
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        let r: Value = serde_json::from_str(&line).unwrap();
        assert!(r.get("error").is_none(), "{method} failed: {r}");
        r["result"].clone()
    }

    fn running(&mut self) -> Vec<(String, bool)> {
        let list: SessionListResult =
            serde_json::from_value(self.call("session.list", json!({}))).unwrap();
        list.sessions
            .iter()
            .flat_map(|s| &s.windows)
            .flat_map(|w| &w.blocks)
            .map(|b| (b.id.clone(), b.running))
            .collect()
    }

    /// The first event `pick` takes.
    fn wait<T>(&mut self, what: &str, mut pick: impl FnMut(Event) -> Option<T>) -> T {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(Delivery::Event(e)) => {
                    if let Some(t) = pick(e.event) {
                        return t;
                    }
                }
                Ok(Delivery::Lagged { .. }) => panic!("lagged"),
                Err(e) => panic!("waiting for {what}: {e}"),
            }
        }
    }

    /// The restart events of `block`: whether it was resumed, and why not.
    fn restarted(&mut self, block: &str) -> (bool, Option<&'static str>) {
        self.wait("a restart", |e| match e {
            Event::BlockRestarted {
                block: b,
                resumed,
                reason,
                ..
            } if b.to_string() == block => Some((resumed, reason)),
            _ => None,
        })
    }

    fn stop(self) {
        self.shutdown.shutdown();
        self.thread.join().unwrap().unwrap();
    }
}

fn b64(bytes: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Signs and prints a report for the shell running it (`$$`), with the
/// pairs in `$1`; see `tests/resume.rs`.
const REPORT: &str = r#"R='b="pid=$$:time=$(date +%s):$1"; m=$(printf "%s:%s" "$b" "$OSC7577_TOKEN" | sha256sum | cut -d" " -f1); printf "\033]7577;%s:mac=%s\033\\\\" "$b" "$m"';"#;

/// Starts a session whose shell registers `argv` in `cwd` as its resume
/// command, then waits as `cat`. Returns the block, and the record's owner
/// once the server took it (`None` where it accepts no reports).
fn register(server: &mut Server, argv: &[&str], cwd: &Path) -> (String, Option<Owner>) {
    let argv: Vec<String> = argv.iter().map(|a| b64(a.as_bytes())).collect();
    let pairs = format!(
        "argv={}:cwd={}",
        argv.join(","),
        b64(cwd.as_os_str().as_encoded_bytes())
    );
    let script = format!(
        r#"{REPORT} set -- '{pairs}'; eval "$R"; printf '\033]2;registered\007'; exec cat"#
    );
    let s: SessionCreateResult = serde_json::from_value(
        server.call("session.create", json!({"command": ["sh", "-c", script]})),
    )
    .unwrap();
    let block = s.block;
    let owner = if accepts_reports() {
        Some(server.wait("the record", |e| match e {
            Event::ResumeChanged {
                block: b, changes, ..
            } if b.to_string() == block && changes.iter().any(|c| c.set) => Some(changes[0].owner),
            _ => None,
        }))
    } else {
        server.wait("the report", |e| match e {
            Event::TitleChanged { title, .. } if title == "registered" => Some(()),
            _ => None,
        });
        None
    };
    (block, owner)
}

fn ran(dirs: &Dirs) -> Option<Vec<String>> {
    fs::read_to_string(dirs.work().join("ran"))
        .ok()
        .map(|s| s.lines().map(str::to_owned).collect())
}

#[test]
fn a_trusted_program_comes_back_once() {
    let dirs = Dirs::new();
    dirs.trust_probe();
    let probe = dirs.probe().display().to_string();
    let mut server = Server::start(&dirs);
    let (block, owner) = register(
        &mut server,
        &[
            &probe,
            "--keep",
            "--drop-me",
            "$(touch pwned)",
            "two words",
            "",
        ],
        &dirs.work(),
    );
    server.stop();
    // As root there is no journal at all.
    let journal = dirs.config().state_dir.join(JOURNAL_FILE);
    let mode = fs::metadata(&journal).map(|m| m.permissions().mode() & 0o777);
    assert_eq!(mode.ok(), (!is_root()).then_some(0o600));

    let mut server = Server::start(&dirs);
    let restarted = server.restarted(&block);
    if owner.is_none() {
        assert_eq!(restarted, (false, None));
        assert_eq!(server.running(), [(block, true)]);
        assert_eq!(ran(&dirs), None);
        server.stop();
        return;
    }
    assert_eq!(restarted, (true, None));
    server.wait("the resumed program", |e| match e {
        Event::TitleChanged { title, .. } if title == "resumed" => Some(()),
        _ => None,
    });
    assert_eq!(server.running(), [(block.clone(), true)]);
    // In its folder, its arguments as they were (as one each, never
    // through a shell), without the dropped flag.
    assert_eq!(
        ran(&dirs).unwrap(),
        [
            dirs.work().display().to_string().as_str(),
            "--keep",
            "$(touch pwned)",
            "two words",
            ""
        ]
    );
    assert!(!dirs.work().join("pwned").exists());
    server.stop();

    // Tried once: the resumed program registered nothing, so the next
    // restart has no record for the block.
    fs::remove_file(dirs.work().join("ran")).unwrap();
    let mut server = Server::start(&dirs);
    assert_eq!(server.restarted(&block), (false, None));
    assert_eq!(server.running(), [(block, true)]);
    server.stop();
    assert_eq!(ran(&dirs), None);
}

/// A record marked as tried (the server crashed while resuming it) is not
/// tried again.
#[test]
fn a_record_marked_as_tried_is_not_tried_again() {
    let dirs = Dirs::new();
    dirs.trust_probe();
    let probe = dirs.probe().display().to_string();
    let mut server = Server::start(&dirs);
    let (block, owner) = register(&mut server, &[&probe], &dirs.work());
    server.stop();
    let Some(owner) = owner else { return };
    let (mut journal, loaded) = Journal::open(&dirs.config().state_dir, server_uid()).unwrap();
    assert_eq!(loaded.records.len(), 1);
    let id: BlockId = block.parse().unwrap();
    journal.append(&[Entry::attempted(id, owner)]).unwrap();
    drop(journal);

    let mut server = Server::start(&dirs);
    assert_eq!(server.restarted(&block), (false, Some("already_tried")));
    assert_eq!(server.running(), [(block, true)]);
    server.stop();
    assert_eq!(ran(&dirs), None);
}

#[test]
fn refused_records_get_a_fresh_program() {
    for (rules, mode, reason) in [
        ("builtin = false\n", 0o600, "no_rule"),
        ("not = \"a rule\"\n", 0o600, "config_failed"),
        ("builtin = false\n", 0o644, "config_failed"),
    ] {
        let dirs = Dirs::new();
        dirs.write_rules(mode, rules);
        let probe = dirs.probe().display().to_string();
        let mut server = Server::start(&dirs);
        let (block, owner) = register(&mut server, &[&probe], &dirs.work());
        server.stop();
        let mut server = Server::start(&dirs);
        let expected = owner.map(|_| reason);
        assert_eq!(server.restarted(&block), (false, expected), "{rules}");
        assert_eq!(server.running(), [(block, true)]);
        server.stop();
        assert_eq!(ran(&dirs), None, "{rules}");
    }
}

/// A block a person closes takes its records with it.
#[test]
fn closed_blocks_leave_no_record() {
    let dirs = Dirs::new();
    dirs.trust_probe();
    let probe = dirs.probe().display().to_string();
    let mut server = Server::start(&dirs);
    let (closed, _) = register(&mut server, &[&probe], &dirs.work());
    let (kept, owner) = register(&mut server, &[&probe, "--keep"], &dirs.work());
    server.call("session.close_block", json!({"block": closed}));
    server.stop();
    let (_, loaded) = Journal::open(&dirs.config().state_dir, server_uid()).unwrap();
    let blocks: Vec<String> = loaded.records.keys().map(ToString::to_string).collect();
    if owner.is_some() {
        assert_eq!(blocks, [kept]);
    } else {
        assert!(blocks.is_empty());
    }
}
