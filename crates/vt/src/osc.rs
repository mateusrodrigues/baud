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
//!
//! The tap also keeps the bytes the parser is in the middle of
//! ([`OscTap::pending`]): an unfinished escape sequence or UTF-8 character
//! at the end of what it was fed. A snapshot taken there replays them last,
//! so the terminal that loads it is mid-sequence exactly where this one is.

/// Default upper bound on an OSC body, in bytes. Longer OSCs are dropped.
pub const DEFAULT_MAX_OSC_LEN: usize = 64 * 1024;

/// The most bytes of an unfinished sequence [`OscTap::pending`] keeps. Past
/// it, only the sequence's introducer is kept; see there.
pub const MAX_PENDING: usize = 64 * 1024;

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
    /// The unfinished escape sequence, from its ESC (or 8-bit C1
    /// introducer), without the C0 controls executed inside it. Empty in
    /// the ground state.
    seq: Vec<u8>,
    /// How much of `seq` is the introducer: everything up to the state the
    /// sequence is in now (`ESC ]` for an OSC, `ESC P 1 q` for a DCS).
    intro: usize,
    /// `seq` went past [`MAX_PENDING`] and was cut back to its introducer;
    /// the rest of the sequence isn't kept.
    seq_over: bool,
    /// An unfinished UTF-8 character in the ground state: its bytes so far,
    /// and the range the next byte must fall in to continue it.
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
    utf8_next: (u8, u8),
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
            seq: Vec::new(),
            intro: 0,
            seq_over: false,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            utf8_next: (0x80, 0xbf),
        }
    }

    /// The bytes the parser is in the middle of: an unfinished escape
    /// sequence or UTF-8 character at the end of everything fed so far, or
    /// nothing if the parser is in its ground state.
    ///
    /// They are kept so a snapshot can carry the parser's state: replayed
    /// into a fresh parser after a state that ends in ground, they leave it
    /// mid-sequence exactly where this one is, so the bytes that follow are
    /// read the same way by both. C0 controls the parser executed inside the
    /// sequence (a CR inside a CSI, say) are left out, since they already
    /// took effect. A sequence longer than [`MAX_PENDING`] (a large OSC 52
    /// or image, still arriving) is cut back to its introducer, such as
    /// `ESC ]`: the parser that replays it is in the same kind of string,
    /// so it still finds the end where this one does, but it misses the
    /// start of the string's content.
    pub fn pending(&self) -> &[u8] {
        if self.state == State::Ground {
            &self.utf8[..self.utf8_len]
        } else {
            &self.seq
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
                        self.end_seq();
                        i += 1;
                    } else {
                        // The ESC ended the OSC and starts a new sequence;
                        // reprocess this byte in the escape state.
                        engine(&bytes[start..i]);
                        start = i;
                        self.dispatch(OscTerminator::Esc, &mut on_osc);
                        self.start_seq(State::Escape, 0x1b);
                    }
                    continue;
                }
                State::Osc => match b {
                    0x07 => {
                        engine(&bytes[start..=i]);
                        start = i + 1;
                        self.dispatch(OscTerminator::Bel, &mut on_osc);
                        self.state = State::Ground;
                        self.end_seq();
                    }
                    0x1b => {
                        self.state = State::OscEscape;
                        // Kept even past the cap: without it, a replay would
                        // read the `\` of an ST as part of the string.
                        if self.seq_over || self.seq.len() >= MAX_PENDING {
                            self.seq.truncate(self.intro);
                            self.seq_over = true;
                        }
                        self.seq.push(b);
                    }
                    0x18 | 0x1a => {
                        self.reset_buf();
                        self.state = State::Ground;
                        self.end_seq();
                    }
                    0x20.. => {
                        self.put(b);
                        self.push_seq(b);
                    }
                    _ => {} // other C0 controls are ignored inside an OSC
                },
                State::Ground => self.step_ground(b),
                _ => self.step_escape_states(b),
            }
            i += 1;
        }
        if start < bytes.len() {
            engine(&bytes[start..]);
        }
    }

    /// One byte in the ground state, where bytes are UTF-8 text.
    fn step_ground(&mut self, b: u8) {
        if self.utf8_need > 0 {
            let (lo, hi) = self.utf8_next;
            if (lo..=hi).contains(&b) {
                self.utf8[self.utf8_len] = b;
                self.utf8_len += 1;
                self.utf8_need -= 1;
                self.utf8_next = (0x80, 0xbf);
                if self.utf8_need == 0 {
                    self.utf8_len = 0;
                }
                return;
            }
            // Not a continuation: the decoder replaces the partial character
            // and reads this byte afresh.
            self.utf8_len = 0;
            self.utf8_need = 0;
        }
        // The ranges of well-formed UTF-8 (Unicode table 3-7): what the
        // second byte may be depends on the first.
        let (need, next) = match b {
            0x1b => return self.start_seq(State::Escape, b),
            0xc2..=0xdf => (1, (0x80, 0xbf)),
            0xe0 => (2, (0xa0, 0xbf)),
            0xe1..=0xec | 0xee..=0xef => (2, (0x80, 0xbf)),
            0xed => (2, (0x80, 0x9f)),
            0xf0 => (3, (0x90, 0xbf)),
            0xf1..=0xf3 => (3, (0x80, 0xbf)),
            0xf4 => (3, (0x80, 0x8f)),
            _ => return,
        };
        self.utf8[0] = b;
        self.utf8_len = 1;
        self.utf8_need = need;
        self.utf8_next = next;
    }

    fn step_escape_states(&mut self, b: u8) {
        // "Anywhere" transitions (every state but ground and OSC).
        match b {
            0x1b => return self.start_seq(State::Escape, b),
            0x18 | 0x1a | 0x9c | 0x80..=0x8f | 0x91..=0x97 | 0x99 | 0x9a => {
                self.state = State::Ground;
                return self.end_seq();
            }
            0x9d => {
                self.start_seq(State::Osc, b);
                return self.reset_buf();
            }
            0x9b => return self.start_seq(State::Csi, b),
            0x90 => return self.start_seq(State::DcsHeader, b),
            0x98 | 0x9e | 0x9f => return self.start_seq(State::String, b),
            _ => {}
        }
        // C0 controls inside an escape sequence are executed (or ignored)
        // as they come, not kept as part of it; inside a string they are
        // its content.
        if b < 0x20 && self.state != State::String {
            return;
        }
        let next = match self.state {
            State::Escape => match b {
                b'[' => State::Csi,
                b']' => {
                    self.reset_buf();
                    State::Osc
                }
                b'P' => State::DcsHeader,
                b'X' | b'^' | b'_' => State::String,
                0x20..=0x2f => State::EscapeIntermediate,
                0x30..=0x7e => State::Ground,
                _ => State::Escape,
            },
            State::EscapeIntermediate | State::Csi if (0x30..=0x7e).contains(&b) => {
                if self.state == State::Csi && b < 0x40 {
                    State::Csi
                } else {
                    State::Ground
                }
            }
            State::DcsHeader if (0x40..=0x7e).contains(&b) => State::String,
            state => state,
        };
        if next == State::Ground {
            self.state = next;
            return self.end_seq();
        }
        self.push_seq(b);
        if next != self.state {
            // The bytes so far introduce the part of the sequence this
            // state reads.
            self.state = next;
            self.intro = self.seq.len();
        }
    }

    /// Starts a new sequence at `b`, an ESC or an 8-bit C1 introducer,
    /// dropping any unfinished one. A C1 introducer is kept as its 7-bit
    /// form: a replay feeds the pending bytes from the ground state, where
    /// bytes are UTF-8 and a C1 byte isn't an introducer.
    fn start_seq(&mut self, state: State, b: u8) {
        self.state = state;
        self.seq.clear();
        match b {
            0x80..=0x9f => self.seq.extend_from_slice(&[0x1b, b - 0x40]),
            _ => self.seq.push(b),
        }
        self.intro = self.seq.len();
        self.seq_over = false;
        self.utf8_len = 0;
        self.utf8_need = 0;
    }

    /// Keeps `b` as part of the unfinished sequence, up to [`MAX_PENDING`].
    fn push_seq(&mut self, b: u8) {
        if self.seq_over {
            return;
        }
        if self.seq.len() >= MAX_PENDING {
            self.seq.truncate(self.intro);
            self.seq_over = true;
            return;
        }
        self.seq.push(b);
    }

    /// The sequence ended: back to the ground state.
    fn end_seq(&mut self) {
        self.seq.clear();
        if self.seq.capacity() > 4096 {
            self.seq.shrink_to(4096);
        }
        self.intro = 0;
        self.seq_over = false;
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

    /// Feeds `chunks` to a fresh tap and returns what it has pending.
    fn pending(chunks: &[&[u8]]) -> Vec<u8> {
        let mut tap = OscTap::default();
        run(&mut tap, chunks);
        tap.pending().to_vec()
    }

    #[test]
    fn nothing_pending_in_ground() {
        assert_eq!(
            pending(&[b"plain \x1b[1mbold\x1b[0m \x1b]2;t\x07 \xc3\xa9"]),
            b""
        );
        assert_eq!(
            pending(&[b"\x1bPq#0\x1b\\", b"\x1b_Gx\x1b\\", b"\x1b(0"]),
            b""
        );
    }

    #[test]
    fn unfinished_sequences_are_pending() {
        assert_eq!(pending(&[b"abc\x1b[1;3"]), b"\x1b[1;3");
        assert_eq!(pending(&[b"abc\x1b"]), b"\x1b");
        assert_eq!(pending(&[b"\x1b]2;ti", b"tle"]), b"\x1b]2;title");
        assert_eq!(pending(&[b"\x1b]2;t\x1b"]), b"\x1b]2;t\x1b");
        assert_eq!(pending(&[b"\x1bP1$", b"qm"]), b"\x1bP1$qm");
        assert_eq!(pending(&[b"\x1b(", b""]), b"\x1b(");
        // An 8-bit C1 introducer starts a sequence inside another one. It is
        // kept in its 7-bit form, which a replay from the ground state reads.
        assert_eq!(pending(&[b"\x1b[\x9b2"]), b"\x1b[2");
        assert_eq!(pending(&[b"\x1b[\x9d2;t"]), b"\x1b]2;t");
        assert_eq!(pending(&[b"\x1b[\x90q"]), b"\x1bPq");
    }

    #[test]
    fn executed_controls_and_cancelled_sequences_are_not_pending() {
        // The CR ran when it arrived; replaying it would run it again.
        assert_eq!(pending(&[b"\x1b[1\r;3"]), b"\x1b[1;3");
        // ESC starts over; CAN and SUB cancel.
        assert_eq!(pending(&[b"\x1b[12\x1b[3"]), b"\x1b[3");
        assert_eq!(pending(&[b"\x1b[12\x18"]), b"");
        assert_eq!(pending(&[b"\x1b]2;t\x1a"]), b"");
    }

    #[test]
    fn unfinished_utf8_is_pending() {
        assert_eq!(pending(&[b"a\xe2\x9c"]), b"\xe2\x9c");
        assert_eq!(pending(&[b"a\xe2", b"\x9c", b"\x93"]), b"");
        assert_eq!(pending(&[b"\xf0\x9f\x98"]), b"\xf0\x9f\x98");
        // Not a valid second byte after E0: the decoder already replaced
        // the E0, and 0x80 on its own is no lead byte.
        assert_eq!(pending(&[b"\xe0\x80"]), b"");
        // A new lead byte replaces the partial character and starts its own.
        assert_eq!(pending(&[b"\xe2\xc3"]), b"\xc3");
        assert_eq!(pending(&[b"\xc3\x1b["]), b"\x1b[");
    }

    #[test]
    fn long_strings_are_cut_back_to_their_introducer() {
        let body = vec![b'A'; MAX_PENDING + 10];
        let osc = [b"\x1b]52;c;".as_slice(), &body].concat();
        assert_eq!(pending(&[&osc]), b"\x1b]");
        let dcs = [b"\x1bP0;1q".as_slice(), &body].concat();
        assert_eq!(pending(&[&dcs]), b"\x1bP0;1q");
        // The cut sequence still ends normally, and the next one is kept.
        let after = [osc.as_slice(), b"\x07x\x1b["].concat();
        assert_eq!(pending(&[&after]), b"\x1b[");
        // The ESC that may start its ST is kept, past the cap too.
        let esc = [osc.as_slice(), b"\x1b"].concat();
        assert_eq!(pending(&[&esc]), b"\x1b]\x1b");
        let full = [b"\x1b]".as_slice(), &vec![b'A'; MAX_PENDING - 2], b"\x1b"].concat();
        assert_eq!(pending(&[&full]), b"\x1b]\x1b");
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
