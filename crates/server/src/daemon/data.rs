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
//!   first, then one frame per pane in turn (a snapshot is cut into frames
//!   of at most [`MAX_OUTPUT_FRAME`] bytes too), so a flooding pane doesn't
//!   starve the others.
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
//! The backlog cap ([`BACKLOG_LIMIT`]) is where snapshot-on-lag (#28) hooks
//! in; for now, past the cap the backlog is dropped and the client sees a
//! gap in the output offsets.
//!
//! Lock order: a tap's lock, then an outbox's. Nothing takes them the other
//! way round.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use baud_proto::frame::{Frame, FrameType, HEADER_LEN, Header, PaneHandle};

/// How much of a pane's latest output its tap keeps (at least; it drops
/// whole chunks), so a client that lost its connection can resume where its
/// terminal is instead of loading a snapshot.
pub(super) const RETAINED_OUTPUT: usize = 256 * 1024;

/// The most output one frame carries. Keeps a frame of one pane from holding
/// up another pane's for long on a single-stream transport.
pub(super) const MAX_OUTPUT_FRAME: usize = 64 * 1024;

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

/// The most output a connection queues for one pane before dropping it.
/// Snapshot-on-lag (#28) replaces this cap with about two windows.
pub(super) const BACKLOG_LIMIT: usize = 1 << 20;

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
    pub(super) fn new() -> Arc<Self> {
        Arc::default()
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
            Some(from) if from == offset || state.recent.front().is_some_and(|c| c.0 <= from) => {
                let retained = state
                    .recent
                    .iter()
                    .filter(|(at, data)| at + data.len() as u64 > from);
                for (at, data) in retained {
                    outbox.push_output_from(pane, *at, data, from);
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
    pub(super) fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        // Nothing resumes a closed tap.
        state.recent = VecDeque::new();
        state.recent_len = 0;
        let offset = state.offset;
        for (outbox, pane) in state.subscribers.drain(..) {
            if let Some(outbox) = outbox.upgrade() {
                outbox.close_pane(pane, offset);
            }
        }
    }
}

// ---- Outbox ----

/// What a connection has to send, and what it sent that isn't acked yet.
#[derive(Default)]
pub(super) struct Outbox {
    state: Mutex<OutState>,
    ready: Condvar,
}

#[derive(Default)]
struct OutState {
    /// Stop now; drop whatever is queued.
    closed: bool,
    /// Send the queued control frames, then stop.
    draining: bool,
    /// Encoded control frames, in order.
    control: VecDeque<Vec<u8>>,
    panes: BTreeMap<PaneHandle, PaneOut>,
    /// Where the turn-taking between panes continues: the first handle not
    /// below this one.
    turn: u32,
}

/// One pane's stream on one connection.
#[derive(Default)]
struct PaneOut {
    /// Output may be sent. False until the subscribe response is queued, so
    /// the client learns the handle before it sees a frame for it.
    started: bool,
    /// A snapshot to send before the output in `chunks`.
    snapshot: Option<SnapshotOut>,
    chunks: VecDeque<Chunk>,
    /// Bytes in `chunks` not yet sent.
    queued: usize,
    /// The block closed at this offset: send the rest, then a closed frame.
    closed_at: Option<u64>,
    /// Bytes dropped because the backlog went past [`BACKLOG_LIMIT`].
    dropped: u64,
    flow: Flow,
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
        if self.in_flight_bytes + wanted >= self.window {
            self.limited = true;
        }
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
    pub(super) fn new() -> Arc<Self> {
        Arc::default()
    }

    fn lock(&self) -> MutexGuard<'_, OutState> {
        lock(&self.state)
    }

    /// Queues an encoded control frame. Returns false, queueing nothing,
    /// once the outbox is closing.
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

    /// Makes room for `pane`'s output, held back until
    /// [`start_pane`](Self::start_pane).
    pub(super) fn add_pane(&self, pane: PaneHandle) {
        self.lock().panes.insert(pane, PaneOut::default());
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
        p.chunks.push_back(Chunk {
            offset,
            data: Arc::clone(data),
            sent,
        });
        p.queued += data.len() - sent;
        if p.queued > BACKLOG_LIMIT {
            // The client isn't keeping up. Snapshot-on-lag (#28) goes here:
            // mark the pane for a snapshot instead of leaving a gap.
            p.dropped += p.queued as u64;
            p.chunks.clear();
            p.queued = 0;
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
        if let Some(p) = self.lock().panes.get_mut(&pane) {
            p.snapshot = Some(SnapshotOut {
                offset,
                data,
                sent: 0,
                wire_len: 0,
            });
        }
    }

    fn close_pane(&self, pane: PaneHandle, offset: u64) {
        let mut state = self.lock();
        if let Some(p) = state.panes.get_mut(&pane) {
            p.closed_at = Some(offset);
        }
        drop(state);
        self.ready.notify_one();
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
            if let Some(frame) = state.next_pane_frame() {
                return Some(frame);
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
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

    /// Whether [`close`](Self::close) was called, or the writer stopped.
    pub(super) fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// Stops the writer at once, dropping what is queued.
    pub(super) fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_all();
    }

    /// Stops the writer once it has sent the queued control frames (an error
    /// response before the connection closes, say).
    pub(super) fn drain(&self) {
        self.lock().draining = true;
        self.ready.notify_all();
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
    /// those whose window is full.
    fn next_pane_frame(&mut self) -> Option<Vec<u8>> {
        let now = Instant::now();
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
            if let Some(snap) = &p.snapshot {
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
            if !p.chunks.is_empty() {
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

/// Takes the next frame of `p`'s snapshot, up to [`MAX_OUTPUT_FRAME`] bytes
/// of it. The snapshot is in flight (one entry, acked once) from its last
/// frame on.
fn snapshot_frame(pane: PaneHandle, p: &mut PaneOut, now: Instant) -> Vec<u8> {
    let snap = p.snapshot.as_mut().expect("has a snapshot");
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
        p.snapshot = None;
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
    let limit = fits.clamp(MIN_FRAME, MAX_OUTPUT_FRAME);
    let offset = p.chunks.front().expect("not empty").next_offset();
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
        outbox.add_pane(pane(n));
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
        let mut state = outbox.lock();
        let bytes = match state.control.pop_front() {
            Some(c) => c,
            None => state.next_pane_frame()?,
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
        outbox.add_pane(pane(1));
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
        other.add_pane(pane(1));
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

    #[test]
    fn a_backlog_past_the_cap_is_dropped_leaving_a_gap() {
        let tap = Tap::new();
        let outbox = Outbox::new();
        started(&outbox, &tap, 1);
        tap.output(vec![0; BACKLOG_LIMIT]);
        tap.output(vec![0; 1]);
        assert_eq!(
            outbox.with_pane(pane(1), |_, dropped| dropped),
            Some(BACKLOG_LIMIT as u64 + 1)
        );
        assert_eq!(try_next(&outbox), None);
        tap.output(b"z".to_vec());
        let at = BACKLOG_LIMIT as u64 + 1;
        assert_eq!(try_next(&outbox), Some(output(1, at, b"z")));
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
        outbox.add_pane(pane(n));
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
        tap1.output(vec![1; 3 * MAX_OUTPUT_FRAME]);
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
