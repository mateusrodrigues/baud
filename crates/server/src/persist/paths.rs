//! Where a server keeps its state.
//!
//! Each server has its own directory, `servers/<id>` under the state
//! directory:
//!
//! | Platform | State directory |
//! |---|---|
//! | Linux, FreeBSD and other Unix | `$XDG_STATE_HOME/baud`, else `~/.local/state/baud` |
//! | macOS | `~/Library/Application Support/baud` |
//! | Windows | `%LocalAppData%\baud` |
//! | Shared (system) server on Unix | [`SHARED_STATE_DIR`] |
//!
//! Directories are created 0700 and files 0600 (see [`Store`](super::Store)).

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

const APP_DIR: &str = "baud";

/// State directory of a shared server run by the system.
#[cfg(unix)]
pub const SHARED_STATE_DIR: &str = "/var/lib/baud";

/// The per-user state directory, or `None` if the environment doesn't say
/// where home is.
pub fn state_dir() -> Option<PathBuf> {
    state_dir_from(|key| std::env::var_os(key))
}

/// [`state_dir`] with the environment passed in, for tests.
fn state_dir_from(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    // Relative or empty values are invalid and ignored, as the XDG base
    // directory spec asks; the same rule applies to HOME and LOCALAPPDATA.
    let absolute = |key: &str| env(key).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = if cfg!(windows) {
        absolute("LOCALAPPDATA")?
    } else if cfg!(target_os = "macos") {
        absolute("HOME")?.join("Library/Application Support")
    } else {
        absolute("XDG_STATE_HOME").or_else(|| Some(absolute("HOME")?.join(".local/state")))?
    };
    Some(base.join(APP_DIR))
}

/// The directory for server `server_id` under `state_dir`.
pub fn server_dir(state_dir: &Path, server_id: &str) -> Result<PathBuf, InvalidServerId> {
    let valid = !server_id.is_empty()
        && server_id.len() <= 64
        && server_id != "."
        && server_id != ".."
        && server_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !valid {
        return Err(InvalidServerId(server_id.to_owned()));
    }
    Ok(state_dir.join("servers").join(server_id))
}

/// A server ID that can't be a single directory name. IDs are 1 to 64 ASCII
/// letters, digits, `-`, `_` and `.`, and not `.` or `..`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidServerId(pub String);

impl fmt::Display for InvalidServerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid server ID {:?}", self.0)
    }
}

impl std::error::Error for InvalidServerId {}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn xdg_state_home_then_home() {
        let dir = state_dir_from(env(&[("XDG_STATE_HOME", "/x/state"), ("HOME", "/home/u")]));
        assert_eq!(dir, Some(PathBuf::from("/x/state/baud")));
        let dir = state_dir_from(env(&[("XDG_STATE_HOME", "rel"), ("HOME", "/home/u")]));
        assert_eq!(dir, Some(PathBuf::from("/home/u/.local/state/baud")));
        let dir = state_dir_from(env(&[("XDG_STATE_HOME", ""), ("HOME", "/home/u")]));
        assert_eq!(dir, Some(PathBuf::from("/home/u/.local/state/baud")));
        assert_eq!(state_dir_from(env(&[])), None);
        assert_eq!(state_dir_from(env(&[("HOME", "home")])), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn application_support_under_home() {
        let dir = state_dir_from(env(&[("HOME", "/Users/u"), ("XDG_STATE_HOME", "/x")]));
        assert_eq!(
            dir,
            Some(PathBuf::from("/Users/u/Library/Application Support/baud"))
        );
        assert_eq!(state_dir_from(env(&[("HOME", "rel")])), None);
    }

    #[cfg(windows)]
    #[test]
    fn local_app_data() {
        let dir = state_dir_from(env(&[("LOCALAPPDATA", r"C:\Users\u\AppData\Local")]));
        assert_eq!(dir, Some(PathBuf::from(r"C:\Users\u\AppData\Local\baud")));
        assert_eq!(state_dir_from(env(&[("LOCALAPPDATA", "rel")])), None);
    }

    #[test]
    fn server_ids_are_one_path_component() {
        let base = Path::new("/s");
        assert_eq!(
            server_dir(base, "default").unwrap(),
            Path::new("/s/servers/default")
        );
        assert!(server_dir(base, "work-1.local_x").is_ok());
        for bad in ["", ".", "..", "a/b", "a\\b", "x y", &"a".repeat(65)] {
            assert!(server_dir(base, bad).is_err(), "{bad:?}");
        }
    }
}
