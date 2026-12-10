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
    for args in [&["--name", ".hidden"][..], &["--state-dir", "relative"]] {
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
