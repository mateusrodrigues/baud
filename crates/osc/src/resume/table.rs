//! A block's program resume records.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use super::{Action, Authenticated, Ignored, Invalid, ResumeReport};

/// The most records a table holds. A report from a new owner past this is
/// ignored ([`Ignored::TableFull`]); the records already there stay.
pub const MAX_RECORDS: usize = 64;
/// The most owners whose last accepted time a table remembers. Past this,
/// the oldest entries of owners without a record are forgotten.
pub const MAX_TRACKED_OWNERS: usize = 1024;
/// The most ancestors kept per record.
pub const MAX_ANCESTORS: usize = 64;

/// A process, told apart from a later one with the same pid by its start
/// time (in whatever unit the platform reports it; only equality matters).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Owner {
    pub pid: i32,
    pub start_time: u64,
}

/// What the server found out about a report's pid when it looked it up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerCheck {
    /// A live process of the server's user with this block's PTY as its
    /// controlling terminal.
    Valid(OwnerInfo),
    /// Not a valid owner: dead, another user's, or on another terminal.
    /// `Some` when the process exists, so its own records can be removed.
    Invalid(Option<Owner>),
}

/// A valid owner, as looked up when its report arrived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerInfo {
    pub owner: Owner,
    pub uid: u32,
    /// Its parent, grandparent and so on, nearest first.
    pub ancestors: Vec<Owner>,
    /// Its working directory, used when the report has no `cwd`.
    pub cwd: Option<PathBuf>,
    /// Whether it is the PTY's first process.
    pub first_on_pty: bool,
}

/// Where a record's `cwd` came from. It matters for what the resume engine
/// does when the folder is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CwdSource {
    /// The report's `cwd`.
    Report,
    /// The owner's working directory when the report was accepted.
    Process,
}

impl CwdSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Report => "report",
            Self::Process => "process",
        }
    }
}

/// One owner's resume command. Its `Debug` output leaves out `argv` and
/// `cwd`, which may hold secrets.
#[derive(Clone, PartialEq, Eq)]
pub struct ResumeRecord {
    pub owner: Owner,
    /// The owner's ancestors when the report was accepted, nearest first.
    /// The resume engine picks the record whose owner is outermost.
    pub ancestors: Vec<Owner>,
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub cwd_source: Option<CwdSource>,
    /// The user that accepted it: the server's, and the owner's.
    pub uid: u32,
    pub first_on_pty: bool,
    /// The server clock when it was accepted, in seconds since the epoch.
    pub accepted_at: u64,
    /// Whether the resume engine has tried it. Always false here; a record
    /// is tried at most once.
    pub attempted: bool,
}

impl fmt::Debug for ResumeRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResumeRecord")
            .field("owner", &self.owner)
            .field("ancestors", &self.ancestors)
            .field("argv", &format_args!("<{} elements>", self.argv.len()))
            .field(
                "cwd",
                &self.cwd.as_ref().map(|_| format_args!("<redacted>")),
            )
            .field("cwd_source", &self.cwd_source)
            .field("uid", &self.uid)
            .field("first_on_pty", &self.first_on_pty)
            .field("accepted_at", &self.accepted_at)
            .field("attempted", &self.attempted)
            .finish()
    }
}

/// One record's change: set to `record`, or removed (`None`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeChange {
    pub owner: Owner,
    pub record: Option<ResumeRecord>,
}

/// What [`ResumeTable::apply`] did with a report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// Stored or cleared. The changes may be empty (a `clear` with no
    /// record).
    Accepted(Vec<ResumeChange>),
    /// Rejected after its MAC and time passed: the owner's records are
    /// removed (the changes), when the report named an owner.
    Rejected {
        reason: Invalid,
        changes: Vec<ResumeChange>,
    },
    /// Ignored; nothing changed.
    Ignored(Ignored),
}

impl Applied {
    /// The changes made, in order, for the caller to publish.
    pub fn changes(&self) -> &[ResumeChange] {
        match self {
            Self::Accepted(c) | Self::Rejected { changes: c, .. } => c,
            Self::Ignored(_) => &[],
        }
    }

    pub fn into_changes(self) -> Vec<ResumeChange> {
        match self {
            Self::Accepted(c) | Self::Rejected { changes: c, .. } => c,
            Self::Ignored(_) => Vec::new(),
        }
    }
}

/// A block's resume records, at most one per owner, plus the last
/// accepted `time` of each owner for the replay check (kept after its
/// record is cleared, while the owner lives).
///
/// Every method that changes the table returns what it changed, in order,
/// for the caller to publish; an empty list means nothing changed.
#[derive(Clone, Debug, Default)]
pub struct ResumeTable {
    records: BTreeMap<Owner, ResumeRecord>,
    last_time: BTreeMap<Owner, u64>,
}

impl ResumeTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies a sequence that passed its MAC and time checks. `owner` is
    /// what the server found for its pid (`None` if it didn't look, which
    /// counts as no valid owner); `now` is the server clock.
    ///
    /// The replay check runs first: a `time` earlier than the owner's last
    /// accepted one is ignored, and changes nothing. Then a valid report
    /// from a valid owner is accepted (`argv` replaces the owner's record,
    /// `clear` removes it), and anything else is rejected and removes the
    /// owner's records. A report without a usable pid removes nothing.
    pub fn apply(&mut self, auth: Authenticated, owner: Option<OwnerCheck>, now: u64) -> Applied {
        let Authenticated { time, pid, report } = auth;
        let Some(pid) = pid else {
            return Applied::Rejected {
                reason: report.err().unwrap_or(Invalid::NoOwner),
                changes: Vec::new(),
            };
        };
        let owner = match owner {
            Some(OwnerCheck::Valid(info)) if info.owner.pid == pid => OwnerCheck::Valid(info),
            Some(OwnerCheck::Invalid(Some(o))) if o.pid == pid => OwnerCheck::Invalid(Some(o)),
            _ => OwnerCheck::Invalid(None),
        };

        // Replay: against this owner's last accepted time, or, when the
        // owner is unknown, against any owner with this pid.
        let last = match &owner {
            OwnerCheck::Valid(OwnerInfo { owner, .. }) | OwnerCheck::Invalid(Some(owner)) => {
                self.last_time.get(owner).copied()
            }
            OwnerCheck::Invalid(None) => self
                .last_time
                .iter()
                .filter(|(o, _)| o.pid == pid)
                .map(|(_, &t)| t)
                .max(),
        };
        if last.is_some_and(|last| time < last) {
            return Applied::Ignored(Ignored::Replayed);
        }

        match (report, owner) {
            (Ok(report), OwnerCheck::Valid(info)) => self.accept(report, info, now),
            (report, owner) => {
                let reason = report.err().unwrap_or(Invalid::NoOwner);
                let changes = match owner {
                    OwnerCheck::Valid(OwnerInfo { owner, .. })
                    | OwnerCheck::Invalid(Some(owner)) => self.remove_where(|o| *o == owner),
                    OwnerCheck::Invalid(None) => self.remove_where(|o| o.pid == pid),
                };
                Applied::Rejected { reason, changes }
            }
        }
    }

    fn accept(&mut self, report: ResumeReport, info: OwnerInfo, now: u64) -> Applied {
        let owner = info.owner;
        if matches!(report.action, Action::Set { .. })
            && !self.records.contains_key(&owner)
            && self.records.len() >= MAX_RECORDS
        {
            return Applied::Ignored(Ignored::TableFull);
        }
        self.note_time(owner, report.time);
        let changes = match report.action {
            Action::Clear => self.remove_where(|o| *o == owner),
            Action::Set { argv, cwd } => {
                let (cwd, cwd_source) = match (cwd, info.cwd) {
                    (Some(c), _) => (Some(PathBuf::from(c)), Some(CwdSource::Report)),
                    (None, Some(c)) => (Some(c), Some(CwdSource::Process)),
                    (None, None) => (None, None),
                };
                let mut ancestors = info.ancestors;
                ancestors.truncate(MAX_ANCESTORS);
                let record = ResumeRecord {
                    owner,
                    ancestors,
                    argv,
                    cwd,
                    cwd_source,
                    uid: info.uid,
                    first_on_pty: info.first_on_pty,
                    accepted_at: now,
                    attempted: false,
                };
                self.records.insert(owner, record.clone());
                vec![ResumeChange {
                    owner,
                    record: Some(record),
                }]
            }
        };
        Applied::Accepted(changes)
    }

    /// The owner exited while the block lives: its record goes, and so does
    /// its last accepted time (a new process with its pid is another
    /// owner).
    pub fn owner_exited(&mut self, owner: Owner) -> Vec<ResumeChange> {
        self.last_time.remove(&owner);
        self.remove_where(|o| *o == owner)
    }

    /// A person closed the pane on purpose: every record goes.
    pub fn close(&mut self) -> Vec<ResumeChange> {
        self.last_time.clear();
        self.remove_where(|_| true)
    }

    pub fn get(&self, owner: &Owner) -> Option<&ResumeRecord> {
        self.records.get(owner)
    }

    /// Every record, by owner.
    pub fn iter(&self) -> impl Iterator<Item = &ResumeRecord> {
        self.records.values()
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The last accepted `time` for `owner`.
    pub fn last_time(&self, owner: &Owner) -> Option<u64> {
        self.last_time.get(owner).copied()
    }

    fn note_time(&mut self, owner: Owner, time: u64) {
        if !self.last_time.contains_key(&owner) && self.last_time.len() >= MAX_TRACKED_OWNERS {
            // Forget the stalest owner without a record. Records are capped
            // well below this, so there always is one.
            let stalest = self
                .last_time
                .iter()
                .filter(|(o, _)| !self.records.contains_key(o))
                .min_by_key(|(_, t)| **t)
                .map(|(o, _)| *o);
            if let Some(o) = stalest {
                self.last_time.remove(&o);
            }
        }
        self.last_time.insert(owner, time);
    }

    fn remove_where(&mut self, f: impl Fn(&Owner) -> bool) -> Vec<ResumeChange> {
        let owners: Vec<Owner> = self.records.keys().filter(|o| f(o)).copied().collect();
        owners
            .into_iter()
            .map(|owner| {
                self.records.remove(&owner);
                ResumeChange {
                    owner,
                    record: None,
                }
            })
            .collect()
    }
}
