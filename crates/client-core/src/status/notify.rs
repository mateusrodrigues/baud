//! Which status changes become notifications, and how often.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::time::Duration;

use baud_osc::status::{IdPath, Kind, StatusState};

use super::model::{RecordView, StatusModel, StatusUpdate};
use super::{BlockId, SessionId};

/// How a notification may get the person's attention.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Urgency {
    /// A blocked program: the one state that may interrupt (sound, banner,
    /// as the platform does for an ordinary notification).
    Interrupt,
    /// Error or done, when the person opted in: shown without sound and
    /// without a banner where the platform allows (GNotification priority
    /// low, for instance).
    Quiet,
}

/// A notification's id, stable for one record of one block, so a newer
/// notification for the same record replaces the old one and a withdrawal
/// finds it (GNotification ids, Windows toast tags, Android notification
/// tags).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NotificationId(String);

impl NotificationId {
    fn new(block: &BlockId, id: &IdPath) -> Self {
        Self(format!("status:{block}:{id}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NotificationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A notification to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    pub id: NotificationId,
    pub urgency: Urgency,
    /// One line: the program and what it wants, "codex: Apply 3 changes?",
    /// cut to [`NotifyPolicy::headline_chars`].
    pub headline: String,
    /// Where it came from, "devbox · api / tests".
    pub origin: String,
    /// The record, for actions: open the pane (`block`), and quick reply
    /// when [`RecordView::quick_reply`] allows it, naming `seq`.
    pub record: RecordView,
}

/// What the shell does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotifyAction {
    /// Show this notification, replacing any with the same id.
    Show(Box<Notification>),
    /// Take this notification down: its record was resolved, or the person
    /// is now looking at its pane.
    Withdraw(NotificationId),
}

/// The notification policy's knobs. [`Default`] is the policy the design
/// docs describe; see [`Notifier`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifyPolicy {
    /// At most one interrupting notification per session in this long.
    pub per_session: Duration,
    /// And at most `burst` interrupting notifications in all, in any
    /// `burst_window`.
    pub burst: usize,
    pub burst_window: Duration,
    /// Interrupting notifications for blocked records. On unless the person
    /// turns it off.
    pub blocked: bool,
    /// Quiet notifications for error records (opt-in).
    pub error: bool,
    /// Quiet notifications for done records (opt-in).
    pub done: bool,
    /// Headline length, in characters.
    pub headline_chars: usize,
}

impl Default for NotifyPolicy {
    fn default() -> Self {
        Self {
            per_session: Duration::from_secs(60),
            burst: 3,
            burst_window: Duration::from_secs(60),
            blocked: true,
            error: false,
            done: false,
            headline_chars: 160,
        }
    }
}

/// A record the notifier has seen, keyed by block and record id.
#[derive(Clone, Debug)]
struct Tracked {
    /// What it said when it was last judged: a report that changes none of
    /// this is a repeat, not news.
    state: StatusState,
    kind: Option<Kind>,
    msg: Option<String>,
    title: Option<String>,
    /// A notification for it is up.
    shown: bool,
}

impl Tracked {
    fn new(view: &RecordView, shown: bool) -> Self {
        Self {
            state: view.state,
            kind: view.kind,
            msg: view.msg.clone(),
            title: view.title.clone(),
            shown,
        }
    }
}

/// Decides which status changes become desktop notifications.
///
/// The [`Engine`](crate::engine::Engine) feeds it every [`StatusUpdate`] the
/// [`StatusModel`] returns ([`on_update`](Self::on_update)) and the pane the
/// person is looking at ([`set_viewing`](Self::set_viewing)), and the shell
/// carries out the [`NotifyAction`]s it returns. It holds no timers: time is passed in, and
/// nothing is ever shown later than the update that caused it.
///
/// # Policy
///
/// Program status is ambient: badges and indicators show every state, and
/// only a program blocked on the person interrupts. The rules, in order:
///
/// 1. **What notifies.** A record that becomes blocked, unless the person
///    turned that off ([`NotifyPolicy::blocked`]). Error and done
///    records notify only when the person opted in ([`NotifyPolicy::error`],
///    [`NotifyPolicy::done`]), and quietly. Working and idle never do.
/// 2. **News only.** A record notifies when it is set to a notifying state,
///    or when it says something new while in it (another kind, message or
///    title). A repeated report that changes only progress or the sequence
///    number is coalesced into the notification already up (or into the
///    decision not to show one). A record that leaves the state and comes
///    back is news again.
/// 3. **Resolved records don't notify.** Only records still there after
///    the update count: one set and cleared in the same batch never shows.
///    When a record with a notification up is removed or leaves its state,
///    the notification is withdrawn.
/// 4. **Not what the person is looking at.** A record in the pane being
///    viewed doesn't notify, now or later. When the person views a pane,
///    its notifications are withdrawn.
/// 5. **Not old news.** Records in a snapshot (attach, or a re-read after
///    the event stream lagged) don't notify: they may be hours old, and
///    their badges already show them. Nor do those already there when the
///    policy starts to cover them ([`set_policy`](Self::set_policy)).
/// 6. **Rate limits.** At most one interrupting notification per session
///    per [`NotifyPolicy::per_session`] (a minute), and at most
///    [`NotifyPolicy::burst`] in all per [`NotifyPolicy::burst_window`], so
///    ten agents blocking at once don't bury the desktop. Quiet ones have
///    their own per-session limit and don't use up the blocked budget. A
///    record that is rate-limited is dropped, not queued: the badge shows
///    it, and it notifies again only if it says something new after the
///    limit has passed. [`suppressed`](Self::suppressed) counts them.
///
/// A clock that goes backwards (it shouldn't: pass a monotonic one) counts
/// as no time passing, which only holds notifications back.
#[derive(Clone, Debug, Default)]
pub struct Notifier {
    policy: NotifyPolicy,
    tracked: HashMap<(BlockId, IdPath), Tracked>,
    /// When each session last showed a notification of each urgency.
    last: HashMap<(SessionId, Urgency), Duration>,
    /// When recent interrupting notifications were shown, oldest first.
    recent: VecDeque<Duration>,
    viewing: Option<BlockId>,
    suppressed: u64,
}

impl Notifier {
    pub fn new(policy: NotifyPolicy) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    pub fn policy(&self) -> &NotifyPolicy {
        &self.policy
    }

    /// Changes the policy (the person turned some notifications on or off,
    /// say). Takes effect from the next update: what `model` says already
    /// is old news, whichever states notify from now on.
    pub fn set_policy(&mut self, policy: NotifyPolicy, model: &StatusModel) {
        self.policy = policy;
        for block in model.blocks() {
            for (id, _) in model.records(block) {
                let Some(view) = model.view(block, id) else {
                    continue;
                };
                if self.urgency(view.state).is_some() {
                    self.tracked
                        .entry((block.clone(), id.clone()))
                        .or_insert_with(|| Tracked::new(&view, false));
                }
            }
        }
    }

    /// How many notifications the rate limits have dropped.
    pub fn suppressed(&self) -> u64 {
        self.suppressed
    }

    /// The pane the person is looking at: focused, in a visible, active
    /// window. `None` when they look at none. Withdraws that pane's
    /// notifications.
    pub fn set_viewing(&mut self, block: Option<BlockId>) -> Vec<NotifyAction> {
        self.viewing = block;
        let mut actions = Vec::new();
        let Some(viewing) = &self.viewing else {
            return actions;
        };
        let mut ids: Vec<&(BlockId, IdPath)> = self
            .tracked
            .iter()
            .filter(|((b, _), t)| b == viewing && t.shown)
            .map(|(k, _)| k)
            .collect();
        ids.sort();
        let ids: Vec<(BlockId, IdPath)> = ids.into_iter().cloned().collect();
        for key in ids {
            if let Some(t) = self.tracked.get_mut(&key) {
                t.shown = false;
                actions.push(NotifyAction::Withdraw(NotificationId::new(&key.0, &key.1)));
            }
        }
        actions
    }

    /// Judges one update, after `model` has applied it.
    pub fn on_update(
        &mut self,
        now: Duration,
        model: &StatusModel,
        update: &StatusUpdate,
    ) -> Vec<NotifyAction> {
        let mut actions = Vec::new();
        let block = &update.block;

        // Removed records: withdraw what is up, forget the rest.
        for id in &update.removed {
            if let Some(t) = self.tracked.remove(&(block.clone(), id.clone()))
                && t.shown
            {
                actions.push(NotifyAction::Withdraw(NotificationId::new(block, id)));
            }
        }

        for id in &update.set {
            let Some(view) = model.view(block, id) else {
                continue;
            };
            let key = (block.clone(), id.clone());
            let Some(urgency) = self.urgency(view.state) else {
                // Not a notifying state (any more).
                if let Some(t) = self.tracked.remove(&key)
                    && t.shown
                {
                    actions.push(NotifyAction::Withdraw(NotificationId::new(block, id)));
                }
                continue;
            };
            let old = self.tracked.get(&key);
            let repeat = old.is_some_and(|t| {
                t.state == view.state
                    && t.kind == view.kind
                    && t.msg == view.msg
                    && t.title == view.title
            });
            if repeat {
                continue;
            }
            let was_shown = old.is_some_and(|t| t.shown);
            let show = !update.snapshot
                && self.viewing.as_ref() != Some(block)
                && self.allow(now, &update.session, urgency);
            self.tracked.insert(key, Tracked::new(&view, show));
            if show {
                actions.push(NotifyAction::Show(Box::new(Notification {
                    id: NotificationId::new(block, id),
                    urgency,
                    headline: view.headline(self.policy.headline_chars),
                    origin: view.origin.clone(),
                    record: view,
                })));
            } else if was_shown {
                // What is up is out of date and the news can't be shown.
                actions.push(NotifyAction::Withdraw(NotificationId::new(block, id)));
            }
        }
        self.prune(now);
        actions
    }

    /// Forgets everything, withdrawing what is up: the connection closed.
    pub fn clear(&mut self) -> Vec<NotifyAction> {
        let mut shown: Vec<NotificationId> = self
            .tracked
            .drain()
            .filter(|(_, t)| t.shown)
            .map(|((b, id), _)| NotificationId::new(&b, &id))
            .collect();
        shown.sort();
        self.last.clear();
        self.recent.clear();
        shown.into_iter().map(NotifyAction::Withdraw).collect()
    }

    fn urgency(&self, state: StatusState) -> Option<Urgency> {
        match state {
            StatusState::Blocked if self.policy.blocked => Some(Urgency::Interrupt),
            StatusState::Error if self.policy.error => Some(Urgency::Quiet),
            StatusState::Done if self.policy.done => Some(Urgency::Quiet),
            _ => None,
        }
    }

    /// Whether the rate limits let a notification through now, recording
    /// it if so.
    fn allow(&mut self, now: Duration, session: &SessionId, urgency: Urgency) -> bool {
        let key = (session.clone(), urgency);
        if let Some(&last) = self.last.get(&key)
            && now.saturating_sub(last) < self.policy.per_session
        {
            self.suppressed += 1;
            return false;
        }
        if urgency == Urgency::Interrupt {
            self.expire_recent(now);
            if self.recent.len() >= self.policy.burst {
                self.suppressed += 1;
                return false;
            }
            self.recent.push_back(now);
        }
        self.last.insert(key, now);
        true
    }

    fn expire_recent(&mut self, now: Duration) {
        while let Some(&t) = self.recent.front() {
            if now.saturating_sub(t) >= self.policy.burst_window {
                self.recent.pop_front();
            } else {
                break;
            }
        }
    }

    /// Drops rate-limit entries that no longer limit anything, so memory
    /// stays bounded by the sessions active within the last interval.
    fn prune(&mut self, now: Duration) {
        let per_session = self.policy.per_session;
        self.last
            .retain(|_, &mut last| now.saturating_sub(last) < per_session || last > now);
        self.expire_recent(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::{App, StatusChange, StatusRecord, WindowId};
    use proptest::prelude::*;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn id(s: &str) -> IdPath {
        if s.is_empty() {
            IdPath::root()
        } else {
            IdPath::parse(s.as_bytes()).unwrap()
        }
    }

    fn rec(state: StatusState, seq: u64, msg: Option<&str>) -> StatusRecord {
        StatusRecord {
            state,
            kind: (state == StatusState::Blocked).then_some(Kind::Permission),
            progress: None,
            app: Some(App::parse(b"codex").unwrap()),
            title: None,
            msg: msg.map(str::to_owned),
            seq,
        }
    }

    struct Harness {
        model: StatusModel,
        notifier: Notifier,
    }

    impl Harness {
        fn new() -> Self {
            Self::with(NotifyPolicy::default())
        }

        fn with(policy: NotifyPolicy) -> Self {
            Self {
                model: StatusModel::new(),
                notifier: Notifier::new(policy),
            }
        }

        fn set(
            &mut self,
            t: u64,
            session: &str,
            block: &str,
            rid: &str,
            r: StatusRecord,
        ) -> Vec<NotifyAction> {
            self.changes(t, session, block, vec![(rid, Some(r))])
        }

        fn clear(&mut self, t: u64, session: &str, block: &str, rid: &str) -> Vec<NotifyAction> {
            self.changes(t, session, block, vec![(rid, None)])
        }

        fn changes(
            &mut self,
            t: u64,
            session: &str,
            block: &str,
            changes: Vec<(&str, Option<StatusRecord>)>,
        ) -> Vec<NotifyAction> {
            let changes = changes
                .into_iter()
                .map(|(i, record)| StatusChange { id: id(i), record });
            let u = self.model.apply(
                session.into(),
                WindowId::new(format!("w-{session}")),
                block.into(),
                changes,
            );
            self.notifier.on_update(secs(t), &self.model, &u)
        }
    }

    fn shows(actions: &[NotifyAction]) -> Vec<&Notification> {
        actions
            .iter()
            .filter_map(|a| match a {
                NotifyAction::Show(n) => Some(&**n),
                NotifyAction::Withdraw(_) => None,
            })
            .collect()
    }

    fn withdraws(actions: &[NotifyAction]) -> Vec<&str> {
        actions
            .iter()
            .filter_map(|a| match a {
                NotifyAction::Withdraw(id) => Some(id.as_str()),
                NotifyAction::Show(_) => None,
            })
            .collect()
    }

    #[test]
    fn a_blocked_record_notifies() {
        let mut h = Harness::new();
        h.model.set_host(Some("devbox".into()));
        let a = h.set(
            0,
            "s",
            "b",
            "",
            rec(StatusState::Blocked, 1, Some("Apply 3 changes?")),
        );
        let n = shows(&a);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].urgency, Urgency::Interrupt);
        assert_eq!(n[0].headline, "codex: Apply 3 changes?");
        assert_eq!(n[0].origin, "devbox · s");
        assert_eq!(n[0].id.as_str(), "status:b:");
        assert_eq!(n[0].record.seq, 1);
        assert!(n[0].record.quick_reply());
    }

    #[test]
    fn only_blocked_interrupts_by_default() {
        let mut h = Harness::new();
        for (i, st) in [
            StatusState::Idle,
            StatusState::Working,
            StatusState::Done,
            StatusState::Error,
        ]
        .into_iter()
        .enumerate()
        {
            let a = h.set(i as u64 * 100, "s", "b", "", rec(st, i as u64, Some("x")));
            assert!(a.is_empty(), "{st:?}");
        }
    }

    #[test]
    fn error_and_done_are_quiet_opt_ins() {
        let mut h = Harness::with(NotifyPolicy {
            error: true,
            done: true,
            ..NotifyPolicy::default()
        });
        let a = h.set(0, "s", "b1", "", rec(StatusState::Error, 1, Some("exit 1")));
        assert_eq!(shows(&a)[0].urgency, Urgency::Quiet);
        // Quiet ones don't use up the session's blocked budget...
        let a = h.set(1, "s", "b2", "", rec(StatusState::Blocked, 1, None));
        assert_eq!(shows(&a)[0].urgency, Urgency::Interrupt);
        // ...but have their own limit.
        let a = h.set(2, "s", "b3", "", rec(StatusState::Done, 1, None));
        assert!(a.is_empty());
        let a = h.set(61, "s", "b3", "", rec(StatusState::Done, 2, Some("built")));
        assert_eq!(shows(&a).len(), 1);
    }

    #[test]
    fn two_blocked_reports_in_one_session_10_s_apart_notify_once() {
        // S24, for a repeated report of the same record and for a second
        // record in the same session.
        let mut h = Harness::new();
        assert_eq!(
            shows(&h.set(0, "s", "b", "", rec(StatusState::Blocked, 1, Some("q")))).len(),
            1
        );
        assert!(
            h.set(10, "s", "b", "", rec(StatusState::Blocked, 2, Some("q")))
                .is_empty()
        );
        let mut h = Harness::new();
        assert_eq!(
            shows(&h.set(0, "s", "b1", "", rec(StatusState::Blocked, 1, Some("q")))).len(),
            1
        );
        assert!(
            h.set(10, "s", "b2", "x", rec(StatusState::Blocked, 1, Some("r")))
                .is_empty()
        );
        assert_eq!(h.notifier.suppressed(), 1);
    }

    #[test]
    fn a_repeat_is_coalesced_however_late() {
        let mut h = Harness::new();
        h.set(0, "s", "b", "", rec(StatusState::Blocked, 1, Some("q")));
        let mut again = rec(StatusState::Blocked, 2, Some("q"));
        again.progress = Some(50);
        assert!(h.set(600, "s", "b", "", again).is_empty());
    }

    #[test]
    fn a_new_question_replaces_the_notification_after_the_limit() {
        let mut h = Harness::new();
        h.set(0, "s", "b", "", rec(StatusState::Blocked, 1, Some("q1")));
        // Within the minute: can't show, so the stale one comes down.
        let a = h.set(30, "s", "b", "", rec(StatusState::Blocked, 2, Some("q2")));
        assert_eq!(withdraws(&a), vec!["status:b:"]);
        assert!(shows(&a).is_empty());
        // A repeat of q2 is still coalesced into the decision.
        assert!(
            h.set(90, "s", "b", "", rec(StatusState::Blocked, 3, Some("q2")))
                .is_empty()
        );
        // q3 after the limit shows, with the same id.
        let a = h.set(100, "s", "b", "", rec(StatusState::Blocked, 4, Some("q3")));
        assert_eq!(shows(&a)[0].record.seq, 4);
        let a = h.set(200, "s", "b", "", rec(StatusState::Blocked, 5, Some("q4")));
        assert_eq!(shows(&a)[0].headline, "codex: q4");
        assert!(withdraws(&a).is_empty());
    }

    #[test]
    fn resolving_withdraws() {
        let mut h = Harness::new();
        h.set(0, "s", "b", "a", rec(StatusState::Blocked, 1, None));
        assert_eq!(withdraws(&h.clear(5, "s", "b", "a")), vec!["status:b:a"]);
        // Leaving the state also withdraws.
        h.set(100, "s", "b", "a", rec(StatusState::Blocked, 2, None));
        let a = h.set(101, "s", "b", "a", rec(StatusState::Working, 3, None));
        assert_eq!(withdraws(&a), vec!["status:b:a"]);
        // And coming back is news.
        let a = h.set(200, "s", "b", "a", rec(StatusState::Blocked, 4, None));
        assert_eq!(shows(&a).len(), 1);
        // Closing the block withdraws.
        let u = h.model.remove_block(&"b".into()).unwrap();
        let a = h.notifier.on_update(secs(201), &h.model, &u);
        assert_eq!(withdraws(&a), vec!["status:b:a"]);
    }

    #[test]
    fn a_record_resolved_in_the_same_batch_never_shows() {
        let mut h = Harness::new();
        let a = h.changes(
            0,
            "s",
            "b",
            vec![("a", Some(rec(StatusState::Blocked, 1, None))), ("a", None)],
        );
        assert!(a.is_empty());
        let a = h.changes(
            1,
            "s",
            "b",
            vec![
                ("a", Some(rec(StatusState::Blocked, 2, None))),
                ("a", Some(rec(StatusState::Working, 3, None))),
            ],
        );
        assert!(a.is_empty());
        // Nothing was used up.
        assert_eq!(
            shows(&h.set(2, "s", "b", "a", rec(StatusState::Blocked, 4, None))).len(),
            1
        );
    }

    #[test]
    fn the_pane_in_view_does_not_notify() {
        let mut h = Harness::new();
        assert!(h.notifier.set_viewing(Some("b".into())).is_empty());
        assert!(
            h.set(0, "s", "b", "", rec(StatusState::Blocked, 1, Some("q")))
                .is_empty()
        );
        // Looking away later doesn't bring it up: it was seen.
        h.notifier.set_viewing(None);
        assert!(
            h.set(100, "s", "b", "", rec(StatusState::Blocked, 2, Some("q")))
                .is_empty()
        );
        // Another pane still notifies.
        assert_eq!(
            shows(&h.set(101, "s2", "c", "", rec(StatusState::Blocked, 1, None))).len(),
            1
        );
        // Viewing it withdraws its notification, once.
        assert_eq!(
            withdraws(&h.notifier.set_viewing(Some("c".into()))),
            vec!["status:c:"]
        );
        assert!(h.notifier.set_viewing(Some("c".into())).is_empty());
    }

    #[test]
    fn snapshots_do_not_notify() {
        let mut h = Harness::new();
        let u = h.model.replace_block(
            "s".into(),
            "w".into(),
            "b".into(),
            [(id(""), rec(StatusState::Blocked, 9, Some("old")))],
        );
        assert!(h.notifier.on_update(secs(0), &h.model, &u).is_empty());
        // The same record repeated afterwards is not news either.
        assert!(
            h.set(1, "s", "b", "", rec(StatusState::Blocked, 10, Some("old")))
                .is_empty()
        );
        // A new question is.
        assert_eq!(
            shows(&h.set(2, "s", "b", "", rec(StatusState::Blocked, 11, Some("new")))).len(),
            1
        );
    }

    #[test]
    fn bursts_are_capped() {
        let mut h = Harness::new();
        let mut shown = 0;
        for i in 0..10 {
            shown += shows(&h.set(
                i,
                &format!("s{i}"),
                &format!("b{i}"),
                "",
                rec(StatusState::Blocked, 1, None),
            ))
            .len();
        }
        assert_eq!(shown, 3);
        assert_eq!(h.notifier.suppressed(), 7);
        // A minute after the first, room again.
        let a = h.set(
            60,
            "s9",
            "b9",
            "",
            rec(StatusState::Blocked, 2, Some("again")),
        );
        assert_eq!(shows(&a).len(), 1);
    }

    #[test]
    fn a_moved_block_counts_against_its_new_session() {
        let mut h = Harness::new();
        h.set(0, "s1", "b", "", rec(StatusState::Blocked, 1, Some("q")));
        let u = h
            .model
            .move_block(&"b".into(), "s2".into(), "w".into())
            .unwrap();
        assert!(h.notifier.on_update(secs(1), &h.model, &u).is_empty());
        // s2 has its own budget.
        let a = h.set(2, "s2", "b", "", rec(StatusState::Blocked, 2, Some("q2")));
        assert_eq!(shows(&a)[0].record.session, SessionId::from("s2"));
    }

    #[test]
    fn clear_withdraws_everything() {
        let mut h = Harness::new();
        h.set(0, "s1", "b1", "", rec(StatusState::Blocked, 1, None));
        h.set(0, "s2", "b2", "", rec(StatusState::Blocked, 1, None));
        h.set(0, "s3", "b3", "", rec(StatusState::Working, 1, None));
        assert_eq!(
            withdraws(&h.notifier.clear()),
            vec!["status:b1:", "status:b2:"]
        );
        assert!(h.notifier.clear().is_empty());
    }

    #[test]
    fn time_going_backwards_holds_notifications() {
        let mut h = Harness::new();
        h.set(1000, "s", "b", "", rec(StatusState::Blocked, 1, Some("a")));
        assert!(
            h.set(10, "s", "b", "", rec(StatusState::Blocked, 2, Some("b")))
                .iter()
                .all(|a| matches!(a, NotifyAction::Withdraw(_)))
        );
        assert_eq!(
            shows(&h.set(1060, "s", "b", "", rec(StatusState::Blocked, 3, Some("c")))).len(),
            1
        );
    }

    proptest! {
        /// Under any events, the notifier never panics, never shows more
        /// than the limits allow, never shows a record that isn't blocked
        /// now, and never leaves a notification up for a record that's gone.
        #[test]
        fn limits_hold(
            ops in proptest::collection::vec(
                (0u64..5, 0u8..3, 0u8..4, 0u8..2, 0u8..7, 0u8..3),
                0..120,
            )
        ) {
            let mut h = Harness::new();
            let mut t = 0u64;
            let mut shown_at: Vec<(u64, String)> = Vec::new();
            let mut up: std::collections::BTreeSet<String> = Default::default();
            for (dt, s, b, r, op, m) in ops {
                t += dt * 7;
                let session = format!("s{s}");
                let block = format!("b{b}");
                let rid = ["", "x"][r as usize];
                let actions = match op {
                    0 => h.clear(t, &session, &block, rid),
                    1 => h.notifier.set_viewing(Some(block.as_str().into())),
                    2 => h.notifier.set_viewing(None),
                    3 => h.set(t, &session, &block, rid, rec(StatusState::Working, t, None)),
                    _ => h.set(t, &session, &block, rid, rec(StatusState::Blocked, t, Some(["a", "b", "c"][m as usize]))),
                };
                for a in &actions {
                    match a {
                        NotifyAction::Show(n) => {
                            prop_assert_eq!(n.record.state, StatusState::Blocked);
                            let cur = h.model.record(&n.record.block, &n.record.id);
                            prop_assert!(cur.is_some_and(|c| c.state == StatusState::Blocked));
                            shown_at.push((t, n.record.session.as_str().to_owned()));
                            up.insert(n.id.as_str().to_owned());
                        }
                        NotifyAction::Withdraw(id) => { up.remove(id.as_str()); }
                    }
                }
                // Everything up is for a blocked record.
                for n in &up {
                    let blocked = ["b0", "b1", "b2", "b3"].iter().any(|b| {
                        ["", "x"].iter().any(|r| {
                            NotificationId::new(&(*b).into(), &id(r)).as_str() == n
                                && h.model
                                    .record(&(*b).into(), &id(r))
                                    .is_some_and(|c| c.state == StatusState::Blocked)
                        })
                    });
                    prop_assert!(blocked, "{} is up but not blocked", n);
                }
            }
            // Per session: one per minute. Overall: three per minute.
            for (i, (ti, si)) in shown_at.iter().enumerate() {
                for (tj, sj) in &shown_at[i + 1..] {
                    if si == sj {
                        prop_assert!(tj - ti >= 60);
                    }
                }
                let in_window = shown_at.iter().filter(|(tj, _)| *tj >= *ti && *tj < ti + 60).count();
                prop_assert!(in_window <= 3);
            }
        }
    }
}
