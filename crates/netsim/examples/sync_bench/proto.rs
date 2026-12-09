//! Data-plane framing: a fixed 14-byte header and an optional payload.
//! [type u8][pane u8][a u64 LE][len u32 LE][payload; len]

use bytes::{BufMut, Bytes, BytesMut};

pub const HDR: usize = 14;

// server -> client
pub const T_DATA: u8 = 1; // a = pane byte offset of payload start
pub const T_SNAPSHOT: u8 = 2; // a = pane byte offset the screen is current to
pub const T_HISTORY: u8 = 3; // answers T_HISTORY_READ: `a` bytes of scrollback
// client -> server
pub const T_HELLO: u8 = 9;
pub const T_CHAR: u8 = 10; // a = key id; pane echoes a marker
pub const T_INTERRUPT: u8 = 11; // a = key id; pane stops flooding, prints prompt marker
pub const T_FLOOD: u8 = 12; // pane starts flooding
pub const T_ACK: u8 = 20; // a = cumulative wire bytes received on that pane's stream
pub const T_HISTORY_READ: u8 = 21; // a = bytes of scrollback wanted (stands in for block.scrollback)

/// The three designs compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// One bidirectional stream carries everything; every output byte is forwarded in order.
    Naive,
    /// Separate input stream and one output stream per pane; still forwards every byte.
    Streams,
    /// Streams + frame coalescing + app-level ack window + snapshot-on-lag (the plan's design).
    Baud,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Naive => "naive",
            Mode::Streams => "streams",
            Mode::Baud => "baud",
        }
    }
}

pub fn frame(t: u8, pane: u8, a: u64, payload: &[u8]) -> Bytes {
    let mut b = BytesMut::with_capacity(HDR + payload.len());
    b.put_u8(t);
    b.put_u8(pane);
    b.put_u64_le(a);
    b.put_u32_le(payload.len() as u32);
    b.extend_from_slice(payload);
    b.freeze()
}

pub struct Frame {
    pub t: u8,
    pub pane: u8,
    pub a: u64,
    pub payload: Vec<u8>,
    pub wire_len: usize,
}

pub async fn read_frame(r: &mut quinn::RecvStream) -> anyhow::Result<Option<Frame>> {
    let mut h = [0u8; HDR];
    match r.read_exact(&mut h).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let t = h[0];
    let pane = h[1];
    let a = u64::from_le_bytes(h[2..10].try_into().unwrap());
    let len = u32::from_le_bytes(h[10..14].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    Ok(Some(Frame {
        t,
        pane,
        a,
        payload,
        wire_len: HDR + len,
    }))
}
