//! Client logic shared by every Baud shell.
//!
//! This crate will hold the connection manager, the client side of the sync
//! protocol, the session model, per-pane terminal state, input encoding and the
//! renderer. A native shell owns windows, menus and settings; this crate owns
//! everything inside a pane. Nothing is implemented yet.
