//! A server the app is connected to, whatever its windows show of it: its
//! sessions and what their programs report, for the sidebar, and its
//! notifications. It is one on this computer, or one this computer has
//! paired with, reached over the network ([`ServerId`]).
//!
//! All of that is on a connection of its own that is attached to no
//! session, one for the server rather than one in every window. That
//! connection also tells the server what the person has seen.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use baud_client_core::connection::{ConnectionState, DialError};
use baud_client_core::engine::{CallError, EngineConfig, Event};
use baud_client_core::link::local::LocalDialer;
use baud_client_core::link::quic::QuicDialer;
use baud_client_core::link::{Dial, Link};
use baud_client_core::servers::{self, Servers};
use baud_client_core::session::Session;
use baud_client_core::status::Summary;
use baud_client_core::{BlockId, SessionId, WindowId};
use baud_proto::local;
use baud_proto::methods::session::{
    FocusBlock, FocusBlockParams, SelectWindow, SelectWindowParams,
};
use baud_proto::methods::{Method, Software};
use gtk::glib;

use crate::client::Client;
use crate::notify::{self, Notifications};
use crate::search::SessionStatus;
use crate::settings::Settings;

/// How the app names itself to a server.
const CLIENT_NAME: &str = "baud-gtk";

/// Which server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerId {
    /// On this computer, by the name `--server` takes.
    Local(String),
    /// One this computer has paired with, by the name it is saved under,
    /// which `--host` takes.
    Paired(String),
}

impl Default for ServerId {
    fn default() -> Self {
        Self::Local(local::DEFAULT_SERVER.to_owned())
    }
}

/// As text, for where the app gets it back from the desktop.
impl fmt::Display for ServerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(name) => write!(f, "local:{name}"),
            Self::Paired(name) => write!(f, "paired:{name}"),
        }
    }
}

impl ServerId {
    /// Reads what [`Display`](fmt::Display) wrote.
    pub fn parse(text: &str) -> Option<Self> {
        match text.split_once(':')? {
            ("local", name) if local::is_valid_server_name(name) => {
                Some(Self::Local(name.to_owned()))
            }
            ("paired", name) if servers::is_valid_name(name) => Some(Self::Paired(name.to_owned())),
            _ => None,
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }

    /// What the person calls it.
    pub fn name(&self) -> String {
        match self {
            Self::Local(name) if name == local::DEFAULT_SERVER => "This computer".to_owned(),
            Self::Local(name) => format!("This computer · {name}"),
            Self::Paired(name) => name.clone(),
        }
    }

    /// What it is called in the middle of a sentence.
    pub fn in_a_sentence(&self) -> String {
        match self {
            Self::Local(name) if name == local::DEFAULT_SERVER => "this computer".to_owned(),
            Self::Local(name) => format!("the server “{name}” on this computer"),
            Self::Paired(name) => name.clone(),
        }
    }

    /// Makes connections to it. `servers` are those paired with.
    pub fn dialer(&self, servers: Option<&Servers>) -> Result<Dialer, String> {
        let client = Software {
            name: CLIENT_NAME.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        };
        match self {
            Self::Local(name) => {
                let dir = local::runtime_dir().ok_or(
                    "no runtime directory for the server's socket: XDG_RUNTIME_DIR is unset and \
                     /run/user/<uid> isn't usable",
                )?;
                Ok(Dialer::Local(LocalDialer {
                    path: local::socket_path(&dir.path, name),
                    client,
                }))
            }
            Self::Paired(name) => {
                let servers = servers.ok_or(
                    "can't tell where the servers this computer has paired with are saved",
                )?;
                match servers.get(name) {
                    Ok(Some(_)) => {
                        let dialer = QuicDialer::new(servers.clone(), name, client);
                        Ok(Dialer::Paired(Box::new(dialer)))
                    }
                    Ok(None) => Err(format!(
                        "this computer hasn't paired with a server called {name}"
                    )),
                    Err(e) => Err(e.to_string()),
                }
            }
        }
    }
}

/// Makes connections to a server.
pub enum Dialer {
    Local(LocalDialer),
    Paired(Box<QuicDialer>),
}

impl Dial for Dialer {
    fn dial(&self) -> Result<Link, DialError> {
        match self {
            Self::Local(d) => d.dial(),
            Self::Paired(d) => d.dial(),
        }
    }
}

/// Hears that there is something new to show of a host.
type Changed = Box<dyn Fn(&Rc<Host>)>;

pub struct Host {
    server: ServerId,
    client: Client,
    notifications: Notifications,
    connection: RefCell<ConnectionState>,
    sessions: RefCell<Arc<[Session]>>,
    /// The app's window the person is in, and the pane they look at.
    viewing: RefCell<Option<(u32, BlockId)>>,
    changed: Changed,
    /// `changed` will be called.
    changed_due: Cell<bool>,
}

impl Host {
    /// Connects to it. `changed` is called when there is something new to
    /// show of it, once for the many changes that may come together.
    /// `settings` say what notifies.
    pub fn start(
        app: &adw::Application,
        server: &ServerId,
        dialer: Dialer,
        settings: &Settings,
        changed: impl Fn(&Rc<Host>) + 'static,
    ) -> Rc<Self> {
        let (tx, rx) = async_channel::unbounded();
        let client = Client::start(dialer, EngineConfig::default(), move |e| {
            if matches!(
                e,
                Event::Connection(_) | Event::Sessions(_) | Event::Status(_) | Event::Notify(_)
            ) {
                let _ = tx.send_blocking(e);
            }
        });
        client.set_notify(Some(notify::policy(settings)));
        let this = Rc::new(Self {
            server: server.clone(),
            client,
            notifications: Notifications::new(app, server),
            connection: RefCell::new(ConnectionState::Connecting),
            sessions: RefCell::default(),
            viewing: RefCell::default(),
            changed: Box::new(changed),
            changed_due: Cell::new(false),
        });
        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            while let Ok(e) = rx.recv().await {
                let Some(this) = weak.upgrade() else { break };
                match e {
                    Event::Notify(a) => this.notifications.act(a, &this.sessions()),
                    Event::Connection(c) => {
                        this.connection.replace(c);
                        this.changed_soon();
                    }
                    Event::Sessions(s) => {
                        this.sessions.replace(s);
                        this.changed_soon();
                    }
                    Event::Status(_) => this.changed_soon(),
                    _ => {}
                }
            }
        });
        this
    }

    pub fn server(&self) -> &ServerId {
        &self.server
    }

    pub fn connection(&self) -> ConnectionState {
        self.connection.borrow().clone()
    }

    /// Its sessions, in the server's order; while it is away, as they were.
    pub fn sessions(&self) -> Arc<[Session]> {
        Arc::clone(&self.sessions.borrow())
    }

    /// The program status in each of these sessions.
    pub fn status(&self, sessions: &[Session]) -> Vec<Option<Summary>> {
        let ids: Vec<SessionId> = sessions.iter().map(|s| s.id.clone()).collect();
        self.client
            .with(move |e| ids.iter().map(|s| e.status().session_summary(s)).collect())
    }

    /// The program status in each of these sessions and in their tabs.
    pub fn tab_status(&self, sessions: &[Session]) -> Vec<SessionStatus> {
        let ids: Vec<(SessionId, Vec<WindowId>)> = sessions
            .iter()
            .map(|s| {
                let tabs = s.windows.iter().map(|w| w.id.clone());
                (s.id.clone(), tabs.collect())
            })
            .collect();
        self.client.with(move |e| {
            let status = e.status();
            let of = |(s, tabs): &(SessionId, Vec<WindowId>)| SessionStatus {
                session: status.session_summary(s),
                tabs: tabs.iter().map(|w| status.window_summary(w)).collect(),
            };
            ids.iter().map(of).collect()
        })
    }

    /// Tries to connect again, if it isn't connected.
    pub fn retry_now(&self) {
        self.client.retry_now();
    }

    /// Goes by what the person chose to be notified of from now on.
    pub fn set_policy(&self, settings: &Settings) {
        self.client.set_notify(Some(notify::policy(settings)));
    }

    /// The person looks at `block` in the app's window `window`, or, for
    /// `None`, not at that window (any more).
    pub fn set_viewing(&self, window: u32, block: Option<BlockId>) {
        let mut viewing = self.viewing.borrow_mut();
        let new = block.map(|b| (window, b));
        // The window they left may say so after the one they went to.
        let other = viewing.as_ref().is_some_and(|(w, _)| *w != window);
        if *viewing == new || (new.is_none() && other) {
            return;
        }
        self.client
            .set_viewing(new.as_ref().map(|(_, b)| b.clone()));
        *viewing = new;
    }

    /// Makes a call, and waits for the answer.
    pub async fn call<M: Method>(&self, params: M::Params) -> Result<M::Result, CallError>
    where
        M::Params: Send + 'static,
        M::Result: Send + 'static,
    {
        let (tx, rx) = async_channel::bounded(1);
        self.client.call::<M>(params, move |r| {
            let _ = tx.send_blocking(r);
        });
        rx.recv().await.unwrap_or(Err(CallError::Disconnected))
    }

    /// Focuses a pane and makes its window active, for every client of its
    /// session. One that has closed leaves things as they are.
    pub fn go_to(&self, block: &str) {
        let params = FocusBlockParams {
            block: block.to_owned(),
        };
        self.client.call::<FocusBlock>(params, |_| {});
    }

    /// Makes a tab its session's active one, for every client of it. One
    /// that has closed leaves things as they are.
    pub fn go_to_tab(&self, window: &WindowId) {
        let params = SelectWindowParams {
            window: window.to_string(),
        };
        self.client.call::<SelectWindow>(params, |_| {});
    }

    fn changed_soon(self: &Rc<Self>) {
        if self.changed_due.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(this) = weak.upgrade() {
                this.changed_due.set(false);
                (this.changed)(&this);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_with_the_same_name_are_told_apart() {
        let local = ServerId::Local("desk".into());
        let paired = ServerId::Paired("desk".into());
        assert_ne!(local, paired);
        for id in [ServerId::default(), local, paired] {
            assert_eq!(ServerId::parse(&id.to_string()), Some(id));
        }
        assert_eq!(ServerId::parse("desk"), None);
        for bad in ["other:desk", "local:", "local:../desk", "paired:a/b"] {
            assert_eq!(ServerId::parse(bad), None);
        }
    }

    #[test]
    fn a_server_is_called_what_the_person_calls_it() {
        assert_eq!(ServerId::default().name(), "This computer");
        assert_eq!(
            ServerId::Local("work".into()).name(),
            "This computer · work"
        );
        assert_eq!(ServerId::Paired("desk".into()).name(), "desk");
    }

    #[test]
    fn only_a_server_paired_with_has_a_dialer() {
        let desk = ServerId::Paired("desk".into());
        let nobody = Servers::at("/nonexistent/baud");
        let why = |servers| desk.dialer(servers).err().unwrap();
        assert!(why(Some(&nobody)).contains("hasn't paired with a server called desk"));
        assert!(why(None).contains("can't tell where"));
    }
}
