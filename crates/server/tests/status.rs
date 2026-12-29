//! OSC 7501 through the whole server: a program's status reports become
//! `StatusChanged` events on the bus, in order, and what isn't a valid
//! report (the support query, a malformed report, an OSC cut short) changes
//! nothing. The parser and table cases themselves are in `baud-osc`'s
//! conformance vectors.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use baud_proto::PROTOCOL_VERSION;
use baud_proto::methods::session::SessionCreateResult;
use baud_server::daemon::{Daemon, DaemonConfig};
use baud_server::events::{Delivery, Event, Filter, StatusState};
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
            "baud-status-{}-{}",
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

fn call(
    stream: &mut UnixStream,
    reader: &mut impl BufRead,
    id: i64,
    method: &str,
    params: Value,
) -> Value {
    let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    stream.write_all(format!("{req}\n").as_bytes()).unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let r: Value = serde_json::from_str(&line).unwrap();
    assert!(r.get("error").is_none(), "{method} failed: {r}");
    r["result"].clone()
}

#[test]
fn status_reports_become_events() {
    let dirs = Dirs::new();
    let mut config =
        DaemonConfig::named("default", dirs.0.join("run"), &dirs.0.join("state")).unwrap();
    config.command = PtyCommand::new("cat");
    let socket = ListenerConfig::new(dirs.0.join("run")).socket_path();
    let daemon = Daemon::start(config).unwrap();
    let shutdown = daemon.shutdown_handle();
    let events = daemon.events().subscribe(Filter::all());
    let server = thread::spawn(move || daemon.run());

    let mut stream = connect(&socket).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    call(
        &mut stream,
        &mut reader,
        1,
        "server.hello",
        json!({"protocol": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION},
               "client": {"name": "baud-test", "version": "0"}}),
    );

    // The query, a report with an unknown state and one cut short by
    // another escape sequence change nothing. Then: root blocked, build
    // done, a new prompt (which drops blocked), and a title as the end
    // marker.
    let script = concat!(
        r"printf '\033]7501;?\033\\';",
        r"printf '\033]7501;state=paused\007';",
        r"printf '\033]7501;state=working:id=cut\033[m';",
        r"printf '\033]7501;state=blocked:kind=permission:msg=QXBwbHk/\033\\';",
        r"printf '\033]7501;state=done:id=build\007';",
        r"printf '\033]133;A\007';",
        r"printf '\033]2;end\007';",
        "read line",
    );
    let s: SessionCreateResult = serde_json::from_value(call(
        &mut stream,
        &mut reader,
        2,
        "session.create",
        json!({"command": ["sh", "-c", script]}),
    ))
    .unwrap();

    let mut seen = Vec::new();
    let end_seq;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(Delivery::Event(e)) => match e.event {
                Event::StatusChanged {
                    block,
                    changes,
                    state,
                    ..
                } => {
                    assert_eq!(block.to_string(), s.block);
                    let changes: Vec<_> = changes
                        .into_iter()
                        .map(|c| (c.id.as_str().to_owned(), c.record.map(|r| (r.state, r.msg))))
                        .collect();
                    seen.push((changes, state));
                }
                Event::TitleChanged { title, .. } if title == "end" => {
                    end_seq = e.seq;
                    break;
                }
                _ => {}
            },
            Ok(Delivery::Lagged { .. }) => panic!("lagged"),
            Err(e) => panic!("no end marker: {e}; status events so far: {seen:?}"),
        }
    }

    use StatusState::*;
    assert_eq!(
        seen,
        [
            (
                vec![(String::new(), Some((Blocked, Some("Apply?".to_owned()))))],
                Some(Blocked)
            ),
            (
                vec![("build".to_owned(), Some((Done, None)))],
                Some(Blocked)
            ),
            (vec![(String::new(), None)], Some(Done)),
        ]
    );

    // A list reads them back: the title, and the records with their
    // numbers, as of the last event.
    let list = call(&mut stream, &mut reader, 3, "session.list", json!({}));
    assert!(list["event_seq"].as_u64().unwrap() >= end_seq, "{list}");
    let block = &list["sessions"][0]["windows"][0]["blocks"][0];
    assert_eq!(block["id"], s.block);
    assert_eq!(block["title"], "end");
    assert_eq!(block["status"]["state"], "done");
    let records = block["status"]["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{block}");
    assert_eq!(records[0]["id"], "build");
    assert_eq!(records[0]["record"]["state"], "done");
    // The second report that set a record.
    assert_eq!(records[0]["record"]["seq"], 2);

    // A person views the block, which drops the done record. A second view
    // has nothing left to drop, so it publishes nothing.
    for id in [4, 5] {
        let r = call(
            &mut stream,
            &mut reader,
            id,
            "block.mark_viewed",
            json!({"block": s.block}),
        );
        assert_eq!(r, json!({"block": s.block}));
    }
    call(
        &mut stream,
        &mut reader,
        6,
        "block.set_label",
        json!({"block": s.block, "label": "after"}),
    );
    let mut dropped = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left).expect("the label event") {
            Delivery::Event(e) => match e.event {
                Event::StatusChanged { changes, state, .. } => {
                    dropped.extend(changes.into_iter().map(|c| (c.id, c.record, state)));
                }
                Event::LabelChanged { .. } => break,
                _ => {}
            },
            Delivery::Lagged { .. } => panic!("lagged"),
        }
    }
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert_eq!(dropped[0].0.as_str(), "build");
    assert_eq!((&dropped[0].1, dropped[0].2), (&None, None));

    shutdown.shutdown();
    server.join().unwrap().unwrap();
}
