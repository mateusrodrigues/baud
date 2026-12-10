//! Parsers and state tables for the OSC sequences programs use to talk to
//! Baud: OSC 7501 (program status, rev 0.4) in [`status`].
//!
//! Everything here is pure: no I/O, no clocks, no threads. The input is
//! whatever a program printed, so it is treated as hostile. Nothing panics
//! on any input, every length is capped before anything is allocated for
//! it, and a report that is rejected changes nothing.
//!
//! The server parses on each pane's thread (from the OSC tap in `baud-vt`)
//! and keeps one [`status::StatusTable`] per block. Clients never parse
//! these sequences; they receive the table's changes as typed events.
//!
//! The behaviour, and the conformance vectors every implementation runs, are
//! in `spec/osc-7501.md` and `spec/vectors/osc-7501.json`.

mod base64;
pub mod status;
mod tokenize;
