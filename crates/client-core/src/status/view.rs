//! When a pane counts as viewed.

use std::time::Duration;

use baud_osc::status::StatusState;

use super::{BlockId, StatusModel, StatusUpdate};

/// How long a pane must stay focused and visible to count as viewed: the
/// implementation note's 1 second (a working assumption there, not yet in
/// the plan's Decisions).
pub const VIEWED_AFTER: Duration = Duration::from_secs(1);

/// Tells when the pane the person is looking at counts as viewed: focused,
/// in a visible, active window, for [`VIEWED_AFTER`]. Viewing a pane clears
/// its done and error records on the server (`block.mark_viewed`), so a glance
/// while switching tabs doesn't.
///
/// The [`Engine`](crate::engine::Engine) calls [`set`](Self::set) when the
/// shell says focus or visibility changed, and [`poll`](Self::poll) at the
/// [`deadline`](Self::deadline). Each stretch of viewing reports its
/// block once, and again after each [`StatusUpdate`] that sets a done or
/// error record in it, passed to [`on_update`](Self::on_update): those
/// records last until the pane is viewed, so one that appears while the
/// person is already looking at its pane is cleared after it has been in
/// view for the same second.
#[derive(Clone, Debug)]
pub struct ViewTracker {
    after: Duration,
    /// The block in view and since when, until it is reported.
    pending: Option<(BlockId, Duration)>,
    /// The block in view, reported or not.
    current: Option<BlockId>,
}

impl Default for ViewTracker {
    fn default() -> Self {
        Self::new(VIEWED_AFTER)
    }
}

impl ViewTracker {
    pub fn new(after: Duration) -> Self {
        Self {
            after,
            pending: None,
            current: None,
        }
    }

    /// The block now focused in a visible, active window, or `None` when the
    /// person looks at none (window hidden or unfocused, screen locked).
    pub fn set(&mut self, now: Duration, block: Option<BlockId>) {
        if block == self.current {
            return;
        }
        self.pending = block.clone().map(|b| (b, now));
        self.current = block;
    }

    /// A status update, after `model` has applied it. If it set a done or
    /// error record in the block in view, the block will be reported again
    /// once that record has been in view for the full time, even when this
    /// stretch of viewing already reported it.
    pub fn on_update(&mut self, now: Duration, model: &StatusModel, update: &StatusUpdate) {
        if self.current.as_ref() != Some(&update.block) {
            return;
        }
        let lasting = update.set.iter().any(|id| {
            model
                .record(&update.block, id)
                .is_some_and(|r| matches!(r.state, StatusState::Done | StatusState::Error))
        });
        if lasting {
            self.pending = Some((update.block.clone(), now));
        }
    }

    /// The report of `block` may have been lost: while it is still the one
    /// in view, it will be reported again.
    pub fn report_again(&mut self, now: Duration, block: &BlockId) {
        if self.current.as_ref() == Some(block) && self.pending.is_none() {
            self.pending = Some((block.clone(), now));
        }
    }

    /// The block in view, if any.
    pub fn current(&self) -> Option<&BlockId> {
        self.current.as_ref()
    }

    /// When [`poll`](Self::poll) will next report something, if it will.
    pub fn deadline(&self) -> Option<Duration> {
        self.pending
            .as_ref()
            .map(|(_, since)| since.saturating_add(self.after))
    }

    /// The block that has now been in view long enough, once per stretch of
    /// viewing. A clock that went backwards only delays it.
    pub fn poll(&mut self, now: Duration) -> Option<BlockId> {
        let due = self.deadline()?;
        if now < due {
            return None;
        }
        self.pending.take().map(|(b, _)| b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn a_pane_in_view_for_a_second_is_viewed_once() {
        let mut v = ViewTracker::default();
        v.set(s(0), Some("block:a".into()));
        assert_eq!(v.deadline(), Some(s(1000)));
        assert_eq!(v.poll(s(999)), None);
        assert_eq!(v.poll(s(1000)), Some("block:a".into()));
        assert_eq!(v.poll(s(5000)), None);
        assert_eq!(v.deadline(), None);
        // Setting the same block again doesn't start a new stretch.
        v.set(s(6000), Some("block:a".into()));
        assert_eq!(v.poll(s(9000)), None);
    }

    #[test]
    fn a_glance_is_not_a_view() {
        let mut v = ViewTracker::default();
        v.set(s(0), Some("block:a".into()));
        v.set(s(500), Some("block:b".into()));
        assert_eq!(v.poll(s(1200)), None);
        assert_eq!(v.poll(s(1500)), Some("block:b".into()));
        v.set(s(2000), Some("block:a".into()));
        v.set(s(2500), None);
        assert_eq!(v.poll(s(9000)), None);
        assert_eq!(v.current(), None);
    }

    #[test]
    fn looking_away_and_back_is_a_new_stretch() {
        let mut v = ViewTracker::default();
        v.set(s(0), Some("block:a".into()));
        assert!(v.poll(s(1000)).is_some());
        v.set(s(2000), None);
        v.set(s(3000), Some("block:a".into()));
        assert_eq!(v.poll(s(3999)), None);
        assert_eq!(v.poll(s(4000)), Some("block:a".into()));
    }

    #[test]
    fn done_in_the_pane_in_view_is_viewed_a_second_later() {
        use baud_osc::status::{IdPath, StatusChange, StatusRecord};
        let record = |state, seq| StatusChange {
            id: IdPath::root(),
            record: Some(StatusRecord {
                state,
                kind: None,
                progress: None,
                app: None,
                title: None,
                msg: None,
                seq,
            }),
        };
        let mut m = StatusModel::new();
        let mut v = ViewTracker::default();
        v.set(s(0), Some("block:a".into()));
        assert!(v.poll(s(1000)).is_some());
        // Working doesn't re-arm: it isn't cleared by viewing.
        let u = m.apply(
            "s".into(),
            "w".into(),
            "block:a".into(),
            [record(StatusState::Working, 1)],
        );
        v.on_update(s(2000), &m, &u);
        assert_eq!(v.deadline(), None);
        // Done does, from when it arrived.
        let u = m.apply(
            "s".into(),
            "w".into(),
            "block:a".into(),
            [record(StatusState::Done, 2)],
        );
        v.on_update(s(5000), &m, &u);
        assert_eq!(v.poll(s(5999)), None);
        assert_eq!(v.poll(s(6000)), Some("block:a".into()));
        // An update for another block doesn't.
        let u = m.apply(
            "s".into(),
            "w".into(),
            "block:b".into(),
            [record(StatusState::Error, 1)],
        );
        v.on_update(s(7000), &m, &u);
        assert_eq!(v.deadline(), None);
        // Nor does one when nothing is in view.
        v.set(s(8000), None);
        let u = m.apply(
            "s".into(),
            "w".into(),
            "block:a".into(),
            [record(StatusState::Error, 3)],
        );
        v.on_update(s(8000), &m, &u);
        assert_eq!(v.deadline(), None);
    }

    #[test]
    fn time_going_backwards_only_delays() {
        let mut v = ViewTracker::default();
        v.set(s(10_000), Some("block:a".into()));
        assert_eq!(v.poll(s(0)), None);
        assert_eq!(v.poll(s(11_000)), Some("block:a".into()));
        let mut v = ViewTracker::new(Duration::MAX);
        v.set(s(5), Some("block:a".into()));
        assert_eq!(v.deadline(), Some(Duration::MAX));
        assert_eq!(v.poll(Duration::MAX), Some("block:a".into()));
    }
}
