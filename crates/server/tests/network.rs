//! The QUIC listener end to end: a real server with its network listener
//! on loopback, and clients built from `baud-transport`, as a paired device
//! would be.
//!
//! Ported from the rustls spike (issue #8, PR #132): the negative handshake
//! cases (unpinned keys both ways, wrong key types, no certificate
//! fallback, no client key, wrong or missing ALPN), the resumption gap on
//! both sides, and the 0-RTT tests with the `Gate` relay. Every listener binds 127.0.0.1 and
//! requires a pinned key; none runs without key authentication.

#![cfg(unix)]

use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baud_auth::pairing::{Code, Link};
use baud_auth::{KeyAlgorithm, PublicKey, Scope, SigningKey};
use baud_proto::VersionRange;
use baud_proto::frame::{self, Frame, FrameType, InputOutcome, PaneHandle, SnapshotHeader};
use baud_proto::methods::block::SubscribeResult;
use baud_proto::methods::session::{CellSize, SessionCreateResult};
use baud_proto::methods::{Framing, HelloParams, Software};
use baud_proto::pairing::MAX_LINE;
use baud_proto::{ErrorCode, PROTOCOL_VERSION};
use baud_server::daemon::{Daemon, DaemonConfig, ShutdownHandle, StartError};
use baud_server::listener::BindError;
use baud_server::network::{NetworkConfig, NetworkStats, scopes};
use baud_server::pty::PtyCommand;
use baud_transport::client::{ConnectError, Connector, Resynced, Server as Target};
use baud_transport::pairing::{ConnectFailure, Invitation, PAIR_ALPN, PairError, Paired, pair};
use baud_transport::resync::{ResumePane, Resync};
use baud_transport::rotation::Rotation;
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

/// Writes authorized_devices for these devices.
fn write_devices(path: &Path, devices: &[(&PublicKey, &str)]) {
    let mut text = String::from("# test devices\n");
    for (i, (key, scope)) in devices.iter().enumerate() {
        text.push_str(&format!(
            "{} label=\"device {i}\" scope={scope} added=2026-12-11\n",
            key.to_openssh()
        ));
    }
    write_devices_raw(path, &text);
}

/// Writes authorized_devices as `text` (atomically, mode 0600). Written in
/// place, a server that reloads just then finds it empty, and closes every
/// connection.
fn write_devices_raw(path: &Path, text: &str) {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::rename(tmp, path).unwrap();
}

struct Net {
    _dirs: Dirs,
    devices: PathBuf,
    socket: PathBuf,
    addr: SocketAddr,
    host: PublicKey,
    stats: Arc<NetworkStats>,
    shutdown: ShutdownHandle,
    thread: Option<JoinHandle<Result<(), StartError>>>,
}

impl Net {
    fn start(devices: &[(&PublicKey, &str)]) -> Self {
        Self::start_with(devices, |_| {})
    }

    /// Starts with `devices` and a config `tweak` changed.
    fn start_with(devices: &[(&PublicKey, &str)], tweak: impl FnOnce(&mut DaemonConfig)) -> Self {
        let dirs = Dirs::new();
        write_devices(&dirs.devices(), devices);
        let mut config = dirs.config();
        tweak(&mut config);
        let daemon = Daemon::start(config).unwrap();
        let socket = daemon.socket_path().to_owned();
        let addr = daemon.network_addr().unwrap();
        assert!(addr.ip().is_loopback());
        let host = daemon.host_key().unwrap();
        let stats = daemon.network_stats().unwrap();
        let shutdown = daemon.shutdown_handle();
        let thread = thread::spawn(move || daemon.run());
        Self {
            devices: dirs.devices(),
            socket,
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

    /// Writes authorized_devices as `text` and waits until the server
    /// reloaded it.
    async fn set_devices_raw(&self, text: &str) {
        let before = self.get(|s| &s.reloads);
        write_devices_raw(&self.devices, text);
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
    /// Notifications that came while waiting for a reply.
    notes: Vec<Value>,
    /// Input acks that came while waiting for a reply: on QUIC they share
    /// the control stream.
    acks: Vec<(PaneHandle, u64, InputOutcome)>,
    /// The scope the hello reported (empty for a client made from a
    /// resync's replies).
    scope: String,
}

impl Client {
    /// Connects and says hello, asking for frames.
    async fn connect(connector: &Connector, target: &Target<'_>) -> Result<Self, String> {
        let conn = connector.connect(target).await.map_err(|e| e.to_string())?;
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
        let scope = r["result"]["scope"].as_str().unwrap_or_default().to_owned();
        Ok(Self {
            conn,
            control,
            replies,
            input: None,
            next_id: 1,
            frame_errors: Vec::new(),
            notes: Vec::new(),
            acks: Vec::new(),
            scope,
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
                    if v.get("method").is_some() {
                        self.notes.push(v);
                    } else if v["id"].is_null() {
                        self.frame_errors.push(v["error"].clone());
                    }
                }
                Some(Frame::InputAck {
                    pane,
                    offset,
                    outcome,
                }) => self.acks.push((pane, offset, outcome)),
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

/// A client that ends its input and then the control stream, and waits for
/// nothing in between, loses none of what it typed.
#[tokio::test(flavor = "multi_thread")]
async fn input_before_the_end_of_the_connection_is_typed() {
    let device = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(device.public_key(), "full")]);
    let connector = connector(&device);
    let mut other = Client::connect(&connector, &net.target()).await.unwrap();
    let new = other.ok("session.create", json!({})).await;

    let mut c = Client::connect(&connector, &net.target()).await.unwrap();
    let sub = c
        .ok("block.subscribe", json!({"block": new["block"]}))
        .await;
    let pane = PaneHandle::new(sub["pane"].as_u64().unwrap().try_into().unwrap()).unwrap();
    let mut offset = 0;
    for n in 0..1000 {
        let data = format!("{n}\n").into_bytes();
        let len = data.len() as u64;
        c.send_input(&Frame::Input { pane, offset, data }).await;
        offset += len;
    }
    c.send_input(&Frame::Input {
        pane,
        offset,
        data: b"the last\n".to_vec(),
    })
    .await;
    c.input.as_mut().unwrap().finish().unwrap();
    c.control.finish().unwrap();
    assert_eq!(closed_code(&c.conn).await, Some(close::NORMAL));

    let deadline = Instant::now() + TIMEOUT;
    loop {
        let screen = other
            .ok("block.capture", json!({"block": new["block"]}))
            .await;
        let text = screen["text"].as_str().unwrap();
        if text.contains("the last") {
            break;
        }
        assert!(Instant::now() < deadline, "the screen stays {text:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    net.stop();
}

/// A client that leaves its input open when it ends the control stream
/// doesn't keep the connection: the server closes it soon after.
#[tokio::test(flavor = "multi_thread")]
async fn input_left_open_does_not_hold_the_connection() {
    let device = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(device.public_key(), "full")]);
    let mut c = Client::connect(&connector(&device), &net.target())
        .await
        .unwrap();
    let new = c.ok("session.create", json!({})).await;
    let sub = c
        .ok("block.subscribe", json!({"block": new["block"]}))
        .await;
    let pane = PaneHandle::new(sub["pane"].as_u64().unwrap().try_into().unwrap()).unwrap();
    c.send_input(&Frame::Input {
        pane,
        offset: 0,
        data: b"a\n".to_vec(),
    })
    .await;
    c.control.finish().unwrap();
    assert_eq!(closed_code(&c.conn).await, Some(close::NORMAL));
    net.stop();
}

/// The last reply before the server ends a connection reaches the client:
/// here `unsupported_version`, on the control stream.
#[tokio::test(flavor = "multi_thread")]
async fn unsupported_version_reaches_the_client() {
    let device = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(device.public_key(), "full")]);
    let conn = connector(&device).connect(&net.target()).await.unwrap();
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
    let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let connector = Connector::new(endpoint.clone(), signer(&device));
    let mut c = Client::connect(&connector, &net.target()).await.unwrap();
    c.ok("session.list", json!({})).await;
    let before = endpoint.local_addr().unwrap();
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    endpoint.rebind(socket).unwrap();
    assert_ne!(endpoint.local_addr().unwrap(), before);
    c.ok("session.list", json!({})).await;
    net.stop();
}

/// The params each method is called with in [`every_method_every_scope`].
/// Targets are inside the granted session, or name nothing, so whatever
/// fails for a scope that may make the call fails with something other
/// than `permission_denied`. A method missing here fails the test.
fn params_for(method: &str, block: &str, pane: Option<u32>, events: Option<u32>) -> Value {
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
        "session.move_window" => json!({"window": "no-such-window", "to": 1}),
        // The granted session's one window, already active.
        "session.select_window" => json!({"window": "1"}),
        "session.focus_block" => json!({"block": block}),
        "session.set_label" => json!({"session": "no-such-session"}),
        "session.set_window_label" => json!({"window": "no-such-window"}),
        "block.set_label" => json!({"block": "no-such-block"}),
        "block.mark_viewed" => json!({"block": block}),
        "block.subscribe" => json!({"block": block}),
        "block.scrollback" => json!({"block": block, "start": 0, "count": 1}),
        "block.unsubscribe" => json!({"pane": pane.expect("subscribed first")}),
        // The granted session is the only one, so position 1 for every
        // scope.
        "session.attach" => json!({"session": "1"}),
        "session.detach" => json!({}),
        "block.capture" => json!({"block": block}),
        "block.send" => json!({"block": block, "text": ""}),
        "events.subscribe" => json!({}),
        "events.unsubscribe" => {
            json!({"subscription": events.expect("subscribed to events first")})
        }
        "devices.list" => json!({}),
        "devices.add" => json!({"key": "not-a-key", "label": "x", "scope": "full"}),
        "devices.revoke" => json!({"device": "no-such-device"}),
        "devices.set_scope" => json!({"device": "no-such-device", "scope": "full"}),
        // Not a scope, so no pairing opens, and there is none to cancel.
        "devices.pair" => json!({"scope": "no-such-scope"}),
        "devices.cancel_pairing" => json!({}),
        // A stray param, so a scope that may rotate gets `invalid_params`
        // instead of rotating the key the rest of the test pins.
        "server.rotate_host_key" => json!({"not": "a param"}),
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

    for (i, (scope_text, device)) in scopes.iter().zip(&keys).enumerate() {
        let scope: baud_auth::Scope = scope_text.parse().unwrap();
        let mut c = Client::connect(&connector(device), &net.target())
            .await
            .unwrap();
        assert_eq!(c.scope, *scope_text, "the hello reports the scope");
        let mut pane = None;
        let mut events = None;
        let mut first = None;
        for m in baud_proto::methods::all() {
            let params = params_for(m.name, &granted.block, pane, events);
            let r = c.call(m.name, params).await.unwrap();
            let denied = r["error"]["code"] == json!(ErrorCode::PermissionDenied.code());
            let allowed = scopes::decide(scope, m.access).is_some();
            assert_eq!(!denied, allowed, "{scope_text} {}: {r}", m.name);
            if m.name == "server.hello" {
                // A second hello is refused for being second, not for scope.
                assert_eq!(r["error"]["code"], json!(ErrorCode::InvalidRequest.code()));
            }
            if m.name == "events.subscribe" {
                events = Some(r["result"]["subscription"].as_u64().unwrap() as u32);
            }
            if m.name == "block.subscribe" {
                pane = Some(r["result"]["pane"].as_u64().unwrap() as u32);
                // The server opens a pane's stream on its first frame, which
                // an unsubscribe sent first could beat: accept it now.
                first = Some(Incoming::new(
                    timeout(TIMEOUT, c.conn.accept_uni())
                        .await
                        .unwrap()
                        .unwrap(),
                ));
            }
        }
        // The first subscription's stream, which the unsubscribe finished.
        let mut first = first.expect("subscribed first");
        while first.frame().await.unwrap().is_some() {}
        // Unsubscribed by now; subscribe again and type.
        let sub: SubscribeResult = serde_json::from_value(
            c.ok("block.subscribe", json!({"block": granted.block}))
                .await,
        )
        .unwrap();
        let pane = PaneHandle::new(sub.pane).unwrap();
        let mut stream = Incoming::new(
            timeout(TIMEOUT, c.conn.accept_uni())
                .await
                .unwrap()
                .unwrap(),
        );
        let marker = format!("typed-by-device-{i}");
        c.send_input(&Frame::Input {
            pane,
            offset: 0,
            data: format!("{marker}\n").into_bytes(),
        })
        .await;
        let may_type = scopes::decide(scope, baud_proto::methods::INPUT_FRAME_ACCESS).is_some();
        if may_type {
            // Allowed input reaches the program (its echo comes back on
            // the pane's stream, so the server has handled the frame) and
            // brings no error.
            read_until(&mut stream, &mut c, pane, &marker).await;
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
        // A viewport frame is checked like input: it can resize what the
        // session's programs see.
        let errors = c.frame_errors.len();
        c.send_input(&Frame::Viewport {
            size: Some(CellSize {
                cols: 100,
                rows: 30,
            }),
            user: true,
        })
        .await;
        if scopes::decide(scope, baud_proto::methods::VIEWPORT_FRAME_ACCESS).is_some() {
            c.ok("session.list", json!({})).await;
            assert_eq!(c.frame_errors.len(), errors, "{scope_text}");
        } else {
            let start = Instant::now();
            while c.frame_errors.len() == errors {
                assert!(
                    start.elapsed() < TIMEOUT,
                    "{scope_text}: viewport not refused"
                );
                c.ok("api.list", json!({})).await;
            }
            assert_eq!(
                c.frame_errors[errors]["code"],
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
    // A labelled block in the other session, and a second, labelled window
    // there.
    let secret = a
        .ok(
            "session.new_split",
            json!({"block": other.block, "direction": "right", "label": "secret"}),
        )
        .await["block"]
        .as_str()
        .unwrap()
        .to_owned();
    a.ok(
        "session.new_window",
        json!({"session": other.session, "label": "logs"}),
    )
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
        // Positions past the grant's one block. A digit that misses as a
        // position is tried as an ID suffix next, so leave out any the
        // grant's own block ID ends with: that names a block inside it.
        let own = mine.block.strip_prefix("block:").unwrap();
        let positions = ["2", "3", "4", "5"]
            .into_iter()
            .filter(|p| !own.ends_with(p))
            .map(str::to_owned);
        let outside = [
            secret.clone(),
            bare.to_owned(),
            "secret".to_owned(),
            other.block.clone(),
            suffix.to_owned(),
            // Names nothing at all: refused the same way.
            "block:0193a000-0000-7000-8000-000000000000".to_owned(),
            "nothing".to_owned(),
        ]
        .into_iter()
        .chain(positions)
        .collect::<Vec<_>>();
        for target in &outside {
            let typist = std::ptr::eq(device, &typist);
            for (method, params) in [
                ("block.subscribe", json!({"block": target})),
                (
                    "block.scrollback",
                    json!({"block": target, "start": 0, "count": 10}),
                ),
                ("block.capture", json!({"block": target})),
                ("events.subscribe", json!({"block": target})),
                ("block.send", json!({"block": target, "text": "x"})),
                ("session.focus_block", json!({"block": target})),
                ("block.mark_viewed", json!({"block": target})),
            ] {
                let types = matches!(
                    method,
                    "block.send" | "session.focus_block" | "block.mark_viewed"
                );
                if types && !typist {
                    // A read-only grant is refused before the target.
                    continue;
                }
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
            ("session.set_label", json!({"session": mine.session})),
            ("session.set_window_label", json!({"window": mine.window})),
            ("block.set_label", json!({"block": mine.block})),
        ] {
            let e = c.err(method, params).await;
            assert_eq!(
                e["code"],
                json!(ErrorCode::PermissionDenied.code()),
                "{method}: {e}"
            );
        }
        // Selecting a window needs input, and resolves the window within
        // the grant.
        for target in [
            other.window.as_str(),
            "logs",
            "window:0193a000-0000-7000-8000-000000000000",
            "nothing",
        ] {
            let e = c
                .err("session.select_window", json!({"window": target}))
                .await;
            assert_eq!(
                e["code"],
                json!(ErrorCode::PermissionDenied.code()),
                "session.select_window {target}: {e}"
            );
            if std::ptr::eq(device, &typist) {
                assert_eq!(
                    e["message"],
                    json!(format!(
                        "{target:?} names no window this device's session grant reaches"
                    ))
                );
            }
        }
        if std::ptr::eq(device, &typist) {
            let r = c.ok("session.select_window", json!({"window": "1"})).await;
            assert_eq!(r["window"], json!(mine.window));
            let r = c.ok("session.focus_block", json!({"block": "1"})).await;
            assert_eq!(r["block"], json!(mine.block));
        }
        // Attaching resolves the session within the grant too.
        for target in [other.session.as_str(), "other", "nothing"] {
            let e = c.err("session.attach", json!({"session": target})).await;
            assert_eq!(
                e["code"],
                json!(ErrorCode::PermissionDenied.code()),
                "session.attach {target}: {e}"
            );
        }
        let attached = c.ok("session.attach", json!({"session": "1"})).await;
        assert_eq!(attached["session"]["id"], json!(mine.session));
        c.ok("session.detach", json!({})).await;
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
    // Acked as refused, on the control stream, ahead of the error.
    assert_eq!(v.acks, [(vpane, 12, InputOutcome::Refused)]);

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
    // block.send: the typist's reaches the program; the viewer's is refused.
    let e = v
        .err("block.send", json!({"block": "1", "text": "no\n"}))
        .await;
    assert_eq!(e["code"], json!(ErrorCode::PermissionDenied.code()), "{e}");
    t.ok(
        "block.send",
        json!({"block": "1", "text": "sent-by-typist\n"}),
    )
    .await;
    let seen = read_until(&mut vstream, &mut v, vpane, "sent-by-typist").await;
    assert!(!seen.contains("no\r\n"), "{seen:?}");

    // Events: a grant gets its own session's only, and no client's. A
    // position past the grant's one session, unless the session's ID ends
    // with it (then it is a suffix that names the session).
    let past = ["2", "3", "4"]
        .into_iter()
        .find(|p| !mine.session.ends_with(p))
        .unwrap();
    for (params, error) in [
        (json!({"session": other.session}), true),
        (json!({"session": "other"}), true),
        (json!({"session": past}), true),
        (json!({"session": "1"}), false),
        (json!({"session": "mine"}), false),
    ] {
        let r = v.call("events.subscribe", params.clone()).await.unwrap();
        if error {
            assert_eq!(
                r["error"]["code"],
                json!(ErrorCode::PermissionDenied.code()),
                "{params}: {r}"
            );
        } else {
            assert_eq!(r["result"]["session"], json!(mine.session), "{params}: {r}");
        }
    }
    v.ok("events.subscribe", json!({})).await;
    a.ok("session.new_window", json!({"session": other.session}))
        .await;
    let theirs = Client::connect(&connector(&admin), &net.target())
        .await
        .unwrap();
    let w = a
        .ok("session.new_window", json!({"session": mine.session}))
        .await;
    let start = Instant::now();
    while !v
        .notes
        .iter()
        .any(|n| n["params"]["event"]["block"] == w["block"])
    {
        assert!(start.elapsed() < TIMEOUT, "no event for the new window");
        v.ok("api.list", json!({})).await;
    }
    for n in &v.notes {
        assert_eq!(n["method"], "events.event", "{n}");
        let text = n.to_string();
        assert!(!text.contains("client"), "{text}");
        for hidden in [&other.session, &other.block, &other.window] {
            assert!(!text.contains(hidden.as_str()), "{hidden} in {text}");
        }
        assert_eq!(
            n["params"]["event"]["session"],
            json!(mine.session),
            "{text}"
        );
    }
    drop(theirs);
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
        let r = connector.connect(&target).await;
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
    // The refusal waits for the end of the handshake, to send its code.
    wait_for(|| net.get(|s| &s.handshakes) == 2).await;
    assert_eq!(
        net.get(|s| &s.served),
        1,
        "only the first connection was served"
    );

    // The close says why: the connection was established, then refused.
    let conn = connector.connect(&net.target()).await.unwrap();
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
    let e = match connector.connect(&target).await {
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

// ---- 0-RTT: early data carries a resync request only ----

/// A loopback UDP relay between a client and the server that can hold back
/// the client's Handshake and 1-RTT packets, so the client's Finished
/// doesn't reach the server: the server then handles 0-RTT data while its
/// handshake is still running, whatever the timing. It can also record the
/// client's first flight (Initial and 0-RTT packets), to replay it.
/// From the rustls spike (issue #8).
///
/// While holding, it also keeps the server's packets back until the client
/// has sent a 0-RTT packet: a client that gets the server's flight first
/// has 1-RTT keys by the time it writes, and sends its "early" data as
/// 1-RTT (which a busy test machine makes happen now and then).
struct Gate {
    addr: SocketAddr,
    hold: tokio::sync::watch::Sender<bool>,
    flight: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
}

impl Gate {
    async fn new(server: SocketAddr) -> Self {
        use tokio::net::UdpSocket;
        let front = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let back = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        back.connect(server).await.unwrap();
        let addr = front.local_addr().unwrap();
        let (hold, mut rx) = tokio::sync::watch::channel(false);
        let flight = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&flight);
        tokio::spawn(async move {
            let mut client = None;
            let (mut up_queue, mut down_queue): (Vec<Vec<u8>>, Vec<Vec<u8>>) = (vec![], vec![]);
            let mut seen_0rtt = false;
            let (mut up, mut down) = (vec![0u8; 65536], vec![0u8; 65536]);
            // The state the packets are handled in: changed only by
            // `hold`/`release`, which go first, so a packet is never
            // handled against a newer hold than `seen_0rtt` belongs to.
            let mut holding = false;
            loop {
                tokio::select! {
                    biased;
                    r = rx.changed() => {
                        if r.is_err() { return }
                        holding = *rx.borrow_and_update();
                        seen_0rtt = false;
                        if !holding {
                            for d in up_queue.drain(..) {
                                let _ = back.send(&d).await;
                            }
                            if let Some(c) = client {
                                for d in down_queue.drain(..) {
                                    let _ = front.send_to(&d, c).await;
                                }
                            }
                        }
                    }
                    r = front.recv_from(&mut up) => {
                        let Ok((n, src)) = r else { return };
                        client = Some(src);
                        let dgram = &up[..n];
                        let types = packet_types(dgram);
                        if types.first().is_some_and(|&t| t <= 1) {
                            recorded.lock().unwrap().push(dgram.to_vec());
                        }
                        if holding && types.iter().any(|&t| t >= 2) {
                            up_queue.push(dgram.to_vec());
                        } else {
                            let _ = back.send(dgram).await;
                        }
                        if holding && !seen_0rtt && types.contains(&1) {
                            seen_0rtt = true;
                            for d in down_queue.drain(..) {
                                let _ = front.send_to(&d, src).await;
                            }
                        }
                    }
                    r = back.recv(&mut down) => {
                        let Ok(n) = r else { return };
                        if holding && !seen_0rtt {
                            down_queue.push(down[..n].to_vec());
                        } else if let Some(c) = client {
                            let _ = front.send_to(&down[..n], c).await;
                        }
                    }
                }
            }
        });
        Self { addr, hold, flight }
    }

    /// Starts holding: the client's Handshake and 1-RTT packets, and the
    /// server's packets until the client has sent 0-RTT.
    fn hold(&self) {
        self.hold.send_replace(true);
    }

    /// Forwards the queued packets and stops holding.
    fn release(&self) {
        self.hold.send_replace(false);
    }

    /// Forgets the recorded flights.
    fn clear(&self) {
        self.flight.lock().unwrap().clear();
    }

    /// The client's datagrams that started with an Initial or 0-RTT
    /// packet, since the last `clear`.
    fn flight(&self) -> Vec<Vec<u8>> {
        self.flight.lock().unwrap().clone()
    }
}

/// QUIC variable-length integer: (value, bytes used).
fn varint(b: &[u8]) -> Option<(usize, usize)> {
    let first = *b.first()?;
    let len = 1usize << (first >> 6);
    let mut v = u64::from(first & 0x3f);
    for &x in b.get(1..len)? {
        v = (v << 8) | u64::from(x);
    }
    Some((usize::try_from(v).ok()?, len))
}

/// The packet types in a (possibly coalesced) QUIC v1 datagram: 0 Initial,
/// 1 0-RTT, 2 Handshake, 3 Retry, 4 a short header (1-RTT), which ends it.
/// Unparseable input counts as 1-RTT, so the gate errs on holding.
fn packet_types(mut d: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    while let Some(&b0) = d.first() {
        if b0 & 0x80 == 0 {
            types.push(4);
            break;
        }
        let ty = (b0 >> 4) & 0x03;
        let parse = || -> Option<usize> {
            let mut i = 5; // first byte + version
            i += 1 + usize::from(*d.get(i)?); // DCID
            i += 1 + usize::from(*d.get(i)?); // SCID
            if ty == 0 {
                let (tok, n) = varint(d.get(i..)?)?; // Initial token
                i += n + tok;
            }
            let (len, n) = varint(d.get(i..)?)?;
            Some(i + n + len)
        };
        match parse() {
            Some(end) if end <= d.len() => {
                types.push(ty);
                d = &d[end..];
            }
            _ => {
                types.push(4);
                break;
            }
        }
    }
    types
}

fn resync_hello() -> HelloParams {
    HelloParams {
        protocol: VersionRange {
            min: PROTOCOL_VERSION,
            max: PROTOCOL_VERSION,
        },
        client: Software {
            name: "baud-test".into(),
            version: "0".into(),
        },
        framing: Framing::Frames,
    }
}

/// The input stream the 0-RTT tests type into.
const STREAM: &str = "s-1";

/// The resync request for `block` from output offset `resume`, naming
/// input stream [`STREAM`].
fn resync_request(block: &str, resume: u64) -> Resync {
    let pane = ResumePane {
        block: block.to_owned(),
        resume,
        scrollback: None,
        input_stream: Some(STREAM.to_owned()),
    };
    Resync::new(&resync_hello(), &[pane]).unwrap()
}

/// A session whose pane's output is `ready\r\nready\r\n` (the terminal's
/// echo, then `cat`'s), made over a connection with a full handshake, which
/// also leaves the connector a ticket. `ready\n` goes to input stream
/// [`STREAM`]. Returns the block and its output offset.
async fn session_with_output(connector: &Connector, target: &Target<'_>) -> (String, u64) {
    let mut c = Client::connect(connector, target).await.unwrap();
    let new: SessionCreateResult =
        serde_json::from_value(c.ok("session.create", json!({})).await).unwrap();
    let sub: SubscribeResult = serde_json::from_value(
        c.ok(
            "block.subscribe",
            json!({"block": new.block, "input_stream": STREAM}),
        )
        .await,
    )
    .unwrap();
    let pane = PaneHandle::new(sub.pane).unwrap();
    let mut stream = Incoming::new(
        timeout(TIMEOUT, c.conn.accept_uni())
            .await
            .unwrap()
            .unwrap(),
    );
    c.send_input(&Frame::Input {
        pane,
        offset: 0,
        data: b"ready\n".to_vec(),
    })
    .await;
    let mut output = Vec::new();
    let mut end = 0;
    while String::from_utf8_lossy(&output).matches("ready").count() < 2 {
        match stream.frame().await.unwrap() {
            Some(Frame::Snapshot { offset, more, .. }) if !more => {
                c.send_input(&Frame::Ack {
                    pane,
                    acked: FrameType::Snapshot,
                    seq: offset,
                })
                .await;
            }
            Some(Frame::Output { offset, data, .. }) => {
                c.send_input(&Frame::Ack {
                    pane,
                    acked: FrameType::Output,
                    seq: offset,
                })
                .await;
                end = offset + data.len() as u64;
                output.extend_from_slice(&data);
            }
            Some(_) => {}
            None => panic!("the pane's stream ended"),
        }
    }
    c.ok("block.unsubscribe", json!({"pane": pane.get()})).await;
    c.conn.close(0u32.into(), b"");
    (new.block, end)
}

/// Reads a resync's replies: the handshake's line, then the subscribe's
/// result, and returns a client to go on with.
async fn resync_replies(r: Resynced) -> (Client, SubscribeResult) {
    let mut replies = Incoming::new(r.recv);
    let hello = replies.line().await.unwrap();
    assert_eq!(hello["id"], json!(Resync::HELLO_ID), "{hello}");
    assert_eq!(
        hello["result"]["protocol"],
        json!(PROTOCOL_VERSION),
        "{hello}"
    );
    let sub = match replies.frame().await.unwrap() {
        Some(Frame::Control(text)) => {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["id"], json!(Resync::subscribe_id(0)), "{v}");
            serde_json::from_value(v["result"].clone()).unwrap_or_else(|e| panic!("{e}: {v}"))
        }
        other => panic!("expected the subscribe's result, got {other:?}"),
    };
    let client = Client {
        conn: r.connection,
        control: r.send,
        replies,
        input: None,
        next_id: 100,
        frame_errors: Vec::new(),
        notes: Vec::new(),
        acks: Vec::new(),
        scope: String::new(),
    };
    (client, sub)
}

/// Reads a pane's stream until its output (from `from`) contains `want`.
async fn read_output(c: &Client, from: u64, want: &str) -> Incoming {
    let mut stream = Incoming::new(
        timeout(TIMEOUT, c.conn.accept_uni())
            .await
            .unwrap()
            .unwrap(),
    );
    let mut output = Vec::new();
    while !String::from_utf8_lossy(&output).contains(want) {
        match stream.frame().await.unwrap() {
            Some(Frame::Output { offset, data, .. }) => {
                assert_eq!(offset, from + output.len() as u64);
                output.extend_from_slice(&data);
            }
            // A resumed stream starts with the pane's size.
            Some(Frame::Resized { offset, .. }) => {
                assert_eq!(offset, from + output.len() as u64);
            }
            other => panic!("expected output, got {other:?}"),
        }
    }
    stream
}

/// Waits until the server has acted on an early resync, checks its
/// handshake hasn't completed, and lets the client's held packets through.
async fn release_after_early_resync(net: &Net, gate: &Gate, early: u64, handshakes: u64) {
    wait_for(|| net.get(|s| &s.early_resyncs) == early).await;
    assert_eq!(
        net.get(|s| &s.handshakes),
        handshakes,
        "the server's handshake completed while the gate held the client's Finished"
    );
    gate.release();
}

/// A resync request goes out as 0-RTT once the client holds a ticket, and
/// the server acts on it while its handshake is still running (the gate
/// holds the client's Finished): the replies and the pane's output from
/// the resumed offset come back, with no snapshot. Without a ticket the
/// same call makes a full handshake first. Both key types.
#[tokio::test(flavor = "multi_thread")]
async fn resync_in_zero_rtt_is_served_before_the_handshake_completes() {
    for alg in [KeyAlgorithm::Ed25519, KeyAlgorithm::P256] {
        let device = key(alg);
        let net = Net::start(&[(device.public_key(), "full")]);
        let gate = Gate::new(net.addr).await;
        let target = Target {
            addr: gate.addr,
            ..net.target()
        };
        let connector = connector(&device);
        let (block, end) = session_with_output(&connector, &target).await;

        // No ticket (a new connector): the resync waits for the handshake.
        let fresh = self::connector(&device);
        let r = fresh
            .resync(&target, &resync_request(&block, end))
            .await
            .unwrap();
        assert!(!r.early, "{alg:?}: 0-RTT without a ticket");
        let (c, sub) = resync_replies(r).await;
        assert!(!sub.snapshot && sub.offset == end, "{alg:?}: {sub:?}");
        assert_eq!(
            sub.input_offset, 6,
            "{alg:?}: where `ready\n` left the stream"
        );
        c.conn.close(0u32.into(), b"");
        assert_eq!(net.get(|s| &s.early_resyncs), 0);

        // With a ticket, and the client's Finished held back: from offset
        // 0, so the output comes again.
        let handshakes = net.get(|s| &s.handshakes);
        gate.hold();
        let request = resync_request(&block, 0);
        let (r, ()) = tokio::join!(
            connector.resync(&target, &request),
            release_after_early_resync(&net, &gate, 1, handshakes),
        );
        let r = r.unwrap();
        assert!(r.early, "{alg:?}: the resync didn't go out as 0-RTT");
        let (mut c, sub) = resync_replies(r).await;
        assert!(!sub.snapshot && sub.offset == 0, "{alg:?}: {sub:?}");
        // The input stream, named in early data, says where the server
        // stands, so the client knows what of its input to send again.
        assert_eq!(sub.input_offset, 6, "{alg:?}: {sub:?}");
        read_output(&c, 0, "ready\r\nready").await;

        // The connection goes on as any other once the handshake is done.
        wait_for(|| net.get(|s| &s.handshakes) == handshakes + 1).await;
        let list = c.ok("session.list", json!({})).await;
        assert!(list.to_string().contains(&block), "{list}");
        assert_eq!(net.get(|s| &s.early_held), 0);
        assert_eq!(net.get(|s| &s.failed_handshakes), 0);
        c.conn.close(0u32.into(), b"");
        net.stop();
    }
}

/// A resync in 0-RTT is checked against the device's scope like any
/// call: a session grant's early resync of a block in another session is
/// refused with the same `permission_denied` as after the handshake, and
/// the grant's own session stays reachable on the same connection.
#[tokio::test(flavor = "multi_thread")]
async fn zero_rtt_resync_is_scope_checked() {
    let admin = key(KeyAlgorithm::Ed25519);
    let viewer = key(KeyAlgorithm::P256);
    let net = Net::start(&[(admin.public_key(), "full")]);
    let gate = Gate::new(net.addr).await;
    let target = Target {
        addr: gate.addr,
        ..net.target()
    };
    let admin_connector = connector(&admin);
    let (mine, _) = session_with_output(&admin_connector, &target).await;
    let (other, _) = session_with_output(&admin_connector, &target).await;
    let mut a = Client::connect(&admin_connector, &target).await.unwrap();
    let list = a.ok("session.list", json!({})).await;
    let session = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s.to_string().contains(&mine))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    a.conn.close(0u32.into(), b"");
    let uuid = session.strip_prefix("session:").unwrap();
    net.set_devices(&[
        (admin.public_key(), "full"),
        (viewer.public_key(), &format!("session:{uuid}:read-only")),
    ])
    .await;

    // A full handshake first, for a ticket.
    let viewer_connector = connector(&viewer);
    let mut v = Client::connect(&viewer_connector, &target).await.unwrap();
    v.ok("api.list", json!({})).await;
    v.conn.close(0u32.into(), b"");

    let handshakes = net.get(|s| &s.handshakes);
    gate.hold();
    let request = resync_request(&other, 0);
    let (r, ()) = tokio::join!(
        viewer_connector.resync(&target, &request),
        release_after_early_resync(&net, &gate, 1, handshakes),
    );
    let r = r.unwrap();
    assert!(r.early, "the resync didn't go out as 0-RTT");
    let mut replies = Incoming::new(r.recv);
    let hello = replies.line().await.unwrap();
    assert_eq!(
        hello["result"]["protocol"],
        json!(PROTOCOL_VERSION),
        "{hello}"
    );
    let reply = match replies.frame().await.unwrap() {
        Some(Frame::Control(text)) => serde_json::from_str::<Value>(&text).unwrap(),
        other => panic!("expected the subscribe's reply, got {other:?}"),
    };
    assert_eq!(reply["id"], json!(Resync::subscribe_id(0)), "{reply}");
    assert_eq!(
        reply["error"]["code"],
        json!(ErrorCode::PermissionDenied.code()),
        "{reply}"
    );
    assert_eq!(
        reply["error"]["message"],
        json!(format!(
            "{other:?} names no block this device's session grant reaches"
        ))
    );

    let mut c = Client {
        conn: r.connection,
        control: r.send,
        replies,
        input: None,
        next_id: 100,
        frame_errors: Vec::new(),
        notes: Vec::new(),
        acks: Vec::new(),
        scope: String::new(),
    };
    wait_for(|| net.get(|s| &s.handshakes) == handshakes + 1).await;
    c.ok("block.subscribe", json!({"block": mine})).await;
    c.conn.close(0u32.into(), b"");
    net.stop();
}

/// A 0-RTT client that sends more than a resync: a call and input on the
/// control stream after the resync, and an input stream. Before its
/// handshake completes the server acts on the resync only; the rest waits
/// until the handshake has succeeded. (The server can't tell 0-RTT bytes
/// from 1-RTT ones once it has, so they are handled then, late.)
#[tokio::test(flavor = "multi_thread")]
async fn early_data_beyond_a_resync_waits_for_the_handshake() {
    let device = key(KeyAlgorithm::Ed25519);
    let watcher = key(KeyAlgorithm::P256);
    let net = Net::start(&[
        (device.public_key(), "full"),
        (watcher.public_key(), "full"),
    ]);
    let gate = Gate::new(net.addr).await;

    // A raw client on the transport's config, which can send anything in
    // 0-RTT: the connector only sends a resync.
    let tls = baud_transport::client_config(signer(&device), vec![net.host.clone()]).unwrap();
    let config =
        quinn::ClientConfig::new(Arc::new(baud_transport::quic_client_crypto(tls).unwrap()));
    let ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let connect = || {
        ep.connect_with(config.clone(), gate.addr, SERVER_NAME)
            .unwrap()
    };
    let mut first = Client::hello(connect().await.unwrap()).await.unwrap();
    let new: SessionCreateResult =
        serde_json::from_value(first.ok("session.create", json!({})).await).unwrap();
    first.conn.close(0u32.into(), b"");

    let mut sessions = Client::connect(&connector(&watcher), &net.target())
        .await
        .unwrap();
    let count = |list: &Value| list["sessions"].as_array().map(Vec::len);
    assert_eq!(
        count(&sessions.ok("session.list", json!({})).await),
        Some(1)
    );

    gate.hold();
    let handshakes = net.get(|s| &s.handshakes);
    let (conn, accepted) = connect().into_0rtt().unwrap_or_else(|_| panic!("no 0-RTT"));
    let (mut control, recv) = conn.open_bi().await.unwrap();
    let pane = PaneHandle::new(1).unwrap();
    let mut early = resync_request(&new.block, 0).as_bytes().to_vec();
    early.extend(
        Frame::Control(
            json!({"jsonrpc": "2.0", "id": 7, "method": "session.create", "params": {}})
                .to_string(),
        )
        .to_bytes()
        .unwrap(),
    );
    control.write_all(&early).await.unwrap();
    let mut input = conn.open_uni().await.unwrap();
    input
        .write_all(
            &Frame::Input {
                pane,
                offset: 0,
                data: b"early-input\n".to_vec(),
            }
            .to_bytes()
            .unwrap(),
        )
        .await
        .unwrap();

    // The server acted on the resync, held the rest, and hasn't finished
    // its handshake.
    wait_for(|| net.get(|s| &s.early_held) == 1).await;
    assert_eq!(net.get(|s| &s.early_resyncs), 1);
    assert_eq!(net.get(|s| &s.handshakes), handshakes);
    let mut replies = Incoming::new(recv);
    assert_eq!(replies.line().await.unwrap()["id"], json!(Resync::HELLO_ID));
    match replies.frame().await.unwrap() {
        Some(Frame::Control(t)) => {
            let v: Value = serde_json::from_str(&t).unwrap();
            assert_eq!(v["id"], json!(1), "{v}");
            assert_eq!(v["result"]["pane"], json!(1), "{v}");
        }
        other => panic!("expected the subscribe's result, got {other:?}"),
    }
    assert_eq!(
        count(&sessions.ok("session.list", json!({})).await),
        Some(1),
        "session.create ran before the handshake completed"
    );

    // Once the handshake has succeeded, what waited is handled. The held
    // call and the held input are on two streams, served in either order,
    // so the input's ack may come first.
    gate.release();
    assert!(accepted.await, "the server refused the early data");
    let mut acks = Vec::new();
    loop {
        match replies.frame().await.unwrap() {
            Some(Frame::Control(t)) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                assert_eq!(v["id"], json!(7), "{v}");
                assert!(v.get("result").is_some(), "{v}");
                break;
            }
            Some(Frame::InputAck {
                pane,
                offset,
                outcome,
            }) => acks.push((pane, offset, outcome)),
            other => panic!("expected session.create's result, got {other:?}"),
        }
    }
    assert!(
        acks.iter().all(|a| *a == (pane, 12, InputOutcome::Taken)),
        "{acks:?}"
    );
    assert_eq!(
        count(&sessions.ok("session.list", json!({})).await),
        Some(2)
    );
    let c = Client {
        conn,
        control,
        replies,
        input: None,
        next_id: 100,
        frame_errors: Vec::new(),
        notes: Vec::new(),
        acks,
        scope: String::new(),
    };
    read_output(&c, 0, "early-input\r\nearly-input").await;
    assert_eq!(net.get(|s| &s.handshakes), handshakes + 1);
    c.conn.close(0u32.into(), b"");
    sessions.conn.close(0u32.into(), b"");
    net.stop();
}

/// The same client as above, but its handshake fails while what it sent
/// beyond the resync is held: the device is revoked mid-handshake. The
/// held call and the input stream are dropped unread: no session is made
/// and the pane gets no input.
#[tokio::test(flavor = "multi_thread")]
async fn held_early_data_is_dropped_when_the_handshake_fails() {
    let device = key(KeyAlgorithm::Ed25519);
    let watcher = key(KeyAlgorithm::P256);
    let net = Net::start(&[
        (device.public_key(), "full"),
        (watcher.public_key(), "full"),
    ]);
    let gate = Gate::new(net.addr).await;
    let tls = baud_transport::client_config(signer(&device), vec![net.host.clone()]).unwrap();
    let config =
        quinn::ClientConfig::new(Arc::new(baud_transport::quic_client_crypto(tls).unwrap()));
    let ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let connect = || {
        ep.connect_with(config.clone(), gate.addr, SERVER_NAME)
            .unwrap()
    };
    let mut first = Client::hello(connect().await.unwrap()).await.unwrap();
    let new: SessionCreateResult =
        serde_json::from_value(first.ok("session.create", json!({})).await).unwrap();
    first.conn.close(0u32.into(), b"");

    // The watcher (another device, not through the gate) sees the sessions
    // and the pane's output offset.
    let mut watch = Client::connect(&connector(&watcher), &net.target())
        .await
        .unwrap();
    let count = |list: &Value| list["sessions"].as_array().map(Vec::len);
    let offset = |sub: Value| -> (u64, u32) {
        let sub: SubscribeResult = serde_json::from_value(sub).unwrap();
        (sub.offset, sub.pane)
    };
    assert_eq!(count(&watch.ok("session.list", json!({})).await), Some(1));
    let (before, pane) = offset(
        watch
            .ok("block.subscribe", json!({"block": new.block}))
            .await,
    );
    watch.ok("block.unsubscribe", json!({"pane": pane})).await;

    gate.hold();
    let (conn, _accepted) = connect().into_0rtt().unwrap_or_else(|_| panic!("no 0-RTT"));
    let (mut control, _recv) = conn.open_bi().await.unwrap();
    let mut early = resync_request(&new.block, 0).as_bytes().to_vec();
    early.extend(
        Frame::Control(
            json!({"jsonrpc": "2.0", "id": 7, "method": "session.create", "params": {}})
                .to_string(),
        )
        .to_bytes()
        .unwrap(),
    );
    control.write_all(&early).await.unwrap();
    let mut input = conn.open_uni().await.unwrap();
    let pane = PaneHandle::new(1).unwrap();
    input
        .write_all(
            &Frame::Input {
                pane,
                offset: 0,
                data: b"early-input\n".to_vec(),
            }
            .to_bytes()
            .unwrap(),
        )
        .await
        .unwrap();
    wait_for(|| net.get(|s| &s.early_held) == 1).await;
    assert_eq!(net.get(|s| &s.early_resyncs), 1);
    let handshakes = net.get(|s| &s.handshakes);

    // Revoked mid-handshake: the server closes the connection, so its
    // handshake fails. Then the held packets go through, too late.
    net.set_devices(&[(watcher.public_key(), "full")]).await;
    wait_for(|| net.get(|s| &s.closed_by_reload) == 1).await;
    gate.release();
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(
        net.get(|s| &s.handshakes),
        handshakes,
        "the handshake completed"
    );
    assert_eq!(
        count(&watch.ok("session.list", json!({})).await),
        Some(1),
        "the held session.create ran"
    );
    let (after, _) = offset(
        watch
            .ok("block.subscribe", json!({"block": new.block}))
            .await,
    );
    assert_eq!(after, before, "the held input reached the pane");
    conn.close(0u32.into(), b"");
    watch.conn.close(0u32.into(), b"");
    net.stop();
}

/// A captured 0-RTT flight, replayed: rustls hands each ticket out once
/// for early data, so the copies resume nothing and their early data is
/// never decrypted; and the resync itself changes nothing, so the same
/// request acted on twice leaves the server as once.
#[tokio::test(flavor = "multi_thread")]
async fn replayed_zero_rtt_resync_changes_nothing() {
    let device = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(device.public_key(), "full")]);
    let gate = Gate::new(net.addr).await;
    let target = Target {
        addr: gate.addr,
        ..net.target()
    };
    let connector = connector(&device);
    let (block, end) = session_with_output(&connector, &target).await;

    // The same resync, in 0-RTT, twice (each with its own ticket): acted
    // on both times, with the same answer, and nothing else changes.
    let request = resync_request(&block, end);
    let mut answers = Vec::new();
    let mut lists = Vec::new();
    for i in 1..=2 {
        gate.clear();
        gate.hold();
        let handshakes = net.get(|s| &s.handshakes);
        let (r, ()) = tokio::join!(
            connector.resync(&target, &request),
            release_after_early_resync(&net, &gate, i, handshakes),
        );
        let r = r.unwrap();
        assert!(r.early);
        let (mut c, sub) = resync_replies(r).await;
        answers.push(sub);
        lists.push(c.ok("session.list", json!({})).await);
        c.conn.close(0u32.into(), b"");
    }
    assert_eq!(net.get(|s| &s.early_resyncs), 2);
    assert_eq!(answers[0], answers[1]);
    // The same sessions; only the events since (connections) differ.
    assert_eq!(lists[0]["sessions"], lists[1]["sessions"]);
    assert!(!answers[0].snapshot && answers[0].offset == end);
    // The input stream it names stands where it did: a resync moves it
    // no further.
    assert_eq!(answers[0].input_offset, 6);

    // Replay the last flight's ClientHello and 0-RTT packets (those under
    // the client's first connection ID) twice, from two new addresses,
    // once the connection they came from is gone.
    let flight = gate.flight();
    let dcid = |d: &[u8]| d.get(6..6 + usize::from(d[5])).map(<[u8]>::to_vec);
    let first = dcid(&flight[0]);
    let flight: Vec<_> = flight.into_iter().filter(|d| dcid(d) == first).collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (served, handshakes) = (net.get(|s| &s.served), net.get(|s| &s.handshakes));
    let mut answered = Vec::new();
    for _ in 0..2 {
        let attacker = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for d in &flight {
            attacker.send_to(d, net.addr).await.unwrap();
        }
        let mut buf = [0u8; 2048];
        let answer = timeout(Duration::from_secs(1), attacker.recv_from(&mut buf)).await;
        answered.push(answer.is_ok());
    }
    // The first copy starts a new handshake, which the server answers. The
    // second, while that one waits for a Finished that never comes, lands
    // on it as duplicates from another address, which quinn ignores.
    assert!(answered[0], "the server didn't answer the replayed flight");
    // ...but never acts on its early data, and nothing is served.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(net.get(|s| &s.early_resyncs), 2);
    assert_eq!(net.get(|s| &s.early_held), 0);
    assert_eq!(net.get(|s| &s.served), served);
    assert_eq!(net.get(|s| &s.handshakes), handshakes);

    // The pane is where it was: a resync from its offset still resumes
    // there with nothing in between.
    let r = connector.resync(&target, &request).await.unwrap();
    let (mut c, sub) = resync_replies(r).await;
    assert_eq!(sub, answers[0]);
    assert_eq!(
        c.ok("session.list", json!({})).await["sessions"],
        lists[0]["sessions"]
    );
    c.conn.close(0u32.into(), b"");
    net.stop();
}

/// A device removed from authorized_devices that still holds a ticket
/// resumes past TLS, and its 0-RTT resync reaches the server before the
/// handshake completes; the re-check closes the connection before the
/// resync is read. Then, without the ticket, the verifier refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn revoked_device_with_ticket_has_its_early_resync_dropped() {
    let device = key(KeyAlgorithm::Ed25519);
    let other = key(KeyAlgorithm::P256);
    let net = Net::start(&[(device.public_key(), "full"), (other.public_key(), "full")]);
    let gate = Gate::new(net.addr).await;
    let target = Target {
        addr: gate.addr,
        ..net.target()
    };
    let connector = connector(&device);
    let (block, end) = session_with_output(&connector, &target).await;
    net.set_devices(&[(other.public_key(), "full")]).await;

    // The server refuses the key from the ticket as soon as the ClientHello
    // is in, so whether the early data arrives doesn't matter; it reads
    // nothing, and closes once the handshake is over, so the client learns
    // why.
    gate.hold();
    let request = resync_request(&block, end);
    let (r, ()) = tokio::join!(connector.resync(&target, &request), async {
        wait_for(|| net.get(|s| &s.refused_by_recheck) == 1).await;
        assert_eq!(net.get(|s| &s.handshakes), 1, "the handshake completed");
        gate.release();
    });
    // The client may see the close before its side of the handshake is
    // done, or only when it reads; either way with the code, and no reply.
    match r {
        Ok(r) => {
            assert!(r.early, "the client's TLS took the early data");
            let e = Incoming::new(r.recv).line().await.expect_err("got a reply");
            eprintln!("the revoked client read: {e}");
            assert_eq!(closed_code(&r.connection).await, Some(close::UNAUTHORIZED));
        }
        Err(ConnectError::Connection(quinn::ConnectionError::ApplicationClosed(c))) => {
            assert_eq!(c.error_code, close::UNAUTHORIZED.into());
        }
        Err(e) => panic!("{e}"),
    }
    assert_eq!(
        net.get(|s| &s.early_resyncs),
        0,
        "the early resync was read"
    );
    assert_eq!(net.get(|s| &s.served), 1, "only the first connection");
    wait_for(|| net.get(|s| &s.handshakes) == 2).await;
    assert_eq!(
        net.get(|s| &s.failed_handshakes),
        0,
        "the server's own refusal isn't a failed handshake"
    );

    // Without the ticket, the verifier refuses it in the handshake. The
    // client has finished its side of the handshake by then, so it may
    // only learn of it when it reads.
    connector.forget("test");
    if let Ok(r) = connector
        .resync(&target, &resync_request(&block, end))
        .await
    {
        assert!(!r.early);
        assert!(Incoming::new(r.recv).line().await.is_err(), "got in");
    }
    wait_for(|| net.get(|s| &s.refused_by_verifier) == 1).await;
    assert_eq!(net.get(|s| &s.early_resyncs), 0);
    assert_eq!(net.get(|s| &s.served), 1);
    net.stop();
}

/// A refused resumed session whose handshake doesn't finish (here the gate
/// holds the client's Finished) is closed anyway after the server's limit,
/// 10 seconds. The close itself can't reach this client: the server hasn't
/// validated its address, and has spent what it may send unvalidated. So
/// the test lets the Finished through after the limit: the server's
/// connection is gone by then, so the handshake never completes and the
/// client never gets the code it would have had (1, after the handshake).
#[tokio::test(flavor = "multi_thread")]
async fn refused_session_that_never_finishes_its_handshake_is_closed() {
    let device = key(KeyAlgorithm::Ed25519);
    let other = key(KeyAlgorithm::P256);
    let net = Net::start(&[(device.public_key(), "full"), (other.public_key(), "full")]);
    let gate = Gate::new(net.addr).await;
    let target = Target {
        addr: gate.addr,
        ..net.target()
    };
    let connector = connector(&device);
    let (block, end) = session_with_output(&connector, &target).await;
    net.set_devices(&[(other.public_key(), "full")]).await;

    gate.hold();
    let r = connector
        .resync(&target, &resync_request(&block, end))
        .await
        .expect("the client's side of the handshake completes");
    assert!(r.early);
    wait_for(|| net.get(|s| &s.refused_by_recheck) == 1).await;
    tokio::time::sleep(Duration::from_secs(11)).await;
    gate.release();

    let closed = timeout(Duration::from_secs(20), r.connection.closed())
        .await
        .expect("the client's connection didn't end");
    eprintln!("the client's connection ended: {closed}");
    assert!(
        !matches!(
            &closed,
            quinn::ConnectionError::ApplicationClosed(c) if c.error_code == close::UNAUTHORIZED.into()
        ),
        "the server was still waiting for the handshake"
    );
    assert_eq!(net.get(|s| &s.handshakes), 1, "only the first connection");
    assert_eq!(net.get(|s| &s.early_resyncs), 0);
    assert_eq!(net.get(|s| &s.failed_handshakes), 0);
    net.stop();
}

/// The client side of the resumption gap, with 0-RTT: a client that kept
/// its session cache would send its early data to a server whose pin it
/// dropped. The connector rebuilds its config when the pins change, so the
/// resync gets no ticket, waits for a full handshake, and the verifier
/// refuses the server before anything is sent.
#[tokio::test(flavor = "multi_thread")]
async fn no_early_data_to_a_server_whose_pin_was_dropped() {
    let device = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(device.public_key(), "full")]);
    let connector = connector(&device);
    let (block, end) = session_with_output(&connector, &net.target()).await;
    let r = connector
        .resync(&net.target(), &resync_request(&block, end))
        .await
        .unwrap();
    assert!(r.early);
    let (c, _) = resync_replies(r).await;
    c.conn.close(0u32.into(), b"");

    let rotated = [key(KeyAlgorithm::Ed25519).public_key().clone()];
    let target = Target {
        pins: &rotated,
        ..net.target()
    };
    let e = connector
        .resync(&target, &resync_request(&block, end))
        .await
        .expect_err("resynced with a server it doesn't pin")
        .to_string();
    assert!(e.contains("is not trusted"), "{e}");
    assert_eq!(net.get(|s| &s.served), 2, "the third connection was served");
    net.stop();
}

/// A server that no longer knows the client's ticket (it restarted, say)
/// refuses the early data; the connector sends the resync request again
/// once the handshake is done, on a new control stream, and the server
/// gets it once.
#[tokio::test(flavor = "multi_thread")]
async fn refused_early_data_is_sent_again() {
    let host = key(KeyAlgorithm::Ed25519);
    let device = key(KeyAlgorithm::P256);
    let lookup: Arc<dyn baud_transport::DeviceLookup> =
        Arc::new(Trust(device.public_key().clone()));
    let config = || {
        let tls = baud_transport::server_config(signer(&host), Arc::clone(&lookup)).unwrap();
        let crypto = baud_transport::quic_server_crypto(tls).unwrap();
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        transport.max_concurrent_bidi_streams(1u8.into());
        config.transport_config(Arc::new(transport));
        config
    };
    let server = quinn::Endpoint::server(config(), "127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr().unwrap();
    let request = resync_request("block:x", 7);
    let want = request.as_bytes().to_vec();
    let srv = tokio::spawn({
        let server = server.clone();
        async move {
            let mut got = Vec::new();
            for _ in 0..2 {
                let conn = server.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let mut buf = vec![0u8; want.len()];
                recv.read_exact(&mut buf).await.unwrap();
                got.push(buf);
                send.write_all(b"ok\n").await.unwrap();
                let _ = timeout(TIMEOUT, conn.closed()).await;
            }
            got
        }
    });

    let connector = connector(&device);
    let pins = [host.public_key().clone()];
    let target = Target {
        id: "raw",
        addr,
        pins: &pins,
    };
    let read_reply = |mut recv: quinn::RecvStream| async move {
        let mut buf = [0u8; 3];
        recv.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ok\n");
    };
    let r = connector.resync(&target, &request).await.unwrap();
    assert!(!r.early, "no ticket yet");
    read_reply(r.recv).await;
    r.connection.close(0u32.into(), b"");

    // A new session cache: the client's ticket means nothing to it.
    server.set_server_config(Some(config()));
    let r = connector.resync(&target, &request).await.unwrap();
    assert!(!r.early, "the server refused the early data");
    read_reply(r.recv).await;
    r.connection.close(0u32.into(), b"");
    let got = srv.await.unwrap();
    assert_eq!(got, [request.as_bytes(), request.as_bytes()]);
    server.close(0u32.into(), b"");
}

/// quinn's server-side `RecvStream::is_0rtt()` says whether the handshake
/// was still running when the stream was *accepted*, not whether its data
/// came as 0-RTT: a stream the client sent in 0-RTT, accepted after the
/// handshake, reports `false`. Which is why the server keys its rule on
/// the handshake's success instead. From the rustls spike (issue #8).
#[tokio::test(flavor = "multi_thread")]
async fn is_0rtt_reflects_accept_time() {
    let host = key(KeyAlgorithm::Ed25519);
    let device = key(KeyAlgorithm::Ed25519);
    let lookup: Arc<dyn baud_transport::DeviceLookup> =
        Arc::new(Trust(device.public_key().clone()));
    let tls = baud_transport::server_config(signer(&host), lookup).unwrap();
    let crypto = baud_transport::quic_server_crypto(tls).unwrap();
    let server = quinn::Endpoint::server(
        quinn::ServerConfig::with_crypto(Arc::new(crypto)),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let addr = server.local_addr().unwrap();
    let ep = server.clone();
    let srv = tokio::spawn(async move {
        let mut flags = vec![];
        for _ in 0..2 {
            let incoming = ep.accept().await.unwrap();
            let (conn, established) = incoming.accept().unwrap().into_0rtt().unwrap();
            // Wait for the handshake before accepting the stream. On the
            // server this future also resolves if the handshake fails, so
            // check the connection too.
            established.await;
            assert!(conn.close_reason().is_none(), "handshake failed");
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            flags.push(recv.is_0rtt());
            recv.read_to_end(64).await.unwrap();
            send.write_all(b"ok").await.unwrap();
            send.finish().unwrap();
            let _ = timeout(TIMEOUT, conn.closed()).await;
        }
        flags
    });

    let tls =
        baud_transport::client_config(signer(&device), vec![host.public_key().clone()]).unwrap();
    let config =
        quinn::ClientConfig::new(Arc::new(baud_transport::quic_client_crypto(tls).unwrap()));
    let ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let request = |conn: quinn::Connection| async move {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(b"resync").await.unwrap();
        send.finish().unwrap();
        let reply = timeout(TIMEOUT, recv.read_to_end(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply, b"ok");
        conn
    };
    let conn = request(
        ep.connect_with(config.clone(), addr, SERVER_NAME)
            .unwrap()
            .await
            .unwrap(),
    )
    .await;
    conn.close(0u32.into(), b"");
    let (conn, accepted) = ep
        .connect_with(config, addr, SERVER_NAME)
        .unwrap()
        .into_0rtt()
        .unwrap_or_else(|_| panic!("no 0-RTT"));
    // Written before the handshake: this goes out as 0-RTT.
    let conn = request(conn).await;
    assert!(accepted.await, "the server accepted the 0-RTT data");
    conn.close(0u32.into(), b"");
    assert_eq!(
        srv.await.unwrap(),
        [false, false],
        "early data accepted after the handshake is not flagged"
    );
    server.close(0u32.into(), b"");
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

// ---- devices.* and host key rotation ----

/// One call on the local socket (scope `full`), after the hello: the whole
/// response.
fn local_call(socket: &Path, method: &str, params: Value) -> Value {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    for (id, method, params) in [
        (
            0,
            "server.hello",
            json!({
                "protocol": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION},
                "client": {"name": "baud-test", "version": "0"}}),
        ),
        (1, method, params),
    ] {
        let mut req =
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        req.push('\n');
        stream.write_all(req.as_bytes()).unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
    }
    serde_json::from_str(&line).unwrap()
}

impl Net {
    /// [`local_call`] on this server, off the async runtime.
    async fn local(&self, method: &str, params: Value) -> Value {
        let (socket, method) = (self.socket.clone(), method.to_owned());
        tokio::task::spawn_blocking(move || local_call(&socket, &method, params))
            .await
            .unwrap()
    }
}

/// No polling: only the calls themselves apply their changes.
fn no_poll(config: &mut DaemonConfig) {
    config.network.as_mut().unwrap().reload_interval = Duration::from_secs(3600);
}

/// `devices.revoke` closes the device's open connection before it answers,
/// well within a second, by label or by fingerprint; other devices stay.
/// The file keeps its comment, and the device can't come back.
#[tokio::test(flavor = "multi_thread")]
async fn revoke_closes_a_device_within_a_second() {
    let admin = key(KeyAlgorithm::Ed25519);
    let phone = key(KeyAlgorithm::P256);
    let tablet = key(KeyAlgorithm::Ed25519);
    let net = Net::start_with(
        &[
            (admin.public_key(), "full"),
            (phone.public_key(), "input"),
            (tablet.public_key(), "read-only"),
        ],
        no_poll,
    );
    let mut a = Client::connect(&connector(&admin), &net.target())
        .await
        .unwrap();
    let mut p = Client::connect(&connector(&phone), &net.target())
        .await
        .unwrap();
    let mut t = Client::connect(&connector(&tablet), &net.target())
        .await
        .unwrap();
    p.ok("session.list", json!({})).await;
    t.ok("session.list", json!({})).await;

    let list = a.ok("devices.list", json!({})).await;
    let devices = list["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 3);
    assert_eq!(devices[1]["label"], "device 1");
    assert_eq!(devices[1]["scope"], "input");
    assert_eq!(devices[1]["key"], phone.public_key().to_openssh());
    assert_eq!(
        devices[1]["fingerprint"],
        phone.public_key().fingerprint().to_string()
    );
    assert_eq!(devices[1]["added"], "2026-12-11");
    assert_eq!(devices[1]["connections"], 1);

    let reloads = net.get(|s| &s.reloads);
    let start = Instant::now();
    let r = a.ok("devices.revoke", json!({"device": "device 1"})).await;
    assert_eq!(r["closed"], 1, "closed by the call itself: {r}");
    assert_eq!(r["device"]["label"], "device 1");
    assert_eq!(closed_code(&p.conn).await, Some(close::REVOKED));
    let took = start.elapsed();
    assert!(took < Duration::from_secs(1), "took {took:?}");
    assert_eq!(net.get(|s| &s.reloads), reloads + 1);

    let file = std::fs::read_to_string(&net.devices).unwrap();
    assert!(file.starts_with("# test devices\n"), "{file}");
    assert!(!file.contains(&phone.public_key().to_openssh()), "{file}");
    assert!(
        Client::connect(&connector(&phone), &net.target())
            .await
            .is_err()
    );
    t.ok("session.list", json!({})).await;

    // By fingerprint.
    let fp = tablet.public_key().fingerprint().to_string();
    let r = a.ok("devices.revoke", json!({"device": fp})).await;
    assert_eq!(r["closed"], 1);
    assert_eq!(closed_code(&t.conn).await, Some(close::REVOKED));

    // Gone now.
    let e = a.err("devices.revoke", json!({"device": "device 1"})).await;
    assert_eq!(e["code"], json!(ErrorCode::NotFound.code()), "{e}");
    let list = a.ok("devices.list", json!({})).await;
    assert_eq!(list["devices"].as_array().unwrap().len(), 1);
    a.ok("api.list", json!({})).await;
    net.stop();
}

/// When the only full device is lost, a shell on the server recovers: the
/// local socket revokes it and adds a new device.
#[tokio::test(flavor = "multi_thread")]
async fn local_socket_recovers_when_the_only_full_device_is_lost() {
    let lost = key(KeyAlgorithm::Ed25519);
    let new = key(KeyAlgorithm::P256);
    let net = Net::start_with(&[(lost.public_key(), "full")], no_poll);
    let mut thief = Client::connect(&connector(&lost), &net.target())
        .await
        .unwrap();
    thief.ok("api.list", json!({})).await;

    let fp = lost.public_key().fingerprint().to_string();
    let r = net.local("devices.revoke", json!({"device": fp})).await;
    assert_eq!(r["result"]["closed"], 1, "{r}");
    assert_eq!(closed_code(&thief.conn).await, Some(close::REVOKED));

    // A key pasted from a .pub file, comment and all.
    let pasted = format!("{} me@new-phone", new.public_key().to_openssh());
    let add = json!({"key": pasted, "label": "New phone", "scope": "full"});
    let r = net.local("devices.add", add.clone()).await;
    let device = &r["result"]["device"];
    assert_eq!(device["label"], "New phone", "{r}");
    assert_eq!(device["scope"], "full");
    assert_eq!(device["connections"], 0);
    let added = device["added"].as_str().unwrap();
    assert_eq!(added.len(), 10, "{added}");
    let mut c = Client::connect(&connector(&new), &net.target())
        .await
        .unwrap();
    assert_eq!(c.scope, "full");
    c.ok("session.create", json!({})).await;
    let r = net.local("devices.list", json!({})).await;
    assert_eq!(r["result"]["devices"][0]["connections"], 1, "{r}");

    // What add refuses.
    let invalid = json!(ErrorCode::InvalidParams.code());
    let r = net.local("devices.add", add).await;
    assert_eq!(r["error"]["code"], invalid, "the key is there already: {r}");
    let other = key(KeyAlgorithm::Ed25519).public_key().to_openssh();
    for bad in [
        json!({"key": other, "label": "x", "scope": "session:nope:input"}),
        json!({"key": other, "label": " padded ", "scope": "full"}),
        json!({"key": "ssh-rsa AAAAB3NzaC1yc2E=", "label": "x", "scope": "full"}),
        json!({"key": "", "label": "x", "scope": "full"}),
    ] {
        let r = net.local("devices.add", bad.clone()).await;
        assert_eq!(r["error"]["code"], invalid, "{bad}: {r}");
    }
    let r = net.local("devices.list", json!({})).await;
    assert_eq!(r["result"]["devices"].as_array().unwrap().len(), 1);
    net.stop();
}

/// A label two devices share names neither: the error lists both
/// fingerprints, and nothing is revoked. A fingerprint names its device
/// even when another device has that fingerprint as its label.
#[tokio::test(flavor = "multi_thread")]
async fn shared_label_is_ambiguous() {
    let a = key(KeyAlgorithm::Ed25519);
    let b = key(KeyAlgorithm::P256);
    let c = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(a.public_key(), "full")]);
    let a_fp = a.public_key().fingerprint().to_string();
    let text = format!(
        "{} label=\"Phone\" scope=full added=2026-12-25\n\
         {} label=\"Phone\" scope=input added=2026-12-25\n\
         {} label=\"{a_fp}\" scope=read-only added=2026-12-25\n",
        a.public_key().to_openssh(),
        b.public_key().to_openssh(),
        c.public_key().to_openssh()
    );
    net.set_devices_raw(&text).await;
    let r = net
        .local("devices.revoke", json!({"device": "Phone"}))
        .await;
    assert_eq!(
        r["error"]["code"],
        json!(ErrorCode::Ambiguous.code()),
        "{r}"
    );
    let mut fps: Vec<&str> = r["error"]["data"]["fingerprints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    fps.sort_unstable();
    let mut want = [
        a.public_key().fingerprint().to_string(),
        b.public_key().fingerprint().to_string(),
    ];
    want.sort_unstable();
    assert_eq!(fps, want);
    let r = net.local("devices.list", json!({})).await;
    assert_eq!(r["result"]["devices"].as_array().unwrap().len(), 3);

    // a's fingerprint names a, not c (whose label it is).
    let narrower = json!({"device": a_fp, "scope": "input"});
    let r = net.local("devices.set_scope", narrower).await;
    assert_eq!(
        r["result"]["device"]["key"],
        a.public_key().to_openssh(),
        "{r}"
    );
    // c is still reachable by its own fingerprint.
    let c_fp = c.public_key().fingerprint().to_string();
    let r = net.local("devices.revoke", json!({"device": c_fp})).await;
    assert_eq!(r["result"]["device"]["label"], a_fp, "{r}");
    net.stop();
}

/// `devices.set_scope` closes the device's connection, which reconnects
/// with the new scope; the scope it has already closes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn set_scope_reconnects_with_the_new_scope() {
    let phone = key(KeyAlgorithm::Ed25519);
    let net = Net::start_with(&[(phone.public_key(), "input")], no_poll);
    let mut p = Client::connect(&connector(&phone), &net.target())
        .await
        .unwrap();
    p.ok("api.list", json!({})).await;

    let same = json!({"device": "device 0", "scope": "input"});
    let r = net.local("devices.set_scope", same).await;
    assert_eq!(r["result"]["closed"], 0, "{r}");
    assert_eq!(r["result"]["device"]["connections"], 1);
    p.ok("api.list", json!({})).await;

    let start = Instant::now();
    let narrower = json!({"device": "device 0", "scope": "read-only"});
    let r = net.local("devices.set_scope", narrower).await;
    assert_eq!(r["result"]["closed"], 1, "{r}");
    assert_eq!(r["result"]["device"]["scope"], "read-only");
    assert_eq!(closed_code(&p.conn).await, Some(close::REVOKED));
    assert!(start.elapsed() < Duration::from_secs(1));
    let p = Client::connect(&connector(&phone), &net.target())
        .await
        .unwrap();
    assert_eq!(p.scope, "read-only");

    let bad = json!({"device": "device 0", "scope": "everything"});
    let r = net.local("devices.set_scope", bad).await;
    assert_eq!(r["error"]["code"], json!(ErrorCode::InvalidParams.code()));
    net.stop();
}

/// Without the network listener the server trusts no device: `devices.*`
/// and the rotation are `method_not_found`.
#[test]
fn devices_need_the_listener() {
    let dirs = Dirs::new();
    let mut config = dirs.config();
    config.network = None;
    let daemon = Daemon::start(config).unwrap();
    let socket = daemon.socket_path().to_owned();
    let shutdown = daemon.shutdown_handle();
    let thread = thread::spawn(move || daemon.run());
    for method in ["devices.list", "server.rotate_host_key"] {
        let r = local_call(&socket, method, json!({}));
        assert_eq!(
            r["error"]["code"],
            json!(ErrorCode::MethodNotFound.code()),
            "{r}"
        );
    }
    shutdown.shutdown();
    thread.join().unwrap().unwrap();
}

/// `server.rotate_host_key`: connected clients get the new key signed by
/// the old one, check it against their pin and re-pin; their connections
/// stay up. A client holding only the old pin can't connect any more.
#[tokio::test(flavor = "multi_thread")]
async fn rotated_host_key_reaches_connected_clients() {
    let phone = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(phone.public_key(), "full")]);
    let mut p = Client::connect(&connector(&phone), &net.target())
        .await
        .unwrap();
    p.ok("api.list", json!({})).await;

    let r = net.local("server.rotate_host_key", json!({})).await;
    let result = &r["result"];
    assert_eq!(result["previous"], net.host.to_openssh(), "{r}");
    assert_eq!(
        result["previous_fingerprint"],
        net.host.fingerprint().to_string()
    );
    assert_eq!(
        result["notified"], 1,
        "the phone; the CLI's lines connection isn't told"
    );

    let start = Instant::now();
    while p.notes.is_empty() {
        assert!(start.elapsed() < TIMEOUT, "no notification");
        p.ok("api.list", json!({})).await;
    }
    let n = &p.notes[0];
    assert_eq!(n["method"], "client.host_key_rotated");
    let params = serde_json::from_value(n["params"].clone()).unwrap();
    let rotation = Rotation::from_params(&params).unwrap();
    let new = rotation
        .verify(std::slice::from_ref(&net.host))
        .unwrap()
        .clone();
    assert_eq!(new.to_openssh(), result["key"]);
    assert_eq!(new.fingerprint().to_string(), result["fingerprint"]);
    // Only the old pin's own signature counts.
    assert!(rotation.verify(std::slice::from_ref(&new)).is_err());

    // The open connection stays up.
    p.ok("session.list", json!({})).await;

    // The old pin alone (a fresh connector: no ticket) fails.
    assert!(
        Client::connect(&connector(&phone), &net.target())
            .await
            .is_err()
    );
    // Re-pinned, it connects: with both pins, then with the new one only.
    for pins in [vec![net.host.clone(), new.clone()], vec![new.clone()]] {
        let target = Target {
            id: "test",
            addr: net.addr,
            pins: &pins,
        };
        let mut c = Client::connect(&connector(&phone), &target).await.unwrap();
        c.ok("api.list", json!({})).await;
    }
    net.stop();
}

// ---- Pairing ----

/// A client with a pairing open, and the pairing's link.
struct Host {
    client: Client,
    link: Link,
    words: String,
}

impl Host {
    /// `device` connects and opens a pairing with `params`.
    async fn open(net: &Net, device: &Arc<SigningKey>, params: Value) -> Self {
        let mut client = Client::connect(&connector(device), &net.target())
            .await
            .unwrap();
        let r = client.ok("devices.pair", params).await;
        let link: Link = r["link"].as_str().unwrap().parse().unwrap();
        assert_eq!(link.host, net.host.fingerprint());
        assert_eq!(r["fingerprint"], net.host.fingerprint().to_string());
        Self {
            client,
            link,
            words: r["words"].as_str().unwrap().to_owned(),
        }
    }

    /// The `client.pairing_ended` notification's params.
    async fn ended(&mut self) -> Value {
        let start = Instant::now();
        while self.client.notes.is_empty() {
            assert!(start.elapsed() < TIMEOUT, "no notification");
            self.client.ok("api.list", json!({})).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let n = self.client.notes.remove(0);
        assert_eq!(n["method"], "client.pairing_ended");
        n["params"].clone()
    }
}

/// `device` tries to pair with `link`.
async fn join(device: &Arc<SigningKey>, link: &Link) -> Result<Paired, PairError> {
    pair(signer(device), &link.clone().into(), "phone").await
}

/// The link with another code.
fn wrong(link: &Link) -> Link {
    Link {
        code: Code::generate().unwrap(),
        ..link.clone()
    }
}

fn not_pairing(r: &Result<Paired, PairError>) -> bool {
    matches!(r, Err(PairError::Connect(tried))
        if tried.iter().all(|(_, why)| *why == ConnectFailure::NotPairing))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_pairs_once_with_a_code() {
    let laptop = key(KeyAlgorithm::Ed25519);
    let net = Net::start_with(&[(laptop.public_key(), "full")], no_poll);
    let mut host = Host::open(&net, &laptop, json!({"scope": "input"})).await;
    assert_eq!(host.link.addresses.len(), 1);
    assert_eq!(host.link.addresses[0].to_string(), net.addr.to_string());

    // A device nobody trusts still can't connect, pairing or not.
    let phone = key(KeyAlgorithm::P256);
    assert!(
        Client::connect(&connector(&phone), &net.target())
            .await
            .is_err()
    );

    let paired = join(&phone, &host.link).await.unwrap();
    assert_eq!(paired.host, net.host);
    assert_eq!(
        (paired.label.as_str(), paired.scope),
        ("phone", Scope::Input)
    );
    let ended = host.ended().await;
    assert_eq!(ended["outcome"], "paired");
    assert_eq!(ended["confirmation"], paired.confirmation.to_string());
    assert_eq!(
        ended["device"]["fingerprint"],
        phone.public_key().fingerprint().to_string()
    );

    // It is in with the scope it was given, and the code is used up.
    let mut c = Client::connect(&connector(&phone), &net.target())
        .await
        .unwrap();
    assert_eq!(c.scope, "input");
    c.ok("session.list", json!({})).await;
    assert!(not_pairing(
        &join(&key(KeyAlgorithm::P256), &host.link).await
    ));
    let devices = host.client.ok("devices.list", json!({})).await;
    assert_eq!(devices["devices"][1]["label"], "phone");
    assert_eq!(devices["devices"].as_array().unwrap().len(), 2);
    assert_eq!(net.get(|s| &s.paired), 1);

    // With the words and the address alone, and a label from the server.
    let mut host = Host::open(
        &net,
        &laptop,
        json!({"scope": "read-only", "label": "Kitchen tablet"}),
    )
    .await;
    let tablet = key(KeyAlgorithm::Ed25519);
    let typed = Invitation {
        addresses: host.link.addresses.clone(),
        host: None,
        code: Code::from_words(&host.words).unwrap(),
    };
    let paired = pair(signer(&tablet), &typed, "tablet").await.unwrap();
    assert_eq!(paired.host, net.host);
    assert_eq!(paired.label, "Kitchen tablet");
    assert_eq!(host.ended().await["device"]["label"], "Kitchen tablet");

    // Pairing a trusted device again changes its scope and nothing else.
    let mut host = Host::open(&net, &laptop, json!({"scope": "read-only"})).await;
    let again = pair(signer(&phone), &host.link.clone().into(), "other name")
        .await
        .unwrap();
    assert_eq!(
        (again.label.as_str(), again.scope),
        ("phone", Scope::ReadOnly)
    );
    assert_eq!(host.ended().await["outcome"], "paired");
    assert_eq!(closed_code(&c.conn).await, Some(close::REVOKED));
    net.stop();
}

/// Whether a device that pairs is new is decided by the file as it is, not
/// by the table the server last read from it.
#[tokio::test(flavor = "multi_thread")]
async fn pairing_goes_by_the_file_as_it_is() {
    let laptop = key(KeyAlgorithm::Ed25519);
    let phone = key(KeyAlgorithm::P256);
    let both = [(laptop.public_key(), "full"), (phone.public_key(), "input")];
    let net = Net::start_with(&both, no_poll);

    // Taken out by hand since: it is added again.
    write_devices(&net.devices, &both[..1]);
    let mut host = Host::open(&net, &laptop, json!({"scope": "input"})).await;
    let paired = join(&phone, &host.link).await.unwrap();
    assert_eq!(paired.label.as_str(), "phone");
    assert_eq!(host.ended().await["outcome"], "paired");
    let file = std::fs::read_to_string(&net.devices).unwrap();
    assert!(file.contains(&phone.public_key().to_openssh()), "{file}");

    // Put in by hand since: it gets the new scope, and keeps its label.
    let tablet = key(KeyAlgorithm::Ed25519);
    write_devices(&net.devices, &[both[0], (tablet.public_key(), "read-only")]);
    let mut host = Host::open(&net, &laptop, json!({"scope": "input"})).await;
    let paired = join(&tablet, &host.link).await.unwrap();
    assert_eq!(
        (paired.label.as_str(), paired.scope),
        ("device 1", Scope::Input)
    );
    assert_eq!(host.ended().await["outcome"], "paired");
    net.stop();
}

/// Five wrong codes end the pairing, and then the right one is no use.
#[tokio::test(flavor = "multi_thread")]
async fn five_wrong_codes_end_a_pairing() {
    let laptop = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(laptop.public_key(), "full")]);
    let mut host = Host::open(&net, &laptop, json!({"scope": "full"})).await;
    let thief = key(KeyAlgorithm::Ed25519);
    for _ in 0..5 {
        let r = join(&thief, &wrong(&host.link)).await;
        assert!(matches!(r, Err(PairError::WrongCode)), "{r:?}");
    }
    assert_eq!(host.ended().await["outcome"], "too_many_failures");
    assert!(not_pairing(&join(&thief, &host.link).await));
    assert_eq!(net.get(|s| &s.refused_pairings), 5);
    assert_eq!(net.get(|s| &s.paired), 0);
    net.stop();
}

/// Everything else that ends a pairing.
#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_ends_with_its_time_its_owner_or_its_key() {
    let (laptop, desktop) = (key(KeyAlgorithm::Ed25519), key(KeyAlgorithm::Ed25519));
    let phone = key(KeyAlgorithm::Ed25519);
    let mut trusted = vec![
        (laptop.public_key(), "full"),
        (desktop.public_key(), "full"),
    ];
    let full = json!({"scope": "full"});

    // Its time.
    let net = Net::start_with(&trusted, |c| {
        c.network.as_mut().unwrap().pairing_lifetime = Duration::from_millis(300);
    });
    let mut host = Host::open(&net, &laptop, full.clone()).await;
    assert_eq!(host.ended().await["outcome"], "expired");
    assert!(not_pairing(&join(&phone, &host.link).await));
    net.stop();

    let net = Net::start(&trusted);
    // Cancelled; and one at a time, each its owner's.
    let mut host = Host::open(&net, &laptop, full.clone()).await;
    let mut other = Client::connect(&connector(&desktop), &net.target())
        .await
        .unwrap();
    let e = other.err("devices.pair", full.clone()).await;
    assert_eq!(e["code"], ErrorCode::InvalidRequest.code(), "{e}");
    let e = other.err("devices.cancel_pairing", json!({})).await;
    assert_eq!(e["code"], ErrorCode::NotFound.code(), "{e}");
    host.client.ok("devices.cancel_pairing", json!({})).await;
    assert_eq!(host.ended().await["outcome"], "cancelled");
    assert!(not_pairing(&join(&phone, &host.link).await));

    // The host key in its link was replaced.
    let r = host.client.ok("devices.pair", full.clone()).await;
    other.ok("server.rotate_host_key", json!({})).await;
    let link: Link = r["link"].as_str().unwrap().parse().unwrap();
    host.client.notes.clear();
    assert!(not_pairing(&join(&phone, &link).await));

    // Its owner left: another connection may pair at once.
    host.client.ok("devices.pair", full.clone()).await;
    host.client.conn.close(0u32.into(), b"");
    let start = Instant::now();
    loop {
        let r = other.call("devices.pair", full.clone()).await.unwrap();
        if r.get("result").is_some() {
            break;
        }
        assert!(start.elapsed() < TIMEOUT, "{r}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Its owner was revoked.
    trusted.pop();
    net.set_devices(&trusted).await;
    assert!(not_pairing(&join(&phone, &link).await));
    assert_eq!(net.get(|s| &s.paired), 0);
    net.stop();
}

/// A pairing connection takes one well-formed `pairing.enroll` and nothing
/// else, and only a proof counts as a try.
#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_connection_does_nothing_else() {
    let laptop = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(laptop.public_key(), "full")]);
    let mut host = Host::open(&net, &laptop, json!({"scope": "full"})).await;
    let stranger = key(KeyAlgorithm::Ed25519);
    let send = |line: String| {
        let mut tls =
            baud_transport::client_config(signer(&stranger), vec![net.host.clone()]).unwrap();
        tls.alpn_protocols = vec![PAIR_ALPN.to_vec()];
        let config =
            quinn::ClientConfig::new(Arc::new(baud_transport::quic_client_crypto(tls).unwrap()));
        let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let connecting = endpoint
            .connect_with(config, net.addr, SERVER_NAME)
            .unwrap();
        async move {
            let conn = connecting.await.unwrap();
            let (mut send, recv) = conn.open_bi().await.unwrap();
            send.write_all(line.as_bytes()).await.unwrap();
            let answer = Incoming::new(recv).line().await;
            assert_eq!(closed_code(&conn).await, Some(close::NORMAL));
            answer
        }
    };
    let request = |method: &str, params: Value| {
        json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}).to_string() + "\n"
    };
    for (line, code) in [
        (
            request("session.list", json!({})),
            ErrorCode::MethodNotFound,
        ),
        (
            request(
                "server.hello",
                json!({"protocol": {"min": 0, "max": 9}, "client": {"name": "x", "version": "0"}}),
            ),
            ErrorCode::MethodNotFound,
        ),
        (
            request("pairing.enroll", json!({"label": "x"})),
            ErrorCode::InvalidParams,
        ),
        (
            request("pairing.enroll", json!({"label": "\n", "proof": ""})),
            ErrorCode::InvalidParams,
        ),
        ("{\n".into(), ErrorCode::ParseError),
    ] {
        let answer = send(line.clone()).await.unwrap();
        assert_eq!(answer["error"]["code"], code.code(), "{line}: {answer}");
    }
    // Too long: closed without an answer.
    assert!(send("x".repeat(MAX_LINE + 1) + "\n").await.is_err());
    // None of that counted: four wrong proofs still leave the code good.
    for _ in 0..4 {
        let line = request("pairing.enroll", json!({"label": "x", "proof": "bm90"}));
        let answer = send(line).await.unwrap();
        assert_eq!(answer["error"]["code"], ErrorCode::PermissionDenied.code());
    }
    join(&stranger, &host.link).await.unwrap();
    assert_eq!(host.ended().await["outcome"], "paired");
    // Not on the control plane, and pairing needs frames.
    let e = host.client.err("pairing.enroll", json!({})).await;
    assert_eq!(e["code"], ErrorCode::MethodNotFound.code());
    let r = net.local("devices.pair", json!({"scope": "full"})).await;
    assert_eq!(r["error"]["code"], ErrorCode::MethodNotFound.code(), "{r}");
    for bad in [
        json!({"scope": "root"}),
        json!({"scope": "full", "label": ""}),
        json!({"scope": "full", "addresses": ["not an address"]}),
        json!({"scope": "full", "addresses": vec!["desk"; 9]}),
    ] {
        let e = host.client.err("devices.pair", bad.clone()).await;
        assert_eq!(e["code"], ErrorCode::InvalidParams.code(), "{bad}: {e}");
    }
    // Given addresses are used as they are, with the listener's port.
    let r = host
        .client
        .ok(
            "devices.pair",
            json!({"scope": "full", "addresses": ["desk.example", "192.0.2.7:99"]}),
        )
        .await;
    assert_eq!(
        r["addresses"],
        json!([format!("desk.example:{}", net.addr.port()), "192.0.2.7:99"])
    );
    net.stop();
}

/// A key the file refuses can't be paired over, and the code is used up.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_enrollment_is_reported() {
    let laptop = key(KeyAlgorithm::Ed25519);
    let phone = key(KeyAlgorithm::Ed25519);
    let net = Net::start(&[(laptop.public_key(), "full")]);
    let mut host = Host::open(&net, &laptop, json!({"scope": "full"})).await;
    // A line for the phone that grants nothing.
    net.set_devices_raw(&format!(
        "{} label=\"laptop\" scope=full added=2026-12-11\n{} label=\"phone\" scope=nonsense added=2026-12-11\n",
        laptop.public_key().to_openssh(),
        phone.public_key().to_openssh()
    ))
    .await;
    let r = join(&phone, &host.link).await;
    assert!(matches!(r, Err(PairError::Refused(_))), "{r:?}");
    let ended = host.ended().await;
    assert_eq!(ended["outcome"], "failed");
    assert!(ended["message"].as_str().unwrap().contains("already"));
    assert!(not_pairing(&join(&phone, &host.link).await));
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
    let first = Daemon::start(dirs.config()).unwrap().host_key().unwrap();
    let second = start_again(dirs.config()).unwrap().host_key().unwrap();
    assert_eq!(first, second);
    assert_eq!(first.algorithm(), KeyAlgorithm::Ed25519);
}
