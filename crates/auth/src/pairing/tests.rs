use proptest::prelude::*;

use super::*;

const PORT: u16 = 19200;

fn binding() -> Binding {
    Binding {
        channel: [1; 32],
        host: Fingerprint::from_bytes([2; 32]),
        device: Fingerprint::from_bytes([3; 32]),
    }
}

fn link(addresses: &[&str]) -> Link {
    Link {
        addresses: addresses
            .iter()
            .map(|a| Address::parse(a, PORT).unwrap())
            .collect(),
        host: Fingerprint::from_bytes([0xfb; 32]),
        code: Code::from_bytes([0xff; 16]),
    }
}

/// The word list is BIP 39's, unchanged, and has what the parser relies on:
/// it is sorted, and four letters tell its words apart.
#[test]
fn word_list_is_bip39() {
    let digest: String = Sha256::digest(WORD_LIST)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        digest,
        "2f5eed53a4727b4bf8880d8f3f199efc90e58503646d9ff8eff3a2ed3b24dbda"
    );
    let list = word_list();
    assert_eq!(list.len(), 2048);
    assert!(list.is_sorted());
    let mut starts: Vec<&str> = list.iter().map(|w| w.get(..4).unwrap_or(w)).collect();
    starts.dedup();
    assert_eq!(starts.len(), 2048);
}

/// BIP 39's own vectors for 128 bits.
#[test]
fn words_known_answers() {
    for (byte, words) in [
        (
            0x00,
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon \
             abandon about",
        ),
        (
            0x7f,
            "legal winner thank year wave sausage worth useful legal winner thank yellow",
        ),
        (
            0x80,
            "letter advice cage absurd amount doctor acoustic avoid letter advice cage above",
        ),
        (0xff, "zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo wrong"),
    ] {
        let code = Code::from_bytes([byte; 16]);
        assert_eq!(code.to_words().as_str(), words);
        assert_eq!(Code::from_words(words).unwrap().0, [byte; 16]);
    }
}

#[test]
fn words_as_people_type_them() {
    let read = |s: &str| Code::from_words(s).map(|c| c.0);
    for ok in [
        "Legal winner THANK year wave sausage worth useful legal winner thank yellow",
        "  lega winn than year wave saus wort usef lega winn than yell\n",
        "legal-winner-thank-year-wave-sausage, worth, useful, legal\twinner thank yello",
    ] {
        assert_eq!(read(ok), Ok([0x7f; 16]), "{ok}");
    }
    assert_eq!(read(""), Err(WordsError::Count));
    assert_eq!(read(&"zoo ".repeat(11)), Err(WordsError::Count));
    assert_eq!(read(&"zoo ".repeat(13)), Err(WordsError::Count));
    assert_eq!(read(&"zoo ".repeat(12)), Err(WordsError::Check));
    assert_eq!(
        read("zoo zoo zoox zoo zoo zoo zoo zoo zoo zoo zoo wrong"),
        Err(WordsError::Unknown { position: 3 })
    );
    // Three letters aren't enough, unless they are the whole word.
    assert_eq!(
        read("legal winner tha year wave sausage worth useful legal winner thank yellow"),
        Err(WordsError::Unknown { position: 3 })
    );
    // Two words swapped.
    assert_eq!(
        read("winner legal thank year wave sausage worth useful legal winner thank yellow"),
        Err(WordsError::Check)
    );
}

/// Pinned, so a change that would break pairing between versions shows up.
/// Made with Python's hmac module.
#[test]
fn proof_known_answers() {
    let code = Code::from_bytes([0x42; 16]);
    assert_eq!(
        code.proof(Side::Device, &binding()).to_base64(),
        "SAixGTafOQG73E8j5Ukt8iKKS5icrKee3uFprzmukzY="
    );
    assert_eq!(
        code.proof(Side::Server, &binding()).to_base64(),
        "D5qe1rWi0BgD5yZBe164lNaWT7Gnzp+vhS6vwWd6N5c="
    );
}

#[test]
fn a_proof_is_for_one_code_side_and_connection() {
    let code = Code::generate().unwrap();
    let b = binding();
    let proof = code.proof(Side::Device, &b);
    assert!(code.verify(Side::Device, &b, &proof));
    assert_eq!(Proof::from_base64(&proof.to_base64()), Some(proof.clone()));

    assert!(!code.verify(Side::Server, &b, &proof));
    assert!(!Code::generate().unwrap().verify(Side::Device, &b, &proof));
    let other = Fingerprint::from_bytes([9; 32]);
    for changed in [
        Binding {
            channel: [9; 32],
            ..b.clone()
        },
        Binding {
            host: other,
            ..b.clone()
        },
        Binding {
            device: other,
            ..b.clone()
        },
        Binding {
            host: b.device,
            device: b.host,
            ..b.clone()
        },
    ] {
        assert!(!code.verify(Side::Device, &changed, &proof));
    }
    let mut flipped = proof;
    flipped.0[31] ^= 1;
    assert!(!code.verify(Side::Device, &b, &flipped));
    assert_eq!(Proof::from_base64("AAAA"), None);
}

#[test]
fn confirmation_is_six_digits() {
    let show = |n: u64| Confirmation::from_exported(n.to_be_bytes()).to_string();
    assert_eq!(show(0), "000 000");
    assert_eq!(show(42_917), "042 917");
    assert_eq!(show(7_123_456), "123 456");
}

#[test]
fn addresses() {
    let show = |s: &str| Address::parse(s, PORT).map(|a| a.to_string());
    for (text, want) in [
        ("192.168.1.5", "192.168.1.5:19200"),
        ("192.168.1.5:7", "192.168.1.5:7"),
        ("fd00::1", "[fd00::1]:19200"),
        ("[fd00::1]", "[fd00::1]:19200"),
        ("[fd00::1]:7", "[fd00::1]:7"),
        ("Desk", "desk:19200"),
        ("desk.example.com:7", "desk.example.com:7"),
        ("my_box.local", "my_box.local:19200"),
    ] {
        assert_eq!(show(text).as_deref(), Ok(want), "{text}");
        assert_eq!(show(want).as_deref(), Ok(want), "{want}");
    }
    for bad in [
        "",
        ":19200",
        "desk:",
        "desk:0",
        "desk:+7",
        "desk:65536",
        "desk:7:8",
        "a b",
        "-desk",
        "desk/x",
        "user@desk",
        "192.168.1",
        "192.168.1.256",
        "0.0.0.0",
        "[::]:7",
        "224.0.0.1",
        "[fe80::1%3]:7",
        "fe80::1%eth0",
        "[192.168.1.5]:7",
        "d\u{e9}sk",
        "a..b",
    ] {
        assert_eq!(show(bad), Err(AddressError), "{bad:?}");
    }
    assert!(Address::parse("127.0.0.1", PORT).unwrap().is_loopback());
    assert!(Address::parse("localhost", PORT).unwrap().is_loopback());
    assert!(!Address::parse("desk", PORT).unwrap().is_loopback());
    assert_eq!(
        Address::parse("[fd00::1]:7", PORT).unwrap().host(),
        "fd00::1"
    );
}

#[test]
fn link_known_answer() {
    let link = link(&["192.168.1.5", "[fd00::1]:7", "desk.example"]);
    let text = "baud://pair?v=1&a=192.168.1.5:19200&a=%5Bfd00::1%5D:7&a=desk.example:19200\
                &k=-_v7-_v7-_v7-_v7-_v7-_v7-_v7-_v7-_v7-_v7-_s&c=_____________________w";
    assert_eq!(link.to_text().as_str(), text);
    let back: Link = text.parse().unwrap();
    assert_eq!(back.addresses, link.addresses);
    assert_eq!(back.host, link.host);
    assert_eq!(back.code.0, link.code.0);

    // What scanners and shells do to a link.
    let shouted = text.replace("baud://pair", " BAUD://Pair") + "\n";
    assert!(shouted.parse::<Link>().is_ok());
    // A parameter from a later version that kept `v`.
    assert!(format!("{text}&w=x").parse::<Link>().is_ok());
    assert!(!format!("{link:?}").contains("255"), "the code is secret");
}

#[test]
fn bad_links() {
    let good = link(&["desk"]).to_text();
    let err = |text: &str| text.parse::<Link>().unwrap_err();
    for other in [
        "",
        "baud://",
        "https://pair?v=1",
        "desk:19200",
        "baud://pai\u{e9}?",
    ] {
        assert_eq!(err(other), LinkError::NotALink, "{other:?}");
    }
    assert_eq!(err(&good.replace("v=1", "v=2")), LinkError::Version);
    // Even if nothing else in it makes sense here.
    assert_eq!(err("baud://pair?v=2&z=1"), LinkError::Version);
    for bad in [
        good.replace("v=1&", ""),
        good.replace("&a=desk:19200", ""),
        good.replace("a=desk:19200", "a=desk"),
        good.replace("a=desk:19200", "a=desk%"),
        good.replace("a=desk:19200", "a=desk%C3%A9:1"),
        good.replace("&k=", "&x="),
        good.replace("&c=_", "&c="),
        good.replace("&c=", "&c=="),
        format!("{}&v=1", good.as_str()),
        format!("{}&", good.as_str()),
        format!("{}{}", good.as_str(), "&a=desk:1".repeat(MAX_ADDRESSES)),
        format!("{}&x={}", good.as_str(), "y".repeat(MAX_LINK_LEN)),
    ] {
        assert!(matches!(err(&bad), LinkError::Malformed(_)), "{bad}");
    }
}

proptest! {
    #[test]
    fn words_round_trip(bytes: [u8; 16]) {
        let code = Code::from_bytes(bytes);
        prop_assert_eq!(Code::from_words(&code.to_words()).unwrap().0, bytes);
    }

    #[test]
    fn link_round_trips(
        code: [u8; 16],
        host: [u8; 32],
        ips in prop::collection::vec((any::<std::net::IpAddr>(), 1u16..), 1..=MAX_ADDRESSES),
    ) {
        let addresses: Vec<Address> = ips
            .into_iter()
            .filter_map(|(ip, port)| SocketAddr::new(ip, port).try_into().ok())
            .collect();
        prop_assume!(!addresses.is_empty());
        let link = Link { addresses, host: Fingerprint::from_bytes(host), code: Code(code) };
        let back: Link = link.to_text().parse().unwrap();
        prop_assert_eq!(&back.addresses, &link.addresses);
        prop_assert_eq!(back.host, link.host);
        prop_assert_eq!(back.code.0, code);
    }

    /// Hostile text never panics, whatever it is.
    #[test]
    fn parsers_never_panic(text in "\\PC*", tail in "[a-z0-9=&%:._\\[\\]-]*") {
        let _ = text.parse::<Link>();
        let _ = format!("baud://pair?{text}").parse::<Link>();
        let _ = format!("baud://pair?v=1&{tail}").parse::<Link>();
        let _ = Code::from_words(&text);
        let _ = Link::looks_like(&text);
        if let Ok(a) = Address::parse(&text, PORT) {
            prop_assert_eq!(Address::parse(&a.to_string(), 1), Ok(a));
        }
        if let Ok(a) = Address::parse(&tail, PORT) {
            prop_assert_eq!(Address::parse(&a.to_string(), 1), Ok(a));
        }
    }
}
