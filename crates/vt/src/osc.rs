//! A byte-stream tap that finds OSC sequences.
//!
//! It tracks just enough of the VT parser state to tell where an OSC starts
//! and ends, following the state table of libghostty-vt's parser (itself the
//! DEC/vt100.net state machine): OSC bodies inside DCS, APC, PM or SOS
//! strings are not OSCs, an OSC is ended by BEL or by ESC (normally ESC \),
//! and in the ground state bytes are UTF-8 text, so 8-bit C1 controls are
//! only recognised once the parser is already inside an escape sequence.
//!
//! One deliberate difference: CAN and SUB abort an OSC without reporting it.
//! Ghostty still dispatches the partial OSC there; aborting is what ECMA-48
//! asks for and is the safer choice for OSC 7577.

/// Default upper bound on an OSC body, in bytes. Longer OSCs are dropped.
pub const DEFAULT_MAX_OSC_LEN: usize = 64 * 1024;

/// How an OSC sequence ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OscTerminator {
    /// BEL (0x07).
    Bel,
    /// ST as ESC \ .
    St,
    /// ESC followed by something other than `\`. Terminals treat this as the
    /// end of the OSC, then start a new escape sequence.
    Esc,
}

/// A complete OSC sequence: the bytes between `ESC ]` and the terminator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Osc<'a> {
    pub data: &'a [u8],
    pub terminator: OscTerminator,
}

impl<'a> Osc<'a> {
    /// The command number (the digits before the first `;`), if there is one.
    pub fn number(&self) -> Option<u32> {
        let end = self
            .data
            .iter()
            .position(|&b| b == b';')
            .unwrap_or(self.data.len());
        let digits = &self.data[..end];
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(digits).ok()?.parse().ok()
    }

    /// Everything after the first `;`, or empty if there is none.
    pub fn payload(&self) -> &'a [u8] {
        match self.data.iter().position(|&b| b == b';') {
            Some(i) => &self.data[i + 1..],
            None => &[],
        }
    }

    /// The terminator to use when replying, matching the query's (xterm
    /// convention): BEL for BEL, ST otherwise.
    pub fn reply_terminator(&self) -> &'static [u8] {
        match self.terminator {
            OscTerminator::Bel => b"\x07",
            OscTerminator::St | OscTerminator::Esc => b"\x1b\\",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    EscapeIntermediate,
    /// csi_entry, csi_param, csi_intermediate and csi_ignore.
    Csi,
    /// dcs_entry, dcs_param and dcs_intermediate.
    DcsHeader,
    /// dcs_passthrough, dcs_ignore and sos_pm_apc_string.
    String,
    Osc,
    /// Saw ESC inside an OSC; the next byte decides ST or a new sequence.
    OscEscape,
}

/// Finds OSC sequences in a PTY byte stream, across `feed` calls.
#[derive(Debug)]
pub struct OscTap {
    state: State,
    buf: Vec<u8>,
    overflow: bool,
    max_len: usize,
}

impl Default for OscTap {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_OSC_LEN)
    }
}

impl OscTap {
    /// A tap that drops OSCs whose body is longer than `max_len` bytes.
    pub fn new(max_len: usize) -> Self {
        Self {
            state: State::Ground,
            buf: Vec::new(),
            overflow: false,
            max_len,
        }
    }

    /// Scans `bytes`. The stream is handed to `engine` in order, split right
    /// after each OSC terminator, and `on_osc` runs after the chunk ending in
    /// that terminator. Every byte reaches `engine` exactly once.
    pub fn feed(
        &mut self,
        bytes: &[u8],
        mut engine: impl FnMut(&[u8]),
        mut on_osc: impl FnMut(&Osc<'_>),
    ) {
        let mut start = 0;
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            match self.state {
                State::OscEscape => {
                    if b == b'\\' {
                        engine(&bytes[start..=i]);
                        start = i + 1;
                        self.dispatch(OscTerminator::St, &mut on_osc);
                        self.state = State::Ground;
                        i += 1;
                    } else {
                        // The ESC ended the OSC and starts a new sequence;
                        // reprocess this byte in the escape state.
                        engine(&bytes[start..i]);
                        start = i;
                        self.dispatch(OscTerminator::Esc, &mut on_osc);
                        self.state = State::Escape;
                    }
                    continue;
                }
                State::Osc => match b {
                    0x07 => {
                        engine(&bytes[start..=i]);
                        start = i + 1;
                        self.dispatch(OscTerminator::Bel, &mut on_osc);
                        self.state = State::Ground;
                    }
                    0x1b => self.state = State::OscEscape,
                    0x18 | 0x1a => {
                        self.reset_buf();
                        self.state = State::Ground;
                    }
                    0x20.. => self.put(b),
                    _ => {} // other C0 controls are ignored inside an OSC
                },
                State::Ground => {
                    if b == 0x1b {
                        self.state = State::Escape;
                    }
                }
                _ => self.step_escape_states(b),
            }
            i += 1;
        }
        if start < bytes.len() {
            engine(&bytes[start..]);
        }
    }

    fn step_escape_states(&mut self, b: u8) {
        // "Anywhere" transitions (every state but ground and OSC).
        match b {
            0x1b => return self.state = State::Escape,
            0x18 | 0x1a | 0x9c | 0x80..=0x8f | 0x91..=0x97 | 0x99 | 0x9a => {
                return self.state = State::Ground;
            }
            0x9d => return self.enter_osc(),
            0x9b => return self.state = State::Csi,
            0x90 => return self.state = State::DcsHeader,
            0x98 | 0x9e | 0x9f => return self.state = State::String,
            _ => {}
        }
        match self.state {
            State::Escape => match b {
                b'[' => self.state = State::Csi,
                b']' => self.enter_osc(),
                b'P' => self.state = State::DcsHeader,
                b'X' | b'^' | b'_' => self.state = State::String,
                0x20..=0x2f => self.state = State::EscapeIntermediate,
                0x30..=0x7e => self.state = State::Ground,
                _ => {}
            },
            State::EscapeIntermediate => {
                if (0x30..=0x7e).contains(&b) {
                    self.state = State::Ground;
                }
            }
            State::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    self.state = State::Ground;
                }
            }
            State::DcsHeader => {
                if (0x40..=0x7e).contains(&b) {
                    self.state = State::String;
                }
            }
            State::String => {}
            State::Ground | State::Osc | State::OscEscape => unreachable!(),
        }
    }

    fn enter_osc(&mut self) {
        self.reset_buf();
        self.state = State::Osc;
    }

    fn put(&mut self, b: u8) {
        if self.overflow {
            return;
        }
        if self.buf.len() >= self.max_len {
            self.overflow = true;
            self.buf.clear();
            return;
        }
        self.buf.push(b);
    }

    fn dispatch(&mut self, terminator: OscTerminator, on_osc: &mut impl FnMut(&Osc<'_>)) {
        if !self.overflow {
            on_osc(&Osc {
                data: &self.buf,
                terminator,
            });
        }
        self.reset_buf();
    }

    fn reset_buf(&mut self) {
        self.buf.clear();
        // Don't keep a huge allocation around after one large OSC.
        if self.buf.capacity() > 4096 {
            self.buf.shrink_to(4096);
        }
        self.overflow = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `chunks` and returns (OSC bodies with terminators, engine bytes).
    fn run(tap: &mut OscTap, chunks: &[&[u8]]) -> (Vec<(String, OscTerminator)>, Vec<u8>) {
        let mut oscs = Vec::new();
        let mut seen = Vec::new();
        for chunk in chunks {
            tap.feed(
                chunk,
                |b| seen.extend_from_slice(b),
                |osc| {
                    oscs.push((
                        String::from_utf8_lossy(osc.data).into_owned(),
                        osc.terminator,
                    ))
                },
            );
        }
        (oscs, seen)
    }

    fn oscs(input: &[u8]) -> Vec<(String, OscTerminator)> {
        let (oscs, seen) = run(&mut OscTap::default(), &[input]);
        assert_eq!(seen, input, "every byte reaches the engine once");
        oscs
    }

    #[test]
    fn bel_and_st() {
        assert_eq!(
            oscs(b"a\x1b]7501;x=1\x07b\x1b]7577;y\x1b\\c"),
            vec![
                ("7501;x=1".into(), OscTerminator::Bel),
                ("7577;y".into(), OscTerminator::St)
            ]
        );
    }

    #[test]
    fn esc_without_backslash_ends_osc() {
        assert_eq!(
            oscs(b"\x1b]2;t\x1b[1m"),
            vec![("2;t".into(), OscTerminator::Esc)]
        );
    }

    #[test]
    fn split_across_every_byte() {
        let input = b"x\x1b]7501;state=working\x1b\\y\x1b]9;4;1;50\x07";
        let chunks: Vec<&[u8]> = input.chunks(1).collect();
        let (got, seen) = run(&mut OscTap::default(), &chunks);
        assert_eq!(seen, input);
        assert_eq!(
            got,
            vec![
                ("7501;state=working".into(), OscTerminator::St),
                ("9;4;1;50".into(), OscTerminator::Bel)
            ]
        );
    }

    #[test]
    fn not_inside_dcs_apc_or_csi() {
        // DCS and APC bodies that contain "]7501;" are not OSCs; ESC inside
        // them ends the string, and a following ESC ] is a real OSC.
        assert!(oscs(b"\x1bPq]7501;a\x1b\\").is_empty());
        assert!(oscs(b"\x1b_G]7501;a\x1b\\").is_empty());
        assert!(oscs(b"\x1b[1;2]7501;a\x07").is_empty());
        assert_eq!(
            oscs(b"\x1bPq\x1b]7501;a\x07"),
            vec![("7501;a".into(), OscTerminator::Bel)]
        );
    }

    #[test]
    fn c1_only_after_escape_state() {
        // In ground, 0x9D is UTF-8 data, not C1 OSC.
        assert!(oscs(b"\xc2\x9d7501;a\x07").is_empty());
        // Inside an escape sequence, raw C1 OSC is honoured (as in ghostty).
        assert_eq!(
            oscs(b"\x1b[\x9d7501;a\x07"),
            vec![("7501;a".into(), OscTerminator::Bel)]
        );
    }

    #[test]
    fn can_aborts_and_c0_ignored() {
        assert!(oscs(b"\x1b]7501;a\x18b\x07").is_empty());
        assert_eq!(
            oscs(b"\x1b]75\x0001;a\x07"),
            vec![("7501;a".into(), OscTerminator::Bel)]
        );
    }

    #[test]
    fn utf8_payload_kept() {
        assert_eq!(
            oscs("\x1b]2;héllo ✓\x07".as_bytes()),
            vec![("2;héllo ✓".into(), OscTerminator::Bel)]
        );
    }

    #[test]
    fn overlong_osc_dropped_then_recovers() {
        let mut tap = OscTap::new(8);
        let (got, _) = run(&mut tap, &[b"\x1b]7501;0123456789\x07\x1b]7501;ok\x07"]);
        assert_eq!(got, vec![("7501;ok".into(), OscTerminator::Bel)]);
    }

    #[test]
    fn number_and_payload() {
        let osc = Osc {
            data: b"7501;state=working",
            terminator: OscTerminator::St,
        };
        assert_eq!(osc.number(), Some(7501));
        assert_eq!(osc.payload(), b"state=working");
        assert_eq!(osc.reply_terminator(), b"\x1b\\");
        let bare = Osc {
            data: b"7501",
            terminator: OscTerminator::Bel,
        };
        assert_eq!(bare.number(), Some(7501));
        assert_eq!(bare.payload(), b"");
        let odd = Osc {
            data: b"x;1",
            terminator: OscTerminator::Bel,
        };
        assert_eq!(odd.number(), None);
    }
}
