//! The client core as native shells see it, through UniFFI: the WinUI 3 app
//! in C# now, the SwiftUI and Compose apps later.
//!
//! So far it is what a list of sessions needs: the servers this device has
//! paired with ([`paired_servers`]), and a connection to one that reports
//! its state and sessions ([`ServerClient`]).
//!
//! Text that a program, another client or the server chose (titles, labels,
//! why a connection failed) is made safe to show here, so no shell can
//! forget to.

use std::sync::Arc;

use baud_client_core::client::Client;
use baud_client_core::engine::{EngineConfig, Event};
use baud_client_core::link::Dial;
use baud_client_core::link::quic::QuicDialer;
use baud_client_core::servers::{Servers, StoreError};
use baud_client_core::status::sanitize;
use baud_client_core::{connection, session};
use baud_proto::methods::Software;

uniffi::setup_scaffolding!("baud");

/// The longest name handed to a shell, in characters.
const MAX_NAME: usize = 200;

/// The longest reason handed to a shell, in characters.
const MAX_REASON: usize = 300;

/// Why something couldn't be done.
#[derive(Debug, PartialEq, Eq, uniffi::Error)]
pub enum BaudError {
    /// This device hasn't paired with a server of this name.
    NotPaired { name: String },
    /// This device's key or its list of servers can't be used. `reason` is
    /// for the person.
    Store { reason: String },
}

impl std::fmt::Display for BaudError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPaired { name } => {
                write!(f, "this device hasn't paired with a server called {name}")
            }
            Self::Store { reason } => f.write_str(reason),
        }
    }
}

impl std::error::Error for BaudError {}

impl From<StoreError> for BaudError {
    fn from(e: StoreError) -> Self {
        Self::Store {
            reason: e.to_string(),
        }
    }
}

/// A server this device has paired with.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct PairedServer {
    /// What it is saved under, which [`ServerClient::connect`] takes.
    pub name: String,
    /// Where it has been reached, best first.
    pub addresses: Vec<String>,
}

/// The servers this device has paired with, in the order it did.
#[uniffi::export]
pub fn paired_servers() -> Result<Vec<PairedServer>, BaudError> {
    let servers = Servers::of_this_user()?.list()?;
    Ok(servers
        .into_iter()
        .map(|s| PairedServer {
            name: s.name,
            addresses: s.addresses.iter().map(ToString::to_string).collect(),
        })
        .collect())
}

/// What to show about the connection. In every state but `Connected` the
/// sessions are as they were last heard of.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ConnectionState {
    /// The first attempt is under way.
    Connecting,
    Connected,
    /// It was lost, for this reason, and is being made again.
    Reconnecting {
        reason: String,
    },
    /// There is none, for this reason. Unless `retrying`, only
    /// [`ServerClient::retry_now`] tries again.
    Offline {
        reason: String,
        retrying: bool,
    },
}

impl From<connection::ConnectionState> for ConnectionState {
    fn from(state: connection::ConnectionState) -> Self {
        use connection::ConnectionState as Core;
        match state {
            Core::Connecting => Self::Connecting,
            Core::Connected => Self::Connected,
            Core::Reconnecting { reason } => Self::Reconnecting {
                reason: sanitize(&reason, MAX_REASON),
            },
            Core::Offline { reason, retrying } => Self::Offline {
                reason: sanitize(&reason, MAX_REASON),
                retrying,
            },
        }
    }
}

/// A session of the server.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Session {
    pub id: String,
    pub label: Option<String>,
    /// The id of the window every client of the session is shown.
    pub active_window: String,
    /// In order.
    pub windows: Vec<Window>,
}

/// A window of a session: a tab, in the apps.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Window {
    pub id: String,
    pub label: Option<String>,
    /// The id of its focused block.
    pub focused: String,
    pub blocks: Vec<Block>,
}

/// A block of a window: a pane, in the apps.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Block {
    pub id: String,
    pub label: Option<String>,
    /// The title its program set, if it did while this client was
    /// connected.
    pub title: Option<String>,
    /// Whether it has a program.
    pub running: bool,
}

fn name(text: Option<&str>) -> Option<String> {
    text.map(|t| sanitize(t, MAX_NAME))
}

impl From<&session::Session> for Session {
    fn from(s: &session::Session) -> Self {
        Self {
            id: s.id.to_string(),
            label: name(s.label.as_deref()),
            active_window: s.active_window.to_string(),
            windows: s.windows.iter().map(Window::from).collect(),
        }
    }
}

impl From<&session::Window> for Window {
    fn from(w: &session::Window) -> Self {
        Self {
            id: w.id.to_string(),
            label: name(w.label.as_deref()),
            focused: w.focused.to_string(),
            blocks: w.blocks.iter().map(Block::from).collect(),
        }
    }
}

impl From<&session::Block> for Block {
    fn from(b: &session::Block) -> Self {
        Self {
            id: b.id.to_string(),
            label: name(b.label.as_deref()),
            title: name(b.title.as_deref()),
            running: b.running,
        }
    }
}

/// Hears what changes on a server.
///
/// The methods are called on the client's own thread: pass what they say on
/// to the app's main loop and return, without waiting for anything there.
/// They must not throw, which would end the client's thread.
#[uniffi::export(with_foreign)]
pub trait ServerListener: Send + Sync {
    fn connection_changed(&self, state: ConnectionState);
    /// The sessions as they are now, all of them, in the server's order.
    fn sessions_changed(&self, sessions: Vec<Session>);
}

/// A connection to a server, attached to no session. It is made again
/// whenever it is lost, until this object is destroyed, which may take half
/// a second: don't do it on the app's main thread.
#[derive(uniffi::Object)]
pub struct ServerClient {
    client: Client,
}

#[uniffi::export]
impl ServerClient {
    /// Connects to the server saved as `server`, in the background.
    /// `app_name` and `app_version` are how the app names itself to it.
    #[uniffi::constructor]
    pub fn connect(
        server: String,
        app_name: String,
        app_version: String,
        listener: Arc<dyn ServerListener>,
    ) -> Result<Arc<Self>, BaudError> {
        let servers = Servers::of_this_user()?;
        if servers.get(&server)?.is_none() {
            return Err(BaudError::NotPaired { name: server });
        }
        let app = Software {
            name: app_name,
            version: app_version,
        };
        Ok(Self::start(QuicDialer::new(servers, server, app), listener))
    }

    /// Tries to connect now, if it isn't connected.
    pub fn retry_now(&self) {
        self.client.retry_now();
    }
}

impl ServerClient {
    fn start(dialer: impl Dial + 'static, listener: Arc<dyn ServerListener>) -> Arc<Self> {
        let client = Client::start(dialer, EngineConfig::default(), move |e| match e {
            Event::Connection(state) => listener.connection_changed(state.into()),
            Event::Sessions(s) => listener.sessions_changed(s.iter().map(Session::from).collect()),
            _ => {}
        });
        Arc::new(Self { client })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
    use std::time::Duration;

    use baud_client_core::connection::DialError;
    use baud_client_core::link::Link;
    use baud_proto::methods::session::{CellArea, CellSize};

    use super::*;

    struct Listener(Mutex<Sender<ConnectionState>>);

    impl ServerListener for Listener {
        fn connection_changed(&self, state: ConnectionState) {
            let _ = self.0.lock().unwrap().send(state);
        }

        fn sessions_changed(&self, _: Vec<Session>) {}
    }

    struct Refused;

    impl Dial for Refused {
        fn dial(&self) -> Result<Link, DialError> {
            Err(DialError {
                message: "no".into(),
                fatal: true,
            })
        }
    }

    fn until_offline(states: &Receiver<ConnectionState>) {
        let offline = ConnectionState::Offline {
            reason: "no".into(),
            retrying: false,
        };
        while states.recv_timeout(Duration::from_secs(10)).unwrap() != offline {}
    }

    #[test]
    fn the_listener_hears_of_the_connection() {
        let (tx, states) = channel();
        let client = ServerClient::start(Refused, Arc::new(Listener(Mutex::new(tx))));
        until_offline(&states);
        client.retry_now();
        until_offline(&states);
        drop(client);
        // The client lets go of the listener, so an app's isn't leaked.
        while states.recv_timeout(Duration::from_secs(10)).is_ok() {}
        assert_eq!(states.try_recv(), Err(TryRecvError::Disconnected));
    }

    #[test]
    fn why_a_connection_failed_is_made_safe_to_show() {
        // A server's own words can be in it.
        let reason = format!("no\u{202e}\u{2028}{}", "x".repeat(MAX_REASON));
        let safe = sanitize(&reason, MAX_REASON);
        assert!(!safe.contains(['\u{202e}', '\u{2028}']));
        assert!(safe.chars().count() <= MAX_REASON);
        let lost = connection::ConnectionState::Reconnecting {
            reason: reason.clone(),
        };
        assert_eq!(
            ConnectionState::from(lost),
            ConnectionState::Reconnecting {
                reason: safe.clone()
            }
        );
        let offline = connection::ConnectionState::Offline {
            reason,
            retrying: true,
        };
        assert_eq!(
            ConnectionState::from(offline),
            ConnectionState::Offline {
                reason: safe,
                retrying: true
            }
        );
    }

    #[test]
    fn what_programs_call_themselves_is_made_safe_to_show() {
        let hostile = "a\u{1b}[31mb\u{202e}c\n";
        let core = session::Session {
            id: "session:1".into(),
            label: None,
            active_window: "window:1".into(),
            windows: vec![session::Window {
                id: "window:1".into(),
                label: Some("work".into()),
                size: CellSize { cols: 80, rows: 24 },
                focused: "block:1".into(),
                blocks: vec![session::Block {
                    id: "block:1".into(),
                    label: None,
                    area: CellArea {
                        col: 0,
                        row: 0,
                        cols: 80,
                        rows: 24,
                    },
                    running: true,
                    title: Some(hostile.into()),
                    cwd: None,
                }],
            }],
        };
        let seen = Session::from(&core);
        assert_eq!(seen.id, "session:1");
        assert_eq!(seen.active_window, "window:1");
        assert_eq!(seen.windows[0].label.as_deref(), Some("work"));
        assert_eq!(seen.windows[0].focused, "block:1");
        let title = seen.windows[0].blocks[0].title.as_deref().unwrap();
        assert_eq!(title, sanitize(hostile, MAX_NAME));
        assert!(!title.contains(|c: char| c.is_control() || c == '\u{202e}'));
    }
}
