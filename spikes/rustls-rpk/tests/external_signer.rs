//! Hardware keystores (Secure Enclave, StrongBox) hold P-256 keys that never
//! leave the device: the app gets the public key and a "sign this" call.
//! rustls only needs a `SigningKey` that returns an ASN.1 DER ECDSA
//! signature, which is what those keystores produce. Here a ring key behind a
//! closure stands in for the keystore; nothing else sees the private key.

mod common;

use std::sync::{Arc, Mutex};

use baud_spike_rustls_rpk::*;
use common::*;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{SignatureAlgorithm, SignatureScheme};

type SignFn = Arc<dyn Fn(&[u8]) -> Vec<u8> + Send + Sync>;

/// A P-256 key we can only ask to sign.
struct KeystoreKey {
    spki: Vec<u8>,
    sign: SignFn,
}

impl std::fmt::Debug for KeystoreKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeystoreKey")
    }
}

impl SigningKey for KeystoreKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&SignatureScheme::ECDSA_NISTP256_SHA256)
            .then(|| Box::new(KeystoreSigner(self.sign.clone())) as Box<dyn Signer>)
    }

    fn public_key(&self) -> Option<rustls::pki_types::SubjectPublicKeyInfoDer<'_>> {
        Some(self.spki.as_slice().into())
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}

struct KeystoreSigner(SignFn);

impl std::fmt::Debug for KeystoreSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeystoreSigner")
    }
}

impl Signer for KeystoreSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        Ok((self.0)(message))
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ECDSA_NISTP256_SHA256
    }
}

/// Build the "keystore": generate a key inside the closure and hand out only
/// the public key and a signing function that counts its calls.
fn keystore() -> (Vec<u8>, SignFn, Arc<Mutex<usize>>) {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    // SPKI = fixed P-256 header + the 65-byte uncompressed point.
    let mut spki = vec![
        0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
    ];
    spki.extend_from_slice(kp.public_key().as_ref());
    let calls = Arc::new(Mutex::new(0));
    let c = calls.clone();
    let sign: SignFn = Arc::new(move |msg| {
        *c.lock().unwrap() += 1;
        kp.sign(&SystemRandom::new(), msg)
            .unwrap()
            .as_ref()
            .to_vec()
    });
    (spki, sign, calls)
}

#[tokio::test]
async fn keystore_p256_device_key() {
    for provider in Provider::ALL {
        for transport in Transport::ALL {
            let (spki, sign, calls) = keystore();
            let pair = Pair::new(KeyAlg::Ed25519, KeyAlg::Ed25519);
            assert_eq!(pair.server_pins.pin(&spki).unwrap(), KeyAlg::P256);

            let side = Side::new(provider, Mode::RawPublicKey);
            let key = Arc::new(KeystoreKey {
                spki: spki.clone(),
                sign,
            });
            let ck = Arc::new(CertifiedKey::new(vec![spki.clone().into()], key));
            let ccfg = client_config_rpk(&side, ck, pair.client_pins.clone()).unwrap();

            let out = transport
                .run(Mode::RawPublicKey, pair.server_config(&side), ccfg)
                .await;
            let (_, srv) = out.assert_ok();
            assert_eq!(srv.peer_spki, spki, "{provider:?} {transport:?}");
            assert_eq!(
                *calls.lock().unwrap(),
                1,
                "one keystore signature per full handshake"
            );
        }
    }
}
