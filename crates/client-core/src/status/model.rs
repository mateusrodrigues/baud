//! Every block's status records, and the roll-ups badges show.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use baud_osc::status::{App, IdPath, Kind, MAX_RECORDS, StatusChange, StatusRecord, StatusState};

use super::text::{MAX_TEXT_CHARS, sanitize};
use super::{BlockId, SessionId, WindowId};

/// The longest caption a [`Summary`] carries, in characters. Shells cut it
/// further to the width they have.
const CAPTION_CHARS: usize = 120;

/// The words for a state in chrome, after the design system: the blocked
/// badge reads "needs you". Accessible names put the program first
/// ("codex, needs you"; see [`Summary::accessible_label`]).
pub fn state_label(state: StatusState) -> &'static str {
    match state {
        StatusState::Blocked => "needs you",
        StatusState::Error => "error",
        StatusState::Working => "working",
        StatusState::Done => "done",
        StatusState::Idle => "idle",
    }
}

#[derive(Clone, Debug)]
struct BlockEntry {
    session: SessionId,
    window: WindowId,
    records: BTreeMap<IdPath, StatusRecord>,
}

impl BlockEntry {
    fn rolled_up(&self) -> Option<StatusState> {
        baud_osc::status::roll_up(self.records.values().map(|r| r.state))
    }

    /// The record that speaks for the block: the most urgent, and of those
    /// the one set last.
    fn top(&self) -> Option<(&IdPath, &StatusRecord)> {
        self.records
            .iter()
            .max_by_key(|(_, r)| (r.state.urgency(), r.seq))
    }

    /// The `app` that applies to `id`: its own, else its nearest
    /// ancestor's, as the spec reads it.
    fn app(&self, id: &IdPath) -> Option<&App> {
        let mut at = Some(id.clone());
        while let Some(id) = at {
            if let Some(app) = self.records.get(&id).and_then(|r| r.app.as_ref()) {
                return Some(app);
            }
            at = id.parent();
        }
        None
    }
}

/// What one batch of changes did to a block, for the shell to redraw and
/// for [`Notifier::on_update`](super::Notifier::on_update).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusUpdate {
    pub block: BlockId,
    /// Where the block is now.
    pub session: SessionId,
    pub window: WindowId,
    /// Where it was, when the batch moved it: the old window's and
    /// session's badges need redrawing too.
    pub moved_from: Option<(SessionId, WindowId)>,
    /// The block's rolled-up state before and after.
    pub before: Option<StatusState>,
    pub after: Option<StatusState>,
    /// Records the batch set and that are still there after it, in the
    /// order they were first set. A record set and then removed within the
    /// batch is in `removed` only: it was resolved before anyone saw it.
    pub set: Vec<IdPath>,
    /// Records that were there before the batch and are gone after it.
    pub removed: Vec<IdPath>,
    /// The batch is a full read of the block's table (on attach, or after
    /// the event stream lagged), not news: the records in it may have been
    /// there for a long time.
    pub snapshot: bool,
}

impl StatusUpdate {
    /// Whether the batch changed anything a shell shows.
    pub fn is_empty(&self) -> bool {
        self.moved_from.is_none() && self.set.is_empty() && self.removed.is_empty()
    }
}

/// What a block, window or session shows: its rolled-up state and the
/// record behind it. Tab indicators, session rows and badges draw this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    /// The rolled-up state.
    pub state: StatusState,
    /// The record behind it: the most urgent one, and of those the one set
    /// last.
    pub block: BlockId,
    pub id: IdPath,
    /// That record's program (its own `app`, else its nearest ancestor's).
    pub app: Option<String>,
    pub kind: Option<Kind>,
    /// Percentage, for working and blocked; absent means indeterminate.
    pub progress: Option<u8>,
    /// What it is doing, for a caption line: its `msg`, else its `title`,
    /// sanitized and cut to 120 characters.
    pub caption: Option<String>,
    /// How many blocks in it are blocked (0 or 1 for a block).
    pub blocked_blocks: usize,
}

impl Summary {
    /// The indicator's accessible name: the program and the state, "codex,
    /// needs you", or just the state when no program is named.
    pub fn accessible_label(&self) -> String {
        match &self.app {
            Some(app) => format!("{app}, {}", state_label(self.state)),
            None => state_label(self.state).to_owned(),
        }
    }
}

/// One record, with what a prompt or notification needs to say where it
/// came from. Text is sanitized (see [`sanitize`]); `msg` and `title` are
/// kept up to [`MAX_TEXT_CHARS`] and cut further by whoever shows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordView {
    pub session: SessionId,
    pub window: WindowId,
    pub block: BlockId,
    pub id: IdPath,
    /// The server's number for the record (`seq` in status events): a
    /// quick reply names it, and the server types the reply only while the
    /// same record is current (#68).
    pub seq: u64,
    pub state: StatusState,
    pub kind: Option<Kind>,
    pub progress: Option<u8>,
    /// The program, inherited from an ancestor record when the record has
    /// none.
    pub app: Option<String>,
    pub title: Option<String>,
    pub msg: Option<String>,
    /// Where it came from, "devbox · api / tests": the host, the session's
    /// label (else its id) and the window's label, when known.
    pub origin: String,
}

impl RecordView {
    /// Who is asking, as the person names it: the program's `app`, else the
    /// record's title, else "A program".
    pub fn program(&self) -> &str {
        self.app
            .as_deref()
            .or(self.title.as_deref())
            .unwrap_or("A program")
    }

    /// One line saying what the program wants, from the program and its
    /// message, cut to `max_chars`: "codex: Apply 3 changes?". Without a
    /// message it is the badge's words: "codex needs you".
    pub fn headline(&self, max_chars: usize) -> String {
        let line = match &self.msg {
            Some(msg) => format!("{}: {msg}", self.program()),
            None => format!("{} {}", self.program(), state_label(self.state)),
        };
        // Parts are sanitized already; this only cuts.
        sanitize(&line, max_chars)
    }

    /// Whether a quick reply may be offered: blocked on a permission or a
    /// question. `auth` never gets one; it opens the terminal.
    pub fn quick_reply(&self) -> bool {
        self.state == StatusState::Blocked
            && matches!(self.kind, Some(Kind::Permission | Kind::Question))
    }
}

/// Every block's status records as one client knows them, fed with the
/// server's status events, and the roll-ups that badges show.
///
/// One model per server connection. Blocks without records aren't kept, so
/// memory follows what programs report: at most [`MAX_RECORDS`] records per
/// block, as on the server.
#[derive(Clone, Debug, Default)]
pub struct StatusModel {
    host: Option<String>,
    blocks: BTreeMap<BlockId, BlockEntry>,
    session_labels: HashMap<SessionId, String>,
    window_labels: HashMap<WindowId, String>,
}

impl StatusModel {
    pub fn new() -> Self {
        Self::default()
    }

    /// The host's name as the person knows it (the first part of a
    /// [`RecordView::origin`]).
    pub fn set_host(&mut self, host: Option<String>) {
        self.host = host;
    }

    pub fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    /// A session's label (`None` to remove it); origins fall back to the
    /// session's id without one.
    pub fn set_session_label(&mut self, session: SessionId, label: Option<String>) {
        match label {
            Some(l) => self.session_labels.insert(session, l),
            None => self.session_labels.remove(&session),
        };
    }

    /// A window's (tab's) label (`None` to remove it).
    pub fn set_window_label(&mut self, window: WindowId, label: Option<String>) {
        match label {
            Some(l) => self.window_labels.insert(window, l),
            None => self.window_labels.remove(&window),
        };
    }

    /// Applies one status event: the block's records set or removed, in
    /// order, as the server sent them. The event also says where the block
    /// is now, which moves it if it was somewhere else.
    ///
    /// A removal of a record that isn't there is ignored. The server's own
    /// rolled-up state isn't needed: the model computes it from the records.
    pub fn apply(
        &mut self,
        session: SessionId,
        window: WindowId,
        block: BlockId,
        changes: impl IntoIterator<Item = StatusChange>,
    ) -> StatusUpdate {
        self.apply_inner(session, window, block, changes, false)
    }

    /// Replaces a block's whole table with `records`, as read from the
    /// server on attach or after the event stream lagged. The update is
    /// marked [`snapshot`](StatusUpdate::snapshot).
    pub fn replace_block(
        &mut self,
        session: SessionId,
        window: WindowId,
        block: BlockId,
        records: impl IntoIterator<Item = (IdPath, StatusRecord)>,
    ) -> StatusUpdate {
        let mut changes: Vec<StatusChange> = self
            .blocks
            .get(&block)
            .map(|e| {
                e.records
                    .keys()
                    .map(|id| StatusChange {
                        id: id.clone(),
                        record: None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        changes.extend(records.into_iter().map(|(id, record)| StatusChange {
            id,
            record: Some(record),
        }));
        self.apply_inner(session, window, block, changes, true)
    }

    fn apply_inner(
        &mut self,
        session: SessionId,
        window: WindowId,
        block: BlockId,
        changes: impl IntoIterator<Item = StatusChange>,
        snapshot: bool,
    ) -> StatusUpdate {
        let entry = self
            .blocks
            .entry(block.clone())
            .or_insert_with(|| BlockEntry {
                session: session.clone(),
                window: window.clone(),
                records: BTreeMap::new(),
            });
        let moved_from = (entry.session != session || entry.window != window).then(|| {
            (
                std::mem::replace(&mut entry.session, session.clone()),
                std::mem::replace(&mut entry.window, window.clone()),
            )
        });
        let before = entry.rolled_up();
        let had: BTreeSet<IdPath> = entry.records.keys().cloned().collect();
        let mut set: Vec<IdPath> = Vec::new();
        for change in changes {
            match change.record {
                Some(record) => {
                    if !entry.records.contains_key(&change.id) && entry.records.len() >= MAX_RECORDS
                    {
                        // The server never sends more; if it does, keep the
                        // newest, as it would.
                        let oldest = entry
                            .records
                            .iter()
                            .min_by_key(|(_, r)| r.seq)
                            .map(|(id, _)| id.clone());
                        if let Some(oldest) = oldest {
                            entry.records.remove(&oldest);
                        }
                    }
                    entry.records.insert(change.id.clone(), record);
                    if !set.contains(&change.id) {
                        set.push(change.id);
                    }
                }
                None => {
                    entry.records.remove(&change.id);
                }
            }
        }
        set.retain(|id| entry.records.contains_key(id));
        let removed: Vec<IdPath> = had
            .into_iter()
            .filter(|id| !entry.records.contains_key(id))
            .collect();
        let after = entry.rolled_up();
        if entry.records.is_empty() {
            self.blocks.remove(&block);
        }
        StatusUpdate {
            block,
            session,
            window,
            moved_from,
            before,
            after,
            set,
            removed,
            snapshot,
        }
    }

    /// The block moved to another window or session (the server's
    /// `BlockMoved`). `None` if the model has no records for it or it
    /// didn't move.
    pub fn move_block(
        &mut self,
        block: &BlockId,
        session: SessionId,
        window: WindowId,
    ) -> Option<StatusUpdate> {
        let entry = self.blocks.get(block)?;
        if entry.session == session && entry.window == window {
            return None;
        }
        Some(self.apply(session, window, block.clone(), []))
    }

    /// The block closed: its records go. `None` if it had none.
    pub fn remove_block(&mut self, block: &BlockId) -> Option<StatusUpdate> {
        let entry = self.blocks.remove(block)?;
        let before = entry.rolled_up();
        Some(StatusUpdate {
            block: block.clone(),
            session: entry.session,
            window: entry.window,
            moved_from: None,
            before,
            after: None,
            set: Vec::new(),
            removed: entry.records.into_keys().collect(),
            snapshot: false,
        })
    }

    /// The window closed: its blocks' records go, and its label.
    pub fn remove_window(&mut self, window: &WindowId) -> Vec<StatusUpdate> {
        self.window_labels.remove(window);
        let blocks: Vec<BlockId> = self
            .blocks
            .iter()
            .filter(|(_, e)| &e.window == window)
            .map(|(b, _)| b.clone())
            .collect();
        blocks.iter().filter_map(|b| self.remove_block(b)).collect()
    }

    /// The session closed: its blocks' records go, and its label.
    pub fn remove_session(&mut self, session: &SessionId) -> Vec<StatusUpdate> {
        self.session_labels.remove(session);
        let blocks: Vec<BlockId> = self
            .blocks
            .iter()
            .filter(|(_, e)| &e.session == session)
            .map(|(b, _)| b.clone())
            .collect();
        blocks.iter().filter_map(|b| self.remove_block(b)).collect()
    }

    /// The connection closed: everything goes. Returns an update per block
    /// that had records.
    pub fn clear(&mut self) -> Vec<StatusUpdate> {
        self.session_labels.clear();
        self.window_labels.clear();
        let blocks: Vec<BlockId> = self.blocks.keys().cloned().collect();
        blocks.iter().filter_map(|b| self.remove_block(b)).collect()
    }

    // ---- Reading ----

    /// The block's rolled-up state, `None` with no records.
    pub fn block_state(&self, block: &BlockId) -> Option<StatusState> {
        self.blocks.get(block)?.rolled_up()
    }

    /// The window's rolled-up state: the most urgent of its blocks'.
    pub fn window_state(&self, window: &WindowId) -> Option<StatusState> {
        self.window_summary(window).map(|s| s.state)
    }

    /// The session's rolled-up state: the most urgent of its blocks'.
    pub fn session_state(&self, session: &SessionId) -> Option<StatusState> {
        self.session_summary(session).map(|s| s.state)
    }

    /// The blocks with records.
    pub fn blocks(&self) -> impl Iterator<Item = &BlockId> {
        self.blocks.keys()
    }

    /// Where the block is, if it has records.
    pub fn placement(&self, block: &BlockId) -> Option<(&SessionId, &WindowId)> {
        self.blocks.get(block).map(|e| (&e.session, &e.window))
    }

    /// The block's records, by id (the root first, then each record before
    /// the ones below it).
    pub fn records(&self, block: &BlockId) -> impl Iterator<Item = (&IdPath, &StatusRecord)> {
        self.blocks
            .get(block)
            .into_iter()
            .flat_map(|e| e.records.iter())
    }

    pub fn record(&self, block: &BlockId, id: &IdPath) -> Option<&StatusRecord> {
        self.blocks.get(block)?.records.get(id)
    }

    /// The `app` that applies to a record: its own, else its nearest
    /// ancestor's.
    pub fn app(&self, block: &BlockId, id: &IdPath) -> Option<&App> {
        self.blocks.get(block)?.app(id)
    }

    /// What the block's indicator shows.
    pub fn block_summary(&self, block: &BlockId) -> Option<Summary> {
        self.summary(|b, _| b == block)
    }

    /// What the window's tab indicator shows.
    pub fn window_summary(&self, window: &WindowId) -> Option<Summary> {
        self.summary(|_, e| &e.window == window)
    }

    /// What the session's row and badge show.
    pub fn session_summary(&self, session: &SessionId) -> Option<Summary> {
        self.summary(|_, e| &e.session == session)
    }

    fn summary(&self, pick: impl Fn(&BlockId, &BlockEntry) -> bool) -> Option<Summary> {
        let mut best: Option<(&BlockId, &BlockEntry, &IdPath, &StatusRecord)> = None;
        let mut blocked_blocks = 0;
        for (block, entry) in self.blocks.iter().filter(|(b, e)| pick(b, e)) {
            let Some((id, record)) = entry.top() else {
                continue;
            };
            if record.state == StatusState::Blocked {
                blocked_blocks += 1;
            }
            // Across blocks seq numbers aren't comparable; ties keep the
            // first block in id order, so the answer is stable.
            if best.is_none_or(|(_, _, _, b)| record.state.urgency() > b.state.urgency()) {
                best = Some((block, entry, id, record));
            }
        }
        let (block, entry, id, record) = best?;
        Some(Summary {
            state: record.state,
            block: block.clone(),
            id: id.clone(),
            app: entry.app(id).map(|a| a.as_str().to_owned()),
            kind: record.kind,
            progress: record.progress,
            caption: record
                .msg
                .as_deref()
                .or(record.title.as_deref())
                .map(|t| sanitize(t, CAPTION_CHARS)),
            blocked_blocks,
        })
    }

    /// Sessions with records, most urgent first (then by id), for lists
    /// that lead with what needs the person.
    pub fn sessions_by_urgency(&self) -> Vec<(SessionId, StatusState)> {
        let sessions: BTreeSet<&SessionId> = self.blocks.values().map(|e| &e.session).collect();
        let mut out: Vec<(SessionId, StatusState)> = sessions
            .into_iter()
            .filter_map(|s| Some((s.clone(), self.session_state(s)?)))
            .collect();
        out.sort_by(|a, b| {
            b.1.urgency()
                .cmp(&a.1.urgency())
                .then_with(|| a.0.cmp(&b.0))
        });
        out
    }

    /// How many sessions are blocked: the app icon's badge count.
    pub fn blocked_sessions(&self) -> usize {
        self.sessions_by_urgency()
            .iter()
            .filter(|(_, s)| *s == StatusState::Blocked)
            .count()
    }

    /// One record with where it came from; `None` if it isn't there.
    pub fn view(&self, block: &BlockId, id: &IdPath) -> Option<RecordView> {
        let entry = self.blocks.get(block)?;
        let record = entry.records.get(id)?;
        let text = |t: &Option<String>| t.as_deref().map(|t| sanitize(t, MAX_TEXT_CHARS));
        Some(RecordView {
            session: entry.session.clone(),
            window: entry.window.clone(),
            block: block.clone(),
            id: id.clone(),
            seq: record.seq,
            state: record.state,
            kind: record.kind,
            progress: record.progress,
            app: entry.app(id).map(|a| a.as_str().to_owned()),
            title: text(&record.title),
            msg: text(&record.msg),
            origin: self.origin(&entry.session, &entry.window),
        })
    }

    /// The block's blocked prompt: its blocked record set last, if any.
    pub fn blocked_prompt(&self, block: &BlockId) -> Option<RecordView> {
        let entry = self.blocks.get(block)?;
        let (id, _) = entry
            .records
            .iter()
            .filter(|(_, r)| r.state == StatusState::Blocked)
            .max_by_key(|(_, r)| r.seq)?;
        self.view(block, id)
    }

    /// Every block's blocked prompt, by block id: the "Needs you" group.
    pub fn blocked_prompts(&self) -> Vec<RecordView> {
        self.blocks
            .keys()
            .filter_map(|b| self.blocked_prompt(b))
            .collect()
    }

    /// "host · session / tab", leaving out what isn't known.
    fn origin(&self, session: &SessionId, window: &WindowId) -> String {
        let session_name = self
            .session_labels
            .get(session)
            .map_or(session.as_str(), String::as_str);
        let mut place = sanitize(session_name, 64);
        if let Some(tab) = self.window_labels.get(window) {
            place.push_str(" / ");
            place.push_str(&sanitize(tab, 64));
        }
        match &self.host {
            Some(host) => format!("{} · {place}", sanitize(host, 64)),
            None => place,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    pub(crate) fn rec(state: StatusState, seq: u64) -> StatusRecord {
        StatusRecord {
            state,
            kind: None,
            progress: None,
            app: None,
            title: None,
            msg: None,
            seq,
        }
    }

    pub(crate) fn id(s: &str) -> IdPath {
        if s.is_empty() {
            IdPath::root()
        } else {
            IdPath::parse(s.as_bytes()).unwrap()
        }
    }

    fn set(i: &str, r: StatusRecord) -> StatusChange {
        StatusChange {
            id: id(i),
            record: Some(r),
        }
    }

    fn clear(i: &str) -> StatusChange {
        StatusChange {
            id: id(i),
            record: None,
        }
    }

    fn put(
        m: &mut StatusModel,
        s: &str,
        w: &str,
        b: &str,
        changes: Vec<StatusChange>,
    ) -> StatusUpdate {
        m.apply(s.into(), w.into(), b.into(), changes)
    }

    #[test]
    fn a_block_rolls_up_to_its_most_urgent_record() {
        let mut m = StatusModel::new();
        let u = put(
            &mut m,
            "s",
            "w",
            "b",
            vec![
                set("", rec(StatusState::Done, 1)),
                set("a", rec(StatusState::Working, 2)),
            ],
        );
        assert_eq!(u.before, None);
        assert_eq!(u.after, Some(StatusState::Working));
        assert_eq!(u.set, vec![id(""), id("a")]);
        let u = put(
            &mut m,
            "s",
            "w",
            "b",
            vec![set("a/b", rec(StatusState::Error, 3))],
        );
        assert_eq!(u.after, Some(StatusState::Error));
        let u = put(
            &mut m,
            "s",
            "w",
            "b",
            vec![set("c", rec(StatusState::Blocked, 4))],
        );
        assert_eq!(u.after, Some(StatusState::Blocked));
        assert_eq!(m.block_state(&"b".into()), Some(StatusState::Blocked));
        let u = put(&mut m, "s", "w", "b", vec![clear("c"), clear("a/b")]);
        assert_eq!(u.removed, vec![id("a/b"), id("c")]);
        assert_eq!(u.after, Some(StatusState::Working));
    }

    #[test]
    fn windows_and_sessions_roll_up_their_blocks() {
        let mut m = StatusModel::new();
        put(
            &mut m,
            "s1",
            "w1",
            "b1",
            vec![set("", rec(StatusState::Working, 1))],
        );
        put(
            &mut m,
            "s1",
            "w1",
            "b2",
            vec![set("", rec(StatusState::Done, 1))],
        );
        put(
            &mut m,
            "s1",
            "w2",
            "b3",
            vec![set("", rec(StatusState::Error, 1))],
        );
        put(
            &mut m,
            "s2",
            "w3",
            "b4",
            vec![set("", rec(StatusState::Blocked, 1))],
        );
        put(
            &mut m,
            "s3",
            "w4",
            "b5",
            vec![set("", rec(StatusState::Idle, 1))],
        );
        assert_eq!(m.window_state(&"w1".into()), Some(StatusState::Working));
        assert_eq!(m.window_state(&"w2".into()), Some(StatusState::Error));
        assert_eq!(m.session_state(&"s1".into()), Some(StatusState::Error));
        assert_eq!(m.session_state(&"s2".into()), Some(StatusState::Blocked));
        assert_eq!(m.session_state(&"nope".into()), None);
        assert_eq!(
            m.sessions_by_urgency(),
            vec![
                ("s2".into(), StatusState::Blocked),
                ("s1".into(), StatusState::Error),
                ("s3".into(), StatusState::Idle),
            ]
        );
        assert_eq!(m.blocked_sessions(), 1);
        let s = m.session_summary(&"s2".into()).unwrap();
        assert_eq!(s.blocked_blocks, 1);
        assert_eq!(s.block, BlockId::from("b4"));
    }

    #[test]
    fn the_summary_names_the_newest_most_urgent_record() {
        let mut m = StatusModel::new();
        let mut first = rec(StatusState::Blocked, 1);
        first.msg = Some("first".into());
        let mut second = rec(StatusState::Blocked, 2);
        second.msg = Some("second\u{202E}".into());
        second.kind = Some(Kind::Permission);
        let mut root = rec(StatusState::Working, 3);
        root.app = Some(App::parse(b"codex").unwrap());
        root.progress = Some(62);
        put(
            &mut m,
            "s",
            "w",
            "b",
            vec![set("x", first), set("x/y", second), set("", root)],
        );
        let s = m.block_summary(&"b".into()).unwrap();
        assert_eq!(s.state, StatusState::Blocked);
        assert_eq!(s.id, id("x/y"));
        assert_eq!(s.app.as_deref(), Some("codex"));
        assert_eq!(s.kind, Some(Kind::Permission));
        assert_eq!(s.caption.as_deref(), Some("second<U+202E>"));
        assert_eq!(s.accessible_label(), "codex, needs you");
    }

    #[test]
    fn caption_falls_back_to_the_title() {
        let mut m = StatusModel::new();
        let mut r = rec(StatusState::Working, 1);
        r.title = Some("tests".into());
        r.progress = Some(62);
        put(&mut m, "s", "w", "b", vec![set("", r)]);
        let s = m.window_summary(&"w".into()).unwrap();
        assert_eq!(s.caption.as_deref(), Some("tests"));
        assert_eq!(s.progress, Some(62));
        assert_eq!(s.accessible_label(), "working");
    }

    #[test]
    fn a_record_set_and_cleared_in_one_batch_is_only_removed_if_it_was_there() {
        let mut m = StatusModel::new();
        let u = put(
            &mut m,
            "s",
            "w",
            "b",
            vec![set("a", rec(StatusState::Blocked, 1)), clear("a")],
        );
        assert!(u.set.is_empty());
        assert!(u.removed.is_empty());
        assert!(u.is_empty());
        assert_eq!(m.block_state(&"b".into()), None);
        // Removing what isn't there is ignored.
        let u = put(&mut m, "s", "w", "b", vec![clear("zzz")]);
        assert!(u.is_empty());
    }

    #[test]
    fn events_move_blocks() {
        let mut m = StatusModel::new();
        put(
            &mut m,
            "s1",
            "w1",
            "b",
            vec![set("", rec(StatusState::Blocked, 1))],
        );
        let u = put(&mut m, "s2", "w2", "b", vec![]);
        assert_eq!(u.moved_from, Some(("s1".into(), "w1".into())));
        assert_eq!(m.session_state(&"s1".into()), None);
        assert_eq!(m.session_state(&"s2".into()), Some(StatusState::Blocked));
        assert!(
            m.move_block(&"b".into(), "s2".into(), "w2".into())
                .is_none()
        );
        let u = m.move_block(&"b".into(), "s3".into(), "w3".into()).unwrap();
        assert_eq!(u.moved_from, Some(("s2".into(), "w2".into())));
        assert_eq!(m.placement(&"b".into()), Some((&"s3".into(), &"w3".into())));
        assert!(
            m.move_block(&"other".into(), "s".into(), "w".into())
                .is_none()
        );
    }

    #[test]
    fn closing_removes_records() {
        let mut m = StatusModel::new();
        put(
            &mut m,
            "s1",
            "w1",
            "b1",
            vec![set("", rec(StatusState::Done, 1))],
        );
        put(
            &mut m,
            "s1",
            "w2",
            "b2",
            vec![set("", rec(StatusState::Done, 1))],
        );
        put(
            &mut m,
            "s2",
            "w3",
            "b3",
            vec![set("a", rec(StatusState::Done, 1))],
        );
        let u = m.remove_block(&"b1".into()).unwrap();
        assert_eq!(u.removed, vec![id("")]);
        assert_eq!(u.after, None);
        assert!(m.remove_block(&"b1".into()).is_none());
        assert_eq!(m.remove_window(&"w2".into()).len(), 1);
        assert_eq!(m.remove_session(&"s2".into()).len(), 1);
        assert!(m.clear().is_empty());
        put(
            &mut m,
            "s1",
            "w1",
            "b1",
            vec![set("", rec(StatusState::Done, 1))],
        );
        assert_eq!(m.clear().len(), 1);
        assert_eq!(m.records(&"b1".into()).count(), 0);
    }

    #[test]
    fn a_snapshot_replaces_the_table() {
        let mut m = StatusModel::new();
        put(
            &mut m,
            "s",
            "w",
            "b",
            vec![
                set("a", rec(StatusState::Working, 1)),
                set("b", rec(StatusState::Done, 2)),
            ],
        );
        let u = m.replace_block(
            "s".into(),
            "w".into(),
            "b".into(),
            [
                (id("b"), rec(StatusState::Done, 2)),
                (id("c"), rec(StatusState::Blocked, 5)),
            ],
        );
        assert!(u.snapshot);
        assert_eq!(u.removed, vec![id("a")]);
        assert_eq!(u.set, vec![id("b"), id("c")]);
        assert_eq!(m.records(&"b".into()).count(), 2);
    }

    #[test]
    fn app_is_inherited() {
        let mut m = StatusModel::new();
        let mut a = rec(StatusState::Idle, 1);
        a.app = Some(App::parse(b"git").unwrap());
        put(
            &mut m,
            "s",
            "w",
            "b",
            vec![set("a", a), set("a/b/c", rec(StatusState::Blocked, 2))],
        );
        assert_eq!(
            m.app(&"b".into(), &id("a/b/c")).map(App::as_str),
            Some("git")
        );
        assert_eq!(m.app(&"b".into(), &id("")), None);
        let v = m.view(&"b".into(), &id("a/b/c")).unwrap();
        assert_eq!(v.app.as_deref(), Some("git"));
    }

    #[test]
    fn record_views_say_where_they_came_from() {
        let mut m = StatusModel::new();
        let mut r = rec(StatusState::Blocked, 7);
        r.kind = Some(Kind::Question);
        r.msg = Some("Apply 3 changes?".into());
        r.app = Some(App::parse(b"codex").unwrap());
        put(&mut m, "session:1", "window:1", "block:1", vec![set("", r)]);
        let v = m.blocked_prompt(&"block:1".into()).unwrap();
        assert_eq!(v.origin, "session:1");
        m.set_host(Some("devbox".into()));
        m.set_session_label("session:1".into(), Some("api".into()));
        m.set_window_label("window:1".into(), Some("tests".into()));
        let v = m.blocked_prompt(&"block:1".into()).unwrap();
        assert_eq!(v.origin, "devbox · api / tests");
        assert_eq!(v.seq, 7);
        assert!(v.quick_reply());
        assert_eq!(v.headline(100), "codex: Apply 3 changes?");
        assert_eq!(v.headline(10), "codex: Ap…");
        m.set_session_label("session:1".into(), None);
        assert_eq!(
            m.blocked_prompt(&"block:1".into()).unwrap().origin,
            "devbox · session:1 / tests"
        );
        assert_eq!(m.blocked_prompts().len(), 1);
    }

    #[test]
    fn quick_reply_only_for_permission_and_question() {
        let mut m = StatusModel::new();
        for (i, kind) in [None, Some(Kind::Auth), Some(Kind::Permission)]
            .into_iter()
            .enumerate()
        {
            let mut r = rec(StatusState::Blocked, i as u64);
            r.kind = kind;
            put(&mut m, "s", "w", "b", vec![set("", r)]);
            let v = m.blocked_prompt(&"b".into()).unwrap();
            assert_eq!(v.quick_reply(), kind == Some(Kind::Permission));
        }
        let mut r = rec(StatusState::Done, 9);
        r.kind = Some(Kind::Permission);
        put(&mut m, "s", "w", "b", vec![set("", r)]);
        assert!(!m.view(&"b".into(), &id("")).unwrap().quick_reply());
        assert!(m.blocked_prompt(&"b".into()).is_none());
    }

    #[test]
    fn headline_without_a_message() {
        let mut m = StatusModel::new();
        put(
            &mut m,
            "s",
            "w",
            "b",
            vec![set("", rec(StatusState::Blocked, 1))],
        );
        let v = m.blocked_prompt(&"b".into()).unwrap();
        assert_eq!(v.program(), "A program");
        assert_eq!(v.headline(100), "A program needs you");
    }

    #[test]
    fn the_record_cap_holds() {
        let mut m = StatusModel::new();
        let changes: Vec<StatusChange> = (0..MAX_RECORDS as u64 + 5)
            .map(|i| set(&format!("r{i}"), rec(StatusState::Working, i)))
            .collect();
        put(&mut m, "s", "w", "b", changes);
        assert_eq!(m.records(&"b".into()).count(), MAX_RECORDS);
        assert!(m.record(&"b".into(), &id("r0")).is_none());
        assert!(m.record(&"b".into(), &id("r260")).is_some());
    }

    fn state() -> impl Strategy<Value = StatusState> {
        prop_oneof![
            Just(StatusState::Idle),
            Just(StatusState::Working),
            Just(StatusState::Done),
            Just(StatusState::Blocked),
            Just(StatusState::Error),
        ]
    }

    proptest! {
        /// Any sequence of events keeps the model consistent with a plain
        /// replay of the changes, and never panics.
        #[test]
        fn matches_a_plain_replay(
            ops in proptest::collection::vec(
                (0u8..3, 0u8..3, 0u8..4, proptest::option::of(state()), any::<u64>()),
                0..80,
            )
        ) {
            let mut m = StatusModel::new();
            let mut plain: BTreeMap<String, (String, BTreeMap<IdPath, StatusState>)> = BTreeMap::new();
            let ids = ["", "a", "a/b", "c"];
            for (s, b, i, st, seq) in ops {
                let session = format!("s{s}");
                let block = format!("b{b}");
                let rid = id(ids[i as usize]);
                let change = StatusChange { id: rid.clone(), record: st.map(|st| rec(st, seq)) };
                let u = m.apply(session.as_str().into(), "w".into(), block.as_str().into(), [change]);
                let entry = plain.entry(block.clone()).or_insert((session.clone(), BTreeMap::new()));
                entry.0 = session.clone();
                match st {
                    Some(st) => { entry.1.insert(rid, st); }
                    None => { entry.1.remove(&rid); }
                }
                let expect = baud_osc::status::roll_up(entry.1.values().copied());
                prop_assert_eq!(u.after, expect);
                prop_assert_eq!(m.block_state(&block.as_str().into()), expect);
            }
            for (s, _) in m.sessions_by_urgency() {
                let expect = baud_osc::status::roll_up(
                    plain.values().filter(|(ps, _)| ps == s.as_str()).flat_map(|(_, r)| r.values().copied()),
                );
                prop_assert_eq!(m.session_state(&s), expect);
            }
        }
    }
}
