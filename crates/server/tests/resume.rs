//! OSC 7577 through the whole server: each pane's first process gets its
//! own token (none when the server runs as root), reports signed with it
//! become `ResumeChanged` events naming their owners, and what isn't an
//! authenticated report from a process on the pane (a forged MAC, a report
//! cut short) changes nothing. The parser and table cases themselves are in
//! `baud-osc`'s conformance vectors.
//!
//! Reports are only accepted where the server can look their owner up
//! (Linux, through procfs) and when it doesn't run as root; elsewhere these
//! tests check that nothing is accepted.
#![cfg(unix)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use baud_proto::PROTOCOL_VERSION;
use baud_proto::methods::session::SessionCreateResult;
use baud_server::daemon::{Daemon, DaemonConfig, ShutdownHandle, StartError};
use baud_server::events::{Delivery, Event, Filter, ResumeRecordChange, Subscription};
use baud_server::listener::{ListenerConfig, connect};
use baud_server::pty::PtyCommand;
use baud_server::resume::is_root;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Whether this server accepts reports at all.
fn accepts_reports() -> bool {
    cfg!(any(target_os = "linux", target_os = "android")) && !is_root()
}

/// A scratch runtime and state directory, removed on drop.
struct Dirs(PathBuf);

impl Dirs {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-resume-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b.create(&root).unwrap();
        b.create(root.join("run")).unwrap();
        Self(std::fs::canonicalize(root).unwrap())
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    _dirs: Dirs,
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    events: Subscription,
    shutdown: ShutdownHandle,
    thread: thread::JoinHandle<Result<(), StartError>>,
    next_id: i64,
}

impl Server {
    fn start() -> Self {
        let dirs = Dirs::new();
        let mut config =
            DaemonConfig::named("default", dirs.0.join("run"), &dirs.0.join("state")).unwrap();
        config.command = PtyCommand::new("cat");
        let socket = ListenerConfig::new(dirs.0.join("run")).socket_path();
        let daemon = Daemon::start(config).unwrap();
        let shutdown = daemon.shutdown_handle();
        let events = daemon.events().subscribe(Filter::all());
        let thread = thread::spawn(move || daemon.run());
        let stream = connect(&socket).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        let mut s = Self {
            _dirs: dirs,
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

    /// Runs `script` with `sh -c` in a new session; returns its block.
    fn run(&mut self, script: &str) -> String {
        let s: SessionCreateResult = serde_json::from_value(
            self.call("session.create", json!({"command": ["sh", "-c", script]})),
        )
        .unwrap();
        s.block
    }

    fn stop(self) {
        self.shutdown.shutdown();
        self.thread.join().unwrap().unwrap();
    }
}

/// Signs and prints a report for the process running it (`$$`), with the
/// pairs in `$1` and the current time. Run it with `eval` to report for the
/// shell itself, or with `sh -c "$R" r PAIRS` from a child.
const REPORT: &str = r#"R='b="pid=$$:time=$(date +%s):$1"; m=$(printf "%s:%s" "$b" "$OSC7577_TOKEN" | sha256sum | cut -d" " -f1); printf "\033]7577;%s:mac=%s\033\\\\" "$b" "$m"';"#;

#[test]
fn resume_reports_become_events() {
    let mut server = Server::start();
    let script = [
        REPORT,
        r"printf '\033]2;pid=%s\007' $$;",
        // nvim, for the pane's first process.
        r#"set -- argv=bnZpbQ==; eval "$R";"#,
        // A forged MAC, then a correctly signed report cut short by
        // another escape sequence: neither changes anything.
        r"printf '\033]7577;pid=%s:time=%s:argv=bnZpbQ==:mac=%064d\007' $$ $(date +%s) 0;",
        r#"b="pid=$$:time=$(date +%s):clear=1"; m=$(printf "%s:%s" "$b" "$OSC7577_TOKEN" | sha256sum | cut -d" " -f1);"#,
        r#"printf '\033]7577;%s:mac=%s\033[m' "$b" "$m";"#,
        // The shell clears its own record.
        r#"set -- clear=1; eval "$R";"#,
        // Last, lazygit from a child process on the same PTY. It prints the
        // end marker and stays alive until the server stops, so its report
        // is checked while it lives: a dead owner can't hold a record.
        r#"sh -c "$R; printf '\033]2;end\007'; read line" r argv=bGF6eWdpdA==;"#,
    ]
    .concat();
    let block = server.run(&script);

    let mut pid = None;
    let mut seen: Vec<Vec<ResumeRecordChange>> = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match server.events.recv_timeout(left) {
            Ok(Delivery::Event(e)) => match e.event {
                Event::ResumeChanged {
                    block: b, changes, ..
                } => {
                    assert_eq!(b.to_string(), block);
                    seen.push(changes);
                }
                Event::TitleChanged { title, .. } if title == "end" => break,
                Event::TitleChanged { title, .. } => {
                    if let Some(p) = title.strip_prefix("pid=") {
                        pid = Some(p.parse::<i32>().unwrap());
                    }
                }
                _ => {}
            },
            Ok(Delivery::Lagged { .. }) => panic!("lagged"),
            Err(e) => panic!("no end marker: {e}; resume events so far: {seen:?}"),
        }
    }
    let pid = pid.expect("the script printed its pid");

    if accepts_reports() {
        let summary: Vec<Vec<(bool, bool)>> = seen
            .iter()
            .map(|cs| cs.iter().map(|c| (c.owner.pid == pid, c.set)).collect())
            .collect();
        assert_eq!(
            summary,
            [vec![(true, true)], vec![(true, false)], vec![(false, true)]],
            "{seen:?}"
        );
        assert_eq!(seen[0][0].owner, seen[1][0].owner);
    } else {
        assert!(seen.is_empty(), "{seen:?}");
    }
    server.stop();
}

#[test]
fn each_pane_gets_its_own_token() {
    let mut server = Server::start();
    // Each pane shows a checksum and the length of its token (cksum
    // prints both), never the token itself.
    let script = r#"printf '\033]2;tok:%s\007' "$(printf %s "$OSC7577_TOKEN" | cksum)"; read line"#;
    let a = server.run(script);
    let b = server.run(script);

    let mut titles = HashMap::new();
    let deadline = Instant::now() + TIMEOUT;
    while titles.len() < 2 {
        let left = deadline.saturating_duration_since(Instant::now());
        match server.events.recv_timeout(left) {
            Ok(Delivery::Event(e)) => {
                if let Event::TitleChanged { block, title, .. } = e.event
                    && let Some(t) = title.strip_prefix("tok:")
                {
                    titles.insert(block.to_string(), t.to_owned());
                }
            }
            Ok(Delivery::Lagged { .. }) => panic!("lagged"),
            Err(e) => panic!("titles so far: {titles:?}: {e}"),
        }
    }
    let len = |s: &str| s.split_whitespace().nth(1).unwrap().to_owned();
    if is_root() {
        // R27: no token in any pane of a root server.
        assert_eq!(len(&titles[&a]), "0");
        assert_eq!(len(&titles[&b]), "0");
    } else {
        // R32: 43 characters each, never shared.
        assert_eq!(len(&titles[&a]), "43");
        assert_eq!(len(&titles[&b]), "43");
        assert_ne!(titles[&a], titles[&b]);
    }
    server.stop();
}
