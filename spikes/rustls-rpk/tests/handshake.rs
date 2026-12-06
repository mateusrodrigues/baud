//! Questions 1, 3 and 4 of issue #8: mutual TLS 1.3 with raw public keys,
//! both providers, Ed25519 and P-256, over QUIC and over WebSocket/TLS with
//! the same rustls configs, plus what must be rejected.

mod common;

use baud_spike_rustls_rpk::*;
use common::*;

const KEY_PAIRS: [(KeyAlg, KeyAlg); 4] = [
    (KeyAlg::Ed25519, KeyAlg::Ed25519),
    (KeyAlg::P256, KeyAlg::P256),
    (KeyAlg::Ed25519, KeyAlg::P256),
    (KeyAlg::P256, KeyAlg::Ed25519),
];

/// Every provider x mode x transport x key-type combination works, both
/// sides learn the other's key, ALPN is `baud/1`, and the TLS exporter
/// (used for the pairing confirmation number) agrees on both ends.
#[tokio::test]
async fn mutual_auth_matrix() {
    for provider in Provider::ALL {
        for mode in [Mode::RawPublicKey, Mode::SelfSignedCert] {
            for transport in Transport::ALL {
                for (s, c) in KEY_PAIRS {
                    let what =
                        format!("{provider:?} {mode:?} {transport:?} server={s:?} client={c:?}");
                    let pair = Pair::new(s, c);
                    let side = Side::new(provider, mode);
                    let out = transport
                        .run(mode, pair.server_config(&side), pair.client_config(&side))
                        .await;
                    let (cli, srv) = match (&out.client, &out.server) {
                        (Ok(c), Ok(s)) => (c, s),
                        _ => panic!("{what}: {out:#?}"),
                    };
                    assert_eq!(cli.peer_spki, pair.server_key.spki(), "{what}");
                    assert_eq!(srv.peer_spki, pair.client_key.spki(), "{what}");
                    assert_eq!(cli.alpn.as_deref(), Some(ALPN), "{what}");
                    assert_eq!(srv.alpn.as_deref(), Some(ALPN), "{what}");
                    assert_eq!(cli.exporter, srv.exporter, "{what}");
                    assert_ne!(cli.exporter, [0; 32], "{what}");
                }
            }
        }
    }
}

/// The two providers interoperate (client on one, server on the other).
#[tokio::test]
async fn providers_interoperate() {
    for transport in Transport::ALL {
        for (sp, cp) in [
            (Provider::Ring, Provider::AwsLcRs),
            (Provider::AwsLcRs, Provider::Ring),
        ] {
            for (s, c) in KEY_PAIRS {
                let pair = Pair::new(s, c);
                let out = transport
                    .run(
                        Mode::RawPublicKey,
                        pair.server_config(&Side::new(sp, Mode::RawPublicKey)),
                        pair.client_config(&Side::new(cp, Mode::RawPublicKey)),
                    )
                    .await;
                out.assert_ok();
            }
        }
    }
}

fn each_case(mut f: impl FnMut(Provider, Transport)) {
    for provider in Provider::ALL {
        for transport in Transport::ALL {
            f(provider, transport);
        }
    }
}

async fn each_case_async<F, Fut>(f: F)
where
    F: Fn(Provider, Transport) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut cases = vec![];
    each_case(|p, t| cases.push((p, t)));
    for (p, t) in cases {
        f(p, t).await;
    }
}

/// A client key the server never pinned is refused by the server.
#[tokio::test]
async fn unpinned_client_rejected() {
    each_case_async(|provider, transport| async move {
        let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
        pair.server_pins.unpin(pair.client_key.spki());
        let side = Side::new(provider, Mode::RawPublicKey);
        transport
            .run(
                Mode::RawPublicKey,
                pair.server_config(&side),
                pair.client_config(&side),
            )
            .await
            .assert_rejected("NotPinned");
    })
    .await;
}

/// A server key the client never pinned is refused by the client.
#[tokio::test]
async fn unpinned_server_rejected() {
    each_case_async(|provider, transport| async move {
        let pair = Pair::new(KeyAlg::P256, KeyAlg::Ed25519);
        // An impostor server with a fresh key of the same type.
        let impostor = DeviceKey::generate(KeyAlg::P256);
        let side = Side::new(provider, Mode::RawPublicKey);
        let scfg = server_config(&side, &impostor, pair.server_pins.clone()).unwrap();
        transport
            .run(Mode::RawPublicKey, scfg, pair.client_config(&side))
            .await
            .assert_rejected("NotPinned");
    })
    .await;
}

/// A P-384 client key is refused. It can't be pinned through `PinStore::pin`,
/// and even if it reaches the pin store the handshake fails: the server only
/// advertises Ed25519 and ECDSA-P256-SHA256, so the client can't sign.
#[tokio::test]
async fn wrong_client_key_type_rejected() {
    each_case_async(|provider, transport| async move {
        let mut pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
        pair.client_key = DeviceKey::generate(KeyAlg::P384);
        assert!(pair.server_pins.pin(pair.client_key.spki()).is_err());
        pair.server_pins.pin_unchecked(pair.client_key.spki());
        let side = Side::new(provider, Mode::RawPublicKey);
        let out = transport
            .run(
                Mode::RawPublicKey,
                pair.server_config(&side),
                pair.client_config(&side),
            )
            .await;
        assert!(
            out.client.is_err() && out.server.is_err(),
            "{provider:?} {transport:?}: {out:#?}"
        );
        eprintln!(
            "P-384 client, {provider:?} {transport:?}: server saw {:?}",
            out.server.unwrap_err()
        );
    })
    .await;
}

/// A P-384 server key is refused by the client's type check even if it was
/// (wrongly) pinned.
#[tokio::test]
async fn wrong_server_key_type_rejected() {
    each_case_async(|provider, transport| async move {
        let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
        let p384 = DeviceKey::generate(KeyAlg::P384);
        pair.client_pins.pin_unchecked(p384.spki());
        let side = Side::new(provider, Mode::RawPublicKey);
        let scfg = server_config(&side, &p384, pair.server_pins.clone()).unwrap();
        let out = transport
            .run(Mode::RawPublicKey, scfg, pair.client_config(&side))
            .await;
        assert!(
            out.client.is_err() && out.server.is_err(),
            "{provider:?} {transport:?}: {out:#?}"
        );
        eprintln!(
            "P-384 server, {provider:?} {transport:?}: client saw {:?}",
            out.client.unwrap_err()
        );
    })
    .await;
}

/// No fallback, direction 1: an RPK client meets a server that presents a
/// certificate (wrapping the pinned key). The client offered only
/// RawPublicKey, so the server can't pick X.509 and the handshake fails.
#[tokio::test]
async fn no_fallback_rpk_client_vs_cert_server() {
    each_case_async(|provider, transport| async move {
        let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
        let out = transport
            .run(
                Mode::RawPublicKey,
                pair.server_config(&Side::new(provider, Mode::SelfSignedCert)),
                pair.client_config(&Side::new(provider, Mode::RawPublicKey)),
            )
            .await;
        out.assert_rejected("IncorrectCertificateTypeExtension");
    })
    .await;
}

/// No fallback, direction 2: a client that presents a certificate (wrapping
/// its pinned key) meets an RPK server.
#[tokio::test]
async fn no_fallback_cert_client_vs_rpk_server() {
    each_case_async(|provider, transport| async move {
        let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
        let out = transport
            .run(
                Mode::RawPublicKey,
                pair.server_config(&Side::new(provider, Mode::RawPublicKey)),
                pair.client_config(&Side::new(provider, Mode::SelfSignedCert)),
            )
            .await;
        out.assert_rejected("IncorrectCertificateTypeExtension");
    })
    .await;
}

/// A client without any key is refused: client auth is mandatory. In RPK
/// mode it fails at ClientHello (no `client_certificate_type` offered); in
/// certificate mode it fails when the empty Certificate message arrives.
#[tokio::test]
async fn anonymous_client_rejected() {
    each_case_async(|provider, transport| async move {
        for (mode, needle) in [
            (Mode::RawPublicKey, "IncorrectCertificateTypeExtension"),
            (Mode::SelfSignedCert, "peer sent no certificates"),
        ] {
            let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
            let side = Side::new(provider, mode);
            let p = provider.get();
            let verifier = PinnedServerVerifier::new(pair.client_pins.clone(), mode, &p);
            let mut ccfg = rustls::ClientConfig::builder_with_provider(p)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(std::sync::Arc::new(verifier))
                .with_no_client_auth();
            ccfg.alpn_protocols = side.alpn.clone();
            ccfg.enable_sni = false;
            transport
                .run(mode, pair.server_config(&side), ccfg)
                .await
                .assert_rejected(needle);
        }
    })
    .await;
}

/// ALPN mismatch is refused by the server.
#[tokio::test]
async fn wrong_alpn_rejected() {
    each_case_async(|provider, transport| async move {
        let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
        let side = Side::new(provider, Mode::RawPublicKey);
        let mut cside = side.clone();
        cside.alpn = vec![b"h3".to_vec()];
        transport
            .run(
                Mode::RawPublicKey,
                pair.server_config(&side),
                pair.client_config(&cside),
            )
            .await
            .assert_rejected("peer doesn't support any known protocol");
    })
    .await;
}

/// A client that sends no ALPN at all: over QUIC rustls refuses (RFC 9001
/// makes ALPN mandatory); over TCP the server must check it itself.
#[tokio::test]
async fn missing_alpn() {
    for provider in Provider::ALL {
        let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
        let side = Side::new(provider, Mode::RawPublicKey);
        let mut cside = side.clone();
        cside.alpn = vec![];

        let out = quic_run(
            Mode::RawPublicKey,
            pair.server_config(&side),
            pair.client_config(&cside),
        )
        .await;
        assert!(out.client.is_err() && out.server.is_err(), "QUIC: {out:#?}");
        eprintln!("QUIC no ALPN: server saw {:?}", out.server.unwrap_err());

        let out = ws_run(
            Mode::RawPublicKey,
            pair.server_config(&side),
            pair.client_config(&cside),
        )
        .await;
        let (_, srv) = out.assert_ok();
        assert_eq!(srv.alpn, None, "TLS/TCP accepts a client with no ALPN");
    }
}
