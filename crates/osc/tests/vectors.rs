//! Runs the OSC 7501 conformance vectors in `spec/vectors/osc-7501.json`
//! against the parser and the status table, once with each terminator.
//! The format is described in `spec/osc-7501.md`.

use std::collections::BTreeSet;

use baud_osc::status::{
    IdPath, Message, ProgressReport, SUPPORT_REPLY, StatusRecord, StatusTable, Terminator,
    parse_osc,
};
use serde_json::{Map, Value};

const VECTORS: &str = include_str!("../../../spec/vectors/osc-7501.json");

#[test]
fn conformance_vectors() {
    let doc: Value = serde_json::from_str(VECTORS).expect("vectors are JSON");
    assert_eq!(
        doc["support_reply"].as_str().unwrap().as_bytes(),
        SUPPORT_REPLY,
        "support reply"
    );
    let cases = doc["cases"].as_array().unwrap();
    let mut ids = BTreeSet::new();
    for case in cases {
        let id = case["id"].as_str().unwrap();
        assert!(ids.insert(id), "duplicate case {id}");
        for t in [Terminator::Bel, Terminator::St] {
            run(id, t, case);
        }
    }
    // Every numbered case in the implementation note is here.
    for n in 1..=25 {
        assert!(ids.contains(format!("S{n}").as_str()), "S{n} missing");
    }
}

fn run(case: &str, t: Terminator, v: &Value) {
    let mut table = StatusTable::new();
    for (i, step) in v["steps"].as_array().unwrap().iter().enumerate() {
        let at = format!("{case} step {i} ({t:?})");
        if let Some(body) = step.get("report") {
            let data = sequence(body, step.get("pad_to"), t);
            report(&mut table, &data, t, step["result"].as_str().unwrap(), &at);
        } else if let Some(r) = step.get("reports") {
            let template = r["body"].as_str().unwrap();
            for n in 0..r["count"].as_u64().unwrap() {
                let body = Value::from(template.replace("{i}", &n.to_string()));
                let data = sequence(&body, None, t);
                report(&mut table, &data, t, "accepted", &at);
            }
        } else if let Some(e) = step.get("event") {
            match e.as_str().unwrap() {
                "prompt" => drop(table.prompt()),
                "process_exit" => drop(table.process_exited()),
                "viewed" => drop(table.viewed()),
                "ris" => drop(table.reset()),
                // Don't touch status records: nothing to call.
                "alt_screen" | "decstr" => {}
                other => panic!("{at}: unknown event {other}"),
            }
        } else if let Some(p) = step.get("progress94") {
            let p = match p.as_str().unwrap() {
                "working" => ProgressReport::Working(
                    step.get("value")
                        .map(|v| u8::try_from(v.as_u64().unwrap()).unwrap()),
                ),
                "error" => ProgressReport::Error,
                "remove" => ProgressReport::Remove,
                other => panic!("{at}: unknown progress94 {other}"),
            };
            table.apply_progress(p);
        } else {
            panic!("{at}: unknown step {step}");
        }
        if let Some(expect) = step.get("expect") {
            check(&table, expect, &at);
        }
    }
    if let Some(expect) = v.get("expect") {
        check(&table, expect, &format!("{case} ({t:?})"));
    }
}

fn report(table: &mut StatusTable, data: &[u8], t: Terminator, result: &str, at: &str) {
    let before: Vec<_> = table.iter().map(|(i, r)| (i.clone(), r.clone())).collect();
    match (parse_osc(data, t), result) {
        (Ok(Message::Report(r)), "accepted") => drop(table.apply(r)),
        (Ok(Message::Query), "query") | (Err(_), "ignored") => {
            let after: Vec<_> = table.iter().map(|(i, r)| (i.clone(), r.clone())).collect();
            assert_eq!(before, after, "{at}");
        }
        (got, want) => panic!("{at}: want {want}, got {got:?}"),
    }
}

/// `7501;` and the body, padded so the whole sequence (`ESC ]`, this, the
/// terminator) is `pad_to` bytes.
fn sequence(body: &Value, pad_to: Option<&Value>, t: Terminator) -> Vec<u8> {
    let mut data = b"7501;".to_vec();
    match body {
        Value::String(s) => data.extend_from_slice(s.as_bytes()),
        Value::Array(parts) => parts.iter().for_each(|p| data.extend(part(p))),
        other => panic!("bad body {other}"),
    }
    if let Some(n) = pad_to {
        let n = usize::try_from(n.as_u64().unwrap()).unwrap() - 2 - t.size();
        assert!(n >= data.len(), "pad_to is shorter than the body");
        data.resize(n, b'a');
    }
    data
}

fn part(p: &Value) -> Vec<u8> {
    if let Some(s) = p.as_str() {
        return s.as_bytes().to_vec();
    }
    let obj = p.as_object().unwrap();
    let (key, arg) = obj.iter().next().unwrap();
    let repeat = |a: &Value| {
        let s = a[0].as_str().unwrap();
        s.repeat(usize::try_from(a[1].as_u64().unwrap()).unwrap())
            .into_bytes()
    };
    match key.as_str() {
        "repeat" => repeat(arg),
        "b64" => b64(arg.as_str().unwrap().as_bytes()),
        "b64_repeat" => b64(&repeat(arg)),
        "b64_hex" => b64(&hex(arg.as_str().unwrap())),
        other => panic!("unknown part {other}"),
    }
}

fn check(table: &StatusTable, expect: &Value, at: &str) {
    if let Some(records) = expect.get("records") {
        let want: Vec<(String, Map<String, Value>)> = records
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_object().unwrap().clone()))
            .collect();
        let mut got: Vec<(String, Map<String, Value>)> = table
            .iter()
            .map(|(id, r)| (id.as_str().to_owned(), record_json(r)))
            .collect();
        let mut want = want;
        want.sort_by(|a, b| a.0.cmp(&b.0));
        got.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got, want, "{at}: records");
    }
    if let Some(n) = expect.get("len") {
        assert_eq!(table.len() as u64, n.as_u64().unwrap(), "{at}: len");
    }
    for (key, present) in [("present", true), ("absent", false)] {
        for id in expect
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = id_path(id.as_str().unwrap());
            assert_eq!(table.get(&id).is_some(), present, "{at}: {key} {id:?}");
        }
    }
    if let Some(state) = expect.get("rolled_up") {
        let got = table.rolled_up().map(|s| s.as_str());
        assert_eq!(got, state.as_str(), "{at}: rolled_up");
    }
    if let Some(apps) = expect.get("app") {
        for (id, app) in apps.as_object().unwrap() {
            let got = table.app(&id_path(id)).map(|a| a.as_str());
            assert_eq!(got, app.as_str(), "{at}: app of {id:?}");
        }
    }
}

fn record_json(r: &StatusRecord) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("state".into(), r.state.as_str().into());
    if let Some(k) = r.kind {
        m.insert("kind".into(), k.as_str().into());
    }
    if let Some(p) = r.progress {
        m.insert("progress".into(), p.into());
    }
    if let Some(a) = &r.app {
        m.insert("app".into(), a.as_str().into());
    }
    if let Some(t) = &r.title {
        m.insert("title".into(), t.as_str().into());
    }
    if let Some(s) = &r.msg {
        m.insert("msg".into(), s.as_str().into());
    }
    m
}

fn id_path(s: &str) -> IdPath {
    if s.is_empty() {
        IdPath::root()
    } else {
        IdPath::parse(s.as_bytes()).unwrap()
    }
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn b64(bytes: &[u8]) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ALPHABET[(n >> (18 - 6 * i) & 63) as usize]
            } else {
                b'='
            });
        }
    }
    out
}
