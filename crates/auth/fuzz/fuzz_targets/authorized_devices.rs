//! Feeds arbitrary bytes to the authorized_devices parser and checks what
//! must hold for any input: no panic, every reported line exists and is
//! reported once, and every entry re-parses to itself.

#![no_main]

use baud_auth::authorized_devices::{Entry, parse, parse_str};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let parsed = parse(data);
    let total = data.split(|&b| b == b'\n').count();
    let mut lines: Vec<usize> = parsed
        .entries
        .iter()
        .map(|e| e.line)
        .chain(parsed.errors.iter().map(|e| e.line))
        .collect();
    lines.sort_unstable();
    assert!(
        lines.windows(2).all(|w| w[0] < w[1]),
        "a line reported twice"
    );
    assert!(lines.iter().all(|&l| (1..=total).contains(&l)));
    for e in &parsed.entries {
        let again = parse_str(&e.to_line())
            .into_result()
            .expect("entry re-parses");
        assert_eq!(again.len(), 1);
        assert_eq!(
            Entry {
                line: e.line,
                ..again[0].clone()
            },
            *e
        );
        assert_eq!(parsed.entries.iter().filter(|o| o.key == e.key).count(), 1);
    }
    for err in &parsed.errors {
        let _ = err.to_string();
    }
});
