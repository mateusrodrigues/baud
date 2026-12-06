//! Tests for panes (a PTY plus its terminal on a pane thread) that run real
//! programs (`sh`, `printf`, `cat`, `stty`, `sleep`, `dd`, `od`). They need a
//! Unix system with those on `PATH`. They run with whichever terminal backend
//! the build selects (`--features ghostty` for libghostty-vt).

#![cfg(unix)]

use std::os::unix::process::ExitStatusExt;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use baud_server::model::Model;
use baud_server::pane::{Pane, PaneConfig, PaneEvent};
use baud_server::pty::{ExitStatus, PtyCommand, PtySize};
use baud_vt::{OscTerminator, Size, Snapshot};

const TIMEOUT: Duration = Duration::from_secs(10);

fn sh(script: &str) -> PtyCommand {
    let mut cmd = PtyCommand::new("sh");
    cmd.arg("-c").arg(script);
    cmd
}

/// Spawns `cmd` with its events going to the returned receiver.
fn spawn(cmd: &PtyCommand) -> (Pane, Receiver<PaneEvent>) {
    let (tx, rx) = mpsc::channel();
    let pane = Pane::spawn(cmd, PaneConfig::default(), move |e| {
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
        let snapshot = pane.snapshot().unwrap();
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
    let snapshot = pane.snapshot().unwrap();
    assert_eq!(snapshot.size, Size::new(80, 24));
    assert_eq!(lines(&snapshot)[..3], ["hello", "world", ""]);
    assert_eq!((snapshot.cursor.col, snapshot.cursor.row), (5, 1));
    // The screen stays readable after the program is gone.
    assert_eq!(pane.inspect(|t| t.cursor().row).unwrap(), 1);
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

    let snapshot = pane.snapshot().unwrap();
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
    assert_eq!(lines(&pane.snapshot().unwrap())[0], "abc");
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
    let text = screen_text(&pane.snapshot().unwrap());
    assert!(text.contains("1b 5b 31 3b 31 52"), "screen:\n{text}");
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
    // The shell exits at once, but `sleep` keeps the PTY open, so no EOF.
    let (pane, events) = spawn(&sh("sleep 100 & echo started"));
    assert!(wait_exit(&events).success());
    assert_eq!(lines(&pane.snapshot().unwrap())[0], "started");
    // Dropping the pane hangs up the PTY; it must not wait for `sleep`.
    within_timeout(move || drop(pane));
}

#[test]
fn dropping_a_pane_kills_its_program() {
    let (pane, _events) = spawn(PtyCommand::new("sleep").arg("100"));
    let pid = pane.pid();
    within_timeout(move || drop(pane));
    let exists = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(!exists, "pid {pid} still exists");
}

#[test]
fn dropping_a_pane_with_input_queued_does_not_hang() {
    // `sleep` never reads, so the input queue backs up behind the PTY's.
    let (pane, _events) = spawn(PtyCommand::new("sleep").arg("100"));
    for _ in 0..64 {
        pane.write(vec![b'x'; 64 * 1024]).unwrap();
    }
    within_timeout(move || drop(pane));
}

#[test]
fn large_input_and_output_do_not_deadlock() {
    // 512 KiB in through cat and back out: more than the PTY layer's 256 KiB
    // output buffer plus the kernel's buffers, so writing input on the pane
    // thread would deadlock here (cat blocks on output while the pane blocks
    // on input). No echo, so cat's whole-line writes are all the output.
    // Lines are numbered so a failure shows whether output was slow or stuck.
    const LINES: usize = 512 * 1024 / 64;
    let (pane, events) = spawn(&sh("stty -echo; echo ready; exec cat"));
    wait_screen(&pane, "ready", |s| lines(s)[0] == "ready");
    let paste: String = (0..LINES).map(|n| format!("{n:>63}\n")).collect();
    within_timeout(move || {
        pane.write(paste).unwrap();
        pane.write("END\n").unwrap();
        // The highest line number on screen, sampled about every 100 ms.
        let mut progress = Vec::new();
        let deadline = Instant::now() + TIMEOUT - Duration::from_secs(1);
        loop {
            let snapshot = pane.snapshot().unwrap();
            let lines = lines(&snapshot);
            if lines.iter().any(|l| l == "END") {
                break;
            }
            let last = lines
                .iter()
                .filter_map(|l| l.trim().parse::<usize>().ok())
                .max();
            progress.push(last);
            assert!(
                Instant::now() < deadline,
                "END never showed; last line number every 100 ms (of {LINES}): {progress:?}"
            );
            thread::sleep(Duration::from_millis(100));
        }
        pane.write([0x04]).unwrap();
        assert!(wait_exit(&events).success());
    });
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
        lines(&pane.snapshot().unwrap())[0].clone()
    })
    .join()
    .unwrap();
    assert_eq!(text, "moved");
}
