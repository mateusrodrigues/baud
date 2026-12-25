//! Baud's server daemon, the source of truth for every terminal.
//!
//! This crate will hold the PTY layer, the session, window and block model,
//! per-pane terminal state, persistence, the OSC 7501 and OSC 7577 handling
//! (including program resume), the event bus and the local and network
//! listeners. So far the PTY layer ([`pty`]), panes ([`pane`]: a PTY plus
//! its terminal on a pane thread), the local listener ([`listener`]), the
//! object model ([`model`]), its persistence across restarts ([`persist`])
//! the event bus ([`events`]) and OSC 7577 records, tokens and the resume
//! engine ([`resume`]) exist, and the main loop ([`daemon`])
//! runs them together as a server that local clients drive over the
//! control plane from `baud-proto`. The QUIC listener ([`network`]) is off
//! unless configured, and lets in only devices its authorized_devices file
//! lists, over mutual TLS 1.3 with pinned keys. The `baud-server` binary starts it.
//! The PTY layer, panes, the listener and the daemon are Unix only for now.
//!
//! The terminal backend is `alacritty_terminal` by default; the `ghostty`
//! feature switches to libghostty-vt (needs Zig, see `crates/vt`).

#[cfg(unix)]
pub mod daemon;
pub mod events;
#[cfg(unix)]
pub mod listener;
pub mod model;
#[cfg(unix)]
pub mod network;
#[cfg(unix)]
pub mod pane;
pub mod persist;
#[cfg(unix)]
pub mod pty;
#[cfg(unix)]
pub mod resume;
