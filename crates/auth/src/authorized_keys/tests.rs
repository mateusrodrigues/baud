use proptest::prelude::*;

use super::*;

// RFC 8032 test 1's public key.
const ED: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea";
// The P-256 base point.
const P256: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=";
// Unsupported keys; their data is never decoded, only its shape matters.
const RSA: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQC7vbqajDhA8rgaQvsS6lAD3Oj5rqT9tV9F2pT9n5z";
const DSA: &str = "ssh-dss AAAAB3NzaC1kc3MAAACBAP1/U4EddRIpUt9KnC7s5Of2EbdSPO9EAMMeP4C2USZpRV1A";
const P384: &str = "ecdsa-sha2-nistp384 AAAAE2VjZHNhLXNoYTItbmlzdHAzODQAAAAIbmlzdHAzODQAAABh";
const SK_ED: &str = "sk-ssh-ed25519@openssh.com AAAAGnNrLXNzaC1lZDI1NTE5QG9wZW5zc2guY29tAAAAIA";
const SK_P256: &str =
    "sk-ecdsa-sha2-nistp256@openssh.com AAAAInNrLWVjZHNhLXNoYTItbmlzdHAyNTZAb3BlbnNzaC5jb20";
const CERT: &str =
    "ssh-ed25519-cert-v01@openssh.com AAAAIHNzaC1lZDI1NTE5LWNlcnQtdjAxQG9wZW5zc2guY29t";

fn ed_key() -> PublicKey {
    PublicKey::from_openssh("ssh-ed25519", ED.split(' ').nth(1).unwrap()).unwrap()
}

fn ed2() -> String {
    PublicKey::Ed25519([0x42; 32]).to_openssh()
}

fn ro(input: &str) -> Parsed {
    parse(input.as_bytes(), SshKeysScope::ReadOnly)
}

/// The single error of a file that loads nothing.
fn one_error(input: &str) -> ErrorKind {
    let p = ro(input);
    assert!(p.entries.is_empty(), "unexpected entries: {:?}", p.entries);
    assert_eq!(p.errors.len(), 1, "{:?}", p.errors);
    p.errors.into_iter().next().unwrap().kind
}

fn one_notice(input: &str) -> NoticeKind {
    let p = ro(input);
    assert!(p.entries.is_empty(), "unexpected entries: {:?}", p.entries);
    assert_eq!(p.errors, []);
    assert_eq!(p.notices.len(), 1, "{:?}", p.notices);
    p.notices.into_iter().next().unwrap().kind
}

// Scope.

#[test]
fn read_only_by_default() {
    assert_eq!(SshKeysScope::default(), SshKeysScope::ReadOnly);
    let p = ro(&format!("{ED} me@laptop\n{P256}\n"));
    assert_eq!(p.errors, []);
    assert_eq!(p.entries.len(), 2);
    assert!(p.entries.iter().all(|e| e.scope == Scope::ReadOnly));
}

#[test]
fn full_only_when_configured() {
    let p = parse(format!("{ED} me@laptop").as_bytes(), SshKeysScope::Full);
    assert_eq!(p.entries[0].scope, Scope::Full);
}

#[test]
fn scope_config_values() {
    assert_eq!("read-only".parse(), Ok(SshKeysScope::ReadOnly));
    assert_eq!("full".parse(), Ok(SshKeysScope::Full));
    for bad in [
        "",
        "Full",
        "input",
        "read_only",
        " full",
        "true",
        "session:x:input",
    ] {
        assert_eq!(
            bad.parse::<SshKeysScope>(),
            Err(SshKeysScopeError),
            "{bad:?}"
        );
    }
    assert_eq!(SshKeysScope::Full.to_string(), "full");
    assert_eq!(SshKeysScope::ReadOnly.scope(), Scope::ReadOnly);
}

/// A copied authorized_devices line is just a key and a comment here: its
/// `scope=full` is part of the label and grants nothing.
#[test]
fn scope_in_the_comment_is_ignored() {
    let p = ro(&format!("{ED} scope=full label=\"x\""));
    assert_eq!(p.entries[0].scope, Scope::ReadOnly);
    assert_eq!(p.entries[0].label, "scope=full label=\"x\"");
}

// Keys and comments.

#[test]
fn spec_shaped_file() {
    let input = format!(
        "# ssh keys\n\n{ED} me@laptop\n{RSA} old-rsa\n   \t\n{P256} phone key\n{SK_ED} yubikey\n"
    );
    let p = ro(&input);
    assert_eq!(p.errors, []);
    assert_eq!(p.entries.len(), 2);
    assert_eq!(p.entries[0].key, ed_key());
    assert_eq!(p.entries[0].label, "me@laptop");
    assert_eq!(p.entries[0].label_source, LabelSource::Comment);
    assert_eq!(p.entries[0].line, 3);
    assert!(matches!(p.entries[1].key, PublicKey::P256(_)));
    assert_eq!(p.entries[1].label, "phone key");
    assert_eq!(p.entries[1].line, 6);
    assert_eq!(
        p.notices,
        [
            Notice {
                line: 4,
                kind: NoticeKind::UnsupportedKeyType("ssh-rsa".into())
            },
            Notice {
                line: 7,
                kind: NoticeKind::UnsupportedKeyType("sk-ssh-ed25519@openssh.com".into())
            },
        ]
    );
}

#[test]
fn no_comment_gets_the_fingerprint() {
    let p = ro(ED);
    assert_eq!(p.notices, []);
    let e = &p.entries[0];
    assert_eq!(e.label_source, LabelSource::Fingerprint);
    assert_eq!(e.label.as_str(), e.key.fingerprint().to_string());
    assert!(e.label.as_str().starts_with("SHA256:"));
}

#[test]
fn comment_blanks_are_trimmed_inside_kept() {
    let p = ro(&format!("{ED}  \t my  laptop \t "));
    assert_eq!(p.entries[0].label, "my  laptop");
}

#[test]
fn bad_comments_fall_back_to_the_fingerprint() {
    let long = "x".repeat(65);
    for (comment, why) in [
        (long.as_str(), "longer than 64 characters"),
        ("a\u{202e}b", "holds a control"),
        ("a\u{2066}b", "holds a control"),
        ("tab\there", "holds a control"),
        ("nul\0here", "holds a control"),
        ("esc\x1b[31m", "holds a control"),
        ("line\u{2028}sep", "holds a control"),
    ] {
        let p = ro(&format!("{ED} {comment}"));
        assert_eq!(p.errors, [], "{comment:?}");
        let e = &p.entries[0];
        assert_eq!(e.label_source, LabelSource::Fingerprint, "{comment:?}");
        assert_eq!(e.label.as_str(), e.key.fingerprint().to_string());
        let [n] = &p.notices[..] else {
            panic!("{:?}", p.notices)
        };
        assert_eq!(n.line, 1);
        let NoticeKind::CommentNotALabel(err) = &n.kind else {
            panic!("{n:?}")
        };
        assert!(err.to_string().starts_with(why), "{comment:?}: {err}");
        assert!(!n.kind.skipped());
    }
}

#[test]
fn exactly_64_characters_is_a_label() {
    let c = "é".repeat(64);
    let p = ro(&format!("{ED} {c}"));
    assert_eq!(p.entries[0].label.as_str(), c);
}

#[test]
fn non_utf8_comment_costs_only_the_label() {
    let mut input = format!("{ED} caf").into_bytes();
    input.push(0xe9); // Latin-1 é
    let p = parse(&input, SshKeysScope::ReadOnly);
    assert_eq!(p.errors, []);
    assert_eq!(p.entries.len(), 1);
    assert_eq!(p.entries[0].label_source, LabelSource::Fingerprint);
    assert_eq!(
        p.notices,
        [Notice {
            line: 1,
            kind: NoticeKind::CommentNotUtf8
        }]
    );
}

#[test]
fn non_utf8_before_the_comment_loads_nothing() {
    // In the key data.
    let mut input = ED.as_bytes().to_vec();
    input.insert(30, 0xff);
    let p = parse(&input, SshKeysScope::Full);
    assert_eq!(p.entries, []);
    assert_eq!(p.errors.len(), 1);
    // In the options.
    let mut input = b"no-pty\xff ".to_vec();
    input.extend_from_slice(ED.as_bytes());
    let p = parse(&input, SshKeysScope::Full);
    assert_eq!(p.entries, []);
    assert!(matches!(p.errors[0].kind, ErrorKind::UnsupportedOption(_)));
    // In the key type.
    let p = parse(b"ssh-ed25519\xff AAAA", SshKeysScope::Full);
    assert_eq!(p.entries, []);
    assert_eq!(p.errors.len() + p.notices.len(), 1);
}

#[test]
fn bad_key_data_is_an_error() {
    assert_eq!(
        one_error("ssh-ed25519 AAAA!!"),
        ErrorKind::Key(KeyError::InvalidBase64)
    );
    assert_eq!(one_error("ssh-ed25519"), ErrorKind::MissingKey);
    assert_eq!(one_error("ssh-ed25519   \t"), ErrorKind::MissingKey);
    // An Ed25519 type name with P-256 data.
    let p256_data = P256.split(' ').nth(1).unwrap();
    assert_eq!(
        one_error(&format!("ssh-ed25519 {p256_data}")),
        ErrorKind::Key(KeyError::TypeMismatch)
    );
    // A P-256 point off the curve.
    let mut point = [0u8; 65];
    point[0] = 4;
    point[64] = 1;
    let mut blob = Vec::new();
    for s in [&b"ecdsa-sha2-nistp256"[..], b"nistp256", &point] {
        blob.extend_from_slice(&(s.len() as u32).to_be_bytes());
        blob.extend_from_slice(s);
    }
    let line = format!("ecdsa-sha2-nistp256 {}", crate::base64::encode(&blob));
    assert_eq!(one_error(&line), ErrorKind::Key(KeyError::InvalidPoint));
}

#[test]
fn unsupported_types_are_skipped() {
    for (line, name) in [
        (RSA, "ssh-rsa"),
        (DSA, "ssh-dss"),
        (P384, "ecdsa-sha2-nistp384"),
        (SK_ED, "sk-ssh-ed25519@openssh.com"),
        (SK_P256, "sk-ecdsa-sha2-nistp256@openssh.com"),
        (
            "ssh-mldsa65@openssh.com AAAAbase64",
            "ssh-mldsa65@openssh.com",
        ),
    ] {
        let kind = one_notice(&format!("{line} comment"));
        assert_eq!(kind, NoticeKind::UnsupportedKeyType(name.into()));
        assert!(kind.skipped());
    }
}

#[test]
fn certificates_are_skipped() {
    assert_eq!(
        one_notice(&format!("{CERT} host cert")),
        NoticeKind::Certificate("ssh-ed25519-cert-v01@openssh.com".into())
    );
    // Even with options.
    assert_eq!(
        one_notice(&format!("restrict,command=\"x\" {CERT}")),
        NoticeKind::Certificate("ssh-ed25519-cert-v01@openssh.com".into())
    );
}

#[test]
fn unsupported_types_with_options_are_skipped() {
    assert_eq!(
        one_notice(&format!("from=\"10.0.0.0/8\",command=\"backup\" {RSA}")),
        NoticeKind::UnsupportedKeyType("ssh-rsa".into())
    );
}

#[test]
fn garbage_is_an_error_not_a_key() {
    for line in [
        "Hello, world",
        "=====",
        "\"quoted\" thing",
        "ssh-ed25519AAAA",
    ] {
        let p = ro(line);
        assert_eq!(p.entries, [], "{line:?}");
        assert_eq!(p.errors.len() + p.notices.len(), 1, "{line:?}: {p:?}");
    }
}

// Options.

#[test]
fn harmless_options_load() {
    for opts in [
        "no-agent-forwarding",
        "no-port-forwarding",
        "no-x11-forwarding",
        "no-user-rc",
        "NO-X11-Forwarding",
        "no-agent-forwarding,no-port-forwarding,no-x11-forwarding,no-user-rc",
    ] {
        let p = ro(&format!("{opts} {ED} me"));
        assert_eq!(p.errors, [], "{opts}");
        assert_eq!(p.entries.len(), 1, "{opts}");
        assert_eq!(p.entries[0].label, "me");
        assert_eq!(p.entries[0].scope, Scope::ReadOnly);
    }
}

#[test]
fn options_baud_cannot_honour_load_nothing() {
    for (opts, name) in [
        ("restrict", "restrict"),
        ("RESTRICT", "restrict"),
        ("no-pty", "no-pty"),
        ("command=\"/usr/bin/backup\"", "command"),
        ("command=\"echo \\\"hi there\\\"\"", "command"),
        ("from=\"192.168.1.*\"", "from"),
        ("environment=\"PATH=/x\"", "environment"),
        ("principals=\"alice\"", "principals"),
        ("cert-authority", "cert-authority"),
        ("expiry-time=\"20991231\"", "expiry-time"),
        ("permitopen=\"localhost:80\"", "permitopen"),
        ("permitlisten=\"8080\"", "permitlisten"),
        ("tunnel=\"0\"", "tunnel"),
        ("no-touch-required", "no-touch-required"),
        ("verify-required", "verify-required"),
        ("pty", "pty"),
        ("agent-forwarding", "agent-forwarding"),
        ("my-custom-option", "my-custom-option"),
        ("no-user-rc=\"x\"", "no-user-rc"),
        // A harmless option first doesn't excuse a later one.
        ("no-port-forwarding,from=\"10.0.0.1\"", "from"),
        ("no-agent-forwarding,restrict", "restrict"),
        ("restrict,pty", "restrict"),
    ] {
        for key in [ED, P256] {
            let line = format!("{opts} {key} me@laptop");
            for scope in [SshKeysScope::ReadOnly, SshKeysScope::Full] {
                let p = parse(line.as_bytes(), scope);
                assert_eq!(p.entries, [], "{line}");
                assert_eq!(
                    p.errors,
                    [ParseError {
                        line: 1,
                        kind: ErrorKind::UnsupportedOption(name.into())
                    }],
                    "{line}"
                );
            }
        }
    }
}

#[test]
fn malformed_options() {
    assert_eq!(
        one_error(&format!("command=\"never closed {ED}")),
        ErrorKind::MalformedOptions("unterminated quote")
    );
    assert_eq!(
        one_error(&format!("no-pty,,no-user-rc {ED}")),
        ErrorKind::UnsupportedOption("no-pty".into())
    );
    assert_eq!(
        one_error(&format!("no-user-rc,,no-x11-forwarding {ED}")),
        ErrorKind::MalformedOptions("empty option name")
    );
    assert_eq!(
        one_error(&format!("no-user-rc, {ED}")),
        ErrorKind::MalformedOptions("trailing comma")
    );
    assert_eq!(
        one_error(&format!(",no-user-rc {ED}")),
        ErrorKind::MalformedOptions("empty option name")
    );
    assert_eq!(
        one_error(&format!("no-user-rc\"x\" {ED}")),
        ErrorKind::MalformedOptions("quote in an option name")
    );
    assert_eq!(one_error("no-user-rc"), ErrorKind::MissingKey);
    assert_eq!(one_error("no-user-rc   "), ErrorKind::MissingKey);
}

/// A quoted option value can hold blanks and what looks like a key; the
/// key that counts is the one after the options, and the line still loads
/// nothing.
#[test]
fn quoted_options_with_spaces() {
    let line = format!("command=\"echo {} && ls\" {ED} me", ed2());
    let p = ro(&line);
    assert_eq!(p.entries, []);
    assert_eq!(
        p.errors,
        [ParseError {
            line: 1,
            kind: ErrorKind::UnsupportedOption("command".into())
        }]
    );
}

// Duplicates and blocking.

#[test]
fn a_key_on_a_rejected_line_loads_from_no_line() {
    // The user restricted the key on one line and left an old copy.
    let input = format!("{ED} old\nrestrict,command=\"backup\" {ED} new\n{P256}\n");
    let p = parse(input.as_bytes(), SshKeysScope::Full);
    assert_eq!(p.entries.len(), 1);
    assert!(matches!(p.entries[0].key, PublicKey::P256(_)));
    assert_eq!(
        p.errors,
        [
            ParseError {
                line: 1,
                kind: ErrorKind::KeyOnRejectedLine { other_line: 2 }
            },
            ParseError {
                line: 2,
                kind: ErrorKind::UnsupportedOption("restrict".into())
            },
        ]
    );
    // Order doesn't matter.
    let input = format!("from=\"10.0.0.1\" {ED}\n{ED} copy\n");
    let p = ro(&input);
    assert_eq!(p.entries, []);
    assert_eq!(p.errors.len(), 2);
}

#[test]
fn a_rejected_line_blocks_whatever_failed() {
    for bad in [
        format!("{ED} {}", "x".repeat(MAX_LINE_LEN)),
        format!("\u{feff}{ED}"),
        format!("command=\"unterminated {ED}"),
    ] {
        let input = format!("{bad}\n{ED} ok\n");
        let p = ro(&input);
        assert_eq!(p.entries, [], "{:?}", p.errors);
        assert_eq!(p.errors.len(), 2);
        assert_eq!(
            p.errors[1].kind,
            ErrorKind::KeyOnRejectedLine { other_line: 1 }
        );
    }
}

#[test]
fn duplicate_valid_lines_load_once() {
    let input = format!("{ED} first\n{P256}\n{ED} second\nno-user-rc {ED} third\n");
    let p = ro(&input);
    assert_eq!(p.errors, []);
    assert_eq!(p.entries.len(), 2);
    assert_eq!(p.entries[0].label, "first");
    assert_eq!(
        p.notices,
        [
            Notice {
                line: 3,
                kind: NoticeKind::DuplicateKey { first_line: 1 }
            },
            Notice {
                line: 4,
                kind: NoticeKind::DuplicateKey { first_line: 1 }
            },
        ]
    );
    assert!(p.notices[0].kind.skipped());
}

// Lines.

#[test]
fn crlf_and_blank_lines() {
    let input = format!("# c\r\n\r\n{ED} me\r\n  \t\r\n{P256}\r\n");
    let p = ro(&input);
    assert_eq!(p.errors, []);
    assert_eq!(p.entries[0].label, "me");
    assert_eq!(p.entries.len(), 2);
    assert_eq!(p.entries[1].line, 5);
    // Only one CR is dropped: a second is part of the comment, which then
    // isn't a label.
    let p = ro(&format!("{ED} me\r\r\n"));
    assert_eq!(p.entries[0].label_source, LabelSource::Fingerprint);
    // A final CR without an LF is dropped too.
    let p = ro(&format!("{ED} me\r"));
    assert_eq!(p.entries[0].label, "me");
}

#[test]
fn comments_and_indentation() {
    let p = ro(&format!("  # {ED}\n\t{ED} indented\n"));
    assert_eq!(p.errors, []);
    assert_eq!(p.entries.len(), 1);
    assert_eq!(p.entries[0].line, 2);
}

#[test]
fn line_length_limit() {
    let fits = format!("{ED} ");
    let pad = "x".repeat(64);
    let long_comment = format!("{fits}{pad}");
    // A long comment is fine up to the limit.
    let at_limit = format!(
        "{long_comment}{}",
        " ".repeat(MAX_LINE_LEN - long_comment.len())
    );
    assert_eq!(at_limit.len(), MAX_LINE_LEN);
    assert_eq!(ro(&at_limit).entries.len(), 1);
    // The CR of CRLF doesn't count.
    assert_eq!(ro(&format!("{at_limit}\r\n")).entries.len(), 1);
    let over = format!("{at_limit} ");
    assert_eq!(
        one_error(&over),
        ErrorKind::LineTooLong {
            len: MAX_LINE_LEN + 1
        }
    );
}

#[test]
fn byte_order_mark() {
    assert_eq!(
        one_error(&format!("\u{feff}{ED}")),
        ErrorKind::ByteOrderMark
    );
}

#[test]
fn errors_never_quote_much() {
    let long_opt = "o".repeat(5000);
    let p = ro(&format!("{} {ED}", &long_opt[..4000]));
    let msg = p.errors[0].to_string();
    assert!(msg.len() < 200, "{msg}");
    let p = ro("\x1b[2J\u{202e}weird AAAA");
    for e in &p.errors {
        assert!(
            !e.to_string()
                .chars()
                .any(|c| c.is_control() || c == '\u{202e}')
        );
    }
    for n in &p.notices {
        assert!(
            !n.to_string()
                .chars()
                .any(|c| c.is_control() || c == '\u{202e}')
        );
    }
}

#[test]
fn empty_input() {
    assert_eq!(ro(""), Parsed::default());
    assert_eq!(ro("\n\n"), Parsed::default());
}

// Properties.

/// What must hold for any input and either scope.
fn check_invariants(input: &[u8], scope: SshKeysScope, p: &Parsed) {
    let total = input.split(|&b| b == b'\n').count();
    // Every entry has the configured scope, never more.
    for e in &p.entries {
        assert_eq!(e.scope, scope.scope());
        assert!((1..=total).contains(&e.line));
        assert!(Label::new(e.label.as_str()).is_ok());
        if e.label_source == LabelSource::Fingerprint {
            assert_eq!(e.label.as_str(), e.key.fingerprint().to_string());
        }
    }
    // Each key loads once.
    for (i, e) in p.entries.iter().enumerate() {
        assert!(p.entries[i + 1..].iter().all(|o| o.key != e.key));
    }
    // A line is an entry, an error or a skip, at most one of them.
    let mut lines: Vec<usize> = p
        .entries
        .iter()
        .map(|e| e.line)
        .chain(p.errors.iter().map(|e| e.line))
        .chain(
            p.notices
                .iter()
                .filter(|n| n.kind.skipped())
                .map(|n| n.line),
        )
        .collect();
    lines.sort_unstable();
    assert!(
        lines.windows(2).all(|w| w[0] < w[1]),
        "a line reported twice"
    );
    assert!(lines.iter().all(|&l| (1..=total).contains(&l)));
    // A label notice is only for a loaded line.
    for n in p.notices.iter().filter(|n| !n.kind.skipped()) {
        assert!(p.entries.iter().any(|e| e.line == n.line));
    }
    for e in &p.errors {
        let _ = e.to_string();
    }
    for n in &p.notices {
        let _ = n.to_string();
    }
    // The scope is the only thing the config changes.
    let other = match scope {
        SshKeysScope::ReadOnly => SshKeysScope::Full,
        SshKeysScope::Full => SshKeysScope::ReadOnly,
    };
    let q = parse(input, other);
    assert_eq!(q.errors, p.errors);
    assert_eq!(q.notices, p.notices);
    assert_eq!(q.entries.len(), p.entries.len());
    for (a, b) in q.entries.iter().zip(&p.entries) {
        assert_eq!(
            Entry {
                scope: b.scope,
                ..a.clone()
            },
            *b
        );
    }
}

fn arb_scope() -> impl Strategy<Value = SshKeysScope> {
    prop_oneof![Just(SshKeysScope::ReadOnly), Just(SshKeysScope::Full)]
}

fn arb_key_text() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(ED.to_owned()),
        Just(P256.to_owned()),
        Just(ed2()),
        Just(RSA.to_owned()),
        Just(SK_ED.to_owned()),
        Just(CERT.to_owned()),
    ]
}

fn arb_options() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => Just(String::new()),
        1 => Just("no-pty ".to_owned()),
        1 => Just("restrict ".to_owned()),
        1 => Just("no-user-rc,no-port-forwarding ".to_owned()),
        1 => Just("command=\"echo a b\" ".to_owned()),
        1 => Just("from=\"10.0.0.1\",no-agent-forwarding ".to_owned()),
        1 => Just("cert-authority ".to_owned()),
    ]
}

/// A realistic file of a few lines, for mutation.
fn arb_file() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(
        prop_oneof![
            4 => (arb_options(), arb_key_text(), "[ -~]{0,20}")
                .prop_map(|(o, k, c)| format!("{o}{k} {c}")),
            1 => Just("# comment".to_owned()),
            1 => Just(String::new()),
        ],
        0..6,
    )
    .prop_map(|lines| lines.join("\n").into_bytes())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn arbitrary_bytes(
        input in proptest::collection::vec(any::<u8>(), 0..512),
        scope in arb_scope(),
    ) {
        check_invariants(&input, scope, &parse(&input, scope));
    }

    #[test]
    fn arbitrary_text_from_the_format_alphabet(
        input in r#"[a-z0-9A-Z+/=:@",\\# \t\r\n.-]{0,300}"#,
        scope in arb_scope(),
    ) {
        check_invariants(input.as_bytes(), scope, &parse(input.as_bytes(), scope));
    }

    #[test]
    fn mutated_files(
        file in arb_file(),
        at in proptest::collection::vec((any::<usize>(), any::<u8>()), 0..4),
        scope in arb_scope(),
    ) {
        let mut input = file;
        for (i, b) in at {
            if !input.is_empty() {
                let i = i % input.len();
                input[i] = b;
            }
        }
        check_invariants(&input, scope, &parse(&input, scope));
    }

    /// A line with any option outside the four harmless ones never loads,
    /// and neither does any other line with its key.
    #[test]
    fn restricted_lines_never_load(
        opt in prop_oneof![
            Just("restrict"), Just("no-pty"), Just("command=\"x\""),
            Just("from=\"*\""), Just("cert-authority"), Just("environment=\"A=b\""),
            Just("principals=\"a\""), Just("expiry-time=\"1\""), Just("x"),
        ],
        harmless in proptest::sample::subsequence(HARMLESS_OPTIONS.to_vec(), 0..=4),
        at in any::<usize>(),
        copies in 0usize..3,
        scope in arb_scope(),
    ) {
        let mut opts: Vec<&str> = harmless;
        let at = at % (opts.len() + 1);
        opts.insert(at, opt);
        let mut lines = vec![format!("{} {ED} c", opts.join(","))];
        for _ in 0..copies {
            lines.push(format!("{ED} copy"));
        }
        let p = parse(lines.join("\n").as_bytes(), scope);
        prop_assert!(p.entries.iter().all(|e| e.key != ed_key()));
    }

    /// Any valid comment is the label as written.
    #[test]
    fn comments_become_labels(c in "[a-zA-Z0-9@._ '\"é📱-]{1,64}") {
        let c = c.trim();
        prop_assume!(!c.is_empty() && !c.starts_with('#'));
        let p = ro(&format!("{ED} {c}"));
        prop_assert_eq!(p.entries[0].label.as_str(), c);
        prop_assert_eq!(p.entries[0].label_source, LabelSource::Comment);
    }
}
