use super::*;

fn report(body: &str) -> StatusReport {
    match parse_body(body.as_bytes()) {
        Ok(Message::Report(r)) => r,
        other => panic!("{body:?}: {other:?}"),
    }
}

fn rejected(body: &str) -> Rejected {
    match parse_body(body.as_bytes()) {
        Err(e) => e,
        other => panic!("{body:?} should be rejected: {other:?}"),
    }
}

#[test]
fn parses_every_key() {
    let r = report(
        "state=blocked:id=build/test:kind=question:progress=7:app=codex:title=VGVzdHM=:msg=UnVuPw==",
    );
    assert_eq!(
        r,
        StatusReport {
            id: IdPath::parse(b"build/test").unwrap(),
            state: ReportState::Set(StatusState::Blocked),
            kind: Some(Kind::Question),
            progress: Some(7),
            app: App::parse(b"codex"),
            title: Some("Tests".into()),
            msg: Some("Run?".into()),
        }
    );
}

#[test]
fn the_query_is_exactly_a_question_mark() {
    assert_eq!(parse_body(b"?"), Ok(Message::Query));
    assert_eq!(parse_body(b"? "), Err(Rejected::NoState));
    assert_eq!(parse_body(b"?:state=idle").map(|_| ()), Ok(()));
}

#[test]
fn sequence_length_counts_the_introducer_and_terminator() {
    // ESC ] (2) + data + terminator.
    for t in [Terminator::Bel, Terminator::St] {
        let fill = |n: usize| {
            let mut d = b"7501;state=idle:x=".to_vec();
            d.resize(n, b'a');
            d
        };
        let fits = fill(MAX_SEQUENCE_LEN - 2 - t.size());
        let over = fill(MAX_SEQUENCE_LEN - 1 - t.size());
        assert!(matches!(parse_osc(&fits, t), Ok(Message::Report(_))));
        assert_eq!(parse_osc(&over, t), Err(Rejected::TooLong));
    }
    assert_eq!(
        parse_osc(b"75011;state=idle", Terminator::Bel),
        Err(Rejected::NotStatus)
    );
    assert_eq!(
        parse_osc(b"7501", Terminator::Bel),
        Err(Rejected::NotStatus)
    );
    assert_eq!(parse_osc(b"7501;", Terminator::Bel), Err(Rejected::NoState));
}

#[test]
fn state_is_required_and_known() {
    assert_eq!(rejected(""), Rejected::NoState);
    assert_eq!(rejected("id=a"), Rejected::NoState);
    assert_eq!(rejected("state=paused"), Rejected::UnknownState);
    assert_eq!(rejected("state=Idle"), Rejected::UnknownState);
    assert_eq!(rejected("state="), Rejected::UnknownState);
    // The last state wins, even an invalid one.
    assert_eq!(
        rejected("state=done:state=wor king"),
        Rejected::UnknownState
    );
    assert_eq!(
        report("state=wor king:state=done").state,
        ReportState::Set(StatusState::Done)
    );
    assert_eq!(report("state=clear").state, ReportState::Clear);
}

#[test]
fn ids() {
    let max_seg = "a".repeat(MAX_SEGMENT_LEN);
    let eight = ["a"; MAX_ID_SEGMENTS].join("/");
    for ok in ["a", "a/b", "A-z_0.9+", max_seg.as_str(), eight.as_str()] {
        assert_eq!(report(&format!("state=idle:id={ok}")).id.as_str(), ok);
    }
    let long_seg = "a".repeat(MAX_SEGMENT_LEN + 1);
    let nine = ["a"; MAX_ID_SEGMENTS + 1].join("/");
    let long = vec!["a".repeat(31); 4].join("/") + "/abcd"; // 128 + 5 bytes
    for bad in [
        "", "/", "a/", "/a", "a//b", "a b", "a,b", "a=b", &long_seg, &nine, &long,
    ] {
        assert_eq!(
            rejected(&format!("state=idle:id={bad}")),
            Rejected::BadId,
            "{bad:?}"
        );
    }
    let at_limit = vec!["a".repeat(31); 4].join("/"); // 127 bytes
    assert!(IdPath::parse(at_limit.as_bytes()).is_some());
}

#[test]
fn id_paths_nest_by_segment() {
    let id = |s: &str| IdPath::parse(s.as_bytes()).unwrap();
    assert!(id("a").contains(&id("a")));
    assert!(id("a").contains(&id("a/b/c")));
    assert!(!id("a").contains(&id("ab")));
    assert!(!id("a/b").contains(&id("a")));
    assert!(IdPath::root().contains(&id("x")));
    assert_eq!(id("a/b/c").parent(), Some(id("a/b")));
    assert_eq!(id("a").parent(), Some(IdPath::root()));
    assert_eq!(IdPath::root().parent(), None);
}

#[test]
fn lenient_keys_fall_back_to_absent() {
    let r = report("state=working:progress=101:kind=permission:app=a b");
    assert_eq!((r.progress, r.kind, r.app), (None, None, None));
    for p in ["-1", "4.5", "+5", "", "1e2", "1000", " 42 "] {
        let got = report(&format!("state=working:progress={p}")).progress;
        assert_eq!(got, if p == " 42 " { Some(42) } else { None }, "{p:?}");
    }
    assert_eq!(report("state=working:progress=0").progress, Some(0));
    assert_eq!(report("state=blocked:progress=0100").progress, Some(100));
    assert_eq!(report("state=done:progress=50").progress, None);
    assert_eq!(report("state=idle:progress=50").progress, None);
    assert_eq!(report("state=blocked:kind=auth").kind, Some(Kind::Auth));
    assert_eq!(report("state=blocked:kind=other").kind, None);
    assert_eq!(report("state=working:kind=auth").kind, None);
    let long_app = "a".repeat(MAX_SEGMENT_LEN + 1);
    assert_eq!(report(&format!("state=idle:app={long_app}")).app, None);
    assert_eq!(report("state=idle:app=a/b").app, None);
    assert_eq!(report("state=idle:app=").app, None);
}

#[test]
fn malformed_pairs_and_unknown_keys_are_skipped() {
    let r = report("junk:=x:Bad=1:waytoolongkeyname1=1:colour=red:state=idle: app = vim :");
    assert_eq!(r.app.unwrap().as_str(), "vim");
}

#[test]
fn text_checks() {
    let b64 = |b: &[u8]| encode(b);
    // Control characters, C0, DEL and C1, reject the whole report.
    for bad in ["a\u{7}b", "\u{7f}", "\u{9b}", "tab\there", "\n"] {
        assert_eq!(
            rejected(&format!("state=working:msg={}", b64(bad.as_bytes()))),
            Rejected::BadMsg
        );
        assert_eq!(
            rejected(&format!("state=working:title={}", b64(bad.as_bytes()))),
            Rejected::BadTitle
        );
    }
    assert_eq!(rejected("state=working:msg=/w=="), Rejected::BadMsg); // 0xff
    assert_eq!(rejected("state=working:msg=QQ="), Rejected::BadMsg);
    assert_eq!(rejected("state=working:msg=a b"), Rejected::BadMsg);
    assert_eq!(rejected("state=clear:msg=!"), Rejected::BadMsg);
    // Non-ASCII text, bidi controls included, is the client's to escape.
    let r = report(&format!(
        "state=working:msg={}",
        b64("é \u{202e}".as_bytes())
    ));
    assert_eq!(r.msg.as_deref(), Some("é \u{202e}"));
    assert_eq!(report("state=working:msg=").msg, None);

    // Sizes: msg up to 2048 decoded bytes, title up to 192.
    let msg = |n: usize| format!("state=idle:msg={}", b64(&vec![b'a'; n]));
    assert!(report(&msg(MAX_MSG_LEN)).msg.is_some());
    assert_eq!(rejected(&msg(MAX_MSG_LEN + 1)), Rejected::BadMsg);
    let title = |n: usize| format!("state=idle:title={}", b64(&vec![b'a'; n]));
    assert!(report(&title(MAX_TITLE_LEN)).title.is_some());
    assert_eq!(rejected(&title(MAX_TITLE_LEN + 1)), Rejected::BadTitle);
    // The encoded size is checked before decoding.
    let long = format!("state=idle:msg={}", "A".repeat(MAX_MSG_ENCODED + 4));
    assert_eq!(rejected(&long), Rejected::BadMsg);
}

#[test]
fn table_replaces_clears_and_rolls_up() {
    let mut t = StatusTable::new();
    let apply = |t: &mut StatusTable, body: &str| t.apply(report(body));
    apply(&mut t, "state=working:progress=42:id=a");
    let changes = apply(&mut t, "state=working:id=a");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].record.as_ref().unwrap().progress, None);
    apply(&mut t, "state=done:id=a/b");
    apply(&mut t, "state=blocked:id=ab");
    assert_eq!(t.rolled_up(), Some(StatusState::Blocked));
    let removed = apply(&mut t, "state=clear:id=a");
    assert_eq!(removed.len(), 2);
    assert!(removed.iter().all(|c| c.record.is_none()));
    assert_eq!(t.len(), 1);
    // Clearing nothing changes nothing.
    assert!(apply(&mut t, "state=clear:id=zz").is_empty());
    assert_eq!(apply(&mut t, "state=clear").len(), 1);
    assert_eq!(t.rolled_up(), None);
}

#[test]
fn seq_increases_with_every_set() {
    let mut t = StatusTable::new();
    let a = t.apply(report("state=blocked:id=a"))[0]
        .record
        .clone()
        .unwrap();
    let b = t.apply(report("state=blocked:id=a"))[0]
        .record
        .clone()
        .unwrap();
    assert!(b.seq > a.seq);
    assert_eq!(StatusRecord { seq: a.seq, ..b }, a);
}

#[test]
fn eviction_reports_the_removed_record() {
    let mut t = StatusTable::new();
    for i in 0..MAX_RECORDS {
        t.apply(report(&format!("state=idle:id=r{i}")));
    }
    // Touch r0 so r1 is now the oldest.
    t.apply(report("state=idle:id=r0"));
    let changes = t.apply(report("state=idle:id=new"));
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].id.as_str(), "r1");
    assert_eq!(changes[0].record, None);
    assert_eq!(t.len(), MAX_RECORDS);
    // Replacing an existing record evicts nothing.
    assert_eq!(t.apply(report("state=done:id=new")).len(), 1);
}

#[test]
fn roll_up_order() {
    use StatusState::*;
    assert_eq!(
        roll_up([Idle, Done, Working, Error, Blocked]),
        Some(Blocked)
    );
    assert_eq!(roll_up([Idle, Done, Working, Error]), Some(Error));
    assert_eq!(roll_up([Idle, Done, Working]), Some(Working));
    assert_eq!(roll_up([Idle, Done]), Some(Done));
    assert_eq!(roll_up([Idle]), Some(Idle));
    assert_eq!(roll_up([]), None);
}

/// Standard base64 with padding, for building test input.
fn encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[test]
fn encode_and_decode_round_trip() {
    for n in 0..20 {
        let bytes: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
        let enc = encode(&bytes);
        assert_eq!(crate::base64::decode(enc.as_bytes()), Some(bytes.clone()));
        let bare = enc.trim_end_matches('=');
        assert_eq!(crate::base64::decode(bare.as_bytes()), Some(bytes));
    }
}
