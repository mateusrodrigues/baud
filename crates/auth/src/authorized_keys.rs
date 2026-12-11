//! The user's OpenSSH `~/.ssh/authorized_keys`, as a second, opt-in source
//! of trusted device keys.
//!
//! The server security model ("Who is trusted"): reading the file is opt-in
//! (config `auth.ssh_authorized_keys = true`), and its keys get full scope
//! only if the config says so, otherwise read-only (decided 2026-12-04).
//! The scope comes from the caller as an [`SshKeysScope`], never from the
//! file: nothing on a line can change it.
//!
//! Unlike authorized_devices, this file is written for sshd and holds
//! things Baud can't use. The parser is pure and total like
//! [`crate::authorized_devices::parse`]: it takes bytes, never panics, and
//! accounts for every line it doesn't load. The rules:
//!
//! - Lines end in LF; one CR before it is dropped, so CRLF files parse.
//!   Blank lines and lines whose first non-blank byte is `#` are comments.
//!   Fields are separated by spaces or tabs. Lines longer than
//!   [`MAX_LINE_LEN`] bytes are errors.
//! - A line is `[options] <type> <base64> [comment]`, as sshd reads it.
//!   Keys of type `ssh-ed25519` and `ecdsa-sha2-nistp256` load. Other key
//!   types (RSA, DSA, other ECDSA curves, `sk-` security keys,
//!   certificates) are normal in this file, so they are skipped with a
//!   [`Notice`], not an error.
//! - Options: Baud loads a line only if, without its options, it grants no
//!   more than sshd would with them. The options that pass are the four
//!   that only turn off sshd features Baud doesn't have:
//!   `no-agent-forwarding`, `no-port-forwarding`, `no-x11-forwarding` and
//!   `no-user-rc` (any case, as sshd reads them). Every other option is an
//!   error and the line loads nothing: `restrict` and `no-pty` (a key that
//!   may not have a terminal), `command=` (one forced command), `from=`
//!   (source addresses), `environment=`, `principals=`, `expiry-time=`,
//!   `permitopen=`, `permitlisten=`, `tunnel=`, the security-key options,
//!   `cert-authority` (the key signs other keys; it is not a user key) and
//!   unknown options. Baud can't apply any of them, and loading the key
//!   without them would grant more than the line says.
//! - The comment after the key becomes the entry's label if it is a valid
//!   [`Label`] (UTF-8, 1 to 64 characters, no control or text-direction
//!   characters). Otherwise the label is the key's fingerprint and a
//!   [`Notice`] says why: comments are never altered to fit. A comment
//!   that isn't UTF-8 only costs the label; bytes before the comment
//!   (options, type, key) that aren't ASCII make the line an error.
//! - A key named on any line that doesn't load (an error, or a skipped line
//!   that happens to mention it; comments don't count) loads from no line, so a line the user
//!   restricted with options never leaves an unrestricted copy in force. A
//!   key on several loadable lines loads once, from the first; the others
//!   get a [`Notice`]. All of them would grant the same scope.
//!
//! [`crate::trust`] merges the result with authorized_devices; the file
//! checks the server must make before reading the file are in
//! [`crate::ssh_file`].

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use crate::authorized_devices::{Label, LabelError, OPENSSH_FLAG_OPTIONS, keys_mentioned};
use crate::key::{KeyError, PublicKey};
use crate::scope::Scope;
use crate::shorten;

/// The longest line accepted, in bytes, not counting the line ending; the
/// same limit as authorized_devices.
pub const MAX_LINE_LEN: usize = crate::authorized_devices::MAX_LINE_LEN;

/// The scope keys from `~/.ssh/authorized_keys` get, from the server
/// config: `auth.ssh_authorized_keys_scope = "read-only" | "full"`, read
/// only when `auth.ssh_authorized_keys = true`. Read-only unless the config
/// says full; no other value exists (plan, Decisions, 2026-12-11).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SshKeysScope {
    /// The default.
    #[default]
    ReadOnly,
    /// Only when the config asks for it.
    Full,
}

impl SshKeysScope {
    /// The scope every loaded key gets.
    pub fn scope(self) -> Scope {
        match self {
            Self::ReadOnly => Scope::ReadOnly,
            Self::Full => Scope::Full,
        }
    }

    /// The config spelling: `read-only` or `full`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Full => "full",
        }
    }
}

impl fmt::Display for SshKeysScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a config value isn't an [`SshKeysScope`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SshKeysScopeError;

impl fmt::Display for SshKeysScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected read-only or full")
    }
}

impl std::error::Error for SshKeysScopeError {}

impl FromStr for SshKeysScope {
    type Err = SshKeysScopeError;

    /// Exactly `read-only` or `full`. Anything else is an error for the
    /// config loader to report, which then trusts nothing (Invariants: a
    /// failed config means trust nothing).
    fn from_str(s: &str) -> Result<Self, SshKeysScopeError> {
        match s {
            "read-only" => Ok(Self::ReadOnly),
            "full" => Ok(Self::Full),
            _ => Err(SshKeysScopeError),
        }
    }
}

/// One key loaded from the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The key.
    pub key: PublicKey,
    /// The line's comment, or the key's fingerprint (see `label_source`).
    pub label: Label,
    /// Where the label came from.
    pub label_source: LabelSource,
    /// The configured scope; the same for every entry.
    pub scope: Scope,
    /// The line the entry came from, counting from 1.
    pub line: usize,
}

/// Where an entry's label came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelSource {
    /// The line's comment, as written.
    Comment,
    /// The key's `SHA256:` fingerprint: the line had no comment, or one that
    /// isn't a valid label.
    Fingerprint,
}

/// A line that loads nothing and blocks the keys it names.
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
/// shown escaped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Longer than [`MAX_LINE_LEN`] bytes.
    LineTooLong { len: usize },
    /// Starts with a UTF-8 byte order mark.
    ByteOrderMark,
    /// The options field can't be read (an unterminated quote, an empty
    /// option, a value on an option that takes none).
    MalformedOptions(&'static str),
    /// An option Baud can't honour. Holds its name, lowercased.
    UnsupportedOption(String),
    /// No key type after the options, or no key data after the type.
    MissingKey,
    /// The key data isn't a valid key of its (supported) type.
    Key(KeyError),
    /// A valid line whose key is also on a line that loads nothing; neither
    /// loads.
    KeyOnRejectedLine { other_line: usize },
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLong { len } => {
                write!(f, "line is {len} bytes, longer than {MAX_LINE_LEN}")
            }
            Self::ByteOrderMark => f.write_str("line starts with a byte order mark"),
            Self::MalformedOptions(why) => write!(f, "malformed options: {why}"),
            Self::UnsupportedOption(name) => write!(
                f,
                "option {name:?} can't be applied by Baud, so the key is not loaded"
            ),
            Self::MissingKey => f.write_str("no key type and key data"),
            Self::Key(e) => e.fmt(f),
            Self::KeyOnRejectedLine { other_line } => write!(
                f,
                "the same key is on line {other_line}, which is not loaded; neither line is loaded"
            ),
        }
    }
}

/// Something worth telling the user about a line that isn't an error: the
/// line was skipped as expected, or loaded with a caveat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// The line, counting from 1.
    pub line: usize,
    /// What happened.
    pub kind: NoticeKind,
}

impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.kind)
    }
}

/// What a [`Notice`] reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    /// Skipped: a key type Baud doesn't accept (RSA, DSA, other ECDSA
    /// curves, `sk-` keys, or a name it doesn't know). Holds the type,
    /// shortened.
    UnsupportedKeyType(String),
    /// Skipped: an OpenSSH certificate. Holds the type, shortened.
    Certificate(String),
    /// Skipped: the key already loaded from `first_line`.
    DuplicateKey { first_line: usize },
    /// Loaded, labelled with the fingerprint: the comment isn't a valid
    /// label.
    CommentNotALabel(LabelError),
    /// Loaded, labelled with the fingerprint: the comment isn't UTF-8.
    CommentNotUtf8,
}

impl NoticeKind {
    /// Whether the line was skipped (true) or loaded (false).
    pub fn skipped(&self) -> bool {
        matches!(
            self,
            Self::UnsupportedKeyType(_) | Self::Certificate(_) | Self::DuplicateKey { .. }
        )
    }
}

impl fmt::Display for NoticeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedKeyType(t) => write!(
                f,
                "skipped {t:?} key: Baud accepts only {} and {}",
                crate::key::ED25519,
                crate::key::ECDSA_P256
            ),
            Self::Certificate(t) => write!(f, "skipped {t:?}: certificates are not supported"),
            Self::DuplicateKey { first_line } => {
                write!(
                    f,
                    "skipped: the same key already loaded from line {first_line}"
                )
            }
            Self::CommentNotALabel(why) => write!(
                f,
                "comment not used as the label ({why}); labelled with the fingerprint"
            ),
            Self::CommentNotUtf8 => {
                f.write_str("comment is not UTF-8; labelled with the fingerprint")
            }
        }
    }
}

/// The result of parsing a whole file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The loaded keys, in file order, each key once.
    pub entries: Vec<Entry>,
    /// One error per rejected line, in line order. An error never stops
    /// the rest of the file from loading.
    pub errors: Vec<ParseError>,
    /// Skipped lines and label fallbacks, in line order.
    pub notices: Vec<Notice>,
}

/// Parses an authorized_keys file. Every entry gets `scope.scope()`.
pub fn parse(input: &[u8], scope: SshKeysScope) -> Parsed {
    let mut parsed = Parsed::default();
    // Keys named by lines that don't load, with the first such line.
    let mut blocked: HashMap<PublicKey, usize> = HashMap::new();
    // Candidate entries, with the label notice (if any) for each.
    let mut loadable: Vec<(Entry, Option<NoticeKind>)> = Vec::new();

    for (i, raw) in input.split(|&b| b == b'\n').enumerate() {
        let line = i + 1;
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let outcome = parse_line(raw);
        // Comments don't count: commenting a key out is how users drop it.
        let refused = matches!(outcome, Line::Skip(_) | Line::Error(_));
        match outcome {
            Line::Blank => {}
            Line::Skip(kind) => parsed.notices.push(Notice { line, kind }),
            Line::Error(kind) => parsed.errors.push(ParseError { line, kind }),
            Line::Key { key, label, notice } => {
                let (label, label_source) = match label {
                    Some(l) => (l, LabelSource::Comment),
                    None => (fingerprint_label(&key), LabelSource::Fingerprint),
                };
                loadable.push((
                    Entry {
                        key,
                        label,
                        label_source,
                        scope: scope.scope(),
                        line,
                    },
                    notice,
                ));
            }
        }
        if refused {
            for key in keys_mentioned(raw) {
                blocked.entry(key).or_insert(line);
            }
        }
    }

    let mut first_line: HashMap<PublicKey, usize> = HashMap::new();
    for (entry, notice) in loadable {
        let line = entry.line;
        if let Some(&other_line) = blocked.get(&entry.key) {
            parsed.errors.push(ParseError {
                line,
                kind: ErrorKind::KeyOnRejectedLine { other_line },
            });
        } else if let Some(&first) = first_line.get(&entry.key) {
            parsed.notices.push(Notice {
                line,
                kind: NoticeKind::DuplicateKey { first_line: first },
            });
        } else {
            first_line.insert(entry.key.clone(), line);
            if let Some(kind) = notice {
                parsed.notices.push(Notice { line, kind });
            }
            parsed.entries.push(entry);
        }
    }
    parsed.errors.sort_by_key(|e| e.line);
    parsed.notices.sort_by_key(|n| n.line);
    parsed
}

/// The label for a key without a usable comment: its fingerprint.
fn fingerprint_label(key: &PublicKey) -> Label {
    Label::from_fingerprint(&key.fingerprint())
}

/// What one line holds.
enum Line {
    Blank,
    Skip(NoticeKind),
    Error(ErrorKind),
    Key {
        key: PublicKey,
        /// The comment as a label, if it is a valid one.
        label: Option<Label>,
        /// Why the comment wasn't used, if there was one and it wasn't.
        notice: Option<NoticeKind>,
    },
}

fn is_blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

fn trim_blank_start(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|&&b| is_blank(b)).count();
    &s[n..]
}

/// Splits off the first blank-separated field.
fn split_field(s: &[u8]) -> (&[u8], &[u8]) {
    let end = s.iter().position(|&b| is_blank(b)).unwrap_or(s.len());
    (&s[..end], &s[end..])
}

/// Splits off the options field: it ends at the first blank outside double
/// quotes; inside quotes, `\"` doesn't end the quote (as sshd reads it).
fn split_options(s: &[u8]) -> Result<(&[u8], &[u8]), ErrorKind> {
    let mut quoted = false;
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            b'\\' if quoted && s.get(i + 1) == Some(&b'"') => i += 1,
            b'"' => quoted = !quoted,
            b if !quoted && is_blank(b) => return Ok((&s[..i], &s[i..])),
            _ => {}
        }
        i += 1;
    }
    if quoted {
        return Err(ErrorKind::MalformedOptions("unterminated quote"));
    }
    Ok((s, &[]))
}

/// The options that only turn off sshd features Baud doesn't offer, so a
/// line carrying them grants Baud no more than sshd would.
const HARMLESS_OPTIONS: &[&str] = &[
    "no-agent-forwarding",
    "no-port-forwarding",
    "no-user-rc",
    "no-x11-forwarding",
];

/// Checks every option in the options field. The first one Baud can't
/// honour makes the line an error.
fn check_options(field: &[u8]) -> Result<(), ErrorKind> {
    let mut rest = field;
    loop {
        let name_len = rest
            .iter()
            .position(|&b| matches!(b, b',' | b'=' | b'"'))
            .unwrap_or(rest.len());
        let name = String::from_utf8_lossy(&rest[..name_len]).to_ascii_lowercase();
        if name.is_empty() {
            return Err(ErrorKind::MalformedOptions("empty option name"));
        }
        let after = &rest[name_len..];
        if after.first() == Some(&b'"') {
            return Err(ErrorKind::MalformedOptions("quote in an option name"));
        }
        let has_value = after.first() == Some(&b'=');
        if has_value || !HARMLESS_OPTIONS.contains(&name.as_str()) {
            // Whatever the value holds, the line is refused: name the
            // option and stop.
            return Err(ErrorKind::UnsupportedOption(shorten(&name)));
        }
        match after.first() {
            None => return Ok(()),
            Some(b',') => {
                rest = &after[1..];
                if rest.is_empty() {
                    return Err(ErrorKind::MalformedOptions("trailing comma"));
                }
            }
            // Only `,` can follow a flag here: `=` and `"` were handled.
            Some(_) => return Err(ErrorKind::MalformedOptions("expected a comma")),
        }
    }
}

/// Key type names sshd knows that Baud doesn't accept.
const OTHER_KEY_TYPES: &[&str] = &[
    "ssh-rsa",
    "ssh-dss",
    "rsa-sha2-256",
    "rsa-sha2-512",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ecdsa-sha2-nistp256@openssh.com",
    "sk-ssh-ed25519@openssh.com",
    "webauthn-sk-ecdsa-sha2-nistp256@openssh.com",
    "ssh-xmss@openssh.com",
];

/// Whether `name` is shaped like a key type name: lowercase ASCII letters,
/// digits, `-`, `.` and `@`, starting with a letter.
fn type_shaped(name: &[u8]) -> bool {
    name.first().is_some_and(u8::is_ascii_lowercase)
        && name.iter().all(|&b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.' | b'@')
        })
}

fn base64_shaped(data: &[u8]) -> bool {
    !data.is_empty()
        && data
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

fn is_certificate(name: &[u8]) -> bool {
    name.ends_with(b"-cert-v01@openssh.com")
}

/// Whether the first field of a line is a key type, so the line has no
/// options (sshd tries the line as a key first, then with options).
fn first_field_is_type(first: &[u8], next: &[u8]) -> bool {
    if PublicKey::is_supported_type(&String::from_utf8_lossy(first)) {
        return true;
    }
    let lower = String::from_utf8_lossy(first).to_ascii_lowercase();
    if OPENSSH_FLAG_OPTIONS.contains(&lower.as_str()) || HARMLESS_OPTIONS.contains(&lower.as_str())
    {
        return false;
    }
    if OTHER_KEY_TYPES.iter().any(|t| t.as_bytes() == first) || is_certificate(first) {
        return true;
    }
    type_shaped(first) && base64_shaped(next)
}

/// Parses one line (without its line ending).
fn parse_line(raw: &[u8]) -> Line {
    if raw.len() > MAX_LINE_LEN {
        return Line::Error(ErrorKind::LineTooLong { len: raw.len() });
    }
    if raw.starts_with("\u{feff}".as_bytes()) {
        return Line::Error(ErrorKind::ByteOrderMark);
    }
    let text = trim_blank_start(raw);
    if text.iter().all(|&b| is_blank(b)) || text.first() == Some(&b'#') {
        return Line::Blank;
    }

    let (first, after_first) = split_field(text);
    let (second, _) = split_field(trim_blank_start(after_first));
    let (key_type, rest) = if first_field_is_type(first, second) {
        (first, after_first)
    } else {
        let (options, rest) = match split_options(text) {
            Ok(split) => split,
            Err(kind) => return Line::Error(kind),
        };
        let (key_type, rest) = split_field(trim_blank_start(rest));
        if key_type.is_empty() {
            return Line::Error(ErrorKind::MissingKey);
        }
        // A key Baud skips anyway needs no verdict on its options.
        if PublicKey::is_supported_type(&String::from_utf8_lossy(key_type))
            && let Err(kind) = check_options(options)
        {
            return Line::Error(kind);
        }
        (key_type, rest)
    };

    let type_name = String::from_utf8_lossy(key_type);
    if !PublicKey::is_supported_type(&type_name) {
        let (data, _) = split_field(trim_blank_start(rest));
        if !type_shaped(key_type) || !base64_shaped(data) {
            // Neither a key we know nor shaped like one: say what we see
            // as an unsupported type, which loads nothing either way.
            return Line::Error(ErrorKind::Key(KeyError::UnsupportedType(shorten(
                &type_name,
            ))));
        }
        let name = shorten(&type_name);
        return Line::Skip(if is_certificate(key_type) {
            NoticeKind::Certificate(name)
        } else {
            NoticeKind::UnsupportedKeyType(name)
        });
    }

    let (data, rest) = split_field(trim_blank_start(rest));
    if data.is_empty() {
        return Line::Error(ErrorKind::MissingKey);
    }
    let Ok(data) = std::str::from_utf8(data) else {
        return Line::Error(ErrorKind::Key(KeyError::InvalidBase64));
    };
    let key = match PublicKey::from_openssh(&type_name, data) {
        Ok(k) => k,
        Err(e) => return Line::Error(ErrorKind::Key(e)),
    };

    // The comment: the rest of the line, without the blanks around it.
    let comment = trim_blank_start(rest);
    let end = comment.len() - comment.iter().rev().take_while(|&&b| is_blank(b)).count();
    let comment = &comment[..end];
    let (label, notice) = if comment.is_empty() {
        (None, None)
    } else {
        match std::str::from_utf8(comment) {
            Err(_) => (None, Some(NoticeKind::CommentNotUtf8)),
            Ok(c) => match Label::new(c) {
                Ok(l) => (Some(l), None),
                Err(why) => (None, Some(NoticeKind::CommentNotALabel(why))),
            },
        }
    };
    Line::Key { key, label, notice }
}

#[cfg(test)]
mod tests;
