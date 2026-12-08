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
//!   output offset and hands the chunk to every subscribed [`Outbox`].
//!   Handing over only takes two short locks, so the pane thread never waits
//!   for a client.
//! - An [`Outbox`] belongs to a connection that switched to frames. It holds
//!   control frames to send, and per pane handle the output still to send and
//!   the frames sent but not yet acked. The connection's writer thread takes
//!   frames from it ([`Outbox::next`]): control frames first, then one output
//!   frame per pane in turn, so a flooding pane doesn't starve the others.
//! - Acks come back through the connection thread ([`Outbox::ack`]), which
//!   times them against when each frame was taken for writing.
//!
//! What flow control needs later: [`Flow`] tracks, per connection and pane,
//! the frames and bytes in flight and the ack RTTs; the ack-driven window
//! (#27) decides from it whether [`Outbox::next`] may send a pane's next
//! frame. The backlog cap ([`BACKLOG_LIMIT`]) is where snapshot-on-lag (#28)
//! hooks in; for now, past the cap the backlog is dropped and the client sees
//! a gap in the output offsets.
//!
//! Lock order: a tap's lock, then an outbox's. Nothing takes them the other
//! way round.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use baud_proto::frame::{Frame, FrameType, HEADER_LEN, Header, PaneHandle};

/// The most output one frame carries. Keeps a frame of one pane from holding
/// up another pane's for long on a single-stream transport.
pub(super) const MAX_OUTPUT_FRAME: usize = 64 * 1024;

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
        if state.subscribers.is_empty() {
            return;
        }
        let data: Arc<[u8]> = bytes.into();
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

    /// Forwards output from now on to `outbox` as `pane`, and returns the
    /// offset it starts at. `None` once the pane's block has closed.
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
    chunks: VecDeque<Chunk>,
    /// Bytes in `chunks` not yet sent.
    queued: usize,
    /// The block closed at this offset: send the rest, then a closed frame.
    closed_at: Option<u64>,
    /// Bytes dropped because the backlog went past [`BACKLOG_LIMIT`].
    dropped: u64,
    flow: Flow,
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

/// Frames sent on one pane's stream and not acked yet, and what the acks
/// said. The ack-driven window (#27) is built on this.
#[derive(Debug, Default)]
pub(super) struct Flow {
    in_flight: VecDeque<InFlight>,
    in_flight_bytes: u64,
    rtt: Option<Duration>,
    min_rtt: Option<Duration>,
}

#[derive(Debug)]
struct InFlight {
    ty: FrameType,
    seq: u64,
    wire_len: usize,
    sent_at: Instant,
}

impl Flow {
    fn sent(&mut self, ty: FrameType, seq: u64, wire_len: usize) {
        self.in_flight.push_back(InFlight {
            ty,
            seq,
            wire_len,
            sent_at: Instant::now(),
        });
        self.in_flight_bytes += wire_len as u64;
    }

    /// An ack for the oldest unacked frame of type `ty` with `seq`, which
    /// also acks every frame before it. Returns that frame's write-to-ack
    /// time, or `None` if no unacked frame matches.
    fn ack(&mut self, ty: FrameType, seq: u64) -> Option<Duration> {
        let at = self
            .in_flight
            .iter()
            .position(|f| f.ty == ty && f.seq == seq)?;
        let mut acked = None;
        for f in self.in_flight.drain(..=at) {
            self.in_flight_bytes -= f.wire_len as u64;
            acked = Some(f.sent_at);
        }
        let rtt = acked.expect("drained at least one").elapsed();
        self.rtt = Some(rtt);
        self.min_rtt = Some(self.min_rtt.map_or(rtt, |m| m.min(rtt)));
        Some(rtt)
    }
}

/// What the ack-driven window (#27) reads; only tests do so far.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the ack-driven window (#27) will read these")
)]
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

    /// The smallest write-to-ack time so far.
    pub(super) fn min_rtt(&self) -> Option<Duration> {
        self.min_rtt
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
        p.chunks.push_back(Chunk {
            offset,
            data: Arc::clone(data),
            sent: 0,
        });
        p.queued += data.len();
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

    /// Checks an ack from the client. An ack for a handle this outbox no
    /// longer has (unsubscribed, or its stream closed) is ignored: it was
    /// in flight. Returns the acked frame's write-to-ack time, if any.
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
        p.flow.ack(ty, seq).map(Some).ok_or(UnexpectedAck)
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
    /// The next pane frame to send, taking turns between panes.
    fn next_pane_frame(&mut self) -> Option<Vec<u8>> {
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
            if !p.chunks.is_empty() {
                // The ack-driven window (#27) decides here whether the pane
                // may send now, from p.flow.
                self.turn = pane.get().wrapping_add(1);
                return Some(output_frame(pane, p));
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

/// Takes up to [`MAX_OUTPUT_FRAME`] bytes of contiguous output from the front
/// of `p` and encodes them as one output frame, recording it as in flight.
fn output_frame(pane: PaneHandle, p: &mut PaneOut) -> Vec<u8> {
    let offset = p.chunks.front().expect("not empty").next_offset();
    let mut payload = Vec::new();
    while let Some(chunk) = p.chunks.front_mut() {
        // Output after a dropped backlog starts a new frame.
        if chunk.next_offset() != offset + payload.len() as u64 {
            break;
        }
        let room = MAX_OUTPUT_FRAME - payload.len();
        let take = chunk.rest().len().min(room);
        payload.extend_from_slice(&chunk.rest()[..take]);
        chunk.sent += take;
        if chunk.rest().is_empty() {
            p.chunks.pop_front();
        }
        if payload.len() == MAX_OUTPUT_FRAME {
            break;
        }
    }
    p.queued -= payload.len();
    let header = Header {
        ty: FrameType::Output,
        pane: Some(pane),
        seq: offset,
        len: u32::try_from(payload.len()).expect("at most MAX_OUTPUT_FRAME"),
    };
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.extend_from_slice(&header.to_bytes());
    frame.extend_from_slice(&payload);
    p.flow.sent(FrameType::Output, offset, frame.len());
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
}
