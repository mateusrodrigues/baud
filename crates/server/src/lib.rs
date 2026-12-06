//! Baud's server daemon, the source of truth for every terminal.
//!
//! This crate will hold the PTY layer, the session, window and block model,
//! per-pane terminal state, persistence, the OSC 7501 and OSC 7577 handling
//! (including program resume), the event bus and the local and network
//! listeners. So far the PTY layer ([`pty`], Unix only), the local listener
//! ([`listener`], Unix only), the object model ([`model`]) and the event bus
//! ([`events`]) exist.

pub mod events;
#[cfg(unix)]
pub mod listener;
pub mod model;
#[cfg(unix)]
pub mod pty;
