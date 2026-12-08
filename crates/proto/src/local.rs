//! Where a local client finds a server's Unix socket.
//!
//! A server named `NAME` listens on `<runtime dir>/baud/NAME.sock`, where
//! the runtime directory is `$XDG_RUNTIME_DIR` unless the server was told
//! otherwise. The server and every local client (the `baud` CLI, the native
//! shells) build the path with [`socket_path`], so the two can't drift
//! apart. This is only the path: the server's listener does the safety
//! checks on the directory, and a client checks the server's uid once
//! connected.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The directory made inside the runtime directory for every server's
/// socket.
pub const DIR_NAME: &str = "baud";

/// The server name used when none is given: the socket is `default.sock`.
pub const DEFAULT_SERVER: &str = "default";

/// The environment variable naming the runtime directory.
pub const RUNTIME_DIR_VAR: &str = "XDG_RUNTIME_DIR";

/// The runtime directory from the value of [`RUNTIME_DIR_VAR`], if it is
/// set to an absolute path. An empty or relative value counts as unset, as
/// the XDG Base Directory spec asks.
pub fn runtime_dir_from(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|d| d.is_absolute())
}

/// The runtime directory from the environment, as [`runtime_dir_from`]
/// reads it.
pub fn runtime_dir_from_env() -> Option<PathBuf> {
    runtime_dir_from(std::env::var_os(RUNTIME_DIR_VAR))
}

/// Whether `name` can name a server: 1 to 64 ASCII letters, digits, `-`,
/// `_` and `.`, not starting with a dot. The name is both the socket's file
/// name and the server's state directory, and this is the rule that keeps
/// both a single plain directory entry.
pub fn is_valid_server_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The socket of the server named `name` under `runtime_dir`:
/// `<runtime_dir>/baud/<name>.sock`.
pub fn socket_path(runtime_dir: &Path, name: &str) -> PathBuf {
    runtime_dir.join(DIR_NAME).join(format!("{name}.sock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_dir_must_be_absolute() {
        assert_eq!(runtime_dir_from(None), None);
        assert_eq!(runtime_dir_from(Some("".into())), None);
        assert_eq!(runtime_dir_from(Some("run/user/1000".into())), None);
        assert_eq!(
            runtime_dir_from(Some("/run/user/1000".into())),
            Some(PathBuf::from("/run/user/1000"))
        );
    }

    #[test]
    fn socket_path_is_under_baud() {
        assert_eq!(
            socket_path(Path::new("/run/user/1000"), DEFAULT_SERVER),
            Path::new("/run/user/1000/baud/default.sock")
        );
    }

    #[test]
    fn server_names() {
        for ok in ["default", "a", "work-2", "x_y.z", "_", &"a".repeat(64)] {
            assert!(is_valid_server_name(ok), "{ok:?}");
        }
        for bad in ["", ".", "..", ".hidden", "a/b", "a b", "é", &"a".repeat(65)] {
            assert!(!is_valid_server_name(bad), "{bad:?}");
        }
    }
}
