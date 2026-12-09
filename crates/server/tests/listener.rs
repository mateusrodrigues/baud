//! The local listener against a real filesystem: directory and socket
//! modes, refusals, stale sockets and peer checks.
//!
//! Tests that need a second uid (a foreign-owned directory, a peer running
//! as someone else) run only as root and return early otherwise; the same
//! peer check is covered without root by the unit tests in
//! `src/listener/tests.rs`.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::ops::ControlFlow;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;

use baud_server::listener::{
    AcceptError, BindError, Connection, Listener, ListenerConfig, Rejection, connect,
};

/// Spawning a child briefly gives it a reference to every open file in
/// this process, close-on-exec ones included, until its exec completes. A
/// listener dropped in that window keeps its lock held for a moment longer,
/// and a dropped socket keeps listening, so a test that drops and rebinds at
/// once could see `AlreadyRunning` (seen on macOS, where spawning is slower,
/// and on Linux for the stale-socket probe). Tests that spawn children, and
/// tests that drop and rebind, take this lock.
static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn spawn_lock() -> std::sync::MutexGuard<'static, ()> {
    SPAWN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Kills a helper process if the test fails before it is reaped.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `nobody` on most systems; any uid other than root's works.
const OTHER_UID: u32 = 65534;

/// A scratch directory standing in for `$XDG_RUNTIME_DIR`: 0700 and ours.
struct RuntimeDir(PathBuf);

impl RuntimeDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "baud-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        // The listener works on the resolved path (macOS's temp dir sits
        // behind a symlink).
        Self(std::fs::canonicalize(path).unwrap())
    }

    fn config(&self) -> ListenerConfig {
        ListenerConfig::new(&self.0)
    }

    fn baud(&self) -> PathBuf {
        self.0.join("baud")
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn is_root() -> bool {
    euid() == 0
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

#[test]
fn creates_private_directory_and_socket() {
    let rt = RuntimeDir::new();
    let listener = Listener::bind(&rt.config()).unwrap();
    assert_eq!(listener.path(), rt.baud().join("default.sock"));
    assert_eq!(listener.path(), rt.config().socket_path());
    assert_eq!(mode(&rt.baud()), 0o700);
    assert_eq!(mode(listener.path()), 0o600);
    let meta = std::fs::symlink_metadata(listener.path()).unwrap();
    assert_eq!(meta.uid(), euid());
    assert_eq!(mode(&rt.baud().join("default.lock")), 0o600);
}

#[test]
fn reuses_an_existing_private_directory() {
    let rt = RuntimeDir::new();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(rt.baud())
        .unwrap();
    Listener::bind(&rt.config()).unwrap();
}

#[test]
fn refuses_a_directory_others_can_enter() {
    for loose in [0o750, 0o705, 0o755, 0o777] {
        let rt = RuntimeDir::new();
        std::fs::create_dir(rt.baud()).unwrap();
        std::fs::set_permissions(rt.baud(), std::fs::Permissions::from_mode(loose)).unwrap();
        match Listener::bind(&rt.config()) {
            Err(BindError::LoosePermissions { path, mode }) => {
                assert_eq!(path, rt.baud());
                assert_eq!(mode, loose);
            }
            other => panic!("mode {loose:o}: expected a refusal, got {other:?}"),
        }
        // Refused, not fixed.
        assert_eq!(mode(&rt.baud()), loose);
    }
}

#[test]
fn refuses_a_symlinked_directory() {
    let rt = RuntimeDir::new();
    let target = RuntimeDir::new();
    std::os::unix::fs::symlink(&target.0, rt.baud()).unwrap();
    let err = Listener::bind(&rt.config()).unwrap_err();
    assert!(
        matches!(err, BindError::Symlink { ref path } if *path == rt.baud()),
        "{err:?}"
    );
    assert!(err.to_string().contains("symbolic link"));
    // Nothing was created through the link.
    assert_eq!(std::fs::read_dir(&target.0).unwrap().count(), 0);
}

#[test]
fn refuses_a_file_in_place_of_the_directory() {
    let rt = RuntimeDir::new();
    std::fs::write(rt.baud(), b"").unwrap();
    assert!(matches!(
        Listener::bind(&rt.config()),
        Err(BindError::NotADirectory { .. })
    ));
}

#[test]
fn refuses_a_runtime_dir_others_can_write() {
    let rt = RuntimeDir::new();
    std::fs::set_permissions(&rt.0, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(
        Listener::bind(&rt.config()),
        Err(BindError::UnsafeRuntimeDir { .. })
    ));
    assert!(!rt.baud().exists());
}

#[test]
fn refuses_a_runtime_dir_owned_by_someone_else() {
    let rt = RuntimeDir::new();
    let base = if is_root() {
        std::os::unix::fs::chown(&rt.0, Some(OTHER_UID), None).unwrap();
        rt.0.clone()
    } else {
        // Owned by root, and not by us.
        PathBuf::from("/")
    };
    let err = Listener::bind(&ListenerConfig::new(&base)).unwrap_err();
    assert!(matches!(err, BindError::UnsafeRuntimeDir { .. }), "{err:?}");
    assert!(err.to_string().contains("owned by uid"), "{err}");
}

#[test]
fn refuses_a_directory_owned_by_someone_else() {
    if !is_root() {
        eprintln!("skipped: needs root to make a directory owned by another uid");
        return;
    }
    let rt = RuntimeDir::new();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(rt.baud())
        .unwrap();
    std::os::unix::fs::chown(rt.baud(), Some(OTHER_UID), Some(OTHER_UID)).unwrap();
    match Listener::bind(&rt.config()) {
        Err(BindError::WrongOwner {
            path,
            owner,
            expected,
        }) => {
            assert_eq!(path, rt.baud());
            assert_eq!(owner, OTHER_UID);
            assert_eq!(expected, 0);
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    // Nothing was created inside it.
    assert_eq!(std::fs::read_dir(rt.baud()).unwrap().count(), 0);
}

#[test]
fn replaces_a_stale_socket() {
    let rt = RuntimeDir::new();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(rt.baud())
        .unwrap();
    let path = rt.config().socket_path();
    // A child spawned between this bind and the drop would keep the socket
    // listening until its exec, and the bind below would see a live server.
    let _spawning = spawn_lock();
    // A server that died: the socket file stays, nobody listens.
    drop(UnixListener::bind(&path).unwrap());
    assert!(path.exists());

    let listener = Listener::bind(&rt.config()).unwrap();
    let mut client = connect(&path).unwrap();
    let conn = listener.accept().unwrap();
    client.write_all(b"hi").unwrap();
    let mut buf = [0; 2];
    conn.stream().read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hi");
}

#[test]
fn second_server_is_refused_while_the_first_runs() {
    let rt = RuntimeDir::new();
    let first = Listener::bind(&rt.config()).unwrap();
    let err = Listener::bind(&rt.config()).unwrap_err();
    assert!(matches!(err, BindError::AlreadyRunning { .. }), "{err:?}");
    // The first server's socket is untouched and still answers.
    let _client = connect(first.path()).unwrap();
    first.accept().unwrap();

    // Another name is another server.
    Listener::bind(&rt.config().name("work")).unwrap();
}

#[test]
fn live_socket_without_the_lock_is_not_unlinked() {
    let rt = RuntimeDir::new();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(rt.baud())
        .unwrap();
    let path = rt.config().socket_path();
    // Something serves here without holding the lock.
    let other = UnixListener::bind(&path).unwrap();
    let err = Listener::bind(&rt.config()).unwrap_err();
    assert!(matches!(err, BindError::AlreadyRunning { .. }), "{err:?}");
    UnixStream::connect(&path).unwrap();
    other.accept().unwrap();
}

#[test]
fn refuses_a_regular_file_at_the_socket_path() {
    let rt = RuntimeDir::new();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(rt.baud())
        .unwrap();
    let path = rt.config().socket_path();
    std::fs::write(&path, b"keep me").unwrap();
    assert!(matches!(
        Listener::bind(&rt.config()),
        Err(BindError::NotASocket { .. })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), b"keep me");
}

#[test]
fn refuses_a_symlink_at_the_socket_path() {
    let rt = RuntimeDir::new();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(rt.baud())
        .unwrap();
    let path = rt.config().socket_path();
    std::os::unix::fs::symlink("/dev/null", &path).unwrap();
    assert!(matches!(
        Listener::bind(&rt.config()),
        Err(BindError::Symlink { .. })
    ));
}

#[test]
fn drop_removes_the_socket_and_frees_the_name() {
    let rt = RuntimeDir::new();
    let path = rt.config().socket_path();
    let _spawning = spawn_lock();
    drop(Listener::bind(&rt.config()).unwrap());
    assert!(!path.exists());
    Listener::bind(&rt.config()).unwrap();
}

#[test]
fn refuses_a_path_too_long_for_a_socket() {
    let rt = RuntimeDir::new();
    let long = rt.0.join("x".repeat(100));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&long)
        .unwrap();
    assert!(matches!(
        Listener::bind(&ListenerConfig::new(&long)),
        Err(BindError::PathTooLong { .. })
    ));
}

#[test]
fn same_uid_peer_reaches_the_handler_with_its_credentials() {
    let rt = RuntimeDir::new();
    let listener = Listener::bind(&rt.config()).unwrap();
    let path = listener.path().to_owned();
    let (tx, rx) = mpsc::channel::<Connection>();

    let server = thread::spawn(move || {
        let mut handler = |conn: Connection| {
            tx.send(conn).unwrap();
            ControlFlow::Break(())
        };
        listener.serve(&mut handler).unwrap();
    });

    let mut client = connect(&path).unwrap();
    let conn = rx.recv().unwrap();
    server.join().unwrap();
    assert_eq!(conn.peer().uid, euid());
    #[cfg(target_os = "linux")]
    assert_eq!(conn.peer().pid, Some(std::process::id() as i32));

    let (mut stream, _) = conn.into_parts();
    stream.write_all(b"ok").unwrap();
    let mut buf = [0; 2];
    client.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ok");
}

#[test]
fn channel_handler_stops_when_the_receiver_is_gone() {
    let rt = RuntimeDir::new();
    let listener = Listener::bind(&rt.config()).unwrap();
    let (mut tx, rx) = mpsc::channel::<Connection>();
    drop(rx);
    let _client = connect(listener.path()).unwrap();
    listener.serve(&mut tx).unwrap();
}

/// Run as a child process by `peer_with_another_uid_is_refused`: connects
/// to the socket named in the environment and reports what it saw.
#[test]
fn peer_helper() {
    let Some(path) = std::env::var_os("BAUD_TEST_PEER_SOCKET") else {
        return;
    };
    let mut stream = UnixStream::connect(path).expect("helper connect");
    let mut buf = [0u8; 1];
    let closed = matches!(stream.read(&mut buf), Ok(0) | Err(_));
    assert!(closed, "server kept the connection open");
}

#[test]
fn peer_with_another_uid_is_refused() {
    if !is_root() {
        eprintln!("skipped: needs root to run a peer as another uid");
        return;
    }
    let rt = RuntimeDir::new();
    let listener = Listener::bind(&rt.config()).unwrap();

    // The other uid can't traverse the 0700 directory, which is the point
    // of it. To test the peer check behind it, give that uid a hard link to
    // the socket in a directory it can reach.
    let public = RuntimeDir::new();
    std::fs::set_permissions(&public.0, std::fs::Permissions::from_mode(0o755)).unwrap();
    let link = public.0.join("sock");
    std::fs::hard_link(listener.path(), &link).unwrap();
    // The socket's own mode would stop the other uid too; open it up on the
    // link (same inode) so the connection reaches accept.
    std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o666)).unwrap();

    let spawning = spawn_lock();
    let mut child = KillOnDrop(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "peer_helper", "--test-threads=1"])
            .env("BAUD_TEST_PEER_SOCKET", &link)
            .uid(OTHER_UID)
            .gid(OTHER_UID)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    drop(spawning);

    match listener.accept() {
        Err(AcceptError::Rejected(Rejection::WrongUid { peer, expected })) => {
            assert_eq!(peer.uid, OTHER_UID);
            assert_eq!(expected, 0);
            #[cfg(target_os = "linux")]
            assert_eq!(peer.pid, Some(child.0.id() as i32));
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
    assert!(child.0.wait().unwrap().success(), "helper failed");
}

#[test]
fn client_refuses_a_server_run_by_another_uid() {
    if !is_root() {
        eprintln!("skipped: needs root to run a server as another uid");
        return;
    }
    // A "server" bound by a child running as another uid, in a directory
    // both can reach: a squatter, as far as a root client is concerned.
    let public = RuntimeDir::new();
    std::fs::set_permissions(&public.0, std::fs::Permissions::from_mode(0o777)).unwrap();
    let path = public.0.join("squat.sock");
    let spawning = spawn_lock();
    let mut squatter = KillOnDrop(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "squat_helper", "--nocapture", "--test-threads=1"])
            .env("BAUD_TEST_SQUAT_SOCKET", &path)
            .uid(OTHER_UID)
            .gid(OTHER_UID)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    drop(spawning);
    // Wait for the helper to say it is listening (the test harness prints
    // its own lines first).
    let stdout = BufReader::new(squatter.0.stdout.take().unwrap());
    let ready = stdout
        .lines()
        .any(|line| line.is_ok_and(|l| l.contains(READY)));
    assert!(ready, "squat helper never bound its socket");

    let err = connect(&path).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
}

const READY: &str = "baud-squat-helper-ready";

/// Run as a child by `client_refuses_a_server_run_by_another_uid`: binds the
/// socket named in the environment, says so on stdout, and waits.
#[test]
fn squat_helper() {
    let Some(path) = std::env::var_os("BAUD_TEST_SQUAT_SOCKET") else {
        return;
    };
    let listener = UnixListener::bind(path).expect("helper bind");
    std::fs::set_permissions(
        listener.local_addr().unwrap().as_pathname().unwrap(),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    println!("{READY}");
    std::io::stdout().flush().unwrap();
    let _ = listener.accept();
    thread::sleep(std::time::Duration::from_secs(30));
}

/// Run as a child by `owner_masking_umask_still_binds_twice`, because the
/// umask is per process: binds twice under the umask named in the
/// environment.
#[test]
fn umask_helper() {
    let (Some(dir), Some(mask)) = (
        std::env::var_os("BAUD_TEST_UMASK_DIR"),
        std::env::var("BAUD_TEST_UMASK").ok(),
    ) else {
        return;
    };
    let mask = u32::from_str_radix(&mask, 8).unwrap();
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(mask as _));
    let config = ListenerConfig::new(PathBuf::from(dir));
    drop(Listener::bind(&config).expect("first bind"));
    drop(Listener::bind(&config).expect("second bind"));
}

#[test]
fn owner_masking_umask_still_binds_twice() {
    for mask in ["0200", "0400", "0600", "0700"] {
        let rt = RuntimeDir::new();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "umask_helper", "--test-threads=1"])
            .env("BAUD_TEST_UMASK_DIR", &rt.0)
            .env("BAUD_TEST_UMASK", mask)
            .stdout(Stdio::null());
        if is_root() {
            // Root ignores file modes; run as someone they apply to.
            std::os::unix::fs::chown(&rt.0, Some(OTHER_UID), Some(OTHER_UID)).unwrap();
            cmd.uid(OTHER_UID).gid(OTHER_UID);
        }
        let spawning = spawn_lock();
        let status = cmd.status().unwrap();
        drop(spawning);
        assert!(status.success(), "umask {mask}: bind failed");
        assert_eq!(mode(&rt.baud()), 0o700, "umask {mask}");
        assert_eq!(mode(&rt.baud().join("default.lock")), 0o600, "umask {mask}");
    }
}

#[test]
fn refuses_a_fifo_at_the_lock_path_without_hanging() {
    let rt = RuntimeDir::new();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(rt.baud())
        .unwrap();
    let lock = rt.baud().join("default.lock");
    let spawning = spawn_lock();
    let made = Command::new("mkfifo").arg(&lock).status().unwrap();
    drop(spawning);
    assert!(made.success());
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (tx, rx) = mpsc::channel();
    let config = rt.config();
    thread::spawn(move || tx.send(Listener::bind(&config).map(drop)).unwrap());
    let result = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("bind hung on a FIFO lock");
    assert!(matches!(result, Err(BindError::Io { .. })), "{result:?}");
}

#[test]
fn refuses_a_runtime_dir_under_a_parent_others_can_write() {
    let parent = RuntimeDir::new();
    // World-writable, not sticky: anyone could swap the runtime dir.
    std::fs::set_permissions(&parent.0, std::fs::Permissions::from_mode(0o777)).unwrap();
    let base = parent.0.join("rt");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&base)
        .unwrap();
    let err = Listener::bind(&ListenerConfig::new(&base)).unwrap_err();
    assert!(matches!(err, BindError::UnsafeRuntimeDir { .. }), "{err:?}");
    assert!(err.to_string().contains("not sticky"), "{err}");

    // With the sticky bit (like /tmp) it is fine.
    std::fs::set_permissions(&parent.0, std::fs::Permissions::from_mode(0o1777)).unwrap();
    Listener::bind(&ListenerConfig::new(&base)).unwrap();
}

#[test]
fn resolves_a_symlinked_runtime_dir_to_its_target() {
    let rt = RuntimeDir::new();
    let links = RuntimeDir::new();
    let link = links.0.join("rt");
    std::os::unix::fs::symlink(&rt.0, &link).unwrap();
    let listener = Listener::bind(&ListenerConfig::new(&link)).unwrap();
    // Every later path operation uses the resolved path, which the link's
    // owner can no longer redirect.
    assert_eq!(listener.path(), rt.baud().join("default.sock"));
}
