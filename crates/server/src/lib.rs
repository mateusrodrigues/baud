//! Baud's server daemon, the source of truth for every terminal.
//!
//! This crate will hold the PTY layer, the session, window and block model,
//! per-pane terminal state, persistence, the OSC 7501 and OSC 7577 handling
//! (including program resume), the event bus and the local and network
//! listeners. So far the PTY layer ([`pty`]), panes ([`pane`]: a PTY plus
//! its terminal on a pane thread), the local listener ([`listener`]), the
//! object model ([`model`]), its persistence across restarts ([`persist`])
//! and the event bus ([`events`]) exist. The PTY layer, panes and the
//! listener are Unix only for now.
//!
//! The terminal backend is `alacritty_terminal` by default; the `ghostty`
//! feature switches to libghostty-vt (needs Zig, see `crates/vt`).

pub mod events;
#[cfg(unix)]
pub mod listener;
pub mod model;
#[cfg(unix)]
pub mod pane;
pub mod persist;
#[cfg(unix)]
pub mod pty;
