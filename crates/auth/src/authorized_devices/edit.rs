//! Changing an authorized_devices file one device at a time: adding a
//! device, removing one, or changing its scope, with every other line kept
//! byte for byte (comments, blank lines, CRLF endings and lines the parser
//! rejects included).
//!
//! These are pure functions from the file's bytes to the new bytes. Writing
//! the result, safely and atomically, is the caller's job (the server's
//! `devices.*` methods do it).
//!
//! The rules follow the parser's, and fail closed:
//!
//! - [`add`] refuses a key the file already mentions anywhere, on a valid
//!   line or a rejected one, since a key on two lines is trusted on
//!   neither.
//! - [`remove`] takes out every line that mentions the key, rejected lines
//!   included, so fixing a typo on a forgotten line later can't trust a
//!   revoked key again.
//! - [`set_scope`] rewrites the key's one valid line; a key with no valid
//!   line is not trusted, so there is nothing to rescope.
//! - [`enroll`] is [`set_scope`] for a key that is trusted and [`add`] for
//!   any other, so it refuses one that only rejected lines mention.

use std::fmt;

use super::{Entry, keys_mentioned, parse_line};
use crate::key::PublicKey;
use crate::scope::Scope;

/// Why an edit wasn't made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    /// [`add`]: the key is already on this line (counting from 1).
    AlreadyListed { line: usize },
    /// [`remove`]: no line mentions the key. [`set_scope`]: no valid line
    /// grants it.
    NotListed,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyListed { line } => write!(f, "the key is already on line {line}"),
            Self::NotListed => f.write_str("the key is not in the file"),
        }
    }
}

impl std::error::Error for EditError {}

/// The file's lines, split on LF. Joining them with LF gives the file back
/// exactly; the last one is empty when the file ends in LF.
fn lines(input: &[u8]) -> Vec<&[u8]> {
    input.split(|&b| b == b'\n').collect()
}

fn join(lines: &[&[u8]]) -> Vec<u8> {
    lines.join(&b'\n')
}

/// Whether `raw` is a valid line for `key`.
fn grants(raw: &[u8], key: &PublicKey) -> bool {
    matches!(parse_line(raw), Ok(Some((k, ..))) if k == *key)
}

/// Whether `raw` mentions `key`: a valid line for it, or a rejected line
/// that names it (as the parser counts them for duplicates).
fn mentions(raw: &[u8], key: &PublicKey) -> bool {
    match parse_line(raw) {
        Ok(Some((k, ..))) => k == *key,
        Ok(None) => false,
        Err(_) => keys_mentioned(raw).contains(key),
    }
}

/// Appends `entry` as a new line at the end of the file. The entry's
/// `line` is ignored.
pub fn add(input: &[u8], entry: &Entry) -> Result<Vec<u8>, EditError> {
    if let Some(i) = lines(input).iter().position(|l| mentions(l, &entry.key)) {
        return Err(EditError::AlreadyListed { line: i + 1 });
    }
    let mut out = input.to_vec();
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(entry.to_line().as_bytes());
    out.push(b'\n');
    Ok(out)
}

/// Trusts `entry`'s key with its scope, whether the file trusts the key
/// already or not. One it trusts keeps the rest of its line. Returns the
/// new file and the key's entry in it.
pub fn enroll(input: &[u8], entry: &Entry) -> Result<(Vec<u8>, Entry), EditError> {
    let out = match set_scope(input, &entry.key, entry.scope) {
        Err(EditError::NotListed) => add(input, entry)?,
        edited => edited?,
    };
    let now = super::parse(&out)
        .entries
        .into_iter()
        .find(|e| e.key == entry.key)
        .expect("the key was just listed, once");
    Ok((out, now))
}

/// Removes every line that mentions `key`.
pub fn remove(input: &[u8], key: &PublicKey) -> Result<Vec<u8>, EditError> {
    let all = lines(input);
    let kept: Vec<&[u8]> = all.iter().copied().filter(|l| !mentions(l, key)).collect();
    if kept.len() == all.len() {
        return Err(EditError::NotListed);
    }
    Ok(join(&kept))
}

/// Gives the device with `key` a new scope, keeping its label, date and
/// push registration. Its line is written out again in the canonical form
/// ([`Entry::to_line`]).
pub fn set_scope(input: &[u8], key: &PublicKey, scope: Scope) -> Result<Vec<u8>, EditError> {
    let mut all = lines(input);
    // A key on several lines grants nothing, so it has no scope to change.
    let valid: Vec<usize> = (0..all.len()).filter(|&i| grants(all[i], key)).collect();
    let others = all
        .iter()
        .enumerate()
        .any(|(i, l)| !valid.contains(&i) && mentions(l, key));
    let [i] = valid[..] else {
        return Err(EditError::NotListed);
    };
    if others {
        return Err(EditError::NotListed);
    }
    let Ok(Some((key, label, _, added, push))) = parse_line(all[i]) else {
        unreachable!("the line was just parsed as valid");
    };
    let line = Entry {
        key,
        label,
        scope,
        added,
        push,
        line: i + 1,
    }
    .to_line();
    // Keep the line's CR if the file uses CRLF.
    let mut new = line.into_bytes();
    if all[i].ends_with(b"\r") {
        new.push(b'\r');
    }
    all[i] = &new;
    Ok(join(&all))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::authorized_devices::{Date, Label, parse};

    fn entry(seed: u8, scope: &str) -> Entry {
        Entry {
            key: PublicKey::Ed25519([seed; 32]),
            label: Label::new(format!("device {seed}")).unwrap(),
            scope: scope.parse().unwrap(),
            added: Date::new(2026, 12, 25).unwrap(),
            push: None,
            line: 0,
        }
    }

    fn keys(bytes: &[u8]) -> Vec<(PublicKey, Scope)> {
        parse(bytes)
            .entries
            .into_iter()
            .map(|e| (e.key, e.scope))
            .collect()
    }

    #[test]
    fn add_appends_and_keeps_the_rest() {
        let a = entry(1, "full");
        let b = entry(2, "read-only");
        let start = format!("# mine\r\n{}\r\n\n", a.to_line());
        let out = add(start.as_bytes(), &b).unwrap();
        assert_eq!(
            String::from_utf8(out.clone()).unwrap(),
            format!("{start}{}\n", b.to_line())
        );
        assert_eq!(
            keys(&out),
            vec![(a.key.clone(), Scope::Full), (b.key, Scope::ReadOnly)]
        );
        // No newline at the end: one is added first.
        let out = add(a.to_line().as_bytes(), &entry(3, "input")).unwrap();
        assert_eq!(keys(&out).len(), 2);
        assert_eq!(
            add(b"", &a).unwrap(),
            format!("{}\n", a.to_line()).into_bytes()
        );
    }

    #[test]
    fn enroll_adds_or_rescopes() {
        let a = entry(1, "full");
        let (out, now) = enroll(b"# mine\n", &a).unwrap();
        assert_eq!(out, add(b"# mine\n", &a).unwrap());
        assert_eq!((now.label, now.scope, now.line), (a.label, a.scope, 2));

        // Already there: only the scope is taken.
        let mut again = entry(1, "read-only");
        again.label = Label::new("other").unwrap();
        let (out, now) = enroll(&out, &again).unwrap();
        assert_eq!(keys(&out), vec![(a.key.clone(), Scope::ReadOnly)]);
        assert_eq!(now.label.as_str(), "device 1");
        assert_eq!(enroll(&out, &again).unwrap().0, out);

        // Listed twice, it is trusted by neither line, and stays so.
        let twice = [out.clone(), out].concat();
        assert_eq!(
            enroll(&twice, &again),
            Err(EditError::AlreadyListed { line: 2 })
        );
    }

    #[test]
    fn add_refuses_a_key_already_mentioned() {
        let a = entry(1, "full");
        let file = format!("# x\n{}\n", a.to_line());
        assert_eq!(
            add(file.as_bytes(), &entry(1, "input")),
            Err(EditError::AlreadyListed { line: 2 })
        );
        // Even on a line the parser rejects.
        let broken = format!("{} scope=bogus\n", a.key.to_openssh());
        assert_eq!(
            add(broken.as_bytes(), &a),
            Err(EditError::AlreadyListed { line: 1 })
        );
    }

    #[test]
    fn remove_takes_every_line_that_mentions_the_key() {
        let a = entry(1, "full");
        let b = entry(2, "input");
        let file = format!(
            "# keep\n{}\n{}\nrestrict {} label=\"x\" scope=full added=2026-12-25\n",
            a.to_line(),
            b.to_line(),
            a.key.to_openssh()
        );
        let out = remove(file.as_bytes(), &a.key).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("# keep\n{}\n", b.to_line())
        );
        assert_eq!(
            remove(file.as_bytes(), &entry(9, "full").key),
            Err(EditError::NotListed)
        );
    }

    #[test]
    fn set_scope_rewrites_one_line() {
        let a = entry(1, "full");
        let b = entry(2, "input");
        let file = format!("{}\r\n# c\r\n{}\r\n", a.to_line(), b.to_line());
        let out = set_scope(file.as_bytes(), &a.key, Scope::ReadOnly).unwrap();
        let want = format!(
            "{}\r\n# c\r\n{}\r\n",
            entry(1, "read-only").to_line(),
            b.to_line()
        );
        assert_eq!(String::from_utf8(out).unwrap(), want);
    }

    #[test]
    fn set_scope_needs_one_valid_line() {
        let a = entry(1, "full");
        assert_eq!(
            set_scope(b"# empty\n", &a.key, Scope::Full),
            Err(EditError::NotListed)
        );
        // On two lines it is trusted on neither, and stays that way.
        let twice = format!("{}\n{}\n", a.to_line(), entry(1, "input").to_line());
        assert_eq!(
            set_scope(twice.as_bytes(), &a.key, Scope::Full),
            Err(EditError::NotListed)
        );
        let with_rejected = format!("{}\n{} scope=x\n", a.to_line(), a.key.to_openssh());
        assert_eq!(
            set_scope(with_rejected.as_bytes(), &a.key, Scope::Full),
            Err(EditError::NotListed)
        );
    }

    fn arb_file() -> impl Strategy<Value = (Vec<u8>, Vec<u8>)> {
        // Some devices (seeds 0..8), plus comments and junk lines, in any
        // order.
        let line = prop_oneof![
            (
                0u8..8,
                prop_oneof![Just("full"), Just("input"), Just("read-only")]
            )
                .prop_map(|(s, scope)| entry(s, scope).to_line().into_bytes()),
            Just(b"# comment".to_vec()),
            Just(Vec::new()),
            proptest::collection::vec(any::<u8>(), 0..40)
                .prop_map(|v| v.into_iter().filter(|&b| b != b'\n').collect()),
        ];
        (
            proptest::collection::vec(line, 0..12),
            proptest::bool::ANY,
            proptest::bool::ANY,
        )
            .prop_map(|(lines, crlf, final_newline)| {
                let sep: &[u8] = if crlf { b"\r\n" } else { b"\n" };
                let mut out = lines.join(sep);
                if final_newline && !out.is_empty() {
                    out.extend_from_slice(sep);
                }
                (out, sep.to_vec())
            })
    }

    proptest! {
        /// Removing a key leaves every other device as it was, and the key
        /// nowhere.
        #[test]
        fn remove_changes_only_that_key((file, _) in arb_file(), seed in 0u8..8) {
            let key = PublicKey::Ed25519([seed; 32]);
            let before = parse(&file);
            match remove(&file, &key) {
                Ok(out) => {
                    let after = parse(&out);
                    prop_assert!(lines(&out).iter().all(|l| !mentions(l, &key)));
                    // Another key that was trusted still is, with its scope.
                    for e in before.entries.iter().filter(|e| e.key != key) {
                        prop_assert!(after.entries.iter().any(|a| a.key == e.key && a.scope == e.scope));
                    }
                    // Nothing new is trusted.
                    for a in &after.entries {
                        prop_assert!(before.entries.iter().any(|e| e.key == a.key && e.scope == a.scope));
                    }
                }
                Err(e) => {
                    prop_assert_eq!(e, EditError::NotListed);
                    prop_assert!(before.entries.iter().all(|e| e.key != key));
                }
            }
        }

        /// Adding a key trusts it with its scope and changes nothing else.
        #[test]
        fn add_then_remove_round_trips((file, _) in arb_file(), seed in 8u8..12) {
            let new = entry(seed, "input");
            let before = parse(&file);
            if let Ok(out) = add(&file, &new) {
                let after = parse(&out);
                prop_assert!(after.entries.iter().any(|a| a.key == new.key && a.scope == Scope::Input));
                prop_assert_eq!(after.entries.len(), before.entries.len() + 1);
                let back = remove(&out, &new.key).unwrap();
                prop_assert_eq!(parse(&back).entries.len(), before.entries.len());
            }
        }

        /// Rescoping changes that key's scope only.
        #[test]
        fn set_scope_changes_only_the_scope((file, _) in arb_file(), seed in 0u8..8) {
            let key = PublicKey::Ed25519([seed; 32]);
            let before = parse(&file);
            if let Ok(out) = set_scope(&file, &key, Scope::ReadOnly) {
                let after = parse(&out);
                prop_assert_eq!(after.entries.len(), before.entries.len());
                for e in &before.entries {
                    let a = after.entries.iter().find(|a| a.key == e.key).unwrap();
                    let want = if e.key == key { Scope::ReadOnly } else { e.scope };
                    prop_assert_eq!(a.scope, want);
                    prop_assert_eq!(&a.label, &e.label);
                }
            } else {
                prop_assert!(before.entries.iter().all(|e| e.key != key));
            }
        }
    }
}
