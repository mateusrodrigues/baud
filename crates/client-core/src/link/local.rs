//! The local socket: a server on this machine, run by this user.

use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use baud_proto::methods::{Framing, Hello, HelloParams, HelloResult, Software};
use baud_proto::version::SUPPORTED;
use baud_proto::{ErrorCode, ErrorObject, Message, Outcome, Request, Response};

use super::{Dial, Link, StreamSink, StreamSource};
use crate::connection::DialError;

/// The longest handshake answer read: as long as a control message may be.
const MAX_HELLO: u64 = 1 << 20;

/// How long [`LocalDialer`] waits for the handshake's answer. A server that
/// is there but stuck must not look like one that is slow forever.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Why there is no connection.
#[derive(Debug)]
pub enum ConnectError {
    /// Nobody listens on the socket.
    NotListening(PathBuf),
    /// The connection failed otherwise.
    Io(PathBuf, io::Error),
    /// The server runs as another user, or it can't be told. Whoever owns
    /// the socket would see every call, commands and all, so nothing was
    /// sent. (The server makes the same check on its side.)
    Peer(String),
    /// The server shares no protocol version with this build.
    Unsupported(ErrorObject),
    /// The handshake failed: the connection broke, the server is shutting
    /// down, or what answered isn't a Baud server.
    Handshake(PathBuf, String),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotListening(path) => write!(
                f,
                "no server is listening on {} (is baud-server running?)",
                path.display()
            ),
            Self::Io(path, e) => write!(f, "cannot connect to {}: {e}", path.display()),
            Self::Peer(why) => f.write_str(why),
            Self::Unsupported(e) => write!(f, "{} ({})", e.message, e.code.name()),
            Self::Handshake(path, e) => {
                write!(f, "{}: handshake failed: {e}", path.display())
            }
        }
    }
}

impl std::error::Error for ConnectError {}

impl From<ConnectError> for DialError {
    fn from(e: ConnectError) -> Self {
        DialError {
            fatal: matches!(e, ConnectError::Peer(_) | ConnectError::Unsupported(_)),
            message: e.to_string(),
        }
    }
}

/// Connects to the socket at `path`, checks that this user runs the server
/// behind it, and does the handshake as `client`, asking for `framing`.
/// Both sides use it from the next byte on. With a `timeout`, a read of the
/// handshake's answer that takes longer fails.
pub fn connect(
    path: &Path,
    client: Software,
    framing: Framing,
    timeout: Option<Duration>,
) -> Result<(BufReader<UnixStream>, HelloResult), ConnectError> {
    let stream = UnixStream::connect(path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            ConnectError::NotListening(path.into())
        }
        _ => ConnectError::Io(path.into(), e),
    })?;
    check_peer(&stream, path)?;
    let failed = |e: String| ConnectError::Handshake(path.into(), e);
    let io_failed = |e: io::Error| failed(e.to_string());
    stream.set_read_timeout(timeout).map_err(io_failed)?;

    // The handshake is a line each way, whatever comes after it.
    let request = Request::call::<Hello>(
        0,
        &HelloParams {
            protocol: SUPPORTED,
            client,
            framing,
        },
    );
    let mut line = serde_json::to_string(&request).expect("a request serializes to JSON");
    line.push('\n');
    (&stream).write_all(line.as_bytes()).map_err(io_failed)?;
    let mut reader = BufReader::new(stream);
    let mut answer = String::new();
    (&mut reader)
        .take(MAX_HELLO)
        .read_line(&mut answer)
        .map_err(io_failed)?;
    if !answer.ends_with('\n') {
        return Err(failed(
            "the server closed the connection without answering".into(),
        ));
    }
    let response = match Message::parse(&answer) {
        Ok(Message::Response(r)) => r,
        Ok(_) => return Err(failed("the answer isn't a response".into())),
        Err((_, e)) => return Err(failed(format!("a bad message: {}", e.message))),
    };
    let hello = match response {
        Response {
            outcome: Outcome::Error(e),
            ..
        } if e.code == ErrorCode::UnsupportedVersion => return Err(ConnectError::Unsupported(e)),
        r => r
            .into_result::<Hello>()
            .map_err(|e| failed(format!("{} ({})", e.message, e.code.name())))?,
    };
    reader.get_ref().set_read_timeout(None).map_err(io_failed)?;
    Ok((reader, hello))
}

/// Refuses a server that runs as another user.
fn check_peer(stream: &UnixStream, path: &Path) -> Result<(), ConnectError> {
    let uid = rustix::process::geteuid().as_raw();
    let peer = peer_uid(stream).map_err(|e| {
        ConnectError::Peer(format!(
            "cannot tell who runs the server on {}: {e}",
            path.display()
        ))
    })?;
    if peer != uid {
        return Err(ConnectError::Peer(format!(
            "the server on {} runs as uid {peer}, not as this user (uid {uid}); not talking to it",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    Ok(rustix::net::sockopt::socket_peercred(stream)?.uid.as_raw())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: the descriptor is valid while `stream` is borrowed, and
    // `uid`/`gid` are valid out-pointers.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

/// Dials the server on a local socket.
#[derive(Clone, Debug)]
pub struct LocalDialer {
    /// The socket: `baud_proto::local` finds the default one.
    pub path: PathBuf,
    /// How the app names itself in the handshake.
    pub client: Software,
}

impl Dial for LocalDialer {
    fn dial(&self) -> Result<Link, DialError> {
        let (reader, hello) = connect(
            &self.path,
            self.client.clone(),
            Framing::Frames,
            Some(HELLO_TIMEOUT),
        )?;
        let clone = || {
            reader
                .get_ref()
                .try_clone()
                .map_err(|e| ConnectError::Io(self.path.clone(), e))
        };
        let (sink, stop) = (clone()?, clone()?);
        Ok(Link {
            hello,
            source: Box::new(StreamSource(reader)),
            sink: Box::new(StreamSink(sink)),
            stop: Box::new(move || {
                let _ = stop.shutdown(Shutdown::Both);
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("baud-link-{}-{n}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Dials something that reads the hello, answers with `answer` and
    /// hangs up, or says nothing and waits if there is no answer.
    fn dial(answer: Option<&'static str>) -> ConnectError {
        let dir = Scratch::new();
        let path = dir.0.join("sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            reader.read_line(&mut String::new()).unwrap();
            match answer {
                Some(a) => reader.get_mut().write_all(a.as_bytes()).unwrap(),
                // Until the client gives up.
                None => drop(reader.read(&mut [0])),
            }
        });
        let me = Software {
            name: "test".into(),
            version: "0".into(),
        };
        let timeout = Duration::from_millis(50);
        let e = connect(&path, me, Framing::Frames, Some(timeout)).map(|_| ());
        server.join().unwrap();
        e.unwrap_err()
    }

    #[test]
    fn a_failed_handshake_says_why_and_whether_to_try_again() {
        let error = |code: ErrorCode| {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":0,\"error\":{{\"code\":{},\"message\":\"no\"}}}}\n",
                code.code()
            )
            .leak() as &'static str
        };
        for (answer, says, fatal) in [
            (None, "handshake failed", false),
            (Some(""), "closed the connection", false),
            (Some("half a li"), "closed the connection", false),
            (Some("HTTP/1.1 400\n"), "a bad message", false),
            (
                Some("{\"jsonrpc\":\"2.0\",\"method\":\"x\"}\n"),
                "isn't a response",
                false,
            ),
            (Some(error(ErrorCode::InternalError)), "no (internal", false),
            (
                Some(error(ErrorCode::UnsupportedVersion)),
                "no (unsup",
                true,
            ),
        ] {
            let e = DialError::from(dial(answer));
            assert!(e.message.contains(says), "{answer:?}: {}", e.message);
            assert_eq!(e.fatal, fatal, "{answer:?}");
        }
    }

    #[test]
    fn nobody_listening_is_not_fatal() {
        let dir = Scratch::new();
        let dialer = LocalDialer {
            path: dir.0.join("sock"),
            client: Software {
                name: "test".into(),
                version: "0".into(),
            },
        };
        let Err(e) = dialer.dial() else {
            panic!("connected to nothing");
        };
        assert!(e.message.starts_with("no server is listening on "));
        assert!(!e.fatal);
    }
}
