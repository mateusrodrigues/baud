//! Client logic shared by every Baud shell.
//!
//! A native shell owns windows, menus and settings; this crate owns what
//! happens between the server and a pane. A shell starts a
//! [`Client`](client::Client) with a [`Dial`](link::Dial) for its server,
//! and gets [`Event`](engine::Event)s back.
//!
//! - [`engine`]: everything a client knows and decides, with no I/O and no
//!   clock: each watched pane's terminal, the sessions, program status,
//!   calls, input, and what survives a lost connection.
//! - [`client`]: the threads that run an engine on a real connection.
//! - [`connection`]: when to dial, back off and give up.
//! - [`link`]: a connection past its handshake, whatever transport it is
//!   on: the local socket, ssh to another machine (`ssh host baud
//!   proxy`), or QUIC to a server this device has paired with.
//! - [`servers`]: this device's key, and the servers it has paired with.
//! - [`pairing`]: pairing with a server, from its link or its words.
//! - [`pane`]: one pane's stream: snapshots, offsets, acks, input frames.
//! - [`preedit`]: the text an input method is composing, shown in a pane.
//! - [`reading`]: a pane's screen as text for screen readers, and what
//!   changed in it.
//! - [`session`]: the sessions, windows and blocks.
//! - [`status`]: program status (OSC 7501) as clients show it, with the
//!   roll-ups behind badges and the policy for blocked notifications.
//!
//! The terminals and the encoding of keys, mouse and pastes are
//! [`baud_vt`]'s, re-exported as [`vt`].

pub mod client;
pub mod connection;
pub mod engine;
mod ids;
pub mod link;
#[cfg(unix)]
pub mod pairing;
pub mod pane;
pub mod preedit;
pub mod reading;
#[cfg(unix)]
pub mod servers;
pub mod session;
pub mod status;

pub use baud_vt as vt;
pub use ids::{BlockId, SessionId, WindowId};
