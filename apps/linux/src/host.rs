//! A server the app is connected to, whatever its windows show of it: its
//! sessions and what their programs report, for the sidebar, and its
//! notifications.
//!
//! All of that is on a connection of its own that is attached to no
//! session, one for the server rather than one in every window. That
//! connection also tells the server what the person has seen.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use baud_client_core::client::Client;
use baud_client_core::connection::ConnectionState;
use baud_client_core::engine::{EngineConfig, Event};
use baud_client_core::link::local::LocalDialer;
use baud_client_core::session::Session;
use baud_client_core::status::Summary;
use baud_client_core::{BlockId, SessionId, WindowId};
use baud_proto::local;
use baud_proto::methods::session::{
    FocusBlock, FocusBlockParams, SelectWindow, SelectWindowParams,
};
use gtk::glib;

use crate::notify::{self, Notifications};
use crate::search::SessionStatus;
use crate::settings::Settings;

/// Hears that there is something new to show of a host.
type Changed = Box<dyn Fn(&Rc<Host>)>;

pub struct Host {
    server: String,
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
        server: &str,
        dialer: LocalDialer,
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
            server: server.to_owned(),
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

    /// The server's name, as `--server` takes it.
    pub fn server(&self) -> &str {
        &self.server
    }

    /// What the person calls it.
    pub fn name(&self) -> String {
        if self.server == local::DEFAULT_SERVER {
            "This computer".to_owned()
        } else {
            format!("This computer · {}", self.server)
        }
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
