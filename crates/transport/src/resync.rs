//! The one request QUIC 0-RTT may carry: a resync.
//!
//! Early data is replayable: anyone who captured a client's first flight
//! can send it to the server again, and the server can't tell the copy
//! from the original until the handshake completes, which a copy never
//! does. So the server security model allows early data to carry only a
//! resync request, and makes input, resize and every other call wait until
//! the handshake has completed successfully.
//!
//! # The shape
//!
//! In the current protocol a client resyncs by subscribing again with the
//! output offset its terminal is at (`spec/data-plane.md`, Resuming). On
//! the control stream, a resync request is exactly:
//!
//! 1. the handshake line: a `server.hello` request asking for
//!    `"framing": "frames"`, as a JSON object with nothing before it,
//!    then `\n`;
//! 2. one to [`MAX_SUBSCRIBES`] control frames, each a `block.subscribe`
//!    request (with an id, a number or a string) whose params carry
//!    `resume` (and optionally `scrollback` and `input_stream`, nothing
//!    else),
//!
//! [`MAX_EARLY_BYTES`] at most in all. Nothing else is part of it: not a
//! subscribe without `resume`, not `block.scrollback`, not a notification,
//! not a blank line, not a frame on another stream.
//!
//! [`Resync`] builds one (the client side, which sends it in early data
//! through [`crate::client::Connector::resync`]); [`Scanner`] recognises
//! one at the start of a control stream (the server side, which acts on
//! that much and no more before the handshake has succeeded).
//!
//! # Why a replay is harmless
//!
//! Every part of a resync request leaves the server as it found it once
//! the connection is gone:
//!
//! - `server.hello` registers a client for the connection (with no session
//!   attached and no size), removed when the connection ends.
//! - `block.subscribe` reads a pane: it adds a stream to this connection
//!   and sends the snapshot or the output since `resume`. It writes nothing
//!   to the pane, resizes nothing and changes no session.
//! - `input_stream` only reads where the pane stands in that input stream
//!   (`spec/data-plane.md`, Input acks). The one thing it leaves behind is
//!   the stream's name in the pane's table of recently used streams, which
//!   any subscribe naming it would leave too. A replay names the same
//!   stream as the original, so it can push at most one other stream out
//!   of the table, and a forgotten stream only means the client sends its
//!   unacked input to it none of it again: never typed twice. Input itself
//!   waits for the handshake, which a replay never completes.
//!
//! What the server sends back is encrypted with keys that only the client
//! that made the key share can derive, and a replayed connection never
//! completes its handshake, so it ends at the idle timeout having changed
//! nothing. Doing it twice does the same as doing it once. On top of that,
//! the server's TLS config keeps rustls's stateful session cache, which
//! hands each ticket out once for early data, so a replay to the same
//! server process doesn't even get its early data decrypted.

use baud_proto::frame::{self, Frame};
use baud_proto::methods::block::{Subscribe, SubscribeParams, input_stream_ok};
use baud_proto::methods::{Framing, Hello, HelloParams, Method};
use baud_proto::{Message, Request};

/// The most `block.subscribe` requests one resync request carries.
pub const MAX_SUBSCRIBES: usize = 16;

/// The most bytes of a control stream a server reads before the handshake
/// has succeeded, and so the largest resync request.
pub const MAX_EARLY_BYTES: usize = 16 * 1024;

/// One pane to resync: subscribe to `block` again from output offset
/// `resume`, the offset the client's terminal is at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumePane {
    /// The block: a target, as `block.subscribe` takes it.
    pub block: String,
    pub resume: u64,
    /// Lines of scrollback for the snapshot the server sends if it can't
    /// resume from `resume` (default 0).
    pub scrollback: Option<u32>,
    /// The pane's input stream, so the subscribe's result says where the
    /// server stands in it and the client can send its unacked input again.
    pub input_stream: Option<String>,
}

/// A resync request, ready to send as early data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resync {
    bytes: Vec<u8>,
    panes: usize,
}

/// Why a [`Resync`] couldn't be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResyncError {
    /// The handshake didn't ask for frames, so no subscribe could follow.
    NotFrames,
    /// No pane to resync, or more than [`MAX_SUBSCRIBES`].
    PaneCount(usize),
    /// The request would be longer than [`MAX_EARLY_BYTES`].
    TooLong(usize),
    /// An input stream name that `block.subscribe` would refuse.
    InputStream(String),
}

impl std::fmt::Display for ResyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFrames => f.write_str("a resync request's handshake must ask for frames"),
            Self::PaneCount(n) => write!(
                f,
                "a resync request resyncs 1 to {MAX_SUBSCRIBES} panes, not {n}"
            ),
            Self::TooLong(n) => write!(
                f,
                "a resync request is at most {MAX_EARLY_BYTES} bytes, not {n}"
            ),
            Self::InputStream(name) => write!(f, "{name:?} is not an input stream name"),
        }
    }
}

impl std::error::Error for ResyncError {}

impl Resync {
    /// The handshake `hello` (which must ask for frames), then a
    /// `block.subscribe` with `resume` for each of `panes`, in order. The
    /// hello's request id is [`Resync::HELLO_ID`]; the subscribes' are
    /// [`Resync::subscribe_id`] of their index.
    pub fn new(hello: &HelloParams, panes: &[ResumePane]) -> Result<Self, ResyncError> {
        if hello.framing != Framing::Frames {
            return Err(ResyncError::NotFrames);
        }
        if panes.is_empty() || panes.len() > MAX_SUBSCRIBES {
            return Err(ResyncError::PaneCount(panes.len()));
        }
        let mut bytes = json(&Request::call::<Hello>(Self::HELLO_ID, hello)).into_bytes();
        bytes.push(b'\n');
        for (i, pane) in panes.iter().enumerate() {
            if let Some(name) = pane.input_stream.as_deref().filter(|n| !input_stream_ok(n)) {
                return Err(ResyncError::InputStream(name.to_owned()));
            }
            let params = SubscribeParams {
                block: pane.block.clone(),
                scrollback: pane.scrollback,
                resume: Some(pane.resume),
                input_stream: pane.input_stream.clone(),
            };
            let request = Request::call::<Subscribe>(Self::subscribe_id(i), &params);
            Frame::Control(json(&request))
                .encode(&mut bytes)
                .map_err(|_| ResyncError::TooLong(usize::MAX))?;
        }
        if bytes.len() > MAX_EARLY_BYTES {
            return Err(ResyncError::TooLong(bytes.len()));
        }
        Ok(Self {
            bytes,
            panes: panes.len(),
        })
    }

    /// The request id of the handshake.
    pub const HELLO_ID: i64 = 0;

    /// The request id of the subscribe for `panes[index]`.
    pub const fn subscribe_id(index: usize) -> i64 {
        index as i64 + 1
    }

    /// What goes on the control stream.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// How many panes it resyncs.
    pub fn panes(&self) -> usize {
        self.panes
    }
}

fn json(request: &Request) -> String {
    serde_json::to_string(request).expect("a request serializes")
}

/// What [`Scanner::next`] found at the start of the bytes it was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    /// The first `n` bytes are the next part of a resync request (the
    /// handshake line or one subscribe frame): act on them.
    Release(usize),
    /// Not enough bytes to tell yet.
    NeedMore,
    /// What comes next isn't part of a resync request, or the request's
    /// limits are reached: nothing more may be acted on before the
    /// handshake has succeeded.
    Stop,
}

/// Recognises a resync request at the start of a control stream, one part
/// at a time.
///
/// Give [`Scanner::next`] the bytes the stream has sent that haven't been
/// released yet; drop the first `n` after each [`Scan::Release`]. Once it
/// says [`Scan::Stop`] it says so for good.
#[derive(Clone, Debug, Default)]
pub struct Scanner {
    hello: bool,
    subscribes: usize,
    released: usize,
    stopped: bool,
}

impl Scanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next(&mut self, buf: &[u8]) -> Scan {
        if self.stopped {
            return Scan::Stop;
        }
        if buf.is_empty() {
            return Scan::NeedMore;
        }
        let room = MAX_EARLY_BYTES - self.released;
        let scan = if !self.hello {
            self.hello_line(&buf[..buf.len().min(room)], buf.len() > room)
        } else if self.subscribes == MAX_SUBSCRIBES {
            Scan::Stop
        } else {
            self.subscribe_frame(buf, room)
        };
        match scan {
            Scan::Release(n) => self.released += n,
            Scan::Stop => self.stopped = true,
            Scan::NeedMore => {}
        }
        scan
    }

    fn hello_line(&mut self, buf: &[u8], cut: bool) -> Scan {
        // The line is a JSON object with nothing before it, so anything
        // else (a frame, a blank line) is told apart from the first byte.
        if buf.first() != Some(&b'{') {
            return Scan::Stop;
        }
        let Some(end) = buf.iter().position(|&b| b == b'\n') else {
            return if cut || buf.len() == MAX_EARLY_BYTES - self.released {
                Scan::Stop
            } else {
                Scan::NeedMore
            };
        };
        let ok = std::str::from_utf8(&buf[..end])
            .ok()
            .and_then(|text| request(text, Hello::NAME))
            .and_then(|r| r.params::<Hello>().ok())
            .is_some_and(|p| p.framing == Framing::Frames);
        if ok {
            self.hello = true;
            Scan::Release(end + 1)
        } else {
            Scan::Stop
        }
    }

    fn subscribe_frame(&mut self, buf: &[u8], room: usize) -> Scan {
        match frame::decode(buf) {
            Err(_) => Scan::Stop,
            Ok(None) => {
                // A frame longer than the room left can't be released.
                let too_long = buf
                    .first_chunk::<{ frame::HEADER_LEN }>()
                    .and_then(|h| frame::Header::parse(h).ok())
                    .is_none_or(|h| frame::HEADER_LEN + h.len as usize > room);
                if buf.len() >= frame::HEADER_LEN && too_long {
                    Scan::Stop
                } else {
                    Scan::NeedMore
                }
            }
            Ok(Some((Frame::Control(text), n))) if n <= room => {
                let ok = request(&text, Subscribe::NAME)
                    .and_then(|r| r.params::<Subscribe>().ok())
                    .is_some_and(|p| {
                        p.resume.is_some() && p.input_stream.as_deref().is_none_or(input_stream_ok)
                    });
                if ok {
                    self.subscribes += 1;
                    Scan::Release(n)
                } else {
                    Scan::Stop
                }
            }
            Ok(Some(_)) => Scan::Stop,
        }
    }
}

/// `text` as a request (with an id) for `method`.
fn request(text: &str, method: &str) -> Option<Request> {
    match Message::parse(text) {
        Ok(Message::Request(r)) if r.method == method => Some(r),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_proto::PROTOCOL_VERSION;
    use baud_proto::methods::Software;
    use baud_proto::version::VersionRange;
    use serde_json::json;

    fn hello(framing: Framing) -> HelloParams {
        HelloParams {
            protocol: VersionRange {
                min: PROTOCOL_VERSION,
                max: PROTOCOL_VERSION,
            },
            client: Software {
                name: "test".into(),
                version: "0".into(),
            },
            framing,
        }
    }

    fn pane(n: u64) -> ResumePane {
        ResumePane {
            block: format!("block:{n}"),
            resume: n,
            scrollback: n.is_multiple_of(2).then_some(10),
            input_stream: n.is_multiple_of(3).then(|| format!("s-{n}")),
        }
    }

    fn line(v: serde_json::Value) -> Vec<u8> {
        let mut b = serde_json::to_vec(&v).unwrap();
        b.push(b'\n');
        b
    }

    fn control(v: serde_json::Value) -> Vec<u8> {
        Frame::Control(v.to_string()).to_bytes().unwrap()
    }

    fn hello_line() -> Vec<u8> {
        line(
            json!({"jsonrpc": "2.0", "id": 0, "method": "server.hello", "params": {
            "protocol": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION},
            "client": {"name": "t", "version": "0"}, "framing": "frames"}}),
        )
    }

    /// Feeds `bytes` to a scanner one byte at a time, as a slow stream
    /// would, and returns how many bytes it released and how it ended.
    fn scan(bytes: &[u8]) -> (usize, Scan) {
        let mut s = Scanner::new();
        let (mut released, mut held) = (0, Vec::new());
        for &b in bytes {
            held.push(b);
            loop {
                match s.next(&held) {
                    Scan::Release(n) => {
                        held.drain(..n);
                        released += n;
                    }
                    Scan::NeedMore => break,
                    Scan::Stop => return (released, Scan::Stop),
                }
            }
        }
        (released, s.next(&held))
    }

    #[test]
    fn a_resync_request_is_released_whole() {
        for n in [1, 3, MAX_SUBSCRIBES] {
            let panes: Vec<_> = (0..n as u64).map(pane).collect();
            let r = Resync::new(&hello(Framing::Frames), &panes).unwrap();
            assert_eq!(r.panes(), n);
            assert_eq!(scan(r.as_bytes()), (r.as_bytes().len(), Scan::NeedMore));
            // All at once too.
            let mut s = Scanner::new();
            let mut rest = r.as_bytes();
            let mut parts = 0;
            while let Scan::Release(k) = s.next(rest) {
                rest = &rest[k..];
                parts += 1;
            }
            assert!(rest.is_empty());
            assert_eq!(parts, n + 1);
        }
    }

    #[test]
    fn ids_are_as_documented() {
        let r = Resync::new(&hello(Framing::Frames), &[pane(5), pane(6)]).unwrap();
        let text = String::from_utf8_lossy(r.as_bytes());
        assert!(text.starts_with(r#"{"jsonrpc":"2.0","id":0,"method":"server.hello""#));
        let (f, n) = frame::decode(&r.as_bytes()[text.find('\n').unwrap() + 1..])
            .unwrap()
            .unwrap();
        let Frame::Control(t) = f else { panic!() };
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v["id"], json!(Resync::subscribe_id(0)));
        assert_eq!(v["params"], json!({"block": "block:5", "resume": 5}));
        assert!(n > 0);
        let r = Resync::new(&hello(Framing::Frames), &[pane(6)]).unwrap();
        let text = String::from_utf8_lossy(r.as_bytes());
        let (f, _) = frame::decode(&r.as_bytes()[text.find('\n').unwrap() + 1..])
            .unwrap()
            .unwrap();
        let Frame::Control(t) = f else { panic!() };
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        assert_eq!(
            v["params"],
            json!({"block": "block:6", "scrollback": 10, "resume": 6, "input_stream": "s-6"})
        );
    }

    #[test]
    fn builder_refuses_what_isnt_a_resync() {
        assert_eq!(
            Resync::new(&hello(Framing::Lines), &[pane(1)]),
            Err(ResyncError::NotFrames)
        );
        assert_eq!(
            Resync::new(&hello(Framing::Frames), &[]),
            Err(ResyncError::PaneCount(0))
        );
        let many: Vec<_> = (0..=MAX_SUBSCRIBES as u64).map(pane).collect();
        assert!(matches!(
            Resync::new(&hello(Framing::Frames), &many),
            Err(ResyncError::PaneCount(_))
        ));
        let long = ResumePane {
            block: "x".repeat(MAX_EARLY_BYTES),
            resume: 0,
            scrollback: None,
            input_stream: None,
        };
        assert!(matches!(
            Resync::new(&hello(Framing::Frames), &[long]),
            Err(ResyncError::TooLong(_))
        ));
        let bad = ResumePane {
            input_stream: Some("a b".into()),
            ..pane(1)
        };
        assert_eq!(
            Resync::new(&hello(Framing::Frames), &[bad]),
            Err(ResyncError::InputStream("a b".into()))
        );
    }

    /// Everything else stops the scan where it starts, and nothing of it
    /// is released.
    #[test]
    fn anything_else_stops_the_scan() {
        let sub = |params: serde_json::Value| {
            control(
                json!({"jsonrpc": "2.0", "id": 1, "method": "block.subscribe", "params": params}),
            )
        };
        let h = hello_line();
        let cases: Vec<(&str, Vec<u8>, usize)> = vec![
            ("a call before the hello", control(json!({"jsonrpc": "2.0", "id": 1, "method": "api.list"})), 0),
            ("a blank line first", [b"\n".as_slice(), &h].concat(), 0),
            ("a hello on lines", line(json!({"jsonrpc": "2.0", "id": 0, "method": "server.hello", "params": {
                "protocol": {"min": 0, "max": 0}, "client": {"name": "t", "version": "0"}}})), 0),
            ("a hello notification", line(json!({"jsonrpc": "2.0", "method": "server.hello", "params": {
                "protocol": {"min": 0, "max": 0}, "client": {"name": "t", "version": "0"}, "framing": "frames"}})), 0),
            ("not JSON", b"hello\n".to_vec(), 0),
            ("a subscribe without resume", [h.clone(), sub(json!({"block": "b"}))].concat(), h.len()),
            ("a subscribe with null resume", [h.clone(), sub(json!({"block": "b", "resume": null}))].concat(), h.len()),
            ("a subscribe with another param", [h.clone(), sub(json!({"block": "b", "resume": 1, "x": 1}))].concat(), h.len()),
            ("a bad input stream name", [h.clone(), sub(json!({"block": "b", "resume": 1, "input_stream": "a b"}))].concat(), h.len()),
            ("an input stream without resume", [h.clone(), sub(json!({"block": "b", "input_stream": "s"}))].concat(), h.len()),
            ("session.create", [h.clone(), control(json!({"jsonrpc": "2.0", "id": 1, "method": "session.create", "params": {}}))].concat(), h.len()),
            ("block.unsubscribe", [h.clone(), control(json!({"jsonrpc": "2.0", "id": 1, "method": "block.unsubscribe", "params": {"pane": 1}}))].concat(), h.len()),
            ("input", [h.clone(), Frame::Input { pane: frame::PaneHandle::new(1).unwrap(), offset: 0, data: b"x".to_vec() }.to_bytes().unwrap()].concat(), h.len()),
            ("an ack", [h.clone(), Frame::Ack { pane: frame::PaneHandle::new(1).unwrap(), acked: frame::FrameType::Output, seq: 0 }.to_bytes().unwrap()].concat(), h.len()),
            ("a bad frame", [h.clone(), vec![0xff; frame::HEADER_LEN]].concat(), h.len()),
            ("a subscribe notification", [h.clone(), control(json!({"jsonrpc": "2.0", "method": "block.subscribe", "params": {"block": "b", "resume": 1}}))].concat(), h.len()),
        ];
        for (what, bytes, released) in cases {
            assert_eq!(scan(&bytes), (released, Scan::Stop), "{what}");
        }
    }

    /// Request ids may be strings, as anywhere in JSON-RPC.
    #[test]
    fn string_ids_are_released() {
        let bytes = [
            line(json!({"jsonrpc": "2.0", "id": "h", "method": "server.hello", "params": {
                "protocol": {"min": 0, "max": 0}, "client": {"name": "t", "version": "0"}, "framing": "frames"}})),
            control(json!({"jsonrpc": "2.0", "id": "s1", "method": "block.subscribe",
                "params": {"block": "b", "resume": 3}})),
            control(json!({"jsonrpc": "2.0", "id": "s2", "method": "block.subscribe",
                "params": {"block": "c", "resume": 0, "input_stream": "s-1"}})),
        ]
        .concat();
        assert_eq!(scan(&bytes), (bytes.len(), Scan::NeedMore));
    }

    #[test]
    fn limits_stop_the_scan() {
        // An endless line.
        let (released, end) = scan(&vec![b' '; MAX_EARLY_BYTES + 1]);
        assert_eq!((released, end), (0, Scan::Stop));
        // One subscribe too many.
        let panes: Vec<_> = (0..MAX_SUBSCRIBES as u64).map(pane).collect();
        let r = Resync::new(&hello(Framing::Frames), &panes).unwrap();
        let extra = control(
            json!({"jsonrpc": "2.0", "id": 99, "method": "block.subscribe",
            "params": {"block": "b", "resume": 1}}),
        );
        let bytes = [r.as_bytes(), &extra].concat();
        assert_eq!(scan(&bytes), (r.as_bytes().len(), Scan::Stop));
        // A frame that would end past the byte limit: stopped at its header.
        let big = control(
            json!({"jsonrpc": "2.0", "id": 1, "method": "block.subscribe",
            "params": {"block": "b".repeat(MAX_EARLY_BYTES), "resume": 1}}),
        );
        let h = hello_line();
        let bytes = [&h[..], &big[..frame::HEADER_LEN]].concat();
        assert_eq!(scan(&bytes), (h.len(), Scan::Stop));
    }
}
