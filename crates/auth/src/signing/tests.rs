use super::*;
use crate::key::KeyError;

fn hex<const N: usize>(s: &str) -> [u8; N] {
    let v: Vec<u8> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect();
    v.try_into().unwrap()
}

fn hex_vec(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

// RFC 8032 section 7.1, tests 1 to 3 and SHA(abc): secret, public, message,
// signature.
const RFC8032: &[(&str, &str, &str, &str)] = &[
    (
        "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        "",
        "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
    ),
    (
        "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        "72",
        "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
    ),
    (
        "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
        "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
        "af82",
        "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
    ),
    (
        "833fe62409237b9d62ec77587520911e9a759cec1d19755b7da901b96dca3d42",
        "ec172b93ad5e563bf4932c70e1245034c35467ef2efd4d64ebf819683467e2bf",
        "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
        "dc2a4459e7369633a52b1bf277839a00201009a3efbf3ecb69bea2186c26b58909351fc9ac90b3ecfdfbc7c66431e0303dca179c138ac17ad9bef1177331a704",
    ),
];

#[test]
fn ed25519_rfc8032_vectors() {
    for (sk, pk, msg, sig) in RFC8032 {
        let key = SigningKey::from_secret_bytes(KeyAlgorithm::Ed25519, &hex(sk)).unwrap();
        assert_eq!(key.public_key(), &PublicKey::Ed25519(hex(pk)));
        let msg = hex_vec(msg);
        let s = key.sign(&msg);
        assert_eq!(s, Signature::Ed25519(hex(sig)));
        key.public_key().verify(&msg, &s).unwrap();
    }
}

// RFC 6979 appendix A.2.5: P-256 with SHA-256.
const P256_X: &str = "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721";
const P256_Q: &str = "0460fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb67903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299";
const RFC6979: &[(&str, &str)] = &[
    (
        "sample",
        "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8",
    ),
    (
        "test",
        "f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d38367019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083",
    ),
];

#[test]
fn p256_rfc6979_vectors() {
    let key = SigningKey::from_secret_bytes(KeyAlgorithm::P256, &hex(P256_X)).unwrap();
    assert_eq!(key.public_key(), &PublicKey::P256(hex(P256_Q)));
    for (msg, sig) in RFC6979 {
        let s = key.sign(msg.as_bytes());
        assert_eq!(s, Signature::P256(hex(sig)), "{msg}");
        key.public_key().verify(msg.as_bytes(), &s).unwrap();
    }
}

#[test]
fn p256_verifies_openssl_signature() {
    // Made with OpenSSL 3.0.13 (`openssl dgst -sha256 -sign`, a random
    // nonce) under the RFC 6979 key, DER converted to r || s.
    let sig = Signature::P256(hex(concat!(
        "b19a3daab56b5a6dba51d72cc8391b0d087720a2deb7f46f591dbf14c1537483",
        "02e3e23a24893a8ab6d076e3a7f4de099c4a986d62dfa4f39f843242a93a7b75"
    )));
    let pk = PublicKey::P256(hex(P256_Q));
    pk.verify(b"baud device key cross-check", &sig).unwrap();
    assert_eq!(
        pk.verify(b"baud device key cross-check!", &sig),
        Err(SignatureError)
    );
}

#[test]
fn tampering_fails() {
    for alg in [KeyAlgorithm::Ed25519, KeyAlgorithm::P256] {
        let key = SigningKey::generate(alg).unwrap();
        let other = SigningKey::generate(alg).unwrap();
        let msg = b"rotate host key";
        let sig = key.sign(msg);
        key.public_key().verify(msg, &sig).unwrap();
        assert_eq!(
            key.public_key().verify(b"rotate host keY", &sig),
            Err(SignatureError)
        );
        assert_eq!(other.public_key().verify(msg, &sig), Err(SignatureError));
        for i in [0, 31, 32, 63] {
            let mut b = *sig.as_bytes();
            b[i] ^= 1;
            let bad = match alg {
                KeyAlgorithm::Ed25519 => Signature::Ed25519(b),
                KeyAlgorithm::P256 => Signature::P256(b),
            };
            assert_eq!(key.public_key().verify(msg, &bad), Err(SignatureError));
        }
    }
}

#[test]
fn cross_algorithm_signature_fails() {
    let ed = SigningKey::generate(KeyAlgorithm::Ed25519).unwrap();
    let p = SigningKey::generate(KeyAlgorithm::P256).unwrap();
    let s = ed.sign(b"m");
    let relabelled = Signature::P256(*s.as_bytes());
    assert_eq!(p.public_key().verify(b"m", &s), Err(SignatureError));
    assert_eq!(
        ed.public_key().verify(b"m", &relabelled),
        Err(SignatureError)
    );
}

#[test]
fn p256_out_of_range_signature_fails() {
    let key = SigningKey::from_secret_bytes(KeyAlgorithm::P256, &hex(P256_X)).unwrap();
    let good = *key.sign(b"sample").as_bytes();
    // The group order n.
    let n: [u8; 32] = hex("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
    for (r, s) in [
        ([0u8; 32], good[32..].try_into().unwrap()),
        (good[..32].try_into().unwrap(), [0u8; 32]),
        (n, good[32..].try_into().unwrap()),
        (good[..32].try_into().unwrap(), n),
    ] {
        let sig = Signature::P256([r, s].concat().try_into().unwrap());
        assert_eq!(
            key.public_key().verify(b"sample", &sig),
            Err(SignatureError)
        );
    }
}

#[test]
fn ed25519_strict_verification() {
    let (sk, _, msg, _) = RFC8032[1];
    let key = SigningKey::from_secret_bytes(KeyAlgorithm::Ed25519, &hex(sk)).unwrap();
    let msg = hex_vec(msg);
    let mut b = *key.sign(&msg).as_bytes();
    // S + L, a non-canonical scalar that lax verifiers accept.
    let l: [u8; 32] = hex("edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010");
    let mut carry = 0u16;
    for i in 0..32 {
        let v = u16::from(b[32 + i]) + u16::from(l[i]) + carry;
        b[32 + i] = v as u8;
        carry = v >> 8;
    }
    assert_eq!(carry, 0);
    assert_eq!(
        key.public_key().verify(&msg, &Signature::Ed25519(b)),
        Err(SignatureError)
    );

    // A small-order public key (the identity) with the trivial signature
    // that a non-strict verifier accepts for every message.
    let mut identity = [0u8; 32];
    identity[0] = 1;
    let mut trivial = [0u8; 64];
    trivial[0] = 1;
    assert_eq!(
        PublicKey::Ed25519(identity).verify(b"anything", &Signature::Ed25519(trivial)),
        Err(SignatureError)
    );
}

#[test]
fn p256_secret_out_of_range_refused() {
    let n: [u8; 32] = hex("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
    for bad in [[0u8; 32], n, [0xff; 32]] {
        assert_eq!(
            SigningKey::from_secret_bytes(KeyAlgorithm::P256, &bad).unwrap_err(),
            SigningKeyError::InvalidSecret
        );
    }
}

#[test]
fn generated_keys_round_trip_through_every_encoding() {
    for alg in [KeyAlgorithm::Ed25519, KeyAlgorithm::P256] {
        let a = SigningKey::generate(alg).unwrap();
        let b = SigningKey::generate(alg).unwrap();
        assert_ne!(a.public_key(), b.public_key());
        assert_eq!(a.algorithm(), alg);
        let pk = a.public_key();
        let text = pk.to_openssh();
        let (t, b64) = text.split_once(' ').unwrap();
        assert_eq!(&PublicKey::from_openssh(t, b64).unwrap(), pk);
        assert_eq!(&PublicKey::from_spki_der(&pk.to_spki_der()).unwrap(), pk);
        assert_eq!(a.sign(b"x").algorithm(), alg);
    }
}

#[test]
fn debug_never_shows_the_secret() {
    for (alg, sk) in [
        (KeyAlgorithm::Ed25519, RFC8032[0].0),
        (KeyAlgorithm::P256, P256_X),
    ] {
        let key = SigningKey::from_secret_bytes(alg, &hex(sk)).unwrap();
        let dbg = format!("{key:?} {key:#?}");
        assert!(dbg.starts_with("SigningKey("), "{dbg}");
        assert!(dbg.contains(&key.public_key().fingerprint().to_string()));
        let secret: [u8; 32] = hex(sk);
        let lower = dbg.to_lowercase();
        // Neither hex nor a byte-list rendering of the secret.
        assert!(!lower.contains(&sk[..16]), "{dbg}");
        assert!(!dbg.contains(&format!("{}, {}, {}", secret[0], secret[1], secret[2])));
        assert!(!dbg.contains(&crate::base64::encode(&secret)[..12]));
    }
}

#[test]
fn spki_refuses_off_curve_and_other_keys() {
    let pk = PublicKey::P256(hex(P256_Q));
    let mut spki = pk.to_spki_der();
    assert_eq!(PublicKey::from_spki_der(&spki).unwrap(), pk);
    *spki.last_mut().unwrap() ^= 1;
    assert_eq!(PublicKey::from_spki_der(&spki), Err(KeyError::InvalidPoint));
    spki.pop();
    assert_eq!(PublicKey::from_spki_der(&spki), Err(KeyError::InvalidSpki));
    let ed = PublicKey::Ed25519([9; 32]).to_spki_der();
    assert_eq!(
        PublicKey::from_spki_der(&ed[..43]),
        Err(KeyError::InvalidSpki)
    );
    assert_eq!(
        PublicKey::from_spki_der(&[ed.clone(), vec![0]].concat()),
        Err(KeyError::InvalidSpki)
    );
    assert_eq!(PublicKey::from_spki_der(b""), Err(KeyError::InvalidSpki));
}
