//! Where a local client finds a server's Unix socket, and where a server
//! keeps its per-user state.
//!
//! A server named `NAME` listens on `<runtime dir>/baud/NAME.sock`. The
//! server and every local client (the `baud` CLI, the native shells) find
//! the runtime directory with [`runtime_dir`] and build the path with
//! [`socket_path`], so the two can't drift apart. The runtime directory is
//! the first of:
//!
//! 1. `$XDG_RUNTIME_DIR`, if it is set to an absolute path
//!    ([`RuntimeDirSource::Env`]).
//! 2. `/run/user/<uid>`, if it is a directory owned by the caller's uid
//!    that nobody else can write to: logind makes it even when the
//!    variable didn't reach this process (`su`, some SSH and cron setups)
//!    ([`RuntimeDirSource::RunUser`]).
//! 3. A directory under the per-user state directory
//!    ([`RuntimeDirSource::StateDir`], see [`state_runtime_dir`]):
//!    `<state dir>/hosts/<machine key>/run`, or on macOS
//!    `~/Library/Application Support/baud/run`. This covers containers and
//!    systems without logind, FreeBSD and macOS among them. It is never
//!    under `/tmp`, so another user can't squat or race for it.
//!
//! Per-user state is keyed by machine too: `<state dir>/hosts/<machine
//! key>` (see [`host_dir`]). The state directory is usually in the home
//! directory, and a home shared over NFS would otherwise have two hosts'
//! servers writing the same snapshot and binding the same socket. The
//! machine key is a hash of the machine ID ([`machine_key`]), so the ID
//! itself isn't written into a shared home.
//!
//! macOS's runtime directory is the exception: it isn't keyed. Its state
//! base is already long, and `sockaddr_un` holds 103 bytes there, so the
//! key would leave room for usernames of only 18 characters; without it the
//! socket fits usernames of about 41. Mac homes are rarely shared over NFS,
//! and the launchd agent (`packaging/launchd`) uses the same directory.
//!
//! This is only the path: the server creates the fallback directory and
//! its listener does the safety checks on it, and a client checks the
//! server's uid once connected.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The directory made inside the runtime directory for every server's
/// socket.
pub const DIR_NAME: &str = "baud";

/// The server name used when none is given: the socket is `default.sock`.
pub const DEFAULT_SERVER: &str = "default";

/// The environment variable naming the runtime directory.
pub const RUNTIME_DIR_VAR: &str = "XDG_RUNTIME_DIR";

/// The directory, under the state directory, that holds one directory per
/// machine.
pub const HOSTS_DIR: &str = "hosts";

/// The fallback runtime directory's name: inside a machine's directory, or
/// on macOS inside the state directory.
pub const RUN_DIR: &str = "run";

/// The app's directory under the platform's state base.
const APP_DIR: &str = "baud";

/// Files that hold the machine ID, tried in order. systemd's, then D-Bus's
/// (older or systemd-free Linux systems), then FreeBSD's host UUID. (Some
/// Linux systems have a binary 4-byte `/etc/hostid`; it is too short to
/// pass [`normalize_machine_id`], so it is skipped.)
pub const MACHINE_ID_FILES: &[&str] =
    &["/etc/machine-id", "/var/lib/dbus/machine-id", "/etc/hostid"];

/// The runtime directory from the value of [`RUNTIME_DIR_VAR`], if it is
/// set to an absolute path. An empty or relative value counts as unset, as
/// the XDG Base Directory spec asks.
pub fn runtime_dir_from(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|d| d.is_absolute())
}

/// The runtime directory from the environment, as [`runtime_dir_from`]
/// reads it. This is only the first step of [`runtime_dir`].
pub fn runtime_dir_from_env() -> Option<PathBuf> {
    runtime_dir_from(std::env::var_os(RUNTIME_DIR_VAR))
}

/// Which step of the chain in the [module docs](self) found the runtime
/// directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeDirSource {
    /// `$XDG_RUNTIME_DIR`.
    Env,
    /// `/run/user/<uid>`, which exists and is safe.
    RunUser,
    /// The directory under the state directory ([`state_runtime_dir`]),
    /// which may not exist yet: the server creates it (mode 0700) before
    /// binding.
    StateDir,
}

/// A runtime directory and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeDir {
    pub path: PathBuf,
    pub source: RuntimeDirSource,
}

/// What [`resolve_runtime_dir`] needs to know about the system. [`runtime_dir`]
/// fills it from the real one; tests pass their own.
pub struct System<'a> {
    /// Reads an environment variable.
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// Whether this path is a directory owned by the caller that nobody else
    /// can write to.
    pub is_private_dir: &'a dyn Fn(&Path) -> bool,
    /// The caller's effective uid.
    pub uid: u32,
    /// The machine key ([`machine_key`]), asked for only when needed.
    pub machine_key: &'a dyn Fn() -> Option<String>,
}

/// The runtime directory, by the chain in the [module docs](self), on the
/// system described by `sys`. `None` if `$XDG_RUNTIME_DIR` and
/// `/run/user/<uid>` are unusable and the state directory (or, except on
/// macOS, the machine key) can't be found either.
pub fn resolve_runtime_dir(sys: &System<'_>) -> Option<RuntimeDir> {
    if let Some(path) = runtime_dir_from((sys.env)(RUNTIME_DIR_VAR)) {
        return Some(RuntimeDir {
            path,
            source: RuntimeDirSource::Env,
        });
    }
    // macOS has no /run; skip the probe so a stray directory can't change
    // where a Mac looks.
    if !cfg!(target_os = "macos") {
        let run_user = PathBuf::from(format!("/run/user/{}", sys.uid));
        if (sys.is_private_dir)(&run_user) {
            return Some(RuntimeDir {
                path: run_user,
                source: RuntimeDirSource::RunUser,
            });
        }
    }
    let base = state_base_from(sys.env)?;
    Some(RuntimeDir {
        path: state_runtime_dir(&base, sys.machine_key)?,
        source: RuntimeDirSource::StateDir,
    })
}

/// The runtime directory for this process, by the chain in the
/// [module docs](self).
#[cfg(unix)]
pub fn runtime_dir() -> Option<RuntimeDir> {
    let uid = rustix::process::geteuid().as_raw();
    resolve_runtime_dir(&System {
        env: &|key| std::env::var_os(key),
        is_private_dir: &|path| is_private_dir(path, uid),
        uid,
        machine_key: &machine_key,
    })
}

/// Whether `path` is a directory (after following symlinks, as the server
/// will) owned by `uid`, with no group or other write bit.
#[cfg(unix)]
pub fn is_private_dir(path: &Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0)
}

/// The runtime directory under the state directory `base`, the last step of
/// the chain in the [module docs](self): `<base>/hosts/<machine key>/run`,
/// or `<base>/run` on macOS, where it isn't keyed by machine (see the module
/// docs for why). The machine key is asked for only where it is used.
pub fn state_runtime_dir(
    base: &Path,
    machine_key: impl FnOnce() -> Option<String>,
) -> Option<PathBuf> {
    state_runtime_dir_on(cfg!(target_os = "macos"), base, machine_key)
}

/// [`state_runtime_dir`] as on macOS or not, so both are tested everywhere.
fn state_runtime_dir_on(
    macos: bool,
    base: &Path,
    machine_key: impl FnOnce() -> Option<String>,
) -> Option<PathBuf> {
    if macos {
        Some(base.join(RUN_DIR))
    } else {
        Some(host_dir(base, &machine_key()?).join(RUN_DIR))
    }
}

/// The per-user state directory before it is keyed by machine:
/// `$XDG_STATE_HOME/baud`, else `~/.local/state/baud` on Linux, FreeBSD and
/// other Unix; `~/Library/Application Support/baud` on macOS;
/// `%LocalAppData%\baud` on Windows. `None` if the environment doesn't say
/// where home is. Relative or empty values are ignored, as the XDG Base
/// Directory spec asks; the same rule applies to `HOME` and `LOCALAPPDATA`.
pub fn state_base_from(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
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

/// One machine's directory under the state directory `base`:
/// `<base>/hosts/<key>`.
pub fn host_dir(base: &Path, key: &str) -> PathBuf {
    base.join(HOSTS_DIR).join(key)
}

/// This machine's key: [`machine_key_from`] of [`machine_id`].
pub fn machine_key() -> Option<String> {
    machine_id().map(|id| machine_key_from(&id))
}

/// The directory name for the machine whose ID is `id`: the first 64 bits
/// of a SHA-256 of the ID under a Baud-specific prefix, as 16 lowercase hex
/// digits. systemd asks that the machine ID itself not be exposed, and a
/// shared home is readable by every machine that mounts it; the short form
/// also keeps the socket path well within `sockaddr_un`'s limit.
pub fn machine_key_from(id: &str) -> String {
    let digest = Sha256::new()
        .chain_update(b"baud machine key v1\0")
        .chain_update(id.as_bytes())
        .finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// This machine's ID: the first usable [`MACHINE_ID_FILES`] entry, else the
/// hardware UUID on macOS, else the host name (prefixed `host:`). Each is
/// normalized by [`normalize_machine_id`].
pub fn machine_id() -> Option<String> {
    machine_id_from(
        &|path| std::fs::read_to_string(path).ok(),
        platform_id,
        host_name,
    )
}

/// [`machine_id`] with the system passed in, for tests: `read` reads a file,
/// `platform` gives a platform's own ID and `host_name` the host name.
pub fn machine_id_from(
    read: &dyn Fn(&Path) -> Option<String>,
    platform: impl FnOnce() -> Option<String>,
    host_name: impl FnOnce() -> Option<String>,
) -> Option<String> {
    MACHINE_ID_FILES
        .iter()
        .find_map(|file| {
            read(Path::new(file))
                .as_deref()
                .and_then(normalize_machine_id)
        })
        .or_else(|| platform().as_deref().and_then(normalize_machine_id))
        .or_else(|| {
            // A host name is the last resort (a container without
            // /etc/machine-id): it can change, and a changed one starts a
            // fresh state directory. Prefixed so it can never equal an ID.
            let name = host_name()?;
            let name = name.trim();
            (!name.is_empty()).then(|| format!("host:{}", name.to_ascii_lowercase()))
        })
}

/// A machine ID as read from a file: trimmed, lowercase, without hyphens (so
/// a FreeBSD UUID and the same ID in systemd's form agree). `None` for an
/// empty file, systemd's `uninitialized` placeholder (common in container
/// images), all zeros, or anything that isn't hex.
pub fn normalize_machine_id(raw: &str) -> Option<String> {
    let id: String = raw
        .trim()
        .chars()
        .filter(|&c| c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let usable =
        id.len() >= 8 && id.bytes().all(|b| b.is_ascii_hexdigit()) && id.bytes().any(|b| b != b'0');
    usable.then_some(id)
}

/// The hardware UUID from gethostuuid(2).
#[cfg(target_os = "macos")]
fn platform_id() -> Option<String> {
    let mut uuid = [0u8; 16];
    let wait = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    // SAFETY: `uuid` is the 16 bytes gethostuuid writes, and `wait` a valid
    // timespec; both outlive the call.
    let r = unsafe { libc::gethostuuid(uuid.as_mut_ptr(), &wait) };
    (r == 0).then(|| uuid.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(not(target_os = "macos"))]
fn platform_id() -> Option<String> {
    None
}

#[cfg(unix)]
fn host_name() -> Option<String> {
    let uname = rustix::system::uname();
    uname.nodename().to_str().ok().map(str::to_owned)
}

#[cfg(not(unix))]
fn host_name() -> Option<String> {
    None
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
    use std::cell::Cell;

    fn env<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(v))
        }
    }

    const KEY: &str = "0123456789abcdef";

    /// An absolute path on the system the tests run on: `/x/run` has no drive,
    /// so it isn't one on Windows.
    const ABSOLUTE: &str = if cfg!(windows) { r"C:\x\run" } else { "/x/run" };

    /// Resolves with `vars` as the environment and `private` as the only
    /// private directory, and counts how often the machine key was read.
    fn resolve(vars: &[(&str, &str)], private: Option<&str>) -> (Option<RuntimeDir>, u32) {
        let asked = Cell::new(0);
        let env = env(vars);
        let r = resolve_runtime_dir(&System {
            env: &env,
            is_private_dir: &|p| Some(p) == private.map(Path::new),
            uid: 1000,
            machine_key: &|| {
                asked.set(asked.get() + 1);
                Some(KEY.to_owned())
            },
        });
        (r, asked.get())
    }

    #[test]
    fn runtime_dir_must_be_absolute() {
        assert_eq!(runtime_dir_from(None), None);
        assert_eq!(runtime_dir_from(Some("".into())), None);
        assert_eq!(runtime_dir_from(Some("run/user/1000".into())), None);
        assert_eq!(
            runtime_dir_from(Some(ABSOLUTE.into())),
            Some(PathBuf::from(ABSOLUTE))
        );
    }

    #[test]
    fn env_var_comes_first() {
        let (r, asked) = resolve(
            &[("XDG_RUNTIME_DIR", ABSOLUTE), ("HOME", "/home/u")],
            Some("/run/user/1000"),
        );
        assert_eq!(
            r,
            Some(RuntimeDir {
                path: ABSOLUTE.into(),
                source: RuntimeDirSource::Env
            })
        );
        assert_eq!(asked, 0, "the machine key is read only when needed");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn run_user_when_the_env_var_is_missing() {
        for vars in [
            &[("HOME", "/home/u")][..],
            &[("XDG_RUNTIME_DIR", ""), ("HOME", "/home/u")],
            &[("XDG_RUNTIME_DIR", "rel"), ("HOME", "/home/u")],
        ] {
            let (r, asked) = resolve(vars, Some("/run/user/1000"));
            assert_eq!(
                r,
                Some(RuntimeDir {
                    path: "/run/user/1000".into(),
                    source: RuntimeDirSource::RunUser
                }),
                "{vars:?}"
            );
            assert_eq!(asked, 0);
        }
        // Someone else's (or a missing) /run/user/<uid> is skipped.
        let (r, _) = resolve(&[("HOME", "/home/u")], Some("/run/user/1001"));
        assert_eq!(r.unwrap().source, RuntimeDirSource::StateDir);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn state_dir_keyed_by_machine_without_runtime_dirs() {
        let (r, asked) = resolve(&[("HOME", "/home/u")], None);
        assert_eq!(
            r,
            Some(RuntimeDir {
                path: format!("/home/u/.local/state/baud/hosts/{KEY}/run").into(),
                source: RuntimeDirSource::StateDir
            })
        );
        assert_eq!(asked, 1);
        let (r, _) = resolve(&[("XDG_STATE_HOME", "/s"), ("HOME", "/home/u")], None);
        assert_eq!(
            r.unwrap().path,
            Path::new(&format!("/s/baud/hosts/{KEY}/run"))
        );
        // The socket of a long home still fits sockaddr_un (104 bytes on the
        // BSDs) with room to spare.
        let home = format!("/home/{}", "u".repeat(32));
        let (r, _) = resolve(&[("HOME", &home)], None);
        assert!(
            socket_path(&r.unwrap().path, DEFAULT_SERVER)
                .as_os_str()
                .len()
                < 104
        );
    }

    #[test]
    fn nothing_without_home_or_machine_key() {
        let (r, _) = resolve(&[], None);
        assert_eq!(r, None);
        // Without a machine key, only macOS (whose runtime directory isn't
        // keyed) still has one.
        let env = env(&[("HOME", "/home/u")]);
        let r = resolve_runtime_dir(&System {
            env: &env,
            is_private_dir: &|_| false,
            uid: 1000,
            machine_key: &|| None,
        });
        assert_eq!(r.is_some(), cfg!(target_os = "macos"));
    }

    #[test]
    fn state_runtime_dir_is_keyed_except_on_macos() {
        let base = Path::new("/home/u/.local/state/baud");
        let key = || Some(KEY.to_owned());
        assert_eq!(
            state_runtime_dir_on(false, base, key),
            Some(base.join(format!("hosts/{KEY}/run")))
        );
        assert_eq!(state_runtime_dir_on(false, base, || None), None);

        // macOS: <state base>/run, the launchd agent's directory, and the
        // machine key is never read.
        let base = Path::new("/Users/u/Library/Application Support/baud");
        let never = || -> Option<String> { panic!("macOS doesn't key its runtime directory") };
        assert_eq!(
            state_runtime_dir_on(true, base, never),
            Some(PathBuf::from(
                "/Users/u/Library/Application Support/baud/run"
            ))
        );
    }

    #[test]
    fn macos_socket_fits_usernames_of_41_characters() {
        // sockaddr_un holds 104 bytes on macOS, the last one a NUL.
        let socket = |user: &str| {
            let base = PathBuf::from(format!("/Users/{user}/Library/Application Support/baud"));
            let dir = state_runtime_dir_on(true, &base, || None).unwrap();
            socket_path(&dir, DEFAULT_SERVER).as_os_str().len()
        };
        assert_eq!(socket(&"u".repeat(41)), 103);
        assert!(socket(&"u".repeat(42)) > 103);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_falls_back_to_application_support_run() {
        let (r, asked) = resolve(&[("HOME", "/Users/u")], Some("/run/user/1000"));
        assert_eq!(
            r,
            Some(RuntimeDir {
                path: "/Users/u/Library/Application Support/baud/run".into(),
                source: RuntimeDirSource::StateDir
            })
        );
        assert_eq!(asked, 0, "the machine key is not needed on macOS");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn state_base_xdg_then_home() {
        let base = |vars: &[(&str, &str)]| state_base_from(&env(vars));
        let home = [("HOME", "/home/u")];
        assert_eq!(
            base(&[("XDG_STATE_HOME", "/x/state"), home[0]]),
            Some("/x/state/baud".into())
        );
        let fallback = Some(PathBuf::from("/home/u/.local/state/baud"));
        assert_eq!(base(&[("XDG_STATE_HOME", "rel"), home[0]]), fallback);
        assert_eq!(base(&[("XDG_STATE_HOME", ""), home[0]]), fallback);
        assert_eq!(base(&[]), None);
        assert_eq!(base(&[("HOME", "home")]), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn state_base_in_application_support() {
        let base = state_base_from(&env(&[("HOME", "/Users/u"), ("XDG_STATE_HOME", "/x")]));
        assert_eq!(
            base,
            Some(PathBuf::from("/Users/u/Library/Application Support/baud"))
        );
        assert_eq!(state_base_from(&env(&[("HOME", "rel")])), None);
    }

    /// A file reader that finds only `found` (path, contents).
    fn files(found: &[(&str, &str)]) -> impl Fn(&Path) -> Option<String> + use<> {
        let found: Vec<(PathBuf, String)> = found
            .iter()
            .map(|(f, c)| (PathBuf::from(f), c.to_string()))
            .collect();
        move |p| found.iter().find(|(f, _)| f == p).map(|(_, c)| c.clone())
    }

    #[test]
    fn machine_id_files_in_order() {
        let none = || None;
        let host = || Some("Box-1".to_owned());
        let id = "4c4c4544004d3110804bb4c04f4a4d32";

        let read = files(&[
            ("/etc/machine-id", "4c4c4544004d3110804bb4c04f4a4d32\n"),
            (
                "/var/lib/dbus/machine-id",
                "ffffffffffffffffffffffffffffffff\n",
            ),
        ]);
        assert_eq!(machine_id_from(&read, none, host).as_deref(), Some(id));

        // An image's empty or placeholder machine-id falls through to D-Bus's.
        for etc in [
            "",
            "\n",
            "uninitialized\n",
            "00000000000000000000000000000000\n",
        ] {
            let read = files(&[
                ("/etc/machine-id", etc),
                (
                    "/var/lib/dbus/machine-id",
                    "4c4c4544004d3110804bb4c04f4a4d32",
                ),
            ]);
            assert_eq!(
                machine_id_from(&read, none, host).as_deref(),
                Some(id),
                "{etc:?}"
            );
        }

        // FreeBSD's hostid is a UUID; it normalizes to the same form.
        let read = files(&[("/etc/hostid", "4C4C4544-004D-3110-804B-B4C04F4A4D32\n")]);
        assert_eq!(machine_id_from(&read, none, host).as_deref(), Some(id));

        // Then the platform's own ID, then the host name.
        let read = files(&[]);
        let platform = || Some("4C4C4544-004D-3110-804B-B4C04F4A4D32".to_owned());
        assert_eq!(machine_id_from(&read, platform, host).as_deref(), Some(id));
        assert_eq!(
            machine_id_from(&read, none, host).as_deref(),
            Some("host:box-1")
        );
        assert_eq!(machine_id_from(&read, none, || Some(" ".into())), None);
        assert_eq!(machine_id_from(&read, none, none), None);
    }

    #[test]
    fn machine_keys_are_short_stable_and_distinct() {
        let a = machine_key_from("4c4c4544004d3110804bb4c04f4a4d32");
        assert_eq!(a.len(), 16);
        assert!(a.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(a, machine_key_from("4c4c4544004d3110804bb4c04f4a4d32"));
        assert_ne!(a, machine_key_from("4c4c4544004d3110804bb4c04f4a4d33"));
        // The key doesn't give the ID away.
        assert!(!"4c4c4544004d3110804bb4c04f4a4d32".contains(&a));
        // Pinned, so a change that would move every user's state shows up.
        assert_eq!(a, "e6607ba132a1d0b8");
    }

    #[cfg(unix)]
    #[test]
    fn this_machine_has_a_key() {
        // Every system the tests run on has a machine ID or a host name.
        let key = machine_key().expect("machine key");
        assert_eq!(key.len(), 16);
        assert_eq!(machine_key(), Some(key));
    }

    #[cfg(unix)]
    #[test]
    fn private_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let uid = rustix::process::geteuid().as_raw();
        let dir = std::env::temp_dir().join(format!("baud-proto-local-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let set = |mode| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode));
        set(0o700).unwrap();
        assert!(is_private_dir(&dir, uid));
        assert!(!is_private_dir(&dir, uid + 1));
        set(0o720).unwrap();
        assert!(!is_private_dir(&dir, uid));
        set(0o755).unwrap();
        assert!(is_private_dir(&dir, uid), "readable by others is fine");
        let file = dir.join("f");
        std::fs::write(&file, b"").unwrap();
        assert!(!is_private_dir(&file, uid));
        assert!(!is_private_dir(&dir.join("missing"), uid));
        std::fs::remove_dir_all(&dir).unwrap();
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
