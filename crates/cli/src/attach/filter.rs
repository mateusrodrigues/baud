//! What `baud attach` holds back from a pane's output before it writes the
//! rest to the terminal it runs in.
//!
//! The server's own terminal already answers the program's queries (device
//! attributes, cursor position, mode and color queries...): its replies go
//! straight back to the program. If the terminal `baud attach` runs in saw
//! the same queries, it would answer them too, and its replies would reach
//! the program as typed input. So queries are dropped here. So are OSC 52
//! clipboard sequences, which clients must ignore in pane output (the
//! server relays writes as `client.set_clipboard`, see
//! `spec/sequences.md`), and window operations (`CSI … t`), which would
//! resize or move the terminal the user runs `baud attach` in.
//!
//! Everything else passes through unchanged and in order. A sequence split
//! between two chunks of output is held until it is complete. One that
//! grows past a limit is let through as it is, since by then it can't be a
//! query, unless it already shows it is one to drop (an OSC 52, a DECRQSS
//! or XTGETTCAP), which is then dropped to its end.

/// The longest CSI sequence held to decide on it.
const MAX_CSI: usize = 256;
/// The longest OSC or DCS sequence held to decide on it.
const MAX_STRING: usize = 64 * 1024;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const ENQ: u8 = 0x05;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    /// After ESC.
    Esc,
    /// In a CSI sequence: `ESC [` and what followed, in `held`.
    Csi,
    /// In an OSC or DCS sequence, held whole until its terminator.
    Str,
    /// In an OSC or DCS sequence, after an ESC that may start its ST.
    StrEsc,
    /// In an OSC or DCS sequence too long to hold: passed through until
    /// its terminator.
    Pass,
    /// Like `Pass`, after an ESC, held until the next byte says whether it
    /// ends the string or starts a sequence of its own.
    PassEsc,
    /// In an OSC or DCS sequence too long to hold and known to be dropped:
    /// discarded until its terminator.
    Drop,
    /// Like `Drop`, after an ESC.
    DropEsc,
}

/// A filter over one pane's output stream.
#[derive(Debug, Default)]
pub struct QueryFilter {
    state: State,
    held: Vec<u8>,
}

impl QueryFilter {
    /// Filters `input`, appending what passes to `out`.
    pub fn filter(&mut self, input: &[u8], out: &mut Vec<u8>) {
        for &b in input {
            self.byte(b, out);
        }
    }

    /// Forgets a sequence in progress: the stream starts afresh (after a
    /// snapshot, which carries no queries).
    pub fn reset(&mut self) {
        self.state = State::Ground;
        self.held.clear();
    }

    fn byte(&mut self, b: u8, out: &mut Vec<u8>) {
        match self.state {
            State::Ground => match b {
                ESC => {
                    self.held.clear();
                    self.held.push(b);
                    self.state = State::Esc;
                }
                // An answerback request.
                ENQ => {}
                _ => out.push(b),
            },
            State::Esc => {
                self.held.push(b);
                match b {
                    b'[' => self.state = State::Csi,
                    b']' | b'P' => self.state = State::Str,
                    // ESC ESC: the first one ends, the second starts over.
                    ESC => {
                        out.push(ESC);
                        self.held.clear();
                        self.held.push(ESC);
                    }
                    _ => self.flush(out),
                }
            }
            State::Csi => {
                self.held.push(b);
                if (0x40..=0x7e).contains(&b) {
                    if !is_dropped_csi(&self.held) {
                        out.extend_from_slice(&self.held);
                    }
                    self.held.clear();
                    self.state = State::Ground;
                } else if self.held.len() >= MAX_CSI || !(0x20..=0x3f).contains(&b) {
                    // Not a CSI sequence any filter cares about.
                    self.flush(out);
                }
            }
            State::Str => {
                self.held.push(b);
                match b {
                    BEL => self.end_string(out),
                    ESC => self.state = State::StrEsc,
                    _ if self.held.len() >= MAX_STRING => {
                        if is_dropped_prefix(&self.held) {
                            self.state = State::Drop;
                        } else {
                            out.extend_from_slice(&self.held);
                            self.state = State::Pass;
                        }
                        self.held.clear();
                    }
                    _ => {}
                }
            }
            State::StrEsc => {
                self.held.push(b);
                if b == b'\\' {
                    self.end_string(out);
                } else {
                    // ESC cut the string short; what follows is new.
                    let last = self.held.pop();
                    let esc = self.held.pop();
                    debug_assert_eq!(esc, Some(ESC));
                    if !is_dropped_string(&self.held) {
                        out.extend_from_slice(&self.held);
                    }
                    self.held.clear();
                    self.state = State::Ground;
                    self.byte(ESC, out);
                    if let Some(last) = last {
                        self.byte(last, out);
                    }
                }
            }
            State::Pass | State::Drop => {
                let pass = self.state == State::Pass;
                match b {
                    BEL => {
                        if pass {
                            out.push(b);
                        }
                        self.state = State::Ground;
                    }
                    ESC => self.state = if pass { State::PassEsc } else { State::DropEsc },
                    _ if pass => out.push(b),
                    _ => {}
                }
            }
            State::PassEsc | State::DropEsc => {
                let pass = self.state == State::PassEsc;
                self.state = State::Ground;
                if b == b'\\' {
                    if pass {
                        out.extend_from_slice(b"\x1b\\");
                    }
                } else {
                    // ESC cut the string short: what follows is a sequence
                    // of its own, judged as one.
                    self.byte(ESC, out);
                    self.byte(b, out);
                }
            }
        }
    }

    fn end_string(&mut self, out: &mut Vec<u8>) {
        if !is_dropped_string(&self.held) {
            out.extend_from_slice(&self.held);
        }
        self.held.clear();
        self.state = State::Ground;
    }

    fn flush(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.held);
        self.held.clear();
        self.state = State::Ground;
    }
}

/// Whether a whole CSI sequence (`ESC [` to its final byte) is one to drop:
/// a query, or a window operation.
fn is_dropped_csi(seq: &[u8]) -> bool {
    let body = &seq[2..];
    let Some((&last, rest)) = body.split_last() else {
        return false;
    };
    let private = rest.first().copied();
    let intermediate = rest.iter().rev().find(|b| (0x20..=0x2f).contains(*b));
    match last {
        // Device attributes (primary, secondary, tertiary).
        b'c' => true,
        // Device status reports: status, cursor position, and the like.
        b'n' => true,
        // Window operations and reports.
        b't' => intermediate.is_none(),
        // DECRQM: report a mode.
        b'p' => intermediate == Some(&b'$'),
        // XTVERSION.
        b'q' => private == Some(b'>'),
        // The kitty keyboard protocol's query (`CSI ? u`); setting a mode
        // (`CSI > … u`, `CSI = … u`) passes.
        b'u' => private == Some(b'?'),
        _ => false,
    }
}

/// Whether a whole OSC or DCS sequence (from `ESC ]` or `ESC P` to its
/// terminator, if it has one) is one to drop.
fn is_dropped_string(seq: &[u8]) -> bool {
    let body = if seq.ends_with(&[BEL]) {
        &seq[2..seq.len() - 1]
    } else if seq.ends_with(b"\x1b\\") {
        &seq[2..seq.len() - 2]
    } else {
        &seq[2..]
    };
    is_dropped_prefix(seq)
        // Queries end in `;?`: colors (`4;n;?`, `10;?`, `11;?`...), and
        // OSC 7501's support query. A title that ends in `?` is no query.
        || (seq.get(1) == Some(&b']') && body.ends_with(b";?"))
}

/// Whether an OSC or DCS sequence's start says it is dropped, however it
/// ends: OSC 52 (the server relays clipboard writes, and reads are never
/// answered), DECRQSS (`DCS $ q`) and XTGETTCAP (`DCS + q`).
fn is_dropped_prefix(seq: &[u8]) -> bool {
    seq.starts_with(b"\x1b]52;") || seq.starts_with(b"\x1bP$q") || seq.starts_with(b"\x1bP+q")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&[u8]]) -> Vec<u8> {
        let mut f = QueryFilter::default();
        let mut out = Vec::new();
        for c in chunks {
            f.filter(c, &mut out);
        }
        out
    }

    #[test]
    fn text_and_ordinary_sequences_pass() {
        let s: &[u8] = b"hi \x1b[1;31mred\x1b[0m\r\n\x1b[2J\x1b[?1049h\x1b]0;title\x07\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\\x1b(B\x1b7\x1b8";
        assert_eq!(run(&[s]), s);
    }

    #[test]
    fn queries_are_dropped() {
        for q in [
            &b"\x1b[c"[..],
            b"\x1b[0c",
            b"\x1b[>c",
            b"\x1b[=c",
            b"\x1b[6n",
            b"\x1b[?6n",
            b"\x1b[5n",
            b"\x1b[?2004$p",
            b"\x1b[>q",
            b"\x1b[>0q",
            b"\x1b[?u",
            b"\x1b[14t",
            b"\x1b[8;50;100t",
            b"\x1b]11;?\x07",
            b"\x1b]10;?\x1b\\",
            b"\x1b]4;1;?\x07",
            b"\x1b]7501;?\x07",
            b"\x1b]52;c;aGk=\x07",
            b"\x1b]52;c;?\x1b\\",
            b"\x1bP$qm\x1b\\",
            b"\x1bP+q544e\x1b\\",
            b"\x05",
        ] {
            assert_eq!(run(&[b"a", q, b"b"]), b"ab", "{q:?}");
        }
    }

    #[test]
    fn settings_that_look_like_queries_pass() {
        for s in [
            &b"\x1b[>1u"[..],
            b"\x1b[<u",
            b"\x1b[=1;1u",
            b"\x1b[4 q",
            b"\x1b]11;rgb:00/00/00\x07",
            b"\x1b]4;1;#ff0000\x1b\\",
            b"\x1bPq#0;2;0;0;0\x1b\\",
            b"\x1b[!p",
        ] {
            assert_eq!(run(&[s]), s, "{s:?}");
        }
    }

    #[test]
    fn sequences_split_between_chunks() {
        assert_eq!(run(&[b"x\x1b", b"[", b"6", b"ny"]), b"xy");
        assert_eq!(run(&[b"\x1b]11", b";?", b"\x1b", b"\\z"]), b"z");
        assert_eq!(run(&[b"\x1b[3", b"1m"]), b"\x1b[31m");
        assert_eq!(run(&[b"\x1b]0;t", b"\x1b", b"\\"]), b"\x1b]0;t\x1b\\");
    }

    #[test]
    fn a_string_cut_short_by_another_sequence() {
        // An OSC cut short by a CSI: the OSC goes as it was, the CSI is
        // judged on its own.
        assert_eq!(run(&[b"\x1b]0;t\x1b[6nz"]), b"\x1b]0;tz");
        assert_eq!(run(&[b"\x1b]52;c;x\x1b[1mz"]), b"\x1b[1mz");
        assert_eq!(run(&[b"\x1b]52;?\x1b[1mz"]), b"\x1b[1mz");
        assert_eq!(run(&[b"\x1b]11;?\x1b[1mz"]), b"\x1b[1mz");
    }

    #[test]
    fn overlong_dropped_strings_stay_dropped() {
        for start in [&b"\x1b]52;c;"[..], b"\x1bP$q", b"\x1bP+q"] {
            let mut long = start.to_vec();
            long.extend(std::iter::repeat_n(b'A', MAX_STRING + 10));
            for end in [&b"\x07"[..], b"\x1b\\"] {
                let seq = [&long[..], end].concat();
                assert_eq!(run(&[b"a", &seq, b"z"]), b"az", "{start:?}");
                // Split anywhere, the same.
                let (x, y) = seq.split_at(MAX_STRING / 2 + 3);
                assert_eq!(run(&[b"a", x, y, b"z"]), b"az");
            }
        }
    }

    #[test]
    fn a_query_after_an_overlong_string_is_caught() {
        let mut long = b"\x1b]0;".to_vec();
        long.extend(std::iter::repeat_n(b'a', MAX_STRING + 10));
        // Cut short by a query: the string goes, the query doesn't.
        assert_eq!(run(&[&long, b"\x1b[6nz"]), [&long[..], b"z"].concat());
        let mut dropped = b"\x1b]52;c;".to_vec();
        dropped.extend(std::iter::repeat_n(b'A', MAX_STRING + 10));
        assert_eq!(run(&[&dropped, b"\x1b[1mz"]), b"\x1b[1mz");
    }

    #[test]
    fn titles_ending_in_a_question_mark_pass() {
        let s: &[u8] = b"\x1b]0;Save?\x07\x1b]2;Quit?\x1b\\";
        assert_eq!(run(&[s]), s);
    }

    #[test]
    fn overlong_sequences_pass_through() {
        let mut long = b"\x1b]0;".to_vec();
        long.extend(std::iter::repeat_n(b'a', MAX_STRING + 10));
        long.push(BEL);
        assert_eq!(run(&[&long, b"z"]), [&long[..], b"z"].concat());
        let mut csi = b"\x1b[".to_vec();
        csi.extend(std::iter::repeat_n(b'1', MAX_CSI + 10));
        csi.push(b'n');
        // Too long to be a query worth holding: it goes.
        assert_eq!(run(&[&csi]), csi);
    }
}
