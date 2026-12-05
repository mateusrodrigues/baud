//! Baud's server daemon, the source of truth for every terminal.
//!
//! This crate will hold the PTY layer, the session, window and block model,
//! per-pane terminal state, persistence, the OSC 7501 and OSC 7577 handling
//! (including program resume), the event bus and the local and network
//! listeners. So far only the PTY layer ([`pty`], Unix only) exists.

#[cfg(unix)]
pub mod pty;
