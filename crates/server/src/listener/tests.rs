//! Unit tests that need the listener's internals. Filesystem and
//! end-to-end cases live in `tests/listener.rs`.

use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;

use super::*;

/// A private (0700) scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "baud-ut-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn runtime_dir_var_must_be_absolute() {
    assert!(matches!(
        ListenerConfig::from_runtime_dir_var(None),
        Err(BindError::NoRuntimeDir)
    ));
    assert!(matches!(
        ListenerConfig::from_runtime_dir_var(Some("".into())),
        Err(BindError::NoRuntimeDir)
    ));
    assert!(matches!(
        ListenerConfig::from_runtime_dir_var(Some("run/user/1000".into())),
        Err(BindError::NoRuntimeDir)
    ));
    let config = ListenerConfig::from_runtime_dir_var(Some("/run/user/1000".into())).unwrap();
    assert_eq!(
        config.socket_path(),
        Path::new("/run/user/1000/baud/default.sock")
    );
}

#[test]
#[should_panic(expected = "invalid server name")]
fn server_name_cannot_escape_the_directory() {
    let _ = ListenerConfig::new("/run").name("../x");
}

#[test]
fn authorize_admits_only_the_same_uid() {
    let peer = |uid| PeerCredentials {
        uid,
        gid: uid,
        pid: Some(42),
    };
    assert!(authorize(peer(1000), 1000).is_ok());
    // Root is another user like any other.
    assert!(matches!(
        authorize(peer(0), 1000),
        Err(Rejection::WrongUid { expected: 1000, .. })
    ));
    assert!(authorize(peer(1001), 1000).is_err());
    assert!(authorize(peer(1000), 0).is_err());
}

/// A real connection from this process (our uid) is turned away when the
/// listener is told to admit another uid: the same path a foreign peer
/// takes, without needing root to make one.
#[test]
fn peer_with_another_uid_is_disconnected() {
    let scratch = Scratch::new();
    let mut listener = Listener::bind(&ListenerConfig::new(&scratch.0)).unwrap();
    let our_uid = listener.allowed_uid();
    let other_uid = our_uid.wrapping_add(1);
    listener.set_allowed_uid_for_test(other_uid);

    let path = listener.path().to_owned();
    let client = thread::spawn(move || {
        let mut stream = UnixStream::connect(path).unwrap();
        let mut buf = [0u8; 1];
        // The server closes the connection: EOF (or a reset).
        matches!(stream.read(&mut buf), Ok(0) | Err(_))
    });

    match listener.accept() {
        Err(AcceptError::Rejected(Rejection::WrongUid { peer, expected })) => {
            assert_eq!(peer.uid, our_uid);
            assert_eq!(expected, other_uid);
            // Only Linux and Android report the peer's pid.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            assert_eq!(peer.pid, Some(std::process::id() as i32));
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
    assert!(
        client.join().unwrap(),
        "client saw the connection stay open"
    );
}

#[test]
fn serve_reports_rejections_to_the_handler() {
    struct Recorder {
        rejected: Vec<u32>,
    }
    impl Handler for Recorder {
        fn connected(&mut self, _: Connection) -> ControlFlow<()> {
            panic!("a foreign peer got through");
        }
        fn rejected(&mut self, r: &Rejection) -> ControlFlow<()> {
            if let Rejection::WrongUid { peer, .. } = r {
                self.rejected.push(peer.uid);
            }
            ControlFlow::Break(())
        }
    }

    let scratch = Scratch::new();
    let mut listener = Listener::bind(&ListenerConfig::new(&scratch.0)).unwrap();
    let our_uid = listener.allowed_uid();
    listener.set_allowed_uid_for_test(our_uid.wrapping_add(1));
    let _client = UnixStream::connect(listener.path()).unwrap();

    let mut recorder = Recorder { rejected: vec![] };
    listener.serve(&mut recorder).unwrap();
    assert_eq!(recorder.rejected, [our_uid]);
}
