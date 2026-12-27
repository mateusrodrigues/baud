//! Data plane frames: the binary messages that carry terminal output, input
//! and acks, and on single-stream transports the control plane too.
//!
//! `spec/data-plane.md` is the specification; this module implements it.
//! Every frame is an 18-byte header followed by a payload:
//!
//! ```text
//!  0      1      2             6                     14            18
//!  ┌──────┬──────┬─────────────┬─────────────────────┬─────────────┬─────────┐
//!  │ type │flags │ pane (u32)  │ seq (u64)           │ len (u32)   │ payload │
//!  └──────┴──────┴─────────────┴─────────────────────┴─────────────┴─────────┘
//! ```
//!
//! Integers are little-endian. `flags` is 0, except for [`FLAG_MORE`] on a
//! snapshot frame. `pane` is a per-connection
//! [`PaneHandle`], or 0 for frames that aren't about a pane. What `seq`
//! means depends on the type (see [`Frame`]). `len` is the payload's length,
//! at most [`MAX_PAYLOAD`].
//!
//! Decoding is strict: [`decode`] and [`Header::parse`] reject anything the
//! spec doesn't allow (unknown or reserved types, stray flags, a pane where none
//! belongs or none where one does, a `seq` that must be 0, payloads of the
//! wrong size, control text that isn't UTF-8), so every frame that decodes
//! encodes back to the same bytes. Both are plain functions over byte
//! slices that never panic, for fuzzing.

use std::borrow::Cow;
use std::fmt;
use std::io::{self, Read};
use std::num::NonZeroU32;

use crate::methods::session::CellSize;

/// The header's length in bytes.
pub const HEADER_LEN: usize = 18;

/// The longest payload a frame may carry, in bytes. The same as the longest
/// control plane line, so any control message fits in one frame.
pub const MAX_PAYLOAD: usize = 1 << 20;

/// The one flag so far, only on snapshot frames: more snapshot frames follow
/// for the same snapshot. A snapshot's last frame doesn't have it.
pub const FLAG_MORE: u8 = 0x01;

/// Type codes. Any other code is rejected.
pub mod code {
    /// Both directions: one JSON-RPC message.
    pub const CONTROL: u8 = 0x01;
    /// Server to client: pane output.
    pub const OUTPUT: u8 = 0x10;
    /// Server to client: a pane snapshot, or part of one.
    pub const SNAPSHOT: u8 = 0x11;
    /// Server to client: the pane's stream ended.
    pub const CLOSED: u8 = 0x12;
    /// Server to client: the pane's size changed.
    pub const RESIZED: u8 = 0x13;
    /// Server to client: input up to an offset was taken (or not).
    pub const INPUT_ACK: u8 = 0x14;
    /// Client to server: keystrokes or pasted text.
    pub const INPUT: u8 = 0x20;
    /// Client to server: the client's viewport size.
    pub const VIEWPORT: u8 = 0x21;
    /// Client to server: an output frame arrived.
    pub const ACK: u8 = 0x22;
}

/// A pane's number on one connection, given by the server when the client
/// subscribes to it. Never 0: a header's `pane` field is 0 for frames that
/// aren't about a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PaneHandle(NonZeroU32);

impl PaneHandle {
    /// The handle numbered `n`, if `n` isn't 0.
    pub const fn new(n: u32) -> Option<Self> {
        match NonZeroU32::new(n) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }

    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl fmt::Display for PaneHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Which side may send a frame type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sender {
    Server,
    Client,
    Both,
}

/// The frame types this version knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameType {
    Control,
    Output,
    Snapshot,
    Closed,
    Resized,
    InputAck,
    Input,
    Viewport,
    Ack,
}

impl FrameType {
    pub const ALL: [FrameType; 9] = [
        FrameType::Control,
        FrameType::Output,
        FrameType::Snapshot,
        FrameType::Closed,
        FrameType::Resized,
        FrameType::InputAck,
        FrameType::Input,
        FrameType::Viewport,
        FrameType::Ack,
    ];

    pub const fn code(self) -> u8 {
        match self {
            FrameType::Control => code::CONTROL,
            FrameType::Output => code::OUTPUT,
            FrameType::Snapshot => code::SNAPSHOT,
            FrameType::Closed => code::CLOSED,
            FrameType::Resized => code::RESIZED,
            FrameType::InputAck => code::INPUT_ACK,
            FrameType::Input => code::INPUT,
            FrameType::Viewport => code::VIEWPORT,
            FrameType::Ack => code::ACK,
        }
    }

    /// The type with this code, or the reason there is none.
    pub const fn from_code(code: u8) -> Result<Self, FrameError> {
        Ok(match code {
            code::CONTROL => FrameType::Control,
            code::OUTPUT => FrameType::Output,
            code::SNAPSHOT => FrameType::Snapshot,
            code::CLOSED => FrameType::Closed,
            code::RESIZED => FrameType::Resized,
            code::INPUT_ACK => FrameType::InputAck,
            code::INPUT => FrameType::Input,
            code::VIEWPORT => FrameType::Viewport,
            code::ACK => FrameType::Ack,
            _ => return Err(FrameError::UnknownType(code)),
        })
    }

    /// Who may send it. A receiver treats a frame from the wrong side as a
    /// protocol error.
    pub const fn sender(self) -> Sender {
        match self {
            FrameType::Control => Sender::Both,
            FrameType::Output
            | FrameType::Snapshot
            | FrameType::Closed
            | FrameType::Resized
            | FrameType::InputAck => Sender::Server,
            FrameType::Input | FrameType::Viewport | FrameType::Ack => Sender::Client,
        }
    }

    /// Whether a client acks frames of this type: output frames, and
    /// snapshots (once, for the last frame of each).
    pub const fn is_acked(self) -> bool {
        matches!(self, FrameType::Output | FrameType::Snapshot)
    }

    /// The flag bits this type may carry.
    const fn flags(self) -> u8 {
        match self {
            FrameType::Snapshot => FLAG_MORE,
            _ => 0,
        }
    }

    /// Whether the header names a pane.
    const fn has_pane(self) -> bool {
        !matches!(self, FrameType::Control | FrameType::Viewport)
    }

    /// Whether `seq` means something; if not, it must be 0.
    const fn has_seq(self) -> bool {
        !matches!(self, FrameType::Control | FrameType::Viewport)
    }

    /// The payload lengths this type allows.
    const fn payload_len(self) -> (usize, usize) {
        match self {
            FrameType::Control | FrameType::Output | FrameType::Snapshot | FrameType::Input => {
                (1, MAX_PAYLOAD)
            }
            FrameType::Closed => (0, 0),
            FrameType::Resized => (RESIZED_LEN, RESIZED_LEN),
            FrameType::Viewport => (VIEWPORT_LEN, VIEWPORT_LEN),
            FrameType::Ack | FrameType::InputAck => (1, 1),
        }
    }
}

impl fmt::Display for FrameType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FrameType::Control => "control",
            FrameType::Output => "output",
            FrameType::Snapshot => "snapshot",
            FrameType::Closed => "closed",
            FrameType::Resized => "resized",
            FrameType::InputAck => "input_ack",
            FrameType::Input => "input",
            FrameType::Viewport => "viewport",
            FrameType::Ack => "ack",
        })
    }
}

/// One frame, decoded and checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    /// One JSON-RPC message, as compact JSON text (no trailing newline). No
    /// pane; `seq` is 0. Not empty.
    Control(String),
    /// Server to client: the pane's output from byte `offset` on, in its
    /// output offset space (bytes of PTY output since the program started).
    /// Not empty. The client acks it.
    Output {
        pane: PaneHandle,
        offset: u64,
        data: Vec<u8>,
    },
    /// Server to client: part of a snapshot of the pane taken at output
    /// offset `offset` (see [`SnapshotHeader`]). A snapshot is one or more
    /// of these in a row, all with the same offset; every one but the last
    /// has `more` set. The first starts with the header; the client joins
    /// the parts' data and acks the snapshot once it has the last part. The
    /// pane's output frames that follow start at `offset`. Not empty.
    Snapshot {
        pane: PaneHandle,
        offset: u64,
        more: bool,
        data: Vec<u8>,
    },
    /// Server to client: the pane's stream on this connection ended (its
    /// block closed) at output offset `offset`; the handle is retired. No
    /// payload.
    Closed { pane: PaneHandle, offset: u64 },
    /// Server to client: the pane's size changed to `size` at output offset
    /// `offset`: output from there on is for the new size, so the client
    /// resizes its terminal for the pane between the output before
    /// `offset` and the output from it. Not acked. A stream that resumes
    /// (`block.subscribe` with `resume`, answered without a snapshot)
    /// starts with one, giving the pane's size at the resume offset.
    Resized {
        pane: PaneHandle,
        offset: u64,
        size: CellSize,
    },
    /// Server to client: the server has dealt with the pane's input up to
    /// input offset `offset` (the end of an input frame), and what became of
    /// it. Not acked; never waits for the pane's send window.
    InputAck {
        pane: PaneHandle,
        offset: u64,
        outcome: InputOutcome,
    },
    /// Client to server: input for the pane. `offset` is the frame's input
    /// offset: the input bytes sent to this pane before it, on this
    /// connection, or in its input stream if `block.subscribe` named one.
    /// Each input frame starts where the previous one ended. Not empty.
    Input {
        pane: PaneHandle,
        offset: u64,
        data: Vec<u8>,
    },
    /// Client to server: the frame of type `acked` with sequence number
    /// `seq` (an output frame's or a snapshot's `offset`) arrived, and so
    /// did every earlier frame of the pane. The payload is the acked type's
    /// code.
    Ack {
        pane: PaneHandle,
        acked: FrameType,
        seq: u64,
    },
    /// Client to server: the client's viewport, the space it has to show a
    /// window, in cells; `None` while it shows none (minimized, or in the
    /// background). `user` says whether the person caused the change (by
    /// dragging a desktop window, say) rather than the system (rotation, an
    /// on-screen keyboard, a window getting focus): only a change the user
    /// made counts as activity for the size policy. No pane; `seq` is 0.
    Viewport { size: Option<CellSize>, user: bool },
}

/// What became of the input an [`Frame::InputAck`] acks: the one byte of its
/// payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputOutcome {
    /// Queued for the program: it reaches it unless the program exits
    /// first. Also input of a stream the server had taken before.
    Taken = 0,
    /// Dropped: the program isn't reading its input and its queue is full,
    /// or its block is closing.
    Dropped = 1,
    /// Refused: the connection's scope doesn't let it type into the pane.
    Refused = 2,
}

impl InputOutcome {
    fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            0 => InputOutcome::Taken,
            1 => InputOutcome::Dropped,
            2 => InputOutcome::Refused,
            _ => return None,
        })
    }
}

/// A [`Frame::Resized`] payload's length: `cols` and `rows`, u16 each.
pub const RESIZED_LEN: usize = 4;

/// A [`Frame::Viewport`] payload's length: `cols` and `rows`, u16 each
/// (both 0 for no viewport), then the cause, 1 if the user caused the
/// change and 0 if not.
pub const VIEWPORT_LEN: usize = 5;

impl Frame {
    pub fn frame_type(&self) -> FrameType {
        match self {
            Frame::Control(_) => FrameType::Control,
            Frame::Output { .. } => FrameType::Output,
            Frame::Snapshot { .. } => FrameType::Snapshot,
            Frame::Closed { .. } => FrameType::Closed,
            Frame::Resized { .. } => FrameType::Resized,
            Frame::InputAck { .. } => FrameType::InputAck,
            Frame::Input { .. } => FrameType::Input,
            Frame::Viewport { .. } => FrameType::Viewport,
            Frame::Ack { .. } => FrameType::Ack,
        }
    }

    /// The pane it is about, if any.
    pub fn pane(&self) -> Option<PaneHandle> {
        match self {
            Frame::Control(_) | Frame::Viewport { .. } => None,
            Frame::Output { pane, .. }
            | Frame::Snapshot { pane, .. }
            | Frame::Closed { pane, .. }
            | Frame::Resized { pane, .. }
            | Frame::InputAck { pane, .. }
            | Frame::Input { pane, .. }
            | Frame::Ack { pane, .. } => Some(*pane),
        }
    }

    fn seq(&self) -> u64 {
        match self {
            Frame::Control(_) | Frame::Viewport { .. } => 0,
            Frame::Output { offset, .. }
            | Frame::Snapshot { offset, .. }
            | Frame::Closed { offset, .. }
            | Frame::Resized { offset, .. }
            | Frame::InputAck { offset, .. }
            | Frame::Input { offset, .. } => *offset,
            Frame::Ack { seq, .. } => *seq,
        }
    }

    fn payload(&self) -> Cow<'_, [u8]> {
        match self {
            Frame::Control(text) => Cow::Borrowed(text.as_bytes()),
            Frame::Output { data, .. }
            | Frame::Snapshot { data, .. }
            | Frame::Input { data, .. } => Cow::Borrowed(data),
            Frame::Closed { .. } => Cow::Borrowed(&[]),
            Frame::Resized { size, .. } => {
                let mut b = Vec::with_capacity(RESIZED_LEN);
                b.extend_from_slice(&size.cols.to_le_bytes());
                b.extend_from_slice(&size.rows.to_le_bytes());
                Cow::Owned(b)
            }
            Frame::Viewport { size, user } => {
                let size = size.unwrap_or(CellSize { cols: 0, rows: 0 });
                let mut b = Vec::with_capacity(VIEWPORT_LEN);
                b.extend_from_slice(&size.cols.to_le_bytes());
                b.extend_from_slice(&size.rows.to_le_bytes());
                b.push(u8::from(*user));
                Cow::Owned(b)
            }
            Frame::Ack { acked, .. } => Cow::Owned(vec![acked.code()]),
            Frame::InputAck { outcome, .. } => Cow::Owned(vec![*outcome as u8]),
        }
    }

    /// The bytes it takes on the wire, header included.
    pub fn wire_len(&self) -> usize {
        HEADER_LEN + self.payload().len()
    }

    /// Appends the encoded frame to `out`. Fails, appending nothing, if the
    /// frame breaks a rule a decoder would reject it for (an empty or
    /// oversized payload, an ack of a type that isn't acked, a control
    /// message with a newline in it).
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), FrameError> {
        let ty = self.frame_type();
        let payload = self.payload();
        let header = Header {
            ty,
            more: matches!(self, Frame::Snapshot { more: true, .. }),
            pane: self.pane(),
            seq: self.seq(),
            len: u32::try_from(payload.len()).map_err(|_| FrameError::PayloadTooLong {
                len: u64::try_from(payload.len()).unwrap_or(u64::MAX),
            })?,
        };
        header.check()?;
        // 0x0 on the wire means no viewport, so a size of 0x0 can't be
        // sent as one.
        if let Frame::Viewport { size: Some(s), .. } = self
            && (s.cols == 0 || s.rows == 0)
        {
            return Err(FrameError::Size);
        }
        check_payload(ty, &payload)?;
        out.reserve(HEADER_LEN + payload.len());
        out.extend_from_slice(&header.to_bytes());
        out.extend_from_slice(&payload);
        Ok(())
    }

    /// The encoded frame.
    pub fn to_bytes(&self) -> Result<Vec<u8>, FrameError> {
        let mut out = Vec::new();
        self.encode(&mut out)?;
        Ok(out)
    }
}

/// The length of a [`SnapshotHeader`].
pub const SNAPSHOT_HEADER_LEN: usize = 12;

/// What a snapshot starts with: the first [`SNAPSHOT_HEADER_LEN`] bytes of
/// its first frame's data. VT bytes follow it, in that frame and the rest of
/// the snapshot's: fed to a new terminal of `cols` by `rows` cells, they
/// rebuild the pane's screen, `lines` lines of scrollback above it, its
/// modes and cursor, and its parser's state at the snapshot's offset. See
/// `spec/data-plane.md`.
///
/// ```text
///  0          2          4               8               12
///  ┌──────────┬──────────┬───────────────┬───────────────┬──────────┐
///  │ cols u16 │ rows u16 │ lines u32     │ scrollback u32│ VT bytes │
///  └──────────┴──────────┴───────────────┴───────────────┴──────────┘
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotHeader {
    /// The pane's size in cells. Neither is 0.
    pub cols: u16,
    pub rows: u16,
    /// Lines of scrollback the VT bytes rebuild above the screen: the
    /// newest `lines` of the pane's.
    pub lines: u32,
    /// Lines of scrollback the pane held at the snapshot's offset, `lines`
    /// of them included. The rest (numbered `0..scrollback - lines`, oldest
    /// first) can be read with `block.scrollback`.
    pub scrollback: u32,
}

impl SnapshotHeader {
    pub fn to_bytes(&self) -> [u8; SNAPSHOT_HEADER_LEN] {
        let mut b = [0u8; SNAPSHOT_HEADER_LEN];
        b[0..2].copy_from_slice(&self.cols.to_le_bytes());
        b[2..4].copy_from_slice(&self.rows.to_le_bytes());
        b[4..8].copy_from_slice(&self.lines.to_le_bytes());
        b[8..12].copy_from_slice(&self.scrollback.to_le_bytes());
        b
    }

    /// Reads the header at the start of a snapshot's data and returns it
    /// with the VT bytes after it. Fails if the data is too short, a size is
    /// 0, or `lines` is more than `scrollback`.
    pub fn parse(data: &[u8]) -> Result<(Self, &[u8]), FrameError> {
        let Some((b, rest)) = data.split_first_chunk::<SNAPSHOT_HEADER_LEN>() else {
            return Err(FrameError::SnapshotHeader);
        };
        let header = SnapshotHeader {
            cols: u16::from_le_bytes([b[0], b[1]]),
            rows: u16::from_le_bytes([b[2], b[3]]),
            lines: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            scrollback: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        };
        if header.cols == 0 || header.rows == 0 || header.lines > header.scrollback {
            return Err(FrameError::SnapshotHeader);
        }
        Ok((header, rest))
    }
}

/// A frame header, checked on its own so a reader can reject a frame before
/// reading its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub ty: FrameType,
    /// [`FLAG_MORE`]: only on a snapshot frame.
    pub more: bool,
    pub pane: Option<PaneHandle>,
    pub seq: u64,
    /// The payload's length.
    pub len: u32,
}

impl Header {
    /// Reads and checks a header: everything but the payload's contents.
    pub fn parse(bytes: &[u8; HEADER_LEN]) -> Result<Self, FrameError> {
        let ty = FrameType::from_code(bytes[0])?;
        check_flags(ty, bytes[1])?;
        let pane = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
        let seq = u64::from_le_bytes([
            bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13],
        ]);
        let len = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
        let header = Header {
            ty,
            more: bytes[1] & FLAG_MORE != 0,
            pane: PaneHandle::new(pane),
            seq,
            len,
        };
        header.check()?;
        Ok(header)
    }

    fn check(&self) -> Result<(), FrameError> {
        let ty = self.ty;
        if self.more {
            check_flags(ty, FLAG_MORE)?;
        }
        if ty.has_pane() && self.pane.is_none() {
            return Err(FrameError::MissingPane(ty));
        }
        if !ty.has_pane() && self.pane.is_some() {
            return Err(FrameError::UnexpectedPane(ty));
        }
        if !ty.has_seq() && self.seq != 0 {
            return Err(FrameError::UnexpectedSeq(ty));
        }
        let len = self.len as usize;
        if len > MAX_PAYLOAD {
            return Err(FrameError::PayloadTooLong {
                len: self.len.into(),
            });
        }
        let (min, max) = ty.payload_len();
        if len < min || len > max {
            return Err(FrameError::PayloadLength { ty, len });
        }
        Ok(())
    }

    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0] = self.ty.code();
        b[1] = if self.more { FLAG_MORE } else { 0 };
        b[2..6].copy_from_slice(&self.pane.map_or(0, PaneHandle::get).to_le_bytes());
        b[6..14].copy_from_slice(&self.seq.to_le_bytes());
        b[14..18].copy_from_slice(&self.len.to_le_bytes());
        b
    }

    /// Builds the frame from this header and its payload, checking the
    /// payload.
    pub fn with_payload(self, payload: Vec<u8>) -> Result<Frame, FrameError> {
        // The fields are public: this header may not come from `parse`.
        self.check()?;
        if payload.len() != self.len as usize {
            return Err(FrameError::PayloadLength {
                ty: self.ty,
                len: payload.len(),
            });
        }
        check_payload(self.ty, &payload)?;
        let pane = || self.pane.expect("checked: this type has a pane");
        Ok(match self.ty {
            FrameType::Control => Frame::Control(String::from_utf8(payload).expect("checked")),
            FrameType::Output => Frame::Output {
                pane: pane(),
                offset: self.seq,
                data: payload,
            },
            FrameType::Snapshot => Frame::Snapshot {
                pane: pane(),
                offset: self.seq,
                more: self.more,
                data: payload,
            },
            FrameType::Closed => Frame::Closed {
                pane: pane(),
                offset: self.seq,
            },
            FrameType::Resized => {
                let (cols, rows) = cells(&payload);
                Frame::Resized {
                    pane: pane(),
                    offset: self.seq,
                    size: CellSize { cols, rows },
                }
            }
            FrameType::Viewport => {
                let (cols, rows) = cells(&payload);
                Frame::Viewport {
                    size: (cols != 0).then_some(CellSize { cols, rows }),
                    user: payload[4] == 1,
                }
            }
            FrameType::Input => Frame::Input {
                pane: pane(),
                offset: self.seq,
                data: payload,
            },
            FrameType::Ack => Frame::Ack {
                pane: pane(),
                acked: FrameType::from_code(payload[0]).expect("checked"),
                seq: self.seq,
            },
            FrameType::InputAck => Frame::InputAck {
                pane: pane(),
                offset: self.seq,
                outcome: InputOutcome::from_byte(payload[0]).expect("checked"),
            },
        })
    }
}

/// The `cols` and `rows` at the start of a resized or viewport payload, of
/// a length already checked.
fn cells(payload: &[u8]) -> (u16, u16) {
    (
        u16::from_le_bytes([payload[0], payload[1]]),
        u16::from_le_bytes([payload[2], payload[3]]),
    )
}

/// Checks that a frame of type `ty` may carry `flags`.
const fn check_flags(ty: FrameType, flags: u8) -> Result<(), FrameError> {
    if flags & !ty.flags() != 0 {
        return Err(FrameError::Flags(flags));
    }
    Ok(())
}

/// Checks what the header can't: control text and the acked type.
fn check_payload(ty: FrameType, payload: &[u8]) -> Result<(), FrameError> {
    match ty {
        FrameType::Control => {
            let text = std::str::from_utf8(payload).map_err(|_| FrameError::NotUtf8)?;
            // Kept out so a control message reads the same as a line on the
            // line-framed socket.
            if text.contains('\n') {
                return Err(FrameError::Newline);
            }
        }
        FrameType::Ack => {
            let acked =
                FrameType::from_code(payload[0]).map_err(|_| FrameError::Acked(payload[0]))?;
            if !acked.is_acked() {
                return Err(FrameError::Acked(payload[0]));
            }
        }
        FrameType::Resized => {
            let (cols, rows) = cells(payload);
            if cols == 0 || rows == 0 {
                return Err(FrameError::Size);
            }
        }
        FrameType::InputAck => {
            if InputOutcome::from_byte(payload[0]).is_none() {
                return Err(FrameError::Outcome(payload[0]));
            }
        }
        FrameType::Viewport => {
            let (cols, rows) = cells(payload);
            if (cols == 0) != (rows == 0) || payload[4] > 1 {
                return Err(FrameError::Size);
            }
        }
        FrameType::Output | FrameType::Snapshot | FrameType::Closed | FrameType::Input => {}
    }
    Ok(())
}

/// Decodes the frame at the start of `buf`. Returns the frame and how many
/// bytes it took, or `None` if `buf` holds only part of one (a header that
/// is already invalid fails at once, before its payload arrives).
pub fn decode(buf: &[u8]) -> Result<Option<(Frame, usize)>, FrameError> {
    let Some(header) = buf.first_chunk::<HEADER_LEN>() else {
        // Reject a bad type or flags byte as soon as it is in.
        if let Some(&ty) = buf.first() {
            let ty = FrameType::from_code(ty)?;
            if let Some(&flags) = buf.get(1) {
                check_flags(ty, flags)?;
            }
        }
        return Ok(None);
    };
    let header = Header::parse(header)?;
    let end = HEADER_LEN + header.len as usize;
    let Some(payload) = buf.get(HEADER_LEN..end) else {
        return Ok(None);
    };
    Ok(Some((header.with_payload(payload.to_vec())?, end)))
}

/// Why [`read_frame`] failed.
#[derive(Debug)]
pub enum ReadError {
    /// The transport failed, or ended in the middle of a frame.
    Io(io::Error),
    /// The bytes aren't a valid frame. The stream can't be resynchronized.
    Frame(FrameError),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Io(e) => e.fmt(f),
            ReadError::Frame(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ReadError::Io(e) => Some(e),
            ReadError::Frame(e) => Some(e),
        }
    }
}

/// Reads one frame from a byte stream. `Ok(None)` at a clean end of stream
/// (between frames); an end in the middle of a frame is an
/// [`io::ErrorKind::UnexpectedEof`] error. The header is checked before the
/// payload is read, so a bad length never makes it allocate.
pub fn read_frame(r: &mut impl Read) -> Result<Option<Frame>, ReadError> {
    let mut header = [0u8; HEADER_LEN];
    let mut got = 0;
    while got < HEADER_LEN {
        match r.read(&mut header[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(ReadError::Io(io::ErrorKind::UnexpectedEof.into())),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(ReadError::Io(e)),
        }
    }
    let header = Header::parse(&header).map_err(ReadError::Frame)?;
    let mut payload = vec![0u8; header.len as usize];
    r.read_exact(&mut payload).map_err(ReadError::Io)?;
    header
        .with_payload(payload)
        .map(Some)
        .map_err(ReadError::Frame)
}

/// Why bytes aren't a valid frame, or a frame can't be encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// A type code this version doesn't know.
    UnknownType(u8),
    /// The flags byte has a bit this frame type may not carry.
    Flags(u8),
    /// The type is about a pane, but `pane` is 0.
    MissingPane(FrameType),
    /// The type isn't about a pane, but `pane` isn't 0.
    UnexpectedPane(FrameType),
    /// `seq` isn't 0 for a type that has none.
    UnexpectedSeq(FrameType),
    /// The payload is longer than [`MAX_PAYLOAD`].
    PayloadTooLong { len: u64 },
    /// The payload's length isn't one this type allows.
    PayloadLength { ty: FrameType, len: usize },
    /// A control payload isn't UTF-8.
    NotUtf8,
    /// A control payload has a newline in it.
    Newline,
    /// An ack names a type code that isn't acked.
    Acked(u8),
    /// An input ack's outcome byte isn't one this version knows.
    Outcome(u8),
    /// A snapshot doesn't start with a valid [`SnapshotHeader`].
    SnapshotHeader,
    /// A resized frame's size has a 0 in it, or a viewport frame's has one
    /// 0 but not both, or a cause that is neither 0 nor 1.
    Size,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::UnknownType(c) => write!(f, "unknown frame type 0x{c:02x}"),
            FrameError::Flags(b) => write!(f, "frame flags 0x{b:02x} not allowed here"),
            FrameError::MissingPane(t) => write!(f, "{t} frame without a pane"),
            FrameError::UnexpectedPane(t) => write!(f, "{t} frame with a pane"),
            FrameError::UnexpectedSeq(t) => write!(f, "{t} frame with a nonzero seq"),
            FrameError::PayloadTooLong { len } => {
                write!(f, "frame payload of {len} bytes (at most {MAX_PAYLOAD})")
            }
            FrameError::PayloadLength { ty, len } => {
                let (min, max) = ty.payload_len();
                if min == max {
                    write!(f, "{ty} frame with {len} payload bytes (needs {min})")
                } else {
                    write!(
                        f,
                        "{ty} frame with {len} payload bytes (needs {min} to {max})"
                    )
                }
            }
            FrameError::NotUtf8 => f.write_str("control frame payload isn't UTF-8"),
            FrameError::Newline => f.write_str("control frame payload has a newline"),
            FrameError::Acked(c) => write!(f, "ack of frame type 0x{c:02x}, which isn't acked"),
            FrameError::Outcome(b) => write!(f, "input ack with unknown outcome {b}"),
            FrameError::SnapshotHeader => f.write_str("snapshot without a valid header"),
            FrameError::Size => f.write_str("resized or viewport frame with an invalid size"),
        }
    }
}

impl std::error::Error for FrameError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(n: u32) -> PaneHandle {
        PaneHandle::new(n).unwrap()
    }

    #[test]
    fn header_layout() {
        let f = Frame::Output {
            pane: pane(0x0102_0304),
            offset: 0x1122_3344_5566_7788,
            data: b"hi".to_vec(),
        };
        let b = f.to_bytes().unwrap();
        assert_eq!(
            b,
            [
                0x10, 0, 0x04, 0x03, 0x02, 0x01, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 2,
                0, 0, 0, b'h', b'i'
            ]
        );
        assert_eq!(f.wire_len(), b.len());
    }

    #[test]
    fn codes_round_trip() {
        for t in FrameType::ALL {
            assert_eq!(FrameType::from_code(t.code()), Ok(t));
        }
    }
}
