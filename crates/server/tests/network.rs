//! The QUIC listener end to end: a real server with its network listener
//! on loopback, and clients built from `baud-transport`, as a paired device
//! would be.
//!
//! Ported from the rustls spike (`spikes/rustls-rpk/tests`, issue #8): the
//! negative handshake cases (unpinned keys both ways, wrong key types, no
//! certificate fallback, no client key, wrong or missing ALPN) and the
//! resumption gap on both sides. Every listener binds 127.0.0.1 and
//! requires a pinned key; none runs without key authentication.

#![cfg(unix)]

use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baud_auth::{KeyAlgorithm, PublicKey, SigningKey};
use baud_proto::frame::{self, Frame, FrameType, PaneHandle, SnapshotHeader};
use baud_proto::methods::block::SubscribeResult;
use baud_proto::methods::session::SessionCreateResult;
use baud_proto::{ErrorCode, PROTOCOL_VERSION};
use baud_server::daemon::{Daemon, DaemonConfig, ShutdownHandle, StartError};
use baud_server::listener::BindError;
use baud_server::network::{NetworkConfig, NetworkStats, scopes};
use baud_server::pty::PtyCommand;
use baud_transport::client::{Connector, Server as Target};
use baud_transport::{ALPN, KeySigner, SERVER_NAME, close};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(10);

// ---- Keys ----

fn key(alg: KeyAlgorithm) -> Arc<SigningKey> {
    Arc::new(SigningKey::generate(alg).unwrap())
}

fn signer(k: &Arc<SigningKey>) -> Arc<dyn KeySigner> {
    Arc::clone(k) as Arc<dyn KeySigner>
}

/// A key made by rcgen (for certificates and P-384), as PKCS#8 and SPKI.
struct RawKey {
    pkcs8: Vec<u8>,
    spki: Vec<u8>,
    alg: &'static rcgen::SignatureAlgorithm,
}

impl RawKey {
    fn generate(alg: &'static rcgen::SignatureAlgorithm) -> Self {
        use rcgen::PublicKeyData;
        let kp = rcgen::KeyPair::generate_for(alg).unwrap();
        Self {
            pkcs8: kp.serialize_der(),
            spki: kp.subject_public_key_info(),
            alg,
        }
    }

    fn private(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.pkcs8.clone()))
    }

    /// As an RFC 7250 raw public key.
    fn raw(&self) -> Arc<rustls::sign::CertifiedKey> {
        let signer = baud_transport::provider()
            .key_provider
            .load_private_key(self.private())
            .unwrap();
        Arc::new(rustls::sign::CertifiedKey::new(
            vec![CertificateDer::from(self.spki.clone())],
            signer,
        ))
    }

    /// Wrapped in a self-signed X.509 certificate.
    fn cert(&self) -> CertificateDer<'static> {
        let kp = rcgen::KeyPair::from_pkcs8_der_and_sign_algo(
            &PrivatePkcs8KeyDer::from(self.pkcs8.as_slice()),
            self.alg,
        )
        .unwrap();
        let params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.self_signed(&kp).unwrap().into()
    }

    fn public(&self) -> PublicKey {
        PublicKey::from_spki_der(&self.spki).unwrap()
    }
}

// ---- A server with its network listener ----

struct Dirs {
    root: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-net-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b.create(&root).unwrap();
        b.create(root.join("run")).unwrap();
        Self {
            root: std::fs::canonicalize(root).unwrap(),
        }
    }

    fn devices(&self) -> PathBuf {
        self.root.join("authorized_devices")
    }

    fn config(&self) -> DaemonConfig {
        let mut config =
            DaemonConfig::named("default", self.root.join("run"), &self.root.join("state"))
                .unwrap();
        config.command = PtyCommand::new("cat");
        let mut network = NetworkConfig::new(self.devices(), self.root.join("host_key"));
        network.bind = "127.0.0.1:0".parse().unwrap();
        network.reload_interval = Duration::from_millis(20);
        config.network = Some(network);
        config
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Writes authorized_devices (atomically, mode 0600).
fn write_devices(path: &Path, devices: &[(&PublicKey, &str)]) {
    let mut text = String::from("# test devices\n");
    for (i, (key, scope)) in devices.iter().enumerate() {
        text.push_str(&format!(
            "{} label=\"device {i}\" scope={scope} added=2026-12-11\n",
            key.to_openssh()
        ));
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::rename(tmp, path).unwrap();
}

struct Net {
    _dirs: Dirs,
    devices: PathBuf,
    addr: SocketAddr,
    host: PublicKey,
    stats: Arc<NetworkStats>,
    shutdown: ShutdownHandle,
    thread: Option<JoinHandle<Result<(), StartError>>>,
}

impl Net {
    fn start(devices: &[(&PublicKey, &str)]) -> Self {
        let dirs = Dirs::new();
        write_devices(&dirs.devices(), devices);
        let daemon = Daemon::start(dirs.config()).unwrap();
        let addr = daemon.network_addr().unwrap();
        assert!(addr.ip().is_loopback());
        let host = daemon.host_key().unwrap().clone();
        let stats = daemon.network_stats().unwrap();
        let shutdown = daemon.shutdown_handle();
        let thread = thread::spawn(move || daemon.run());
        Self {
            devices: dirs.devices(),
            _dirs: dirs,
            addr,
            host,
            stats,
            shutdown,
            thread: Some(thread),
        }
    }

    fn get(&self, counter: impl Fn(&NetworkStats) -> &std::sync::atomic::AtomicU64) -> u64 {
        NetworkStats::get(counter(&self.stats))
    }

    /// Rewrites authorized_devices and waits until the server reloaded it.
    async fn set_devices(&self, devices: &[(&PublicKey, &str)]) {
        let before = self.get(|s| &s.reloads);
        write_devices(&self.devices, devices);
        let start = Instant::now();
        while self.get(|s| &s.reloads) == before {
            assert!(start.elapsed() < TIMEOUT, "the server didn't reload");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn target(&self) -> Target<'_> {
        Target {
            id: "test",
            addr: self.addr,
            pins: std::slice::from_ref(&self.host),
        }
    }

    fn stop(mut self) {
        self.shutdown.shutdown();
        self.thread.take().unwrap().join().unwrap().unwrap();
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        if let Some(t) = self.thread.take() {
            self.shutdown.shutdown();
            let _ = t.join();
        }
    }
}

fn connector(device: &Arc<SigningKey>) -> Connector {
    Connector::bind("127.0.0.1:0".parse().unwrap(), signer(device)).unwrap()
}

// ---- A client speaking the control and data plane over QUIC ----

/// A stream's bytes, read as lines (the handshake) or frames.
struct Incoming {
    recv: quinn::RecvStream,
    buf: Vec<u8>,
}

impl Incoming {
    fn new(recv: quinn::RecvStream) -> Self {
        Self {
            recv,
            buf: Vec::new(),
        }
    }

    async fn more(&mut self) -> Result<bool, String> {
        let mut chunk = [0u8; 16384];
        match timeout(TIMEOUT, self.recv.read(&mut chunk)).await {
            Err(_) => Err("timed out".into()),
            Ok(Err(e)) => Err(e.to_string()),
            Ok(Ok(None)) => Ok(false),
            Ok(Ok(Some(n))) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
        }
    }

    async fn line(&mut self) -> Result<Value, String> {
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=i).collect();
                return serde_json::from_slice(&line).map_err(|e| e.to_string());
            }
            if !self.more().await? {
                return Err("the stream ended".into());
            }
        }
    }

    /// The next frame, or `None` at the end of the stream.
    async fn frame(&mut self) -> Result<Option<Frame>, String> {
        loop {
            if let Some((f, n)) = frame::decode(&self.buf).map_err(|e| e.to_string())? {
                self.buf.drain(..n);
                return Ok(Some(f));
            }
            if !self.more().await? {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err("the stream ended in a frame".into())
                };
            }
        }
    }
}

struct Client {
    conn: quinn::Connection,
    control: quinn::SendStream,
    replies: Incoming,
    input: Option<quinn::SendStream>,
    next_id: i64,
    /// Error responses with a `null` id that came while waiting for a
    /// reply: errors about frames, such as refused input.
    frame_errors: Vec<Value>,
}

impl Client {
    /// Connects and says hello, asking for frames.
    async fn connect(connector: &Connector, target: &Target<'_>) -> Result<Self, String> {
        let conn = connector
            .connect(target)
            .map_err(|e| e.to_string())?
            .await
            .map_err(|e| e.to_string())?;
        Self::hello(conn).await
    }

    async fn hello(conn: quinn::Connection) -> Result<Self, String> {
        let (mut control, recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
        let hello = json!({"jsonrpc": "2.0", "id": 0, "method": "server.hello", "params": {
            "protocol": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION},
            "client": {"name": "baud-test", "version": "0"},
            "framing": "frames"}});
        let mut line = serde_json::to_vec(&hello).unwrap();
        line.push(b'\n');
        control.write_all(&line).await.map_err(|e| e.to_string())?;
        let mut replies = Incoming::new(recv);
        let r = replies.line().await?;
        if r["result"]["protocol"] != json!(PROTOCOL_VERSION) {
            return Err(format!("hello failed: {r}"));
        }
        Ok(Self {
            conn,
            control,
            replies,
            input: None,
            next_id: 1,
            frame_errors: Vec::new(),
        })
    }

    /// Sends a request and returns the whole response.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let bytes = Frame::Control(req.to_string()).to_bytes().unwrap();
        self.control
            .write_all(&bytes)
            .await
            .map_err(|e| e.to_string())?;
        loop {
            match self.replies.frame().await? {
                Some(Frame::Control(text)) => {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    if v["id"] == json!(id) {
                        return Ok(v);
                    }
                    if v["id"].is_null() {
                        self.frame_errors.push(v["error"].clone());
                    }
                }
                Some(other) => return Err(format!("{other:?} on the control stream")),
                None => return Err("the control stream ended".into()),
            }
        }
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        let r = self.call(method, params).await.unwrap();
        assert!(r.get("error").is_none(), "{method}: {r}");
        r["result"].clone()
    }

    async fn err(&mut self, method: &str, params: Value) -> Value {
        let r = self.call(method, params).await.unwrap();
        r["error"].clone()
    }

    /// Sends a frame on the input stream, opening it first.
    async fn send_input(&mut self, frame: &Frame) {
        if self.input.is_none() {
            self.input = Some(self.conn.open_uni().await.unwrap());
        }
        let bytes = frame.to_bytes().unwrap();
        self.input
            .as_mut()
            .unwrap()
            .write_all(&bytes)
            .await
            .unwrap();
    }
}

/// How the client's connection ended.
async fn closed_code(conn: &quinn::Connection) -> Option<u32> {
    match timeout(TIMEOUT, conn.closed()).await.unwrap() {
        quinn::ConnectionError::ApplicationClosed(c) => {
            u32::try_from(c.error_code.into_inner()).ok()
        }
        _ => None,
    }
}

// ---- End to end ----

/// A paired device attaches over QUIC: hello, control calls, then a pane
/// on its own server stream, input on the client's input stream, and the
/// echo back on the pane's stream. Both key types.
#[tokio::test(flavor = "multi_thread")]
async fn paired_device_attaches_over_quic() {
    for alg in [KeyAlgorithm::Ed25519, KeyAlgorithm::P256] {
        let device = key(alg);
        let net = Net::start(&[(device.public_key(), "full")]);
        let connector = connector(&device);
        let mut c = Client::connect(&connector, &net.target()).await.unwrap();

        // The server is the pinned one, over ALPN baud/1.
        assert_eq!(baud_transport::peer_key(&c.conn).as_ref(), Some(&net.host));
        assert_eq!(baud_transport::alpn(&c.conn).as_deref(), Some(ALPN));

        let methods = c.ok("api.list", json!({})).await;
        assert!(methods["methods"].as_array().unwrap().len() > 3);
        let new: SessionCreateResult =
            serde_json::from_value(c.ok("session.create", json!({"label": "net"})).await).unwrap();
        let list = c.ok("session.list", json!({})).await;
        assert!(list.to_string().contains(&new.session), "{list}");

        // Attach: the snapshot comes on a stream of its own.
        let sub: SubscribeResult =
            serde_json::from_value(c.ok("block.subscribe", json!({"block": new.block})).await)
                .unwrap();
        let pane = PaneHandle::new(sub.pane).unwrap();
        let mut stream = Incoming::new(
            timeout(TIMEOUT, c.conn.accept_uni())
                .await
                .unwrap()
                .unwrap(),
        );
        let mut snapshot = Vec::new();
        let offset = loop {
            match stream.frame().await.unwrap() {
                Some(Frame::Snapshot {
                    pane: p,
                    offset,
                    more,
                    data,
                }) => {
                    assert_eq!(p, pane);
                    snapshot.extend_from_slice(&data);
                    if !more {
                        break offset;
                    }
                }
                other => panic!("{alg:?}: expected a snapshot, got {other:?}"),
            }
        };
        SnapshotHeader::parse(&snapshot).unwrap();
        c.send_input(&Frame::Ack {
            pane,
            acked: FrameType::Snapshot,
            seq: offset,
        })
        .await;

        // Type into the pane; `cat` and the terminal echo it back.
        c.send_input(&Frame::Input {
            pane,
            offset: 0,
            data: b"over-quic\n".to_vec(),
        })
        .await;
        let mut output = Vec::new();
        while !String::from_utf8_lossy(&output).contains("over-quic") {
            match stream.frame().await.unwrap() {
                Some(Frame::Output {
                    pane: p,
                    offset,
                    data,
                }) => {
                    assert_eq!(p, pane);
                    c.send_input(&Frame::Ack {
                        pane,
                        acked: FrameType::Output,
                        seq: offset,
                    })
                    .await;
                    output.extend_from_slice(&data);
                }
                other => panic!("{alg:?}: expected output, got {other:?}"),
            }
        }

        // Unsubscribing finishes the pane's stream.
        c.ok("block.unsubscribe", json!({"pane": pane.get()})).await;
        while let Some(f) = stream.frame().await.unwrap() {
            assert!(matches!(f, Frame::Output { .. }), "{f:?}");
        }
        assert_eq!(net.get(|s| &s.served), 1);
        assert_eq!(net.get(|s| &s.failed_handshakes), 0);
        c.conn.close(0u32.into(), b"");
        net.stop();
    }
}

/// The last reply before the server ends a connection reaches the client:
/// here `unsupported_version`, on the control stream.
#[tokio::test(flavor = "multi_thread")]
async fn unsupported_version_reaches_the_client() {
    let device = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(device.public_key(), "full")]);
    let conn = connector(&device)
        .connect(&net.target())
        .unwrap()
        .await
        .unwrap();
    let (mut control, recv) = conn.open_bi().await.unwrap();
    let hello = json!({"jsonrpc": "2.0", "id": 0, "method": "server.hello", "params": {
        "protocol": {"min": 999, "max": 999},
        "client": {"name": "baud-test", "version": "0"}}});
    control
        .write_all(format!("{hello}\n").as_bytes())
        .await
        .unwrap();
    let r = Incoming::new(recv).line().await.unwrap();
    assert_eq!(
        r["error"]["code"],
        json!(ErrorCode::UnsupportedVersion.code()),
        "{r}"
    );
    assert_eq!(closed_code(&conn).await, Some(close::NORMAL));
    net.stop();
}

/// The device key, not the address, is the identity: the client moves to
/// a new UDP socket mid-connection and carries on.
#[tokio::test(flavor = "multi_thread")]
async fn connection_survives_migration() {
    let device = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(device.public_key(), "full")]);
    let connector = connector(&device);
    let mut c = Client::connect(&connector, &net.target()).await.unwrap();
    c.ok("session.list", json!({})).await;
    let before = connector.endpoint().local_addr().unwrap();
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    connector.endpoint().rebind(socket).unwrap();
    assert_ne!(connector.endpoint().local_addr().unwrap(), before);
    c.ok("session.list", json!({})).await;
    net.stop();
}

/// The params each method is called with in [`every_method_every_scope`].
/// Targets are inside the granted session, or name nothing, so whatever
/// fails for a scope that may make the call fails with something other
/// than `permission_denied`. A method missing here fails the test.
fn params_for(method: &str, block: &str, pane: Option<u32>) -> Value {
    match method {
        "api.list" | "session.list" => json!({}),
        "api.describe" => json!({"method": "session.list"}),
        "server.hello" => json!({
            "protocol": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION},
            "client": {"name": "baud-test", "version": "0"}}),
        "session.create" => json!({"label": "made-by-test"}),
        "session.close" => json!({"session": "no-such-session"}),
        "session.new_window" => json!({"session": "no-such-session"}),
        "session.new_split" => json!({"block": "no-such-block", "direction": "right"}),
        "session.resize_block" => {
            json!({"block": "no-such-block", "direction": "right", "delta": 0.1})
        }
        "session.close_block" => json!({"block": "no-such-block"}),
        "block.subscribe" => json!({"block": block}),
        "block.scrollback" => json!({"block": block, "start": 0, "count": 1}),
        "block.unsubscribe" => json!({"pane": pane.expect("subscribed first")}),
        other => panic!("no params for {other}: add it to params_for"),
    }
}

/// Paired devices of every scope call every method over QUIC, and send an
/// input frame: what the server refuses is exactly what the scope checker
/// says, always as `permission_denied` before the method runs.
#[tokio::test(flavor = "multi_thread")]
async fn every_method_every_scope() {
    let admin = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(admin.public_key(), "full")]);
    let mut a = Client::connect(&connector(&admin), &net.target())
        .await
        .unwrap();
    let granted: SessionCreateResult =
        serde_json::from_value(a.ok("session.create", json!({"label": "granted"})).await).unwrap();
    let uuid = granted.session.strip_prefix("session:").unwrap();

    let scopes = [
        "full".to_owned(),
        "input".to_owned(),
        "read-only".to_owned(),
        format!("session:{uuid}:input"),
        format!("session:{uuid}:read-only"),
    ];
    let keys: Vec<_> = scopes.iter().map(|_| key(KeyAlgorithm::P256)).collect();
    let mut devices = vec![(admin.public_key(), "full")];
    devices.extend(
        keys.iter()
            .zip(&scopes)
            .map(|(k, s)| (k.public_key(), s.as_str())),
    );
    net.set_devices(&devices).await;

    for (scope_text, device) in scopes.iter().zip(&keys) {
        let scope: baud_auth::Scope = scope_text.parse().unwrap();
        let mut c = Client::connect(&connector(device), &net.target())
            .await
            .unwrap();
        let mut pane = None;
        for m in baud_proto::methods::all() {
            let params = params_for(m.name, &granted.block, pane);
            let r = c.call(m.name, params).await.unwrap();
            let denied = r["error"]["code"] == json!(ErrorCode::PermissionDenied.code());
            let allowed = scopes::decide(scope, m.access).is_some();
            assert_eq!(!denied, allowed, "{scope_text} {}: {r}", m.name);
            if m.name == "server.hello" {
                // A second hello is refused for being second, not for scope.
                assert_eq!(r["error"]["code"], json!(ErrorCode::InvalidRequest.code()));
            }
            if m.name == "block.subscribe" {
                pane = Some(r["result"]["pane"].as_u64().unwrap() as u32);
            }
        }
        // Unsubscribed by now; subscribe again and type.
        let sub: SubscribeResult = serde_json::from_value(
            c.ok("block.subscribe", json!({"block": granted.block}))
                .await,
        )
        .unwrap();
        let pane = PaneHandle::new(sub.pane).unwrap();
        c.send_input(&Frame::Input {
            pane,
            offset: 0,
            data: b"x".to_vec(),
        })
        .await;
        let may_type = scopes::decide(scope, baud_proto::methods::INPUT_FRAME_ACCESS).is_some();
        if may_type {
            // Allowed input brings no error; a call after it still works.
            c.ok("session.list", json!({})).await;
            assert!(
                c.frame_errors.is_empty(),
                "{scope_text}: {:?}",
                c.frame_errors
            );
        } else {
            let start = Instant::now();
            while c.frame_errors.is_empty() {
                assert!(start.elapsed() < TIMEOUT, "{scope_text}: input not refused");
                c.ok("api.list", json!({})).await;
            }
            assert_eq!(
                c.frame_errors[0]["code"],
                json!(ErrorCode::PermissionDenied.code()),
                "{scope_text}"
            );
        }
        // The connection stays open either way.
        c.ok("session.list", json!({})).await;
        c.conn.close(0u32.into(), b"");
    }
    net.stop();
}

/// The output a pane stream carries until `want` shows up in it.
async fn read_until(
    stream: &mut Incoming,
    client: &mut Client,
    pane: PaneHandle,
    want: &str,
) -> String {
    let mut output = Vec::new();
    while !String::from_utf8_lossy(&output).contains(want) {
        match stream.frame().await.unwrap() {
            Some(Frame::Snapshot {
                offset, more, data, ..
            }) => {
                output.extend_from_slice(&data);
                if !more {
                    client
                        .send_input(&Frame::Ack {
                            pane,
                            acked: FrameType::Snapshot,
                            seq: offset,
                        })
                        .await;
                }
            }
            Some(Frame::Output { offset, data, .. }) => {
                output.extend_from_slice(&data);
                client
                    .send_input(&Frame::Ack {
                        pane,
                        acked: FrameType::Output,
                        seq: offset,
                    })
                    .await;
            }
            other => panic!("expected output, got {other:?}"),
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// A per-session grant reaches its own session and nothing else: other
/// sessions don't show in `session.list`, and no form of target (full ID,
/// label, position, ID suffix) reaches a block outside it, for
/// subscribing or reading scrollback. Every refusal is the same
/// `permission_denied`, whether the target exists elsewhere or not. A
/// `read-only` grant can't type into its session; an `input` grant can.
#[tokio::test(flavor = "multi_thread")]
async fn session_grant_stays_in_its_session() {
    let admin = key(KeyAlgorithm::Ed25519);
    let viewer = key(KeyAlgorithm::P256);
    let typist = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(admin.public_key(), "full")]);
    let mut a = Client::connect(&connector(&admin), &net.target())
        .await
        .unwrap();
    let mine: SessionCreateResult =
        serde_json::from_value(a.ok("session.create", json!({"label": "mine"})).await).unwrap();
    let other: SessionCreateResult =
        serde_json::from_value(a.ok("session.create", json!({"label": "other"})).await).unwrap();
    // A labelled block in the other session, and a second window there.
    let secret = a
        .ok(
            "session.new_split",
            json!({"block": other.block, "direction": "right", "label": "secret"}),
        )
        .await["block"]
        .as_str()
        .unwrap()
        .to_owned();
    a.ok("session.new_window", json!({"session": other.session}))
        .await;
    let uuid = mine.session.strip_prefix("session:").unwrap();
    net.set_devices(&[
        (admin.public_key(), "full"),
        (viewer.public_key(), &format!("session:{uuid}:read-only")),
        (typist.public_key(), &format!("session:{uuid}:input")),
    ])
    .await;

    for device in [&viewer, &typist] {
        let mut c = Client::connect(&connector(device), &net.target())
            .await
            .unwrap();
        // Listing shows the granted session only.
        let list = c.ok("session.list", json!({})).await;
        let sessions = list["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "{list}");
        assert_eq!(sessions[0]["id"], json!(mine.session));
        let text = list.to_string();
        for hidden in [&other.session, &other.block, &secret, &other.window] {
            assert!(!text.contains(hidden.as_str()), "{hidden} in {text}");
        }
        assert!(
            !text.contains("secret") && !text.contains("\"other\""),
            "{text}"
        );

        // Every way of naming a block outside the grant is refused alike.
        let bare = secret.strip_prefix("block:").unwrap();
        let suffix = &bare[bare.len() - 12..];
        let outside = [
            secret.clone(),
            bare.to_owned(),
            "secret".to_owned(),
            other.block.clone(),
            "2".to_owned(),
            "3".to_owned(),
            suffix.to_owned(),
            // Names nothing at all: refused the same way.
            "block:0193a000-0000-7000-8000-000000000000".to_owned(),
            "nothing".to_owned(),
        ];
        for target in &outside {
            for (method, params) in [
                ("block.subscribe", json!({"block": target})),
                (
                    "block.scrollback",
                    json!({"block": target, "start": 0, "count": 10}),
                ),
            ] {
                let e = c.err(method, params).await;
                assert_eq!(
                    e["code"],
                    json!(ErrorCode::PermissionDenied.code()),
                    "{method} {target}: {e}"
                );
                assert_eq!(
                    e["message"],
                    json!(format!(
                        "{target:?} names no block this device's session grant reaches"
                    )),
                    "{method} {target}"
                );
            }
        }
        // Session lifecycle is never in a session grant, not even for its
        // own session.
        for (method, params) in [
            ("session.close", json!({"session": mine.session})),
            ("session.close_block", json!({"block": mine.block})),
            ("session.new_window", json!({"session": mine.session})),
            (
                "session.new_split",
                json!({"block": mine.block, "direction": "down"}),
            ),
            ("session.create", json!({})),
        ] {
            let e = c.err(method, params).await;
            assert_eq!(
                e["code"],
                json!(ErrorCode::PermissionDenied.code()),
                "{method}: {e}"
            );
        }
        // Inside the grant, every form of target works: ID, label-free
        // position, suffix.
        let bare = mine.block.strip_prefix("block:").unwrap();
        for target in [mine.block.as_str(), bare, "1", &bare[bare.len() - 12..]] {
            c.ok(
                "block.scrollback",
                json!({"block": target, "start": 0, "count": 1}),
            )
            .await;
        }
        c.conn.close(0u32.into(), b"");
    }

    // Input: the viewer's is refused and never reaches the program; the
    // typist's does. Both watch the same block.
    let mut v = Client::connect(&connector(&viewer), &net.target())
        .await
        .unwrap();
    let mut t = Client::connect(&connector(&typist), &net.target())
        .await
        .unwrap();
    let vsub: SubscribeResult =
        serde_json::from_value(v.ok("block.subscribe", json!({"block": "1"})).await).unwrap();
    let vpane = PaneHandle::new(vsub.pane).unwrap();
    let mut vstream = Incoming::new(
        timeout(TIMEOUT, v.conn.accept_uni())
            .await
            .unwrap()
            .unwrap(),
    );
    v.send_input(&Frame::Input {
        pane: vpane,
        offset: 0,
        data: b"from-viewer\n".to_vec(),
    })
    .await;
    let start = Instant::now();
    while v.frame_errors.is_empty() {
        assert!(
            start.elapsed() < TIMEOUT,
            "the viewer's input wasn't refused"
        );
        v.ok("api.list", json!({})).await;
    }
    assert_eq!(
        v.frame_errors[0]["code"],
        json!(ErrorCode::PermissionDenied.code())
    );

    let tsub: SubscribeResult =
        serde_json::from_value(t.ok("block.subscribe", json!({"block": mine.block})).await)
            .unwrap();
    let tpane = PaneHandle::new(tsub.pane).unwrap();
    t.send_input(&Frame::Input {
        pane: tpane,
        offset: 0,
        data: b"from-typist\n".to_vec(),
    })
    .await;
    let seen = read_until(&mut vstream, &mut v, vpane, "from-typist").await;
    assert!(!seen.contains("from-viewer"), "{seen:?}");
    // The viewer is still attached and may read.
    v.ok(
        "block.scrollback",
        json!({"block": mine.block, "start": 0, "count": 1}),
    )
    .await;
    net.stop();
}

// ---- Who gets in: the server side ----

/// A device key the server doesn't list is refused in the TLS handshake:
/// no connection is served and no JSON-RPC is read.
#[tokio::test(flavor = "multi_thread")]
async fn unpinned_client_refused_before_any_json_rpc() {
    let paired = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(paired.public_key(), "full")]);
    for alg in [KeyAlgorithm::Ed25519, KeyAlgorithm::P256] {
        let stranger = key(alg);
        let r = Client::connect(&connector(&stranger), &net.target()).await;
        assert!(r.is_err(), "{alg:?}: a stranger got in");
    }
    wait_for(|| net.get(|s| &s.failed_handshakes) == 2).await;
    assert_eq!(net.get(|s| &s.refused_by_verifier), 2);
    assert_eq!(net.get(|s| &s.handshakes), 0);
    assert_eq!(net.get(|s| &s.served), 0);
    net.stop();
}

/// The security model's test: with an empty authorized_devices, every
/// connection fails at the handshake.
#[tokio::test(flavor = "multi_thread")]
async fn empty_authorized_devices_lets_nobody_in() {
    let net = Net::start(&[]);
    let device = key(KeyAlgorithm::Ed25519);
    assert!(
        Client::connect(&connector(&device), &net.target())
            .await
            .is_err()
    );
    wait_for(|| net.get(|s| &s.failed_handshakes) == 1).await;
    assert_eq!(net.get(|s| &s.served), 0);
    net.stop();
}

/// Raw QUIC clients the server must refuse, with the error the server's
/// handshake fails with.
#[tokio::test(flavor = "multi_thread")]
async fn malformed_clients_refused() {
    let paired = RawKey::generate(&rcgen::PKCS_ED25519);
    let p384 = RawKey::generate(&rcgen::PKCS_ECDSA_P384_SHA384);
    let net = Net::start(&[(&paired.public(), "full")]);
    let verifier = || {
        Arc::new(baud_transport::PinnedServerVerifier::new(vec![
            net.host.clone(),
        ]))
    };
    let builder = || {
        rustls::ClientConfig::builder_with_provider(Arc::new(baud_transport::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(verifier())
    };
    let rpk = |k: &RawKey| {
        builder().with_client_cert_resolver(Arc::new(
            rustls::client::AlwaysResolvesClientRawPublicKeys::new(k.raw()),
        ))
    };
    let mut cases: Vec<(&str, rustls::ClientConfig)> = vec![
        // The listed key, but wrapped in a certificate: no fallback.
        (
            "certificate",
            builder()
                .with_client_auth_cert(vec![paired.cert()], paired.private())
                .unwrap(),
        ),
        // No key at all.
        ("no key", builder().with_no_client_auth()),
        // A P-384 key: the server advertises only Ed25519 and P-256.
        ("P-384", rpk(&p384)),
        // The listed key, but the wrong ALPN, then none.
        ("ALPN h3", rpk(&paired)),
        ("no ALPN", rpk(&paired)),
    ];
    for (what, config) in &mut cases {
        config.enable_sni = false;
        config.alpn_protocols = match *what {
            "ALPN h3" => vec![b"h3".to_vec()],
            "no ALPN" => vec![],
            _ => vec![ALPN.to_vec()],
        };
    }
    // The control: the same raw key with everything right gets in.
    let mut good = rpk(&paired);
    good.enable_sni = false;
    good.alpn_protocols = vec![ALPN.to_vec()];
    let conn = raw_connect(good, net.addr).await.unwrap();
    Client::hello(conn).await.unwrap();

    for (n, (what, config)) in cases.into_iter().enumerate() {
        let r = match raw_connect(config, net.addr).await {
            Ok(conn) => Client::hello(conn).await.map(|_| ()),
            Err(e) => Err(e),
        };
        assert!(r.is_err(), "{what}: got in");
        wait_for(|| net.get(|s| &s.failed_handshakes) == n as u64 + 1).await;
    }
    assert_eq!(net.get(|s| &s.served), 1, "only the control was served");
    net.stop();
}

async fn raw_connect(
    config: rustls::ClientConfig,
    addr: SocketAddr,
) -> Result<quinn::Connection, String> {
    let crypto = baud_transport::quic_client_crypto(config)?;
    let mut ep =
        quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).map_err(|e| e.to_string())?;
    ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let connecting = ep.connect(addr, SERVER_NAME).map_err(|e| e.to_string())?;
    timeout(TIMEOUT, connecting)
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| e.to_string())
}

async fn wait_for(cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < TIMEOUT, "timed out waiting");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---- Who the client trusts ----

/// A server whose key the client didn't pin is refused by the client, as
/// is a P-384 server, and a server presenting a certificate: the client
/// offers raw public keys only, so no fallback can be negotiated.
#[tokio::test(flavor = "multi_thread")]
async fn client_refuses_wrong_servers() {
    let device = key(KeyAlgorithm::Ed25519);
    let pinned = key(KeyAlgorithm::Ed25519);
    let impostor = key(KeyAlgorithm::Ed25519);
    let p384 = RawKey::generate(&rcgen::PKCS_ECDSA_P384_SHA384);
    let pinned_raw = RawKey::generate(&rcgen::PKCS_ED25519);

    let lookup: Arc<dyn baud_transport::DeviceLookup> =
        Arc::new(Trust(device.public_key().clone()));
    let tls13 = || {
        rustls::ServerConfig::builder_with_provider(Arc::new(baud_transport::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
    };
    let servers: Vec<(&str, rustls::ServerConfig, PublicKey)> = vec![
        (
            "impostor",
            baud_transport::server_config(signer(&impostor), Arc::clone(&lookup)).unwrap(),
            pinned.public_key().clone(),
        ),
        (
            "P-384",
            tls13()
                .with_client_cert_verifier(Arc::new(baud_transport::DeviceVerifier::new(
                    Arc::clone(&lookup),
                )))
                .with_cert_resolver(Arc::new(
                    rustls::server::AlwaysResolvesServerRawPublicKeys::new(p384.raw()),
                )),
            pinned.public_key().clone(),
        ),
        (
            "certificate",
            tls13()
                .with_no_client_auth()
                .with_single_cert(vec![pinned_raw.cert()], pinned_raw.private())
                .unwrap(),
            pinned_raw.public(),
        ),
    ];
    for (what, mut config, pin) in servers {
        config.alpn_protocols = vec![ALPN.to_vec()];
        let crypto = baud_transport::quic_server_crypto(config).unwrap();
        let server = quinn::Endpoint::server(
            quinn::ServerConfig::with_crypto(Arc::new(crypto)),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let addr = server.local_addr().unwrap();
        let accept = tokio::spawn({
            let server = server.clone();
            async move {
                let incoming = server.accept().await.unwrap();
                timeout(TIMEOUT, incoming.accept().unwrap())
                    .await
                    .unwrap()
                    .map(drop)
            }
        });
        let connector = connector(&device);
        let pins = [pin];
        let target = Target {
            id: what,
            addr,
            pins: &pins,
        };
        let r = connector.connect(&target).unwrap().await;
        let e = r.expect_err(what).to_string();
        assert!(
            accept.await.unwrap().is_err(),
            "{what}: the server finished its handshake"
        );
        eprintln!("{what}: client saw {e}");
        if what == "impostor" {
            assert!(
                e.contains(&impostor.public_key().fingerprint().to_string()),
                "{e}"
            );
        }
        server.close(0u32.into(), b"");
    }
}

#[derive(Debug)]
struct Trust(PublicKey);

impl baud_transport::DeviceLookup for Trust {
    fn is_authorized(&self, key: &PublicKey) -> bool {
        *key == self.0
    }
}

// ---- The resumption gap ----

/// Server side: a device revoked while it holds a session ticket resumes
/// past TLS (the verifier doesn't run on resumption), and the server's
/// re-check refuses it before any request. Without the ticket, the
/// verifier refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn revoked_device_with_ticket_is_refused_by_recheck() {
    let device = key(KeyAlgorithm::Ed25519);
    let other = key(KeyAlgorithm::P256);
    let net = Net::start(&[(device.public_key(), "full"), (other.public_key(), "full")]);
    let connector = connector(&device);

    // A full handshake; the round trip makes sure the tickets arrived.
    let mut c = Client::connect(&connector, &net.target()).await.unwrap();
    c.ok("api.list", json!({})).await;
    c.conn.close(0u32.into(), b"");
    drop(c);

    net.set_devices(&[(other.public_key(), "full")]).await;

    // Same connector, same config: the ticket resumes the session.
    let r = Client::connect(&connector, &net.target()).await;
    assert!(r.is_err(), "a revoked device got in");
    wait_for(|| net.get(|s| &s.refused_by_recheck) == 1).await;
    assert_eq!(
        net.get(|s| &s.refused_by_verifier),
        0,
        "the handshake resumed, so the verifier never saw the key"
    );
    assert_eq!(
        net.get(|s| &s.handshakes),
        2,
        "TLS accepted the resumed session"
    );
    assert_eq!(
        net.get(|s| &s.served),
        1,
        "only the first connection was served"
    );

    // The close says why: the connection was established, then refused.
    let conn = connector.connect(&net.target()).unwrap().await.unwrap();
    assert_eq!(closed_code(&conn).await, Some(close::UNAUTHORIZED));

    // Without a ticket the verifier refuses it in the handshake.
    connector.forget("test");
    assert!(Client::connect(&connector, &net.target()).await.is_err());
    wait_for(|| net.get(|s| &s.refused_by_verifier) == 1).await;
    assert_eq!(net.get(|s| &s.served), 1);
    net.stop();
}

/// Client side: the client's verifier doesn't run on resumption either, so
/// a config that keeps its session cache would resume to a server whose
/// pin it dropped. The connector builds a new config (and cache) when a
/// server's pins change, so the verifier runs and refuses.
#[tokio::test(flavor = "multi_thread")]
async fn client_rebuilds_config_when_server_pins_change() {
    let device = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(device.public_key(), "full")]);

    // The gap, shown with a verifier that can be told to stop trusting.
    let toggle = Arc::new(Toggle {
        inner: baud_transport::PinnedServerVerifier::new(vec![net.host.clone()]),
        trust: std::sync::atomic::AtomicBool::new(true),
    });
    let mut config =
        rustls::ClientConfig::builder_with_provider(Arc::new(baud_transport::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::clone(&toggle) as _)
            .with_client_cert_resolver(Arc::new(
                rustls::client::AlwaysResolvesClientRawPublicKeys::new(
                    baud_transport::certified_key(signer(&device)),
                ),
            ));
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.enable_sni = false;
    let crypto = Arc::new(baud_transport::quic_client_crypto(config).unwrap());
    let ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let connect = || {
        ep.connect_with(
            quinn::ClientConfig::new(Arc::clone(&crypto) as _),
            net.addr,
            SERVER_NAME,
        )
        .unwrap()
    };
    let mut c = Client::hello(connect().await.unwrap()).await.unwrap();
    c.ok("api.list", json!({})).await;
    toggle.trust.store(false, Ordering::SeqCst);
    let mut c = Client::hello(connect().await.unwrap())
        .await
        .expect("the cached ticket resumes without asking the verifier");
    c.ok("api.list", json!({})).await;

    // The connector: unchanged pins reuse the config and resume; new pins
    // that drop the server's key rebuild it, and the verifier refuses.
    let connector = connector(&device);
    let mut c = Client::connect(&connector, &net.target()).await.unwrap();
    c.ok("api.list", json!({})).await;
    Client::connect(&connector, &net.target()).await.unwrap();
    let rotated = [key(KeyAlgorithm::Ed25519).public_key().clone()];
    let target = Target {
        pins: &rotated,
        ..net.target()
    };
    let e = match connector.connect(&target).unwrap().await {
        Ok(conn) => Client::hello(conn).await.err().unwrap(),
        Err(e) => e.to_string(),
    };
    assert!(e.contains("is not trusted"), "{e}");
    net.stop();
}

#[derive(Debug)]
struct Toggle {
    inner: baud_transport::PinnedServerVerifier,
    trust: std::sync::atomic::AtomicBool,
}

impl rustls::client::danger::ServerCertVerifier for Toggle {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if !self.trust.load(Ordering::SeqCst) {
            return Err(rustls::Error::General("not trusted any more".into()));
        }
        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(m, c, d)
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(m, c, d)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

// ---- Revocation and reloads ----

/// Removing a device from authorized_devices closes its open connection;
/// changing its scope does too (it reconnects with the new one). Other
/// devices stay connected.
#[tokio::test(flavor = "multi_thread")]
async fn reload_closes_revoked_and_rescoped_connections() {
    let a = key(KeyAlgorithm::Ed25519);
    let b = key(KeyAlgorithm::P256);
    let c_key = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[
        (a.public_key(), "full"),
        (b.public_key(), "full"),
        (c_key.public_key(), "full"),
    ]);
    let mut ca = Client::connect(&connector(&a), &net.target())
        .await
        .unwrap();
    let mut cb = Client::connect(&connector(&b), &net.target())
        .await
        .unwrap();
    let mut cc = Client::connect(&connector(&c_key), &net.target())
        .await
        .unwrap();
    for c in [&mut ca, &mut cb, &mut cc] {
        c.ok("api.list", json!({})).await;
    }
    net.set_devices(&[(b.public_key(), "read-only"), (c_key.public_key(), "full")])
        .await;
    assert_eq!(closed_code(&ca.conn).await, Some(close::REVOKED));
    assert_eq!(closed_code(&cb.conn).await, Some(close::REVOKED));
    assert_eq!(net.get(|s| &s.closed_by_reload), 2);
    cc.ok("api.list", json!({})).await;

    // b comes back with its new scope.
    let mut cb = Client::connect(&connector(&b), &net.target())
        .await
        .unwrap();
    cb.ok("session.list", json!({})).await;
    let e = cb.err("session.create", json!({})).await;
    assert_eq!(e["code"], json!(ErrorCode::PermissionDenied.code()));

    // An unreadable file trusts nobody, and closes everyone.
    std::fs::set_permissions(&net.devices, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert_eq!(closed_code(&cc.conn).await, Some(close::REVOKED));
    assert!(
        Client::connect(&connector(&c_key), &net.target())
            .await
            .is_err()
    );
    net.stop();
}

// ---- Starting ----

/// Starts a server in a directory a server of this process used before.
/// Other tests spawn programs, and a child holds a copy of every open file
/// until it execs, so the earlier server's lock may stay held for a moment
/// (as `restart` in tests/daemon.rs).
fn start_again(config: DaemonConfig) -> Result<Daemon, StartError> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match Daemon::start(config.clone()) {
            Err(StartError::Bind(BindError::AlreadyRunning { .. }))
                if Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            r => return r,
        }
    }
}

/// The listener doesn't start without an authorized_devices file it can
/// trust, and the server doesn't start without it.
#[test]
fn listener_needs_a_trustworthy_authorized_devices() {
    let dirs = Dirs::new();
    let start = || match start_again(dirs.config()) {
        Ok(_) => panic!("started"),
        Err(StartError::Network(e)) => e,
        Err(e) => panic!("{e}"),
    };
    assert!(start().contains("authorized_devices"));
    assert!(
        !dirs.root.join("host_key").exists(),
        "a listener that can't start creates no host key"
    );
    // A FIFO in its place is refused at once, not waited on.
    let made = std::process::Command::new("mkfifo")
        .arg(dirs.devices())
        .status()
        .unwrap();
    assert!(made.success());
    assert!(start().contains("not a regular file"), "{}", start());
    std::fs::remove_file(dirs.devices()).unwrap();
    let device = key(KeyAlgorithm::Ed25519);
    write_devices(&dirs.devices(), &[(device.public_key(), "full")]);
    std::fs::set_permissions(dirs.devices(), std::fs::Permissions::from_mode(0o620)).unwrap();
    assert!(start().contains("written by other users"), "{}", start());
    std::fs::set_permissions(dirs.devices(), std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon = start_again(dirs.config()).unwrap();
    let shutdown = daemon.shutdown_handle();
    let t = thread::spawn(move || daemon.run());
    shutdown.shutdown();
    t.join().unwrap().unwrap();
}

/// The network listener is off unless configured.
#[test]
fn listener_is_off_by_default() {
    let dirs = Dirs::new();
    let mut config = dirs.config();
    config.network = None;
    let config2 =
        DaemonConfig::named("other", dirs.root.join("run"), &dirs.root.join("state")).unwrap();
    assert!(config2.network.is_none());
    let daemon = Daemon::start(config).unwrap();
    assert!(daemon.network_addr().is_none());
    assert!(daemon.host_key().is_none());
}

/// A zero reload interval is refused at start, not left to panic later.
#[test]
fn zero_reload_interval_is_refused() {
    let dirs = Dirs::new();
    let device = key(KeyAlgorithm::Ed25519);
    write_devices(&dirs.devices(), &[(device.public_key(), "full")]);
    let mut config = dirs.config();
    config.network.as_mut().unwrap().reload_interval = Duration::ZERO;
    match Daemon::start(config) {
        Err(StartError::Network(e)) => assert!(e.contains("interval"), "{e}"),
        other => panic!("{other:?}"),
    }
}

/// The host key persists across restarts, so clients' pins stay valid.
#[test]
fn host_key_persists() {
    let dirs = Dirs::new();
    let device = key(KeyAlgorithm::Ed25519);
    write_devices(&dirs.devices(), &[(device.public_key(), "full")]);
    let first = Daemon::start(dirs.config())
        .unwrap()
        .host_key()
        .unwrap()
        .clone();
    let second = start_again(dirs.config())
        .unwrap()
        .host_key()
        .unwrap()
        .clone();
    assert_eq!(first, second);
    assert_eq!(first.algorithm(), KeyAlgorithm::Ed25519);
}
