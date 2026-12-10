//! Tests for panes (a PTY plus its terminal on a pane thread) that run real
//! programs (`sh`, `printf`, `cat`, `stty`, `sleep`, `dd`, `od`). They need a
//! Unix system with those on `PATH`. They run with whichever terminal backend
//! the build selects (`--features ghostty` for libghostty-vt).

#![cfg(unix)]

use std::os::unix::process::ExitStatusExt;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use baud_server::model::Model;
use baud_server::pane::{INPUT_QUEUE_LIMIT, Pane, PaneConfig, PaneEvent};
use baud_server::pty::{ExitStatus, PtyCommand, PtySize};
use baud_vt::{Config, DefaultTerminal, OscTerminator, Size, Snapshot, Terminal};

const TIMEOUT: Duration = Duration::from_secs(10);

fn sh(script: &str) -> PtyCommand {
    let mut cmd = PtyCommand::new("sh");
    cmd.arg("-c").arg(script);
    cmd
}

/// Spawns `cmd` with its events going to the returned receiver.
fn spawn(cmd: &PtyCommand) -> (Pane, Receiver<PaneEvent>) {
    spawn_with(cmd, PaneConfig::default())
}

fn spawn_with(cmd: &PtyCommand, config: PaneConfig) -> (Pane, Receiver<PaneEvent>) {
    let (tx, rx) = mpsc::channel();
    let pane = Pane::spawn(cmd, config, move |e| {
        let _ = tx.send(e);
    })
    .unwrap();
    (pane, rx)
}

fn next_event(events: &Receiver<PaneEvent>) -> PaneEvent {
    events.recv_timeout(TIMEOUT).expect("no event in time")
}

/// Waits for the exit event, skipping OSCs.
fn wait_exit(events: &Receiver<PaneEvent>) -> ExitStatus {
    loop {
        if let PaneEvent::Exited(status) = next_event(events) {
            return status;
        }
    }
}

fn lines(snapshot: &Snapshot) -> Vec<String> {
    snapshot.rows.iter().map(|r| r.text()).collect()
}

fn screen_text(snapshot: &Snapshot) -> String {
    lines(snapshot).join("\n")
}

/// Polls the screen until `pred` holds, failing the test after a timeout.
fn wait_screen(pane: &Pane, what: &str, pred: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let snapshot = pane.snapshot().unwrap().screen;
        if pred(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "screen never showed {what}; it shows:\n{}",
            screen_text(&snapshot)
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// Runs `f` on another thread and fails the test if it doesn't finish in
/// time (a hang in drop or join would otherwise hang the whole test run).
fn within_timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(TIMEOUT).expect("timed out")
}

#[test]
fn output_reaches_the_screen_before_the_exit_is_reported() {
    let (pane, events) = spawn(PtyCommand::new("printf").arg(r"hello\nworld"));
    // The exit comes after all output has been fed, so no polling is needed.
    assert!(wait_exit(&events).success());
    let snapshot = pane.snapshot().unwrap().screen;
    assert_eq!(snapshot.size, Size::new(80, 24));
    assert_eq!(lines(&snapshot)[..3], ["hello", "world", ""]);
    assert_eq!((snapshot.cursor.col, snapshot.cursor.row), (5, 1));
    // The screen stays readable after the program is gone.
    assert_eq!(pane.inspect(|t| t.cursor().row).unwrap(), 1);
}

#[test]
fn snapshots_carry_the_output_offset() {
    // No echo and no output processing (which would turn LF into CR LF), so
    // the program's writes are exactly the output.
    let (pane, events) = spawn(&sh(
        r"stty -echo -opost; printf 'hello\r\n'; read _; head -c 100000 /dev/zero | tr '\0' x",
    ));
    // The cursor on the next line means all 7 bytes are in, not just "hello".
    let screen = wait_screen(&pane, "hello and a new line", |s| {
        lines(s)[0] == "hello" && (s.cursor.col, s.cursor.row) == (0, 1)
    });
    let snapshot = pane.snapshot().unwrap();
    assert_eq!(snapshot.offset, 7);
    assert_eq!(snapshot.screen, screen);

    pane.write("\n").unwrap();
    assert!(wait_exit(&events).success());
    let snapshot = pane.snapshot().unwrap();
    assert_eq!(snapshot.offset, 7 + 100_000);
    // 100,000 x's at 80 columns fill 1,250 rows exactly.
    assert_eq!(lines(&snapshot.screen)[23], "x".repeat(80));
    // A scrollback read at the same point has the same offset.
    assert_eq!(pane.scrollback(0..1).unwrap().offset, snapshot.offset);
}

#[test]
fn scrollback_reads_carry_the_output_offset() {
    let config = PaneConfig {
        scrollback_lines: 10,
    };
    // l0..l49, one per line, at 10x3: l0..l47 scroll off and the newest 10
    // of them (l38..l47) are kept.
    let script =
        r#"stty -opost; i=0; while [ $i -lt 50 ]; do printf 'l%d\r\n' $i; i=$((i + 1)); done"#;
    let (pane, events) = spawn_with(sh(script).size(PtySize::new(10, 3)), config);
    assert!(wait_exit(&events).success());
    // 10 lines of 4 bytes, 40 of 5.
    let offset = 10 * 4 + 40 * 5;

    let snapshot = pane.snapshot().unwrap();
    assert_eq!(snapshot.offset, offset);
    assert_eq!(lines(&snapshot.screen), ["l48", "l49", ""]);
    assert_eq!(snapshot.screen.scrollback_len, 10);

    let read = pane.scrollback(0..10).unwrap();
    assert_eq!(
        (read.offset, read.scrollback_len, read.start),
        (offset, 10, 0)
    );
    let names: Vec<_> = (38..48).map(|i| format!("l{i}")).collect();
    assert_eq!(
        read.rows.iter().map(|r| r.text()).collect::<Vec<_>>(),
        names
    );

    // Past the end: cut short, or empty with `start` at the end.
    let read = pane.scrollback(8..20).unwrap();
    assert_eq!(read.start, 8);
    assert_eq!(
        read.rows.iter().map(|r| r.text()).collect::<Vec<_>>(),
        names[8..]
    );
    let read = pane.scrollback(30..40).unwrap();
    assert_eq!((read.offset, read.start, read.rows.len()), (offset, 10, 0));
}

#[test]
fn readers_replay_the_terminal_with_its_offset() {
    let config = PaneConfig {
        scrollback_lines: 10,
    };
    let script =
        r#"stty -opost; i=0; while [ $i -lt 50 ]; do printf 'l%d\r\n' $i; i=$((i + 1)); done"#;
    let (pane, events) = spawn_with(sh(script).size(PtySize::new(10, 3)), config);
    assert!(wait_exit(&events).success());
    let offset = 10 * 4 + 40 * 5;
    let reader = pane.reader();

    let r = reader.replay(4).unwrap();
    assert_eq!(r.offset, offset);
    assert_eq!(
        (
            r.replay.size,
            r.replay.scrollback_lines,
            r.replay.scrollback_len
        ),
        (Size::new(10, 3), 4, 10)
    );
    let mut t = DefaultTerminal::new(Config {
        size: Size::new(10, 3),
        ..Config::default()
    });
    t.feed(&r.replay.bytes);
    assert_eq!(lines(&t.snapshot()), ["l48", "l49", ""]);
    let kept: Vec<_> = t.scrollback(0..4).iter().map(|r| r.text()).collect();
    assert_eq!(kept, ["l44", "l45", "l46", "l47"]);

    // A byte limit cuts the read short, but it keeps at least one line.
    let whole = reader.scrollback_vt(0..10, usize::MAX).unwrap();
    assert_eq!(whole.lines, 10);
    let half = reader.scrollback_vt(0..10, whole.vt.len() / 2).unwrap();
    assert!((1..10).contains(&half.lines), "{}", half.lines);
    assert!(half.vt.len() <= whole.vt.len() / 2);
    let one = reader.scrollback_vt(0..10, 0).unwrap();
    assert_eq!(one.lines, 1);

    let read = reader.scrollback_vt(8..20, usize::MAX).unwrap();
    assert_eq!(
        (read.offset, read.scrollback_len, read.start, read.lines),
        (offset, 10, 8, 2)
    );
    let mut t = DefaultTerminal::new(Config {
        size: Size::new(10, 3),
        ..Config::default()
    });
    t.feed(&read.vt);
    assert_eq!(lines(&t.snapshot()), ["l46", "l47", ""]);
}

#[test]
fn at_offset_runs_between_chunks_of_output() {
    let sunk = Arc::new(Mutex::new(0u64));
    let pane = {
        let sunk = Arc::clone(&sunk);
        Pane::spawn_with_output(
            &sh("head -c 2000000 /dev/zero | tr '\\0' x; read _"),
            PaneConfig::default(),
            |_| {},
            move |chunk| *sunk.lock().unwrap() += chunk.len() as u64,
        )
        .unwrap()
    };
    let reader = pane.reader();
    // While the output streams, every job sees the terminal fed exactly
    // what the output sink has been given.
    let mut seen = Vec::new();
    while seen.last().is_none_or(|&o| o < 2_000_000) {
        let sunk = Arc::clone(&sunk);
        let (offset, given) = reader
            .at_offset(move |offset, _| (offset, *sunk.lock().unwrap()))
            .unwrap();
        assert_eq!(offset, given);
        seen.push(offset);
    }
    assert!(seen.len() > 1);
}

#[test]
fn input_reaches_the_program() {
    let (pane, events) = spawn(&PtyCommand::new("cat"));
    pane.write("ping\n").unwrap();
    // Once from the terminal's echo, once from cat.
    wait_screen(&pane, "ping twice", |s| {
        lines(s)[..3] == ["ping", "ping", ""]
    });
    // ^D on an empty line is EOF for cat.
    pane.write([0x04]).unwrap();
    assert_eq!(wait_exit(&events).code(), Some(0));
}

#[test]
fn resize_reaches_the_pty_and_the_terminal() {
    let (pane, events) = spawn(sh("stty size; read _; stty size").size(PtySize::new(100, 30)));
    wait_screen(&pane, "30 100", |s| lines(s)[0] == "30 100");
    assert_eq!(pane.size().unwrap(), Size::new(100, 30));

    pane.resize(PtySize::new(50, 20)).unwrap();
    assert_eq!(pane.size().unwrap(), Size::new(50, 20));
    pane.write("\n").unwrap();
    assert!(wait_exit(&events).success());

    let snapshot = pane.snapshot().unwrap().screen;
    assert_eq!(snapshot.size, Size::new(50, 20));
    assert_eq!(snapshot.rows.len(), 20);
    assert!(snapshot.rows.iter().all(|r| r.cells.len() == 50));
    assert_eq!(lines(&snapshot)[..3], ["30 100", "", "20 50"]);
}

#[test]
fn zero_sizes_are_rejected() {
    let err = Pane::spawn(
        PtyCommand::new("true").size(PtySize::new(0, 24)),
        PaneConfig::default(),
        |_| {},
    )
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

    let (pane, _events) = spawn(&PtyCommand::new("cat"));
    let err = pane.resize(PtySize::new(80, 0)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(pane.size().unwrap(), Size::new(80, 24));
}

#[test]
fn osc_sequences_reach_the_event_sink_in_stream_order() {
    let (pane, events) = spawn(PtyCommand::new("printf").arg(concat!(
        r"a\033]7501;state=working:kind=agent\033\\",
        r"b\033]7577;pid=1:time=2:argv=dmlt\007",
        r"\033]2;title\007c",
    )));

    let event = next_event(&events);
    assert_eq!(
        event,
        PaneEvent::Osc {
            data: b"7501;state=working:kind=agent".to_vec(),
            terminator: OscTerminator::St,
        }
    );
    let osc = event.as_osc().unwrap();
    assert_eq!(osc.number(), Some(7501));
    assert_eq!(osc.payload(), b"state=working:kind=agent");

    assert_eq!(
        next_event(&events),
        PaneEvent::Osc {
            data: b"7577;pid=1:time=2:argv=dmlt".to_vec(),
            terminator: OscTerminator::Bel,
        }
    );
    // OSCs the engine implements are reported too.
    assert_eq!(
        next_event(&events),
        PaneEvent::Osc {
            data: b"2;title".to_vec(),
            terminator: OscTerminator::Bel,
        }
    );
    assert!(matches!(next_event(&events), PaneEvent::Exited(s) if s.success()));
    assert_eq!(lines(&pane.snapshot().unwrap().screen)[0], "abc");
}

#[test]
fn engine_replies_reach_the_program() {
    // The program asks for the cursor position (DSR 6) and prints the reply
    // in hex: ESC [ 1 ; 1 R.
    let (pane, events) = spawn(&sh(concat!(
        "stty raw -echo; printf '\\033[6n'; ",
        "r=$(dd bs=1 count=6 2>/dev/null); stty sane; ",
        "printf '%s' \"$r\" | od -An -tx1",
    )));
    assert!(wait_exit(&events).success());
    let text = screen_text(&pane.snapshot().unwrap().screen);
    // od's column spacing differs between systems.
    let hex = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(hex.contains("1b 5b 31 3b 31 52"), "screen:\n{text}");
}

#[test]
fn the_osc_7501_query_gets_exactly_one_reply() {
    // The reply ends the way the query did: ST for ST, BEL for BEL.
    for (query_end, reply_end) in [(r"\033\\", b"\x1b\\".as_slice()), (r"\007", b"\x07")] {
        let input = osc_7501_query_input(query_end);
        let text = String::from_utf8_lossy(&input);
        let reply = [baud_server::pane::OSC_7501_SUPPORT_REPLY, reply_end].concat();
        assert_eq!(
            &reply[..reply.len() - reply_end.len()],
            b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth"
        );
        assert_eq!(text.matches("\x1b]7501;").count(), 1, "input: {text:?}");
        // First, ahead of the DA1 reply (CSI ? ... c), as feature detection
        // needs; then the cursor position.
        assert!(input.starts_with(&reply), "input: {text:?}");
        let rest = &text[reply.len()..];
        assert!(
            rest.starts_with("\x1b[?") && rest.ends_with("\x1b[1;1R"),
            "input: {text:?}"
        );
    }
}

/// Runs a program that sends the OSC 7501 support query ended with
/// `query_end` (in `printf` notation), DA1 (CSI c) and a cursor position
/// request (DSR 6), and returns its input up to the DSR reply's final R,
/// which neither of the other replies contains.
fn osc_7501_query_input(query_end: &str) -> Vec<u8> {
    let out = std::env::temp_dir().join(format!(
        "baud-pane-osc7501-{}-{:?}",
        std::process::id(),
        thread::current().id()
    ));
    let _ = std::fs::remove_file(&out);
    let script = format!(
        concat!(
            "f='{}'; : > \"$f\"; stty raw -echo; ",
            "printf '\\033]7501;?{}\\033[c\\033[6n'; ",
            "while :; do dd bs=1 count=1 2>/dev/null >> \"$f\"; ",
            "[ \"$(tail -c 1 \"$f\")\" = R ] && break; done; stty sane",
        ),
        out.display(),
        query_end
    );
    let (_pane, events) = spawn(&sh(&script));
    assert!(wait_exit(&events).success());
    let input = std::fs::read(&out).unwrap();
    let _ = std::fs::remove_file(&out);
    input
}

#[test]
fn exit_status_is_reported() {
    let (_pane, events) = spawn(&sh("exit 7"));
    assert_eq!(wait_exit(&events).code(), Some(7));
}

#[test]
fn kill_stops_the_program_and_reports_the_exit() {
    let (pane, events) = spawn(PtyCommand::new("sleep").arg("100"));
    let status = pane.kill().unwrap();
    // SIGHUP, as a closing terminal sends.
    assert_eq!(status.signal(), Some(1));
    assert_eq!(wait_exit(&events), status);
    // Killing again just returns the status.
    assert_eq!(pane.kill().unwrap(), status);
}

#[test]
fn exit_is_reported_while_a_background_process_holds_the_pty() {
    // The shell exits, but `sleep` keeps the PTY open, so no EOF.
    //
    // FreeBSD revokes the controlling terminal when the session leader (the
    // shell) exits, discarding output not read yet (see the test below), so
    // the shell waits for a line before exiting: it is only sent once its
    // output is on the screen.
    let (pane, events) = spawn(&sh("sleep 100 & echo started; read _"));
    wait_screen(&pane, "started", |s| lines(s)[0] == "started");
    pane.write(b"\n".to_vec()).unwrap();
    assert!(wait_exit(&events).success());
    assert_eq!(lines(&pane.snapshot().unwrap().screen)[0], "started");
    // Dropping the pane hangs up the PTY; it must not wait for `sleep`.
    within_timeout(move || drop(pane));
}

#[test]
fn dropping_a_pane_kills_its_program() {
    let (pane, _events) = spawn(PtyCommand::new("sleep").arg("100"));
    let pid = pane.pid();
    within_timeout(move || drop(pane));
    assert!(!process_exists(pid), "pid {pid} still exists");
}

#[test]
fn input_queue_is_bounded_and_never_blocks() {
    // `sleep` never reads, so input backs up: first in the PTY, then in the
    // pane's queue, which refuses more past its limit instead of growing.
    // Raw mode: in canonical mode the kernel discards input past a full line
    // instead of pushing back, so the PTY would absorb any amount.
    let (pane, _events) = spawn(&sh("stty raw -echo; echo ready; exec sleep 100"));
    wait_screen(&pane, "ready", |s| lines(s)[0] == "ready");
    let chunk = 64 * 1024;
    let mut accepted = 0;
    let err = within_timeout(move || {
        loop {
            match pane.write(vec![b'x'; chunk]) {
                Ok(()) => accepted += chunk,
                Err(e) => {
                    // The PTY itself holds at most a few KiB.
                    assert!(accepted <= INPUT_QUEUE_LIMIT + 256 * 1024, "{accepted}");
                    // Dropping with input queued and a write blocked in the
                    // input thread must not hang either.
                    drop(pane);
                    return e;
                }
            }
        }
    });
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
}

#[test]
fn exit_is_reported_as_soon_as_output_ends() {
    // EOF and the last output often arrive together; the exit must still be
    // reported at EOF, not after the grace period for held-open PTYs.
    for _ in 0..10 {
        let start = Instant::now();
        let (_pane, events) = spawn(PtyCommand::new("printf").arg("hi"));
        wait_exit(&events);
        let took = start.elapsed();
        assert!(
            took < Duration::from_millis(300),
            "exit reported after {took:?}"
        );
    }
}

#[test]
fn exit_comes_after_the_last_output_while_the_pty_is_held_open() {
    // No EOF (the background `sleep` holds the PTY), so the exit is reported
    // once output goes quiet; everything the shell printed comes first. A
    // short scrollback keeps debug builds of the engine fast.
    //
    // FreeBSD revokes the controlling terminal when the session leader (the
    // shell) exits, which ends the PTY (EOF) whatever holds it and discards
    // output not read yet. There the shell waits before exiting so its
    // output is read first; the exit then comes at EOF.
    let tail = if cfg!(target_os = "freebsd") {
        "; sleep 1"
    } else {
        ""
    };
    let config = PaneConfig {
        scrollback_lines: 100,
    };
    let script = format!(r"sleep 100 & seq 1 2000; printf '\033]7501;state=done\007'{tail}");
    let (pane, events) = spawn_with(&sh(&script), config);
    let mut oscs = 0;
    let status = loop {
        match next_event(&events) {
            PaneEvent::Osc { .. } => oscs += 1,
            PaneEvent::Exited(status) => break status,
        }
    };
    assert!(status.success());
    assert_eq!(oscs, 1);
    let snapshot = pane.snapshot().unwrap().screen;
    assert_eq!(lines(&snapshot)[22], "2000");
    within_timeout(move || drop(pane));
}

#[test]
fn large_input_and_output_do_not_deadlock() {
    // 512 KiB in through cat and back out: more than the PTY layer's 256 KiB
    // output buffer plus the kernel's, so writing input on the pane thread
    // would deadlock here (cat blocks on output while the pane blocks on
    // input). No echo, so cat's whole-line writes are all the output. A
    // short scrollback keeps debug builds of the engine fast.
    //
    // Lines are numbered, and the highest number on screen is sampled, so a
    // failure shows whether output was slow or stuck.
    const LINES: usize = 512 * 1024 / 64;
    let config = PaneConfig {
        scrollback_lines: 100,
    };
    let (pane, events) = spawn_with(&sh("stty -echo; echo ready; exec cat"), config);
    wait_screen(&pane, "ready", |s| lines(s)[0] == "ready");
    let paste: String = (0..LINES).map(|n| format!("{n:>63}\n")).collect();

    // (ms since the paste, highest line number on screen)
    type Progress = Arc<Mutex<Vec<(u128, Option<usize>)>>>;
    let progress: Progress = Arc::default();
    let (done_tx, done_rx) = mpsc::channel();
    {
        let progress = Arc::clone(&progress);
        thread::spawn(move || {
            let start = Instant::now();
            pane.write(paste).unwrap();
            pane.write("END\n").unwrap();
            loop {
                let lines = lines(&pane.snapshot().unwrap().screen);
                if lines.iter().any(|l| l == "END") {
                    break;
                }
                let last = lines.iter().filter_map(|l| l.trim().parse().ok()).max();
                progress
                    .lock()
                    .unwrap()
                    .push((start.elapsed().as_millis(), last));
                thread::sleep(Duration::from_millis(100));
            }
            pane.write([0x04]).unwrap();
            let _ = done_tx.send(wait_exit(&events));
        });
    }
    match done_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(status) => assert!(status.success()),
        Err(_) => panic!(
            "END never showed; (ms, highest line on screen) of {LINES}: {:?}",
            progress.lock().unwrap()
        ),
    }
}

#[test]
fn panes_are_the_models_terminal_handles() {
    let mut model: Model<Pane> = Model::new();
    let new = model.create_session(None);
    let (pane, _events) = spawn(PtyCommand::new("sleep").arg("100"));
    let pid = pane.pid();
    model.set_terminal(new.block, pane).unwrap();
    assert_eq!(
        model.block(new.block).unwrap().terminal().unwrap().pid(),
        pid
    );

    // Closing the session hands the pane back to be stopped.
    let removed = model.close_session(new.session).unwrap();
    let panes: Vec<Pane> = removed
        .blocks
        .into_iter()
        .filter_map(|b| b.into_terminal())
        .collect();
    assert_eq!(panes.len(), 1);
    within_timeout(move || drop(panes));
}

#[test]
fn panes_can_move_between_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Pane>();

    let (pane, events) = spawn(PtyCommand::new("printf").arg("moved"));
    let text = thread::spawn(move || {
        wait_exit(&events);
        lines(&pane.snapshot().unwrap().screen)[0].clone()
    })
    .join()
    .unwrap();
    assert_eq!(text, "moved");
}

#[test]
fn a_panic_on_the_pane_thread_stops_the_pane() {
    let (pane, _events) = spawn(PtyCommand::new("sleep").arg("100"));
    let pid = pane.pid();
    let err = pane
        .inspect(|_| -> () { panic!("deliberate panic in an inspect closure") })
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    // The unwind closes the input queue and drops the `Pty`, which kills
    // and reaps the program. `inspect` fails as soon as the panicking
    // closure drops its reply channel, which can be before the unwind gets
    // that far, so wait for both.
    let deadline = Instant::now() + TIMEOUT;
    let err = loop {
        match pane.write("x") {
            Err(e) => break e,
            Ok(()) => {
                assert!(Instant::now() < deadline, "input still accepted");
                thread::sleep(Duration::from_millis(5));
            }
        }
    };
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    while process_exists(pid) {
        assert!(Instant::now() < deadline, "pid {pid} still exists");
        thread::sleep(Duration::from_millis(5));
    }
    within_timeout(move || drop(pane));
}

#[test]
#[cfg(target_os = "linux")]
fn dropping_a_pane_cancels_a_blocked_input_write() {
    // A background process that ignores SIGHUP keeps the PTY open and never
    // reads (raw mode, so the kernel pushes back instead of discarding), so
    // the input thread's write blocks. Dropping the pane cancels
    // it. (Linux would also end the write once the program is killed, since
    // the session leader's death hangs up the terminal; the cancel doesn't
    // rely on that. `pty.rs` tests the cancel on its own.)
    let (pane, events) = spawn(&sh(
        "trap '' HUP; stty raw -echo; sleep 30 & echo $!; exec sleep 30",
    ));
    let bg = wait_screen(&pane, "the background pid", |s| !lines(s)[0].is_empty());
    let bg = lines(&bg)[0].clone();
    let input_thread = format!("pane-in-{}", pane.pid());
    while pane.write(vec![b'x'; 64 * 1024]).is_ok() {}
    assert!(thread_exists(&input_thread));

    within_timeout(move || drop(pane));
    let deadline = Instant::now() + TIMEOUT;
    while thread_exists(&input_thread) {
        assert!(Instant::now() < deadline, "{input_thread} is still running");
        thread::sleep(Duration::from_millis(5));
    }
    drop(events);
    let _ = std::process::Command::new("kill")
        .args(["-9", &bg])
        .status();
}

/// True if a process with this pid exists (including as a zombie).
fn process_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// True if this process has a thread with this name.
#[cfg(target_os = "linux")]
fn thread_exists(name: &str) -> bool {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .any(|comm| comm.trim_end() == name)
}
