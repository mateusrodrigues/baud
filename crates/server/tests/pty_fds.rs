//! Checks that spawning and dropping PTYs leaks no fds or threads. This is
//! its own test binary, with a single test, so nothing else opens fds or
//! starts threads in the process while it counts them.

#![cfg(target_os = "linux")]

use std::fs;
use std::time::Duration;

use baud_server::pty::{Pty, PtyCommand};

fn open_fds() -> usize {
    fs::read_dir("/proc/self/fd").unwrap().count()
}

fn threads() -> usize {
    fs::read_dir("/proc/self/task").unwrap().count()
}

#[test]
fn spawn_and_drop_leak_no_fds_or_threads() {
    let fds = open_fds();
    let threads_before = threads();

    for _ in 0..20 {
        // Runs to EOF and exit on its own.
        let (mut pty, output) = Pty::spawn(PtyCommand::new("echo").arg("x")).unwrap();
        output.for_each(drop);
        pty.wait().unwrap();
        drop(pty);

        // Still running at drop.
        let mut cmd = PtyCommand::new("sleep");
        cmd.arg("1000");
        let (pty, output) = Pty::spawn(&cmd).unwrap();
        drop(pty);
        drop(output);
    }

    // Reader threads are joined in drop, but give the kernel a moment to
    // drop finished tasks from /proc.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(open_fds(), fds);
    assert_eq!(threads(), threads_before);
}
