//! Parsers and state tables for the OSC sequences programs use to talk to
//! Baud: OSC 7501 (program status, rev 0.4) in [`status`] and OSC 7577
//! (program resume, rev 0.6) in [`resume`]. Also the other sequences the
//! server acts on: OSC 9;4 progress ([`status::parse_progress`], which
//! drives the root status record), OSC 7 working directory reports
//! ([`cwd`]) and OSC 52 clipboard access ([`clipboard`]). OSC 133 A, a new
//! prompt, needs no parser of its own.
//!
//! Everything here is pure: no I/O, no clocks, no threads. The input is
//! whatever a program printed, so it is treated as hostile. Nothing panics
//! on any input, every length is capped before anything is allocated for
//! it, and a report that is rejected changes nothing (OSC 7577's one
//! exception, a report that passes its MAC and clock checks but is
//! malformed, removes its owner's records, as the spec asks).
//!
//! The server parses on each pane's thread (from the OSC tap in `baud-vt`)
//! and keeps one [`status::StatusTable`] and one [`resume::ResumeTable`]
//! per block. Clients never parse these sequences; they receive the
//! tables' changes as typed events.
//!
//! The behaviour, and the conformance vectors every implementation runs, are
//! in `spec/osc-7501.md`, `spec/osc-7577.md` and `spec/vectors/`.

mod base64;
pub mod clipboard;
pub mod cwd;
pub mod resume;
pub mod status;
mod tokenize;

/// How an OSC sequence ended. Both specs accept these two; anything else
/// (an OSC cut short by another escape sequence, CAN, SUB or the pane
/// closing) is not a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminator {
    /// BEL (0x07).
    Bel,
    /// ST as `ESC \`.
    St,
}

impl Terminator {
    /// The terminator's length in bytes.
    pub fn size(self) -> usize {
        match self {
            Self::Bel => 1,
            Self::St => 2,
        }
    }
}
