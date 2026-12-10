//! Where a local client finds a server's Unix socket.
//!
//! A server named `NAME` listens on `<runtime dir>/baud/NAME.sock`, where
//! the runtime directory is `$XDG_RUNTIME_DIR` unless the server was told
//! otherwise. macOS and FreeBSD have no per-user runtime directory, so when
//! `$XDG_RUNTIME_DIR` is unset there, the runtime directory is `run` in the
//! user's state directory ([`fallback_runtime_dir`]). The server and every
//! local client (the `baud` CLI, the native shells) find the directory with
//! [`default_runtime_dir`] and build the path with [`socket_path`], so the
//! two can't drift apart. This is only the path: the server's listener does
//! the safety checks on the directory, and a client checks the server's uid
//! once connected.
//!
//! | Platform | State directory |
//! |---|---|
//! | Linux, FreeBSD and other Unix | `$XDG_STATE_HOME/baud`, else `~/.local/state/baud` |
//! | macOS | `~/Library/Application Support/baud` |
//! | Windows | `%LocalAppData%\baud` |

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The directory made inside the runtime directory for every server's
/// socket.
pub const DIR_NAME: &str = "baud";

/// The server name used when none is given: the socket is `default.sock`.
pub const DEFAULT_SERVER: &str = "default";

/// The environment variable naming the runtime directory.
pub const RUNTIME_DIR_VAR: &str = "XDG_RUNTIME_DIR";

/// The directory made inside the state directory for every server's socket
/// when there is no `$XDG_RUNTIME_DIR` (see [`fallback_runtime_dir`]).
pub const FALLBACK_RUNTIME_DIR_NAME: &str = "run";

/// Whether this platform falls back to [`fallback_runtime_dir`] when
/// `$XDG_RUNTIME_DIR` is unset: macOS and FreeBSD, which have no per-user
/// runtime directory. Linux has one (`/run/user/<uid>`), so a missing
/// `$XDG_RUNTIME_DIR` there is an error rather than a reason to guess.
pub const HAS_RUNTIME_DIR_FALLBACK: bool = cfg!(any(target_os = "macos", target_os = "freebsd"));

/// The name of the app's directory inside the platform's state directory.
const APP_DIR: &str = "baud";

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

/// The runtime directory to use when none is given: `$XDG_RUNTIME_DIR`,
/// else [`fallback_runtime_dir`] on platforms that have one
/// ([`HAS_RUNTIME_DIR_FALLBACK`]). `None` means the caller has to be told
/// where it is.
pub fn default_runtime_dir() -> Option<PathBuf> {
    default_runtime_dir_from(|key| std::env::var_os(key))
}

/// [`default_runtime_dir`] with the environment passed in, for tests.
pub fn default_runtime_dir_from(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    runtime_dir_from(env(RUNTIME_DIR_VAR)).or_else(|| {
        if HAS_RUNTIME_DIR_FALLBACK {
            fallback_runtime_dir_from(&env)
        } else {
            None
        }
    })
}

/// `<state dir>/run`, the runtime directory on platforms without
/// `$XDG_RUNTIME_DIR`, whether or not this platform uses it. It is always
/// under the default state directory, never one a server was given with an
/// option, since clients can't know about that. `None` if the environment
/// doesn't say where home is.
pub fn fallback_runtime_dir() -> Option<PathBuf> {
    fallback_runtime_dir_from(|key| std::env::var_os(key))
}

fn fallback_runtime_dir_from(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    state_dir_from(env).map(|d| d.join(FALLBACK_RUNTIME_DIR_NAME))
}

/// The per-user state directory (see the table above), or `None` if the
/// environment doesn't say where home is.
pub fn state_dir() -> Option<PathBuf> {
    state_dir_from(|key| std::env::var_os(key))
}

/// [`state_dir`] with the environment passed in, for tests.
pub fn state_dir_from(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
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
    fn xdg_runtime_dir_wins() {
        let dir = default_runtime_dir_from(env(&[
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("HOME", "/home/u"),
            ("LOCALAPPDATA", "/l"),
        ]));
        assert_eq!(dir, Some(PathBuf::from("/run/user/1000")));
    }

    #[test]
    fn fallback_only_where_there_is_no_runtime_dir() {
        let vars = [
            ("XDG_RUNTIME_DIR", "relative"),
            ("HOME", "/home/u"),
            ("LOCALAPPDATA", "/l"),
        ];
        let fallback = fallback_runtime_dir_from(env(&vars)).unwrap();
        assert!(fallback.ends_with("baud/run"), "{}", fallback.display());
        let dir = default_runtime_dir_from(env(&vars));
        if HAS_RUNTIME_DIR_FALLBACK {
            assert_eq!(dir, Some(fallback));
        } else {
            assert_eq!(dir, None);
        }
        // Nowhere to fall back to without a home.
        assert_eq!(default_runtime_dir_from(env(&[])), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_falls_back_to_application_support() {
        assert_eq!(
            default_runtime_dir_from(env(&[("HOME", "/Users/u")])),
            Some(PathBuf::from(
                "/Users/u/Library/Application Support/baud/run"
            ))
        );
    }

    #[cfg(target_os = "freebsd")]
    #[test]
    fn freebsd_falls_back_to_the_state_dir() {
        assert_eq!(
            default_runtime_dir_from(env(&[("HOME", "/home/u")])),
            Some(PathBuf::from("/home/u/.local/state/baud/run"))
        );
        assert_eq!(
            default_runtime_dir_from(env(&[("HOME", "/home/u"), ("XDG_STATE_HOME", "/s")])),
            Some(PathBuf::from("/s/baud/run"))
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
