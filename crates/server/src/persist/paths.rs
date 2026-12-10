//! Where a server keeps its state.
//!
//! Each server has its own directory, `servers/<id>` under the state
//! directory:
//!
//! | Platform | State directory |
//! |---|---|
//! | Linux, FreeBSD and other Unix | `$XDG_STATE_HOME/baud/hosts/<machine key>`, else `~/.local/state/baud/hosts/<machine key>` |
//! | macOS | `~/Library/Application Support/baud/hosts/<machine key>` |
//! | Windows | `%LocalAppData%\baud` |
//! | Shared (system) server on Unix | [`SHARED_STATE_DIR`] |
//!
//! A per-user state directory lives in the home directory, which may be
//! shared between machines over NFS, so it is keyed by machine
//! ([`baud_proto::local::machine_key`]): two hosts sharing a home each get
//! their own servers instead of writing one snapshot. The rules are in
//! [`baud_proto::local`], which clients use to find the socket when it
//! falls back to the same directory. `%LocalAppData%` is never roamed and
//! `/var/lib` is local, so neither is keyed.
//!
//! Directories are created 0700 and files 0600 (see [`Store`](super::Store)).

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use baud_proto::local;

/// State directory of a shared server run by the system.
#[cfg(unix)]
pub const SHARED_STATE_DIR: &str = "/var/lib/baud";

/// The per-user state directory for this machine, or `None` if the
/// environment doesn't say where home is or the machine has neither an ID
/// nor a host name.
pub fn state_dir() -> Option<PathBuf> {
    state_dir_from(|key| std::env::var_os(key), local::machine_key)
}

/// [`state_dir`] with the environment and the machine key passed in, for
/// tests.
fn state_dir_from(
    env: impl Fn(&str) -> Option<OsString>,
    machine_key: impl FnOnce() -> Option<String>,
) -> Option<PathBuf> {
    let base = local::state_base_from(&env)?;
    if cfg!(windows) {
        return Some(base);
    }
    Some(local::host_dir(&base, &machine_key()?))
}

/// Makes sure the runtime directory `dir` exists before the listener binds
/// in it. Only the state-directory fallback is created here, with every
/// directory this makes mode 0700 and `dir` itself set to 0700; the others
/// (`$XDG_RUNTIME_DIR`, `/run/user/<uid>`) belong to the session manager and
/// are used as they are. The listener then checks owner, mode and every
/// parent of whatever it finds, as it does for any runtime directory.
#[cfg(unix)]
pub fn create_runtime_dir(dir: &local::RuntimeDir) -> std::io::Result<()> {
    match dir.source {
        local::RuntimeDirSource::StateDir => super::file::ensure_private_dir(&dir.path),
        local::RuntimeDirSource::Env | local::RuntimeDirSource::RunUser => Ok(()),
    }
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

    fn key() -> Option<String> {
        Some("0123456789abcdef".into())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn xdg_state_home_then_home_keyed_by_machine() {
        let dir = |vars: &[(&str, &str)]| state_dir_from(env(vars), key);
        let home = ("HOME", "/home/u");
        assert_eq!(
            dir(&[("XDG_STATE_HOME", "/x/state"), home]),
            Some(PathBuf::from("/x/state/baud/hosts/0123456789abcdef"))
        );
        let fallback = Some(PathBuf::from(
            "/home/u/.local/state/baud/hosts/0123456789abcdef",
        ));
        assert_eq!(dir(&[("XDG_STATE_HOME", "rel"), home]), fallback);
        assert_eq!(dir(&[("XDG_STATE_HOME", ""), home]), fallback);
        assert_eq!(dir(&[]), None);
        assert_eq!(dir(&[("HOME", "home")]), None);
        // No machine key, no per-user state: never an unkeyed directory
        // another host could be writing too.
        assert_eq!(state_dir_from(env(&[home]), || None), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn application_support_under_home() {
        let dir = state_dir_from(env(&[("HOME", "/Users/u"), ("XDG_STATE_HOME", "/x")]), key);
        assert_eq!(
            dir,
            Some(PathBuf::from(
                "/Users/u/Library/Application Support/baud/hosts/0123456789abcdef"
            ))
        );
        assert_eq!(state_dir_from(env(&[("HOME", "rel")]), key), None);
    }

    #[cfg(windows)]
    #[test]
    fn local_app_data() {
        let dir = state_dir_from(
            env(&[("LOCALAPPDATA", r"C:\Users\u\AppData\Local")]),
            || None,
        );
        assert_eq!(dir, Some(PathBuf::from(r"C:\Users\u\AppData\Local\baud")));
        assert_eq!(state_dir_from(env(&[("LOCALAPPDATA", "rel")]), key), None);
    }

    #[cfg(unix)]
    #[test]
    fn creates_only_the_state_dir_fallback() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("baud-paths-{}", std::process::id()));
        let run = local::state_runtime_dir(&tmp.join("baud"), || Some("k".into())).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        let other = local::RuntimeDir {
            path: run.clone(),
            source: local::RuntimeDirSource::Env,
        };
        create_runtime_dir(&other).unwrap();
        assert!(!tmp.exists(), "$XDG_RUNTIME_DIR is never created");

        let fallback = local::RuntimeDir {
            path: run.clone(),
            source: local::RuntimeDirSource::StateDir,
        };
        create_runtime_dir(&fallback).unwrap();
        for dir in [&run, run.parent().unwrap(), &tmp.join("baud")] {
            assert_eq!(mode(dir), 0o700, "{}", dir.display());
        }
        // A loosened directory is tightened again on the next start.
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_runtime_dir(&fallback).unwrap();
        assert_eq!(mode(&run), 0o700);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn two_machines_sharing_a_home_get_two_directories() {
        let home = env(&[("HOME", "/home/u")]);
        let a = state_dir_from(&home, || Some(local::machine_key_from("aaaaaaaa"))).unwrap();
        let b = state_dir_from(&home, || Some(local::machine_key_from("bbbbbbbb"))).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.parent(), b.parent());
        assert_ne!(
            server_dir(&a, "default").unwrap(),
            server_dir(&b, "default").unwrap()
        );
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
