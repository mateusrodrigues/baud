//! Desktop notifications for the programs of one server, in every session
//! of it, whether or not a window shows it.
//!
//! Which changes notify is the client core's decision
//! ([`baud_client_core::status::Notifier`]). It is made once for the server
//! rather than in every window's client, or two windows would notify twice:
//! on the connection of its [`Host`](crate::host::Host).

use std::cell::RefCell;
use std::collections::HashSet;

use baud_client_core::session::Session;
use baud_client_core::status::{Notification, NotifyAction, NotifyPolicy, Urgency};
use baud_client_core::{SessionId, WindowId};
use gtk::prelude::*;
use gtk::{gio, glib};

use crate::host::ServerId;
use crate::names;
use crate::settings::Settings;

/// The app's action behind a notification, with the server, the session and
/// the block it came from.
pub const OPEN: &str = "open-pane";

pub struct Notifications {
    app: glib::WeakRef<adw::Application>,
    server: ServerId,
    /// The ones on screen, to take down when the app goes: nothing would
    /// answer them, nor take them down once they are out of date.
    shown: RefCell<HashSet<String>>,
}

impl Notifications {
    pub fn new(app: &adw::Application, server: &ServerId) -> Self {
        Self {
            app: app.downgrade(),
            server: server.clone(),
            shown: RefCell::default(),
        }
    }

    /// Shows one or takes one down. `sessions` are the server's.
    pub fn act(&self, action: NotifyAction, sessions: &[Session]) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        match action {
            NotifyAction::Show(n) => {
                let place = place(sessions, &n.record.session, &n.record.window);
                let place = on_server(place, &self.server);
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
            self.server.to_string(),
            n.record.session.to_string(),
            n.record.block.to_string(),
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

/// What notifies, as the person chose.
pub fn policy(settings: &Settings) -> NotifyPolicy {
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
        None if sessions.len() > 1 => format!("{} / {tab}", names::session(s, n)),
        None => tab,
    })
}

/// The place with the server it is on, for one that isn't this computer's.
fn on_server(place: Option<String>, server: &ServerId) -> Option<String> {
    match server {
        ServerId::Local(_) => place,
        ServerId::Paired(name) => Some(match place {
            Some(place) => format!("{place} · {name}"),
            None => name.clone(),
        }),
    }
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

        let desk = ServerId::Paired("desk".into());
        let there = |s: &Session, w: &str| on_server(at(s, w), &desk);
        assert_eq!(there(&s, "2").as_deref(), Some("api / tests · desk"));
        assert_eq!(there(&s, "3").as_deref(), Some("desk"));
        assert_eq!(on_server(at(&s, "2"), &ServerId::default()), at(&s, "2"));
    }
}
