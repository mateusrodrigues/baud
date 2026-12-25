use proptest::prelude::*;

use super::*;
use crate::key::KeyError;
use crate::scope::{SessionBase, SessionUuid};

// RFC 8032 test 1's public key, and a second Ed25519 key.
const ED: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea";
// The P-256 base point.
const P256: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=";

fn ed2() -> String {
    PublicKey::Ed25519([0x42; 32]).to_openssh()
}

const ATTRS: &str = r#"label="Pixel 9" scope=full added=2026-12-04"#;

const UUID: &str = "01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a";

// A push handle and an X25519 key (RFC 7748 section 6.1, Alice's public
// key).
const HANDLE: &str = "00112233445566778899aabbccddeeff";
const PUSH_KEY: &str = "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=";

fn line(key: &str, attrs: &str) -> String {
    format!("{key} {attrs}")
}

fn one_error(input: &str) -> ErrorKind {
    let p = parse_str(input);
    assert!(p.entries.is_empty(), "unexpected entries: {:?}", p.entries);
    assert_eq!(p.errors.len(), 1, "{:?}", p.errors);
    p.errors.into_iter().next().unwrap().kind
}

#[test]
fn spec_example() {
    let p = parse_str(&line(ED, ATTRS));
    assert_eq!(p.errors, []);
    let e = &p.entries[0];
    assert!(matches!(e.key, PublicKey::Ed25519(_)));
    assert_eq!(e.label, "Pixel 9");
    assert_eq!(e.scope, Scope::Full);
    assert_eq!(e.added, Date::new(2026, 12, 4).unwrap());
    assert_eq!(e.push, None);
    assert_eq!(e.line, 1);
    assert_eq!(e.to_line(), line(ED, ATTRS));
}

#[test]
fn p256_and_every_scope() {
    let input = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        line(ED, r#"label="a" scope=full added=2026-01-01"#),
        line(P256, r#"label="b" scope=input added=2026-01-01"#),
        line(&ed2(), r#"label="c" scope=read-only added=2026-01-01"#),
        line(
            &PublicKey::Ed25519([7; 32]).to_openssh(),
            &format!(r#"label="d" scope=session:{UUID}:read-only added=2026-01-01"#)
        ),
        line(
            &PublicKey::Ed25519([8; 32]).to_openssh(),
            &format!(r#"label="e" scope=session:{UUID}:input added=2026-01-01"#)
        ),
    );
    let entries = parse_str(&input).into_result().unwrap();
    let scopes: Vec<_> = entries.iter().map(|e| e.scope).collect();
    let id: SessionUuid = UUID.parse().unwrap();
    assert_eq!(
        scopes,
        [
            Scope::Full,
            Scope::Input,
            Scope::ReadOnly,
            Scope::Session {
                id,
                base: SessionBase::ReadOnly
            },
            Scope::Session {
                id,
                base: SessionBase::Input
            },
        ]
    );
    assert!(matches!(entries[1].key, PublicKey::P256(_)));
    for e in &entries {
        assert_eq!(parse_str(&e.to_line()).entries[0].scope, e.scope);
    }
}

#[test]
fn attributes_in_any_order_and_tabs() {
    let p = parse_str(&format!(
        "\t {ED}\tadded=2026-12-04  scope=read-only\tlabel=\"x\" \t"
    ));
    assert_eq!(p.errors, []);
    assert_eq!(p.entries[0].scope, Scope::ReadOnly);
}

#[test]
fn comments_and_blank_lines() {
    let input = format!(
        "# devices\n\n   \n\t# indented comment\n{}\n\n",
        line(ED, ATTRS)
    );
    let p = parse_str(&input);
    assert_eq!(p.errors, []);
    assert_eq!(p.entries.len(), 1);
    assert_eq!(p.entries[0].line, 5);
    assert_eq!(parse_str(""), Parsed::default());
    assert_eq!(parse_str("\n\n# only comments\n"), Parsed::default());
}

#[test]
fn crlf_and_missing_final_newline() {
    let input = format!("# c\r\n{}\r\n{}", line(ED, ATTRS), line(P256, ATTRS));
    let p = parse_str(&input);
    assert_eq!(p.errors, []);
    assert_eq!(p.entries.iter().map(|e| e.line).collect::<Vec<_>>(), [2, 3]);
}

#[test]
fn lone_cr_is_a_control_character() {
    let input = format!("{ED} label=\"a\"\rscope=full added=2026-12-04");
    assert_eq!(one_error(&input), ErrorKind::ControlCharacter);
    // Two CRs before LF: one is the line ending, the other is an error.
    assert_eq!(
        one_error(&format!("{}\r\r\n", line(ED, ATTRS))),
        ErrorKind::ControlCharacter
    );
}

#[test]
fn control_characters_anywhere_in_a_device_line() {
    for c in ['\0', '\x07', '\x1b', '\x7f', '\u{85}', '\u{9b}'] {
        let input = format!("{ED} label=\"a{c}b\" scope=full added=2026-12-04");
        assert_eq!(one_error(&input), ErrorKind::ControlCharacter, "{c:?}");
    }
}

#[test]
fn tab_inside_label_is_refused() {
    assert!(matches!(
        one_error(&format!("{ED} label=\"a\tb\" scope=full added=2026-12-04")),
        ErrorKind::InvalidLabel(_)
    ));
}

#[test]
fn openssh_options_refused() {
    for opts in [
        "restrict",
        "no-pty",
        "NO-PTY",
        r#"command="/bin/true""#,
        r#"from="10.0.0.0/8""#,
        "restrict,pty",
        r#"environment="A=B""#,
        "cert-authority",
    ] {
        let input = format!("{opts} {}", line(ED, ATTRS));
        assert_eq!(one_error(&input), ErrorKind::OptionsNotAllowed, "{opts}");
    }
}

#[test]
fn unknown_and_unsupported_key_types() {
    for t in [
        "ssh-rsa",
        "ssh-dss",
        "ecdsa-sha2-nistp384",
        "ecdsa-sha2-nistp521",
        "sk-ssh-ed25519@openssh.com",
        "sk-ecdsa-sha2-nistp256@openssh.com",
        "ssh-ed25519-cert-v01@openssh.com",
        "SSH-ED25519",
        "bogus",
    ] {
        let rest = ED.split_once(' ').unwrap().1;
        let input = format!("{t} {rest} {ATTRS}");
        assert!(
            matches!(
                one_error(&input),
                ErrorKind::Key(KeyError::UnsupportedType(_))
            ),
            "{t}"
        );
    }
}

#[test]
fn bad_key_data() {
    assert_eq!(one_error("ssh-ed25519"), ErrorKind::MissingKeyData);
    assert_eq!(one_error("ssh-ed25519   "), ErrorKind::MissingKeyData);
    assert_eq!(
        one_error(&format!("ssh-ed25519 not*base64 {ATTRS}")),
        ErrorKind::Key(KeyError::InvalidBase64)
    );
    // The P-256 blob under the Ed25519 type name.
    let p256_data = P256.split_once(' ').unwrap().1;
    assert_eq!(
        one_error(&format!("ssh-ed25519 {p256_data} {ATTRS}")),
        ErrorKind::Key(KeyError::TypeMismatch)
    );
    // A P-256 point that isn't on the curve.
    let mut blob = crate::base64::decode(p256_data.as_bytes()).unwrap();
    *blob.last_mut().unwrap() ^= 1;
    assert_eq!(
        one_error(&format!(
            "ecdsa-sha2-nistp256 {} {ATTRS}",
            crate::base64::encode(&blob)
        )),
        ErrorKind::Key(KeyError::InvalidPoint)
    );
    // Valid base64, but a truncated key.
    assert!(matches!(
        one_error(&format!("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5 {ATTRS}")),
        ErrorKind::Key(KeyError::MalformedBlob(_))
    ));
}

#[test]
fn missing_attributes() {
    let cases = [
        ("", "label"),
        ("scope=full added=2026-12-04", "label"),
        (r#"label="a" added=2026-12-04"#, "scope"),
        (r#"label="a" scope=full"#, "added"),
    ];
    for (attrs, missing) in cases {
        assert_eq!(
            one_error(&line(ED, attrs)),
            ErrorKind::MissingAttribute(missing),
            "{attrs}"
        );
    }
}

#[test]
fn unknown_and_duplicate_attributes() {
    assert_eq!(
        one_error(&line(ED, &format!("{ATTRS} push=abc"))),
        ErrorKind::UnknownAttribute("push".into())
    );
    assert_eq!(
        one_error(&line(ED, &format!("{ATTRS} scope=read-only"))),
        ErrorKind::DuplicateAttribute("scope")
    );
    assert_eq!(
        one_error(&line(ED, &format!("{ATTRS} label=\"b\""))),
        ErrorKind::DuplicateAttribute("label")
    );
    assert_eq!(
        one_error(&line(ED, &format!("{ATTRS} added=2026-12-05"))),
        ErrorKind::DuplicateAttribute("added")
    );
}

#[test]
fn a_trailing_comment_is_not_allowed() {
    assert!(matches!(
        one_error(&line(ED, &format!("{ATTRS} # phone"))),
        ErrorKind::MalformedAttribute(_)
    ));
}

#[test]
fn scope_is_never_guessed() {
    for s in [
        "Full",
        "admin",
        "all",
        "*",
        "readonly",
        "read_only",
        "input-only",
        "session:abc",
        "full,input",
        "\"full\"",
        // A per-session grant always names its base scope.
        &format!("session:{UUID}"),
        &format!("session:{UUID}:"),
        &format!("session:{UUID}:full"),
        &format!("session:{UUID}:input-only"),
        &format!("session:{UUID}:Input"),
        &format!("session:{UUID}:input:input"),
        &format!("session:{UUID}:read-only:x"),
        &format!("session:{UUID}::input"),
        &format!("\"session:{UUID}:input\""),
    ] {
        let input = line(ED, &format!("label=\"a\" scope={s} added=2026-12-04"));
        assert!(
            matches!(one_error(&input), ErrorKind::InvalidScope(_)),
            "{s}"
        );
    }
    assert!(matches!(
        one_error(&line(ED, r#"label="a" scope= added=2026-12-04"#)),
        ErrorKind::MalformedAttribute(_)
    ));
}

#[test]
fn dates() {
    for ok in [
        "2026-12-04",
        "2024-02-29",
        "2000-02-29",
        "0001-01-01",
        "9999-12-31",
    ] {
        let input = line(ED, &format!("label=\"a\" scope=full added={ok}"));
        assert_eq!(parse_str(&input).entries[0].added.to_string(), ok);
    }
    for bad in [
        "2026-13-01",
        "2026-00-10",
        "2026-12-00",
        "2026-12-32",
        "2026-02-29",
        "1900-02-29",
        "0000-01-01",
        "2026-1-01",
        "26-12-04",
        "2026/12/04",
        "2026-12-04T00:00",
        "+026-12-04",
        "２０２６-12-04",
    ] {
        let input = line(ED, &format!("label=\"a\" scope=full added={bad}"));
        assert!(
            matches!(one_error(&input), ErrorKind::InvalidDate(_)),
            "{bad}"
        );
    }
}

#[test]
fn labels() {
    let parse_label =
        |l: &str| parse_str(&line(ED, &format!("label={l} scope=full added=2026-12-04")));
    assert_eq!(
        parse_label(r#""Ana's \"work\" Mac \\ 2""#).entries[0].label,
        r#"Ana's "work" Mac \ 2"#
    );
    assert_eq!(
        parse_label("\"Téléphone 📱\"").entries[0].label,
        "Téléphone 📱"
    );
    assert_eq!(parse_label(&format!("\"{}\"", "é".repeat(64))).errors, []);
    for bad in [
        "Pixel",
        "\"\"",
        "\" lead\"",
        "\"trail \"",
        "\"bidi\u{202e}txt\"",
        "\"iso\u{2066}late\"",
        "\"line\u{2028}sep\"",
        &format!("\"{}\"", "a".repeat(65)),
    ] {
        assert!(
            matches!(parse_label(bad).errors[0].kind, ErrorKind::InvalidLabel(_)),
            "{bad:?}"
        );
    }
    for malformed in ["\"open", "\"a\\n\"", "\"a\"b", "\"a\\\"", "a\"b"] {
        let p = parse_label(malformed);
        assert!(
            matches!(p.errors[0].kind, ErrorKind::MalformedAttribute(_)),
            "{malformed:?}: {p:?}"
        );
    }
}

#[test]
fn very_long_lines() {
    let long_label = "a".repeat(MAX_LINE_LEN);
    let input = line(
        ED,
        &format!("label=\"{long_label}\" scope=full added=2026-12-04"),
    );
    assert!(matches!(one_error(&input), ErrorKind::LineTooLong { .. }));
    // A long comment is still a too-long line: nothing is skipped unchecked.
    let comment = format!("#{}", "x".repeat(MAX_LINE_LEN));
    assert!(matches!(one_error(&comment), ErrorKind::LineTooLong { .. }));
    // Exactly at the limit is fine, and the CR of CRLF doesn't count.
    let at_limit = format!("#{}\r\n", "x".repeat(MAX_LINE_LEN - 1));
    assert_eq!(parse_str(&at_limit), Parsed::default());
    // A megabyte with no newline doesn't take long or allocate much.
    let huge = vec![b'a'; 1 << 20];
    assert!(matches!(
        parse(&huge).errors[0].kind,
        ErrorKind::LineTooLong { len } if len == 1 << 20
    ));
}

#[test]
fn non_utf8() {
    let mut input = line(ED, ATTRS).into_bytes();
    input.push(b'\n');
    input.extend_from_slice(b"ssh-ed25519 \xff\xfe label=\"a\"\n");
    input.extend_from_slice(line(P256, ATTRS).as_bytes());
    let p = parse(&input);
    assert_eq!(p.entries.iter().map(|e| e.line).collect::<Vec<_>>(), [1, 3]);
    assert_eq!(
        p.errors,
        [ParseError {
            line: 2,
            kind: ErrorKind::InvalidUtf8
        }]
    );
    // Latin-1 inside a label.
    let mut bad_label = format!("{ED} label=\"").into_bytes();
    bad_label.extend_from_slice(b"caf\xe9\" scope=full added=2026-12-04");
    assert_eq!(parse(&bad_label).errors[0].kind, ErrorKind::InvalidUtf8);
}

#[test]
fn byte_order_mark() {
    let input = format!("\u{feff}{}", line(ED, ATTRS));
    assert_eq!(one_error(&input), ErrorKind::ByteOrderMark);
}

#[test]
fn duplicate_keys_load_neither_line() {
    let input = format!(
        "{}\n{}\n{}\n",
        line(ED, r#"label="old" scope=full added=2026-01-01"#),
        line(P256, ATTRS),
        line(ED, r#"label="new" scope=read-only added=2026-12-04"#),
    );
    let p = parse_str(&input);
    assert_eq!(p.entries.len(), 1);
    assert_eq!(p.entries[0].line, 2);
    assert_eq!(
        p.errors,
        [
            ParseError {
                line: 1,
                kind: ErrorKind::DuplicateKey { other_line: 3 }
            },
            ParseError {
                line: 3,
                kind: ErrorKind::DuplicateKey { other_line: 1 }
            },
        ]
    );
}

#[test]
fn duplicate_key_with_a_broken_line_still_loads_neither() {
    // Line 2 was meant to narrow the device but has a typo; line 1's wider
    // scope must not stay in force.
    let input = format!(
        "{}\n{}\n",
        line(ED, r#"label="a" scope=full added=2026-01-01"#),
        line(ED, r#"label="a" scope=read_only added=2026-12-04"#),
    );
    let p = parse_str(&input);
    assert_eq!(p.entries, []);
    assert_eq!(p.errors[0].kind, ErrorKind::DuplicateKey { other_line: 2 });
    assert!(matches!(p.errors[1].kind, ErrorKind::InvalidScope(_)));
}

/// Labels are display names; the key is the identity. Two devices may
/// share a label, and both load.
#[test]
fn two_entries_with_the_same_label_both_load() {
    let input = format!(
        "{}\n{}\n",
        line(ED, r#"label="Phone" scope=full added=2026-12-04"#),
        line(P256, r#"label="Phone" scope=read-only added=2026-12-05"#)
    );
    let entries = parse_str(&input).into_result().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| e.label == "Phone"));
    assert_eq!(entries[0].scope, Scope::Full);
    assert_eq!(entries[1].scope, Scope::ReadOnly);
}

#[test]
fn a_bare_session_scope_still_blocks_its_key() {
    let input = format!(
        "{}\n{}\n",
        line(ED, ATTRS),
        line(
            ED,
            &format!(r#"label="a" scope=session:{UUID} added=2026-12-04"#)
        ),
    );
    let p = parse_str(&input);
    assert_eq!(p.entries, []);
    assert_eq!(p.errors[0].kind, ErrorKind::DuplicateKey { other_line: 2 });
    assert!(matches!(p.errors[1].kind, ErrorKind::InvalidScope(_)));
}

fn push_attrs(handle: &str, key: &str) -> String {
    format!("{ATTRS} push-handle={handle} push-key={key}")
}

#[test]
fn push_registration() {
    let p = parse_str(&line(ED, &push_attrs(HANDLE, PUSH_KEY)));
    assert_eq!(p.errors, []);
    let e = &p.entries[0];
    let push = e.push.as_ref().unwrap();
    assert_eq!(
        push.handle.0,
        [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff
        ]
    );
    assert_eq!(push.handle.to_hex(), HANDLE);
    assert_eq!(push.key.to_base64(), PUSH_KEY);
    assert_eq!(push.key.0[..4], [0x85, 0x20, 0xf0, 0x09]);
    assert_eq!(e.to_line(), line(ED, &push_attrs(HANDLE, PUSH_KEY)));

    // Any order, among the other attributes.
    let p = parse_str(&line(
        ED,
        &format!(
            "push-key={PUSH_KEY} label=\"a\" push-handle={HANDLE} scope=input added=2026-12-04"
        ),
    ));
    assert_eq!(p.errors, []);
    assert_eq!(p.entries[0].push.as_ref().unwrap().handle.to_hex(), HANDLE);
}

#[test]
fn push_attributes_come_in_pairs() {
    assert_eq!(
        one_error(&line(ED, &format!("{ATTRS} push-handle={HANDLE}"))),
        ErrorKind::IncompletePush("push-key")
    );
    assert_eq!(
        one_error(&line(ED, &format!("{ATTRS} push-key={PUSH_KEY}"))),
        ErrorKind::IncompletePush("push-handle")
    );
    assert_eq!(
        one_error(&line(
            ED,
            &format!("{} push-handle={HANDLE}", push_attrs(HANDLE, PUSH_KEY))
        )),
        ErrorKind::DuplicateAttribute("push-handle")
    );
    assert_eq!(
        one_error(&line(
            ED,
            &format!("{} push-key={PUSH_KEY}", push_attrs(HANDLE, PUSH_KEY))
        )),
        ErrorKind::DuplicateAttribute("push-key")
    );
    // Only these two names; the opt-in kinds come later (#98).
    for name in ["push", "push-kinds", "push_handle", "pushkey"] {
        assert_eq!(
            one_error(&line(
                ED,
                &format!("{} {name}=x", push_attrs(HANDLE, PUSH_KEY))
            )),
            ErrorKind::UnknownAttribute(name.into()),
        );
    }
}

#[test]
fn push_handle_is_exactly_32_lowercase_hex_digits() {
    let upper = HANDLE.to_ascii_uppercase();
    let short = &HANDLE[..31];
    let long = format!("{HANDLE}0");
    let quoted = format!("\"{HANDLE}\"");
    let not_hex = format!("{}g", &HANDLE[..31]);
    let prefixed = format!("0x{}", &HANDLE[..30]);
    let non_ascii = format!("{}é", &HANDLE[..30]);
    for bad in [
        upper.as_str(),
        short,
        &long,
        &quoted,
        &not_hex,
        &prefixed,
        &non_ascii,
        "00112233-4455-6677-8899-aabbccddeeff",
    ] {
        assert_eq!(
            one_error(&line(ED, &push_attrs(bad, PUSH_KEY))),
            ErrorKind::InvalidPushHandle,
            "{bad}"
        );
    }
}

#[test]
fn push_key_is_canonical_base64_of_32_bytes() {
    // The last character carries 2 spare bits; `p` sets one of them.
    let spare_bits = PUSH_KEY.replace("mo=", "mp=");
    let unpadded = PUSH_KEY.trim_end_matches('=');
    let quoted = format!("\"{PUSH_KEY}\"");
    let url_safe = PUSH_KEY.replace('/', "_");
    let short = crate::base64::encode(&[1; 31]);
    let long = crate::base64::encode(&[1; 33]);
    for bad in [
        spare_bits.as_str(),
        unpadded,
        &quoted,
        &url_safe,
        &short,
        &long,
        "AAAA",
    ] {
        assert_eq!(
            one_error(&line(ED, &push_attrs(HANDLE, bad))),
            ErrorKind::InvalidPushKey,
            "{bad}"
        );
    }
}

#[test]
fn push_values_are_never_shown_in_full() {
    for attrs in [
        push_attrs(HANDLE, "AAAA"),
        push_attrs("nope", PUSH_KEY),
        format!("{ATTRS} push-handle={HANDLE}"),
        format!("{ATTRS} push-key={PUSH_KEY}"),
        format!("{} push-key={PUSH_KEY}", push_attrs(HANDLE, PUSH_KEY)),
    ] {
        let msg = parse_str(&line(ED, &attrs)).errors[0].to_string();
        assert!(!msg.contains(HANDLE) && !msg.contains(PUSH_KEY), "{msg}");
    }
    let e = &parse_str(&line(ED, &push_attrs(HANDLE, PUSH_KEY))).entries[0];
    let debug = format!("{e:?}");
    assert!(
        !debug.contains(HANDLE) && !debug.contains(PUSH_KEY),
        "{debug}"
    );
    assert!(debug.contains("00112233..."), "{debug}");
}

#[test]
fn errors_do_not_echo_control_characters_or_long_text() {
    let long = format!(
        "{ED} label=\"a\" scope={} added=2026-12-04",
        "x".repeat(500)
    );
    let p = parse_str(&long);
    assert!(matches!(p.errors[0].kind, ErrorKind::InvalidScope(_)));
    let msg = p.errors[0].to_string();
    assert!(msg.len() < 200, "{msg}");

    let ctrl = format!("{ED} label=\"a\" scope=bad\u{1b}[31m added=2026-12-04");
    let msg = parse_str(&ctrl).errors[0].to_string();
    assert!(!msg.chars().any(char::is_control), "{msg:?}");

    let bidi = format!("{ED} label=\"a\" scope=bad\u{202e}txt added=2026-12-04");
    let p = parse_str(&bidi);
    assert!(matches!(p.errors[0].kind, ErrorKind::InvalidScope(_)));
    let msg = p.errors[0].to_string();
    assert!(!msg.contains('\u{202e}'), "{msg:?}");
}

#[test]
fn label_type_refuses_what_the_parser_refuses() {
    // A newline would end the line early in `to_line` and inject another.
    let injection = format!("x\n{ED} label=\"pwn\" scope=full added=2026-12-04\ny");
    for bad in [
        injection.as_str(),
        "",
        " a",
        "a ",
        "a\rb",
        "a\tb",
        "a\u{202e}b",
        "a\u{2028}b",
        &"a".repeat(65),
    ] {
        assert!(Label::new(bad).is_err(), "{bad:?}");
    }
    assert_eq!(Label::new("Pixel 9").unwrap(), "Pixel 9");
}

/// A key on a line rejected for any reason, even before its key is
/// parsed, still keeps an older line for the same key from loading.
#[test]
fn a_rejected_line_blocks_its_key_whatever_the_reason() {
    let wide = line(ED, r#"label="a" scope=full added=2026-01-01"#);
    let narrow = line(ED, r#"label="a" scope=read-only added=2026-12-04"#);
    let breakers: Vec<Vec<u8>> = vec![
        // Latin-1 in the label: InvalidUtf8.
        format!("{ED} label=\"caf")
            .into_bytes()
            .into_iter()
            .chain(*b"\xe9\" scope=read-only added=2026-12-04")
            .collect(),
        // A stray CR: ControlCharacter.
        format!("{narrow}\r\r").into_bytes(),
        format!("{ED}\rlabel=\"a\" scope=read-only added=2026-12-04").into_bytes(),
        // A BOM: ByteOrderMark.
        format!("\u{feff}{narrow}").into_bytes(),
        // Too long.
        format!("{narrow} {}", "x".repeat(MAX_LINE_LEN)).into_bytes(),
        // OpenSSH options.
        format!("restrict {narrow}").into_bytes(),
        format!("from=\"10.0.0.1\",no-pty {narrow}").into_bytes(),
        // Tabs and several spaces after the type.
        format!(
            "{} \t {} scope=bogus",
            ED.split_once(' ').unwrap().0,
            ED.split_once(' ').unwrap().1
        )
        .into_bytes(),
    ];
    for broken in breakers {
        let mut input = wide.clone().into_bytes();
        input.push(b'\n');
        input.extend_from_slice(&broken);
        let p = parse(&input);
        assert_eq!(p.entries, [], "{:?}", String::from_utf8_lossy(&broken));
        assert_eq!(p.errors[0].kind, ErrorKind::DuplicateKey { other_line: 2 });
        assert_eq!(p.errors[1].line, 2);
    }
}

#[test]
fn a_comment_naming_a_key_blocks_nothing() {
    let input = format!(
        "# was: {narrow}\n{wide}\n",
        narrow = line(ED, ATTRS),
        wide = line(ED, ATTRS)
    );
    assert_eq!(parse_str(&input).into_result().unwrap().len(), 1);
}

#[test]
fn errors_name_their_line() {
    let input = format!(
        "# ok\n{}\nbogus\n\n{}x\n",
        line(ED, ATTRS),
        line(P256, ATTRS)
    );
    let p = parse_str(&input);
    assert_eq!(p.entries.len(), 1);
    assert_eq!(p.errors.iter().map(|e| e.line).collect::<Vec<_>>(), [3, 5]);
    assert!(p.errors[0].to_string().starts_with("line 3: "));
}

// ---- Property tests: no panics, nothing skipped, round trips ----

/// The lines of `input` that the parser must account for: every line that
/// isn't blank or a comment.
fn content_lines(input: &[u8]) -> Vec<usize> {
    input
        .split(|&b| b == b'\n')
        .enumerate()
        .filter(|(_, raw)| {
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            let t = raw
                .iter()
                .position(|&b| b != b' ' && b != b'\t')
                .map(|i| &raw[i..]);
            !matches!(t, None | Some([b'#', ..]))
        })
        .map(|(i, _)| i + 1)
        .collect()
}

/// What must hold for any input.
fn check_invariants(input: &[u8], p: &Parsed) {
    let total = input.split(|&b| b == b'\n').count();
    let mut seen = std::collections::BTreeSet::new();
    for line in p
        .entries
        .iter()
        .map(|e| e.line)
        .chain(p.errors.iter().map(|e| e.line))
    {
        assert!((1..=total).contains(&line), "line {line} of {total}");
        assert!(seen.insert(line), "line {line} reported twice");
    }
    for line in content_lines(input) {
        assert!(seen.contains(&line), "line {line} skipped silently");
    }
    assert!(p.errors.windows(2).all(|w| w[0].line < w[1].line));
    assert!(p.entries.windows(2).all(|w| w[0].line < w[1].line));
    for e in &p.entries {
        // Each entry re-parses to itself.
        let again = parse_str(&e.to_line()).into_result().unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(
            Entry {
                line: e.line,
                ..again[0].clone()
            },
            *e
        );
        // No two entries share a key.
        assert_eq!(p.entries.iter().filter(|o| o.key == e.key).count(), 1);
    }
    for err in &p.errors {
        let _ = err.to_string();
    }
}

fn arb_key() -> impl Strategy<Value = PublicKey> {
    prop_oneof![
        any::<[u8; 32]>().prop_map(PublicKey::Ed25519),
        // A P-256 key must be a curve point, so derive it from a scalar.
        any::<[u8; 32]>().prop_filter_map("not a P-256 scalar", |d| {
            crate::SigningKey::from_secret_bytes(crate::KeyAlgorithm::P256, &d)
                .ok()
                .map(|k| k.public_key().clone())
        }),
    ]
}

fn arb_scope() -> impl Strategy<Value = Scope> {
    prop_oneof![
        Just(Scope::Full),
        Just(Scope::Input),
        Just(Scope::ReadOnly),
        any::<[u8; 16]>().prop_map(|u| Scope::Session {
            id: SessionUuid(u),
            base: SessionBase::ReadOnly
        }),
        any::<[u8; 16]>().prop_map(|u| Scope::Session {
            id: SessionUuid(u),
            base: SessionBase::Input
        }),
    ]
}

fn arb_push() -> impl Strategy<Value = Option<PushRegistration>> {
    proptest::option::of((any::<[u8; 16]>(), any::<[u8; 32]>()).prop_map(|(h, k)| {
        PushRegistration {
            handle: PushHandle(h),
            key: PushKey(k),
        }
    }))
}

fn arb_label() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9 '\"\\\\é📱-]{1,64}".prop_filter("valid label", |l| Label::new(l.as_str()).is_ok())
}

fn arb_entry() -> impl Strategy<Value = Entry> {
    (
        arb_key(),
        arb_label(),
        arb_scope(),
        1u16..=9999,
        1u8..=12,
        1u8..=28,
        arb_push(),
    )
        .prop_map(|(key, label, scope, y, m, d, push)| Entry {
            key,
            label: Label::new(label).unwrap(),
            scope,
            added: Date::new(y, m, d).unwrap(),
            push,
            line: 1,
        })
}

/// A valid file of a few lines, for mutation.
fn arb_file() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(
        prop_oneof![
            3 => arb_entry().prop_map(|e| e.to_line()),
            1 => Just("# comment".to_owned()),
            1 => Just(String::new()),
        ],
        0..6,
    )
    .prop_map(|lines| lines.join("\n").into_bytes())
}

#[derive(Clone, Debug)]
enum Mutation {
    Flip(usize, u8),
    Insert(usize, u8),
    Remove(usize),
    Duplicate(usize, usize),
}

fn apply(input: &mut Vec<u8>, m: &Mutation) {
    if input.is_empty() {
        return;
    }
    match *m {
        Mutation::Flip(i, mask) => {
            let i = i % input.len();
            input[i] ^= mask;
        }
        Mutation::Insert(i, b) => input.insert(i % (input.len() + 1), b),
        Mutation::Remove(i) => {
            input.remove(i % input.len());
        }
        Mutation::Duplicate(i, n) => {
            let i = i % input.len();
            let end = (i + n % 64).min(input.len());
            let chunk = input[i..end].to_vec();
            input.splice(i..i, chunk);
        }
    }
}

fn arb_mutation() -> impl Strategy<Value = Mutation> {
    prop_oneof![
        (any::<usize>(), 1u8..).prop_map(|(i, m)| Mutation::Flip(i, m)),
        (
            any::<usize>(),
            prop_oneof![any::<u8>(), Just(b'\n'), Just(b'"'), Just(b' '), Just(b'=')]
        )
            .prop_map(|(i, b)| Mutation::Insert(i, b)),
        any::<usize>().prop_map(Mutation::Remove),
        (any::<usize>(), any::<usize>()).prop_map(|(i, n)| Mutation::Duplicate(i, n)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn arbitrary_bytes(input in proptest::collection::vec(any::<u8>(), 0..512)) {
        check_invariants(&input, &parse(&input));
    }

    #[test]
    fn arbitrary_text_from_the_format_alphabet(
        input in r#"[a-z0-9A-Z+/=:"\\# \t\r\n.-]{0,300}"#
    ) {
        check_invariants(input.as_bytes(), &parse_str(&input));
    }

    #[test]
    fn mutated_valid_files(
        file in arb_file(),
        mutations in proptest::collection::vec(arb_mutation(), 1..6),
    ) {
        let mut input = file;
        for m in &mutations {
            apply(&mut input, m);
        }
        check_invariants(&input, &parse(&input));
    }

    #[test]
    fn entries_round_trip(entry in arb_entry()) {
        let parsed = parse_str(&entry.to_line()).into_result().unwrap();
        prop_assert_eq!(parsed, vec![entry]);
    }

    /// One changed byte in a read-only line never yields a wider scope:
    /// the line either still parses read-only or is rejected.
    #[test]
    fn one_byte_never_widens_read_only(
        mut entry in arb_entry(),
        at in any::<usize>(),
        to in any::<u8>(),
    ) {
        entry.scope = Scope::ReadOnly;
        let mut bytes = entry.to_line().into_bytes();
        let at = at % bytes.len();
        bytes[at] = to;
        for e in parse(&bytes).entries {
            prop_assert_eq!(e.scope, Scope::ReadOnly);
        }
    }

    /// The same for a read-only session grant: one changed byte never
    /// gives it input.
    #[test]
    fn one_byte_never_widens_a_read_only_session(
        mut entry in arb_entry(),
        id in any::<[u8; 16]>(),
        at in any::<usize>(),
        to in any::<u8>(),
    ) {
        entry.scope = Scope::Session { id: SessionUuid(id), base: SessionBase::ReadOnly };
        let mut bytes = entry.to_line().into_bytes();
        let at = at % bytes.len();
        bytes[at] = to;
        for e in parse(&bytes).entries {
            prop_assert!(
                matches!(e.scope, Scope::Session { base: SessionBase::ReadOnly, .. }),
                "{:?}", e.scope
            );
        }
    }

    /// Two copies of a key, anywhere in a file, never load.
    #[test]
    fn duplicated_keys_never_load(
        a in arb_entry(),
        mut b in arb_entry(),
        others in proptest::collection::vec(arb_entry(), 0..4),
    ) {
        b.key = a.key.clone();
        let mut lines: Vec<String> = others.iter().map(Entry::to_line).collect();
        lines.insert(0, a.to_line());
        lines.push(b.to_line());
        let p = parse_str(&lines.join("\n"));
        prop_assert!(p.entries.iter().all(|e| e.key != a.key));
    }
}

#[test]
fn dates_from_unix_days() {
    let d = |n| Date::from_unix_days(n).map(|d| d.to_string());
    assert_eq!(d(0).as_deref(), Some("1970-01-01"));
    assert_eq!(d(-1).as_deref(), Some("1969-12-31"));
    assert_eq!(d(11_016).as_deref(), Some("2000-02-29"));
    assert_eq!(d(20_812).as_deref(), Some("2026-12-25"));
    assert_eq!(d(2_932_896).as_deref(), Some("9999-12-31"));
    assert_eq!(d(2_932_897), None);
    assert_eq!(d(-719_162).as_deref(), Some("0001-01-01"));
    assert_eq!(d(-719_163), None);
    assert_eq!(d(i64::MAX), None);
    assert_eq!(d(i64::MIN), None);
}
