//! The authorized_devices file: which device keys a server trusts, and with
//! what scope.
//!
//! The server security model ("Who is trusted") gives the format: one device
//! per line, in the OpenSSH public-key format so `ssh-keygen -lf` can show
//! fingerprints, followed by a label, a scope and the date the key was
//! added:
//!
//! ```text
//! ssh-ed25519 AAAAC3Nz... label="Pixel 9" scope=full added=2026-12-04
//! ```
//!
//! The parser is strict, total and pure: it takes bytes, never panics, and
//! returns every valid entry plus one error, with its line number, for
//! every line it didn't accept. The rules:
//!
//! - Lines end in LF; one CR before it is dropped, so CRLF files parse.
//!   Blank lines and lines whose first non-blank character is `#` are
//!   comments. Fields are separated by spaces or tabs.
//! - A line is `<type> <base64> <attributes>`. The type is `ssh-ed25519`
//!   or `ecdsa-sha2-nistp256`; any other type, and OpenSSH options before
//!   the type (`restrict`, `from="..."`, `command="..."`, ...), are errors.
//!   Baud doesn't apply those options, so loading the key without them
//!   would grant more than the line says.
//! - The attributes are exactly `label`, `scope` and `added`, each once, in
//!   any order. `label` is double-quoted (`\"` and `\\` are its only
//!   escapes); the others are bare. Unknown attributes are errors.
//! - `scope` is `full`, `input`, `read-only` or `session:<uuid>` (see
//!   [`Scope`]). A missing or unknown scope is an error: the line grants
//!   nothing, which is less than any scope.
//! - `added` is a calendar date, `YYYY-MM-DD`.
//! - A key on more than one line is an error on each of those lines and
//!   none of them is loaded, even if one is otherwise valid, so an edit
//!   that meant to narrow a device's scope can't leave the old, wider line
//!   in force.
//! - Lines longer than [`MAX_LINE_LEN`] bytes, lines that aren't UTF-8, and
//!   control characters (other than tab between fields) are errors.
//!
//! What the caller does with errors is its choice: [`Parsed::entries`]
//! holds only lines that were fully valid, so loading them never trusts a
//! malformed line; [`Parsed::into_result`] refuses the whole file instead.

use std::collections::HashMap;
use std::fmt;

use crate::key::{KeyError, PublicKey};
use crate::scope::Scope;
use crate::shorten;

/// The longest line accepted, in bytes, not counting the line ending. A
/// P-256 line with a long label is under 300 bytes.
pub const MAX_LINE_LEN: usize = 4096;

/// The longest label accepted, in characters.
pub const MAX_LABEL_CHARS: usize = 64;

/// One trusted device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The device's public key.
    pub key: PublicKey,
    /// The name the user gave the device.
    pub label: String,
    /// What the device may do.
    pub scope: Scope,
    /// When the key was added.
    pub added: Date,
    /// The line the entry came from, counting from 1.
    pub line: usize,
}

impl Entry {
    /// The entry as a line of the file, without a line ending. Parsing the
    /// line gives the entry back.
    pub fn to_line(&self) -> String {
        let mut label = String::with_capacity(self.label.len() + 2);
        for c in self.label.chars() {
            if c == '"' || c == '\\' {
                label.push('\\');
            }
            label.push(c);
        }
        format!(
            "{} label=\"{label}\" scope={} added={}",
            self.key.to_openssh(),
            self.scope,
            self.added
        )
    }
}

/// A calendar date, as in `added=2026-12-04`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Date {
    year: u16,
    month: u8,
    day: u8,
}

impl Date {
    /// A date, if it exists: year 1 to 9999, month 1 to 12, and a day that
    /// month has (Gregorian leap years).
    pub fn new(year: u16, month: u8, day: u8) -> Option<Self> {
        let leap =
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return None,
        };
        ((1..=9999).contains(&year) && (1..=days).contains(&day)).then_some(Self {
            year,
            month,
            day,
        })
    }

    pub fn year(&self) -> u16 {
        self.year
    }

    pub fn month(&self) -> u8 {
        self.month
    }

    pub fn day(&self) -> u8 {
        self.day
    }

    /// Parses exactly `YYYY-MM-DD`.
    fn parse(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
            return None;
        }
        let num = |r: std::ops::Range<usize>| -> Option<u16> {
            b[r].iter().try_fold(0u16, |n, &c| {
                c.is_ascii_digit().then(|| n * 10 + u16::from(c - b'0'))
            })
        };
        let year = num(0..4)?;
        let month = u8::try_from(num(5..7)?).ok()?;
        let day = u8::try_from(num(8..10)?).ok()?;
        Self::new(year, month, day)
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// A line the parser didn't accept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// The line, counting from 1.
    pub line: usize,
    /// What is wrong with it.
    pub kind: ErrorKind,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.kind)
    }
}

impl std::error::Error for ParseError {}

/// What is wrong with a line. Text copied from the line is shortened and
/// shown escaped, so an error message can't carry control characters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Longer than [`MAX_LINE_LEN`] bytes.
    LineTooLong { len: usize },
    /// Not valid UTF-8.
    InvalidUtf8,
    /// Starts with a UTF-8 byte order mark.
    ByteOrderMark,
    /// Holds a control character (other than a tab between fields).
    ControlCharacter,
    /// Starts with OpenSSH options, which Baud doesn't apply.
    OptionsNotAllowed,
    /// Has a key type but no key data after it.
    MissingKeyData,
    /// The key type or key data is not a supported device key.
    Key(KeyError),
    /// Something after the key that isn't `name=value`.
    MalformedAttribute(&'static str),
    /// An attribute this version doesn't know.
    UnknownAttribute(String),
    /// An attribute given more than once.
    DuplicateAttribute(&'static str),
    /// A required attribute is missing.
    MissingAttribute(&'static str),
    /// The label breaks a rule (see [`MAX_LABEL_CHARS`]).
    InvalidLabel(&'static str),
    /// The scope isn't one of the defined scopes.
    InvalidScope(String),
    /// The date isn't a real `YYYY-MM-DD` date.
    InvalidDate(String),
    /// The same key is also on another line; neither line is loaded.
    DuplicateKey { other_line: usize },
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLong { len } => {
                write!(f, "line is {len} bytes, longer than {MAX_LINE_LEN}")
            }
            Self::InvalidUtf8 => f.write_str("line is not valid UTF-8"),
            Self::ByteOrderMark => f.write_str("line starts with a byte order mark"),
            Self::ControlCharacter => f.write_str("line holds a control character"),
            Self::OptionsNotAllowed => {
                f.write_str("OpenSSH options before the key are not allowed in authorized_devices")
            }
            Self::MissingKeyData => f.write_str("key data missing after the key type"),
            Self::Key(e) => e.fmt(f),
            Self::MalformedAttribute(why) => write!(f, "malformed attribute: {why}"),
            Self::UnknownAttribute(name) => write!(f, "unknown attribute {name:?}"),
            Self::DuplicateAttribute(name) => write!(f, "{name} given more than once"),
            Self::MissingAttribute(name) => write!(f, "{name} missing"),
            Self::InvalidLabel(why) => write!(f, "invalid label: {why}"),
            Self::InvalidScope(s) => write!(
                f,
                "invalid scope {s:?}: expected full, input, read-only or session:<uuid>"
            ),
            Self::InvalidDate(s) => write!(f, "invalid date {s:?}: expected YYYY-MM-DD"),
            Self::DuplicateKey { other_line } => write!(
                f,
                "the same key is on line {other_line}; neither line is loaded"
            ),
        }
    }
}

/// The result of parsing a whole file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The valid entries, in file order.
    pub entries: Vec<Entry>,
    /// One error per rejected line, in line order.
    pub errors: Vec<ParseError>,
}

impl Parsed {
    /// The entries if every line was valid, else every error.
    pub fn into_result(self) -> Result<Vec<Entry>, Vec<ParseError>> {
        if self.errors.is_empty() {
            Ok(self.entries)
        } else {
            Err(self.errors)
        }
    }
}

/// Parses an authorized_devices file.
pub fn parse(input: &[u8]) -> Parsed {
    let mut parsed = Parsed::default();
    // Every line whose key parsed, valid or not, for duplicate detection.
    let mut key_lines: HashMap<PublicKey, Vec<usize>> = HashMap::new();

    for (i, raw) in input.split(|&b| b == b'\n').enumerate() {
        let line = i + 1;
        let mut key_seen = None;
        match parse_line(raw, &mut key_seen) {
            Ok(None) => {}
            Ok(Some((key, label, scope, added))) => parsed.entries.push(Entry {
                key,
                label,
                scope,
                added,
                line,
            }),
            Err(kind) => parsed.errors.push(ParseError { line, kind }),
        }
        if let Some(key) = key_seen {
            key_lines.entry(key).or_default().push(line);
        }
    }

    // A key on several lines: drop every entry for it and say why on each
    // line that has no other error.
    let mut dup_of: HashMap<usize, usize> = HashMap::new();
    for lines in key_lines.values().filter(|l| l.len() > 1) {
        for (n, &line) in lines.iter().enumerate() {
            let other = if n == 0 { lines[1] } else { lines[0] };
            dup_of.insert(line, other);
        }
    }
    if !dup_of.is_empty() {
        parsed.entries.retain(|e| match dup_of.get(&e.line) {
            Some(&other_line) => {
                parsed.errors.push(ParseError {
                    line: e.line,
                    kind: ErrorKind::DuplicateKey { other_line },
                });
                false
            }
            None => true,
        });
        parsed.errors.sort_by_key(|e| e.line);
    }
    parsed
}

/// Parses a file already read as text. Same as [`parse`].
pub fn parse_str(input: &str) -> Parsed {
    parse(input.as_bytes())
}

type Fields = (PublicKey, String, Scope, Date);

fn is_blank(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// OpenSSH authorized_keys options that take no value.
const OPENSSH_FLAG_OPTIONS: &[&str] = &[
    "agent-forwarding",
    "cert-authority",
    "no-agent-forwarding",
    "no-port-forwarding",
    "no-pty",
    "no-touch-required",
    "no-user-rc",
    "no-x11-forwarding",
    "port-forwarding",
    "pty",
    "restrict",
    "touch-required",
    "user-rc",
    "verify-required",
    "x11-forwarding",
];

/// Parses one line (without its LF). `Ok(None)` for blank and comment
/// lines. Sets `key_seen` once the key has parsed, even if a later field
/// fails.
fn parse_line(raw: &[u8], key_seen: &mut Option<PublicKey>) -> Result<Option<Fields>, ErrorKind> {
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    if raw.len() > MAX_LINE_LEN {
        return Err(ErrorKind::LineTooLong { len: raw.len() });
    }
    let text = std::str::from_utf8(raw).map_err(|_| ErrorKind::InvalidUtf8)?;
    if text.starts_with('\u{feff}') {
        return Err(ErrorKind::ByteOrderMark);
    }
    let text = text.trim_matches(is_blank);
    if text.is_empty() || text.starts_with('#') {
        return Ok(None);
    }
    if text.chars().any(|c| c.is_control() && c != '\t') {
        return Err(ErrorKind::ControlCharacter);
    }

    let (key_type, rest) = text.split_once(is_blank).unwrap_or((text, ""));
    if !PublicKey::is_supported_type(key_type) {
        let lower = key_type.to_ascii_lowercase();
        let looks_like_options =
            key_type.contains(['=', ',', '"']) || OPENSSH_FLAG_OPTIONS.contains(&lower.as_str());
        return Err(if looks_like_options {
            ErrorKind::OptionsNotAllowed
        } else {
            ErrorKind::Key(KeyError::UnsupportedType(shorten(key_type)))
        });
    }
    let rest = rest.trim_start_matches(is_blank);
    if rest.is_empty() {
        return Err(ErrorKind::MissingKeyData);
    }
    let (key_data, rest) = rest.split_once(is_blank).unwrap_or((rest, ""));
    let key = PublicKey::from_openssh(key_type, key_data).map_err(ErrorKind::Key)?;
    *key_seen = Some(key.clone());

    let mut label = None;
    let mut scope = None;
    let mut added = None;
    let mut rest = rest;
    loop {
        rest = rest.trim_start_matches(is_blank);
        if rest.is_empty() {
            break;
        }
        let (name, value, quoted, after) = next_attribute(rest)?;
        rest = after;
        match name {
            "label" => {
                if label.is_some() {
                    return Err(ErrorKind::DuplicateAttribute("label"));
                }
                if !quoted {
                    return Err(ErrorKind::InvalidLabel("must be in double quotes"));
                }
                check_label(&value)?;
                label = Some(value);
            }
            "scope" => {
                if scope.is_some() {
                    return Err(ErrorKind::DuplicateAttribute("scope"));
                }
                let s = (!quoted)
                    .then(|| value.parse::<Scope>().ok())
                    .flatten()
                    .ok_or_else(|| ErrorKind::InvalidScope(shorten(&value)))?;
                scope = Some(s);
            }
            "added" => {
                if added.is_some() {
                    return Err(ErrorKind::DuplicateAttribute("added"));
                }
                let d = (!quoted)
                    .then(|| Date::parse(&value))
                    .flatten()
                    .ok_or_else(|| ErrorKind::InvalidDate(shorten(&value)))?;
                added = Some(d);
            }
            other => return Err(ErrorKind::UnknownAttribute(shorten(other))),
        }
    }
    let label = label.ok_or(ErrorKind::MissingAttribute("label"))?;
    let scope = scope.ok_or(ErrorKind::MissingAttribute("scope"))?;
    let added = added.ok_or(ErrorKind::MissingAttribute("added"))?;
    Ok(Some((key, label, scope, added)))
}

/// Reads `name=value` or `name="value"` from the start of `s`. Returns the
/// name, the unescaped value, whether it was quoted, and what follows.
fn next_attribute(s: &str) -> Result<(&str, String, bool, &str), ErrorKind> {
    let name_end = s
        .find(|c: char| !(c.is_ascii_lowercase() || c == '-' || c == '_'))
        .unwrap_or(s.len());
    let name = &s[..name_end];
    let rest = &s[name_end..];
    let Some(rest) = rest.strip_prefix('=') else {
        return Err(ErrorKind::MalformedAttribute("expected name=value"));
    };
    if name.is_empty() {
        return Err(ErrorKind::MalformedAttribute("expected name=value"));
    }

    if let Some(body) = rest.strip_prefix('"') {
        let mut value = String::new();
        let mut chars = body.char_indices();
        loop {
            match chars.next() {
                None => return Err(ErrorKind::MalformedAttribute("unterminated quote")),
                Some((i, '"')) => {
                    let after = &body[i + 1..];
                    if !after.is_empty() && !after.starts_with(is_blank) {
                        return Err(ErrorKind::MalformedAttribute(
                            "expected a space after the closing quote",
                        ));
                    }
                    return Ok((name, value, true, after));
                }
                Some((_, '\\')) => match chars.next() {
                    Some((_, c @ ('"' | '\\'))) => value.push(c),
                    _ => {
                        return Err(ErrorKind::MalformedAttribute(
                            "only \\\" and \\\\ may be escaped",
                        ));
                    }
                },
                Some((_, c)) => value.push(c),
            }
        }
    }

    let end = rest.find(is_blank).unwrap_or(rest.len());
    let value = &rest[..end];
    if value.is_empty() {
        return Err(ErrorKind::MalformedAttribute("empty value"));
    }
    if value.contains(['"', '\\']) {
        return Err(ErrorKind::MalformedAttribute(
            "quotes and backslashes only in a quoted value",
        ));
    }
    Ok((name, value.to_owned(), false, &rest[end..]))
}

/// Characters that change how text around them displays: bidirectional
/// controls (as in "Trojan Source") and line or paragraph separators. A
/// label is shown in device lists and logs, so it may not hold them.
fn is_display_control(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            | '\u{2028}' | '\u{2029}'
    )
}

fn check_label(label: &str) -> Result<(), ErrorKind> {
    if label.is_empty() {
        return Err(ErrorKind::InvalidLabel("empty"));
    }
    if label.chars().count() > MAX_LABEL_CHARS {
        return Err(ErrorKind::InvalidLabel("longer than 64 characters"));
    }
    if label.starts_with(char::is_whitespace) || label.ends_with(char::is_whitespace) {
        return Err(ErrorKind::InvalidLabel("starts or ends with a space"));
    }
    if label
        .chars()
        .any(|c| c.is_control() || is_display_control(c))
    {
        return Err(ErrorKind::InvalidLabel(
            "holds a control or text-direction character",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
