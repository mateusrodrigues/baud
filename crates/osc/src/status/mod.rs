//! OSC 7501, program status (rev 0.4): the parser and the per-block
//! [`StatusTable`].
//!
//! A program reports its status with `ESC ] 7501 ; key=value:… ST` (or BEL).
//! [`parse_osc`] turns one such sequence into a [`Message`]: the support
//! query, or a [`StatusReport`] that [`StatusTable::apply`] stores.
//!
//! The parser is lenient where the spec says to be: a malformed pair is
//! skipped, an unknown key is ignored, a repeated key's last value wins, and
//! an invalid `kind`, `progress` or `app` falls back to absent. It rejects
//! the whole report when `state` is missing or unknown, when `id` is
//! invalid (there is no fallback to the root record), when `msg` or `title`
//! fails any check, and when the sequence is over [`MAX_SEQUENCE_LEN`].
//!
//! One reading of the spec that this module makes: a pair for a known key
//! whose value has a byte outside the value set counts as an invalid value
//! for that key, not as a skipped pair. So `id=a b` rejects the report (as
//! conformance case S9 requires) instead of falling back to the root, and
//! `msg=a b` rejects it as bad base64. For unknown keys the two readings are
//! the same.

mod table;

pub use table::{MAX_RECORDS, ProgressReport, StatusChange, StatusRecord, StatusTable, roll_up};

use std::fmt;

use crate::base64;
use crate::tokenize::{Token, tokens};

/// The longest sequence accepted, in bytes, counted from `ESC ]` through the
/// terminator. Longer ones are discarded whole.
pub const MAX_SEQUENCE_LEN: usize = 4096;
/// The longest `id`, in bytes.
pub const MAX_ID_LEN: usize = 128;
/// The most segments in an `id`.
pub const MAX_ID_SEGMENTS: usize = 8;
/// The longest `id` segment, and the longest `app`, in bytes.
pub const MAX_SEGMENT_LEN: usize = 32;
/// The longest `msg`, base64-encoded and decoded.
pub const MAX_MSG_ENCODED: usize = 2732;
pub const MAX_MSG_LEN: usize = 2048;
/// The longest `title`, base64-encoded and decoded.
pub const MAX_TITLE_ENCODED: usize = 256;
pub const MAX_TITLE_LEN: usize = 192;

/// The answer to the support query `OSC 7501 ; ?`, without its terminator
/// (the query's own: BEL for BEL, ST otherwise). The server writes it from
/// the pane thread, ahead of any reply to what follows the query.
pub const SUPPORT_REPLY: &[u8] =
    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth";

/// The OSC command number.
pub const OSC_NUMBER: u32 = 7501;

/// How the sequence ended. The spec accepts these two; anything else (an
/// OSC cut short by another escape sequence, CAN, SUB or the pane closing)
/// is not a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminator {
    /// BEL (0x07).
    Bel,
    /// ST as `ESC \`.
    St,
}

impl Terminator {
    /// The terminator's length in bytes.
    pub fn size(self) -> usize {
        match self {
            Self::Bel => 1,
            Self::St => 2,
        }
    }
}

/// What an OSC 7501 sequence says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// The support query, `OSC 7501 ; ?`. The server's pane answers it
    /// itself (with [`SUPPORT_REPLY`]), so whoever handles reports ignores
    /// it.
    Query,
    /// A status report.
    Report(StatusReport),
}

/// Why a sequence was ignored. Nothing is changed for any of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rejected {
    /// Not `7501;…`.
    NotStatus,
    /// Longer than [`MAX_SEQUENCE_LEN`].
    TooLong,
    /// No `state`.
    NoState,
    /// `state` is not one of the known states.
    UnknownState,
    /// `id` doesn't match `segment(/segment)*`, or is too long.
    BadId,
    /// `msg` failed a size, base64, UTF-8 or control-character check.
    BadMsg,
    /// `title` failed a size, base64, UTF-8 or control-character check.
    BadTitle,
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotStatus => "not an OSC 7501 sequence",
            Self::TooLong => "sequence too long",
            Self::NoState => "no state",
            Self::UnknownState => "unknown state",
            Self::BadId => "invalid id",
            Self::BadMsg => "invalid msg",
            Self::BadTitle => "invalid title",
        })
    }
}

impl std::error::Error for Rejected {}

/// A status a record can have. Deliberately not `Ord`: compare by
/// [`urgency`](Self::urgency), the roll-up order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

impl StatusState {
    /// The state's name on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Error => "error",
        }
    }

    /// How urgent the state is for roll-up: blocked, then error, then
    /// working, then done, then idle. Higher is more urgent.
    pub fn urgency(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Done => 1,
            Self::Working => 2,
            Self::Error => 3,
            Self::Blocked => 4,
        }
    }

    /// Whether the state lasts only as long as the program that reported
    /// it: dropped on a new prompt and on process exit.
    pub fn is_transient(self) -> bool {
        matches!(self, Self::Idle | Self::Working | Self::Blocked)
    }
}

impl fmt::Display for StatusState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a report asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportState {
    /// Set the record to this state.
    Set(StatusState),
    /// Remove the record and every record below it.
    Clear,
}

/// What a blocked program is waiting for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Permission,
    Question,
    Auth,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
        }
    }
}

/// A record's id: `segment(/segment)*`, each segment `[A-Za-z0-9_.+-]{1,32}`,
/// at most 8 segments and 128 bytes. The empty path is the root record,
/// which a report names by leaving `id` out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IdPath(String);

impl IdPath {
    /// The root record's id.
    pub fn root() -> Self {
        Self(String::new())
    }

    /// Parses a non-empty id, or `None` if it isn't valid.
    pub fn parse(s: &[u8]) -> Option<Self> {
        if s.is_empty() || s.len() > MAX_ID_LEN {
            return None;
        }
        let mut segments = 0;
        for segment in s.split(|&b| b == b'/') {
            segments += 1;
            if segments > MAX_ID_SEGMENTS || !is_name(segment) {
                return None;
            }
        }
        // Only ASCII got through.
        String::from_utf8(s.to_vec()).ok().map(Self)
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// The id as written, empty for the root.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `self` is `other` or one of its ancestors (the root is
    /// everyone's ancestor).
    pub fn contains(&self, other: &IdPath) -> bool {
        self.is_root()
            || other.0 == self.0
            || (other.0.starts_with(&self.0) && other.0.as_bytes().get(self.0.len()) == Some(&b'/'))
    }

    /// The parent's id, or `None` for the root.
    pub fn parent(&self) -> Option<IdPath> {
        if self.is_root() {
            return None;
        }
        Some(match self.0.rfind('/') {
            Some(i) => Self(self.0[..i].to_owned()),
            None => Self::root(),
        })
    }
}

impl fmt::Display for IdPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A program's stable name, `[A-Za-z0-9_.+-]{1,32}`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct App(String);

impl App {
    /// Parses an app name, or `None` if it isn't valid.
    pub fn parse(s: &[u8]) -> Option<Self> {
        is_name(s).then(|| Self(String::from_utf8_lossy(s).into_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A parsed, valid status report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusReport {
    /// The record it is about; the root when the report has no `id`.
    pub id: IdPath,
    pub state: ReportState,
    /// Only with `state=blocked`.
    pub kind: Option<Kind>,
    /// 0 to 100, only with `state=working` or `state=blocked`. Absent means
    /// indeterminate.
    pub progress: Option<u8>,
    pub app: Option<App>,
    /// Decoded, valid UTF-8 without control characters. Untrusted text:
    /// show it as plain text only.
    pub title: Option<String>,
    /// Decoded, like `title`.
    pub msg: Option<String>,
}

/// Parses one OSC sequence: `data` is everything between `ESC ]` and the
/// terminator (`7501;…`).
pub fn parse_osc(data: &[u8], terminator: Terminator) -> Result<Message, Rejected> {
    // ESC ] + data + terminator.
    if data.len().saturating_add(2 + terminator.size()) > MAX_SEQUENCE_LEN {
        return Err(Rejected::TooLong);
    }
    let body = data.strip_prefix(b"7501;").ok_or(Rejected::NotStatus)?;
    parse_body(body)
}

/// Parses the body of an OSC 7501 sequence (everything after `7501;`).
/// Callers that have the whole sequence use [`parse_osc`], which also
/// checks its length.
pub fn parse_body(body: &[u8]) -> Result<Message, Rejected> {
    if body.len() > MAX_SEQUENCE_LEN {
        return Err(Rejected::TooLong);
    }
    if body == b"?" {
        return Ok(Message::Query);
    }

    // The last value of each known key: `Some(Ok(value))`, or `Some(Err(()))`
    // when it has a byte outside the value set.
    #[derive(Default)]
    struct Raw<'a> {
        state: Option<Result<&'a [u8], ()>>,
        id: Option<Result<&'a [u8], ()>>,
        kind: Option<Result<&'a [u8], ()>>,
        progress: Option<Result<&'a [u8], ()>>,
        app: Option<Result<&'a [u8], ()>>,
        title: Option<Result<&'a [u8], ()>>,
        msg: Option<Result<&'a [u8], ()>>,
    }
    let mut raw = Raw::default();
    for token in tokens(body) {
        let Token::Pair {
            key,
            value,
            value_ok,
        } = token
        else {
            continue;
        };
        let slot = match key {
            b"state" => &mut raw.state,
            b"id" => &mut raw.id,
            b"kind" => &mut raw.kind,
            b"progress" => &mut raw.progress,
            b"app" => &mut raw.app,
            b"title" => &mut raw.title,
            b"msg" => &mut raw.msg,
            _ => continue,
        };
        *slot = Some(if value_ok { Ok(value) } else { Err(()) });
    }

    // Validate everything that can reject the report first.
    let state = match raw.state.ok_or(Rejected::NoState)? {
        Ok(b"idle") => ReportState::Set(StatusState::Idle),
        Ok(b"working") => ReportState::Set(StatusState::Working),
        Ok(b"done") => ReportState::Set(StatusState::Done),
        Ok(b"blocked") => ReportState::Set(StatusState::Blocked),
        Ok(b"error") => ReportState::Set(StatusState::Error),
        Ok(b"clear") => ReportState::Clear,
        _ => return Err(Rejected::UnknownState),
    };
    let id = match raw.id {
        None => IdPath::root(),
        Some(v) => v.ok().and_then(IdPath::parse).ok_or(Rejected::BadId)?,
    };
    let msg = text(raw.msg, MAX_MSG_ENCODED, MAX_MSG_LEN).ok_or(Rejected::BadMsg)?;
    let title = text(raw.title, MAX_TITLE_ENCODED, MAX_TITLE_LEN).ok_or(Rejected::BadTitle)?;

    // The rest falls back to absent.
    let kind = match (state, valid(raw.kind)) {
        (ReportState::Set(StatusState::Blocked), Some(b"permission")) => Some(Kind::Permission),
        (ReportState::Set(StatusState::Blocked), Some(b"question")) => Some(Kind::Question),
        (ReportState::Set(StatusState::Blocked), Some(b"auth")) => Some(Kind::Auth),
        _ => None,
    };
    let progress = match state {
        ReportState::Set(StatusState::Working | StatusState::Blocked) => {
            valid(raw.progress).and_then(percent)
        }
        _ => None,
    };
    let app = valid(raw.app).and_then(App::parse);

    Ok(Message::Report(StatusReport {
        id,
        state,
        kind,
        progress,
        app,
        title,
        msg,
    }))
}

/// A key's value if it is in the value set.
fn valid(v: Option<Result<&[u8], ()>>) -> Option<&[u8]> {
    v.and_then(Result::ok)
}

/// `[A-Za-z0-9_.+-]{1,32}`: an id segment or an app name.
fn is_name(s: &[u8]) -> bool {
    (1..=MAX_SEGMENT_LEN).contains(&s.len())
        && s.iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
}

/// An integer from 0 to 100, in decimal digits only (no sign, no point).
fn percent(s: &[u8]) -> Option<u8> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    // Leading zeros are fine; anything that is still long is over 100.
    let digits = &s[s.iter().position(|&b| b != b'0').unwrap_or(s.len())..];
    if digits.len() > 3 {
        return None;
    }
    let n = digits
        .iter()
        .fold(0u16, |n, &d| n * 10 + u16::from(d - b'0'));
    u8::try_from(n).ok().filter(|&n| n <= 100)
}

/// Checks and decodes `msg` or `title`: encoded size, base64, decoded size,
/// UTF-8, then no C0, DEL or C1 control characters. `Some(None)` when the
/// key is absent; `None` when it fails, which rejects the report.
#[allow(clippy::option_option)]
fn text(
    value: Option<Result<&[u8], ()>>,
    max_encoded: usize,
    max_decoded: usize,
) -> Option<Option<String>> {
    let Some(value) = value else {
        return Some(None);
    };
    let value = value.ok()?;
    if value.len() > max_encoded {
        return None;
    }
    let bytes = base64::decode(value)?;
    if bytes.len() > max_decoded {
        return None;
    }
    let s = String::from_utf8(bytes).ok()?;
    if s.chars().any(char::is_control) {
        return None;
    }
    // An empty text says nothing; store it as absent.
    Some((!s.is_empty()).then_some(s))
}

#[cfg(test)]
mod tests;
