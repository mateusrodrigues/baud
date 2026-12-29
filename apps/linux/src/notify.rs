//! Desktop notifications for the programs of one server, in every session
//! of it, whether or not a window shows it.
//!
//! Which changes notify is the client core's decision
//! ([`baud_client_core::status::Notifier`]). It is made once for the server
//! rather than in every window's client, or two windows would notify twice,
//! so it runs on a connection of its own that is attached to no session.
//! That connection also tells the server what the person has seen.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use baud_client_core::client::Client;
use baud_client_core::engine::{EngineConfig, Event};
use baud_client_core::link::local::LocalDialer;
use baud_client_core::session::Session;
use baud_client_core::status::{Notification, NotifyAction, NotifyPolicy, Urgency};
use baud_client_core::{BlockId, SessionId, WindowId};
use baud_proto::methods::session::{FocusBlock, FocusBlockParams};
use gtk::prelude::*;
use gtk::{gio, glib};

use crate::settings::Settings;

/// The app's action behind a notification, with the server, the session and
/// the block it came from.
pub const OPEN: &str = "open-pane";

pub struct Notifications {
    app: glib::WeakRef<adw::Application>,
    server: String,
    client: Client,
    sessions: RefCell<Arc<[Session]>>,
    /// The ones on screen, to take down when the app goes: nothing would
    /// answer them, nor take them down once they are out of date.
    shown: RefCell<HashSet<String>>,
    /// The app's window the person is in, and the pane they look at.
    viewing: RefCell<Option<(u32, BlockId)>>,
}

impl Notifications {
    pub fn start(
        app: &adw::Application,
        server: &str,
        dialer: LocalDialer,
        settings: &Settings,
    ) -> Rc<Self> {
        let (tx, rx) = async_channel::unbounded();
        let client = Client::start(dialer, EngineConfig::default(), move |e| {
            if matches!(e, Event::Notify(_) | Event::Sessions(_)) {
                let _ = tx.send_blocking(e);
            }
        });
        client.set_notify(Some(policy(settings)));
        let this = Rc::new(Self {
            app: app.downgrade(),
            server: server.to_owned(),
            client,
            sessions: RefCell::default(),
            shown: RefCell::default(),
            viewing: RefCell::default(),
        });
        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            while let Ok(e) = rx.recv().await {
                let Some(this) = weak.upgrade() else { break };
                match e {
                    Event::Notify(a) => this.act(a),
                    Event::Sessions(s) => *this.sessions.borrow_mut() = s,
                    _ => {}
                }
            }
        });
        this
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    /// Tries to connect again, if it isn't connected: there is no banner of
    /// its own to say so, nor to press Retry Now in.
    pub fn retry_now(&self) {
        self.client.retry_now();
    }

    /// Goes by what the person chose to be notified of from now on.
    pub fn set_policy(&self, settings: &Settings) {
        self.client.set_notify(Some(policy(settings)));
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

    fn act(&self, action: NotifyAction) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        match action {
            NotifyAction::Show(n) => {
                let place = place(&self.sessions.borrow(), &n.record.session, &n.record.window);
                let shown = self.notification(&n, place.as_deref());
                app.send_notification(Some(n.id.as_str()), &shown);
                self.shown.borrow_mut().insert(n.id.to_string());
            }
            NotifyAction::Withdraw(id) => {
                app.withdraw_notification(id.as_str());
                self.shown.borrow_mut().remove(id.as_str());
            }
        }
    }

    fn notification(&self, n: &Notification, place: Option<&str>) -> gio::Notification {
        let shown = gio::Notification::new(&n.headline);
        shown.set_body(place);
        shown.set_priority(match n.urgency {
            Urgency::Interrupt => gio::NotificationPriority::High,
            Urgency::Quiet => gio::NotificationPriority::Low,
        });
        let target = (
            self.server.as_str(),
            n.record.session.as_str(),
            n.record.block.as_str(),
        );
        shown.set_default_action_and_target_value(
            &format!("app.{OPEN}"),
            Some(&target.to_variant()),
        );
        shown
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        if let Some(app) = self.app.upgrade() {
            for id in self.shown.take() {
                app.withdraw_notification(&id);
            }
        }
    }
}

fn policy(settings: &Settings) -> NotifyPolicy {
    NotifyPolicy {
        blocked: settings.notify_blocked,
        done: settings.notify_finished,
        error: settings.notify_finished,
        ..NotifyPolicy::default()
    }
}

/// Where a program runs, as the person knows it: "api / tests", with the
/// number of what has no label. Labels only, never a program's title:
/// some desktops read markup in a notification's body.
fn place(sessions: &[Session], session: &SessionId, window: &WindowId) -> Option<String> {
    let n = sessions.iter().position(|s| &s.id == session)?;
    let s = &sessions[n];
    let at = s.windows.iter().position(|w| &w.id == window)?;
    let tab = s.windows[at]
        .label
        .clone()
        .unwrap_or_else(|| format!("Tab {}", at + 1));
    Some(match &s.label {
        Some(label) => format!("{label} / {tab}"),
        None if sessions.len() > 1 => format!("Session {} / {tab}", n + 1),
        None => tab,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_client_core::session::Window;
    use baud_proto::methods::session::CellSize;

    #[test]
    fn a_place_is_named_by_labels_or_the_tabs_number() {
        let window = |id: &str, label: Option<&str>| Window {
            id: id.into(),
            label: label.map(str::to_owned),
            size: CellSize { cols: 80, rows: 24 },
            focused: "a".into(),
            blocks: Vec::new(),
        };
        let mut s = Session {
            id: "s".into(),
            label: None,
            active_window: "1".into(),
            windows: vec![window("1", None), window("2", Some("tests"))],
        };
        let at = |s: &Session, w: &str| place(std::slice::from_ref(s), &"s".into(), &w.into());
        assert_eq!(at(&s, "1").as_deref(), Some("Tab 1"));
        assert_eq!(at(&s, "2").as_deref(), Some("tests"));
        let other = Session {
            id: "t".into(),
            ..s.clone()
        };
        assert_eq!(
            place(&[other, s.clone()], &"s".into(), &"1".into()).as_deref(),
            Some("Session 2 / Tab 1")
        );
        s.label = Some("api".into());
        assert_eq!(at(&s, "1").as_deref(), Some("api / Tab 1"));
        assert_eq!(at(&s, "2").as_deref(), Some("api / tests"));
        assert_eq!(at(&s, "3"), None);
    }
}
