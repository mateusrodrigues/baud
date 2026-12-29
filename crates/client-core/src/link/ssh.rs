//! The SSH bridge: a server on another machine, reached with the user's own
//! `ssh`.
//!
//! The client runs `ssh host baud proxy` and talks to the server through
//! its stdin and stdout; `baud proxy` passes the bytes to that machine's
//! local socket. ssh does the connecting and the authenticating, with the
//! user's keys, agent and `~/.ssh/config`, and the server then applies the
//! local socket's rules: it sees a local client run by whoever ssh logged
//! in as. Nothing here holds a key or a password.
//!
//! [`SshDialer`] is the [`Dial`] for it. [`connect`] is the same connection
//! for a client that runs its own reads and writes, as the CLI does.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use baud_proto::ErrorObject;
use baud_proto::local;
use baud_proto::methods::{Framing, HelloResult, Software};

use super::{Dial, HelloError, Link, StreamSink, StreamSource, hello};
use crate::connection::DialError;

/// The program run on the other end when the target names none: `baud` on
/// the PATH that ssh's non-interactive shell there has.
pub const DEFAULT_REMOTE_COMMAND: &str = "baud";

/// The environment variable that names another ssh program than `ssh` on
/// the PATH.
pub const SSH_PROGRAM_VAR: &str = "BAUD_SSH";

/// How long [`SshDialer`] waits from starting ssh to the handshake's
/// answer: long enough for a slow link and a hardware key's touch, short
/// enough that a stuck server isn't waited on forever.
const DIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// How much of ssh's stderr is kept, to say why it failed.
const STDERR_TAIL: usize = 4096;

/// What ssh is told on every connection. A command line option wins over
/// `~/.ssh/config`, so these override it.
///
/// - No terminal: the stream carries frames, not a person's typing.
/// - Give up a TCP connection after 10 s, and notice a dead link within
///   about 30 s (three 10 s keepalives without an answer), so the client
///   dials again rather than waiting for TCP to time out.
const SSH_OPTIONS: &[&str] = &[
    "-T",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=10",
    "-o",
    "ServerAliveCountMax=3",
];

/// A server on another machine, and how to reach it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshTarget {
    destination: String,
    /// The SSH port, when not the one ssh would pick.
    pub port: Option<u16>,
    /// Which server there, by name; its default one if `None`.
    pub server: Option<String>,
    /// The command that starts Baud's CLI there, as the remote shell reads
    /// it: [`DEFAULT_REMOTE_COMMAND`], or a path when `baud` isn't on the
    /// PATH of non-interactive shells there. ` proxy` and its options are
    /// added to it.
    pub remote_command: String,
    /// The ssh program: `ssh` on the PATH, or what [`SSH_PROGRAM_VAR`]
    /// names.
    pub program: PathBuf,
    /// Never ask for a password or a passphrase (ssh's `BatchMode`), for an
    /// app with no terminal to ask on: ssh fails instead, and the person
    /// sets up a key or an agent.
    pub batch: bool,
}

/// Why a target can't be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetError(pub String);

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TargetError {}

impl SshTarget {
    /// A target for `destination`: `host`, `user@host`, or a `Host` alias
    /// from the ssh config. It must not start with `-`, so it can never be
    /// read as one of ssh's options, and holds no spaces or control
    /// characters.
    pub fn new(destination: impl Into<String>) -> Result<Self, TargetError> {
        let destination = destination.into();
        check_destination(&destination)?;
        Ok(Self {
            destination,
            port: None,
            server: None,
            remote_command: DEFAULT_REMOTE_COMMAND.to_owned(),
            program: std::env::var_os(SSH_PROGRAM_VAR)
                .filter(|p| !p.is_empty())
                .map_or_else(|| PathBuf::from("ssh"), PathBuf::from),
            batch: false,
        })
    }

    /// Reads `ssh://[user@]host[:port]`, or `[user@]host` alone. An IPv6
    /// address with a port goes in brackets: `ssh://[::1]:2222`.
    pub fn parse(spec: &str) -> Result<Self, TargetError> {
        let Some(rest) = spec.strip_prefix("ssh://") else {
            if let Some((scheme, _)) = spec.split_once("://") {
                return Err(TargetError(format!(
                    "{scheme}:// isn't a way to reach a server; use ssh://[user@]host[:port]"
                )));
            }
            return Self::new(spec);
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (user, host) = match rest.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, rest),
        };
        let (host, port) = if let Some(inner) = host.strip_prefix('[') {
            let (addr, after) = inner
                .split_once(']')
                .ok_or_else(|| TargetError(format!("{spec:?}: a '[' without its ']'")))?;
            match after {
                "" => (addr, None),
                _ => match after.strip_prefix(':') {
                    Some(port) => (addr, Some(port)),
                    None => return Err(TargetError(format!("{spec:?}: text after ']'"))),
                },
            }
        } else {
            match host.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (host, None),
            }
        };
        let port = port
            .map(|p| {
                p.parse::<u16>()
                    .ok()
                    .filter(|&p| p != 0)
                    .ok_or_else(|| TargetError(format!("{spec:?}: {p:?} isn't a port")))
            })
            .transpose()?;
        if user == Some("") {
            return Err(TargetError(format!("{spec:?}: an empty user name")));
        }
        let destination = match user {
            Some(user) => format!("{user}@{host}"),
            None => host.to_owned(),
        };
        let mut target = Self::new(destination)?;
        target.port = port;
        Ok(target)
    }

    /// Who and where, as ssh is given it.
    pub fn destination(&self) -> &str {
        &self.destination
    }

    /// The command the remote shell runs.
    fn remote(&self) -> Result<String, TargetError> {
        if self.remote_command.trim().is_empty() {
            return Err(TargetError("the remote command is empty".into()));
        }
        let mut command = format!("{} proxy", self.remote_command);
        if let Some(server) = &self.server {
            if !local::is_valid_server_name(server) {
                return Err(TargetError(format!("invalid server name {server:?}")));
            }
            // One word with its option, so a name that starts with `-`
            // isn't read as an option of its own.
            command.push_str(" --server=");
            command.push_str(&shell_quote(server));
        }
        Ok(command)
    }

    /// The ssh command that runs `baud proxy` there.
    fn command(&self) -> Result<Command, TargetError> {
        // Checked again: the field can't change, but a clone made before a
        // bug fix shouldn't get through either.
        check_destination(&self.destination)?;
        let mut command = Command::new(&self.program);
        command.args(SSH_OPTIONS);
        if self.batch {
            command.args(["-o", "BatchMode=yes"]);
        }
        if let Some(port) = self.port {
            command.arg("-p").arg(port.to_string());
        }
        command
            .arg("--")
            .arg(&self.destination)
            .arg(self.remote()?)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(command)
    }
}

fn check_destination(destination: &str) -> Result<(), TargetError> {
    let bad = |why: &str| Err(TargetError(format!("{destination:?}: {why}")));
    if destination.is_empty() {
        return bad("no host");
    }
    if destination.starts_with('-') {
        return bad("a host can't start with '-'");
    }
    if destination
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return bad("a host can't hold spaces or control characters");
    }
    match destination.rsplit_once('@') {
        Some(("", _)) => return bad("an empty user name"),
        Some((_, "")) => return bad("no host after the user name"),
        Some((_, host)) if host.starts_with('-') => return bad("a host can't start with '-'"),
        _ => {}
    }
    Ok(())
}

/// Quotes `s` for a POSIX shell.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Why there is no connection.
#[derive(Debug)]
pub enum ConnectError {
    /// The target can't be used as it is.
    Target(TargetError),
    /// ssh couldn't be started.
    Spawn(PathBuf, io::Error),
    /// The server shares no protocol version with this build.
    Unsupported(ErrorObject),
    /// ssh, `baud proxy` or the handshake failed.
    Failed {
        /// For the person: what went wrong, with ssh's or the proxy's own
        /// words when they said any.
        message: String,
        /// Dialing again won't help until something changes: ssh refused
        /// the login or the host's key, or Baud isn't installed there.
        fatal: bool,
    },
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Target(e) => e.fmt(f),
            Self::Spawn(program, e) => write!(f, "cannot run {}: {e}", program.display()),
            Self::Unsupported(e) => write!(f, "{} ({})", e.message, e.code.name()),
            Self::Failed { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for ConnectError {}

impl From<ConnectError> for DialError {
    fn from(e: ConnectError) -> Self {
        let fatal = match &e {
            ConnectError::Target(_) | ConnectError::Unsupported(_) => true,
            // ssh can't be found, or isn't a program.
            ConnectError::Spawn(_, _) => true,
            ConnectError::Failed { fatal, .. } => *fatal,
        };
        DialError {
            message: e.to_string(),
            fatal,
        }
    }
}

/// An ssh connection past its handshake.
pub struct SshStream {
    /// The server's bytes. It may already hold some that came right behind
    /// the handshake's answer.
    pub reader: BufReader<ChildStdout>,
    pub writer: ChildStdin,
    pub hello: HelloResult,
    /// ssh itself.
    pub process: SshProcess,
}

/// The ssh process behind a connection. It is ended, and waited for, when
/// the last clone is dropped.
#[derive(Clone)]
pub struct SshProcess(Arc<Process>);

impl SshProcess {
    /// Ends the connection from any thread: ssh is killed, so a read or a
    /// write blocked on it fails.
    pub fn stop(&self) {
        self.0.kill();
    }
}

struct Process {
    child: Mutex<Child>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    /// Disconnected once stderr is at its end.
    stderr_done: Mutex<mpsc::Receiver<()>>,
}

impl Process {
    fn child(&self) -> MutexGuard<'_, Child> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn kill(&self) {
        let _ = self.child().kill();
    }

    /// Waits up to `timeout` for ssh to exit by itself, then kills it.
    fn finish(&self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child().try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => {}
                Ok(None) | Err(_) => break,
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.kill();
        let _ = self.child().wait();
        None
    }

    /// What ssh wrote on stderr, waiting up to `timeout` for the rest of it.
    fn stderr(&self, timeout: Duration) -> String {
        let done = self.stderr_done.lock().unwrap_or_else(|e| e.into_inner());
        let _ = done.recv_timeout(timeout);
        let tail = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&tail.iter().copied().collect::<Vec<u8>>()).into_owned()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap_or_else(|e| e.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Runs ssh to `target`, starts `baud proxy` there, and does the handshake
/// as `client`, asking for `framing`. Both sides use it from the next byte
/// on. With a `timeout`, ssh is killed if the handshake's answer hasn't
/// come by then; without one, ssh may wait as long as it likes, for a
/// password typed on the terminal, say.
pub fn connect(
    target: &SshTarget,
    client: Software,
    framing: Framing,
    timeout: Option<Duration>,
) -> Result<SshStream, ConnectError> {
    let mut command = target.command().map_err(ConnectError::Target)?;
    let mut child = command
        .spawn()
        .map_err(|e| ConnectError::Spawn(target.program.clone(), e))?;
    let (Some(mut writer), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        unreachable!("ssh's stdio is piped");
    };
    let tail = Arc::new(Mutex::new(VecDeque::new()));
    let (stderr_tx, stderr_done) = mpsc::channel();
    {
        let tail = Arc::clone(&tail);
        thread::spawn(move || {
            keep_tail(stderr, &tail);
            drop(stderr_tx);
        });
    }
    let process = SshProcess(Arc::new(Process {
        child: Mutex::new(child),
        stderr: tail,
        stderr_done: Mutex::new(stderr_done),
    }));

    let timed_out = Arc::new(AtomicBool::new(false));
    let (answered, waiting) = mpsc::channel::<()>();
    if let Some(timeout) = timeout {
        let process = process.clone();
        let timed_out = Arc::clone(&timed_out);
        thread::spawn(move || {
            if let Err(RecvTimeoutError::Timeout) = waiting.recv_timeout(timeout) {
                timed_out.store(true, Ordering::SeqCst);
                process.stop();
            }
        });
    }
    let mut reader = BufReader::new(stdout);
    let result = hello(&mut reader, &mut writer, client, framing);
    drop(answered);
    match result {
        Ok(hello) => Ok(SshStream {
            reader,
            writer,
            hello,
            process,
        }),
        Err(HelloError::Unsupported(e)) => Err(ConnectError::Unsupported(e)),
        Err(e) => {
            drop(writer);
            let status = process.0.finish(Duration::from_secs(2));
            let stderr = process.0.stderr(Duration::from_millis(500));
            let timeout = timeout.filter(|_| timed_out.load(Ordering::SeqCst));
            Err(failure(target, e, status, &stderr, timeout))
        }
    }
}

/// Keeps the last [`STDERR_TAIL`] bytes of `stderr` in `tail`, until its
/// end.
fn keep_tail(mut stderr: impl Read, tail: &Mutex<VecDeque<u8>>) {
    let mut buf = [0u8; 1024];
    loop {
        match stderr.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                tail.extend(&buf[..n]);
                let over = tail.len().saturating_sub(STDERR_TAIL);
                tail.drain(..over);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// What ssh says when dialing again can't help: the login or the host's key
/// was refused, or the command line or the config is wrong.
const FATAL_SSH_ERRORS: &[&str] = &[
    "Permission denied",
    "Host key verification failed",
    "REMOTE HOST IDENTIFICATION HAS CHANGED",
    "Bad configuration option",
    "Bad port",
    "command-line line",
];

/// Says why a connection failed, from the handshake's error, how ssh
/// exited and what it wrote on stderr.
fn failure(
    target: &SshTarget,
    e: HelloError,
    status: Option<ExitStatus>,
    stderr: &str,
    timed_out: Option<Duration>,
) -> ConnectError {
    let host = target.destination();
    let said = last_line(stderr);
    let with_said = |what: String| match said {
        Some(said) => format!("{what}: {said}"),
        None => what,
    };
    if let Some(timeout) = timed_out {
        return ConnectError::Failed {
            message: with_said(format!(
                "{host}: no answer from the server within {} s",
                timeout.as_secs()
            )),
            fatal: false,
        };
    }
    let (message, fatal) = match status.and_then(|s| s.code()) {
        // ssh's own failure.
        Some(255) => (
            with_said(format!("ssh to {host} failed")),
            FATAL_SSH_ERRORS.iter().any(|p| stderr.contains(p)),
        ),
        // The remote shell found no such command.
        Some(127) => (
            with_said(format!(
                "{host}: {:?} isn't there (is Baud installed, and on the PATH of \
                 non-interactive shells?)",
                target.remote_command
            )),
            true,
        ),
        // Found, but it can't be run (not executable, or a shell that
        // reports a missing file to `exec` this way).
        Some(126) => (
            with_said(format!(
                "{host}: {:?} can't be run there (is Baud installed?)",
                target.remote_command
            )),
            true,
        ),
        // Something there wrote to stdout before baud proxy did: a shell
        // startup file, most often. It will do it again.
        _ if matches!(e, HelloError::NotBaud(_)) => (
            format!(
                "{host}: {e}; something there printed text before baud proxy started \
                 (a shell startup file that writes to stdout?)"
            ),
            true,
        ),
        // `baud proxy` said why, as the CLI does: no server is running
        // there, say. That can change by itself.
        Some(code) if code != 0 => (
            with_said(format!("{host}: baud proxy failed (exit status {code})")),
            false,
        ),
        _ => (with_said(format!("{host}: handshake failed: {e}")), false),
    };
    ConnectError::Failed { message, fatal }
}

/// The last line with any text in it, trimmed.
fn last_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).rfind(|l| !l.is_empty())
}

/// Dials a server on another machine with ssh.
#[derive(Clone, Debug)]
pub struct SshDialer {
    pub target: SshTarget,
    /// How the app names itself in the handshake.
    pub client: Software,
}

impl Dial for SshDialer {
    fn dial(&self) -> Result<Link, DialError> {
        let SshStream {
            reader,
            writer,
            hello,
            process,
        } = connect(
            &self.target,
            self.client.clone(),
            Framing::Frames,
            Some(DIAL_TIMEOUT),
        )?;
        Ok(Link {
            hello,
            source: Box::new(StreamSource(reader)),
            sink: Box::new(StreamSink(writer)),
            stop: Box::new(move || process.stop()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_parse_like_ssh_urls() {
        for (spec, destination, port) in [
            ("host", "host", None),
            ("me@host", "me@host", None),
            ("ssh://host", "host", None),
            ("ssh://host/", "host", None),
            ("ssh://me@host:2222", "me@host", Some(2222)),
            ("ssh://me@[::1]:2222", "me@::1", Some(2222)),
            ("ssh://[fe80::1]", "fe80::1", None),
            ("ssh://a@b@host", "a@b@host", None),
            ("my-alias", "my-alias", None),
        ] {
            let t = SshTarget::parse(spec).unwrap_or_else(|e| panic!("{spec}: {e}"));
            assert_eq!((t.destination(), t.port), (destination, port), "{spec}");
        }
    }

    #[test]
    fn bad_targets_are_refused() {
        for spec in [
            "",
            "-oProxyCommand=evil",
            "ssh://-oProxyCommand=evil",
            "ssh://@host",
            "me@",
            "@host",
            "me@-oProxyCommand=evil",
            "ssh://host:0",
            "ssh://host:99999",
            "ssh://host:x",
            "ssh://[::1",
            "ssh://[::1]x",
            "two words",
            "line\nbreak",
            "quic://host",
        ] {
            assert!(SshTarget::parse(spec).is_err(), "{spec:?} was accepted");
        }
    }

    fn args(target: &SshTarget) -> Vec<String> {
        target
            .command()
            .unwrap()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn the_destination_comes_after_the_options_end() {
        let mut t = SshTarget::parse("ssh://me@host:2222").unwrap();
        t.server = Some("work".into());
        t.batch = true;
        let args = args(&t);
        let end = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[end + 1..], ["me@host", "baud proxy --server='work'"]);
        assert!(args[..end].windows(2).any(|w| w == ["-p", "2222"]));
        assert!(args[..end].windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert!(args.contains(&"-T".to_owned()));
    }

    #[test]
    fn the_remote_command_is_the_targets() {
        let mut t = SshTarget::new("host").unwrap();
        t.remote_command = "~/.cargo/bin/baud".into();
        assert_eq!(args(&t).last().unwrap(), "~/.cargo/bin/baud proxy");
        t.server = Some("-work".into());
        assert_eq!(
            args(&t).last().unwrap(),
            "~/.cargo/bin/baud proxy --server='-work'"
        );
        t.server = Some("x'; rm -rf ~".into());
        assert!(t.command().is_err());
        t.server = None;
        t.remote_command = " ".into();
        assert!(t.command().is_err());
    }

    #[test]
    fn quoting_survives_quotes() {
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[cfg(unix)]
    fn exit(code: i32) -> Option<ExitStatus> {
        use std::os::unix::process::ExitStatusExt;
        Some(ExitStatus::from_raw(code << 8))
    }

    #[cfg(unix)]
    #[test]
    fn failures_say_why_and_whether_to_try_again() {
        let t = SshTarget::new("me@host").unwrap();
        let closed = || HelloError::Failed("closed".into());
        for (status, stderr, says, fatal) in [
            (
                exit(255),
                "me@host: Permission denied (publickey).\n",
                "ssh to me@host failed: me@host: Permission denied (publickey).",
                true,
            ),
            (
                exit(255),
                "@@@@\nWARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!\n...\nHost key verification failed.\n",
                "Host key verification failed.",
                true,
            ),
            (
                exit(255),
                "ssh: connect to host host port 22: Connection refused\n",
                "Connection refused",
                false,
            ),
            (exit(127), "sh: baud: not found\n", "isn't there", true),
            (
                exit(126),
                "sh: baud: Permission denied\n",
                "can't be run there",
                true,
            ),
            (
                exit(4),
                "baud: no server is listening on /run/user/1000/baud/default.sock\n",
                "baud proxy failed (exit status 4): baud: no server is listening",
                false,
            ),
            (exit(0), "", "handshake failed: closed", false),
        ] {
            let ConnectError::Failed { message, fatal: f } =
                failure(&t, closed(), status, stderr, None)
            else {
                panic!("not a failure");
            };
            assert!(message.contains(says), "{message:?} lacks {says:?}");
            assert_eq!(f, fatal, "{message}");
        }
        let ConnectError::Failed { message, fatal } = failure(
            &t,
            HelloError::NotBaud("a bad message: x".into()),
            exit(0),
            "",
            None,
        ) else {
            panic!("not a failure");
        };
        assert!(message.contains("shell startup file"), "{message}");
        assert!(fatal);
        let ConnectError::Failed { message, fatal } =
            failure(&t, closed(), None, "", Some(Duration::from_secs(30)))
        else {
            panic!("not a failure");
        };
        assert!(message.contains("within 30 s"), "{message}");
        assert!(!fatal);
    }
}
