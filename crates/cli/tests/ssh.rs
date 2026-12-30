//! `--host` and `baud proxy` end to end, with a stand-in for ssh: a shell
//! script that records its arguments and runs the remote command on this
//! machine, as sshd would on the other one. A daemon runs in this process
//! (blocks run `cat`); the `baud` binary is both the client and, behind
//! the stand-in, `baud proxy`. The client core's [`SshDialer`] is tested
//! the same way.

#![cfg(unix)]

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baud_client_core::BlockId;
use baud_client_core::client::Client;
use baud_client_core::connection::{ConnectionState, RetryPolicy};
use baud_client_core::engine::{EngineConfig, Event, PaneState};
use baud_client_core::link::ssh::{SshDialer, SshTarget};
use baud_client_core::vt::{Key, KeyEvent, Mods, Terminal};
use baud_proto::Request;
use baud_proto::methods::session::{SessionCreate, SessionCreateParams};
use baud_proto::methods::{Framing, Hello, HelloParams, Software};
use baud_proto::version::SUPPORTED;
use baud_server::daemon::{Daemon, DaemonConfig, ShutdownHandle, StartError};
use baud_server::network::NetworkConfig;
use baud_server::network::devices::create_empty;
use baud_server::pty::PtyCommand;
use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(20);

/// Stands in for ssh. `FAKE_SSH_LOG` gets its arguments, one per line, and
/// `FAKE_SSH_PID` its process ID (which the remote command takes over).
/// `FAKE_SSH_REFUSE` makes it fail as ssh does when the login is refused,
/// and `FAKE_SSH_SAY` is printed on stdout first, as a chatty shell
/// startup file would.
const FAKE_SSH: &str = r#"#!/bin/sh
[ -n "$FAKE_SSH_LOG" ] && printf '%s\n' "$@" > "$FAKE_SSH_LOG"
[ -n "$FAKE_SSH_PID" ] && echo $$ > "$FAKE_SSH_PID"
while [ $# -gt 0 ]; do
  case "$1" in
    --) shift; break ;;
    -o|-p) shift 2 ;;
    *) shift ;;
  esac
done
host=$1
shift
if [ -n "$FAKE_SSH_REFUSE" ]; then
  echo "$host: Permission denied (publickey)." >&2
  exit 255
fi
[ -n "$FAKE_SSH_SAY" ] && printf '%s\n' "$FAKE_SSH_SAY"
exec sh -c "exec $1"
"#;

/// A scratch directory with the stand-in ssh, and a daemon on it, stopped
/// and removed on drop. The remote command finds the daemon through
/// `XDG_RUNTIME_DIR`, which it inherits.
struct Remote {
    root: PathBuf,
    running: Option<(ShutdownHandle, JoinHandle<Result<(), StartError>>)>,
}

impl Remote {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-ssh-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b.create(&root).unwrap();
        // The listener works on the resolved path (macOS's temp dir sits
        // behind a symlink).
        let root = std::fs::canonicalize(root).unwrap();
        b.create(root.join("run")).unwrap();
        let ssh = root.join("ssh");
        std::fs::write(&ssh, FAKE_SSH).unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            root,
            running: None,
        }
    }

    /// The same, with a daemon running.
    fn started() -> Self {
        Self::started_with(|_, _| {})
    }

    /// The same, with a config `tweak` changed; it gets the scratch
    /// directory too.
    fn started_with(tweak: impl FnOnce(&mut DaemonConfig, &Path)) -> Self {
        let mut r = Self::new();
        let mut config =
            DaemonConfig::named("default", r.root.join("run"), &r.root.join("state")).unwrap();
        config.command = PtyCommand::new("cat");
        tweak(&mut config, &r.root);
        let daemon = Daemon::start(config).unwrap();
        let shutdown = daemon.shutdown_handle();
        r.running = Some((shutdown, thread::spawn(move || daemon.run())));
        r
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// `baud --host me@far-away ...`, with the stand-in for ssh and this
    /// build as the remote command.
    fn baud(&self, args: &[&str]) -> Command {
        self.baud_running(env!("CARGO_BIN_EXE_baud"), args)
    }

    /// The same, with `remote_command` as the remote command.
    fn baud_running(&self, remote_command: &str, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_baud"));
        c.env("BAUD_SSH", self.path("ssh"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env_remove("FAKE_SSH_REFUSE")
            .env_remove("FAKE_SSH_SAY")
            .args(["--host", "ssh://me@far-away:2222", "--remote-command"])
            .arg(remote_command)
            .args(args)
            .stdin(Stdio::null());
        c
    }

    /// A dialer for the client core, set up as [`Remote::baud`] is.
    fn dialer(&self) -> SshDialer {
        let mut target = SshTarget::parse("me@far-away").unwrap();
        target.program = self.path("ssh");
        target.remote_command = env!("CARGO_BIN_EXE_baud").into();
        target.batch = true;
        SshDialer {
            target,
            client: Software {
                name: "ssh-test".into(),
                version: "0".into(),
            },
        }
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        if let Some((shutdown, thread)) = self.running.take() {
            shutdown.shutdown();
            let _ = thread.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Runs `command` and returns its exit code, stdout and stderr.
fn run(command: &mut Command) -> (i32, String, String) {
    let out = command.output().unwrap();
    (
        out.status.code().expect("baud exited, not killed"),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn ok(command: &mut Command) -> Value {
    let (code, stdout, stderr) = run(command);
    assert_eq!(code, 0, "baud failed: {stderr}");
    serde_json::from_str(&stdout).unwrap()
}

#[test]
fn verbs_work_through_ssh() {
    let remote = Remote::started();
    let log = remote.path("ssh-args");
    let created = ok(remote
        .baud(&["--json", "session", "create", "--label", "far"])
        .env("FAKE_SSH_LOG", &log));
    let listed = ok(&mut remote.baud(&["--json", "session", "list"]));
    assert_eq!(listed["sessions"][0]["id"], created["session"]);
    assert_eq!(listed["sessions"][0]["label"], "far");

    // ssh got no terminal, the port, and the destination only after the
    // options ended, so it can't be read as one.
    let args = std::fs::read_to_string(&log).unwrap();
    let args: Vec<&str> = args.lines().collect();
    let end = args.iter().position(|&a| a == "--").unwrap();
    assert!(args[..end].contains(&"-T"), "{args:?}");
    assert!(args[..end].windows(2).any(|w| w == ["-p", "2222"]));
    assert_eq!(args[end + 1], "me@far-away");
    assert_eq!(
        args[end + 2],
        format!("{} proxy", env!("CARGO_BIN_EXE_baud"))
    );
    assert_eq!(args.len(), end + 3, "{args:?}");
}

#[test]
fn events_follow_through_ssh() {
    // A frames connection: `wait` follows the block's exit in events.
    let remote = Remote::started();
    let made = ok(&mut remote.baud(&["--json", "run", "--", "sh", "-c", "exit 3"]));
    let block = made["block"].as_str().unwrap();
    let (code, _, stderr) = run(&mut remote.baud(&["wait", block]));
    assert_eq!(code, 3, "{stderr}");
}

#[test]
fn a_named_server_is_asked_for_by_name() {
    let remote = Remote::started();
    let log = remote.path("ssh-args");
    // No server by that name runs there: the proxy says so, and the CLI
    // calls it unreachable.
    let (code, _, stderr) = run(remote
        .baud(&["--server", "work", "session", "list"])
        .env("FAKE_SSH_LOG", &log));
    assert_eq!(code, 4, "{stderr}");
    assert!(stderr.contains("baud proxy failed"), "{stderr}");
    assert!(stderr.contains("work.sock"), "{stderr}");
    let args = std::fs::read_to_string(&log).unwrap();
    assert!(args.ends_with(" proxy --server='work'\n"), "{args}");
}

/// `baud --host ... pair join`: the pairing opens through ssh, and this
/// machine joins it over the network, with nothing typed.
#[test]
fn pairs_in_one_step_through_ssh() {
    let remote = Remote::started_with(|config, root| {
        let devices = root.join("authorized_devices");
        assert!(create_empty(&devices).unwrap());
        let mut network = NetworkConfig::new(devices, root.join("host_key"));
        network.bind = "127.0.0.1:0".parse().unwrap();
        config.network = Some(network);
    });
    let join = |args: &[&str]| {
        let mut all = vec!["--json", "pair", "join"];
        all.extend_from_slice(args);
        remote
            .baud(&all)
            .env("XDG_STATE_HOME", remote.path("laptop"))
            .env("HOME", remote.path("laptop"))
            .output()
            .unwrap()
    };
    let out = join(&["--label", "Laptop", "--scope", "read-only"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let joined: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(joined["scope"], "read-only");
    let list = remote
        .baud(&["--json", "devices", "list"])
        .output()
        .unwrap();
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list["devices"][0]["fingerprint"], joined["device"]);
    assert_eq!(list["devices"][0]["label"], "Laptop");
    // An address makes no sense here.
    assert_eq!(join(&["desk"]).status.code(), Some(2));
}

#[test]
fn failures_through_ssh_say_why() {
    let remote = Remote::new();
    // No server running there.
    let (code, _, stderr) = run(&mut remote.baud(&["session", "list"]));
    assert_eq!(code, 4, "{stderr}");
    assert!(stderr.contains("no server is listening"), "{stderr}");

    // ssh refused the login.
    let (code, _, stderr) = run(remote
        .baud(&["session", "list"])
        .env("FAKE_SSH_REFUSE", "1"));
    assert_eq!(code, 4, "{stderr}");
    assert!(
        stderr.contains("ssh to me@far-away failed: me@far-away: Permission denied"),
        "{stderr}"
    );

    // Baud isn't installed there.
    let (code, _, stderr) =
        run(&mut remote.baud_running("/nonexistent/baud", &["session", "list"]));
    assert_eq!(code, 4, "{stderr}");
    // 127 from most shells; 126 from bash as sh (macOS), which the stand-in
    // asks to `exec` it.
    assert!(
        stderr.contains("\"/nonexistent/baud\" isn't there")
            || stderr.contains("\"/nonexistent/baud\" can't be run there"),
        "{stderr}"
    );

    // A shell startup file printed something.
    let (code, _, stderr) = run(remote
        .baud(&["session", "list"])
        .env("FAKE_SSH_SAY", "Welcome!"));
    assert_eq!(code, 4, "{stderr}");
    assert!(stderr.contains("shell startup file"), "{stderr}");
}

#[test]
fn bad_hosts_are_usage_errors() {
    let remote = Remote::new();
    for host in [
        "-oProxyCommand=touch /tmp/x",
        "quic://far-away",
        "ssh://h:0",
    ] {
        let mut c = Command::new(env!("CARGO_BIN_EXE_baud"));
        c.env("BAUD_SSH", remote.path("ssh"))
            .args(["--host", host, "session", "list"]);
        let (code, _, stderr) = run(&mut c);
        assert_eq!(code, 2, "{host}: {stderr}");
    }
    let mut c = Command::new(env!("CARGO_BIN_EXE_baud"));
    c.args(["--host", "h", "--runtime-dir", "/x", "session", "list"]);
    assert_eq!(run(&mut c).0, 2);
    let mut c = Command::new(env!("CARGO_BIN_EXE_baud"));
    c.args(["--host", "h", "proxy"]);
    assert_eq!(run(&mut c).0, 2);
}

#[test]
fn the_proxy_passes_a_session_through() {
    // `baud proxy` alone, as ssh runs it: a handshake and a call in, their
    // answers out, then the end once stdin closes.
    let remote = Remote::started();
    let hello = Request::call::<Hello>(
        0,
        &HelloParams {
            protocol: SUPPORTED,
            client: Software {
                name: "t".into(),
                version: "0".into(),
            },
            framing: Framing::Lines,
        },
    );
    let input = format!(
        "{}\n{}\n",
        serde_json::to_string(&hello).unwrap(),
        r#"{"jsonrpc":"2.0","id":1,"method":"session.list"}"#
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_baud"))
        .arg("proxy")
        .env("XDG_RUNTIME_DIR", remote.path("run"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "{stdout} {:?}", out.stderr);
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    assert_eq!(lines[1]["id"], 1);
    assert!(lines[1]["result"]["sessions"].is_array(), "{stdout}");
}

// ---- The client core over ssh ----

/// A client core and what it said so far.
struct Shell {
    client: Client,
    events: Receiver<Event>,
}

impl Shell {
    fn start(dialer: SshDialer) -> Self {
        let (tx, events) = mpsc::channel();
        let config = EngineConfig {
            retry: RetryPolicy {
                max_delay: Duration::from_millis(100),
                ..RetryPolicy::default()
            },
            ..EngineConfig::default()
        };
        let client = Client::start(dialer, config, move |e| {
            let _ = tx.send(e);
        });
        Self { client, events }
    }

    #[track_caller]
    fn wait<R>(&mut self, what: &str, mut f: impl FnMut(&Event) -> Option<R>) -> R {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self
                .events
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no {what}"));
            if let Some(r) = f(&event) {
                return r;
            }
        }
    }

    fn wait_state(&mut self, what: &str, f: impl Fn(&ConnectionState) -> bool) {
        self.wait(what, |e| match e {
            Event::Connection(s) if f(s) => Some(()),
            _ => None,
        });
    }

    fn screen(&self, block: &BlockId) -> String {
        let block = block.clone();
        self.client.with(move |e| {
            let view = e.pane(&block).unwrap();
            let rows = view.terminal.map(|t| t.snapshot().rows);
            let texts: Vec<String> = rows.iter().flatten().map(|r| r.text()).collect();
            texts.join("\n").trim_end().to_owned()
        })
    }

    #[track_caller]
    fn wait_screen(&mut self, block: &BlockId, want: &str) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let screen = self.screen(block);
            if screen == want {
                return;
            }
            assert!(Instant::now() < deadline, "the screen stays {screen:?}");
            let _ = self.events.recv_timeout(Duration::from_millis(200));
        }
    }

    /// Starts a session and follows its block until it is live.
    fn open(&mut self) -> BlockId {
        let (tx, rx) = mpsc::channel();
        self.client.call::<SessionCreate>(
            SessionCreateParams {
                label: None,
                command: None,
            },
            move |r| {
                let _ = tx.send(r);
            },
        );
        let made = rx.recv_timeout(TIMEOUT).unwrap().unwrap();
        self.client.attach(made.session);
        let block = BlockId::from(made.block);
        self.client.watch(block.clone());
        self.wait_live(&block);
        block
    }

    fn wait_live(&mut self, block: &BlockId) {
        self.wait("a live pane", |e| match e {
            Event::Pane { block: b, state } if b == block && *state == PaneState::Live => Some(()),
            _ => None,
        });
    }

    fn type_line(&self, block: &BlockId, text: &str) {
        for c in text.chars() {
            self.client
                .key(block.clone(), KeyEvent::text(c.to_string()));
        }
        self.client
            .key(block.clone(), KeyEvent::press(Key::Enter, Mods::NONE));
    }
}

impl Remote {
    /// A program for the core's ssh. That inherits this process's
    /// environment, so this sets what the stand-in and the remote command
    /// need, rather than changing the test process's own.
    fn wrapper(&self, pid_file: &Path) -> PathBuf {
        let wrapper = self.path("ssh-wrapper");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexport XDG_RUNTIME_DIR='{}' FAKE_SSH_PID='{}'\nexec '{}' \"$@\"\n",
                self.path("run").display(),
                pid_file.display(),
                self.path("ssh").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        wrapper
    }
}

fn kill(pid_file: &Path) {
    let pid = std::fs::read_to_string(pid_file).unwrap();
    let status = Command::new("kill").arg(pid.trim()).status().unwrap();
    assert!(status.success());
}

#[test]
fn the_client_core_types_through_ssh_and_survives_a_lost_link() {
    let remote = Remote::started();
    let pid = remote.path("ssh-pid");
    let mut dialer = remote.dialer();
    dialer.target.program = remote.wrapper(&pid);

    let mut shell = Shell::start(dialer);
    shell.wait_state("connection", |s| *s == ConnectionState::Connected);
    let block = shell.open();
    shell.type_line(&block, "hello");
    // Echoed by the terminal, then by cat.
    shell.wait_screen(&block, "hello\nhello");

    // ssh dies: the client dials again, and what it types next arrives.
    kill(&pid);
    shell.wait_state("reconnecting", |s| {
        matches!(s, ConnectionState::Reconnecting { .. })
    });
    shell.wait_state("connection again", |s| *s == ConnectionState::Connected);
    shell.type_line(&block, "again");
    shell.wait_screen(&block, "hello\nhello\nagain\nagain");
}

/// Closing kills ssh, but not before the server has what was typed.
#[test]
fn closing_a_client_over_ssh_sends_what_was_typed() {
    let remote = Remote::started();
    let mut dialer = remote.dialer();
    dialer.target.program = remote.wrapper(&remote.path("ssh-pid"));
    let mut shell = Shell::start(dialer.clone());
    shell.wait_state("connection", |s| *s == ConnectionState::Connected);
    let block = shell.open();
    let mut want = String::new();
    // Which gets there first is a race without the wait: a few tries.
    for i in 0..10 {
        let line = format!("last words {i}");
        shell.type_line(&block, &line);
        drop(shell);
        shell = Shell::start(dialer.clone());
        shell.client.watch(block.clone());
        shell.wait_live(&block);
        want += &format!("{line}\n{line}\n");
        shell.wait_screen(&block, want.trim_end());
    }
}

#[test]
fn a_refused_login_stops_the_dialing() {
    let remote = Remote::new();
    let mut dialer = remote.dialer();
    let wrapper = remote.path("ssh-wrapper");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport FAKE_SSH_REFUSE=1\nexec '{}' \"$@\"\n",
            remote.path("ssh").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    dialer.target.program = wrapper;
    let mut shell = Shell::start(dialer);
    shell.wait("offline, not retrying", |e| match e {
        Event::Connection(ConnectionState::Offline {
            reason,
            retrying: false,
        }) => {
            assert!(reason.contains("Permission denied"), "{reason}");
            Some(())
        }
        _ => None,
    });
}
