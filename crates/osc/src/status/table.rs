//! A block's program status records.

use std::collections::BTreeMap;

use super::{App, IdPath, Kind, ReportState, StatusReport, StatusState};

/// The most records a table holds. A report for a new id past this evicts
/// the record updated least recently.
pub const MAX_RECORDS: usize = 256;

/// One record: what the last report for its id said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusRecord {
    pub state: StatusState,
    pub kind: Option<Kind>,
    /// Absent means indeterminate.
    pub progress: Option<u8>,
    /// This record's own `app`. Records without one inherit their nearest
    /// ancestor's when read ([`StatusTable::app`]).
    pub app: Option<App>,
    pub title: Option<String>,
    pub msg: Option<String>,
    /// When the record was last set, from the table's counter: higher is
    /// newer, and every report that sets a record gives it a new value, so
    /// two reads with the same `seq` saw the same report.
    pub seq: u64,
}

/// One record's change: set to `record`, or removed (`None`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusChange {
    pub id: IdPath,
    pub record: Option<StatusRecord>,
}

/// An OSC 9;4 progress report, already parsed. Until a block's first OSC
/// 7501 report it drives the root record; after that it is ignored until
/// [`StatusTable::reset`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressReport {
    /// No progress: removes the root record.
    Remove,
    /// Working, at this percentage, or indeterminate (`None`).
    Working(Option<u8>),
    /// The error state.
    Error,
}

/// A block's status records, keyed by [`IdPath`] (the empty path is the
/// root record).
///
/// Every method that changes the table returns the changes it made, in
/// order, for the caller to publish; an empty list means nothing changed.
#[derive(Clone, Debug, Default)]
pub struct StatusTable {
    records: BTreeMap<IdPath, StatusRecord>,
    seq: u64,
    /// An OSC 7501 report arrived since the last reset: OSC 9;4 is ignored.
    seen_7501: bool,
}

impl StatusTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies a report: replaces its record whole, or for `clear` removes
    /// the record and every record below it (all of them for the root).
    pub fn apply(&mut self, report: StatusReport) -> Vec<StatusChange> {
        self.seen_7501 = true;
        let StatusReport {
            id,
            state,
            kind,
            progress,
            app,
            title,
            msg,
        } = report;
        match state {
            ReportState::Clear => self.remove_where(|rid, _| id.contains(rid)),
            ReportState::Set(state) => self.set(
                id,
                StatusRecord {
                    state,
                    kind,
                    progress,
                    app,
                    title,
                    msg,
                    seq: 0,
                },
            ),
        }
    }

    /// Applies an OSC 9;4 progress report to the root record, unless an OSC
    /// 7501 report has arrived since the last [`reset`](Self::reset).
    pub fn apply_progress(&mut self, progress: ProgressReport) -> Vec<StatusChange> {
        if self.seen_7501 {
            return Vec::new();
        }
        let state = match progress {
            ProgressReport::Remove => {
                return self.remove_where(|id, _| id.is_root());
            }
            ProgressReport::Working(p) => (StatusState::Working, p.filter(|&p| p <= 100)),
            ProgressReport::Error => (StatusState::Error, None),
        };
        self.set(
            IdPath::root(),
            StatusRecord {
                state: state.0,
                kind: None,
                progress: state.1,
                app: None,
                title: None,
                msg: None,
                seq: 0,
            },
        )
    }

    /// A new shell prompt (OSC 133 A): removes idle, working and blocked
    /// records.
    pub fn prompt(&mut self) -> Vec<StatusChange> {
        self.remove_where(|_, r| r.state.is_transient())
    }

    /// The pane's first process exited: removes idle, working and blocked
    /// records, as [`prompt`](Self::prompt) does.
    pub fn process_exited(&mut self) -> Vec<StatusChange> {
        self.prompt()
    }

    /// A person viewed the pane: removes done and error records.
    pub fn viewed(&mut self) -> Vec<StatusChange> {
        self.remove_where(|_, r| !r.state.is_transient())
    }

    /// A full reset (RIS): removes every record, and OSC 9;4 drives the
    /// root record again.
    pub fn reset(&mut self) -> Vec<StatusChange> {
        self.seen_7501 = false;
        self.remove_where(|_, _| true)
    }

    /// The block's rolled-up state: its most urgent record's, or `None`
    /// without records.
    pub fn rolled_up(&self) -> Option<StatusState> {
        roll_up(self.records.values().map(|r| r.state))
    }

    pub fn get(&self, id: &IdPath) -> Option<&StatusRecord> {
        self.records.get(id)
    }

    /// The `app` that applies to `id`: its record's own, else its nearest
    /// ancestor's that has one. Ancestors without records are skipped.
    pub fn app(&self, id: &IdPath) -> Option<&App> {
        let mut at = Some(id.clone());
        while let Some(id) = at {
            if let Some(app) = self.records.get(&id).and_then(|r| r.app.as_ref()) {
                return Some(app);
            }
            at = id.parent();
        }
        None
    }

    /// Every record, by id (the root first, then each record before the
    /// ones below it).
    pub fn iter(&self) -> impl Iterator<Item = (&IdPath, &StatusRecord)> {
        self.records.iter()
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    fn set(&mut self, id: IdPath, mut record: StatusRecord) -> Vec<StatusChange> {
        self.seq += 1;
        record.seq = self.seq;
        let mut changes = Vec::new();
        if !self.records.contains_key(&id) && self.records.len() >= MAX_RECORDS {
            let oldest = self
                .records
                .iter()
                .min_by_key(|(_, r)| r.seq)
                .map(|(id, _)| id.clone());
            if let Some(oldest) = oldest {
                self.records.remove(&oldest);
                changes.push(StatusChange {
                    id: oldest,
                    record: None,
                });
            }
        }
        self.records.insert(id.clone(), record.clone());
        changes.push(StatusChange {
            id,
            record: Some(record),
        });
        changes
    }

    fn remove_where(&mut self, f: impl Fn(&IdPath, &StatusRecord) -> bool) -> Vec<StatusChange> {
        let ids: Vec<IdPath> = self
            .records
            .iter()
            .filter(|(id, r)| f(id, r))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            self.records.remove(id);
        }
        ids.into_iter()
            .map(|id| StatusChange { id, record: None })
            .collect()
    }
}

/// The most urgent of `states` (blocked, then error, then working, then
/// done, then idle), or `None` if there are none. Blocks roll up their
/// records this way, and windows and sessions their blocks.
pub fn roll_up(states: impl IntoIterator<Item = StatusState>) -> Option<StatusState> {
    states.into_iter().max_by_key(|s| s.urgency())
}
