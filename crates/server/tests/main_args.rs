//! The `baud-server` binary's argument handling.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A scratch home, removed on drop.
struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn bad_arguments_create_nothing() {
    let home = Home(std::env::temp_dir().join(format!("baud-server-args-{}", std::process::id())));
    std::fs::create_dir(&home.0).unwrap();
    for args in [
        &["--name", ".hidden"][..],
        &["--state-dir", "relative"],
        &["--quic-listen", "not-an-address"],
        &["--quic-listen", "localhost:19200"],
        &["--authorized-devices", "/devices"],
        &["--quic", "--authorized-devices", "relative"],
        &["--resume-rules", "relative"],
        &["--resume-rules", "/resume.toml", "--no-resume"],
        &["--resume-key-file", "--no-resume"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_baud-server"))
            .args(args)
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("XDG_STATE_HOME")
            .env("HOME", &home.0)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        // Not even the state-directory fallback for the socket.
        let left: Vec<_> = std::fs::read_dir(&home.0).unwrap().collect();
        assert!(left.is_empty(), "{args:?} left {left:?}");
    }
}

/// A home with a runtime directory, for a server that gets as far as
/// looking at them.
fn home_with_run(name: &str) -> Home {
    let home = Home(std::env::temp_dir().join(format!("{name}-{}", std::process::id())));
    // 0700 whatever the umask: the listener refuses a runtime directory
    // others could write to.
    let mut dirs = std::fs::DirBuilder::new();
    dirs.mode(0o700);
    dirs.create(&home.0).unwrap();
    // An explicit runtime directory must exist.
    dirs.create(home.0.join("run")).unwrap();
    home
}

/// A server on a free port, killed on drop.
struct Server(Child);

impl Server {
    fn start(home: &Home, args: &[&str]) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_baud-server"))
            .args(["--quic-listen", "127.0.0.1:0"])
            .args(args)
            // The journal key in a file: tests never touch the user's
            // keystore.
            .arg("--resume-key-file")
            .arg("--runtime-dir")
            .arg(home.0.join("run"))
            .arg("--state-dir")
            .arg(home.0.join("state"))
            .env("HOME", &home.0)
            .env_remove("XDG_CONFIG_HOME")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }

    /// Waits for it to refuse to start, and returns what it said. One that
    /// starts would run forever.
    fn refusal(mut self) -> String {
        let start = Instant::now();
        let status = loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                break status;
            }
            assert!(start.elapsed() < Duration::from_secs(30), "it started");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!status.success());
        let mut stderr = String::new();
        let mut pipe = self.0.stderr.take().unwrap();
        pipe.read_to_string(&mut stderr).unwrap();
        stderr
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `--quic` is refused as root, before anything is created; `--quic` with
/// an authorized_devices file that was named but isn't there doesn't start.
#[test]
fn quic_refusals() {
    let home = home_with_run("baud-server-quic");
    if rustix::process::geteuid().is_root() {
        let stderr = Server::start(&home, &[]).refusal();
        assert!(stderr.contains("as root"), "{stderr}");
        let left: Vec<_> = std::fs::read_dir(&home.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["run"], "nothing but the runtime directory");
        assert_eq!(std::fs::read_dir(home.0.join("run")).unwrap().count(), 0);
    } else {
        let missing = home.0.join("devices");
        let args = ["--authorized-devices", missing.to_str().unwrap()];
        let stderr = Server::start(&home, &args).refusal();
        assert!(
            stderr.contains("cannot load the trusted devices"),
            "{stderr}"
        );
        assert!(!missing.exists());
    }
}

/// With no file named, a missing authorized_devices is created empty, so
/// that the first device can pair.
#[test]
fn quic_creates_the_usual_authorized_devices() {
    if rustix::process::geteuid().is_root() {
        return; // Refused (see `quic_refusals`).
    }
    let home = home_with_run("baud-server-devices");
    let mut server = Server::start(&home, &[]);
    // It says so once it has, and ends the stream if it fails.
    let stderr = BufReader::new(server.0.stderr.take().unwrap());
    let said: Vec<_> = stderr
        .lines()
        .map(Result::unwrap)
        .take_while(|line| !line.contains("which trusts no device yet"))
        .collect();
    let file = home.0.join(".config/baud/authorized_devices");
    let meta = std::fs::metadata(&file).unwrap_or_else(|e| panic!("{e}: {said:?}"));
    assert_eq!(meta.len(), 0);
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
}
