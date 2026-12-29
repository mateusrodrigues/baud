use std::net::Ipv4Addr;
use std::sync::Mutex;

use baud_auth::{KeyAlgorithm, SigningKey};
use baud_proto::Response;

use super::*;
use crate::{client_config as normal_client_config, quic_server_crypto};

fn signer(alg: KeyAlgorithm) -> Arc<dyn KeySigner> {
    Arc::new(SigningKey::generate(alg).unwrap())
}

/// Trusts the keys it was given; counts refusals.
#[derive(Debug, Default)]
struct Known {
    keys: Vec<PublicKey>,
    refused: Mutex<u32>,
}

impl DeviceLookup for Known {
    fn is_authorized(&self, key: &PublicKey) -> bool {
        self.keys.contains(key)
    }

    fn refused(&self, _: &crate::Reject) {
        *self.refused.lock().unwrap() += 1;
    }
}

struct Server {
    endpoint: quinn::Endpoint,
    host: Arc<dyn KeySigner>,
    known: Arc<Known>,
    sessions: Arc<dyn StoresServerSessions>,
}

impl Server {
    fn new(keys: Vec<PublicKey>) -> Self {
        let host = signer(KeyAlgorithm::Ed25519);
        let known = Arc::new(Known {
            keys,
            ..Known::default()
        });
        let tls = crate::server_config(Arc::clone(&host), Arc::clone(&known) as _).unwrap();
        let sessions = Arc::clone(&tls.session_storage);
        let config = quinn::ServerConfig::with_crypto(Arc::new(quic_server_crypto(tls).unwrap()));
        let endpoint = quinn::Endpoint::server(config, (Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        Self {
            endpoint,
            host,
            known,
            sessions,
        }
    }

    fn address(&self) -> Address {
        self.endpoint.local_addr().unwrap().try_into().unwrap()
    }

    /// Accepts one connection as a server that is pairing does.
    async fn accept(&self) -> Result<quinn::Connection, ConnectionError> {
        let tls = server_config(
            Arc::clone(&self.host),
            Arc::clone(&self.known) as _,
            Arc::clone(&self.sessions),
        )
        .unwrap();
        let config = quinn::ServerConfig::with_crypto(Arc::new(quic_server_crypto(tls).unwrap()));
        let incoming = self.endpoint.accept().await.unwrap();
        incoming.accept_with(Arc::new(config))?.await
    }

    /// Reads the request, and answers with a proof made with `code`.
    async fn answer(&self, c: &quinn::Connection, code: &Code) -> (PublicKey, EnrollParams) {
        let key = peer_key(c).unwrap();
        let binding = binding(c, self.host.public_key().fingerprint(), key.fingerprint()).unwrap();
        let (mut send, mut recv) = c.accept_bi().await.unwrap();
        let line = recv.read_to_end(MAX_LINE).await.unwrap();
        let Ok(Message::Request(request)) =
            Message::parse(std::str::from_utf8(&line).unwrap().trim_end())
        else {
            panic!("not a request")
        };
        let params = request.params::<Enroll>().unwrap();
        let proof = Proof::from_base64(&params.proof).unwrap();
        assert!(code.verify(Side::Device, &binding, &proof));
        let result = EnrollResult {
            proof: code.proof(Side::Server, &binding).to_base64(),
            label: params.label.clone(),
            scope: "full".into(),
            server: "desk".into(),
        };
        let mut answer =
            serde_json::to_vec(&Response::result::<Enroll>(request.id, &result)).unwrap();
        answer.push(b'\n');
        send.write_all(&answer).await.unwrap();
        let _ = send.finish();
        let _ = send.stopped().await;
        (key, params)
    }
}

fn invitation(server: &Server, host: bool, code: &Code) -> Invitation {
    Invitation {
        addresses: vec![server.address()],
        host: host.then(|| server.host.public_key().fingerprint()),
        code: code.clone(),
    }
}

/// A device nobody knows pairs, with the fingerprint from the link and
/// without it, with either kind of key; both ends show the same digits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_device_pairs() {
    for (alg, with_host) in [(KeyAlgorithm::Ed25519, true), (KeyAlgorithm::P256, false)] {
        let server = Server::new(vec![]);
        let code = Code::generate().unwrap();
        let invitation = invitation(&server, with_host, &code);
        let device = signer(alg);
        let served = async {
            let c = server.accept().await.unwrap();
            assert_eq!(crate::alpn(&c).as_deref(), Some(PAIR_ALPN));
            let (key, params) = server.answer(&c, &code).await;
            let b = binding(
                &c,
                server.host.public_key().fingerprint(),
                key.fingerprint(),
            )
            .unwrap();
            (key, params, confirmation(&c, &b).unwrap())
        };
        let (paired, (key, params, digits)) =
            tokio::join!(pair(Arc::clone(&device), &invitation, "phone"), served);
        let paired = paired.unwrap();
        assert_eq!(&key, device.public_key());
        assert_eq!(params.label, "phone");
        assert_eq!(&paired.host, server.host.public_key());
        assert_eq!(paired.address, server.address());
        assert_eq!(paired.server, "desk");
        assert_eq!(paired.confirmation, digits);
    }
}

/// While the server is pairing, an unknown key still can't make a normal
/// connection, not even by offering both protocols; a known one can.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_pairing_connections_take_unknown_keys() {
    let known = signer(KeyAlgorithm::Ed25519);
    let server = Server::new(vec![known.public_key().clone()]);
    let endpoint = quinn::Endpoint::client((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let addr = server.endpoint.local_addr().unwrap();
    let server = &server;
    let connect = |device: Arc<dyn KeySigner>, alpn: &[&[u8]]| {
        let mut tls = normal_client_config(device, vec![server.host.public_key().clone()]).unwrap();
        tls.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        let config = quinn::ClientConfig::new(Arc::new(quic_client_crypto(tls).unwrap()));
        let connecting = endpoint.connect_with(config, addr, SERVER_NAME).unwrap();
        async move { tokio::join!(connecting, server.accept()) }
    };
    let stranger = signer(KeyAlgorithm::Ed25519);
    for alpn in [
        &[ALPN][..],
        &[ALPN, PAIR_ALPN],
        &[PAIR_ALPN, ALPN],
        &[PAIR_ALPN, b"other"],
    ] {
        let (_, accepted) = connect(Arc::clone(&stranger), alpn).await;
        assert!(accepted.is_err(), "{alpn:?}");
    }
    assert_eq!(*server.known.refused.lock().unwrap(), 4);
    let (_client, accepted) = connect(stranger, &[PAIR_ALPN]).await;
    assert_eq!(crate::alpn(&accepted.unwrap()).as_deref(), Some(PAIR_ALPN));
    let (_client, accepted) = connect(known, &[ALPN]).await;
    assert_eq!(crate::alpn(&accepted.unwrap()).as_deref(), Some(ALPN));
}

/// A server that isn't pairing says so, and the link's fingerprint keeps
/// the client from another server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_client_says_why_it_cannot_connect() {
    let server = Server::new(vec![]);
    let code = Code::generate().unwrap();
    let device = signer(KeyAlgorithm::Ed25519);

    let good = invitation(&server, true, &code);
    let (failed, _) = tokio::join!(pair(Arc::clone(&device), &good, "phone"), async {
        server.endpoint.accept().await.unwrap().await
    });
    let Err(PairError::Connect(tried)) = failed else {
        panic!("{failed:?}")
    };
    assert_eq!(tried, [(server.address(), ConnectFailure::NotPairing)]);

    let mut other = good;
    other.host = Some(device.public_key().fingerprint());
    let (failed, _) = tokio::join!(pair(Arc::clone(&device), &other, "phone"), server.accept());
    let Err(PairError::Connect(tried)) = failed else {
        panic!("{failed:?}")
    };
    assert_eq!(tried, [(server.address(), ConnectFailure::OtherHost)]);
}

/// Someone who answers without knowing the code gets a proof they can't
/// use, and their key isn't kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_without_the_code_is_not_trusted() {
    let server = Server::new(vec![]);
    let code = Code::generate().unwrap();
    let invitation = invitation(&server, false, &code);
    let served = async {
        let c = server.accept().await.unwrap();
        let (mut send, mut recv) = c.accept_bi().await.unwrap();
        let line = recv.read_to_end(MAX_LINE).await.unwrap();
        let Ok(Message::Request(request)) =
            Message::parse(std::str::from_utf8(&line).unwrap().trim_end())
        else {
            panic!("not a request")
        };
        // The best it can do: send the device's own proof back.
        let result = EnrollResult {
            proof: request.params::<Enroll>().unwrap().proof,
            label: "phone".into(),
            scope: "full".into(),
            server: "desk".into(),
        };
        let answer = serde_json::to_vec(&Response::result::<Enroll>(request.id, &result)).unwrap();
        send.write_all(&answer).await.unwrap();
        let _ = send.finish();
        let _ = send.stopped().await;
    };
    let device = signer(KeyAlgorithm::Ed25519);
    let (failed, ()) = tokio::join!(pair(device, &invitation, "phone"), served);
    assert!(matches!(failed, Err(PairError::Impostor)), "{failed:?}");
}
