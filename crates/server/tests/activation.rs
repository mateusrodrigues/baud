//! Socket activation: the listener and the daemon taking over a socket
//! that a service manager (systemd's `.socket` units) bound, and the
//! `baud-server` binary taking it from `LISTEN_PID` and `LISTEN_FDS`.
//!
//! The tests play the service manager: they bind the socket themselves and
//! pass the descriptor in.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use baud_server::daemon::{Daemon, DaemonConfig};
use baud_server::listener::{BindError, Listener, ListenerConfig, connect};
use baud_server::pty::PtyCommand;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Spawning a child briefly gives it every open file in this process,
/// close-on-exec ones included, until its exec completes, so a listener
/// dropped in that window keeps its lock a moment longer (see
/// `tests/listener.rs`). Tests that spawn the server, and tests that drop a
/// listener and take the lock again, hold this.
static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn spawn_lock() -> std::sync::MutexGuard<'static, ()> {
    SPAWN.lock().unwrap_or_else(|e| e.into_inner())
}

/// A runtime directory (with a private `baud/` in it, as a `.socket` unit
/// with `DirectoryMode=0700` makes) and a state directory, removed on drop.
struct Dirs(PathBuf);

impl Dirs {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-act-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700).recursive(true);
        b.create(root.join("run/baud")).unwrap();
        // The listener works on the resolved path (macOS's temp dir sits
        // behind a symlink).
        Self(std::fs::canonicalize(root).unwrap())
    }

    fn runtime(&self) -> PathBuf {
        self.0.join("run")
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn config(&self) -> ListenerConfig {
        ListenerConfig::new(self.runtime())
    }

    fn socket(&self) -> PathBuf {
        self.config().socket_path()
    }

    /// Binds the socket where the server expects it, as systemd would.
    fn bind(&self) -> OwnedFd {
        UnixListener::bind(self.socket()).unwrap().into()
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn refusal(r: Result<Listener, BindError>) -> String {
    match r {
        Err(e @ BindError::InheritedSocket { .. }) => e.to_string(),
        other => panic!("expected an inherited-socket refusal, got {other:?}"),
    }
}

#[test]
fn takes_over_a_socket_bound_at_its_path() {
    let dirs = Dirs::new();
    let listener = Listener::from_activated(dirs.bind(), &dirs.config()).unwrap();
    assert_eq!(listener.path(), dirs.socket());
    let mode = std::fs::metadata(dirs.socket())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    let path = dirs.socket();
    let client = thread::spawn(move || {
        let mut s = connect(&path).unwrap();
        s.write_all(b"hi").unwrap();
    });
    let conn = listener.accept().unwrap();
    let mut buf = [0; 2];
    conn.stream().read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hi");
    client.join().unwrap();
}

#[test]
fn leaves_the_service_managers_socket_in_place() {
    let dirs = Dirs::new();
    let fd = dirs.bind();
    let manager_copy = fd.try_clone().unwrap();
    let _spawn = spawn_lock();
    drop(Listener::from_activated(fd, &dirs.config()).unwrap());
    // Still there and still listening, for the next activation.
    assert!(dirs.socket().exists());
    let _client = UnixStream::connect(dirs.socket()).unwrap();
    // And the next server takes it over again.
    Listener::from_activated(manager_copy, &dirs.config()).unwrap();
}

#[test]
fn one_server_at_a_time() {
    let dirs = Dirs::new();
    let fd = dirs.bind();
    let copy = fd.try_clone().unwrap();
    let _first = Listener::from_activated(fd, &dirs.config()).unwrap();
    assert!(matches!(
        Listener::from_activated(copy, &dirs.config()),
        Err(BindError::AlreadyRunning { .. })
    ));
}

#[test]
fn refuses_a_network_socket() {
    let dirs = Dirs::new();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let e = refusal(Listener::from_activated(tcp.into(), &dirs.config()));
    assert!(e.contains("not a Unix socket"), "{e}");
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    refusal(Listener::from_activated(udp.into(), &dirs.config()));
}

#[test]
fn refuses_a_datagram_socket() {
    let dirs = Dirs::new();
    let dgram = UnixDatagram::bind(dirs.socket()).unwrap();
    let e = refusal(Listener::from_activated(dgram.into(), &dirs.config()));
    assert!(e.contains("not a stream socket"), "{e}");
}

#[test]
fn refuses_a_socket_at_another_path() {
    let dirs = Dirs::new();
    let elsewhere = dirs.runtime().join("baud/other.sock");
    let fd: OwnedFd = UnixListener::bind(&elsewhere).unwrap().into();
    let e = refusal(Listener::from_activated(fd, &dirs.config()));
    assert!(e.contains("other.sock"), "{e}");
    // The default name doesn't match; the right name does.
    let fd: OwnedFd = UnixListener::bind(dirs.runtime().join("baud/work.sock"))
        .unwrap()
        .into();
    Listener::from_activated(fd, &dirs.config().name("work")).unwrap();
}

/// systemd binds the path it was given; the server checks the runtime
/// directory resolved. A runtime directory reached through a symlink is the
/// same directory.
#[test]
fn takes_over_a_socket_bound_through_a_symlinked_runtime_dir() {
    let dirs = Dirs::new();
    let link = dirs.0.join("run-link");
    std::os::unix::fs::symlink(dirs.runtime(), &link).unwrap();
    let fd: OwnedFd = UnixListener::bind(link.join("baud/default.sock"))
        .unwrap()
        .into();
    let listener = Listener::from_activated(fd, &ListenerConfig::new(&link)).unwrap();
    assert_eq!(listener.path(), dirs.socket());
    // A different name through the same link is still refused.
    let fd: OwnedFd = UnixListener::bind(link.join("baud/other.sock"))
        .unwrap()
        .into();
    refusal(Listener::from_activated(
        fd,
        &ListenerConfig::new(&link).name("work"),
    ));
}

/// The listener marks the socket close-on-exec itself, so programs in
/// panes never inherit it, even from a caller that passed it without.
#[test]
fn marks_the_socket_close_on_exec() {
    use rustix::io::{FdFlags, fcntl_getfd, fcntl_setfd};
    let dirs = Dirs::new();
    let fd = dirs.bind();
    fcntl_setfd(&fd, FdFlags::empty()).unwrap();
    let listener = Listener::from_activated(fd, &dirs.config()).unwrap();
    assert!(fcntl_getfd(&listener).unwrap().contains(FdFlags::CLOEXEC));
}

#[test]
fn refuses_something_that_is_not_a_socket() {
    let dirs = Dirs::new();
    let file = std::fs::File::create(dirs.0.join("file")).unwrap();
    let e = refusal(Listener::from_activated(file.into(), &dirs.config()));
    assert!(e.contains("not a socket"), "{e}");
}

#[test]
fn refuses_an_unnamed_socket() {
    let dirs = Dirs::new();
    let (a, _b) = UnixStream::pair().unwrap();
    refusal(Listener::from_activated(a.into(), &dirs.config()));
}

// Apple platforms don't implement SO_ACCEPTCONN.
#[cfg(not(target_vendor = "apple"))]
#[test]
fn refuses_a_socket_that_is_not_listening() {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, bind, socket};
    let dirs = Dirs::new();
    let fd = socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
    bind(&fd, &SocketAddrUnix::new(dirs.socket()).unwrap()).unwrap();
    let e = refusal(Listener::from_activated(fd, &dirs.config()));
    assert!(e.contains("not listening"), "{e}");
}

/// The directory checks are the same as for a socket the server binds: a
/// `.socket` unit without `DirectoryMode=0700` leaves `baud/` at 0755.
#[test]
fn refuses_a_directory_others_can_enter() {
    let dirs = Dirs::new();
    let fd = dirs.bind();
    std::fs::set_permissions(
        dirs.runtime().join("baud"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert!(matches!(
        Listener::from_activated(fd, &dirs.config()),
        Err(BindError::LoosePermissions { mode: 0o755, .. })
    ));
}

// ---- The daemon ----

fn request(stream: &UnixStream, id: u64, method: &str, params: Value) -> Value {
    let mut w = stream;
    let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    writeln!(w, "{req}").unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    let r: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(r["id"], json!(id), "{r}");
    r
}

/// Any answer at all shows the server serves on the socket; before the
/// handshake, every other method is refused with an error.
fn assert_serves(path: &Path) {
    let stream = connect(path).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let r = request(&stream, 1, "session.list", json!({}));
    assert!(r.get("error").is_some(), "{r}");
}

#[test]
fn daemon_serves_on_an_activated_socket() {
    let dirs = Dirs::new();
    let fd = dirs.bind();
    let manager_copy = fd.try_clone().unwrap();
    let mut config = DaemonConfig::named("default", dirs.runtime(), &dirs.state()).unwrap();
    config.command = PtyCommand::new("cat");
    let daemon = Daemon::start_activated(config, fd).unwrap();
    assert_eq!(daemon.socket_path(), dirs.socket());
    let stop = daemon.shutdown_handle();
    let run = thread::spawn(move || daemon.run());

    assert_serves(&dirs.socket());

    stop.shutdown();
    run.join().unwrap().unwrap();
    // The socket outlives the daemon, still listening.
    assert!(dirs.socket().exists());
    drop(manager_copy);
}

// ---- The binary ----

/// Kills the server if the test fails before it is reaped.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts `baud-server` as systemd would: the socket on descriptor 3,
/// `LISTEN_FDS=1` and `LISTEN_PID` set to the server's own pid (the
/// shell's, which `exec` keeps), with `pid_offset` added to it.
fn spawn_activated(dirs: &Dirs, socket: &OwnedFd, pid_offset: u32) -> KillOnDrop {
    let n = socket.as_raw_fd();
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(format!(
            "LISTEN_PID=$(($$ + {pid_offset})); export LISTEN_PID; exec \"$0\" \"$@\""
        ))
        .arg(env!("CARGO_BIN_EXE_baud-server"))
        // The journal key in a file: tests never touch the user's keystore.
        .arg("--resume-key-file")
        .arg("--state-dir")
        .arg(dirs.state())
        .env("XDG_RUNTIME_DIR", dirs.runtime())
        .env("LISTEN_FDS", "1")
        .env_remove("LISTEN_FDNAMES")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // SAFETY: dup2 and fcntl are async-signal-safe, and nothing allocates.
    unsafe {
        command.pre_exec(move || {
            // Onto descriptor 3, without close-on-exec, as systemd passes
            // it; dup2 onto itself would leave the flag set, so clear it.
            if n == 3 {
                let fd = std::os::fd::BorrowedFd::borrow_raw(3);
                rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())?;
            } else {
                let rc = libc::dup2(n, 3);
                if rc < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    KillOnDrop(command.spawn().unwrap())
}

/// Reads the server's stderr until a line containing `needle`.
fn wait_for_line(child: &mut Child, needle: &str) -> String {
    let stderr = child.stderr.as_mut().unwrap();
    let mut seen = String::new();
    let start = Instant::now();
    let mut byte = [0];
    while !seen.contains(needle) {
        assert!(start.elapsed() < TIMEOUT, "no {needle:?} in {seen:?}");
        match stderr.read(&mut byte) {
            Ok(0) => panic!("server exited before {needle:?}: {seen:?}"),
            Ok(_) => seen.push(byte[0] as char),
            Err(e) => panic!("reading stderr: {e}"),
        }
    }
    seen
}

#[test]
fn binary_takes_the_socket_from_listen_fds() {
    let dirs = Dirs::new();
    let socket = dirs.bind();
    let _spawn = spawn_lock();
    let mut server = spawn_activated(&dirs, &socket, 0);
    wait_for_line(&mut server.0, "(socket activation)");
    assert_serves(&dirs.socket());

    // SIGTERM stops it cleanly and leaves the socket to the manager.
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    let status = server.0.wait().unwrap();
    assert!(status.success(), "{status}");
    let mut rest = String::new();
    server
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut rest)
        .unwrap();
    assert!(rest.contains("stopped"), "{rest}");
    assert!(dirs.socket().exists());
    // Connections queue on it until the manager starts the next server.
    let _queued = UnixStream::connect(dirs.socket()).unwrap();
}

/// `LISTEN_PID` naming another process means the descriptors aren't ours:
/// the server binds its own socket, which here fails because the
/// "manager's" socket is live at the path.
#[test]
fn binary_ignores_descriptors_meant_for_another_process() {
    let dirs = Dirs::new();
    let socket = dirs.bind();
    let _spawn = spawn_lock();
    let mut server = spawn_activated(&dirs, &socket, 1);
    let status = server.0.wait().unwrap();
    let mut err = String::new();
    server
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert!(!status.success());
    assert!(err.contains("already listening"), "{err}");
}
