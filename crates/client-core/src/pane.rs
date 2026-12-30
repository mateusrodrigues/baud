//! The client's end of one pane's stream (`spec/data-plane.md`).
//!
//! [`PaneStream`] takes the frames of a pane this connection subscribed to,
//! in order, and says what each does to the client's terminal for it and
//! which ack to send once that is done. It joins snapshots sent in parts,
//! keeps the output offset a client resumes from, and numbers the input
//! frames. It holds no terminal and does no I/O: the
//! [`Engine`](crate::engine::Engine) and `baud attach` both run on it.

use std::fmt;

use baud_proto::frame::{Frame, FrameType, PaneHandle, SnapshotHeader};
use baud_proto::methods::block::SubscribeResult;
use baud_proto::methods::session::CellSize;

/// The largest snapshot a client puts together. Ones with 10,000 lines of
/// scrollback run to a few MB; past this the server is broken, and joining
/// more would only eat memory.
pub const MAX_SNAPSHOT: usize = 64 << 20;

/// Whether to make a terminal for a pane of `size`: the server holds
/// windows to the limits, so a pane past them means a broken server.
fn size_ok(size: CellSize) -> bool {
    size.fits()
}

/// How much input goes in one frame. Small enough that a large paste
/// leaves room for a Ctrl-C typed after it, on a transport where frames
/// queue.
const INPUT_FRAME: usize = 16 * 1024;

/// The most input a stream keeps until the server acks it, to send again on
/// the next connection: as much as the server queues for a program.
pub const MAX_UNACKED: usize = 1 << 20;

/// Input sent on a subscription that the server hadn't acked when it
/// ended: what [`PaneStream::resend`] sends again on the next one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unacked {
    /// The input offset of `bytes[0]`.
    start: u64,
    bytes: Vec<u8>,
}

impl Unacked {
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// What a frame does to the client's terminal for the pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Update {
    /// Replace the terminal: feed `vt` to a new one of `size`.
    Snapshot {
        size: CellSize,
        /// Lines of scrollback `vt` rebuilds.
        lines: u32,
        /// Lines of scrollback the server held, those included.
        /// `block.scrollback` reads the others.
        scrollback: u32,
        vt: Vec<u8>,
    },
    /// Feed `data` to the terminal.
    Output {
        data: Vec<u8>,
        /// Bytes of output before `data` that never came: the server lost
        /// the pane's terminal and couldn't send a snapshot instead. The
        /// screen may be wrong from here on.
        missed: u64,
    },
    /// Resize the terminal.
    Resized(CellSize),
    /// The block closed. The stream is over, and its handle is retired.
    Closed,
}

/// What [`PaneStream::apply`] made of a frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    /// `None` for part of a snapshot whose rest is still to come.
    pub update: Option<Update>,
    /// Send this once the terminal has the update, and not before: acks are
    /// how the server knows how fast this client takes output.
    pub ack: Option<Frame>,
}

/// The server broke the data plane's rules: the connection can't go on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamError(String);

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StreamError {}

/// The largest input offset a subscription may start at: 2^63 bytes, more
/// than any stream reaches, so adding input to it never overflows.
const MAX_INPUT_OFFSET: u64 = 1 << 63;

/// One subscription to a pane.
#[derive(Debug)]
pub struct PaneStream {
    handle: PaneHandle,
    /// The output offset the terminal is at.
    offset: u64,
    /// The input offset of the next input frame.
    input: u64,
    /// The input sent and not acked yet, ending at `input`.
    unacked: Vec<u8>,
    /// A snapshot must come before any output.
    needs_snapshot: bool,
    /// The parts so far of a snapshot under way, and its offset.
    parts: Option<(u64, Vec<u8>)>,
}

impl PaneStream {
    /// The stream `block.subscribe` answered with.
    pub fn new(subscribed: &SubscribeResult) -> Result<Self, StreamError> {
        let handle = PaneHandle::new(subscribed.pane)
            .ok_or_else(|| StreamError("the server gave pane handle 0".into()))?;
        // No stream gets this far, and below it input offsets can't wrap.
        if subscribed.input_offset > MAX_INPUT_OFFSET {
            return Err(StreamError(format!(
                "the server put input at offset {}",
                subscribed.input_offset
            )));
        }
        Ok(Self {
            handle,
            offset: subscribed.offset,
            input: subscribed.input_offset,
            unacked: Vec::new(),
            needs_snapshot: subscribed.snapshot,
            parts: None,
        })
    }

    pub fn handle(&self) -> PaneHandle {
        self.handle
    }

    /// The output offset the terminal is at once it has every update so
    /// far: where a later connection resumes. While the first snapshot is
    /// still to come, it is where that will be.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Whether the terminal is out of date until a snapshot has come whole:
    /// the attach's, or one the server is sending in place of output this
    /// client was too slow for.
    pub fn catching_up(&self) -> bool {
        self.needs_snapshot || self.parts.is_some()
    }

    /// Takes the next frame of this pane.
    pub fn apply(&mut self, frame: Frame) -> Result<Applied, StreamError> {
        let handle = self.handle;
        let bad = |what: &str| Err(StreamError(format!("pane {handle}: {what}")));
        if frame.pane() != Some(handle) {
            return bad("got another pane's frame");
        }
        // Input acks come ahead of output, even in the middle of a snapshot.
        if let Frame::InputAck { offset, .. } = frame {
            self.input_acked(offset)?;
            return Ok(Applied {
                update: None,
                ack: None,
            });
        }
        if let Frame::Snapshot {
            offset, more, data, ..
        } = frame
        {
            return self.snapshot(offset, more, data);
        }
        if self.parts.is_some() {
            return bad("a frame came in the middle of a snapshot");
        }
        match frame {
            Frame::Output { offset, data, .. } => {
                if self.needs_snapshot {
                    return bad("output came before the snapshot");
                }
                let Some(missed) = offset.checked_sub(self.offset) else {
                    return bad("output went back to an earlier offset");
                };
                self.offset = offset.saturating_add(data.len() as u64);
                Ok(Applied {
                    update: Some(Update::Output { data, missed }),
                    ack: Some(self.ack(FrameType::Output, offset)),
                })
            }
            Frame::Resized { size, .. } => {
                if !size_ok(size) {
                    return bad("resized to no usable size");
                }
                Ok(Applied {
                    update: Some(Update::Resized(size)),
                    ack: None,
                })
            }
            Frame::Closed { .. } => Ok(Applied {
                update: Some(Update::Closed),
                ack: None,
            }),
            _ => bad("a frame only clients send"),
        }
    }

    fn snapshot(&mut self, at: u64, more: bool, data: Vec<u8>) -> Result<Applied, StreamError> {
        let bad = |what: &str| Err(StreamError(format!("pane {}: {what}", self.handle)));
        let joined = match self.parts.take() {
            None => data,
            Some((offset, _)) if offset != at => {
                return bad("a snapshot started in the middle of another");
            }
            Some((_, mut joined)) => {
                joined.extend_from_slice(&data);
                joined
            }
        };
        if joined.len() > MAX_SNAPSHOT {
            return bad("a snapshot is too large");
        }
        if more {
            self.parts = Some((at, joined));
            return Ok(Applied {
                update: None,
                ack: None,
            });
        }
        let Ok((header, vt)) = SnapshotHeader::parse(&joined) else {
            return bad("a snapshot has a bad header");
        };
        let size = CellSize {
            cols: header.cols,
            rows: header.rows,
        };
        if !size_ok(size) {
            return bad("a snapshot of no usable size");
        }
        self.offset = at;
        self.needs_snapshot = false;
        Ok(Applied {
            update: Some(Update::Snapshot {
                size,
                lines: header.lines,
                scrollback: header.scrollback,
                vt: vt.to_vec(),
            }),
            ack: Some(self.ack(FrameType::Snapshot, at)),
        })
    }

    fn ack(&self, acked: FrameType, seq: u64) -> Frame {
        Frame::Ack {
            pane: self.handle,
            acked,
            seq,
        }
    }

    /// The server dealt with this pane's input up to `offset` (an
    /// `input_ack`): it needn't be sent again.
    pub fn input_acked(&mut self, offset: u64) -> Result<(), StreamError> {
        let start = self.input - self.unacked.len() as u64;
        if offset > self.input {
            return Err(StreamError(format!(
                "pane {}: input acked to {offset}, past the {} sent",
                self.handle, self.input
            )));
        }
        // An older ack, or for input dropped from `unacked` already.
        if offset > start {
            self.unacked.drain(..(offset - start) as usize);
        }
        Ok(())
    }

    /// Whether the server hasn't acked all the input sent.
    pub fn has_unacked(&self) -> bool {
        !self.unacked.is_empty()
    }

    /// The input sent and not acked yet, for [`resend`](Self::resend) on
    /// the next subscription to the pane.
    pub fn take_unacked(&mut self) -> Unacked {
        Unacked {
            start: self.input - self.unacked.len() as u64,
            bytes: std::mem::take(&mut self.unacked),
        }
    }

    /// Input frames for what `unacked` (from an earlier subscription to the
    /// pane, in the same input stream) has that the server hasn't dealt
    /// with: it starts this subscription where the server stands. Returns
    /// whether any of it was lost instead: the server forgot the stream,
    /// so input that may have reached the program isn't sent twice.
    pub fn resend(&mut self, unacked: Unacked) -> (Vec<Frame>, bool) {
        let end = unacked.start + unacked.bytes.len() as u64;
        if unacked.is_empty() || self.input >= end {
            return (Vec::new(), false);
        }
        if self.input < unacked.start {
            return (Vec::new(), true);
        }
        let from = (self.input - unacked.start) as usize;
        (self.input(&unacked.bytes[from..]), false)
    }

    /// `data` as input frames, numbered after what was sent before. Every
    /// one of them must be sent, in order. Kept until the server acks it.
    pub fn input(&mut self, data: &[u8]) -> Vec<Frame> {
        self.unacked.extend_from_slice(data);
        if self.unacked.len() > MAX_UNACKED {
            let over = self.unacked.len() - MAX_UNACKED;
            self.unacked.drain(..over);
        }
        data.chunks(INPUT_FRAME)
            .map(|chunk| {
                let offset = self.input;
                self.input += chunk.len() as u64;
                Frame::Input {
                    pane: self.handle,
                    offset,
                    data: chunk.to_vec(),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(offset: u64, snapshot: bool) -> PaneStream {
        PaneStream::new(&SubscribeResult {
            block: "block:1".into(),
            pane: 7,
            offset,
            snapshot,
            input_offset: 0,
        })
        .unwrap()
    }

    fn pane() -> PaneHandle {
        PaneHandle::new(7).unwrap()
    }

    fn output(offset: u64, data: &str) -> Frame {
        Frame::Output {
            pane: pane(),
            offset,
            data: data.into(),
        }
    }

    fn part(offset: u64, more: bool, data: &[u8]) -> Frame {
        Frame::Snapshot {
            pane: pane(),
            offset,
            more,
            data: data.into(),
        }
    }

    fn snapshot_bytes(vt: &str) -> Vec<u8> {
        let mut b = SnapshotHeader {
            cols: 80,
            rows: 24,
            lines: 1,
            scrollback: 5,
        }
        .to_bytes()
        .to_vec();
        b.extend_from_slice(vt.as_bytes());
        b
    }

    fn ack(acked: FrameType, seq: u64) -> Option<Frame> {
        Some(Frame::Ack {
            pane: pane(),
            acked,
            seq,
        })
    }

    #[test]
    fn a_snapshot_in_parts_is_joined_and_acked_once() {
        let mut s = stream(100, true);
        assert!(s.catching_up());
        let bytes = snapshot_bytes("hello");
        // Even its header may be cut.
        for (i, chunk) in [&bytes[..5], &bytes[5..14]].iter().enumerate() {
            let a = s.apply(part(100, true, chunk)).unwrap();
            assert_eq!((a.update, a.ack), (None, None), "part {i}");
            assert!(s.catching_up());
        }
        let a = s.apply(part(100, false, &bytes[14..])).unwrap();
        assert_eq!(
            a.update,
            Some(Update::Snapshot {
                size: CellSize { cols: 80, rows: 24 },
                lines: 1,
                scrollback: 5,
                vt: b"hello".to_vec(),
            })
        );
        assert_eq!(a.ack, ack(FrameType::Snapshot, 100));
        assert!(!s.catching_up());
        let a = s.apply(output(100, "abc")).unwrap();
        assert_eq!(a.ack, ack(FrameType::Output, 100));
        assert_eq!(s.offset(), 103);
    }

    #[test]
    fn a_snapshot_can_replace_skipped_output() {
        let mut s = stream(0, false);
        s.apply(output(0, "abc")).unwrap();
        s.apply(part(50_000, false, &snapshot_bytes(""))).unwrap();
        assert_eq!(s.offset(), 50_000);
        let a = s.apply(output(50_000, "x")).unwrap();
        assert!(matches!(a.update, Some(Update::Output { missed: 0, .. })));
    }

    #[test]
    fn missing_output_is_reported_and_going_back_is_an_error() {
        let mut s = stream(10, false);
        let a = s.apply(output(15, "abc")).unwrap();
        assert!(matches!(a.update, Some(Update::Output { missed: 5, .. })));
        assert_eq!(s.offset(), 18);
        assert!(s.apply(output(17, "x")).is_err());
    }

    #[test]
    fn broken_rules_are_errors() {
        let other = Frame::Closed {
            pane: PaneHandle::new(8).unwrap(),
            offset: 0,
        };
        assert!(stream(0, false).apply(other).is_err());
        assert!(stream(0, true).apply(output(0, "x")).is_err());
        assert!(stream(0, true).apply(part(0, false, b"short")).is_err());
        let ours = Frame::Input {
            pane: pane(),
            offset: 0,
            data: b"x".to_vec(),
        };
        assert!(stream(0, false).apply(ours).is_err());

        let mut s = stream(0, true);
        s.apply(part(0, true, b"abc")).unwrap();
        assert!(s.apply(output(0, "x")).is_err());
        let mut s = stream(0, true);
        s.apply(part(0, true, b"abc")).unwrap();
        assert!(s.apply(part(1, false, b"abc")).is_err());

        let zero = SubscribeResult {
            block: "block:1".into(),
            pane: 0,
            offset: 0,
            snapshot: true,
            input_offset: 0,
        };
        assert!(PaneStream::new(&zero).is_err());
    }

    #[test]
    fn sizes_that_would_take_all_the_memory_are_refused() {
        for (cols, rows, ok) in [
            (1, 1, true),
            (4096, 1024, true),
            (4096, 1025, false),
            (4097, 1, false),
            (1, 4097, false),
            (0, 5, false),
            (u16::MAX, u16::MAX, false),
        ] {
            let size = CellSize { cols, rows };
            let resized = Frame::Resized {
                pane: pane(),
                offset: 0,
                size,
            };
            assert_eq!(stream(0, false).apply(resized).is_ok(), ok, "{size:?}");
            let mut bytes = snapshot_bytes("");
            bytes[0..2].copy_from_slice(&cols.to_le_bytes());
            bytes[2..4].copy_from_slice(&rows.to_le_bytes());
            let snapshot = stream(0, true).apply(part(0, false, &bytes));
            assert_eq!(snapshot.is_ok(), ok, "{size:?}");
        }
    }

    fn input_ack(offset: u64) -> Frame {
        Frame::InputAck {
            pane: pane(),
            offset,
            outcome: baud_proto::frame::InputOutcome::Taken,
        }
    }

    fn data(frames: &[Frame]) -> Vec<(u64, Vec<u8>)> {
        frames
            .iter()
            .map(|f| match f {
                Frame::Input { offset, data, .. } => (*offset, data.clone()),
                f => panic!("not input: {f:?}"),
            })
            .collect()
    }

    #[test]
    fn input_offsets_that_could_wrap_are_refused() {
        let at = |input_offset| {
            PaneStream::new(&SubscribeResult {
                block: "block:1".into(),
                pane: 7,
                offset: 0,
                snapshot: true,
                input_offset,
            })
        };
        assert!(at(MAX_INPUT_OFFSET).is_ok());
        assert!(at(MAX_INPUT_OFFSET + 1).is_err());
        assert!(at(u64::MAX).is_err());
    }

    #[test]
    fn unacked_input_is_sent_again_from_where_the_server_stands() {
        let mut s = stream(0, true);
        s.input(b"abc");
        s.input(b"def");
        // Acks come even in the middle of a snapshot, and change nothing
        // on screen.
        s.apply(part(0, true, &snapshot_bytes(""))).unwrap();
        let a = s.apply(input_ack(2)).unwrap();
        assert_eq!(
            a,
            Applied {
                update: None,
                ack: None
            }
        );
        assert!(s.apply(input_ack(7)).is_err());
        let unacked = s.take_unacked();

        // The server had dealt with 4 bytes when the next subscription
        // started: the rest goes again, numbered from there.
        let mut next = PaneStream::new(&SubscribeResult {
            block: "block:1".into(),
            pane: 8,
            offset: 0,
            snapshot: true,
            input_offset: 4,
        })
        .unwrap();
        let (frames, lost) = next.resend(unacked.clone());
        assert!(!lost);
        assert_eq!(data(&frames), [(4, b"ef".to_vec())]);
        assert_eq!(data(&next.input(b"g")), [(6, b"g".to_vec())]);

        // It had all of it: nothing to send.
        let mut all = stream(0, true);
        all.input = 6;
        assert_eq!(all.resend(unacked.clone()), (Vec::new(), false));
        // It forgot the stream: nothing goes twice, and the loss is told.
        let mut forgot = stream(0, true);
        assert_eq!(forgot.resend(unacked), (Vec::new(), true));
    }

    #[test]
    fn input_is_cut_and_numbered() {
        let mut s = stream(0, false);
        assert_eq!(s.input(b""), []);
        let paste = vec![b'x'; INPUT_FRAME + 5];
        let frames = s.input(&paste);
        let offsets: Vec<(u64, usize)> = frames
            .iter()
            .chain(&s.input(b"ab"))
            .map(|f| match f {
                Frame::Input { offset, data, .. } => (*offset, data.len()),
                f => panic!("{f:?}"),
            })
            .collect();
        let cut = INPUT_FRAME as u64;
        assert_eq!(offsets, [(0, INPUT_FRAME), (cut, 5), (cut + 5, 2)]);
    }

    #[test]
    fn resizes_and_the_end_are_not_acked() {
        let mut s = stream(0, false);
        let size = CellSize { cols: 10, rows: 5 };
        let a = s
            .apply(Frame::Resized {
                pane: pane(),
                offset: 0,
                size,
            })
            .unwrap();
        assert_eq!((a.update, a.ack), (Some(Update::Resized(size)), None));
        let a = s
            .apply(Frame::Closed {
                pane: pane(),
                offset: 0,
            })
            .unwrap();
        assert_eq!((a.update, a.ack), (Some(Update::Closed), None));
    }
}
