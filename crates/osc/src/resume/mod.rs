//! OSC 7577, program resume (rev 0.6): the parser, the token and MAC, and
//! the per-block [`ResumeTable`].
//!
//! A program that can be resumed later reports how with
//! `ESC ] 7577 ; pid=…:time=…:argv=…:mac=… ST` (or BEL). The terminal (the
//! server) gives the first process on each PTY a random token in
//! [`TOKEN_ENV`]; the report's `mac` is the SHA-256 of the body before
//! `:mac=`, a `:`, and the token, so output that doesn't know the token
//! (`cat` of a log, a remote host over ssh) can't register a command.
//!
//! [`parse_osc`] checks a sequence in the spec's order, and each stage
//! decides what a failure costs:
//!
//! 1. Framing and the MAC, on the raw bytes. The body must end in `:mac=`
//!    and 64 lowercase hex digits, and the MAC must match (compared in
//!    constant time). Failure: [`Ignored`], nothing changes.
//! 2. `time`: exactly one, `[1-9][0-9]*`, within [`TIME_WINDOW`] seconds of
//!    the server clock. Failure: [`Ignored`]. The table adds the replay
//!    check (not earlier than the owner's last accepted time).
//! 3. The strict parse. Any fault (a malformed pair, a repeated key, a
//!    missing or bad `pid`, both or neither of `argv` and `clear`, a bad
//!    element, a relative `cwd`, a `need` Baud doesn't implement, …) is an
//!    [`Invalid`] report: it passed the MAC and the clock, so its owner's
//!    records are removed ([`ResumeTable::apply`]).
//!
//! Whether `argv[0]` and `cwd` are absolute depends on the platform: they
//! are checked under [`PathStyle::HOST`] (see [`PathStyle`]).
//!
//! Nothing here decides whether a record is ever resumed: that is the
//! resume engine's job, with its default-deny trust rules, and it never
//! resumes as root. Records hold a command that may carry secrets, so their
//! `Debug` output shows no `argv` or `cwd`, and the token's shows nothing.

mod paths;
mod table;

pub use paths::{PathStyle, is_bare_name};
pub use table::{
    Applied, CwdSource, MAX_ANCESTORS, MAX_RECORDS, MAX_TRACKED_OWNERS, Owner, OwnerCheck,
    OwnerInfo, ResumeChange, ResumeRecord, ResumeTable,
};

use std::collections::BTreeSet;
use std::fmt;

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::Terminator;
use crate::base64;
use crate::tokenize::is_value_byte;

/// The OSC command number.
pub const OSC_NUMBER: u32 = 7577;
/// The environment variable that carries a PTY's token to its first
/// process.
pub const TOKEN_ENV: &str = "OSC7577_TOKEN";
/// The longest sequence accepted, in bytes, counted from `ESC ]` through the
/// terminator. The spec's floor is 2048; Baud takes up to 8192.
pub const MAX_SEQUENCE_LEN: usize = 8192;
/// The most `argv` elements. The spec's floor is 64; Baud takes up to 256.
pub const MAX_ARGV: usize = 256;
/// How far `time` may be from the server clock, in seconds, either way.
pub const TIME_WINDOW: u64 = 60;
/// The length of the MAC in hex digits.
const MAC_HEX_LEN: usize = 64;
/// What separates the signed part of a body from its MAC.
const MAC_SEPARATOR: &[u8] = b":mac=";
/// Keys this implementation understands, and so the only names `need` may
/// list.
const KNOWN_KEYS: [&[u8]; 7] = [b"pid", b"time", b"argv", b"cwd", b"clear", b"need", b"mac"];

/// A PTY's resume token. Its value never appears in `Debug` output, and it
/// is wiped from memory when dropped. Read it only to hand it to the PTY's
/// first process ([`expose`](Self::expose)).
#[derive(Clone, PartialEq, Eq)]
pub struct Token(Zeroizing<String>);

impl Token {
    /// The shortest token, in characters.
    pub const MIN_LEN: usize = 22;
    /// The longest token, in characters.
    pub const MAX_LEN: usize = 64;

    /// A token from 32 random bytes (the caller reads them from the OS
    /// CSPRNG): base64url without padding, 43 characters of `[A-Za-z0-9_-]`.
    pub fn from_random(bytes: &[u8; 32]) -> Self {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut s = Zeroizing::new(String::with_capacity(44));
        for chunk in bytes.chunks(3) {
            let mut n = Zeroizing::new(0u32);
            for (i, &b) in chunk.iter().enumerate() {
                *n |= u32::from(b) << (16 - 8 * i);
            }
            for i in 0..=chunk.len() {
                s.push(char::from(ALPHABET[(*n >> (18 - 6 * i) & 63) as usize]));
            }
        }
        Self(s)
    }

    /// A token from text, such as a test vector's: 22 to 64 characters of
    /// `[A-Za-z0-9_-]`. `None` otherwise.
    pub fn new(s: &str) -> Option<Self> {
        let ok = (Self::MIN_LEN..=Self::MAX_LEN).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        ok.then(|| Self(Zeroizing::new(s.to_owned())))
    }

    /// The token's text, for the first process's environment only. Never
    /// log it, store it or send it anywhere else.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The MAC of `signed`, the body before `:mac=`.
    fn mac(&self, signed: &[u8]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(signed);
        h.update(b":");
        h.update(self.0.as_bytes());
        h.finalize().into()
    }

    /// The `mac` value a body before `:mac=` needs: lowercase hex. For
    /// tests and tools that write reports.
    pub fn mac_hex(&self, signed: &[u8]) -> String {
        self.mac(signed)
            .iter()
            .flat_map(|b| [HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]])
            .map(char::from)
            .collect()
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

/// Why a sequence was ignored without changing anything: it isn't a report,
/// can't be shown to come from a process that holds the token, or isn't
/// fresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Ignored {
    /// Not `7577;…`.
    NotResume,
    /// Longer than [`MAX_SEQUENCE_LEN`].
    TooLong,
    /// The body `?`, which the spec reserves. Nothing answers it.
    Query,
    /// The body doesn't end in `:mac=` and 64 lowercase hex digits.
    NoMac,
    /// The MAC doesn't match.
    BadMac,
    /// No `time`.
    NoTime,
    /// `time` isn't `[1-9][0-9]*` fitting 64 bits, or appears twice.
    BadTime,
    /// `time` is more than [`TIME_WINDOW`] seconds from the server clock.
    OutsideWindow,
    /// `time` is earlier than the last report accepted for its owner.
    Replayed,
    /// The block already holds [`MAX_RECORDS`] records, none of them this
    /// owner's.
    TableFull,
}

impl fmt::Display for Ignored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotResume => "not an OSC 7577 sequence",
            Self::TooLong => "sequence too long",
            Self::Query => "reserved body ?",
            Self::NoMac => "no mac at the end",
            Self::BadMac => "mac doesn't match",
            Self::NoTime => "no time",
            Self::BadTime => "invalid time",
            Self::OutsideWindow => "time outside the clock window",
            Self::Replayed => "time earlier than the last accepted report",
            Self::TableFull => "too many resume records",
        })
    }
}

impl std::error::Error for Ignored {}

/// Why a report that passed its MAC and clock checks was rejected. Its
/// owner's records are removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Invalid {
    /// A piece without `=`, a bad key, a value byte outside the value set,
    /// or `mac` anywhere but at the end.
    Malformed,
    /// A key appears twice.
    RepeatedKey,
    /// No `pid`.
    NoPid,
    /// `pid` isn't a positive decimal that fits 32 bits.
    BadPid,
    /// Both `argv` and `clear`.
    ArgvAndClear,
    /// Neither `argv` nor `clear`.
    NoArgv,
    /// `clear` other than `1`.
    BadClear,
    /// More than [`MAX_ARGV`] elements.
    TooManyArgs,
    /// An element (or `cwd`) isn't valid base64, isn't UTF-8 or has a
    /// control character.
    BadText,
    /// The first element is empty, starts with `-`, or is neither a bare
    /// command name nor an absolute path ([`PathStyle::is_program`]).
    BadProgram,
    /// `cwd` isn't absolute ([`PathStyle::is_absolute`]).
    RelativeCwd,
    /// `need` names something Baud doesn't implement.
    UnknownNeed,
    /// No live process of the server's user on this PTY has the pid.
    NoOwner,
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "malformed pair",
            Self::RepeatedKey => "repeated key",
            Self::NoPid => "no pid",
            Self::BadPid => "invalid pid",
            Self::ArgvAndClear => "both argv and clear",
            Self::NoArgv => "neither argv nor clear",
            Self::BadClear => "clear other than 1",
            Self::TooManyArgs => "too many argv elements",
            Self::BadText => "invalid argv element or cwd",
            Self::BadProgram => "invalid program",
            Self::RelativeCwd => "relative cwd",
            Self::UnknownNeed => "unsupported need",
            Self::NoOwner => "no valid owner",
        })
    }
}

impl std::error::Error for Invalid {}

/// What a valid report asks for.
#[derive(Clone, PartialEq, Eq)]
pub enum Action {
    /// Store this command for the owner, replacing its record.
    Set {
        /// At least one element; the first is a bare command name or an
        /// absolute path under the [`PathStyle`] it was parsed with.
        /// Decoded, valid UTF-8 without control characters.
        argv: Vec<String>,
        /// Absolute under the same [`PathStyle`], decoded like `argv`.
        cwd: Option<String>,
    },
    /// Remove the owner's record.
    Clear,
}

impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // argv and cwd may hold secrets: never in logs.
            Self::Set { argv, cwd } => f
                .debug_struct("Set")
                .field("argv", &format_args!("<{} elements>", argv.len()))
                .field("cwd", &cwd.as_ref().map(|_| format_args!("<redacted>")))
                .finish(),
            Self::Clear => f.write_str("Clear"),
        }
    }
}

/// A report that passed every check the parser can make. The table makes
/// the rest (the owner, the replay check).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeReport {
    pub pid: i32,
    /// Seconds since the Unix epoch, by the program's clock.
    pub time: u64,
    pub action: Action,
}

/// A sequence whose MAC and time are good: what the table needs, whether
/// the rest of it was valid or not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Authenticated {
    /// The report's `time`, inside the clock window.
    pub time: u64,
    /// The owner's pid, when the report names exactly one usable pid. A
    /// rejected report removes this owner's records; without one, nothing
    /// is removed.
    pub pid: Option<i32>,
    /// The report, or why it was rejected.
    pub report: Result<ResumeReport, Invalid>,
}

/// Checks one OSC sequence: `data` is everything between `ESC ]` and the
/// terminator (`7577;…`), `token` the PTY's, `now` the server clock in
/// seconds since the Unix epoch. Paths are checked under
/// [`PathStyle::HOST`].
pub fn parse_osc(
    data: &[u8],
    terminator: Terminator,
    token: &Token,
    now: u64,
) -> Result<Authenticated, Ignored> {
    parse_osc_as(data, terminator, token, now, PathStyle::HOST)
}

/// [`parse_osc`] with another platform's path rules, for tests and tools.
pub fn parse_osc_as(
    data: &[u8],
    terminator: Terminator,
    token: &Token,
    now: u64,
    paths: PathStyle,
) -> Result<Authenticated, Ignored> {
    // ESC ] + data + terminator.
    if data.len().saturating_add(2 + terminator.size()) > MAX_SEQUENCE_LEN {
        return Err(Ignored::TooLong);
    }
    let body = data.strip_prefix(b"7577;").ok_or(Ignored::NotResume)?;
    parse_body_as(body, token, now, paths)
}

/// Checks the body of an OSC 7577 sequence (everything after `7577;`).
/// Callers that have the whole sequence use [`parse_osc`], which also
/// checks its length. Paths are checked under [`PathStyle::HOST`].
pub fn parse_body(body: &[u8], token: &Token, now: u64) -> Result<Authenticated, Ignored> {
    parse_body_as(body, token, now, PathStyle::HOST)
}

/// [`parse_body`] with another platform's path rules, for tests and tools.
pub fn parse_body_as(
    body: &[u8],
    token: &Token,
    now: u64,
    paths: PathStyle,
) -> Result<Authenticated, Ignored> {
    if body.len() > MAX_SEQUENCE_LEN {
        return Err(Ignored::TooLong);
    }
    if body == b"?" {
        return Err(Ignored::Query);
    }

    // 1. The MAC, on the raw bytes, before anything else is read.
    let Some(split) = body.len().checked_sub(MAC_SEPARATOR.len() + MAC_HEX_LEN) else {
        return Err(Ignored::NoMac);
    };
    let (signed, tail) = body.split_at(split);
    let (sep, hex) = tail.split_at(MAC_SEPARATOR.len());
    if sep != MAC_SEPARATOR {
        return Err(Ignored::NoMac);
    }
    let received = lower_hex(hex).ok_or(Ignored::NoMac)?;
    if !bool::from(token.mac(signed).ct_eq(&received)) {
        return Err(Ignored::BadMac);
    }

    // 2. The time, within the window.
    let time = single(signed, b"time")
        .map_err(|()| Ignored::BadTime)?
        .ok_or(Ignored::NoTime)?;
    let time = decimal(time).ok_or(Ignored::BadTime)?;
    if time.abs_diff(now) > TIME_WINDOW {
        return Err(Ignored::OutsideWindow);
    }

    // 3. Only now, the strict parse.
    let pid = single(signed, b"pid").ok().flatten().and_then(pid_value);
    Ok(Authenticated {
        time,
        pid,
        report: strict(signed, time, paths),
    })
}

/// 64 lowercase hex digits as bytes; uppercase is not accepted.
fn lower_hex(hex: &[u8]) -> Option<[u8; 32]> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    let (pairs, rest) = hex.as_chunks::<2>();
    if pairs.len() != out.len() || !rest.is_empty() {
        return None;
    }
    for (o, &[hi, lo]) in out.iter_mut().zip(pairs) {
        *o = digit(hi)? << 4 | digit(lo)?;
    }
    Some(out)
}

/// The value of `key` when it appears exactly once with a value in the
/// value set: `Ok(None)` when it is absent, `Err` when it repeats or its
/// value has a stray byte.
#[allow(clippy::result_unit_err)]
fn single<'a>(signed: &'a [u8], key: &[u8]) -> Result<Option<&'a [u8]>, ()> {
    let mut found = None;
    for piece in signed.split(|&b| b == b':') {
        let Some(eq) = piece.iter().position(|&b| b == b'=') else {
            continue;
        };
        if &piece[..eq] != key {
            continue;
        }
        let value = &piece[eq + 1..];
        if found.is_some() || !value.iter().all(|&b| is_value_byte(b)) {
            return Err(());
        }
        found = Some(value);
    }
    Ok(found)
}

/// Splits the signed part of a body into `key=value` pairs exactly as the
/// spec's grammar has them: `key := [a-z]+`, `value := [A-Za-z0-9_.,+/=-]*`,
/// nothing else, no whitespace and no length cap on keys (unknown keys of
/// any length are ignored). `None` for a malformed piece. OSC 7501's
/// tokenizer is more lenient on purpose, so it isn't used here.
fn pairs(signed: &[u8]) -> impl Iterator<Item = Option<(&[u8], &[u8])>> {
    signed.split(|&b| b == b':').map(|piece| {
        let eq = piece.iter().position(|&b| b == b'=')?;
        let (key, value) = (&piece[..eq], &piece[eq + 1..]);
        let ok = !key.is_empty()
            && key.iter().all(u8::is_ascii_lowercase)
            && value.iter().all(|&b| is_value_byte(b));
        ok.then_some((key, value))
    })
}

/// `[1-9][0-9]*` as a u64; `None` on anything else or overflow.
fn decimal(s: &[u8]) -> Option<u64> {
    if s.first().is_none_or(|&b| b == b'0') || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    s.iter().try_fold(0u64, |n, &d| {
        n.checked_mul(10)?.checked_add(u64::from(d - b'0'))
    })
}

/// A pid: positive, fitting `i32` (what `pid_t` is everywhere the server
/// runs).
fn pid_value(s: &[u8]) -> Option<i32> {
    decimal(s).and_then(|n| i32::try_from(n).ok())
}

/// The strict parse of the signed part of a body whose MAC and time passed.
fn strict(signed: &[u8], time: u64, paths: PathStyle) -> Result<ResumeReport, Invalid> {
    let mut seen: BTreeSet<&[u8]> = BTreeSet::new();
    let (mut pid, mut argv, mut cwd, mut clear, mut need) = (None, None, None, None, None);
    for pair in pairs(signed) {
        let (key, value) = pair.ok_or(Invalid::Malformed)?;
        if !seen.insert(key) {
            return Err(Invalid::RepeatedKey);
        }
        match key {
            b"pid" => pid = Some(value),
            // Checked already.
            b"time" => {}
            b"argv" => argv = Some(value),
            b"cwd" => cwd = Some(value),
            b"clear" => clear = Some(value),
            b"need" => need = Some(value),
            // Only ever last, after the signed part.
            b"mac" => return Err(Invalid::Malformed),
            // Unknown keys are ignored.
            _ => {}
        }
    }
    let pid = pid_value(pid.ok_or(Invalid::NoPid)?).ok_or(Invalid::BadPid)?;
    if let Some(need) = need {
        check_need(need)?;
    }
    let cwd = cwd.map(|c| decode_cwd(c, paths)).transpose()?;
    let action = match (argv, clear) {
        (Some(_), Some(_)) => return Err(Invalid::ArgvAndClear),
        (None, None) => return Err(Invalid::NoArgv),
        (None, Some(b"1")) => Action::Clear,
        (None, Some(_)) => return Err(Invalid::BadClear),
        (Some(argv), None) => Action::Set {
            argv: decode_argv(argv, paths)?,
            cwd,
        },
    };
    Ok(ResumeReport { pid, time, action })
}

/// `need` is a comma-separated list of keys the report requires the
/// terminal to understand. Baud understands exactly [`KNOWN_KEYS`].
fn check_need(value: &[u8]) -> Result<(), Invalid> {
    if value.is_empty() {
        return Ok(());
    }
    for name in value.split(|&b| b == b',') {
        if !KNOWN_KEYS.contains(&name) {
            return Err(Invalid::UnknownNeed);
        }
    }
    Ok(())
}

fn decode_argv(value: &[u8], paths: PathStyle) -> Result<Vec<String>, Invalid> {
    // Count before allocating anything.
    let count = value.iter().filter(|&&b| b == b',').count() + 1;
    if count > MAX_ARGV {
        return Err(Invalid::TooManyArgs);
    }
    let argv = value
        .split(|&b| b == b',')
        .map(text)
        .collect::<Result<Vec<_>, _>>()?;
    let program = argv.first().map(String::as_str).unwrap_or_default();
    // A bare name (looked up on PATH at resume time) or an absolute path;
    // never empty, never a flag, never relative to some directory.
    if !paths.is_program(program) {
        return Err(Invalid::BadProgram);
    }
    Ok(argv)
}

fn decode_cwd(value: &[u8], paths: PathStyle) -> Result<String, Invalid> {
    let cwd = text(value)?;
    if !paths.is_absolute(&cwd) {
        return Err(Invalid::RelativeCwd);
    }
    Ok(cwd)
}

/// Standard base64 (padding optional, but right if present), then UTF-8
/// without C0, DEL or C1 control characters.
fn text(value: &[u8]) -> Result<String, Invalid> {
    debug_assert!(value.iter().all(|&b| is_value_byte(b)));
    let bytes = base64::decode(value).ok_or(Invalid::BadText)?;
    let s = String::from_utf8(bytes).map_err(|_| Invalid::BadText)?;
    if s.chars().any(char::is_control) {
        return Err(Invalid::BadText);
    }
    Ok(s)
}

#[cfg(test)]
mod tests;
