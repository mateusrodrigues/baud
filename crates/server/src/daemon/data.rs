//! The data plane's moving parts: how a pane's output reaches the
//! connections subscribed to it, and what each connection queues, sends and
//! waits to have acked. See `spec/data-plane.md` for the wire side.
//!
//! ```text
//!  pane thread ──output──▶ Tap ──push──▶ Outbox (one per connection) ──▶ writer thread ──▶ socket
//!                                          ▲  control replies     ▲ acks
//!                                          └──── connection thread (reads frames) ┘
//! ```
//!
//! - A [`Tap`] belongs to a pane. Its output sink calls [`Tap::output`] for
//!   every chunk of output, on the pane thread; the tap counts the pane's
//!   output offset, keeps the last [`RETAINED_OUTPUT`] bytes, and hands the
//!   chunk to every subscribed [`Outbox`]. Handing over only takes two short
//!   locks, so the pane thread never waits for a client.
//! - Attaching ([`Tap::attach`]) runs on the pane thread too, between two
//!   chunks, so the tap's offset is the terminal's: the new subscriber's
//!   stream starts with a snapshot of the terminal at that offset, or, for a
//!   client resuming from an offset the tap still has output from, with
//!   that output.
//! - An [`Outbox`] belongs to a connection that switched to frames. It holds
//!   control frames to send, and per pane handle the snapshot and output
//!   still to send and the frames sent but not yet acked. The connection's
//!   writer thread takes frames from it ([`Outbox::next`]): control frames
//!   first, then event notifications, then one frame per pane in turn (a
//!   snapshot is cut into frames of at most [`MAX_OUTPUT_FRAME`] bytes too),
//!   so a flooding pane doesn't starve the others.
//! - Event notifications (`events.subscribe`) wait in their own queue, at
//!   most [`EVENT_FRAMES`] of them ([`Outbox::push_event`]): the thread that
//!   forwards a subscription's events waits for room, so a client that
//!   doesn't read makes its subscription lag on the event bus instead of
//!   growing this queue.
//! - Acks come back through the connection thread ([`Outbox::ack`]), which
//!   times them against when each frame was taken for writing.
//!
//! - Flow control ([`Flow`], one per connection and pane): each frame taken
//!   for writing is in flight until its ack, and the write-to-ack time is the
//!   RTT. A pane sends only while its bytes in flight are under its window,
//!   which grows while it is the limit and the RTT stays near its minimum,
//!   and shrinks when the RTT shows a queue (`spec/data-plane.md`, flow
//!   control rules 1 and 2). An ack that opens a window wakes the writer.
//!
//! - Coalescing (rule 3): output that comes within [`COALESCE`] of the frame
//!   that last emptied a pane's queue waits for the rest of that interval,
//!   and the writer sleeps until the first pane is due. Input from the
//!   client ([`Outbox::typed`]) lifts that for the pane for [`JUST_TYPED`],
//!   so echo doesn't wait.
//!
//! - Resizes: when the pane's size changes, the pane thread tells its tap
//!   the offset the new size starts at ([`Tap::resized`]), and each
//!   subscriber gets a resized frame at that offset, between the output
//!   before it and the output after it. A pane waiting for a snapshot gets
//!   none: the snapshot's header carries the size. The tap remembers the
//!   resizes in its retained output, so a stream that resumes starts with
//!   the size at its offset and gets the resizes since.
//!
//! - Snapshot-on-lag (rule 4): output a client hasn't been sent yet is
//!   capped per pane at about two windows ([`Flow::backlog_limit`]). Past
//!   that, the outbox drops the pane's backlog, and output after it, and
//!   once the window has room asks the pane thread, through the pane's
//!   [`Snapshotter`], for a snapshot of the screen. The pane thread takes it
//!   between two chunks ([`Tap::lag_snapshot`]), so output from the
//!   snapshot's offset on follows it with no gap.
//!
//! Lock order: a tap's lock, then an outbox's. Nothing takes them the other
//! way round. A [`Snapshotter`] is called with neither held.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use baud_proto::frame::{Frame, FrameType, HEADER_LEN, Header, PaneHandle};
use baud_proto::methods::session::CellSize;

/// How much of a pane's latest output its tap keeps (at least; it drops
/// whole chunks), so a client that lost its connection can resume where its
/// terminal is instead of loading a snapshot. It is a new subscription's
/// backlog cap: a resume from further back would go past it at once, so it
/// gets a snapshot instead.
pub(super) const RETAINED_OUTPUT: usize = 64 * 1024;

/// The most output one frame carries. Keeps a frame of one pane from holding
/// up another pane's for long on a single-stream transport.
pub(super) const MAX_OUTPUT_FRAME: usize = 64 * 1024;

/// The most event notifications an outbox queues; past that, the thread
/// forwarding a subscription's events waits ([`Outbox::push_event`]).
pub(super) const EVENT_FRAMES: usize = 64;

/// A pane's send window on a new subscription, in wire bytes (headers
/// included).
pub(super) const INITIAL_WINDOW: u64 = 32 * 1024;

/// The smallest a window shrinks to.
pub(super) const MIN_WINDOW: u64 = 16 * 1024;

/// The largest a window grows to: 4 MiB per RTT is more than any terminal
/// needs, and #28 caps the backlog at about two windows.
pub(super) const MAX_WINDOW: u64 = 4 << 20;

/// How far the RTT may rise above its minimum before the window shrinks:
/// the standing queue a pane may keep in the network.
pub(super) const QUEUE_TARGET: Duration = Duration::from_millis(50);

/// The window changes at most once per RTT, and never more often than this
/// (about one frame), however short the RTT.
const MIN_ADJUST_INTERVAL: Duration = Duration::from_millis(16);

/// The minimum RTT is the smallest of the last two periods of this length
/// that had acks, so it follows a path that got slower (a laptop going from
/// Wi-Fi to a phone's hotspot) within two of them.
const MIN_RTT_PERIOD: Duration = Duration::from_secs(60);

/// The least output a window-limited frame is cut to, so a nearly full
/// window doesn't send a stream of tiny frames. A frame can go past the
/// window by this much.
const MIN_FRAME: usize = 4 * 1024;

/// Output is coalesced to about one frame: a pane that emptied its queue
/// less than this long ago holds new output until then, so a program that
/// writes a little at a time sends one frame per interval, not one per
/// write.
pub(super) const COALESCE: Duration = Duration::from_millis(16);

/// For this long after the client types into a pane, the pane's output goes
/// out as it comes, without coalescing: echo and a quick redraw don't wait.
pub(super) const JUST_TYPED: Duration = Duration::from_millis(50);

/// The least a pane's backlog cap ([`Flow::backlog_limit`]) is: below this, a
/// backlog costs less to send than the snapshot that would replace it
/// (16 KB on the budget, `spec/data-plane.md`).
pub(super) const MIN_BACKLOG_LIMIT: usize = 64 * 1024;

const _: () = assert!(
    RETAINED_OUTPUT as u64 == max_u64(2 * INITIAL_WINDOW, MIN_BACKLOG_LIMIT as u64),
    "a resume replays at most what a new subscription may queue"
);

const fn max_u64(a: u64, b: u64) -> u64 {
    if a > b { a } else { b }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- Tap ----

/// Fans one pane's output out to the connections subscribed to it.
#[derive(Default)]
pub(super) struct Tap {
    state: Mutex<TapState>,
}

#[derive(Default)]
struct TapState {
    /// The pane's output offset: bytes of output seen so far. The pane feeds
    /// its terminal each chunk before the tap sees it, both on the pane
    /// thread, so this is the offset the pane's snapshots carry
    /// ([`PaneSnapshot::offset`]) whenever the pane thread is between chunks.
    ///
    /// [`PaneSnapshot::offset`]: crate::pane::PaneSnapshot::offset
    offset: u64,
    /// The pane's block closed: no more output is forwarded.
    closed: bool,
    subscribers: Vec<(Weak<Outbox>, PaneHandle)>,
    /// The latest output, oldest first, as (offset, bytes): at least
    /// [`RETAINED_OUTPUT`] bytes once there has been that much.
    recent: VecDeque<(u64, Arc<[u8]>)>,
    /// Bytes in `recent`.
    recent_len: usize,
    /// The pane's size, if the tap was told it.
    size: Option<CellSize>,
    /// The resizes within `recent`, oldest first: the offset each took
    /// effect at, and the size before it. What a resume needs to rebuild
    /// the size at its offset and the resizes after it.
    resizes: VecDeque<(u64, CellSize)>,
}

impl TapState {
    /// The pane's size for the output from `offset` on (every resize at or
    /// before `offset` applied), if the tap knows it. `offset` is within
    /// the retained output.
    fn size_at(&self, offset: u64) -> Option<CellSize> {
        match self.resizes.iter().find(|&&(at, _)| at > offset) {
            Some(&(_, before)) => Some(before),
            None => self.size,
        }
    }

    /// The resizes after `offset`, oldest first, with the size each set.
    fn resizes_after(&self, offset: u64) -> Vec<(u64, CellSize)> {
        let mut out = Vec::new();
        let sizes = self
            .resizes
            .iter()
            .skip(1)
            .map(|&(_, before)| Some(before))
            .chain([self.size]);
        for (&(at, _), size) in self.resizes.iter().zip(sizes) {
            if let Some(size) = size
                && at > offset
            {
                out.push((at, size));
            }
        }
        out
    }
}

/// How a subscriber's stream starts; see [`Tap::attach`].
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Attached {
    /// The output offset the stream starts at.
    pub(super) offset: u64,
    /// Whether a snapshot comes first.
    pub(super) snapshot: bool,
}

/// Why [`Tap::attach`] failed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AttachError {
    /// The pane's block closed.
    Closed,
    /// The offset to resume from is past the pane's output offset.
    Ahead { offset: u64 },
}

impl Tap {
    #[cfg(test)]
    pub(super) fn new() -> Arc<Self> {
        Arc::default()
    }

    /// A tap for a pane of `size`.
    pub(super) fn with_size(size: CellSize) -> Arc<Self> {
        let tap = Self::default();
        lock(&tap.state).size = Some(size);
        Arc::new(tap)
    }

    /// A chunk of the pane's output. Called on the pane thread.
    pub(super) fn output(&self, bytes: Vec<u8>) {
        let mut state = lock(&self.state);
        if state.closed || bytes.is_empty() {
            return;
        }
        let offset = state.offset;
        state.offset += bytes.len() as u64;
        let data: Arc<[u8]> = bytes.into();
        state.recent_len += data.len();
        state.recent.push_back((offset, Arc::clone(&data)));
        while let Some((_, oldest)) = state.recent.front()
            && state.recent_len - oldest.len() >= RETAINED_OUTPUT
        {
            state.recent_len -= oldest.len();
            state.recent.pop_front();
        }
        let oldest = state.recent.front().map_or(offset, |c| c.0);
        while state.resizes.front().is_some_and(|&(at, _)| at < oldest) {
            state.resizes.pop_front();
        }
        state
            .subscribers
            .retain(|(outbox, pane)| match outbox.upgrade() {
                Some(outbox) => {
                    outbox.push_output(*pane, offset, &data);
                    true
                }
                None => false,
            });
    }

    /// The pane's size changed to `size`, from output offset `offset` on.
    /// Called on the pane thread between two chunks of output, where the
    /// tap's offset is the terminal's ([`Pane::resize_then`]).
    ///
    /// [`Pane::resize_then`]: crate::pane::Pane::resize_then
    pub(super) fn resized(&self, offset: u64, size: CellSize) {
        let mut state = lock(&self.state);
        if state.closed {
            return;
        }
        debug_assert_eq!(offset, state.offset);
        let offset = state.offset;
        let before = state.size.replace(size);
        if before == Some(size) {
            return;
        }
        if let Some(before) = before {
            // Resizes with no output between them make one: the size before
            // the first, and the last size (or none, if that's where it
            // started). Viewport changes on an idle pane don't pile up.
            match state.resizes.back().copied() {
                Some((at, first)) if at == offset => {
                    if first == size {
                        state.resizes.pop_back();
                    }
                }
                _ => state.resizes.push_back((offset, before)),
            }
        }
        state
            .subscribers
            .retain(|(outbox, pane)| match outbox.upgrade() {
                Some(outbox) => {
                    outbox.push_resize(*pane, offset, size);
                    true
                }
                None => false,
            });
    }

    /// Starts `pane`'s stream on `outbox`: output from the pane's current
    /// offset on, after a snapshot made by `snapshot` (its data: header and
    /// VT bytes). With `resume`, an offset the subscriber's terminal is at,
    /// the stream instead starts with the output from there if the tap
    /// still has it all, and no snapshot.
    ///
    /// Call it on the pane thread between two chunks of output
    /// ([`PaneReader::at_offset`]), where the tap's offset is the
    /// terminal's: `snapshot` then reads the terminal at the offset the
    /// output resumes from.
    ///
    /// [`PaneReader::at_offset`]: crate::pane::PaneReader::at_offset
    pub(super) fn attach(
        &self,
        outbox: &Arc<Outbox>,
        pane: PaneHandle,
        resume: Option<u64>,
        snapshot: impl FnOnce() -> Vec<u8>,
    ) -> Result<Attached, AttachError> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(AttachError::Closed);
        }
        let offset = state.offset;
        let attached = match resume {
            Some(from) if from > offset => return Err(AttachError::Ahead { offset }),
            Some(from)
                if from == offset
                    || (offset - from <= RETAINED_OUTPUT as u64
                        && state.recent.front().is_some_and(|c| c.0 <= from)) =>
            {
                let retained = state
                    .recent
                    .iter()
                    .filter(|(at, data)| at + data.len() as u64 > from);
                for (at, data) in retained {
                    outbox.push_output_from(pane, *at, data, from);
                }
                // The client's terminal may not have the size the output
                // from `from` on is for: say what it is, then the resizes
                // since.
                if let Some(size) = state.size_at(from) {
                    outbox.push_resize(pane, from, size);
                }
                for (at, size) in state.resizes_after(from) {
                    outbox.push_resize(pane, at, size);
                }
                Attached {
                    offset: from,
                    snapshot: false,
                }
            }
            _ => {
                outbox.set_snapshot(pane, offset, snapshot());
                Attached {
                    offset,
                    snapshot: true,
                }
            }
        };
        state.subscribers.push((Arc::downgrade(outbox), pane));
        Ok(attached)
    }

    /// Forwards output from now on to `outbox` as `pane`, and returns the
    /// offset it starts at. `None` once the pane's block has closed.
    #[cfg(test)]
    pub(super) fn subscribe(&self, outbox: &Arc<Outbox>, pane: PaneHandle) -> Option<u64> {
        let mut state = lock(&self.state);
        if state.closed {
            return None;
        }
        state.subscribers.push((Arc::downgrade(outbox), pane));
        Some(state.offset)
    }

    /// Answers `request` (see [`Snapshotter`]): queues `snapshot` (its
    /// header and VT bytes, made only if the pane still wants it) of the
    /// terminal at offset `fed` on the requesting outbox, ahead of the
    /// output after it. Call it on the pane thread between two chunks of
    /// output, like [`attach`](Self::attach), with the terminal's offset.
    ///
    /// While the tap is open, `fed` is the tap's offset. Once it has closed,
    /// the terminal may have gone on (a killed program's last words), and
    /// the stream then ends at the snapshot's offset instead.
    pub(super) fn lag_snapshot(
        &self,
        mut request: SnapshotRequest,
        fed: u64,
        snapshot: impl FnOnce() -> Vec<u8>,
    ) {
        let Some(outbox) = request.outbox.upgrade() else {
            return;
        };
        let state = lock(&self.state);
        debug_assert!(
            state.closed || fed == state.offset,
            "{fed} vs {}",
            state.offset
        );
        if outbox.wants_lag_snapshot(request.pane) {
            outbox.set_lag_snapshot(request.pane, fed.max(state.offset), snapshot());
        }
        // Only now: if `snapshot` panics, the unanswered request lets the
        // pane's output go on.
        request.answered = true;
    }

    /// Stops forwarding to `outbox` as `pane`.
    pub(super) fn unsubscribe(&self, outbox: &Outbox, pane: PaneHandle) {
        lock(&self.state)
            .subscribers
            .retain(|(o, p)| !(std::ptr::eq(o.as_ptr(), outbox) && *p == pane));
    }

    /// Whether the pane's block closed.
    pub(super) fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }

    /// The pane's block closed: tells every subscriber where its stream
    /// ended, and forwards nothing more.
    ///
    /// Subscribers lagging behind get their snapshot-on-lag asked for now,
    /// without waiting for their window: the caller drops the pane next,
    /// and the pane thread runs the jobs queued before it stops.
    pub(super) fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        // Nothing resumes a closed tap.
        state.recent = VecDeque::new();
        state.recent_len = 0;
        let offset = state.offset;
        let mut asks = Vec::new();
        for (outbox, pane) in state.subscribers.drain(..) {
            if let Some(outbox) = outbox.upgrade()
                && let Some(ask) = outbox.close_pane(pane, offset)
            {
                asks.push((outbox, ask));
            }
        }
        drop(state);
        for (outbox, ask) in asks {
            outbox.ask_snapshots(vec![ask]);
        }
    }
}

// ---- Stats ----

/// What the data plane has cost so far, for benchmarks and tests: the sync
/// gate in `crates/netsim` checks that a slow client costs the server well
/// under 1 MB. One per daemon, shared by its connections.
#[derive(Debug, Default)]
pub struct DataStats {
    peak_backlog: AtomicUsize,
}

impl DataStats {
    /// The most any one connection has had queued and not yet written to
    /// its socket: output, and snapshots (control frames aside), summed over
    /// its panes. The output of a pane is shared between the connections
    /// that hold it, so this is an upper bound on what a client costs.
    pub fn peak_backlog(&self) -> usize {
        self.peak_backlog.load(Ordering::Relaxed)
    }

    fn note_backlog(&self, bytes: usize) {
        self.peak_backlog.fetch_max(bytes, Ordering::Relaxed);
    }
}

// ---- Outbox ----

/// What a connection has to send, and what it sent that isn't acked yet.
#[derive(Default)]
pub(super) struct Outbox {
    state: Mutex<OutState>,
    ready: Condvar,
    /// Wakes threads waiting for room in the event queue.
    room: Condvar,
    /// This outbox, for the [`SnapshotRequest`]s it hands out.
    me: Weak<Outbox>,
    stats: Arc<DataStats>,
}

/// Asks a pane's thread for a snapshot of its screen for a lagging client:
/// it posts a job that answers the request with [`Tap::lag_snapshot`],
/// without waiting for it. Called on the writer thread, with no lock held.
pub(super) type Snapshotter = Arc<dyn Fn(SnapshotRequest) + Send + Sync>;

/// One outbox's request for a pane's snapshot-on-lag; see [`Snapshotter`].
/// Dropped unanswered (the pane thread stopped first), it lets the pane's
/// output go on without a snapshot, after a gap.
pub(super) struct SnapshotRequest {
    outbox: Weak<Outbox>,
    pane: PaneHandle,
    answered: bool,
}

impl Drop for SnapshotRequest {
    fn drop(&mut self) {
        if !self.answered
            && let Some(outbox) = self.outbox.upgrade()
        {
            outbox.lag_snapshot_failed(self.pane);
        }
    }
}

/// Where a pane's stream stands on snapshot-on-lag.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Lag {
    /// Output is queued and sent as it comes.
    #[default]
    Live,
    /// The backlog went past its cap and was dropped; output is dropped
    /// until a snapshot replaces it, asked for once the window has room.
    Waiting,
    /// The snapshot was asked for; output is dropped until it comes.
    Asked,
}

#[derive(Default)]
struct OutState {
    /// Stop now; drop whatever is queued.
    closed: bool,
    /// Send the queued control frames, then stop.
    draining: bool,
    /// Encoded control frames, in order.
    control: VecDeque<Vec<u8>>,
    /// The latest clipboard write not sent yet, as an encoded control
    /// frame: it goes after the queued control frames, and a newer write
    /// replaces it.
    clipboard: Option<Vec<u8>>,
    /// Event notifications, as encoded control frames, each with the
    /// subscription it is for; at most [`EVENT_FRAMES`].
    events: VecDeque<(u32, Vec<u8>)>,
    /// The event subscriptions whose notifications may be queued.
    event_subs: BTreeSet<u32>,
    panes: BTreeMap<PaneHandle, PaneOut>,
    /// Where the turn-taking between panes continues: the first handle not
    /// below this one.
    turn: u32,
    /// Coalescing is off in tests, but for those about it: the others
    /// expect output as it comes.
    #[cfg(test)]
    coalescing: bool,
}

/// One pane's stream on one connection.
#[derive(Default)]
struct PaneOut {
    /// Output may be sent. False until the subscribe response is queued, so
    /// the client learns the handle before it sees a frame for it.
    started: bool,
    /// Snapshots to send, in order, before the output in `chunks`. One at
    /// most, but for a block that closes while one is on its way: the
    /// snapshot-on-lag asked for at the close follows it.
    snapshots: VecDeque<SnapshotOut>,
    chunks: VecDeque<Chunk>,
    /// Resized frames to send, oldest first: the offset each is at, and
    /// the new size. One goes out once the output before its offset has.
    resizes: VecDeque<(u64, CellSize)>,
    /// Bytes in `chunks` not yet sent.
    queued: usize,
    /// The block closed at this offset: send the rest, then a closed frame.
    closed_at: Option<u64>,
    lag: Lag,
    /// Asks for a snapshot-on-lag; `None` only in tests, where lagging
    /// leaves a gap.
    snapshotter: Option<Snapshotter>,
    /// Bytes of output skipped by snapshots-on-lag (or gaps).
    dropped: u64,
    flow: Flow,
    /// When the last frame went out, if it emptied `chunks`: output queued
    /// within [`COALESCE`] of it waits.
    flushed_at: Option<Instant>,
    /// When the client last typed into the pane; see [`JUST_TYPED`].
    typed_at: Option<Instant>,
}

impl PaneOut {
    /// When the output in `chunks` may go out, if not now. Coalescing holds
    /// it until [`COALESCE`] after the queue was last emptied, unless the
    /// client just typed into the pane, a whole frame's worth is queued, or
    /// the block closed (its closed frame shouldn't wait).
    ///
    /// A whole frame is what the window lets one frame carry, at most
    /// [`MAX_OUTPUT_FRAME`]: holding more gains nothing, and at the smallest
    /// windows the backlog cap is only 64 KiB, which held output must stay
    /// well under, or a client that keeps up would lag.
    fn held_until(&self, now: Instant) -> Option<Instant> {
        let due = self.flushed_at? + COALESCE;
        let full_frame = usize::try_from(self.flow.window)
            .unwrap_or(usize::MAX)
            .saturating_sub(HEADER_LEN)
            .min(MAX_OUTPUT_FRAME);
        let send_now = now >= due
            || self.queued >= full_frame
            || self.closed_at.is_some()
            || self.typed_at.is_some_and(|t| now < t + JUST_TYPED);
        (!send_now).then_some(due)
    }
}

/// A snapshot on its way out, a frame at a time.
struct SnapshotOut {
    /// The output offset it was taken at: every frame's `seq`.
    offset: u64,
    /// Header and VT bytes.
    data: Vec<u8>,
    /// How much of `data` was already sent.
    sent: usize,
    /// Wire bytes of the frames sent so far.
    wire_len: usize,
}

/// Output from one [`Tap::output`] call, shared between connections.
struct Chunk {
    /// The offset of `data[0]`.
    offset: u64,
    data: Arc<[u8]>,
    /// How much of `data` was already sent.
    sent: usize,
}

impl Chunk {
    fn next_offset(&self) -> u64 {
        self.offset + self.sent as u64
    }

    fn rest(&self) -> &[u8] {
        &self.data[self.sent..]
    }
}

/// One pane's flow control on one connection: the frames sent and not acked
/// yet, the RTTs their acks measured, and the send window built on them
/// (`spec/data-plane.md`, rules 1 and 2). Every method takes the time, so
/// tests can drive it.
#[derive(Debug)]
pub(super) struct Flow {
    in_flight: VecDeque<InFlight>,
    in_flight_bytes: u64,
    /// The latest write-to-ack time.
    rtt: Option<Duration>,
    min_rtt: MinRtt,
    /// Wire bytes that may be in flight.
    window: u64,
    /// The window doubles per RTT until the RTT first shows a queue.
    slow_start: bool,
    /// The window held output back since the last adjustment, so it may
    /// grow. A pane that sends all it has with room to spare is limited by
    /// its program, and its window stays.
    limited: bool,
    last_adjust: Option<Instant>,
}

#[derive(Debug)]
struct InFlight {
    ty: FrameType,
    seq: u64,
    wire_len: usize,
    sent_at: Instant,
}

/// The minimum RTT over the last two [`MIN_RTT_PERIOD`]s that had acks.
#[derive(Debug, Default)]
struct MinRtt {
    /// The current period's minimum, and when the period started.
    current: Option<(Instant, Duration)>,
    /// The minimum of the last period before it that had acks.
    previous: Option<Duration>,
}

impl MinRtt {
    fn sample(&mut self, now: Instant, rtt: Duration) {
        match &mut self.current {
            Some((start, min)) if now.saturating_duration_since(*start) < MIN_RTT_PERIOD => {
                *min = (*min).min(rtt);
            }
            current => {
                if let Some((_, min)) = *current {
                    self.previous = Some(min);
                }
                *current = Some((now, rtt));
            }
        }
    }

    fn get(&self) -> Option<Duration> {
        match (self.current.map(|c| c.1), self.previous) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

impl Default for Flow {
    fn default() -> Self {
        Self {
            in_flight: VecDeque::new(),
            in_flight_bytes: 0,
            rtt: None,
            min_rtt: MinRtt::default(),
            window: INITIAL_WINDOW,
            slow_start: true,
            limited: false,
            last_adjust: None,
        }
    }
}

impl Flow {
    fn sent(&mut self, ty: FrameType, seq: u64, wire_len: usize, now: Instant) {
        self.in_flight.push_back(InFlight {
            ty,
            seq,
            wire_len,
            sent_at: now,
        });
        self.in_flight_bytes += wire_len as u64;
    }

    /// An ack for the oldest unacked frame of type `ty` with `seq`, which
    /// also acks every frame before it. Returns that frame's write-to-ack
    /// time, or `None` if no unacked frame matches.
    fn ack(&mut self, ty: FrameType, seq: u64, now: Instant) -> Option<Duration> {
        let at = self
            .in_flight
            .iter()
            .position(|f| f.ty == ty && f.seq == seq)?;
        let mut acked = None;
        for f in self.in_flight.drain(..=at) {
            self.in_flight_bytes -= f.wire_len as u64;
            acked = Some(f.sent_at);
        }
        let rtt = now.saturating_duration_since(acked.expect("drained at least one"));
        self.rtt = Some(rtt);
        self.min_rtt.sample(now, rtt);
        self.adjust(now, true);
        Some(rtt)
    }

    /// Wire bytes the window has room for now; 0 when the pane must wait
    /// for an ack.
    fn room(&mut self, now: Instant) -> u64 {
        self.adjust(now, false);
        self.window.saturating_sub(self.in_flight_bytes)
    }

    /// Notes that `wanted` wire bytes are ready to send: if they don't fit
    /// in the room the window has, the window is the limit.
    fn want(&mut self, wanted: u64) {
        if self.in_flight_bytes.saturating_add(wanted) >= self.window {
            self.limited = true;
        }
    }

    /// The most output a pane may have queued, not yet sent, before it is
    /// dropped for a snapshot: two windows, and at least
    /// [`MIN_BACKLOG_LIMIT`].
    fn backlog_limit(&self) -> usize {
        usize::try_from(2 * self.window)
            .unwrap_or(usize::MAX)
            .max(MIN_BACKLOG_LIMIT)
    }

    /// Changes the window at most once per RTT: shrinks it by a quarter if
    /// the RTT is more than [`QUEUE_TARGET`] above its minimum, else grows it
    /// if it was the limit, doubling in slow start and by an eighth after.
    ///
    /// Only an ack (`acked`) grows it: without one, nothing shows the output
    /// got through. Without one, only an unacked frame's age shrinks it: the
    /// latest ack's RTT already had its say when that ack came.
    fn adjust(&mut self, now: Instant, acked: bool) {
        let (Some(last_rtt), Some(min_rtt)) = (self.rtt, self.min_rtt.get()) else {
            return;
        };
        // An old unacked frame shows a queue before its ack comes back.
        let unacked_age = self
            .in_flight
            .front()
            .map(|f| now.saturating_duration_since(f.sent_at));
        let rtt = unacked_age.map_or(last_rtt, |age| last_rtt.max(age));
        if let Some(last) = self.last_adjust
            && now.saturating_duration_since(last) < rtt.max(MIN_ADJUST_INTERVAL)
        {
            return;
        }
        let queue = if acked { Some(rtt) } else { unacked_age };
        if queue.is_some_and(|rtt| rtt > min_rtt + QUEUE_TARGET) {
            self.window = (self.window - self.window / 4).max(MIN_WINDOW);
            self.slow_start = false;
        } else if acked && self.limited {
            let grow = if self.slow_start {
                self.window
            } else {
                self.window / 8
            };
            self.window = (self.window + grow).min(MAX_WINDOW);
        } else {
            // Nothing changed, so the next RTT's evidence isn't held back.
            return;
        }
        self.limited = false;
        self.last_adjust = Some(now);
    }
}

/// What only tests read.
#[cfg(test)]
impl Flow {
    /// Frames sent and not acked.
    pub(super) fn frames_in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Wire bytes (headers included) sent and not acked.
    pub(super) fn bytes_in_flight(&self) -> u64 {
        self.in_flight_bytes
    }

    /// The latest write-to-ack time.
    pub(super) fn rtt(&self) -> Option<Duration> {
        self.rtt
    }

    /// The minimum RTT the window compares against.
    pub(super) fn min_rtt(&self) -> Option<Duration> {
        self.min_rtt.get()
    }

    /// The send window, in wire bytes.
    pub(super) fn window(&self) -> u64 {
        self.window
    }
}

/// An ack that matches no frame sent on its pane's stream and not yet
/// acked.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct UnexpectedAck;

impl Outbox {
    #[cfg(test)]
    pub(super) fn new() -> Arc<Self> {
        Self::with_stats(Arc::default())
    }

    /// An outbox that counts what it holds in `stats`.
    pub(super) fn with_stats(stats: Arc<DataStats>) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            state: Mutex::default(),
            ready: Condvar::new(),
            room: Condvar::new(),
            me: me.clone(),
            stats,
        })
    }

    fn lock(&self) -> MutexGuard<'_, OutState> {
        lock(&self.state)
    }

    /// Counts what `state` holds towards the peak backlog. Called where the
    /// backlog grows: output and snapshots queued.
    fn note_backlog(&self, state: &OutState) {
        let bytes = state
            .panes
            .values()
            .map(|p| {
                p.queued
                    + p.snapshots
                        .iter()
                        .map(|s| s.data.len() - s.sent)
                        .sum::<usize>()
            })
            .sum();
        self.stats.note_backlog(bytes);
    }

    /// Queues an encoded control frame, or an input ack, which goes with
    /// them. Returns false, queueing nothing, once the outbox is closing.
    pub(super) fn push_control(&self, frame: Vec<u8>) -> bool {
        let mut state = self.lock();
        if state.closed || state.draining {
            return false;
        }
        state.control.push_back(frame);
        drop(state);
        self.ready.notify_one();
        true
    }

    /// Sets the clipboard write to send next, after the queued control
    /// frames, replacing one not sent yet. Returns false, queueing nothing,
    /// once the outbox is closing.
    pub(super) fn set_clipboard(&self, frame: Vec<u8>) -> bool {
        let mut state = self.lock();
        if state.closed || state.draining {
            return false;
        }
        state.clipboard = Some(frame);
        drop(state);
        self.ready.notify_one();
        true
    }

    /// Lets notifications for event subscription `sub` be queued.
    pub(super) fn add_event_sub(&self, sub: u32) {
        self.lock().event_subs.insert(sub);
    }

    /// Ends event subscription `sub`: drops its queued notifications and
    /// refuses more, so none goes out after this returns. Returns whether
    /// it was there.
    pub(super) fn remove_event_sub(&self, sub: u32) -> bool {
        let mut state = self.lock();
        let had = state.event_subs.remove(&sub);
        state.events.retain(|(s, _)| *s != sub);
        drop(state);
        self.room.notify_all();
        had
    }

    /// Whether notifications for event subscription `sub` may still be
    /// queued: it wasn't removed and the outbox isn't closing.
    pub(super) fn has_event_sub(&self, sub: u32) -> bool {
        let state = self.lock();
        !state.closed && !state.draining && state.event_subs.contains(&sub)
    }

    /// Queues an encoded event notification for subscription `sub`, waiting
    /// while the event queue is full. Returns false, queueing nothing, once
    /// the subscription is removed or the outbox is closing.
    pub(super) fn push_event(&self, sub: u32, frame: Vec<u8>) -> bool {
        let mut state = self.lock();
        loop {
            if state.closed || state.draining || !state.event_subs.contains(&sub) {
                return false;
            }
            if state.events.len() < EVENT_FRAMES {
                state.events.push_back((sub, frame));
                drop(state);
                self.ready.notify_one();
                return true;
            }
            state = self
                .room
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Makes room for `pane`'s output, held back until
    /// [`start_pane`](Self::start_pane). `snapshotter` asks the pane for
    /// snapshots-on-lag.
    pub(super) fn add_pane(&self, pane: PaneHandle, snapshotter: Option<Snapshotter>) {
        let p = PaneOut {
            snapshotter,
            ..PaneOut::default()
        };
        self.lock().panes.insert(pane, p);
    }

    /// Lets `pane`'s output go out.
    pub(super) fn start_pane(&self, pane: PaneHandle) {
        if let Some(p) = self.lock().panes.get_mut(&pane) {
            p.started = true;
        }
        self.ready.notify_one();
    }

    /// Forgets `pane`: drops its queued output and its unacked frames.
    pub(super) fn remove_pane(&self, pane: PaneHandle) {
        self.lock().panes.remove(&pane);
    }

    fn push_output(&self, pane: PaneHandle, offset: u64, data: &Arc<[u8]>) {
        self.push_output_from(pane, offset, data, offset);
    }

    /// Queues the part of `data` (output from `offset` on) from offset
    /// `from` on.
    fn push_output_from(&self, pane: PaneHandle, offset: u64, data: &Arc<[u8]>, from: u64) {
        let mut state = self.lock();
        if state.closed || state.draining {
            return;
        }
        let Some(p) = state.panes.get_mut(&pane) else {
            return;
        };
        if p.closed_at.is_some() {
            return;
        }
        let sent =
            usize::try_from(from.saturating_sub(offset)).map_or(data.len(), |n| n.min(data.len()));
        if p.lag != Lag::Live {
            // A snapshot will cover it.
            p.dropped += (data.len() - sent) as u64;
            return;
        }
        p.chunks.push_back(Chunk {
            offset,
            data: Arc::clone(data),
            sent,
        });
        p.queued += data.len() - sent;
        if p.queued > p.flow.backlog_limit() {
            // The client isn't keeping up: drop what it hasn't been sent, and
            // send a snapshot instead once the window has room. A snapshot
            // already queued still goes first: dropping it could starve
            // the pane, if each new one were dropped before the writer
            // got to it.
            p.dropped += p.queued as u64;
            p.chunks.clear();
            p.queued = 0;
            // The snapshot's header carries the size.
            p.resizes.clear();
            p.lag = Lag::Waiting;
        }
        let started = p.started;
        self.note_backlog(&state);
        drop(state);
        if started {
            self.ready.notify_one();
        }
    }

    /// Queues a resized frame for `pane`: its size is `size` from output
    /// offset `offset` on. Dropped while the pane waits for a snapshot,
    /// whose header carries the size.
    fn push_resize(&self, pane: PaneHandle, offset: u64, size: CellSize) {
        let mut state = self.lock();
        if state.closed || state.draining {
            return;
        }
        let Some(p) = state.panes.get_mut(&pane) else {
            return;
        };
        if p.closed_at.is_some() || p.lag != Lag::Live {
            return;
        }
        // One not yet sent at the same offset (no output between them) is
        // replaced: the client needs only the last size there.
        match p.resizes.back_mut() {
            Some((at, queued)) if *at == offset => *queued = size,
            _ => p.resizes.push_back((offset, size)),
        }
        let started = p.started;
        drop(state);
        if started {
            self.ready.notify_one();
        }
    }

    /// Queues a snapshot of `pane` taken at `offset` (its header and VT
    /// bytes), to go before its output.
    fn set_snapshot(&self, pane: PaneHandle, offset: u64, data: Vec<u8>) {
        let mut state = self.lock();
        if let Some(p) = state.panes.get_mut(&pane) {
            p.snapshots.push_back(SnapshotOut {
                offset,
                data,
                sent: 0,
                wire_len: 0,
            });
            self.note_backlog(&state);
        }
    }

    /// Whether `pane` asked for a snapshot-on-lag and hasn't had it.
    fn wants_lag_snapshot(&self, pane: PaneHandle) -> bool {
        self.lock()
            .panes
            .get(&pane)
            .is_some_and(|p| p.lag == Lag::Asked)
    }

    /// Queues `pane`'s snapshot-on-lag, taken at `offset`: output from
    /// there on follows it.
    fn set_lag_snapshot(&self, pane: PaneHandle, offset: u64, data: Vec<u8>) {
        let mut state = self.lock();
        let Some(p) = state.panes.get_mut(&pane) else {
            return;
        };
        if p.lag != Lag::Asked {
            return;
        }
        p.lag = Lag::Live;
        if let Some(end) = &mut p.closed_at {
            *end = (*end).max(offset);
        }
        // Behind any snapshot still on its way, which may be partly sent.
        p.snapshots.push_back(SnapshotOut {
            offset,
            data,
            sent: 0,
            wire_len: 0,
        });
        self.note_backlog(&state);
        drop(state);
        self.ready.notify_one();
    }

    /// `pane`'s snapshot-on-lag won't come: its output goes on after a gap.
    fn lag_snapshot_failed(&self, pane: PaneHandle) {
        let mut state = self.lock();
        if let Some(p) = state.panes.get_mut(&pane)
            && p.lag == Lag::Asked
        {
            p.lag = Lag::Live;
        }
        drop(state);
        self.ready.notify_one();
    }

    /// `pane`'s block closed at `offset`. If the pane is lagging, it asks
    /// for its snapshot now: returns what to ask with
    /// ([`ask_snapshots`](Self::ask_snapshots), with no lock held).
    ///
    /// It asks again if it already has: the writer asks with no lock held,
    /// so its request may reach the pane thread only after the pane has been
    /// told to stop, and be dropped unanswered, leaving a gap before the
    /// closed frame. This one is posted before the pane is dropped, so the
    /// pane thread answers it; whichever request it answers first wins, and
    /// the other changes nothing.
    fn close_pane(
        &self,
        pane: PaneHandle,
        offset: u64,
    ) -> Option<(PaneHandle, Option<Snapshotter>)> {
        let mut state = self.lock();
        let ask = state.panes.get_mut(&pane).and_then(|p| {
            p.closed_at = Some(offset);
            (p.lag != Lag::Live).then(|| {
                p.lag = Lag::Asked;
                (pane, p.snapshotter.clone())
            })
        });
        drop(state);
        self.ready.notify_one();
        ask
    }

    /// Takes the next frame to write, waiting for one. Control frames go
    /// first, then the panes take turns, one frame each. `None` once the
    /// outbox is closed.
    pub(super) fn next(&self) -> Option<Vec<u8>> {
        let mut state = self.lock();
        loop {
            if state.closed {
                return None;
            }
            if let Some(frame) = state.control.pop_front() {
                return Some(frame);
            }
            if state.draining {
                return None;
            }
            if let Some((_, frame)) = state.events.pop_front() {
                drop(state);
                self.room.notify_one();
                return Some(frame);
            }
            if let Some(frame) = state.clipboard.take() {
                return Some(frame);
            }
            let mut asks = Vec::new();
            let mut due = None;
            let frame = state.next_pane_frame(&mut asks, &mut due, Instant::now());
            if !asks.is_empty() {
                drop(state);
                self.ask_snapshots(asks);
                state = self.lock();
                if frame.is_none() {
                    continue;
                }
            }
            if let Some(frame) = frame {
                return Some(frame);
            }
            // Wait for news, or until coalesced output is due.
            state = match due {
                Some(due) => {
                    let wait = due.saturating_duration_since(Instant::now());
                    self.ready
                        .wait_timeout(state, wait)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .ready
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }

    /// Asks for the snapshots-on-lag [`OutState::next_pane_frame`] found
    /// due. Takes no lock: a snapshotter that can't post its job drops the
    /// request, which locks this outbox.
    fn ask_snapshots(&self, asks: Vec<(PaneHandle, Option<Snapshotter>)>) {
        for (pane, snapshotter) in asks {
            let request = SnapshotRequest {
                outbox: self.me.clone(),
                pane,
                answered: false,
            };
            match snapshotter {
                Some(ask) => ask(request),
                None => drop(request),
            }
        }
    }

    /// Checks an ack from the client, and wakes the writer: the ack may have
    /// opened the pane's window. An ack for a handle this outbox no longer
    /// has (unsubscribed, or its stream closed) is ignored: it was in
    /// flight. Returns the acked frame's write-to-ack time, if any.
    pub(super) fn ack(
        &self,
        pane: PaneHandle,
        ty: FrameType,
        seq: u64,
    ) -> Result<Option<Duration>, UnexpectedAck> {
        let mut state = self.lock();
        let Some(p) = state.panes.get_mut(&pane) else {
            return Ok(None);
        };
        let rtt = p.flow.ack(ty, seq, Instant::now()).ok_or(UnexpectedAck)?;
        drop(state);
        self.ready.notify_one();
        Ok(Some(rtt))
    }

    /// The client typed into `pane`: its output goes out as it comes for
    /// [`JUST_TYPED`], and any it has held goes now.
    pub(super) fn typed(&self, pane: PaneHandle) {
        self.typed_at(pane, Instant::now());
    }

    fn typed_at(&self, pane: PaneHandle, now: Instant) {
        let mut state = self.lock();
        let Some(p) = state.panes.get_mut(&pane) else {
            return;
        };
        p.typed_at = Some(now);
        drop(state);
        self.ready.notify_one();
    }

    /// Whether the outbox takes nothing more: closed, or sending its last
    /// control frames before closing ([`drain`](Self::drain)).
    pub(super) fn is_closing(&self) -> bool {
        let state = self.lock();
        state.closed || state.draining
    }

    /// Whether [`close`](Self::close) was called, or the writer stopped.
    pub(super) fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// Stops the writer at once, dropping what is queued.
    pub(super) fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_all();
        self.room.notify_all();
    }

    /// Stops the writer once it has sent the queued control frames (an error
    /// response before the connection closes, say).
    pub(super) fn drain(&self) {
        self.lock().draining = true;
        self.ready.notify_all();
        self.room.notify_all();
    }

    /// Runs `f` on `pane`'s flow state and backlog stats, if it has a
    /// stream.
    #[cfg(test)]
    fn with_pane<R>(&self, pane: PaneHandle, f: impl FnOnce(&Flow, u64) -> R) -> Option<R> {
        let state = self.lock();
        state.panes.get(&pane).map(|p| f(&p.flow, p.dropped))
    }
}

impl OutState {
    /// The next pane frame to send, taking turns between panes and skipping
    /// those whose window is full. Lagging panes whose window has room are
    /// due a snapshot: they go in `asks`, to ask for once the lock is let go.
    /// Panes holding output for coalescing are skipped too; `due` becomes
    /// the earliest time one may send.
    fn next_pane_frame(
        &mut self,
        asks: &mut Vec<(PaneHandle, Option<Snapshotter>)>,
        due: &mut Option<Instant>,
        now: Instant,
    ) -> Option<Vec<u8>> {
        let coalescing = coalescing(self);
        let turn = PaneHandle::new(self.turn.max(1)).expect("not 0");
        let order: Vec<PaneHandle> = self
            .panes
            .range(turn..)
            .chain(self.panes.range(..turn))
            .filter(|(_, p)| p.started)
            .map(|(&h, _)| h)
            .collect();
        for pane in order {
            let p = self.panes.get_mut(&pane).expect("listed");
            if let Some(snap) = p.snapshots.front() {
                // A snapshot waits for room, then goes out whole: it is
                // acked only once its last frame is in.
                if snap.sent == 0 {
                    // room() first: it may shrink the window want() checks.
                    let room = p.flow.room(now);
                    p.flow.want((snap.data.len() + HEADER_LEN) as u64);
                    if room == 0 {
                        continue;
                    }
                }
                self.turn = pane.get().wrapping_add(1);
                return Some(snapshot_frame(pane, p, now));
            }
            match p.lag {
                Lag::Live => {}
                Lag::Asked => continue,
                Lag::Waiting => {
                    // Ask once the window has room, so the snapshot is as
                    // fresh as it can be when it goes out.
                    let room = p.flow.room(now);
                    p.flow.want(u64::MAX);
                    if room > 0 {
                        p.lag = Lag::Asked;
                        asks.push((pane, p.snapshotter.clone()));
                    }
                    continue;
                }
            }
            // A resize goes as soon as the output before it has, without
            // waiting for the window: it is tiny and not acked.
            if let Some(&(at, size)) = p.resizes.front()
                && p.chunks.front().is_none_or(|c| c.next_offset() >= at)
            {
                p.resizes.pop_front();
                self.turn = pane.get().wrapping_add(1);
                let frame = Frame::Resized {
                    pane,
                    offset: at,
                    size,
                };
                return Some(frame.to_bytes().expect("a resized frame is valid"));
            }
            if !p.chunks.is_empty() {
                let held = if coalescing { p.held_until(now) } else { None };
                if let Some(at) = held {
                    *due = Some(due.map_or(at, |d| d.min(at)));
                    continue;
                }
                let room = p.flow.room(now);
                p.flow.want((p.queued + HEADER_LEN) as u64);
                if room == 0 {
                    continue;
                }
                self.turn = pane.get().wrapping_add(1);
                return Some(output_frame(pane, p, room, now));
            }
            if let Some(offset) = p.closed_at {
                self.panes.remove(&pane);
                self.turn = pane.get().wrapping_add(1);
                let frame = Frame::Closed { pane, offset };
                return Some(frame.to_bytes().expect("a closed frame is valid"));
            }
        }
        None
    }
}

/// Whether output is coalesced: always, but in tests that leave it off.
fn coalescing(_state: &OutState) -> bool {
    #[cfg(test)]
    return _state.coalescing;
    #[cfg(not(test))]
    true
}

/// Takes the next frame of `p`'s snapshot, up to [`MAX_OUTPUT_FRAME`] bytes
/// of it. The snapshot is in flight (one entry, acked once) from its last
/// frame on.
fn snapshot_frame(pane: PaneHandle, p: &mut PaneOut, now: Instant) -> Vec<u8> {
    let snap = p.snapshots.front_mut().expect("has a snapshot");
    let rest = &snap.data[snap.sent..];
    let take = rest.len().min(MAX_OUTPUT_FRAME);
    let more = take < rest.len();
    let header = Header {
        ty: FrameType::Snapshot,
        more,
        pane: Some(pane),
        seq: snap.offset,
        len: u32::try_from(take).expect("at most MAX_OUTPUT_FRAME"),
    };
    let mut frame = Vec::with_capacity(HEADER_LEN + take);
    frame.extend_from_slice(&header.to_bytes());
    frame.extend_from_slice(&rest[..take]);
    snap.sent += take;
    snap.wire_len += frame.len();
    if !more {
        let (offset, wire_len) = (snap.offset, snap.wire_len);
        p.snapshots.pop_front();
        p.flow.sent(FrameType::Snapshot, offset, wire_len, now);
    }
    frame
}

/// Takes contiguous output from the front of `p` and encodes it as one output
/// frame, recording it as in flight. The frame carries up to
/// [`MAX_OUTPUT_FRAME`] bytes, and no more than fits in `room` (wire bytes
/// the window has room for), but at least [`MIN_FRAME`] if there is that
/// much.
fn output_frame(pane: PaneHandle, p: &mut PaneOut, room: u64, now: Instant) -> Vec<u8> {
    let fits = usize::try_from(room)
        .unwrap_or(usize::MAX)
        .saturating_sub(HEADER_LEN);
    let offset = p.chunks.front().expect("not empty").next_offset();
    // Output after a resize waits for its resized frame.
    let before_resize = p.resizes.front().map_or(usize::MAX, |&(at, _)| {
        usize::try_from(at - offset).unwrap_or(usize::MAX)
    });
    let limit = fits.clamp(MIN_FRAME, MAX_OUTPUT_FRAME).min(before_resize);
    let mut payload = Vec::new();
    while let Some(chunk) = p.chunks.front_mut() {
        // Output after a dropped backlog starts a new frame.
        if chunk.next_offset() != offset + payload.len() as u64 {
            break;
        }
        let take = chunk.rest().len().min(limit - payload.len());
        payload.extend_from_slice(&chunk.rest()[..take]);
        chunk.sent += take;
        if chunk.rest().is_empty() {
            p.chunks.pop_front();
        }
        if payload.len() == limit {
            break;
        }
    }
    p.queued -= payload.len();
    // While the queue isn't empty, a burst is going out: the rest follows
    // as the window allows, without waiting.
    p.flushed_at = p.chunks.is_empty().then_some(now);
    let header = Header {
        ty: FrameType::Output,
        more: false,
        pane: Some(pane),
        seq: offset,
        len: u32::try_from(payload.len()).expect("at most MAX_OUTPUT_FRAME"),
    };
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.extend_from_slice(&header.to_bytes());
    frame.extend_from_slice(&payload);
    p.flow.sent(FrameType::Output, offset, frame.len(), now);
    frame
}

#[cfg(test)]
mod tests {
    use baud_proto::frame::decode;

    use super::*;

    fn pane(n: u32) -> PaneHandle {
        PaneHandle::new(n).unwrap()
    }

    fn started(outbox: &Arc<Outbox>, tap: &Tap, n: u32) -> u64 {
        outbox.add_pane(pane(n), None);
        let offset = tap.subscribe(outbox, pane(n)).unwrap();
        outbox.start_pane(pane(n));
        offset
    }

    /// Lets `pane(n)` have as much in flight as a window ever allows, for
    /// tests about something else.
    fn widen(outbox: &Outbox, n: u32) {
        outbox.lock().panes.get_mut(&pane(n)).unwrap().flow.window = MAX_WINDOW;
    }

    /// The next frame, if one is ready without waiting.
    fn try_next(outbox: &Outbox) -> Option<Frame> {
        try_next_at(outbox, Instant::now())
    }

    /// The next frame, if one is ready at `now`.
    fn try_next_at(outbox: &Outbox, now: Instant) -> Option<Frame> {
        let mut state = outbox.lock();
        let control = state.control.pop_front();
        let event = || state.events.pop_front().map(|(_, f)| f);
        let bytes = match control.or_else(event).or_else(|| state.clipboard.take()) {
            Some(c) => c,
            None => {
                let mut asks = Vec::new();
                let frame = state.next_pane_frame(&mut asks, &mut None, now);
                drop(state);
                outbox.ask_snapshots(asks);
                frame?
            }
        };
        let (frame, n) = decode(&bytes).unwrap().unwrap();
        assert_eq!(n, bytes.len());
        Some(frame)
    }

    fn output(pane_n: u32, offset: u64, data: &[u8]) -> Frame {
        Frame::Output {
            pane: pane(pane_n),
            offset,
            data: data.to_vec(),
        }
    }

    #[test]
    fn output_is_held_until_started() {
        let tap = Tap::new();
        tap.output(b"before".to_vec());
        let outbox = Outbox::new();
        outbox.add_pane(pane(1), None);
        assert_eq!(tap.subscribe(&outbox, pane(1)), Some(6));
        tap.output(b"ab".to_vec());
        assert_eq!(try_next(&outbox), None);
        outbox.start_pane(pane(1));
        assert_eq!(try_next(&outbox), Some(output(1, 6, b"ab")));
    }

    #[test]
    fn queued_chunks_merge_up_to_the_frame_limit() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        widen(&outbox, 1);
        tap.output(b"ab".to_vec());
        tap.output(b"cd".to_vec());
        assert_eq!(try_next(&outbox), Some(output(1, 0, b"abcd")));

        tap.output(vec![b'x'; MAX_OUTPUT_FRAME + 10]);
        let Some(Frame::Output { offset, data, .. }) = try_next(&outbox) else {
            panic!()
        };
        assert_eq!((offset, data.len()), (4, MAX_OUTPUT_FRAME));
        let rest = (4 + MAX_OUTPUT_FRAME) as u64;
        assert_eq!(try_next(&outbox), Some(output(1, rest, &[b'x'; 10])));
        assert_eq!(try_next(&outbox), None);
    }

    /// Turns coalescing on, for the tests about it.
    fn coalesce(outbox: &Outbox) {
        outbox.lock().coalescing = true;
    }

    /// When `pane(1)` must send its held output, at `now`, if it holds any.
    fn due(outbox: &Outbox, now: Instant) -> Option<Instant> {
        let mut due = None;
        let mut state = outbox.lock();
        assert!(
            state
                .next_pane_frame(&mut Vec::new(), &mut due, now)
                .is_none()
        );
        due
    }

    // These tests run on a clock of their own (`t0` and offsets from it), so
    // a slow test machine can't change what they see.

    #[test]
    fn output_soon_after_a_flush_waits_one_interval_and_goes_as_one_frame() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        coalesce(&outbox);
        started(&outbox, &tap, 1);
        let t0 = Instant::now();
        // Nothing was sent lately: the first output goes at once.
        tap.output(b"a".to_vec());
        assert_eq!(try_next_at(&outbox, t0), Some(output(1, 0, b"a")));
        // Then output waits for the interval, and what came meanwhile is
        // one frame.
        tap.output(b"b".to_vec());
        tap.output(b"c".to_vec());
        let almost = t0 + COALESCE - Duration::from_millis(1);
        assert_eq!(try_next_at(&outbox, almost), None);
        assert_eq!(
            due(&outbox, almost),
            Some(t0 + COALESCE),
            "the writer wakes then"
        );
        assert_eq!(
            try_next_at(&outbox, t0 + COALESCE),
            Some(output(1, 1, b"bc"))
        );
    }

    #[test]
    fn output_goes_at_once_just_after_input() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        coalesce(&outbox);
        started(&outbox, &tap, 1);
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        tap.output(b"$ ".to_vec());
        assert_eq!(try_next_at(&outbox, t0), Some(output(1, 0, b"$ ")));
        outbox.typed_at(pane(1), ms(1));
        tap.output(b"l".to_vec());
        assert_eq!(
            try_next_at(&outbox, ms(2)),
            Some(output(1, 2, b"l")),
            "the echo"
        );
        tap.output(b"s".to_vec());
        assert_eq!(try_next_at(&outbox, ms(3)), Some(output(1, 3, b"s")));
        // Once the input is older than JUST_TYPED, output is coalesced
        // again.
        let later = ms(1) + JUST_TYPED;
        tap.output(b"\r\n".to_vec());
        assert_eq!(try_next_at(&outbox, later), Some(output(1, 4, b"\r\n")));
        tap.output(b"x".to_vec());
        assert_eq!(try_next_at(&outbox, later), None);
    }

    #[test]
    fn input_releases_held_output() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        coalesce(&outbox);
        started(&outbox, &tap, 1);
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        tap.output(b"a".to_vec());
        assert_eq!(try_next_at(&outbox, t0), Some(output(1, 0, b"a")));
        tap.output(b"b".to_vec());
        assert_eq!(try_next_at(&outbox, ms(1)), None);
        outbox.typed_at(pane(1), ms(2));
        assert_eq!(try_next_at(&outbox, ms(2)), Some(output(1, 1, b"b")));
    }

    #[test]
    fn a_full_frame_and_a_closed_block_dont_wait() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        coalesce(&outbox);
        started(&outbox, &tap, 1);
        widen(&outbox, 1);
        let t0 = Instant::now();
        tap.output(b"a".to_vec());
        assert_eq!(try_next_at(&outbox, t0), Some(output(1, 0, b"a")));
        tap.output(vec![b'x'; MAX_OUTPUT_FRAME]);
        let Some(Frame::Output { data, .. }) = try_next_at(&outbox, t0) else {
            panic!("a whole frame's worth waits for nothing")
        };
        assert_eq!(data.len(), MAX_OUTPUT_FRAME);

        tap.output(b"bye".to_vec());
        assert_eq!(try_next_at(&outbox, t0), None);
        tap.close();
        let end = 1 + MAX_OUTPUT_FRAME as u64;
        assert_eq!(try_next_at(&outbox, t0), Some(output(1, end, b"bye")));
        assert_eq!(
            try_next_at(&outbox, t0),
            Some(Frame::Closed {
                pane: pane(1),
                offset: end + 3
            })
        );
    }

    #[test]
    fn a_small_window_holds_no_more_than_one_frame_so_the_client_doesnt_lag() {
        // At the initial window the backlog cap is 64 KiB: held output must
        // go out well before that.
        let tap = Tap::new();
        let outbox = Outbox::new();
        coalesce(&outbox);
        started(&outbox, &tap, 1);
        let t0 = Instant::now();
        tap.output(b"a".to_vec());
        assert_eq!(try_next_at(&outbox, t0), Some(output(1, 0, b"a")));
        // A frame's worth for the window, of which one frame (the "a") is
        // in flight.
        tap.output(vec![b'x'; INITIAL_WINDOW as usize - HEADER_LEN]);
        let Some(Frame::Output { data, .. }) = try_next_at(&outbox, t0) else {
            panic!("a full frame for the window waits for nothing")
        };
        let room = INITIAL_WINDOW as usize - (HEADER_LEN + 1) - HEADER_LEN;
        assert_eq!(data.len(), room, "cut to the room left");
        assert_eq!(outbox.with_pane(pane(1), |_, dropped| dropped), Some(0));
    }

    #[test]
    fn the_rest_of_a_burst_follows_without_waiting() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        coalesce(&outbox);
        started(&outbox, &tap, 1);
        widen(&outbox, 1);
        let t0 = Instant::now();
        tap.output(b"a".to_vec());
        assert_eq!(try_next_at(&outbox, t0), Some(output(1, 0, b"a")));
        tap.output(vec![b'x'; MAX_OUTPUT_FRAME + 10]);
        let Some(Frame::Output { data, .. }) = try_next_at(&outbox, t0) else {
            panic!("a whole frame's worth waits for nothing")
        };
        assert_eq!(data.len(), MAX_OUTPUT_FRAME);
        let rest = 1 + MAX_OUTPUT_FRAME as u64;
        assert_eq!(try_next_at(&outbox, t0), Some(output(1, rest, &[b'x'; 10])));
    }

    #[test]
    fn the_writer_sends_held_output_when_it_is_due() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        coalesce(&outbox);
        started(&outbox, &tap, 1);
        tap.output(b"a".to_vec());
        assert!(outbox.next().is_some());
        let flushed = outbox.lock().panes[&pane(1)].flushed_at.unwrap();
        tap.output(b"b".to_vec());
        let frame = outbox.next().expect("the held output");
        assert!(Instant::now() >= flushed + COALESCE, "it waited");
        assert_eq!(decode(&frame).unwrap().unwrap().0, output(1, 1, b"b"));
    }

    #[test]
    fn only_the_latest_clipboard_write_waits_and_it_follows_control() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        tap.output(vec![1; 3]);
        let control = |s: &str| Frame::Control(s.into()).to_bytes().unwrap();
        assert!(outbox.set_clipboard(control("\"old\"")));
        assert!(outbox.set_clipboard(control("\"new\"")));
        assert!(outbox.push_control(control("{}")));
        assert_eq!(try_next(&outbox), Some(Frame::Control("{}".into())));
        assert_eq!(try_next(&outbox), Some(Frame::Control("\"new\"".into())));
        assert_eq!(try_next(&outbox), Some(output(1, 0, &[1; 3])));
        assert_eq!(try_next(&outbox), None);
        outbox.close();
        assert!(!outbox.set_clipboard(control("\"late\"")));
    }

    #[test]
    fn events_follow_control_wait_for_room_and_stop_when_removed() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        tap.output(vec![1; 3]);
        let control = |s: &str| Frame::Control(s.into()).to_bytes().unwrap();
        // Not added yet: refused.
        assert!(!outbox.push_event(1, control("\"early\"")));
        outbox.add_event_sub(1);
        outbox.add_event_sub(2);
        assert!(outbox.has_event_sub(1));
        assert!(outbox.push_event(1, control("\"e1\"")));
        assert!(outbox.push_event(2, control("\"e2\"")));
        assert!(outbox.push_control(control("{}")));
        assert_eq!(try_next(&outbox), Some(Frame::Control("{}".into())));
        assert_eq!(try_next(&outbox), Some(Frame::Control("\"e1\"".into())));
        // Removing a subscription drops what it had queued.
        assert!(outbox.remove_event_sub(2));
        assert!(!outbox.remove_event_sub(2));
        assert!(!outbox.has_event_sub(2));
        assert!(!outbox.push_event(2, control("\"late\"")));
        assert_eq!(try_next(&outbox), Some(output(1, 0, &[1; 3])));
        assert_eq!(try_next(&outbox), None);

        // A full queue holds the pusher until the writer takes one.
        for _ in 0..EVENT_FRAMES {
            assert!(outbox.push_event(1, control("\"x\"")));
        }
        let pusher = {
            let outbox = Arc::clone(&outbox);
            std::thread::spawn(move || outbox.push_event(1, control("\"last\"")))
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!pusher.is_finished());
        assert!(outbox.next().is_some());
        assert!(pusher.join().unwrap());
        // Closing wakes a waiting pusher, which gives up.
        let pusher = {
            let outbox = Arc::clone(&outbox);
            std::thread::spawn(move || outbox.push_event(1, control("\"never\"")))
        };
        std::thread::sleep(Duration::from_millis(50));
        outbox.close();
        assert!(!pusher.join().unwrap());
        assert!(!outbox.has_event_sub(1));
    }

    #[test]
    fn control_goes_first_and_panes_take_turns() {
        let tap1 = Tap::new();
        let tap2 = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap1, 1);
        started(&outbox, &tap2, 2);
        widen(&outbox, 1);
        tap1.output(vec![1; MAX_OUTPUT_FRAME * 2]);
        tap2.output(vec![2; 3]);
        assert!(outbox.push_control(Frame::Control("{}".into()).to_bytes().unwrap()));
        assert_eq!(try_next(&outbox), Some(Frame::Control("{}".into())));
        assert_eq!(try_next(&outbox).unwrap().pane(), Some(pane(1)));
        assert_eq!(try_next(&outbox), Some(output(2, 0, &[2; 3])));
        assert_eq!(try_next(&outbox).unwrap().pane(), Some(pane(1)));
        assert_eq!(try_next(&outbox), None);
    }

    #[test]
    fn close_sends_the_rest_then_closed() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        tap.output(b"bye".to_vec());
        tap.close();
        tap.output(b"late".to_vec());
        assert_eq!(try_next(&outbox), Some(output(1, 0, b"bye")));
        assert_eq!(
            try_next(&outbox),
            Some(Frame::Closed {
                pane: pane(1),
                offset: 3
            })
        );
        assert_eq!(try_next(&outbox), None);
        // The stream is gone, so its late acks are ignored.
        assert_eq!(outbox.ack(pane(1), FrameType::Output, 0), Ok(None));
        let other = Outbox::new();
        other.add_pane(pane(1), None);
        assert_eq!(tap.subscribe(&other, pane(1)), None);
    }

    #[test]
    fn unsubscribe_and_dropped_outboxes_stop_the_flow() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        tap.unsubscribe(&outbox, pane(1));
        tap.output(b"x".to_vec());
        assert_eq!(try_next(&outbox), None);

        let gone = Outbox::new();
        started(&gone, &tap, 2);
        drop(gone);
        tap.output(b"y".to_vec());
        assert!(lock(&tap.state).subscribers.is_empty());
    }

    #[test]
    fn acks_match_frames_in_order_and_time_them() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        for i in 0..3u8 {
            tap.output(vec![i; 10]);
            try_next(&outbox).unwrap();
        }
        let in_flight = |o: &Outbox| o.with_pane(pane(1), |f, _| f.frames_in_flight()).unwrap();
        assert_eq!(in_flight(&outbox), 3);
        assert_eq!(
            outbox.with_pane(pane(1), |f, _| f.bytes_in_flight()),
            Some(3 * (HEADER_LEN as u64 + 10))
        );
        // Not a frame boundary, and not a type that is acked.
        assert_eq!(
            outbox.ack(pane(1), FrameType::Output, 5),
            Err(UnexpectedAck)
        );
        assert_eq!(outbox.ack(pane(1), FrameType::Input, 0), Err(UnexpectedAck));
        assert!(outbox.ack(pane(1), FrameType::Output, 0).unwrap().is_some());
        assert_eq!(in_flight(&outbox), 2);
        // Acking the last frame covers the one before it.
        assert!(
            outbox
                .ack(pane(1), FrameType::Output, 20)
                .unwrap()
                .is_some()
        );
        assert_eq!(in_flight(&outbox), 0);
        // Already acked.
        assert_eq!(
            outbox.ack(pane(1), FrameType::Output, 10),
            Err(UnexpectedAck)
        );
        let (rtt, min) = outbox
            .with_pane(pane(1), |f, _| (f.rtt(), f.min_rtt()))
            .unwrap();
        assert!(rtt.is_some() && min.is_some() && min <= rtt);
    }

    /// Snapshot requests a test answers by hand.
    #[derive(Clone, Default)]
    struct Asked(Arc<Mutex<Vec<SnapshotRequest>>>);

    impl Asked {
        fn snapshotter(&self) -> Snapshotter {
            let asked = self.clone();
            Arc::new(move |request| lock(&asked.0).push(request))
        }

        fn take(&self) -> Vec<SnapshotRequest> {
            std::mem::take(&mut *lock(&self.0))
        }
    }

    /// Like [`started`], with snapshots-on-lag asked of `asked`.
    fn started_lagging(outbox: &Arc<Outbox>, tap: &Tap, n: u32, asked: &Asked) -> u64 {
        outbox.add_pane(pane(n), Some(asked.snapshotter()));
        let offset = tap.subscribe(outbox, pane(n)).unwrap();
        outbox.start_pane(pane(n));
        offset
    }

    fn snapshot_of(pane_n: u32, offset: u64, data: &[u8]) -> Frame {
        Frame::Snapshot {
            pane: pane(pane_n),
            offset,
            more: false,
            data: data.to_vec(),
        }
    }

    #[test]
    fn a_backlog_past_two_windows_is_replaced_by_a_snapshot() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        let asked = Asked::default();
        started_lagging(&outbox, &tap, 1, &asked);
        // Two initial windows is under the floor, so the floor is the cap.
        assert_eq!(2 * INITIAL_WINDOW as usize, MIN_BACKLOG_LIMIT);
        tap.output(vec![0; MIN_BACKLOG_LIMIT]);
        assert!(asked.take().is_empty(), "at the cap, not past it");
        tap.output(vec![0; 1]);
        let behind = MIN_BACKLOG_LIMIT as u64 + 1;
        assert_eq!(
            outbox.with_pane(pane(1), |_, dropped| dropped),
            Some(behind)
        );
        // The window has room, so the writer asks for a snapshot, once.
        assert_eq!(try_next(&outbox), None);
        let mut requests = asked.take();
        assert_eq!(requests.len(), 1);
        assert_eq!(try_next(&outbox), None);
        assert!(asked.take().is_empty());
        // Output before the pane thread takes it is dropped: the snapshot
        // covers it.
        tap.output(b"skipped".to_vec());
        let at = behind + 7;
        tap.lag_snapshot(requests.remove(0), at, || b"screen".to_vec());
        tap.output(b"after".to_vec());
        assert_eq!(try_next(&outbox), Some(snapshot_of(1, at, b"screen")));
        assert_eq!(try_next(&outbox), Some(output(1, at, b"after")));
        assert_eq!(outbox.with_pane(pane(1), |_, dropped| dropped), Some(at));
    }

    #[test]
    fn the_peak_backlog_counts_queued_output_and_snapshots_across_panes() {
        let stats = Arc::new(DataStats::default());
        let tap = Tap::new();
        let other = Tap::new();
        let outbox = Outbox::with_stats(Arc::clone(&stats));
        let asked = Asked::default();
        started_lagging(&outbox, &tap, 1, &asked);
        started(&outbox, &other, 2);
        tap.output(vec![0; 1000]);
        other.output(vec![0; 500]);
        assert_eq!(stats.peak_backlog(), 1500, "summed over panes");
        // Sending lowers the backlog, not the peak.
        while try_next(&outbox).is_some() {}
        assert_eq!(stats.peak_backlog(), 1500);
        // Past the cap the backlog is dropped, so the peak stays at about
        // the cap; the snapshot that replaces it counts while it is queued.
        tap.output(vec![0; MIN_BACKLOG_LIMIT]);
        tap.output(vec![0; MIN_BACKLOG_LIMIT]);
        assert_eq!(stats.peak_backlog(), MIN_BACKLOG_LIMIT);
        assert_eq!(try_next(&outbox), None);
        let request = asked.take().remove(0);
        let at = 1000 + 2 * MIN_BACKLOG_LIMIT as u64;
        tap.lag_snapshot(request, at, || vec![0; MIN_BACKLOG_LIMIT + 1]);
        assert_eq!(stats.peak_backlog(), MIN_BACKLOG_LIMIT + 1);
    }

    #[test]
    fn a_lagging_pane_asks_for_its_snapshot_when_the_window_has_room() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        let asked = Asked::default();
        started_lagging(&outbox, &tap, 1, &asked);
        tap.output(vec![0; INITIAL_WINDOW as usize]);
        let Some(Frame::Output { offset, .. }) = try_next(&outbox) else {
            panic!()
        };
        // The window is full, and the backlog goes past its cap.
        tap.output(vec![0; MIN_BACKLOG_LIMIT]);
        assert_eq!(try_next(&outbox), None);
        assert!(asked.take().is_empty(), "no room yet");
        assert!(outbox.ack(pane(1), FrameType::Output, offset).is_ok());
        assert_eq!(try_next(&outbox), None);
        assert_eq!(asked.take().len(), 1);
    }

    #[test]
    fn a_snapshot_that_cant_come_leaves_a_gap() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        let asked = Asked::default();
        started_lagging(&outbox, &tap, 1, &asked);
        tap.output(vec![0; MIN_BACKLOG_LIMIT + 1]);
        assert_eq!(try_next(&outbox), None);
        // The pane thread stopped: the request is dropped unanswered.
        drop(asked.take());
        tap.output(b"z".to_vec());
        let at = MIN_BACKLOG_LIMIT as u64 + 1;
        assert_eq!(try_next(&outbox), Some(output(1, at, b"z")));
    }

    #[test]
    fn a_snapshot_that_panics_leaves_a_gap_not_a_stuck_pane() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        let asked = Asked::default();
        started_lagging(&outbox, &tap, 1, &asked);
        tap.output(vec![0; MIN_BACKLOG_LIMIT + 1]);
        assert_eq!(try_next(&outbox), None);
        let request = asked.take().remove(0);
        let at = MIN_BACKLOG_LIMIT as u64 + 1;
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tap.lag_snapshot(request, at, || panic!("the terminal broke"));
        }));
        assert!(panicked.is_err());
        tap.output(b"z".to_vec());
        assert_eq!(try_next(&outbox), Some(output(1, at, b"z")));
    }

    #[test]
    fn a_lagging_pane_that_closes_asks_at_once_then_gets_snapshot_and_closed() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        let asked = Asked::default();
        started_lagging(&outbox, &tap, 1, &asked);
        // Fill the window, then lag: no room, so no snapshot asked for yet.
        tap.output(vec![0; INITIAL_WINDOW as usize]);
        assert!(try_next(&outbox).is_some());
        let end = INITIAL_WINDOW + MIN_BACKLOG_LIMIT as u64 + 1;
        tap.output(vec![0; MIN_BACKLOG_LIMIT + 1]);
        assert_eq!(try_next(&outbox), None);
        assert!(asked.take().is_empty());
        // Closing asks now: the pane is dropped next, so asking once the
        // window has room would be too late.
        tap.close();
        let mut requests = asked.take();
        assert_eq!(requests.len(), 1);
        tap.lag_snapshot(requests.remove(0), end, || b"last screen".to_vec());
        // The snapshot still waits for room.
        assert_eq!(try_next(&outbox), None);
        let first = outbox
            .with_pane(pane(1), |f, _| f.in_flight[0].seq)
            .unwrap();
        assert!(outbox.ack(pane(1), FrameType::Output, first).is_ok());
        assert_eq!(try_next(&outbox), Some(snapshot_of(1, end, b"last screen")));
        assert_eq!(
            try_next(&outbox),
            Some(Frame::Closed {
                pane: pane(1),
                offset: end
            })
        );
    }

    #[test]
    fn a_pane_that_closes_while_its_ask_is_on_the_way_asks_again() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        let asked = Asked::default();
        started_lagging(&outbox, &tap, 1, &asked);
        let end = MIN_BACKLOG_LIMIT as u64 + 1;
        tap.output(vec![0; end as usize]);
        // The writer asks, but its request hasn't reached the pane thread
        // when the block closes.
        assert_eq!(try_next(&outbox), None);
        let late = asked.take();
        assert_eq!(late.len(), 1);
        tap.close();
        let mut requests = asked.take();
        assert_eq!(requests.len(), 1, "the close asks again");
        tap.lag_snapshot(requests.remove(0), end, || b"last".to_vec());
        // The pane thread stopped before the writer's request got there.
        drop(late);
        assert_eq!(try_next(&outbox), Some(snapshot_of(1, end, b"last")));
        assert_eq!(
            try_next(&outbox),
            Some(Frame::Closed {
                pane: pane(1),
                offset: end
            })
        );

        // The other way round: the writer's request is answered first, and
        // the close's changes nothing.
        let tap = Tap::new();
        let outbox = Outbox::new();
        started_lagging(&outbox, &tap, 1, &asked);
        tap.output(vec![0; end as usize]);
        assert_eq!(try_next(&outbox), None);
        let first = asked.take().remove(0);
        tap.close();
        let second = asked.take().remove(0);
        tap.lag_snapshot(first, end, || b"first".to_vec());
        tap.lag_snapshot(second, end, || panic!("not wanted any more"));
        assert_eq!(try_next(&outbox), Some(snapshot_of(1, end, b"first")));
        assert!(matches!(try_next(&outbox), Some(Frame::Closed { .. })));
    }

    #[test]
    fn a_snapshot_asked_at_the_close_waits_for_one_half_sent() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        let asked = Asked::default();
        outbox.add_pane(pane(1), Some(asked.snapshotter()));
        let big: Vec<u8> = (0..MAX_OUTPUT_FRAME + 10).map(|i| i as u8).collect();
        tap.attach(&outbox, pane(1), None, || big.clone()).unwrap();
        outbox.start_pane(pane(1));
        let Some(Frame::Snapshot { more: true, .. }) = try_next(&outbox) else {
            panic!("expected the attach snapshot's first frame")
        };
        // The pane lags, then closes, with the attach snapshot half sent:
        // the snapshot asked for at the close queues behind it.
        let end = MIN_BACKLOG_LIMIT as u64 + 1;
        tap.output(vec![0; end as usize]);
        tap.close();
        tap.lag_snapshot(asked.take().remove(0), end, || b"last".to_vec());
        assert!(matches!(
            try_next(&outbox),
            Some(Frame::Snapshot { offset: 0, more: false, data, .. }) if data.len() == 10
        ));
        // The new one waits for room, the attach snapshot filling the window.
        assert_eq!(try_next(&outbox), None);
        assert!(matches!(
            outbox.ack(pane(1), FrameType::Snapshot, 0),
            Ok(Some(_))
        ));
        assert_eq!(try_next(&outbox), Some(snapshot_of(1, end, b"last")));
        assert_eq!(
            try_next(&outbox),
            Some(Frame::Closed {
                pane: pane(1),
                offset: end
            })
        );
    }

    #[test]
    fn a_snapshot_after_the_close_ends_the_stream_at_its_offset() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        let asked = Asked::default();
        started_lagging(&outbox, &tap, 1, &asked);
        let end = MIN_BACKLOG_LIMIT as u64 + 1;
        tap.output(vec![0; end as usize]);
        tap.close();
        // The program was killed after the close, and its terminal took a
        // few more bytes the tap no longer forwarded.
        tap.lag_snapshot(asked.take().remove(0), end + 5, || b"killed".to_vec());
        assert_eq!(try_next(&outbox), Some(snapshot_of(1, end + 5, b"killed")));
        assert_eq!(
            try_next(&outbox),
            Some(Frame::Closed {
                pane: pane(1),
                offset: end + 5
            })
        );
    }

    #[test]
    fn a_queued_snapshot_survives_an_overflow_and_a_fresh_one_follows() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        let asked = Asked::default();
        outbox.add_pane(pane(1), Some(asked.snapshotter()));
        tap.attach(&outbox, pane(1), None, || b"attach".to_vec())
            .unwrap();
        outbox.start_pane(pane(1));
        // The backlog overflows before the writer gets to the attach
        // snapshot: the snapshot stays, the output goes.
        tap.output(vec![0; MIN_BACKLOG_LIMIT + 1]);
        assert_eq!(try_next(&outbox), Some(snapshot_of(1, 0, b"attach")));
        // Then the pane asks for a fresh one; it too survives an overflow
        // while it waits for the writer.
        assert_eq!(try_next(&outbox), None);
        let at = MIN_BACKLOG_LIMIT as u64 + 1;
        tap.lag_snapshot(asked.take().remove(0), at, || b"fresh".to_vec());
        tap.output(vec![0; MIN_BACKLOG_LIMIT + 1]);
        assert_eq!(try_next(&outbox), Some(snapshot_of(1, at, b"fresh")));
        assert_eq!(try_next(&outbox), None);
        assert_eq!(asked.take().len(), 1, "and asks for the next");
    }

    #[test]
    fn drain_sends_control_then_stops() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        tap.output(b"out".to_vec());
        assert!(outbox.push_control(Frame::Control("{}".into()).to_bytes().unwrap()));
        outbox.drain();
        assert!(outbox.next().is_some());
        assert_eq!(outbox.next(), None);
    }

    /// Attaches `pane(n)` and starts it, with a snapshot of `snapshot`.
    fn attach_started(
        outbox: &Arc<Outbox>,
        tap: &Tap,
        n: u32,
        resume: Option<u64>,
        snapshot: &[u8],
    ) -> Result<Attached, AttachError> {
        outbox.add_pane(pane(n), None);
        let attached = tap.attach(outbox, pane(n), resume, || snapshot.to_vec());
        outbox.start_pane(pane(n));
        attached
    }

    #[test]
    fn a_snapshot_goes_first_in_parts_and_is_acked_once() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        tap.output(b"before".to_vec());
        let data: Vec<u8> = (0..MAX_OUTPUT_FRAME * 2 + 10).map(|i| i as u8).collect();
        let attached = attach_started(&outbox, &tap, 1, None, &data).unwrap();
        assert_eq!(
            attached,
            Attached {
                offset: 6,
                snapshot: true
            }
        );
        tap.output(b"after".to_vec());
        // The snapshot is larger than the window, but once it starts it goes
        // out whole.
        assert!(data.len() as u64 > INITIAL_WINDOW);
        let mut parts = Vec::new();
        for _ in 0..3 {
            match try_next(&outbox) {
                Some(Frame::Snapshot {
                    pane: p,
                    offset: 6,
                    more,
                    data,
                }) if p == pane(1) => parts.push((more, data)),
                other => panic!("expected a snapshot frame, got {other:?}"),
            }
        }
        let flags: Vec<bool> = parts.iter().map(|p| p.0).collect();
        assert_eq!(flags, [true, true, false]);
        assert_eq!(
            parts.iter().flat_map(|p| p.1.clone()).collect::<Vec<_>>(),
            data
        );
        // It is one frame in flight, which fills the window: the output
        // waits for its ack.
        assert_eq!(
            outbox.with_pane(pane(1), |flow, _| flow.frames_in_flight()),
            Some(1)
        );
        assert_eq!(try_next(&outbox), None);
        assert!(matches!(
            outbox.ack(pane(1), FrameType::Snapshot, 6),
            Ok(Some(_))
        ));
        assert_eq!(try_next(&outbox), Some(output(1, 6, b"after")));
        assert_eq!(
            outbox.with_pane(pane(1), |flow, _| flow.frames_in_flight()),
            Some(1)
        );
        assert_eq!(
            outbox.ack(pane(1), FrameType::Snapshot, 6),
            Err(UnexpectedAck)
        );
    }

    #[test]
    fn a_resume_sends_retained_output_from_its_offset() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        tap.output(b"0123".to_vec());
        tap.output(b"4567".to_vec());
        let attached = attach_started(&outbox, &tap, 1, Some(2), b"unused").unwrap();
        assert_eq!(
            attached,
            Attached {
                offset: 2,
                snapshot: false
            }
        );
        tap.output(b"89".to_vec());
        assert_eq!(try_next(&outbox), Some(output(1, 2, b"23456789")));
        assert_eq!(try_next(&outbox), None);

        // From the end there is nothing to send; past it is an error.
        let other = Outbox::new();
        assert_eq!(
            attach_started(&other, &tap, 1, Some(10), b"unused").map(|a| a.snapshot),
            Ok(false)
        );
        assert_eq!(try_next(&other), None);
        assert_eq!(
            attach_started(&Outbox::new(), &tap, 1, Some(11), b""),
            Err(AttachError::Ahead { offset: 10 })
        );
        tap.close();
        assert_eq!(
            attach_started(&Outbox::new(), &tap, 1, Some(10), b""),
            Err(AttachError::Closed)
        );
    }

    fn cells(cols: u16, rows: u16) -> CellSize {
        CellSize { cols, rows }
    }

    fn resized(pane_n: u32, offset: u64, size: CellSize) -> Frame {
        Frame::Resized {
            pane: pane(pane_n),
            offset,
            size,
        }
    }

    #[test]
    fn a_resize_goes_between_the_output_before_and_after_it() {
        let tap = Tap::with_size(cells(80, 24));
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        tap.output(b"old".to_vec());
        tap.resized(3, cells(100, 30));
        tap.output(b"new".to_vec());
        // The same size again is no resize.
        tap.resized(6, cells(100, 30));
        assert_eq!(try_next(&outbox), Some(output(1, 0, b"old")));
        assert_eq!(try_next(&outbox), Some(resized(1, 3, cells(100, 30))));
        assert_eq!(try_next(&outbox), Some(output(1, 3, b"new")));
        assert_eq!(try_next(&outbox), None);
    }

    #[test]
    fn resizes_with_no_output_between_them_coalesce() {
        let tap = Tap::with_size(cells(80, 24));
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        tap.output(b"ab".to_vec());
        for n in 0..1000 {
            tap.resized(2, cells(81 + n % 7, 24));
        }
        tap.resized(2, cells(90, 30));
        // One resized frame, with the last size.
        assert_eq!(try_next(&outbox), Some(output(1, 0, b"ab")));
        assert_eq!(try_next(&outbox), Some(resized(1, 2, cells(90, 30))));
        assert_eq!(try_next(&outbox), None);
        // The tap remembers one resize there, from the first size.
        {
            let state = lock(&tap.state);
            assert_eq!(state.resizes.len(), 1);
            assert_eq!(state.size_at(1), Some(cells(80, 24)));
        }
        // Back to where it started: no resize left to replay.
        tap.resized(2, cells(80, 24));
        assert!(lock(&tap.state).resizes.is_empty());
    }

    #[test]
    fn a_resize_cuts_a_frame_and_doesnt_wait_for_the_window() {
        let tap = Tap::with_size(cells(80, 24));
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        tap.output(b"ab".to_vec());
        tap.resized(2, cells(40, 12));
        tap.output(b"cd".to_vec());
        tap.resized(4, cells(80, 24));
        // Queued before the writer looks: still two output frames, a
        // resized frame after each.
        assert_eq!(try_next(&outbox), Some(output(1, 0, b"ab")));
        assert_eq!(try_next(&outbox), Some(resized(1, 2, cells(40, 12))));
        assert_eq!(try_next(&outbox), Some(output(1, 2, b"cd")));
        // The window is full of unacked output now; the resize goes anyway.
        outbox.lock().panes.get_mut(&pane(1)).unwrap().flow.window = 0;
        assert_eq!(try_next(&outbox), Some(resized(1, 4, cells(80, 24))));
    }

    #[test]
    fn a_lagging_pane_gets_no_resize_its_snapshot_carries_the_size() {
        let tap = Tap::with_size(cells(80, 24));
        let outbox = Outbox::new();
        let asked = Asked::default();
        started_lagging(&outbox, &tap, 1, &asked);
        tap.resized(0, cells(100, 30));
        tap.output(vec![0; MIN_BACKLOG_LIMIT + 1]);
        tap.resized(MIN_BACKLOG_LIMIT as u64 + 1, cells(120, 40));
        assert_eq!(try_next(&outbox), None);
        let at = MIN_BACKLOG_LIMIT as u64 + 1;
        tap.lag_snapshot(asked.take().remove(0), at, || b"snap".to_vec());
        assert_eq!(try_next(&outbox), Some(snapshot_of(1, at, b"snap")));
        assert_eq!(try_next(&outbox), None);
    }

    #[test]
    fn a_resume_starts_with_the_size_at_its_offset_then_the_resizes_since() {
        let tap = Tap::with_size(cells(80, 24));
        tap.output(b"0123".to_vec());
        tap.resized(4, cells(100, 30));
        tap.output(b"4567".to_vec());
        tap.resized(8, cells(120, 40));
        tap.output(b"89".to_vec());
        let outbox = Outbox::new();
        attach_started(&outbox, &tap, 1, Some(2), b"unused").unwrap();
        assert_eq!(try_next(&outbox), Some(resized(1, 2, cells(80, 24))));
        assert_eq!(try_next(&outbox), Some(output(1, 2, b"23")));
        assert_eq!(try_next(&outbox), Some(resized(1, 4, cells(100, 30))));
        assert_eq!(try_next(&outbox), Some(output(1, 4, b"4567")));
        assert_eq!(try_next(&outbox), Some(resized(1, 8, cells(120, 40))));
        assert_eq!(try_next(&outbox), Some(output(1, 8, b"89")));
        assert_eq!(try_next(&outbox), None);

        // From a resize's own offset, the stream starts at the new size.
        let outbox = Outbox::new();
        attach_started(&outbox, &tap, 1, Some(8), b"unused").unwrap();
        assert_eq!(try_next(&outbox), Some(resized(1, 8, cells(120, 40))));
        assert_eq!(try_next(&outbox), Some(output(1, 8, b"89")));
        // And from the end, with nothing to replay, just the size.
        let outbox = Outbox::new();
        attach_started(&outbox, &tap, 1, Some(10), b"unused").unwrap();
        assert_eq!(try_next(&outbox), Some(resized(1, 10, cells(120, 40))));
        assert_eq!(try_next(&outbox), None);
    }

    #[test]
    fn resizes_older_than_the_retained_output_are_forgotten() {
        let tap = Tap::with_size(cells(80, 24));
        tap.resized(0, cells(100, 30));
        tap.output(vec![0; RETAINED_OUTPUT]);
        assert_eq!(lock(&tap.state).resizes.len(), 1);
        tap.output(vec![0; RETAINED_OUTPUT]);
        assert!(lock(&tap.state).resizes.is_empty());
        assert_eq!(lock(&tap.state).size, Some(cells(100, 30)));
    }

    #[test]
    fn a_resume_further_back_than_the_limit_gets_a_snapshot() {
        let tap = Tap::new();
        let chunk = RETAINED_OUTPUT * 3 / 4;
        for i in 0..3u8 {
            tap.output(vec![i; chunk]);
        }
        // Whole chunks are kept, so output from 1.5 limits back is still
        // there, but replaying it would go past a new subscription's
        // backlog cap.
        let oldest = chunk as u64;
        assert_eq!(lock(&tap.state).recent.front().unwrap().0, oldest);
        let a = attach_started(&Outbox::new(), &tap, 1, Some(oldest), b"snap").unwrap();
        assert!(a.snapshot);
        let from = 3 * chunk as u64 - RETAINED_OUTPUT as u64;
        let a = attach_started(&Outbox::new(), &tap, 1, Some(from), b"snap").unwrap();
        assert!(!a.snapshot);
    }

    #[test]
    fn output_is_retained_up_to_a_limit() {
        let tap = Tap::new();
        let chunk = RETAINED_OUTPUT / 4;
        for i in 0..8u8 {
            tap.output(vec![i; chunk]);
        }
        // Whole chunks go, oldest first, keeping at least the limit.
        let oldest = 4 * chunk as u64;
        let outbox = Outbox::new();
        let a = attach_started(&outbox, &tap, 1, Some(oldest - 1), b"snap").unwrap();
        assert_eq!(
            a,
            Attached {
                offset: 8 * chunk as u64,
                snapshot: true
            }
        );
        assert!(matches!(
            try_next(&outbox),
            Some(Frame::Snapshot { data, .. }) if data == b"snap"
        ));
        let outbox = Outbox::new();
        let a = attach_started(&outbox, &tap, 1, Some(oldest), b"snap").unwrap();
        assert!(!a.snapshot);
        assert!(matches!(
            try_next(&outbox),
            Some(Frame::Output { offset, data, .. }) if offset == oldest && data[0] == 4
        ));
    }

    // ---- The window ----

    const MS: Duration = Duration::from_millis(1);

    /// Sends `n` wire bytes as one output frame at `at`; returns its seq.
    fn send(flow: &mut Flow, n: u64, at: Instant) -> u64 {
        let seq = flow
            .in_flight
            .back()
            .map_or(0, |f| f.seq + f.wire_len as u64);
        flow.sent(FrameType::Output, seq, n as usize, at);
        seq
    }

    /// Fills `flow`'s window at `at` with output that wants more room, and
    /// acks it all at `at + rtt`.
    fn round(flow: &mut Flow, at: Instant, rtt: Duration) {
        flow.want(u64::MAX / 2);
        let room = flow.room(at);
        let seq = send(flow, room, at);
        assert!(flow.ack(FrameType::Output, seq, at + rtt).is_some());
    }

    #[test]
    fn the_window_doubles_per_rtt_while_it_is_the_limit() {
        let t = Instant::now();
        let mut flow = Flow::default();
        assert_eq!(flow.room(t), INITIAL_WINDOW);
        let mut windows = vec![];
        for i in 0..4 {
            round(&mut flow, t + i * 20 * MS, 20 * MS);
            windows.push(flow.window() / 1024);
        }
        assert_eq!(windows, [64, 128, 256, 512]);
        assert_eq!(flow.min_rtt(), Some(20 * MS));
    }

    #[test]
    fn the_window_grows_only_on_acks() {
        let t = Instant::now();
        let mut flow = Flow::default();
        round(&mut flow, t, MS);
        let window = flow.window();
        flow.want(u64::MAX / 2);
        let room = flow.room(t + 2 * MS);
        send(&mut flow, room, t + 2 * MS);
        // The pane is limited and the frame is out 30 ms, under the 50 ms a
        // queue may take, but without an ack the window stays.
        for ms in [20, 30] {
            flow.want(u64::MAX / 2);
            assert_eq!(flow.room(t + ms * MS), 0);
        }
        assert_eq!(flow.window(), window);
    }

    #[test]
    fn a_slow_ack_shrinks_the_window_once_not_again_without_new_evidence() {
        let t = Instant::now();
        let mut flow = Flow::default();
        round(&mut flow, t, 20 * MS);
        round(&mut flow, t + 20 * MS, 200 * MS);
        let window = flow.window();
        // Long after, with nothing in flight (an idle pane), and then with a
        // young frame out: the old 200 ms sample shrinks nothing more.
        assert!(flow.room(t + 2000 * MS) > 0);
        let seq = send(&mut flow, 100, t + 2000 * MS);
        assert!(flow.room(t + 2030 * MS) > 0);
        assert_eq!(flow.window(), window);
        flow.ack(FrameType::Output, seq, t + 2040 * MS);
        assert_eq!(flow.window(), window);
    }

    #[test]
    fn an_ack_that_changes_nothing_doesnt_hold_back_the_next() {
        let t = Instant::now();
        let mut flow = Flow::default();
        round(&mut flow, t, 20 * MS);
        let window = flow.window();
        // Two frames, the window not the limit; the first ack changes nothing.
        let first = send(&mut flow, 100, t + 100 * MS);
        let second = send(&mut flow, 100, t + 101 * MS);
        flow.ack(FrameType::Output, first, t + 120 * MS);
        assert_eq!(flow.window(), window);
        // The second's ack, within an RTT of the first, shows a queue: 79 ms,
        // over 50 ms above the 20 ms minimum.
        flow.ack(FrameType::Output, second, t + 180 * MS);
        assert_eq!(flow.window(), window * 3 / 4);
    }

    #[test]
    fn a_window_the_program_leaves_unused_stays() {
        let t = Instant::now();
        let mut flow = Flow::default();
        for i in 0..4 {
            let at = t + i * 20 * MS;
            // An echo: a few bytes, far under the window.
            flow.want(30);
            assert!(flow.room(at) > 30);
            let seq = send(&mut flow, 30, at);
            flow.ack(FrameType::Output, seq, at + 10 * MS);
        }
        assert_eq!(flow.window(), INITIAL_WINDOW);
    }

    #[test]
    fn a_queue_shrinks_the_window_then_it_grows_an_eighth_per_rtt() {
        let t = Instant::now();
        let mut flow = Flow::default();
        round(&mut flow, t, 20 * MS);
        round(&mut flow, t + 20 * MS, 20 * MS);
        assert_eq!(flow.window(), 4 * INITIAL_WINDOW);
        // 51 ms above the minimum: a quarter off, and slow start is over.
        round(&mut flow, t + 40 * MS, 71 * MS);
        assert_eq!(flow.window(), 3 * INITIAL_WINDOW);
        // Up to 50 ms above is near enough: it grows, by an eighth.
        flow.want(u64::MAX / 2);
        let room = flow.room(t + 120 * MS);
        let first = send(&mut flow, room / 2, t + 120 * MS);
        let second = send(&mut flow, room / 2, t + 130 * MS);
        assert!(flow.ack(FrameType::Output, first, t + 190 * MS).is_some());
        assert_eq!(flow.window(), 3 * INITIAL_WINDOW * 9 / 8);
        // Not more than once per RTT (70 ms now): another ack 10 ms on, with
        // the window still the limit, leaves it.
        flow.want(u64::MAX / 2);
        assert!(flow.ack(FrameType::Output, second, t + 200 * MS).is_some());
        assert_eq!(flow.window(), 3 * INITIAL_WINDOW * 9 / 8);
    }

    #[test]
    fn the_window_stays_between_its_bounds() {
        let t = Instant::now();
        let mut flow = Flow::default();
        round(&mut flow, t, 10 * MS);
        for i in 1..20 {
            round(&mut flow, t + i * 500 * MS, 200 * MS);
        }
        assert_eq!(flow.window(), MIN_WINDOW);

        let mut flow = Flow::default();
        for i in 0..20 {
            round(&mut flow, t + i * 20 * MS, 20 * MS);
        }
        assert_eq!(flow.window(), MAX_WINDOW);
    }

    #[test]
    fn a_frame_unacked_for_long_shrinks_the_window_before_its_ack() {
        let t = Instant::now();
        let mut flow = Flow::default();
        round(&mut flow, t, 20 * MS);
        flow.want(u64::MAX / 2);
        let room = flow.room(t + 40 * MS);
        let window = flow.window();
        send(&mut flow, room, t + 40 * MS);
        // No ack yet, but the frame has been out 80 ms: a queue.
        assert_eq!(flow.room(t + 120 * MS), 0);
        assert_eq!(flow.window(), window * 3 / 4);
    }

    #[test]
    fn the_minimum_rtt_follows_a_slower_path() {
        let t = Instant::now();
        let mut flow = Flow::default();
        round(&mut flow, t, 5 * MS);
        // The path got slower: 300 ms from now on.
        let mut at = t + 10 * MS;
        let mut periods = 0;
        while flow.min_rtt() == Some(5 * MS) {
            round(&mut flow, at, 300 * MS);
            at += 10 * MIN_RTT_PERIOD / 9;
            periods += 1;
        }
        assert_eq!(flow.min_rtt(), Some(300 * MS));
        assert!(periods <= 3, "{periods}");
        // The window grows again on the slower path.
        let window = flow.window();
        round(&mut flow, at, 300 * MS);
        assert!(flow.window() > window);
    }

    #[test]
    fn a_full_window_holds_a_pane_until_an_ack_and_others_go_on() {
        let tap1 = Tap::new();
        let tap2 = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap1, 1);
        started(&outbox, &tap2, 2);
        // As much as may be queued without lagging.
        tap1.output(vec![1; MIN_BACKLOG_LIMIT]);
        // The first frame is cut to the window.
        let Some(Frame::Output { offset, data, .. }) = try_next(&outbox) else {
            panic!()
        };
        assert_eq!(data.len() as u64, INITIAL_WINDOW - HEADER_LEN as u64);
        // Pane 1 waits; pane 2 doesn't.
        tap2.output(b"echo".to_vec());
        assert_eq!(try_next(&outbox), Some(output(2, 0, b"echo")));
        assert_eq!(try_next(&outbox), None);

        // An ack opens the window and wakes a writer waiting in next().
        let writer = {
            let outbox = Arc::clone(&outbox);
            std::thread::spawn(move || outbox.next())
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!writer.is_finished(), "the window is full");
        assert!(outbox.ack(pane(1), FrameType::Output, offset).is_ok());
        let next = writer.join().unwrap().unwrap();
        let (frame, _) = decode(&next).unwrap().unwrap();
        let Frame::Output {
            offset: at,
            data: more,
            ..
        } = frame
        else {
            panic!("{frame:?}")
        };
        assert_eq!(at, offset + data.len() as u64);
        // The window was the limit, so it grew.
        assert!(more.len() > data.len(), "{} bytes", more.len());
    }

    #[test]
    fn a_nearly_full_window_still_sends_a_useful_frame() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        let first = INITIAL_WINDOW as usize - HEADER_LEN - 100;
        tap.output(vec![0; first]);
        assert!(try_next(&outbox).is_some());
        // 100 bytes of room, but the frame carries MIN_FRAME.
        tap.output(vec![0; MAX_OUTPUT_FRAME]);
        let Some(Frame::Output { data, .. }) = try_next(&outbox) else {
            panic!()
        };
        assert_eq!(data.len(), MIN_FRAME);
        assert_eq!(try_next(&outbox), None);
    }
}
