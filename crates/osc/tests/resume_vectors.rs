//! Runs the OSC 7577 conformance vectors in `spec/vectors/osc-7577.json`
//! against the parser and the resume table, once with each terminator.
//! The format is described in `spec/osc-7577.md`.

use std::collections::BTreeSet;
use std::path::PathBuf;

use baud_osc::Terminator;
use baud_osc::resume::{
    Applied, Ignored, Invalid, Owner, OwnerCheck, OwnerInfo, PathStyle, ResumeTable, Token,
    parse_osc_as,
};
use serde_json::{Map, Value};

const VECTORS: &str = include_str!("../../../spec/vectors/osc-7577.json");

/// Every owner a vector names started at this time, so `(pid, START)` is
/// its identity.
const START: u64 = 1;
const UID: u32 = 1000;

struct Ctx {
    token: Token,
    clock: u64,
}

#[test]
fn conformance_vectors() {
    let doc: Value = serde_json::from_str(VECTORS).expect("vectors are JSON");
    let ctx = Ctx {
        token: Token::new(doc["token"].as_str().unwrap()).expect("valid token"),
        clock: doc["clock"].as_u64().unwrap(),
    };
    let mut ids = BTreeSet::new();
    for case in doc["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        assert!(ids.insert(id), "duplicate case {id}");
        if case.get("runs_in").is_some() {
            assert!(case.get("steps").is_none(), "{id}: runs_in with steps");
            continue;
        }
        for paths in path_styles(id, case) {
            for t in [Terminator::Bel, Terminator::St] {
                run(&ctx, id, t, paths, case);
            }
        }
    }
    // Every numbered case in the implementation note is here.
    for n in 1..=4 {
        assert!(ids.contains(format!("V{n}").as_str()), "V{n} missing");
    }
    for n in 1..=33 {
        assert!(ids.contains(format!("R{n}").as_str()), "R{n} missing");
    }
}

/// The platforms' path rules a case runs under: its `paths`, Unix's when
/// it has none.
fn path_styles(id: &str, case: &Value) -> Vec<PathStyle> {
    let Some(paths) = case.get("paths") else {
        return vec![PathStyle::Unix];
    };
    let styles: Vec<_> = paths
        .as_array()
        .unwrap_or_else(|| panic!("{id}: paths is a list"))
        .iter()
        .map(|p| match p.as_str() {
            Some("unix") => PathStyle::Unix,
            Some("windows") => PathStyle::Windows,
            _ => panic!("{id}: unknown paths {p}"),
        })
        .collect();
    assert!(!styles.is_empty(), "{id}: empty paths");
    styles
}

fn run(ctx: &Ctx, case: &str, t: Terminator, paths: PathStyle, v: &Value) {
    let mut table = ResumeTable::new();
    for (i, step) in v["steps"].as_array().unwrap().iter().enumerate() {
        let at = format!("{case} step {i} ({t:?}, {paths:?})");
        if let Some(body) = step.get("body") {
            report(ctx, &mut table, step, body, t, paths, &at);
        } else if let Some(e) = step.get("event") {
            match e.as_str().unwrap() {
                "owner_exit" => {
                    let pid = i32::try_from(step["pid"].as_i64().unwrap()).unwrap();
                    drop(table.owner_exited(Owner {
                        pid,
                        start_time: START,
                    }));
                }
                "close" => drop(table.close()),
                other => panic!("{at}: unknown event {other}"),
            }
        } else {
            panic!("{at}: unknown step {step}");
        }
        if let Some(expect) = step.get("expect") {
            check(&table, expect, &at);
        }
    }
    if let Some(expect) = v.get("expect") {
        check(&table, expect, &format!("{case} ({t:?}, {paths:?})"));
    }
}

fn report(
    ctx: &Ctx,
    table: &mut ResumeTable,
    step: &Value,
    body: &Value,
    t: Terminator,
    paths: PathStyle,
    at: &str,
) {
    let data = sequence(ctx, step, body, t, at);
    let want = step["result"].as_str().unwrap();
    let reason = step.get("reason").and_then(Value::as_str);
    let before: Vec<_> = table.iter().cloned().collect();
    let applied = match parse_osc_as(&data, t, &ctx.token, ctx.clock, paths) {
        Err(e) => Applied::Ignored(e),
        Ok(auth) => {
            let owner = auth.pid.map(|pid| owner(step, pid));
            table.apply(auth, owner, ctx.clock)
        }
    };
    match (&applied, want) {
        (Applied::Accepted(_), "accepted") => {}
        (Applied::Rejected { reason: r, .. }, "rejected") => {
            if let Some(want) = reason {
                assert_eq!(invalid_name(*r), want, "{at}: reason");
            }
        }
        (Applied::Ignored(r), "ignored") => {
            if let Some(want) = reason {
                assert_eq!(ignored_name(*r), want, "{at}: reason");
            }
            let after: Vec<_> = table.iter().cloned().collect();
            assert_eq!(before, after, "{at}: an ignored report changed the table");
        }
        (got, want) => panic!("{at}: want {want}, got {got:?}"),
    }
    // Every change is reflected in the table.
    for c in applied.changes() {
        assert_eq!(table.get(&c.owner), c.record.as_ref(), "{at}: change");
    }
}

/// What the server would find for `pid`: by default a valid owner, the
/// PTY's first process, in `/home/user`.
fn owner(step: &Value, pid: i32) -> OwnerCheck {
    let owner = Owner {
        pid,
        start_time: START,
    };
    match step.get("owner").and_then(Value::as_str).unwrap_or("valid") {
        "valid" => OwnerCheck::Valid(OwnerInfo {
            owner,
            uid: UID,
            ancestors: vec![Owner {
                pid: 1,
                start_time: 0,
            }],
            cwd: Some(PathBuf::from("/home/user")),
            first_on_pty: true,
        }),
        "other_pty" | "other_uid" => OwnerCheck::Invalid(Some(owner)),
        "dead" => OwnerCheck::Invalid(None),
        other => panic!("unknown owner {other}"),
    }
}

/// `7577;` and the body with `{T}`, `{T+n}` and `{T-n}` replaced by the
/// clock, signed as the step says, padded with an unknown key (before
/// signing) to `pad_to` bytes for the whole sequence.
fn sequence(ctx: &Ctx, step: &Value, body: &Value, t: Terminator, at: &str) -> Vec<u8> {
    let mut body = match body {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().map(part).collect(),
        other => panic!("{at}: bad body {other}"),
    };
    body = clock(&body, ctx.clock);
    let mac = step.get("mac").and_then(Value::as_str);
    if let Some(n) = step.get("pad_to") {
        let n = usize::try_from(n.as_u64().unwrap()).unwrap();
        // ESC ] 7577; body :pad= … :mac= <64> terminator
        let fixed = 2 + 5 + body.len() + 5 + 5 + 64 + t.size();
        assert!(mac == Some("sign") && n >= fixed, "{at}: bad pad_to");
        body.push_str(":pad=");
        body.push_str(&"a".repeat(n - fixed));
    }
    let signed = match mac {
        None => body,
        Some("sign") => format!("{body}:mac={}", ctx.token.mac_hex(body.as_bytes())),
        Some("front") => format!("mac={}:{body}", ctx.token.mac_hex(body.as_bytes())),
        Some("other_token") => {
            let other = Token::new("another-token-entirely").unwrap();
            format!("{body}:mac={}", other.mac_hex(body.as_bytes()))
        }
        Some(other) => panic!("{at}: unknown mac {other}"),
    };
    let data = format!("7577;{signed}").into_bytes();
    if let Some(n) = step.get("pad_to") {
        assert_eq!(
            data.len() + 2 + t.size(),
            n.as_u64().unwrap() as usize,
            "{at}"
        );
    }
    data
}

fn part(p: &Value) -> String {
    if let Some(s) = p.as_str() {
        return s.to_owned();
    }
    let r = &p["repeat"];
    r[0].as_str()
        .unwrap()
        .repeat(usize::try_from(r[1].as_u64().unwrap()).unwrap())
}

/// Replaces `{T}`, `{T+n}` and `{T-n}`.
fn clock(s: &str, now: u64) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("{T") {
        out.push_str(&rest[..i]);
        let end = rest[i..].find('}').unwrap() + i;
        let expr = &rest[i + 2..end];
        let t = match expr.split_at_checked(1) {
            None => now,
            Some(("+", n)) => now + n.parse::<u64>().unwrap(),
            Some(("-", n)) => now - n.parse::<u64>().unwrap(),
            _ => panic!("bad clock expression {expr}"),
        };
        out.push_str(&t.to_string());
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

fn check(table: &ResumeTable, expect: &Value, at: &str) {
    if let Some(records) = expect.get("records") {
        let want: Map<String, Value> = records.as_object().unwrap().clone();
        assert_eq!(table.len(), want.len(), "{at}: record count");
        for (pid, rec) in &want {
            let owner = Owner {
                pid: pid.parse().unwrap(),
                start_time: START,
            };
            let got = table
                .get(&owner)
                .unwrap_or_else(|| panic!("{at}: no record for {pid}"));
            let argv: Vec<&str> = rec["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap())
                .collect();
            assert_eq!(got.argv, argv, "{at}: argv of {pid}");
            if let Some(cwd) = rec.get("cwd") {
                assert_eq!(
                    got.cwd.as_deref().and_then(|c| c.to_str()),
                    cwd.as_str(),
                    "{at}: cwd of {pid}"
                );
            }
            if let Some(src) = rec.get("cwd_source") {
                assert_eq!(
                    got.cwd_source.map(|s| s.as_str()),
                    src.as_str(),
                    "{at}: cwd_source of {pid}"
                );
            }
            assert_eq!(got.uid, UID, "{at}");
            assert!(!got.attempted, "{at}");
        }
    }
    if let Some(n) = expect.get("len") {
        assert_eq!(table.len() as u64, n.as_u64().unwrap(), "{at}: len");
    }
}

fn ignored_name(r: Ignored) -> &'static str {
    match r {
        Ignored::NotResume => "not_resume",
        Ignored::TooLong => "too_long",
        Ignored::Query => "query",
        Ignored::NoMac => "no_mac",
        Ignored::BadMac => "bad_mac",
        Ignored::NoTime => "no_time",
        Ignored::BadTime => "bad_time",
        Ignored::OutsideWindow => "outside_window",
        Ignored::Replayed => "replayed",
        Ignored::TableFull => "table_full",
        _ => "other",
    }
}

fn invalid_name(r: Invalid) -> &'static str {
    match r {
        Invalid::Malformed => "malformed",
        Invalid::RepeatedKey => "repeated_key",
        Invalid::NoPid => "no_pid",
        Invalid::BadPid => "bad_pid",
        Invalid::ArgvAndClear => "argv_and_clear",
        Invalid::NoArgv => "no_argv",
        Invalid::BadClear => "bad_clear",
        Invalid::TooManyArgs => "too_many_args",
        Invalid::BadText => "bad_text",
        Invalid::BadProgram => "bad_program",
        Invalid::RelativeCwd => "relative_cwd",
        Invalid::UnknownNeed => "unknown_need",
        Invalid::NoOwner => "no_owner",
        _ => "other",
    }
}
