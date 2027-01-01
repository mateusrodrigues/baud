//! Pairing and then connecting over QUIC on every platform that has
//! clients, Windows included, where the daemon that `client.rs` tests
//! against doesn't run. A stand-in for the server takes its place: the same
//! TLS and pairing code on a loopback socket, and the least of the protocol
//! that shows a whole connection working.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use baud_auth::pairing::{Proof, Side};
use baud_auth::{KeyAlgorithm, PublicKey, SigningKey};
use baud_client_core::link::quic::{ConnectError, QuicDialer};
use baud_client_core::pairing::{Address, Code, Confirmation, Invitation, join, this_device};
use baud_client_core::servers::{Name, Servers};
use baud_proto::frame::{Frame, HEADER_LEN, Header, PaneHandle};
use baud_proto::methods::{Framing, Hello, HelloResult, Software};
use baud_proto::pairing::{Enroll, EnrollResult};
use baud_proto::{Message, PROTOCOL_VERSION, Request, Response};
use baud_transport::{DeviceLookup, KeySigner, close, pairing, peer_key};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

/// How long the stand-in gets for everything a test asks of it.
const TIMEOUT: Duration = Duration::from_secs(20);

/// The keys the stand-in trusts.
#[derive(Debug, Default)]
struct Trusted(Mutex<Vec<PublicKey>>);

impl DeviceLookup for Trusted {
    fn is_authorized(&self, key: &PublicKey) -> bool {
        self.0.lock().unwrap().contains(key)
    }
}

/// Where a test's device keeps its key and its servers.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("baud-network-{}-{name}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn servers(&self) -> Servers {
        Servers::at(self.0.join("client"))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct StandIn {
    endpoint: quinn::Endpoint,
    host: Arc<dyn KeySigner>,
    trusted: Arc<Trusted>,
}

impl StandIn {
    /// Within a Tokio runtime.
    fn bind() -> Self {
        let host: Arc<dyn KeySigner> =
            Arc::new(SigningKey::generate(KeyAlgorithm::Ed25519).unwrap());
        let trusted = Arc::new(Trusted::default());
        let config = server_config(&host, &trusted);
        let endpoint = quinn::Endpoint::server(config, (Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        Self {
            endpoint,
            host,
            trusted,
        }
    }

    fn address(&self) -> Address {
        self.endpoint.local_addr().unwrap().try_into().unwrap()
    }

    /// The next connection, or `None` if its handshake failed.
    async fn accept(&self) -> Option<quinn::Connection> {
        let incoming = self.endpoint.accept().await.unwrap();
        let config = Arc::new(server_config(&self.host, &self.trusted));
        incoming.accept_with(config).unwrap().await.ok()
    }

    /// Pairs with whoever connects and knows `code`.
    async fn pair(&self, code: &Code) -> Confirmation {
        let c = self.accept().await.unwrap();
        let device = peer_key(&c).unwrap();
        let host = self.host.public_key().fingerprint();
        let binding = pairing::binding(&c, host, device.fingerprint()).unwrap();
        let (mut send, recv) = c.accept_bi().await.unwrap();
        let request = read_request(&mut BufReader::new(recv)).await;
        let params = request.params::<Enroll>().unwrap();
        let proof = Proof::from_base64(&params.proof).unwrap();
        assert!(code.verify(Side::Device, &binding, &proof));
        self.trusted.0.lock().unwrap().push(device);
        let result = EnrollResult {
            proof: code.proof(Side::Server, &binding).to_base64(),
            label: params.label,
            scope: "full".into(),
            server: "desk".into(),
        };
        let answer = line(&Response::result::<Enroll>(request.id, &result));
        send.write_all(&answer).await.unwrap();
        send.finish().unwrap();
        let _ = send.stopped().await;
        pairing::confirmation(&c, &binding).unwrap()
    }

    /// Serves one connection: shakes hands, answers the first call with a
    /// pane, and echoes the first input on that pane's stream.
    async fn serve(&self, pane: PaneHandle) {
        let c = self.accept().await.unwrap();
        let (mut send, recv) = c.accept_bi().await.unwrap();
        let mut control = BufReader::new(recv);
        let hello = read_request(&mut control).await;
        assert_eq!(hello.params::<Hello>().unwrap().framing, Framing::Frames);
        let result = HelloResult {
            protocol: PROTOCOL_VERSION,
            server: software("stand-in"),
            scope: "full".into(),
            instance: None,
        };
        send.write_all(&line(&Response::result::<Hello>(hello.id, &result)))
            .await
            .unwrap();

        let mut input = BufReader::new(c.accept_uni().await.unwrap());
        let Frame::Input { data, .. } = read_frame(&mut input).await else {
            panic!("not input")
        };
        // The pane's stream gets a head start on the answer that names it.
        let mut output = c.open_uni().await.unwrap();
        let echo = Frame::Output {
            pane,
            offset: 0,
            data,
        };
        output.write_all(&encode(&echo)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let Frame::Control(call) = read_frame(&mut control).await else {
            panic!("not a call")
        };
        assert_eq!(call, CALL);
        let answer = Frame::Control(answer(pane));
        send.write_all(&encode(&answer)).await.unwrap();

        // The client is done once it ends the control stream.
        assert!(control.fill_buf().await.unwrap().is_empty());
        c.close(close::NORMAL.into(), b"");
        self.endpoint.wait_idle().await;
    }
}

/// The config of one connection to a server that is pairing, which takes
/// trusted devices too.
fn server_config(host: &Arc<dyn KeySigner>, trusted: &Arc<Trusted>) -> quinn::ServerConfig {
    let normal = baud_transport::server_config(Arc::clone(host), Arc::clone(trusted) as _);
    let sessions = Arc::clone(&normal.unwrap().session_storage);
    let tls = pairing::server_config(Arc::clone(host), Arc::clone(trusted) as _, sessions).unwrap();
    quinn::ServerConfig::with_crypto(Arc::new(baud_transport::quic_server_crypto(tls).unwrap()))
}

const CALL: &str = r#"{"jsonrpc":"2.0","id":1,"method":"block.subscribe"}"#;

fn answer(pane: PaneHandle) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":1,"result":{{"pane":{}}}}}"#,
        pane.get()
    )
}

fn software(name: &str) -> Software {
    Software {
        name: name.into(),
        version: "0".into(),
    }
}

fn line(response: &Response) -> Vec<u8> {
    let mut line = serde_json::to_vec(response).unwrap();
    line.push(b'\n');
    line
}

fn encode(frame: &Frame) -> Vec<u8> {
    let mut bytes = Vec::new();
    frame.encode(&mut bytes).unwrap();
    bytes
}

async fn read_request(stream: &mut BufReader<quinn::RecvStream>) -> Request {
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    match Message::parse(line.trim_end()) {
        Ok(Message::Request(request)) => request,
        other => panic!("not a request: {other:?}"),
    }
}

async fn read_frame(stream: &mut BufReader<quinn::RecvStream>) -> Frame {
    let mut header = [0; HEADER_LEN];
    stream.read_exact(&mut header).await.unwrap();
    let header = Header::parse(&header).unwrap();
    let mut payload = vec![0; header.len as usize];
    stream.read_exact(&mut payload).await.unwrap();
    header.with_payload(payload).unwrap()
}

/// Runs `serve` with a stand-in on a thread of its own. Returns where the
/// stand-in listens, its host key, and the thread to join.
fn start<F, T>(serve: F) -> (Address, PublicKey, thread::JoinHandle<T>)
where
    F: AsyncFnOnce(StandIn) -> T + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let server = StandIn::bind();
            tx.send((server.address(), server.host.public_key().clone()))
                .unwrap();
            tokio::time::timeout(TIMEOUT, serve(server)).await.unwrap()
        })
    });
    let (address, host) = rx.recv().unwrap();
    (address, host, thread)
}

/// From an invitation to output from a pane, with what was saved read back
/// from the files in between.
#[test]
fn a_device_pairs_then_connects() {
    let dir = Scratch::new("pairs");
    let code = Code::generate().unwrap();
    let pane = PaneHandle::new(7).unwrap();
    let (address, host, server) = {
        let code = code.clone();
        start(async move |server| {
            let digits = server.pair(&code).await;
            server.serve(pane).await;
            digits
        })
    };
    let invitation = Invitation {
        addresses: vec![address.clone()],
        host: Some(host.fingerprint()),
        code,
    };
    let joined = join(&dir.servers(), &invitation, &this_device(), None).unwrap();
    assert_eq!(joined.paired.label.as_str(), this_device());
    assert_eq!(joined.server.name, "desk");
    let saved = dir.servers().get("desk").unwrap().unwrap();
    assert_eq!(saved.keys, [host]);
    assert_eq!(saved.addresses, [address]);

    let dialer = QuicDialer::new(dir.servers(), "desk", software("test"));
    let mut link = dialer.connect().unwrap();
    assert_eq!(link.hello.server.name, "stand-in");
    let input = Frame::Input {
        pane,
        offset: 0,
        data: b"hello".to_vec(),
    };
    link.sink
        .write(&[input, Frame::Control(CALL.into())])
        .unwrap();
    // The answer first, though the output was sent before it.
    let answered = link.source.read().unwrap();
    assert_eq!(answered, Some(Frame::Control(answer(pane))));
    let output = Frame::Output {
        pane,
        offset: 0,
        data: b"hello".to_vec(),
    };
    assert_eq!(link.source.read().unwrap(), Some(output));
    link.sink.finish();
    assert_eq!(link.source.read().unwrap(), None);
    drop((link, dialer));
    assert_eq!(server.join().unwrap(), joined.paired.confirmation);
}

/// A device the server doesn't trust gets nowhere, and is told to pair; and
/// a server with another host key isn't talked to.
#[test]
fn keys_that_are_not_trusted_are_refused() {
    let dir = Scratch::new("refused");
    let (address, host, server) = start(async |server: StandIn| {
        for _ in 0..2 {
            assert!(server.accept().await.is_none());
        }
    });
    let stranger = SigningKey::generate(KeyAlgorithm::Ed25519).unwrap();
    for (key, name, why) in [
        (host, "desk", "doesn't trust this device"),
        (
            stranger.public_key().clone(),
            "other",
            "isn't the server this device paired with",
        ),
    ] {
        dir.servers()
            .save(key, vec![address.clone()], Name::Exactly(name))
            .unwrap();
        match QuicDialer::new(dir.servers(), name, software("test")).connect() {
            Err(ConnectError::Failed {
                message,
                fatal: true,
            }) => assert!(message.contains(why), "{message}"),
            Err(e) => panic!("{e:?}"),
            Ok(_) => panic!("connected to {name}"),
        }
    }
    server.join().unwrap();
}
