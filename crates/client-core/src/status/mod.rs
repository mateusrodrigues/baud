//! Program status (OSC 7501) as clients show it.
//!
//! The server parses the sequence and keeps each block's status table; a
//! client receives the table's changes as events (the server's
//! `StatusChanged`: the block, its session and window, and the records set
//! or removed). This module turns them into what a shell draws and when it
//! may interrupt the person. It is pure: no I/O, no threads and no clock.
//! Time comes in as a [`Duration`](std::time::Duration) since any fixed
//! origin the shell picks (a monotonic clock read at start-up), so every
//! rule here is tested without waiting.
//!
//! - [`StatusModel`] holds every block's records and answers the roll-ups:
//!   a block shows its most urgent record (blocked, then error, then
//!   working, then done, then idle), and windows and sessions roll up their
//!   blocks the same way. Badges, tab indicators and session rows read its
//!   [`Summary`]s; blocked prompts and notifications read [`RecordView`]s.
//! - [`Notifier`] decides which changes become desktop notifications, under
//!   the policy in its docs: only blocked interrupts (error and done are
//!   opt-in and quiet), at most one per session per minute and a few per
//!   minute overall, never for a record that is already resolved, that the
//!   person is looking at, or that was there before this client connected.
//! - [`ViewTracker`] tells when a pane has been in view long enough to count
//!   as viewed (1 s), which is when the server drops its done and error
//!   records.
//! - [`sanitize`] makes program text (`msg`, `title`) safe to show outside
//!   the grid: invisible formatting characters made visible, cut to length.
//!
//! Nothing here panics on any input: unknown blocks read as empty, changes
//! for records that aren't there are ignored, and time running backwards
//! only delays notifications.

mod ids;
mod model;
mod notify;
mod text;
mod view;

pub use baud_osc::status::{App, IdPath, Kind, StatusChange, StatusRecord, StatusState};
pub use ids::{BlockId, SessionId, WindowId};
pub use model::{RecordView, StatusModel, StatusUpdate, Summary, state_label};
pub use notify::{Notification, NotificationId, Notifier, NotifyAction, NotifyPolicy, Urgency};
pub use text::{MAX_TEXT_CHARS, sanitize};
pub use view::{VIEWED_AFTER, ViewTracker};
