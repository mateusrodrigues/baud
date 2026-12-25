//! Random input never panics the OSC 7577 parser or the resume table, a
//! sequence whose MAC doesn't verify is never accepted, and the table's
//! bounds hold whatever programs send. Runs on stable (proptest), so CI
//! runs it on every target; `cargo fuzz` targets are #74's.

use std::path::PathBuf;

use baud_osc::Terminator;
use baud_osc::resume::{
    Action, Applied, MAX_ARGV, MAX_RECORDS, Owner, OwnerCheck, OwnerInfo, PathStyle, ResumeTable,
    Token, parse_body, parse_osc, parse_osc_as,
};
use proptest::prelude::*;

const NOW: u64 = 1_795_543_200;

fn token() -> Token {
    Token::new("dummy-token-replace-me").unwrap()
}

/// Bodies biased toward what the parser cares about.
fn body() -> impl Strategy<Value = Vec<u8>> {
    let piece = prop_oneof![
        Just(b"pid=".to_vec()),
        Just(b"time=".to_vec()),
        Just(b"argv=".to_vec()),
        Just(b"cwd=".to_vec()),
        Just(b"clear=".to_vec()),
        Just(b"need=".to_vec()),
        Just(b"mac=".to_vec()),
        Just(NOW.to_string().into_bytes()),
        Just(b"74877".to_vec()),
        Just(b"1".to_vec()),
        Just(b"bnZpbQ==".to_vec()),
        Just(b"L3RtcA==".to_vec()),
        // C:\code, \\server\share\code, foo\bar, C:code
        Just(b"QzpcY29kZQ==".to_vec()),
        Just(b"XFxzZXJ2ZXJcc2hhcmVcY29kZQ==".to_vec()),
        Just(b"Zm9vXGJhcg==".to_vec()),
        Just(b"Qzpjb2Rl".to_vec()),
        Just(b":".to_vec()),
        Just(b",".to_vec()),
        Just(b"=".to_vec()),
        Just(b" ".to_vec()),
        "[A-Za-z0-9+/]{0,8}={0,3}".prop_map(String::into_bytes),
        "[0-9]{1,22}".prop_map(String::into_bytes),
        prop::collection::vec(any::<u8>(), 0..6),
    ];
    prop::collection::vec(piece, 0..24).prop_map(|t| t.concat())
}

fn terminator() -> impl Strategy<Value = Terminator> {
    prop_oneof![Just(Terminator::Bel), Just(Terminator::St)]
}

fn path_style() -> impl Strategy<Value = PathStyle> {
    prop_oneof![Just(PathStyle::Unix), Just(PathStyle::Windows)]
}

fn valid_owner(pid: i32) -> OwnerCheck {
    OwnerCheck::Valid(OwnerInfo {
        owner: Owner { pid, start_time: 1 },
        uid: 1000,
        ancestors: Vec::new(),
        cwd: Some(PathBuf::from("/home/user")),
        first_on_pty: false,
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2048, ..ProptestConfig::default() })]

    #[test]
    fn any_bytes_parse_without_panicking(
        data in prop::collection::vec(any::<u8>(), 0..9000),
        t in terminator(),
        now in any::<u64>(),
    ) {
        let _ = parse_osc(&data, t, &token(), now);
        let _ = parse_body(&data, &token(), now);
    }

    /// Correctly signed bodies reach the strict parse; whatever it accepts
    /// is within bounds.
    #[test]
    fn signed_bodies_are_bounded(b in body(), t in terminator(), paths in path_style()) {
        let mut data = b"7577;".to_vec();
        data.extend_from_slice(&b);
        data.extend_from_slice(b":mac=");
        data.extend_from_slice(token().mac_hex(&b).as_bytes());
        if let Ok(auth) = parse_osc_as(&data, t, &token(), NOW, paths) {
            prop_assert!(auth.time.abs_diff(NOW) <= 60);
            if let Ok(r) = &auth.report {
                prop_assert_eq!(auth.pid, Some(r.pid));
                prop_assert!(r.pid > 0);
                if let Action::Set { argv, cwd } = &r.action {
                    prop_assert!(!argv.is_empty() && argv.len() <= MAX_ARGV);
                    prop_assert!(!argv[0].is_empty() && !argv[0].starts_with('-'));
                    prop_assert!(paths.is_program(&argv[0]));
                    for s in argv.iter().chain(cwd) {
                        prop_assert!(!s.chars().any(char::is_control));
                    }
                    prop_assert!(cwd.as_ref().is_none_or(|c| paths.is_absolute(c)));
                }
            }
        }
    }

    /// Without the right MAC nothing is ever accepted, whatever the body.
    #[test]
    fn a_bad_mac_is_never_accepted(b in body(), flip in any::<prop::sample::Index>(), bit in 0u8..8) {
        let mut signed = b.clone();
        signed.extend_from_slice(b":mac=");
        signed.extend_from_slice(token().mac_hex(&b).as_bytes());
        let i = flip.index(signed.len());
        signed[i] ^= 1 << bit;
        // Flipping a bit either breaks the MAC, or the framing.
        prop_assert!(parse_body(&signed, &token(), NOW).is_err());
        let other = Token::new("another-token-entirely").unwrap();
        let mut forged = b.clone();
        forged.extend_from_slice(b":mac=");
        forged.extend_from_slice(other.mac_hex(&b).as_bytes());
        prop_assert!(parse_body(&forged, &token(), NOW).is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    #[test]
    fn the_table_stays_bounded(ops in prop::collection::vec((0i32..200, 0u8..4, 0u64..30), 0..600)) {
        let mut table = ResumeTable::new();
        for (pid, op, dt) in ops {
            let pid = pid + 1;
            let applied = match op {
                0 => {
                    let b = format!("pid={pid}:time={}:argv=bnZpbQ==", NOW - dt);
                    let mut s = b.clone().into_bytes();
                    s.extend_from_slice(format!(":mac={}", token().mac_hex(b.as_bytes())).as_bytes());
                    match parse_body(&s, &token(), NOW) {
                        Ok(auth) => table.apply(auth, Some(valid_owner(pid)), NOW),
                        Err(e) => Applied::Ignored(e),
                    }
                }
                1 => {
                    let b = format!("pid={pid}:time={}:argv=Li94", NOW - dt);
                    let mut s = b.clone().into_bytes();
                    s.extend_from_slice(format!(":mac={}", token().mac_hex(b.as_bytes())).as_bytes());
                    match parse_body(&s, &token(), NOW) {
                        Ok(auth) => table.apply(auth, Some(OwnerCheck::Invalid(None)), NOW),
                        Err(e) => Applied::Ignored(e),
                    }
                }
                2 => Applied::Accepted(table.owner_exited(Owner { pid, start_time: 1 })),
                _ => Applied::Accepted(Vec::new()),
            };
            prop_assert!(table.len() <= MAX_RECORDS);
            for c in applied.changes() {
                prop_assert_eq!(table.get(&c.owner), c.record.as_ref());
            }
        }
    }
}
