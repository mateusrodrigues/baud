//! The `baud-server` binary's argument handling.

#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;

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

/// `--quic` is refused as root, before anything is created; `--quic` with
/// a missing authorized_devices file doesn't start.
#[test]
fn quic_refusals() {
    let home = Home(std::env::temp_dir().join(format!("baud-server-quic-{}", std::process::id())));
    // 0700 whatever the umask: the listener refuses a runtime directory
    // others could write to.
    let mut dirs = std::fs::DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(&mut dirs, 0o700);
    dirs.create(&home.0).unwrap();
    // An explicit runtime directory must exist.
    dirs.create(home.0.join("run")).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_baud-server"))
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
            .output()
            .unwrap()
    };
    let root = rustix::process::geteuid().is_root();
    let out = run(&["--quic-listen", "127.0.0.1:0"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    if root {
        assert!(stderr.contains("as root"), "{stderr}");
        let left: Vec<_> = std::fs::read_dir(&home.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["run"], "nothing but the runtime directory");
        assert_eq!(std::fs::read_dir(home.0.join("run")).unwrap().count(), 0);
    } else {
        assert!(stderr.contains("authorized_devices"), "{stderr}");
    }
}
