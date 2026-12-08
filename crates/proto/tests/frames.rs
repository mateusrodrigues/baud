//! Data plane frames: round trips, the strict decoder's rejections, and
//! property tests over valid frames and arbitrary bytes.

use std::io::{self, Cursor};

use baud_proto::frame::{
    self, Frame, FrameError, FrameType, HEADER_LEN, Header, MAX_PAYLOAD, PaneHandle, ReadError,
    Sender, code, decode, read_frame,
};
use proptest::prelude::*;

fn pane(n: u32) -> PaneHandle {
    PaneHandle::new(n).unwrap()
}

/// A raw header, with no checks, for building invalid frames.
fn raw(ty: u8, flags: u8, pane: u32, seq: u64, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![ty, flags];
    b.extend_from_slice(&pane.to_le_bytes());
    b.extend_from_slice(&seq.to_le_bytes());
    b.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
    b.extend_from_slice(payload);
    b
}

fn samples() -> Vec<Frame> {
    vec![
        Frame::Control(r#"{"jsonrpc":"2.0","method":"x"}"#.into()),
        Frame::Output {
            pane: pane(1),
            offset: 0,
            data: b"hello\r\n".to_vec(),
        },
        Frame::Output {
            pane: pane(u32::MAX),
            offset: u64::MAX - 1,
            data: vec![0x1b; MAX_PAYLOAD],
        },
        Frame::Closed {
            pane: pane(7),
            offset: 12345,
        },
        Frame::Input {
            pane: pane(2),
            offset: 99,
            data: b"\x03".to_vec(),
        },
        Frame::Ack {
            pane: pane(3),
            acked: FrameType::Output,
            seq: 4096,
        },
    ]
}

#[test]
fn samples_round_trip() {
    for f in samples() {
        let bytes = f.to_bytes().unwrap();
        assert_eq!(bytes.len(), f.wire_len());
        assert_eq!(decode(&bytes).unwrap(), Some((f.clone(), bytes.len())));
        assert_eq!(read_frame(&mut Cursor::new(&bytes)).unwrap(), Some(f));
    }
}

#[test]
fn every_prefix_is_incomplete() {
    for f in samples() {
        let bytes = f.to_bytes().unwrap();
        // The huge sample has too many prefixes to try them all.
        let step = (bytes.len() / 4096).max(1);
        for n in (0..bytes.len()).step_by(step) {
            assert_eq!(decode(&bytes[..n]), Ok(None), "{f:?} cut at {n}");
        }
    }
}

#[test]
fn decode_takes_one_frame_at_a_time() {
    let mut stream = Vec::new();
    for f in samples() {
        f.encode(&mut stream).unwrap();
    }
    let mut at = 0;
    let mut got = Vec::new();
    while let Some((f, n)) = decode(&stream[at..]).unwrap() {
        got.push(f);
        at += n;
    }
    assert_eq!(at, stream.len());
    assert_eq!(got, samples());

    let mut r = Cursor::new(&stream);
    let mut read = Vec::new();
    while let Some(f) = read_frame(&mut r).unwrap() {
        read.push(f);
    }
    assert_eq!(read, samples());
}

#[test]
fn malformed_frames_are_rejected() {
    use FrameError as E;
    let cases: Vec<(Vec<u8>, FrameError)> = vec![
        (raw(0x00, 0, 0, 0, b"x"), E::UnknownType(0x00)),
        (raw(0xff, 0, 1, 0, b"x"), E::UnknownType(0xff)),
        (
            raw(code::SNAPSHOT, 0, 1, 0, b"x"),
            E::ReservedType(code::SNAPSHOT),
        ),
        (
            raw(code::RESIZE, 0, 1, 0, b"x"),
            E::ReservedType(code::RESIZE),
        ),
        (raw(code::OUTPUT, 1, 1, 0, b"x"), E::Flags(1)),
        (
            raw(code::OUTPUT, 0, 0, 0, b"x"),
            E::MissingPane(FrameType::Output),
        ),
        (
            raw(code::INPUT, 0, 0, 0, b"x"),
            E::MissingPane(FrameType::Input),
        ),
        (
            raw(code::ACK, 0, 0, 0, &[code::OUTPUT]),
            E::MissingPane(FrameType::Ack),
        ),
        (
            raw(code::CLOSED, 0, 0, 0, b""),
            E::MissingPane(FrameType::Closed),
        ),
        (
            raw(code::CONTROL, 0, 1, 0, b"{}"),
            E::UnexpectedPane(FrameType::Control),
        ),
        (
            raw(code::CONTROL, 0, 0, 1, b"{}"),
            E::UnexpectedSeq(FrameType::Control),
        ),
        (
            raw(code::CONTROL, 0, 0, 0, b""),
            E::PayloadLength {
                ty: FrameType::Control,
                len: 0,
            },
        ),
        (
            raw(code::OUTPUT, 0, 1, 0, b""),
            E::PayloadLength {
                ty: FrameType::Output,
                len: 0,
            },
        ),
        (
            raw(code::INPUT, 0, 1, 0, b""),
            E::PayloadLength {
                ty: FrameType::Input,
                len: 0,
            },
        ),
        (
            raw(code::CLOSED, 0, 1, 0, b"x"),
            E::PayloadLength {
                ty: FrameType::Closed,
                len: 1,
            },
        ),
        (
            raw(code::ACK, 0, 1, 0, b""),
            E::PayloadLength {
                ty: FrameType::Ack,
                len: 0,
            },
        ),
        (
            raw(code::ACK, 0, 1, 0, &[code::OUTPUT, 0]),
            E::PayloadLength {
                ty: FrameType::Ack,
                len: 2,
            },
        ),
        (
            raw(code::ACK, 0, 1, 0, &[code::INPUT]),
            E::Acked(code::INPUT),
        ),
        (
            raw(code::ACK, 0, 1, 0, &[code::CONTROL]),
            E::Acked(code::CONTROL),
        ),
        (raw(code::ACK, 0, 1, 0, &[0x77]), E::Acked(0x77)),
        (raw(code::CONTROL, 0, 0, 0, b"{\xff}"), E::NotUtf8),
        (raw(code::CONTROL, 0, 0, 0, b"{}\n"), E::Newline),
    ];
    for (bytes, want) in cases {
        assert_eq!(decode(&bytes), Err(want), "{bytes:02x?}");
        match read_frame(&mut Cursor::new(&bytes)) {
            Err(ReadError::Frame(e)) => assert_eq!(e, want),
            other => panic!("{bytes:02x?}: {other:?}"),
        }
    }
}

#[test]
fn an_oversized_length_fails_before_the_payload() {
    let mut bytes = raw(code::OUTPUT, 0, 1, 0, b"");
    let len = u32::try_from(MAX_PAYLOAD + 1).unwrap();
    bytes[14..18].copy_from_slice(&len.to_le_bytes());
    let want = FrameError::PayloadTooLong {
        len: u64::from(len),
    };
    // Only the header is there: the length alone is enough to refuse it.
    assert_eq!(decode(&bytes), Err(want));
    let header: &[u8; HEADER_LEN] = bytes.as_slice().try_into().unwrap();
    assert_eq!(Header::parse(header), Err(want));
    match read_frame(&mut Cursor::new(&bytes)) {
        Err(ReadError::Frame(e)) => assert_eq!(e, want),
        other => panic!("{other:?}"),
    }
}

#[test]
fn bad_type_or_flags_fail_before_the_header_is_complete() {
    assert_eq!(decode(&[0x99]), Err(FrameError::UnknownType(0x99)));
    assert_eq!(decode(&[code::OUTPUT, 4]), Err(FrameError::Flags(4)));
    assert_eq!(decode(&[code::OUTPUT, 0, 0]), Ok(None));
    assert_eq!(decode(&[]), Ok(None));
}

#[test]
fn read_frame_ends_cleanly_only_between_frames() {
    assert!(matches!(read_frame(&mut Cursor::new(&[])), Ok(None)));
    let bytes = samples()[1].to_bytes().unwrap();
    for n in 1..bytes.len() {
        match read_frame(&mut Cursor::new(&bytes[..n])) {
            Err(ReadError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
            other => panic!("cut at {n}: {other:?}"),
        }
    }
}

#[test]
fn encode_refuses_what_decode_would_reject() {
    let cases = [
        Frame::Control(String::new()),
        Frame::Control("{}\n".into()),
        Frame::Output {
            pane: pane(1),
            offset: 0,
            data: Vec::new(),
        },
        Frame::Output {
            pane: pane(1),
            offset: 0,
            data: vec![0; MAX_PAYLOAD + 1],
        },
        Frame::Input {
            pane: pane(1),
            offset: 0,
            data: Vec::new(),
        },
        Frame::Ack {
            pane: pane(1),
            acked: FrameType::Input,
            seq: 0,
        },
    ];
    for f in cases {
        let mut out = vec![1, 2, 3];
        assert!(f.encode(&mut out).is_err(), "{f:?}");
        assert_eq!(out, [1, 2, 3], "{f:?} appended on failure");
    }
}

#[test]
fn with_payload_checks_a_hand_made_header() {
    let header = |ty, pane, seq, len| Header { ty, pane, seq, len };
    let cases = [
        (header(FrameType::Output, None, 0, 1), vec![b'x']),
        (header(FrameType::Ack, Some(pane(1)), 0, 0), vec![]),
        (header(FrameType::Control, None, 0, 0), vec![]),
        (
            header(FrameType::Control, Some(pane(1)), 0, 2),
            b"{}".to_vec(),
        ),
        (header(FrameType::Control, None, 7, 2), b"{}".to_vec()),
    ];
    for (h, payload) in cases {
        assert!(h.with_payload(payload).is_err(), "{h:?}");
    }
}

#[test]
fn senders() {
    assert_eq!(FrameType::Control.sender(), Sender::Both);
    assert_eq!(FrameType::Output.sender(), Sender::Server);
    assert_eq!(FrameType::Closed.sender(), Sender::Server);
    assert_eq!(FrameType::Input.sender(), Sender::Client);
    assert_eq!(FrameType::Ack.sender(), Sender::Client);
}

/// The spec's table of type codes matches this crate's.
#[test]
fn spec_lists_every_frame_type() {
    let spec = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../spec/data-plane.md"
    ))
    .unwrap();
    for t in FrameType::ALL {
        let row = format!("| `0x{:02x}` | {t} |", t.code());
        assert!(
            spec.contains(&row),
            "spec/data-plane.md lacks the row {row:?}"
        );
    }
    for (c, name) in [(code::SNAPSHOT, "snapshot"), (code::RESIZE, "resize")] {
        let row = format!("| `0x{c:02x}` | {name} |");
        assert!(
            spec.contains(&row),
            "spec/data-plane.md lacks the row {row:?}"
        );
    }
    assert!(spec.contains(&format!("{HEADER_LEN}-byte header")));
    assert!(spec.contains(&format!("{} MiB", frame::MAX_PAYLOAD >> 20)));
}

// ---- Properties ----

fn any_pane() -> impl Strategy<Value = PaneHandle> {
    (1..=u32::MAX).prop_map(pane)
}

fn data() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>(), 1..256)
}

fn any_frame() -> impl Strategy<Value = Frame> {
    prop_oneof![
        "[^\n]{1,64}".prop_map(Frame::Control),
        (any_pane(), any::<u64>(), data()).prop_map(|(pane, offset, data)| Frame::Output {
            pane,
            offset,
            data
        }),
        (any_pane(), any::<u64>()).prop_map(|(pane, offset)| Frame::Closed { pane, offset }),
        (any_pane(), any::<u64>(), data()).prop_map(|(pane, offset, data)| Frame::Input {
            pane,
            offset,
            data
        }),
        (any_pane(), any::<u64>()).prop_map(|(pane, seq)| Frame::Ack {
            pane,
            acked: FrameType::Output,
            seq
        }),
    ]
}

proptest! {
    // No regression files: a failure prints its minimal input.
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn valid_frames_round_trip(frames in prop::collection::vec(any_frame(), 1..8)) {
        let mut stream = Vec::new();
        for f in &frames {
            f.encode(&mut stream).unwrap();
        }
        let mut at = 0;
        for f in &frames {
            let (got, n) = decode(&stream[at..]).unwrap().unwrap();
            prop_assert_eq!(&got, f);
            prop_assert_eq!(n, f.wire_len());
            at += n;
        }
        prop_assert_eq!(at, stream.len());
        let mut r = Cursor::new(&stream);
        for f in &frames {
            let got = read_frame(&mut r).unwrap();
            prop_assert_eq!(got.as_ref(), Some(f));
        }
        prop_assert!(read_frame(&mut r).unwrap().is_none());
    }

    /// Whatever the bytes, decoding doesn't panic, and a frame that decodes
    /// encodes back to exactly the bytes it came from (one encoding per
    /// frame), and read_frame agrees with decode.
    #[test]
    fn arbitrary_bytes_decode_canonically(bytes in prop::collection::vec(any::<u8>(), 0..64)) {
        let decoded = decode(&bytes);
        if let Ok(Some((f, n))) = &decoded {
            prop_assert_eq!(&f.to_bytes().unwrap()[..], &bytes[..*n]);
        }
        let read = read_frame(&mut Cursor::new(&bytes));
        match (decoded, read) {
            (Ok(Some((a, _))), Ok(Some(b))) => prop_assert_eq!(a, b),
            (Ok(None), Ok(None) | Err(ReadError::Io(_))) => {}
            (Err(a), Err(ReadError::Frame(b))) => prop_assert_eq!(a, b),
            // decode rejects a bad type or flags byte before the header is
            // complete; read_frame reads the whole header first.
            (Err(_), Err(ReadError::Io(_))) if bytes.len() < HEADER_LEN => {}
            (a, b) => prop_assert!(false, "decode {:?} but read_frame {:?}", a, b),
        }
    }

    /// Arbitrary headers over a valid frame's: the decoder never panics and
    /// never accepts a header it would encode differently.
    #[test]
    fn mutated_frames_decode_canonically(
        f in any_frame(),
        at in 0..HEADER_LEN + 4,
        byte in any::<u8>(),
    ) {
        let mut bytes = f.to_bytes().unwrap();
        if at < bytes.len() {
            bytes[at] = byte;
        }
        if let Ok(Some((g, n))) = decode(&bytes) {
            prop_assert_eq!(&g.to_bytes().unwrap()[..], &bytes[..n]);
        }
    }
}
