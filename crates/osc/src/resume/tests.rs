use super::*;

const NOW: u64 = 1_795_543_200;

fn token() -> Token {
    Token::new("dummy-token-replace-me").unwrap()
}

/// These tests write Unix paths, so they pin the Unix rules and pass on
/// any host. Shadows `super::parse_body`, which uses the host's rules.
fn parse_body(body: &[u8], token: &Token, now: u64) -> Result<Authenticated, Ignored> {
    parse_body_as(body, token, now, PathStyle::Unix)
}

fn signed(body: &str) -> Vec<u8> {
    format!("{body}:mac={}", token().mac_hex(body.as_bytes())).into_bytes()
}

fn report(body: &str) -> ResumeReport {
    match parse_body(&signed(body), &token(), NOW) {
        Ok(Authenticated { report: Ok(r), .. }) => r,
        other => panic!("{body:?}: {other:?}"),
    }
}

fn invalid(body: &str) -> Invalid {
    match parse_body(&signed(body), &token(), NOW) {
        Ok(Authenticated { report: Err(e), .. }) => e,
        other => panic!("{body:?} should be invalid: {other:?}"),
    }
}

#[test]
fn tokens_from_random_bytes_are_43_url_safe_characters() {
    for seed in [0u8, 0x5a, 0xff] {
        let t = Token::from_random(&[seed; 32]);
        assert_eq!(t.expose().len(), 43);
        assert!(Token::new(t.expose()).is_some(), "{seed}");
    }
    let mut bytes = [0u8; 32];
    bytes[0] = 0xfb;
    bytes[31] = 0xff;
    // Python: base64.urlsafe_b64encode(...).rstrip(b"=")
    assert_eq!(
        Token::from_random(&bytes).expose(),
        "-wAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAP8"
    );
    let seq: [u8; 32] = std::array::from_fn(|i| i as u8);
    assert_eq!(
        Token::from_random(&seq).expose(),
        "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
    );
}

#[test]
fn token_text_is_checked() {
    assert!(Token::new(&"a".repeat(21)).is_none());
    assert!(Token::new(&"a".repeat(22)).is_some());
    assert!(Token::new(&"a".repeat(64)).is_some());
    assert!(Token::new(&"a".repeat(65)).is_none());
    assert!(Token::new("dummy-token-replace-me!").is_none());
    assert!(Token::new("dummy token replace me").is_none());
}

#[test]
fn secrets_never_reach_debug_output() {
    let t = token();
    assert_eq!(format!("{t:?}"), "Token(<redacted>)");
    let r = report("pid=7:time=1795543200:argv=c2VjcmV0:cwd=L2hpZGRlbg==");
    let shown = format!("{r:?}");
    assert!(
        !shown.contains("secret") && !shown.contains("hidden"),
        "{shown}"
    );
    let mut table = ResumeTable::new();
    let owner = Owner {
        pid: 7,
        start_time: 1,
    };
    let auth = parse_body(
        &signed("pid=7:time=1795543200:argv=c2VjcmV0:cwd=L2hpZGRlbg=="),
        &token(),
        NOW,
    )
    .unwrap();
    let applied = table.apply(
        auth,
        Some(OwnerCheck::Valid(OwnerInfo {
            owner,
            uid: 1,
            ancestors: Vec::new(),
            cwd: None,
            first_on_pty: false,
        })),
        NOW,
    );
    let shown = format!("{applied:?} {table:?}");
    assert!(
        !shown.contains("secret") && !shown.contains("hidden"),
        "{shown}"
    );
}

#[test]
fn the_mac_is_checked_before_anything_else() {
    // Garbage before a wrong MAC is ignored, not rejected.
    let body = format!("junk:pid=x:mac={}", "0".repeat(64));
    assert_eq!(
        parse_body(body.as_bytes(), &token(), NOW),
        Err(Ignored::BadMac)
    );
    // The MAC covers every byte before `:mac=`.
    let mut b = signed("pid=7:time=1795543200:argv=bnZpbQ==");
    b[0] ^= 1;
    assert_eq!(parse_body(&b, &token(), NOW), Err(Ignored::BadMac));
    // Short or odd tails.
    for bad in ["", ":mac=", "mac=00", &format!(":mac={}", "a".repeat(63))] {
        assert_eq!(
            parse_body(bad.as_bytes(), &token(), NOW),
            Err(Ignored::NoMac),
            "{bad:?}"
        );
    }
    let spaced = format!("pid=7:mac= {}", "a".repeat(63));
    assert_eq!(
        parse_body(spaced.as_bytes(), &token(), NOW),
        Err(Ignored::NoMac)
    );
}

#[test]
fn time_is_checked_after_the_mac() {
    let at = |t: u64| {
        parse_body(
            &signed(&format!("pid=7:time={t}:argv=bnZpbQ==")),
            &token(),
            NOW,
        )
        .map(|a| a.time)
    };
    assert_eq!(at(NOW - 60), Ok(NOW - 60));
    assert_eq!(at(NOW + 60), Ok(NOW + 60));
    assert_eq!(at(NOW - 61), Err(Ignored::OutsideWindow));
    assert_eq!(at(NOW + 61), Err(Ignored::OutsideWindow));
    assert_eq!(decimal(b"18446744073709551615"), Some(u64::MAX));
    assert_eq!(decimal(b"18446744073709551616"), None);
    assert_eq!(decimal(b""), None);
    assert_eq!(decimal(b"0"), None);
    assert_eq!(decimal(b"1a"), None);
    let bad = signed("pid=7:time=a b:argv=bnZpbQ==");
    assert_eq!(parse_body(&bad, &token(), NOW), Err(Ignored::BadTime));
}

#[test]
fn parses_argv_cwd_and_clear() {
    assert_eq!(
        report("pid=7:time=1795543200:argv=bnZpbQ==,,LVM=:cwd=Lw=="),
        ResumeReport {
            pid: 7,
            time: NOW,
            action: Action::Set {
                argv: vec!["nvim".into(), String::new(), "-S".into()],
                cwd: Some("/".into()),
            },
        }
    );
    assert_eq!(
        report("pid=7:time=1795543200:clear=1").action,
        Action::Clear
    );
    assert_eq!(
        report("pid=2147483647:time=1795543200:clear=1").pid,
        i32::MAX
    );
}

#[test]
fn rejects_what_the_spec_rejects() {
    let t = "time=1795543200";
    assert_eq!(invalid(&format!("{t}:argv=bnZpbQ==")), Invalid::NoPid);
    assert_eq!(invalid(&format!("pid=0:{t}:clear=1")), Invalid::BadPid);
    assert_eq!(invalid(&format!("pid=-1:{t}:clear=1")), Invalid::BadPid);
    assert_eq!(
        invalid(&format!("pid=2147483648:{t}:clear=1")),
        Invalid::BadPid
    );
    assert_eq!(invalid(&format!("pid=7:{t}")), Invalid::NoArgv);
    assert_eq!(invalid(&format!("pid=7:{t}:clear=0")), Invalid::BadClear);
    assert_eq!(
        invalid(&format!("pid=7:{t}:clear=1:clear=1")),
        Invalid::RepeatedKey
    );
    assert_eq!(
        invalid(&format!("pid=7:{t}:clear=1:x=1:x=2")),
        Invalid::RepeatedKey
    );
    assert_eq!(
        invalid(&format!("pid=7:{t}:clear=1:Bad=1")),
        Invalid::Malformed
    );
    assert_eq!(
        invalid(&format!("pid=7:{t}:clear=1:x=a b")),
        Invalid::Malformed
    );
    assert_eq!(
        invalid(&format!("pid=7:{t}:argv=bnZpbQ==:cwd=")),
        Invalid::RelativeCwd
    );
    assert_eq!(
        invalid(&format!("pid=7:{t}:argv=YmluL3g=")),
        Invalid::BadProgram
    );
    assert_eq!(
        invalid(&format!("pid=7:{t}:argv=bnZpbQ==,f8A=")),
        Invalid::BadText
    );
    assert_eq!(
        invalid(&format!("pid=7:{t}:argv=bnZpbQ==,wps=")),
        Invalid::BadText
    );
    assert_eq!(
        invalid(&format!("pid=7:{t}:argv=bnZpbQ==:need=cwd,,argv")),
        Invalid::UnknownNeed
    );
    assert_eq!(report(&format!("pid=7:{t}:argv=bnZpbQ==:need=")).pid, 7);
}

#[test]
fn pairs_follow_the_grammar_exactly() {
    let t = "time=1795543200";
    // No whitespace anywhere, unlike OSC 7501.
    assert_eq!(
        invalid(&format!("pid=7:{t}:clear=1: x=1")),
        Invalid::Malformed
    );
    assert_eq!(
        invalid(&format!("pid=7:{t}:clear=1:x =1")),
        Invalid::Malformed
    );
    assert_eq!(invalid(&format!("pid =7:{t}:clear=1")), Invalid::Malformed);
    let spaced = signed("pid=7:time = 1795543200:clear=1");
    assert_eq!(parse_body(&spaced, &token(), NOW), Err(Ignored::NoTime));
    // Unknown keys of any length are ignored.
    let long = "k".repeat(200);
    assert_eq!(report(&format!("pid=7:{t}:clear=1:{long}=x")).pid, 7);
    // An empty piece is malformed.
    assert_eq!(invalid(&format!("pid=7:{t}::clear=1")), Invalid::Malformed);
}

#[test]
fn the_owner_pid_is_kept_only_when_unambiguous() {
    let pid = |body: &str| parse_body(&signed(body), &token(), NOW).unwrap().pid;
    assert_eq!(pid("pid=7:time=1795543200:argv=Li94"), Some(7));
    assert_eq!(pid("pid=7:pid=7:time=1795543200:clear=1"), None);
    assert_eq!(
        pid("pid=99999999999999999999:time=1795543200:clear=1"),
        None
    );
    assert_eq!(pid("time=1795543200:clear=1"), None);
}

#[test]
fn the_table_is_capped() {
    let mut table = ResumeTable::new();
    let mut apply = |pid: i32| {
        let auth = parse_body(
            &signed(&format!("pid={pid}:time=1795543200:argv=bnZpbQ==")),
            &token(),
            NOW,
        )
        .unwrap();
        let owner = Owner { pid, start_time: 1 };
        table.apply(
            auth,
            Some(OwnerCheck::Valid(OwnerInfo {
                owner,
                uid: 1,
                ancestors: vec![owner; MAX_ANCESTORS + 10],
                cwd: None,
                first_on_pty: false,
            })),
            NOW,
        )
    };
    for pid in 1..=i32::try_from(MAX_RECORDS).unwrap() {
        assert!(matches!(apply(pid), Applied::Accepted(_)));
    }
    assert_eq!(apply(1000), Applied::Ignored(Ignored::TableFull));
    // An owner that has a record may still replace it.
    assert!(matches!(apply(1), Applied::Accepted(_)));
    assert_eq!(table.len(), MAX_RECORDS);
    assert!(table.iter().all(|r| r.ancestors.len() == MAX_ANCESTORS));
}

#[test]
fn replay_times_are_per_owner_and_bounded() {
    let mut table = ResumeTable::new();
    let mut clear = |pid: i32, start_time: u64, t: u64| {
        let auth = parse_body(
            &signed(&format!("pid={pid}:time={t}:clear=1")),
            &token(),
            NOW,
        )
        .unwrap();
        table.apply(
            auth,
            Some(OwnerCheck::Valid(OwnerInfo {
                owner: Owner { pid, start_time },
                uid: 1,
                ancestors: Vec::new(),
                cwd: None,
                first_on_pty: false,
            })),
            NOW,
        )
    };
    assert_eq!(clear(7, 1, NOW), Applied::Accepted(Vec::new()));
    assert_eq!(clear(7, 1, NOW - 1), Applied::Ignored(Ignored::Replayed));
    // Same pid, new process: a new owner with its own clock.
    assert_eq!(clear(7, 2, NOW - 1), Applied::Accepted(Vec::new()));
    for pid in 100..100 + i32::try_from(MAX_TRACKED_OWNERS).unwrap() * 2 {
        clear(pid, 1, NOW);
    }
    assert!(
        table
            .last_time(&Owner {
                pid: 7,
                start_time: 1
            })
            .is_none()
    );
    assert_eq!(
        table.last_time(&Owner {
            pid: 99 + i32::try_from(MAX_TRACKED_OWNERS).unwrap() * 2,
            start_time: 1
        }),
        Some(NOW)
    );
}

fn invalid_as(body: &str, paths: PathStyle) -> Invalid {
    match parse_body_as(&signed(body), &token(), NOW, paths) {
        Ok(Authenticated { report: Err(e), .. }) => e,
        other => panic!("{body:?} should be invalid under {paths:?}: {other:?}"),
    }
}

fn report_as(body: &str, paths: PathStyle) -> ResumeReport {
    match parse_body_as(&signed(body), &token(), NOW, paths) {
        Ok(Authenticated { report: Ok(r), .. }) => r,
        other => panic!("{body:?} under {paths:?}: {other:?}"),
    }
}

/// Rev 0.6: a bare name holds no `/`, `\\` or drive letter on every
/// platform, and absolute paths follow the server's platform.
#[test]
fn paths_follow_rev_0_6() {
    let t = "time=1795543200";
    let both = [PathStyle::Unix, PathStyle::Windows];
    // foo\bar, C:code
    for argv0 in ["Zm9vXGJhcg==", "Qzpjb2Rl"] {
        for paths in both {
            assert_eq!(
                invalid_as(&format!("pid=7:{t}:argv={argv0}"), paths),
                Invalid::BadProgram,
                "{argv0} {paths:?}"
            );
        }
    }
    // The host's rules are the default.
    let body = signed(&format!("pid=7:{t}:argv=Zm9vXGJhcg=="));
    assert_eq!(
        super::parse_body(&body, &token(), NOW).unwrap().report,
        Err(Invalid::BadProgram)
    );
    // C:\Users\me\code is a folder on Windows only; /C:/Users/me/code on
    // Unix only.
    let win = format!("pid=7:{t}:argv=bnZpbQ==:cwd=QzpcVXNlcnNcbWVcY29kZQ==");
    let unix = format!("pid=7:{t}:argv=bnZpbQ==:cwd=L0M6L1VzZXJzL21lL2NvZGU=");
    assert_eq!(invalid_as(&win, PathStyle::Unix), Invalid::RelativeCwd);
    assert_eq!(invalid_as(&unix, PathStyle::Windows), Invalid::RelativeCwd);
    let Action::Set { cwd, .. } = report_as(&win, PathStyle::Windows).action else {
        panic!("not a set");
    };
    assert_eq!(cwd.as_deref(), Some(r"C:\Users\me\code"));
    assert!(matches!(
        report_as(&unix, PathStyle::Unix).action,
        Action::Set { .. }
    ));
    // A Windows program path, and \\server\share\tools\nvim.exe.
    for argv0 in [
        "QzpcV2luZG93c1xub3RlcGFkLmV4ZQ==",
        "XFxzZXJ2ZXJcc2hhcmVcdG9vbHNcbnZpbS5leGU=",
    ] {
        let body = format!("pid=7:{t}:argv={argv0}");
        assert_eq!(report_as(&body, PathStyle::Windows).pid, 7);
        assert_eq!(invalid_as(&body, PathStyle::Unix), Invalid::BadProgram);
    }
    // /usr/bin/nvim is a Unix path only.
    let body = format!("pid=7:{t}:argv=L3Vzci9iaW4vbnZpbQ==");
    assert_eq!(report_as(&body, PathStyle::Unix).pid, 7);
    assert_eq!(invalid_as(&body, PathStyle::Windows), Invalid::BadProgram);
}
