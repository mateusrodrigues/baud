//! Random input never panics the parser or the table, and the table's
//! bounds hold whatever programs send. Runs on stable (proptest), so CI
//! runs it on every target; `cargo fuzz` can go further.

use baud_osc::status::{
    MAX_RECORDS, MAX_SEQUENCE_LEN, Message, ProgressReport, StatusTable, Terminator, parse_body,
    parse_osc,
};
use proptest::prelude::*;

/// Bytes biased toward what the parser cares about, so random input gets
/// past the tokenizer often.
fn body() -> impl Strategy<Value = Vec<u8>> {
    let token = prop_oneof![
        Just(b"state=".to_vec()),
        Just(b"id=".to_vec()),
        Just(b"msg=".to_vec()),
        Just(b"title=".to_vec()),
        Just(b"app=".to_vec()),
        Just(b"kind=".to_vec()),
        Just(b"progress=".to_vec()),
        Just(b"idle".to_vec()),
        Just(b"working".to_vec()),
        Just(b"blocked".to_vec()),
        Just(b"done".to_vec()),
        Just(b"error".to_vec()),
        Just(b"clear".to_vec()),
        Just(b"permission".to_vec()),
        Just(b":".to_vec()),
        Just(b"/".to_vec()),
        Just(b"=".to_vec()),
        Just(b"?".to_vec()),
        Just(b" ".to_vec()),
        "[a-c]{1,3}".prop_map(String::into_bytes),
        "[A-Za-z0-9+/]{0,8}={0,3}".prop_map(String::into_bytes),
        "[0-9]{1,4}".prop_map(String::into_bytes),
        prop::collection::vec(any::<u8>(), 0..6),
    ];
    prop::collection::vec(token, 0..24).prop_map(|t| t.concat())
}

fn terminator() -> impl Strategy<Value = Terminator> {
    prop_oneof![Just(Terminator::Bel), Just(Terminator::St)]
}

#[derive(Clone)]
enum Op {
    Report(Vec<u8>),
    Progress(ProgressReport),
    Prompt,
    Exit,
    Viewed,
    Reset,
}

impl std::fmt::Debug for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Op::Report(b) => write!(f, "Report({:?})", String::from_utf8_lossy(b)),
            Op::Progress(p) => write!(f, "Progress({p:?})"),
            Op::Prompt => f.write_str("Prompt"),
            Op::Exit => f.write_str("Exit"),
            Op::Viewed => f.write_str("Viewed"),
            Op::Reset => f.write_str("Reset"),
        }
    }
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => body().prop_map(Op::Report),
        // Many distinct ids, to push the table against its cap.
        4 => (0u16..600, 0u8..5).prop_map(|(n, s)| {
            let state = ["idle", "working", "done", "blocked", "error"][usize::from(s)];
            Op::Report(format!("state={state}:id=p{}/q{n}", n % 7).into_bytes())
        }),
        1 => prop_oneof![
            Just(ProgressReport::Remove),
            Just(ProgressReport::Error),
            any::<Option<u8>>().prop_map(ProgressReport::Working),
        ]
        .prop_map(Op::Progress),
        1 => Just(Op::Prompt),
        1 => Just(Op::Exit),
        1 => Just(Op::Viewed),
        1 => Just(Op::Reset),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2048, ..ProptestConfig::default() })]

    #[test]
    fn any_bytes_parse_without_panicking(
        data in prop::collection::vec(any::<u8>(), 0..5000),
        t in terminator(),
    ) {
        let _ = parse_osc(&data, t);
        let _ = parse_body(&data);
    }

    #[test]
    fn structured_bodies_parse_without_panicking(b in body(), t in terminator()) {
        let mut data = b"7501;".to_vec();
        data.extend_from_slice(&b);
        if let Ok(Message::Report(r)) = parse_osc(&data, t) {
            // What was accepted is within bounds.
            prop_assert!(r.id.as_str().len() <= 128);
            prop_assert!(r.msg.as_ref().is_none_or(|m| m.len() <= 2048));
            prop_assert!(r.title.as_ref().is_none_or(|m| m.len() <= 192));
            prop_assert!(r.progress.is_none_or(|p| p <= 100));
            for s in [&r.msg, &r.title].into_iter().flatten() {
                prop_assert!(!s.chars().any(char::is_control));
            }
        }
        prop_assert!(data.len() + 2 + t.size() <= MAX_SEQUENCE_LEN || parse_osc(&data, t).is_err());
    }
}

proptest! {
    // Each case is hundreds of operations against a full table.
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    #[test]
    fn the_table_stays_bounded(ops in prop::collection::vec(op(), 0..600)) {
        let mut table = StatusTable::new();
        for op in ops {
            let changes = match op {
                Op::Report(b) => match parse_body(&b) {
                    Ok(Message::Report(r)) => table.apply(r),
                    _ => Vec::new(),
                },
                Op::Progress(p) => table.apply_progress(p),
                Op::Prompt => table.prompt(),
                Op::Exit => table.process_exited(),
                Op::Viewed => table.viewed(),
                Op::Reset => table.reset(),
            };
            prop_assert!(table.len() <= MAX_RECORDS);
            // Every change is reflected in the table.
            let last: std::collections::HashMap<_, _> =
                changes.iter().map(|c| (&c.id, c.record.as_ref())).collect();
            for (id, record) in last {
                prop_assert_eq!(table.get(id), record);
            }
            prop_assert_eq!(
                table.rolled_up(),
                baud_osc::status::roll_up(table.iter().map(|(_, r)| r.state))
            );
        }
    }
}

/// Bytes biased toward OSC 7, 52 and 9;4 bodies.
fn other_body() -> impl Strategy<Value = Vec<u8>> {
    let token = prop_oneof![
        Just(b"7;".to_vec()),
        Just(b"52;".to_vec()),
        Just(b"9;4;".to_vec()),
        Just(b"file://".to_vec()),
        Just(b"/".to_vec()),
        Just(b"%".to_vec()),
        Just(b";".to_vec()),
        Just(b"?".to_vec()),
        "[cpsq0-9]{0,3}".prop_map(String::into_bytes),
        "[0-9a-fA-F%]{0,4}".prop_map(String::into_bytes),
        "[A-Za-z0-9+/]{0,8}={0,3}".prop_map(String::into_bytes),
        prop::collection::vec(any::<u8>(), 0..6),
    ];
    prop::collection::vec(token, 0..16).prop_map(|t| t.concat())
}

proptest! {
    #[test]
    fn the_other_parsers_never_panic(body in other_body()) {
        use baud_osc::clipboard::{self, ClipboardOp};
        use baud_osc::cwd;
        use baud_osc::status::parse_progress;

        if let Some(ProgressReport::Working(Some(p))) = parse_progress(&body) {
            prop_assert!(p <= 100);
        }
        if let Some(r) = cwd::parse(&body) {
            prop_assert_eq!(r.path.first(), Some(&b'/'));
            prop_assert!(r.path.len() <= cwd::MAX_PATH_LEN);
            prop_assert!(!r.path.iter().any(|&b| b < 0x20 || b == 0x7f));
            prop_assert!(r.host.len() <= cwd::MAX_HOST_LEN);
        }
        if let Some(ClipboardOp::Write { selections, data }) = clipboard::parse(&body) {
            prop_assert!(selections.clipboard || selections.primary);
            prop_assert!(data.len() <= body.len());
            let again = format!("52;c;{}", clipboard::encode(&data));
            match clipboard::parse(again.as_bytes()) {
                Some(ClipboardOp::Write { data: d, .. }) => prop_assert_eq!(d, data),
                other => prop_assert!(false, "{:?}", other),
            }
        }
    }
}
