//! OSC 52, clipboard access: `ESC ] 52 ; Pc ; Pd ST` (or BEL).
//!
//! `Pc` names the selections: `c` the clipboard, `p` and `s` the primary
//! selection; `q` and the cut buffers `0` to `7` are accepted and ignored.
//! An empty `Pc` means the clipboard (libghostty-vt's reading, where xterm
//! says `s 0`). `Pd` is base64 data to write, or `?` to read.
//!
//! [`parse`] is strict: any other character in `Pc`, a `Pc` that names no
//! selection Baud has, or data that isn't standard base64 (padding
//! optional, as `baud-osc`'s decoder takes it) makes the sequence invalid.
//! Empty data is a write of nothing, which clears the selection.
//!
//! The server relays writes to the person's active client and never
//! answers reads: no program in a pane gets to read a client's clipboard.

use crate::base64;

/// The OSC command number.
pub const OSC_NUMBER: u32 = 52;

/// Which selections a sequence names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selections {
    /// The clipboard (`c`).
    pub clipboard: bool,
    /// The primary selection (`p` or `s`), where the platform has one.
    pub primary: bool,
}

/// What an OSC 52 sequence asks for.
#[derive(Clone, PartialEq, Eq)]
pub enum ClipboardOp {
    /// Write `data` to the selections.
    Write {
        selections: Selections,
        data: Vec<u8>,
    },
    /// Read the selections.
    Read { selections: Selections },
}

// The data is whatever the program copied, which may be a secret: keep it
// out of debug output.
impl std::fmt::Debug for ClipboardOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Write { selections, data } => f
                .debug_struct("Write")
                .field("selections", selections)
                .field("data", &format_args!("<{} bytes>", data.len()))
                .finish(),
            Self::Read { selections } => f
                .debug_struct("Read")
                .field("selections", selections)
                .finish(),
        }
    }
}

/// `data` as standard, padded base64: how the server hands written data
/// on.
pub fn encode(data: &[u8]) -> String {
    base64::encode(data)
}

/// Parses an OSC body (the bytes between `ESC ]` and the terminator), or
/// returns `None` if it isn't a valid OSC 52 sequence.
pub fn parse(body: &[u8]) -> Option<ClipboardOp> {
    let rest = body.strip_prefix(b"52;")?;
    let semi = rest.iter().position(|&b| b == b';')?;
    let (pc, pd) = (&rest[..semi], &rest[semi + 1..]);
    let mut selections = Selections::default();
    if pc.is_empty() {
        selections.clipboard = true;
    }
    for &c in pc {
        match c {
            b'c' => selections.clipboard = true,
            b'p' | b's' => selections.primary = true,
            b'q' | b'0'..=b'7' => {}
            _ => return None,
        }
    }
    if selections == Selections::default() {
        return None;
    }
    if pd == b"?" {
        return Some(ClipboardOp::Read { selections });
    }
    let data = base64::decode(pd)?;
    Some(ClipboardOp::Write { selections, data })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIPBOARD: Selections = Selections {
        clipboard: true,
        primary: false,
    };
    const PRIMARY: Selections = Selections {
        clipboard: false,
        primary: true,
    };
    const BOTH: Selections = Selections {
        clipboard: true,
        primary: true,
    };

    fn p(body: &str) -> Option<ClipboardOp> {
        parse(body.as_bytes())
    }

    fn write(selections: Selections, data: &str) -> Option<ClipboardOp> {
        Some(ClipboardOp::Write {
            selections,
            data: data.as_bytes().to_vec(),
        })
    }

    #[test]
    fn writes_and_reads() {
        assert_eq!(p("52;c;aGVsbG8="), write(CLIPBOARD, "hello"));
        assert_eq!(p("52;c;aGVsbG8"), write(CLIPBOARD, "hello"));
        assert_eq!(p("52;;aGVsbG8="), write(CLIPBOARD, "hello"));
        assert_eq!(p("52;p;aGk="), write(PRIMARY, "hi"));
        assert_eq!(p("52;s0;aGk="), write(PRIMARY, "hi"));
        assert_eq!(p("52;cp;aGk="), write(BOTH, "hi"));
        assert_eq!(p("52;qc7;aGk="), write(CLIPBOARD, "hi"));
        assert_eq!(p("52;c;"), write(CLIPBOARD, ""));
        assert_eq!(
            p("52;c;?"),
            Some(ClipboardOp::Read {
                selections: CLIPBOARD
            })
        );
        assert_eq!(
            p("52;;?"),
            Some(ClipboardOp::Read {
                selections: CLIPBOARD
            })
        );
    }

    #[test]
    fn rejects_the_rest() {
        for body in [
            "",
            "52",
            "52;",
            "52;c",
            "52;q;aGk=",
            "52;07;aGk=",
            "52;x;aGk=",
            "52;C;aGk=",
            "52;c ;aGk=",
            "52;c;aGk==",
            "52;c;a Gk=",
            "52;c;aGk=;",
            "52;c;??",
            "52;c;aGk=\n",
            "520;c;aGk=",
            "5;c;aGk=",
        ] {
            assert_eq!(p(body), None, "{body:?}");
        }
    }

    #[test]
    fn debug_output_hides_the_data() {
        let op = p("52;c;c2VjcmV0").unwrap();
        let shown = format!("{op:?}");
        assert!(
            !shown.contains("secret") && shown.contains("<6 bytes>"),
            "{shown}"
        );
    }

    #[test]
    fn encode_round_trips() {
        let data = b"copy \xff me";
        let body = format!("52;c;{}", encode(data));
        assert_eq!(
            parse(body.as_bytes()),
            Some(ClipboardOp::Write {
                selections: CLIPBOARD,
                data: data.to_vec()
            })
        );
    }
}
