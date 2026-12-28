//! OSC 9;4, OSC 7 and OSC 52 through the whole server: progress reports
//! drive the root status record until the first OSC 7501 report, working
//! directory reports become `CwdChanged` events only when the server opts
//! in, and clipboard writes reach the client the person typed into last,
//! as a `client.set_clipboard` notification. The parsers' own cases are in
//! `baud-osc`.
#![cfg(unix)]

use std::io::{BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baud_proto::frame::{self, Frame, PaneHandle};
use baud_proto::methods::block::SubscribeResult;
use baud_proto::methods::client::{Selection, SetClipboard, SetClipboardParams};
use baud_proto::methods::session::SessionCreateResult;
use baud_proto::{Message, PROTOCOL_VERSION};
use baud_server::daemon::{Daemon, DaemonConfig, ShutdownHandle};
use baud_server::events::{Delivery, Event, Filter, StatusState, Subscription};
use baud_server::listener::{ListenerConfig, connect};
use baud_server::pty::PtyCommand;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A scratch runtime and state directory, removed on drop.
struct Dirs(PathBuf);

impl Dirs {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-seq-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b.create(&root).unwrap();
        b.create(root.join("run")).unwrap();
        Self(std::fs::canonicalize(root).unwrap())
    }

    fn config(&self) -> DaemonConfig {
        let mut c =
            DaemonConfig::named("default", self.0.join("run"), &self.0.join("state")).unwrap();
        c.command = PtyCommand::new("cat");
        c
    }

    fn socket(&self) -> PathBuf {
        ListenerConfig::new(self.0.join("run")).socket_path()
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A running daemon, stopped on drop.
struct Server {
    events: Subscription,
    shutdown: ShutdownHandle,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn start(config: DaemonConfig) -> Self {
        let daemon = Daemon::start(config).unwrap();
        let shutdown = daemon.shutdown_handle();
        let events = daemon.events().subscribe(Filter::all());
        let thread = thread::spawn(move || daemon.run().unwrap());
        Self {
            events,
            shutdown,
            thread: Some(thread),
        }
    }

    /// Pane events up to the title `end`, which the scripts set last.
    fn until_end(&self) -> Vec<Event> {
        let mut seen = Vec::new();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(Delivery::Event(e)) => match e.event {
                    Event::TitleChanged { title, .. } if title == "end" => return seen,
                    e @ (Event::StatusChanged { .. } | Event::CwdChanged { .. }) => seen.push(e),
                    _ => {}
                },
                Ok(Delivery::Lagged { .. }) => panic!("lagged"),
                Err(e) => panic!("no end marker: {e}; so far: {seen:?}"),
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A client on frames.
struct Client {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: i64,
    /// Clipboard notifications read while waiting for something else.
    clipboard: Vec<SetClipboardParams>,
    /// Pane output read so far.
    output: Vec<u8>,
    /// Each subscription's next input offset.
    input: Vec<(PaneHandle, u64)>,
}

impl Client {
    fn hello(path: &Path) -> Self {
        let mut writer = connect(path).unwrap();
        writer.set_read_timeout(Some(TIMEOUT)).unwrap();
        let hello = json!({"jsonrpc": "2.0", "id": 0, "method": "server.hello",
            "params": {"protocol": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION},
                       "client": {"name": "baud-test", "version": "0"},
                       "framing": "frames"}});
        writer.write_all(format!("{hello}\n").as_bytes()).unwrap();
        let mut reader = BufReader::new(writer.try_clone().unwrap());
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
        assert!(line.contains("\"result\""), "{line}");
        Self {
            writer,
            reader,
            next_id: 1,
            clipboard: Vec::new(),
            output: Vec::new(),
            input: Vec::new(),
        }
    }

    fn send(&mut self, f: &Frame) {
        self.writer.write_all(&f.to_bytes().unwrap()).unwrap();
    }

    /// Reads one frame: acks pane frames and keeps their output, keeps
    /// clipboard notifications, and returns any other control message.
    fn step(&mut self) -> Option<Value> {
        let f = frame::read_frame(&mut self.reader)
            .expect("a frame in time")
            .expect("the server keeps the connection open");
        match f {
            Frame::Control(text) => match Message::parse(&text) {
                Ok(Message::Notification(n)) => {
                    assert_eq!(n.method, "client.set_clipboard", "{text}");
                    self.clipboard
                        .push(n.server_params::<SetClipboard>().unwrap());
                    None
                }
                _ => Some(serde_json::from_str(&text).unwrap()),
            },
            Frame::Output {
                pane, offset, data, ..
            } => {
                self.output.extend_from_slice(&data);
                self.send(&Frame::Ack {
                    pane,
                    acked: frame::FrameType::Output,
                    seq: offset,
                });
                None
            }
            Frame::Snapshot { pane, offset, .. } => {
                self.send(&Frame::Ack {
                    pane,
                    acked: frame::FrameType::Snapshot,
                    seq: offset,
                });
                None
            }
            Frame::InputAck { outcome, .. } => {
                assert_eq!(outcome, frame::InputOutcome::Taken);
                None
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&Frame::Control(req.to_string()));
        loop {
            if let Some(r) = self.step() {
                assert_eq!(r["id"], json!(id), "{r}");
                assert!(r.get("error").is_none(), "{method} failed: {r}");
                return r["result"].clone();
            }
        }
    }

    fn subscribe(&mut self, block: &str) {
        let r: SubscribeResult =
            serde_json::from_value(self.ok("block.subscribe", json!({"block": block}))).unwrap();
        self.input.push((PaneHandle::new(r.pane).unwrap(), 0));
    }

    /// Types `text` into the (only) subscribed pane.
    fn type_text(&mut self, text: &str) {
        let (pane, offset) = self.input[0];
        self.input[0].1 += text.len() as u64;
        self.send(&Frame::Input {
            pane,
            offset,
            data: text.as_bytes().to_vec(),
        });
    }

    /// Reads until `n` clipboard notifications have come.
    fn wait_clipboard(&mut self, n: usize) {
        while self.clipboard.len() < n {
            self.step();
        }
    }

    /// Reads until the output holds `marker`.
    fn wait_output(&mut self, marker: &str) {
        while !String::from_utf8_lossy(&self.output).contains(marker) {
            self.step();
        }
    }
}

fn root(e: &Event) -> (Option<(StatusState, Option<u8>)>, Option<StatusState>) {
    let Event::StatusChanged { changes, state, .. } = e else {
        panic!("not a status change: {e:?}");
    };
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert!(changes[0].id.is_root());
    let record = changes[0].record.as_ref().map(|r| (r.state, r.progress));
    (record, *state)
}

fn run_script(client: &mut Client, script: &str) -> SessionCreateResult {
    let r = client.ok("session.create", json!({"command": ["sh", "-c", script]}));
    serde_json::from_value(r).unwrap()
}

#[test]
fn progress_drives_the_root_record_until_osc_7501_and_prompts_end_it() {
    let dirs = Dirs::new();
    let server = Server::start(dirs.config());
    let mut client = Client::hello(&dirs.socket());
    let script = concat!(
        r"printf '\033]9;4;1;30\007';",
        // Cut short by another escape sequence: not a report.
        r"printf '\033]9;4;1;60\033[m';",
        r"printf '\033]9;4;2\033\\';",
        r"printf '\033]9;4;0\007';",
        r"printf '\033]9;4;3\007';",
        r"printf '\033]9;notify me\007';",
        r"printf '\033]7501;state=done\007';",
        r"printf '\033]9;4;1;80\007';",
        r"printf '\033]7501;state=working\007';",
        // A prompt cut short changes nothing: the next report replaces
        // the working record. A whole one ends it.
        r"printf '\033]133;A\033[m';",
        r"printf '\033]7501;state=blocked\007';",
        r"printf '\033]133;A\007';",
        r"printf '\033]2;end\007';",
        "read line",
    );
    run_script(&mut client, script);
    let seen: Vec<_> = server.until_end().iter().map(root).collect();
    use StatusState::*;
    assert_eq!(
        seen,
        [
            (Some((Working, Some(30))), Some(Working)),
            (Some((Error, None)), Some(Error)),
            (None, None),
            (Some((Working, None)), Some(Working)),
            // The OSC 7501 report replaces the root record; 9;4 is ignored
            // from then on.
            (Some((Done, None)), Some(Done)),
            (Some((Working, None)), Some(Working)),
            (Some((Blocked, None)), Some(Blocked)),
            (None, None),
        ]
    );
}

const CWD_SCRIPT: &str = concat!(
    r"printf '\033]7;file:///tmp\007';",
    // The same folder again (every prompt): one event.
    r"printf '\033]7;file:///tmp\033\\';",
    // A shell on another machine, over SSH.
    r"printf '\033]7;file://baud-test-elsewhere/etc\007';",
    // Not a file URL; cut short.
    r"printf '\033]7;http://localhost/usr\007';",
    r"printf '\033]7;file:///usr\033[m';",
    r"printf '\033]7;file://localhost/var/a%%20b\007';",
    r"printf '\033]2;end\007';",
    "read line",
);

#[test]
fn working_directory_reports_are_opt_in() {
    let dirs = Dirs::new();
    let server = Server::start(dirs.config());
    let mut client = Client::hello(&dirs.socket());
    run_script(&mut client, CWD_SCRIPT);
    assert_eq!(server.until_end(), []);
}

#[test]
fn working_directory_reports_become_events() {
    let dirs = Dirs::new();
    let mut config = dirs.config();
    config.cwd_reports = true;
    let server = Server::start(config);
    let mut client = Client::hello(&dirs.socket());
    let s = run_script(&mut client, CWD_SCRIPT);
    let seen: Vec<_> = server
        .until_end()
        .into_iter()
        .map(|e| match e {
            Event::CwdChanged { block, cwd, .. } => {
                assert_eq!(block.to_string(), s.block);
                cwd
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(seen, [PathBuf::from("/tmp"), PathBuf::from("/var/a b")]);
}

#[test]
fn clipboard_writes_go_to_the_client_typed_into_last() {
    let dirs = Dirs::new();
    let _server = Server::start(dirs.config());
    let mut a = Client::hello(&dirs.socket());
    let mut b = Client::hello(&dirs.socket());
    // Each line typed lets the script go on to its next write. Reads are
    // never answered or relayed.
    let script = concat!(
        "read x;",
        r"printf '\033]52;c;?\007\033]52;c;aGk=\007';",
        "read x;",
        r"printf '\033]52;p;Ynll\033\\one\n';",
        "read x;",
        r"printf '\033]52;cp;\007two\n';",
        "read x",
    );
    let s = run_script(&mut a, script);
    a.subscribe(&s.block);
    b.subscribe(&s.block);
    let write = |selections: &[Selection], data: &str| SetClipboardParams {
        block: s.block.clone(),
        selections: selections.to_vec(),
        data: data.into(),
    };

    // B's input is the latest when the first write comes, so B gets it.
    b.type_text("1\n");
    b.wait_clipboard(1);
    assert_eq!(b.clipboard, [write(&[Selection::Clipboard], "aGk=")]);

    a.type_text("2\n");
    a.wait_clipboard(1);
    assert_eq!(a.clipboard, [write(&[Selection::Primary], "Ynll")]);

    // B types again: it is active once more, and an empty write (a clear)
    // reaches it.
    b.type_text("3\n");
    b.wait_clipboard(2);
    assert_eq!(
        b.clipboard[1],
        write(&[Selection::Clipboard, Selection::Primary], "")
    );

    // Each write went to one client only.
    a.wait_output("two");
    b.wait_output("two");
    assert_eq!(a.clipboard.len(), 1);
    assert_eq!(b.clipboard.len(), 2);
}
