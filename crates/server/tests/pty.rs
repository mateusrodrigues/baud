//! Tests for the PTY layer that run real programs (`sh`, `echo`, `printf`,
//! `cat`, `stty`, `sleep`) through a PTY. They need a Unix system with those
//! on `PATH`.

#![cfg(unix)]

use std::os::unix::process::ExitStatusExt;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use baud_server::pty::{Pty, PtyCommand, PtyOutput, PtySize};

const TIMEOUT: Duration = Duration::from_secs(10);

fn sh(script: &str) -> PtyCommand {
    let mut cmd = PtyCommand::new("sh");
    cmd.arg("-c").arg(script);
    cmd
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Reads until `needle` shows up in the output, returning everything read.
fn read_until(output: &PtyOutput, needle: &str) -> Vec<u8> {
    let deadline = Instant::now() + TIMEOUT;
    let mut seen = Vec::new();
    while !contains(&seen, needle.as_bytes()) {
        let left = deadline.saturating_duration_since(Instant::now());
        match output.recv_timeout(left) {
            Ok(bytes) => seen.extend_from_slice(&bytes),
            Err(e) => panic!(
                "no {needle:?} in output ({e:?}); got {:?}",
                String::from_utf8_lossy(&seen)
            ),
        }
    }
    seen
}

/// Reads until EOF, failing the test if it takes too long.
fn read_to_eof(output: &PtyOutput) -> Vec<u8> {
    let deadline = Instant::now() + TIMEOUT;
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match output.recv_timeout(left) {
            Ok(bytes) => seen.extend_from_slice(&bytes),
            Err(mpsc::RecvTimeoutError::Disconnected) => return seen,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("no EOF; got {:?}", String::from_utf8_lossy(&seen))
            }
        }
    }
}

/// Runs `f` on another thread and fails the test if it doesn't finish in
/// time (a hang in drop or join would otherwise hang the whole test run).
fn within_timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    within(TIMEOUT, f)
}

fn within<T: Send + 'static>(timeout: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(timeout).expect("timed out")
}

/// True if a process with this pid exists (including as a zombie).
fn process_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run kill -0")
        .success()
}

#[test]
fn echo_output_is_read_back() {
    let (mut pty, output) = Pty::spawn(PtyCommand::new("echo").arg("hello pty")).unwrap();
    // The line discipline turns \n into \r\n (onlcr).
    assert_eq!(read_to_eof(&output), b"hello pty\r\n");
    assert!(pty.wait().unwrap().success());
}

#[test]
fn printf_output_is_read_back() {
    let (mut pty, output) =
        Pty::spawn(PtyCommand::new("printf").args(["%s-%s|", "left", "right"])).unwrap();
    assert_eq!(read_to_eof(&output), b"left-right|");
    assert!(pty.wait().unwrap().success());
}

#[test]
fn output_of_programs_that_exit_at_once_is_not_lost() {
    // On FreeBSD, a session leader that exits while anything else holds its
    // terminal open gets the terminal revoked, which discards the output not
    // yet read. Many short programs spawned from several threads at once
    // would hit that if the server, or a child another thread forks, ever
    // held the slave when the program exits.
    let workers: Vec<_> = (0..8)
        .map(|worker| {
            thread::spawn(move || {
                for i in 0..25 {
                    let text = format!("{worker}-{i}");
                    let (mut pty, output) =
                        Pty::spawn(PtyCommand::new("printf").args(["%s", &text])).unwrap();
                    assert_eq!(read_to_eof(&output), text.as_bytes());
                    assert!(pty.wait().unwrap().success());
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
}

#[test]
fn input_reaches_the_child() {
    let (mut pty, output) = Pty::spawn(&PtyCommand::new("cat")).unwrap();
    pty.write_all(b"ping\n").unwrap();
    // Once from the terminal's echo, once from cat.
    let seen = read_until(&output, "ping\r\nping\r\n");
    assert_eq!(seen, b"ping\r\nping\r\n");
    // ^D on an empty line is EOF for cat.
    pty.write_all(&[0x04]).unwrap();
    read_to_eof(&output);
    assert_eq!(pty.wait().unwrap().code(), Some(0));
}

#[test]
fn initial_size_and_resize_reach_the_child() {
    let size = PtySize::new(100, 30).with_pixels(1000, 600);
    let (mut pty, output) = Pty::spawn(sh("stty size; read _; stty size").size(size)).unwrap();
    read_until(&output, "30 100\r\n");
    assert_eq!(pty.size().unwrap(), size);

    let resized = PtySize::new(132, 43).with_pixels(1320, 860);
    pty.resize(resized).unwrap();
    assert_eq!(pty.size().unwrap(), resized);
    pty.write_all(b"\n").unwrap();
    read_until(&output, "43 132\r\n");
    read_to_eof(&output);
    assert!(pty.wait().unwrap().success());
}

#[test]
fn exit_code_propagates() {
    let (mut pty, output) = Pty::spawn(&sh("exit 7")).unwrap();
    let status = pty.wait().unwrap();
    assert_eq!(status.code(), Some(7));
    assert!(!status.success());
    // Waiting again returns the same status rather than an error.
    assert_eq!(pty.wait().unwrap().code(), Some(7));
    assert_eq!(pty.try_wait().unwrap().unwrap().code(), Some(7));
    read_to_eof(&output);
}

#[test]
fn death_by_signal_propagates() {
    let (mut pty, _output) = Pty::spawn(&sh("kill -TERM $$")).unwrap();
    let status = pty.wait().unwrap();
    assert_eq!(status.code(), None);
    assert_eq!(status.signal(), Some(15));
}

#[test]
fn try_wait_does_not_block() {
    let (mut pty, output) = Pty::spawn(&sh("read _")).unwrap();
    assert!(pty.try_wait().unwrap().is_none());
    pty.write_all(b"\n").unwrap();
    read_to_eof(&output);
    assert!(pty.wait().unwrap().success());
}

#[test]
fn kill_stops_a_running_child() {
    let (mut pty, output) = Pty::spawn(&sh("echo ready; exec sleep 1000")).unwrap();
    read_until(&output, "ready");
    let status = pty.kill().unwrap();
    // sleep dies from the SIGHUP.
    assert_eq!(status.signal(), Some(1));
    read_to_eof(&output);
    // Killing an exited child is a no-op that returns the same status.
    assert_eq!(pty.kill().unwrap().signal(), Some(1));
}

#[test]
fn kill_escalates_when_sighup_is_ignored() {
    // An ignored signal stays ignored across exec.
    let (mut pty, output) = Pty::spawn(&sh("trap '' HUP; echo ready; exec sleep 1000")).unwrap();
    read_until(&output, "ready");
    let status = pty.kill().unwrap();
    assert_eq!(status.signal(), Some(9));
    read_to_eof(&output);
}

#[test]
fn reader_stops_at_eof() {
    let (mut pty, output) = Pty::spawn(&sh("printf done")).unwrap();
    assert_eq!(read_to_eof(&output), b"done");
    assert!(output.is_eof());
    assert_eq!(output.recv(), None);
    assert_eq!(output.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert_eq!(
        output.recv_timeout(Duration::from_millis(10)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(pty.wait().unwrap().success());
}

#[test]
fn output_buffered_before_exit_is_not_lost() {
    // More than one read's worth, and the child exits right after writing.
    let (mut pty, output) = Pty::spawn(&sh(
        "i=0; while [ $i -lt 2000 ]; do echo line-$i; i=$((i+1)); done",
    ))
    .unwrap();
    let seen = read_to_eof(&output);
    let text = String::from_utf8(seen).unwrap();
    let lines: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 2000);
    assert_eq!(lines[0], "line-0");
    assert_eq!(lines[1999], "line-1999");
    assert!(pty.wait().unwrap().success());
}

#[test]
fn drop_kills_the_child() {
    let (pty, output) = Pty::spawn(&sh("echo ready; exec sleep 1000")).unwrap();
    read_until(&output, "ready");
    let pid = pty.pid();
    assert!(process_exists(pid));
    within_timeout(move || drop(pty));
    // Drop also reaps, so not even a zombie is left.
    assert!(!process_exists(pid));
    read_to_eof(&output);
}

#[test]
fn drop_returns_while_a_background_job_holds_the_pty() {
    // The background job ignores SIGHUP and keeps the slave open for 5 s, so
    // the reader sees no EOF before then; drop must stop it well before that.
    // (Drop takes about 200 ms here: the child ignores SIGHUP too, so it is
    // SIGKILLed after the grace period.)
    let (pty, output) =
        Pty::spawn(&sh("trap '' HUP; sleep 5 & echo ready; exec sleep 1000")).unwrap();
    read_until(&output, "ready");
    within(Duration::from_secs(2), move || drop(pty));
    read_to_eof(&output);
}

#[test]
fn drop_returns_while_output_is_unread() {
    // `yes` fills the output buffer; the reader is then blocked waiting for
    // room when the Pty drops.
    let (pty, output) = Pty::spawn(&PtyCommand::new("yes")).unwrap();
    thread::sleep(Duration::from_millis(200));
    within_timeout(move || drop(pty));
    // Whatever was buffered is still delivered, then EOF.
    read_to_eof(&output);
}

#[test]
fn kill_reaps_a_child_whose_output_is_unread() {
    // `yes` ignores SIGHUP, so it is SIGKILLed while blocked on output: the
    // reader waits for room no one makes while `kill` waits for the exit,
    // and on macOS the exit waits for the output to be read.
    let (mut pty, output) = Pty::spawn(&sh("trap '' HUP; exec yes")).unwrap();
    thread::sleep(Duration::from_millis(200));
    let status = within_timeout(move || pty.kill().unwrap());
    assert_eq!(status.signal(), Some(9));
    read_to_eof(&output);
}

#[test]
fn dropping_the_receiver_does_not_block_the_child() {
    // Far more output than the buffer holds; with the receiver gone it is
    // discarded and the child runs to completion.
    let (mut pty, output) = Pty::spawn(&sh(
        "i=0; while [ $i -lt 20 ]; do head -c 65536 /dev/zero; i=$((i+1)); done",
    ))
    .unwrap();
    drop(output);
    let status = within_timeout(move || pty.wait().unwrap());
    assert!(status.success());
}

#[test]
fn env_and_cwd_are_applied() {
    let dir = std::env::temp_dir().canonicalize().unwrap();
    let (mut pty, output) = Pty::spawn(
        sh("printf '%s|%s|%s' \"$BAUD_PTY_TEST\" \"${HOME-unset}\" \"$(pwd -P)\"")
            .env("BAUD_PTY_TEST", "value with spaces")
            .env_remove("HOME")
            .cwd(&dir),
    )
    .unwrap();
    let expected = format!("value with spaces|unset|{}", dir.display());
    assert_eq!(read_to_eof(&output), expected.as_bytes());
    assert!(pty.wait().unwrap().success());
}

#[test]
fn env_clear_starts_empty() {
    let (mut pty, output) = Pty::spawn(
        PtyCommand::new("/bin/sh")
            .args(["-c", "printf '%s|%s' \"${PATH-unset}\" \"$ONLY\""])
            .env_clear()
            .env("ONLY", "this"),
    )
    .unwrap();
    // sh may give itself a default PATH, so only check that ours is gone.
    let seen = String::from_utf8(read_to_eof(&output)).unwrap();
    assert!(seen.ends_with("|this"), "{seen:?}");
    assert!(!seen.contains(&std::env::var("PATH").unwrap()), "{seen:?}");
    assert!(pty.wait().unwrap().success());
}

#[test]
fn missing_cwd_is_an_error() {
    let err = Pty::spawn(PtyCommand::new("true").cwd("/nonexistent/baud-pty-test")).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn missing_program_is_an_error() {
    assert!(Pty::spawn(&PtyCommand::new("baud-pty-test-no-such-program")).is_err());
}

#[test]
fn login_shell_runs_shell_as_login() {
    // `$0` of a login shell starts with `-`.
    let (mut pty, output) = Pty::spawn(PtyCommand::login_shell().env("SHELL", "/bin/sh")).unwrap();
    pty.write_all(b"echo \"argv0=[$0]\"; exit 3\n").unwrap();
    read_until(&output, "argv0=[-sh]");
    assert_eq!(pty.wait().unwrap().code(), Some(3));
}

#[test]
fn login_shell_rejects_arguments() {
    let err = Pty::spawn(PtyCommand::login_shell().arg("-c")).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn notify_runs_when_output_arrives_and_at_eof() {
    let (mut pty, output) = Pty::spawn(&sh("read _; printf done")).unwrap();
    let (tx, rx) = mpsc::channel();
    output.set_notify(move || {
        let _ = tx.send(());
    });
    // Nothing buffered yet, so no call until the program prints.
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    // Input through a second handle, from another thread.
    let input = pty.input().unwrap();
    thread::spawn(move || input.write_all(b"\n").unwrap())
        .join()
        .unwrap();
    let mut seen = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    while !output.is_eof() {
        let left = deadline.saturating_duration_since(Instant::now());
        rx.recv_timeout(left).expect("no notify");
        while let Ok(bytes) = output.try_recv() {
            seen.extend_from_slice(&bytes);
        }
    }
    assert!(
        contains(&seen, b"done"),
        "{:?}",
        String::from_utf8_lossy(&seen)
    );
    assert!(pty.wait().unwrap().success());
}

#[test]
fn notify_set_after_eof_runs_at_once() {
    let (mut pty, output) = Pty::spawn(PtyCommand::new("echo").arg("hi")).unwrap();
    read_to_eof(&output);
    let (tx, rx) = mpsc::channel();
    output.set_notify(move || {
        let _ = tx.send(());
    });
    // On the calling thread, before `set_notify` returns.
    assert!(rx.try_recv().is_ok());
    assert!(pty.wait().unwrap().success());
}

#[test]
fn a_blocked_input_write_can_be_cancelled() {
    // `sleep` never reads, so once the PTY's input queue is full a write
    // waits for good, unless it is cancelled. Raw mode, because in canonical
    // mode the kernel discards input past a full line instead of pushing
    // back. The program stays alive throughout, so nothing but the cancel
    // can end the write.
    let (mut pty, output) = Pty::spawn(&sh("stty raw -echo; echo ready; exec sleep 100")).unwrap();
    read_until(&output, "ready");
    let input = pty.input().unwrap();
    let canceller = input.canceller();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(input.write_all(&vec![b'x'; 1024 * 1024]));
    });
    // Still blocked after a while.
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    canceller.cancel();
    let err = rx
        .recv_timeout(TIMEOUT)
        .expect("write not cancelled")
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    assert!(pty.try_wait().unwrap().is_none(), "sleep exited");
    // The Pty's own (uncancellable) writes still work on the shared,
    // now non-blocking, master.
    let (mut cat, output) = Pty::spawn(&PtyCommand::new("cat")).unwrap();
    let paste = vec![b'y'; 256 * 1024];
    let reader = thread::spawn(move || read_until(&output, "END").len());
    // Canonical mode caps a line at 4096 bytes, so write it in lines.
    for line in paste.chunks(1023) {
        cat.write_all(line).unwrap();
        cat.write_all(b"\n").unwrap();
    }
    cat.write_all(b"END\n").unwrap();
    assert!(reader.join().unwrap() > paste.len());
    cat.kill().unwrap();
}
