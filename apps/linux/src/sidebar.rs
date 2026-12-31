//! The sidebar: the sessions of each host, with what their programs report
//! (the design system's SessionRow, in the platform's list).
//!
//! It shows what it is given ([`Sidebar::update`]) and says what the person
//! does in it ([`SidebarEvent`]).

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use baud_client_core::SessionId;
use baud_client_core::connection::ConnectionState;
use baud_client_core::session::Session;
use baud_client_core::status::{StatusState, Summary, sanitize, state_label};
use gtk::{gdk, gio, glib, graphene, pango};

use crate::badge::Badge;
use crate::host::ServerId;
use crate::{menus, names};

/// How high a host's name is, in logical pixels, with the button after it.
const HEADING: i32 = 24;

/// The longest reason for having no connection, in characters.
const MAX_REASON: usize = 300;

/// A session of a server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub server: ServerId,
    pub session: SessionId,
}

/// What the person asked for in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarEvent {
    /// Show the session in this window.
    Go(Place),
    /// Show it in a window of its own.
    OpenWindow(Place),
    Rename(Place),
    Close(Place),
    /// Make one on this server and show it.
    New(ServerId),
    /// Back to the terminal.
    Leave,
}

/// An item of a session's menu: its action, its title and what it asks for.
type MenuItem = (&'static str, &'static str, fn(Place) -> SidebarEvent);

/// A host and its sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub server: ServerId,
    /// What the person calls the host.
    pub name: String,
    /// Said after the name while it isn't connected.
    pub away: Option<&'static str>,
    /// Why it isn't, if that is known.
    pub why: Option<String>,
    pub rows: Vec<Row>,
}

/// What a session's row shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub session: SessionId,
    pub name: String,
    /// What it is doing: what its program says, else the title of the tab
    /// on screen.
    caption: String,
    badge: Badge,
    /// At the end of the row, in a word or two.
    note: Option<String>,
}

impl Group {
    pub fn new(
        server: &ServerId,
        name: String,
        connection: &ConnectionState,
        sessions: &[Session],
        status: &[Option<Summary>],
    ) -> Self {
        let rows = sessions
            .iter()
            .enumerate()
            .map(|(i, s)| Row::new(s, i, status.get(i).and_then(Option::as_ref)))
            .collect();
        Self {
            server: server.clone(),
            name,
            away: match connection {
                ConnectionState::Connected => None,
                ConnectionState::Connecting => Some("connecting…"),
                ConnectionState::Reconnecting { .. } => Some("reconnecting…"),
                ConnectionState::Offline { .. } => Some("offline"),
            },
            why: match connection {
                ConnectionState::Reconnecting { reason }
                | ConnectionState::Offline { reason, .. } => Some(sanitize(reason, MAX_REASON)),
                _ => None,
            },
            rows,
        }
    }
}

impl Row {
    /// The row of the session that is `at` (from 0) in its server's order.
    fn new(session: &Session, at: usize, status: Option<&Summary>) -> Self {
        let status = status.filter(|s| s.state != StatusState::Idle);
        let badge = Badge::new(status);
        let tabs = session.windows.len();
        let note = match status.map(|s| s.state) {
            Some(s @ (StatusState::Blocked | StatusState::Error)) => Some(state_label(s).into()),
            _ => badge
                .progress
                .map(|p| format!("{p}%"))
                .or_else(|| (tabs > 1).then(|| format!("{tabs} tabs"))),
        };
        let shown = session
            .windows
            .iter()
            .find(|w| w.id == session.active_window);
        Self {
            session: session.id.clone(),
            name: names::session(session, at),
            caption: status
                .and_then(|s| s.caption.clone())
                .or_else(|| shown.map(names::window))
                .unwrap_or_default(),
            badge,
            note,
        }
    }

    /// Whether a program in it waits for the person.
    pub fn needs_you(&self) -> bool {
        self.badge.attention
    }

    /// The row in words, for whoever can't see it.
    fn words(&self) -> String {
        let mut words = vec![self.name.as_str()];
        words.extend(self.badge.words.first().map(String::as_str));
        words.push(&self.caption);
        words.join(", ")
    }

    fn tooltip(&self) -> String {
        let mut lines = vec![self.name.as_str(), &self.caption];
        lines.extend(self.badge.words.first().map(String::as_str));
        lines.join("\n")
    }
}

pub struct Sidebar {
    page: adw::ToolbarView,
    /// The hosts, under each other.
    hosts: gtk::Box,
    groups: RefCell<Vec<GroupView>>,
    /// The session the window shows, or is about to.
    current: RefCell<Option<Place>>,
    on_event: Box<dyn Fn(SidebarEvent)>,
}

struct GroupView {
    shown: RefCell<Group>,
    widget: gtk::Box,
    heading: gtk::Box,
    name: gtk::Label,
    away: gtk::Label,
    /// Makes a session there. With one host the button over the sidebar
    /// does.
    new: gtk::Button,
    list: gtk::ListBox,
    rows: Vec<RowView>,
}

struct RowView {
    shown: Row,
    widget: gtk::ListBoxRow,
    status: gtk::Stack,
    icon: gtk::Image,
    spinner: gtk::Spinner,
    name: gtk::Label,
    caption: gtk::Label,
    note: gtk::Label,
}

impl Sidebar {
    pub fn new(on_event: impl Fn(SidebarEvent) + 'static) -> Rc<Self> {
        let header = adw::HeaderBar::builder()
            .title_widget(&adw::WindowTitle::new("Sessions", ""))
            .build();
        header.pack_start(&menus::button(
            "list-add-symbolic",
            menus::Action::NewSession,
        ));
        header.pack_end(&menus::button(
            "system-search-symbolic",
            menus::Action::GoToSession,
        ));
        let hosts = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["sessions"])
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&hosts)
            .build();
        let page = adw::ToolbarView::builder().content(&scroller).build();
        page.add_top_bar(&header);
        let this = Rc::new(Self {
            page,
            hosts,
            groups: RefCell::default(),
            current: RefCell::default(),
            on_event: Box::new(on_event),
        });
        this.connect_keys();
        this
    }

    pub fn widget(&self) -> &adw::ToolbarView {
        &self.page
    }

    /// Whether the keyboard is in it.
    pub fn has_focus(&self) -> bool {
        self.page.focus_child().is_some()
    }

    /// Puts the keyboard on the session on screen, or on the first.
    pub fn focus(&self) {
        let groups = self.groups.borrow();
        let row = groups
            .iter()
            .find_map(|g| g.list.selected_row())
            .or_else(|| groups.iter().find_map(|g| g.list.row_at_index(0)));
        drop(groups);
        if let Some(row) = row {
            row.grab_focus();
        }
    }

    /// Shows these hosts, with `current` as the session on screen.
    pub fn update(self: &Rc<Self>, hosts: Vec<Group>, current: Option<Place>) {
        let moved = self.current.replace(current.clone()) != current;
        let several = hosts.len() > 1;
        {
            let mut groups = self.groups.borrow_mut();
            groups.retain(|g| {
                let kept = hosts.iter().any(|h| h.server == g.shown.borrow().server);
                if !kept {
                    self.hosts.remove(&g.widget);
                }
                kept
            });
            for (i, host) in hosts.into_iter().enumerate() {
                let at = groups
                    .iter()
                    .position(|g| g.shown.borrow().server == host.server);
                let mut group = match at {
                    Some(at) => groups.remove(at),
                    None => self.add_group(&host),
                };
                let before = i.checked_sub(1).map(|b| groups[b].widget.clone());
                self.hosts
                    .reorder_child_after(&group.widget, before.as_ref());
                group.update(host, several);
                groups.insert(i, group);
            }
        }
        // Someone going through the list with the keyboard is left where
        // they are.
        if moved || !self.has_focus() {
            self.select_current();
        }
    }

    /// Marks the session on screen.
    fn select_current(&self) {
        let current = self.current.borrow();
        for g in self.groups.borrow().iter() {
            let row = current
                .as_ref()
                .filter(|c| c.server == g.shown.borrow().server)
                .and_then(|c| g.rows.iter().find(|r| r.shown.session == c.session));
            g.list.select_row(row.map(|r| &r.widget));
        }
    }

    fn add_group(self: &Rc<Self>, host: &Group) -> GroupView {
        let name = label(&["caption-heading", "dim-label"]);
        let away = label(&["caption", "dim-label"]);
        let heading = gtk::Box::builder()
            .spacing(6)
            // As high with the button as without.
            .height_request(HEADING)
            .margin_top(8)
            .margin_start(16)
            .margin_end(12)
            .build();
        let new = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .css_classes(["flat", "new-session"])
            .focus_on_click(false)
            .hexpand(true)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Center)
            .build();
        let (sidebar, server) = (Rc::downgrade(self), host.server.clone());
        new.connect_clicked(move |_| {
            if let Some(s) = sidebar.upgrade() {
                (s.on_event)(SidebarEvent::New(server.clone()));
            }
        });
        heading.append(&name);
        heading.append(&away);
        heading.append(&new);
        let list = gtk::ListBox::builder()
            .css_classes(["navigation-sidebar"])
            .build();
        list.update_relation(&[gtk::accessible::Relation::LabelledBy(&[name.upcast_ref()])]);
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&heading);
        widget.append(&list);
        self.hosts.append(&widget);

        let sidebar = Rc::downgrade(self);
        list.connect_row_activated(move |_, row| {
            if let Some(s) = sidebar.upgrade()
                && let Some(place) = s.place(row)
            {
                (s.on_event)(SidebarEvent::Go(place));
            }
        });
        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_SECONDARY)
            .build();
        let sidebar = Rc::downgrade(self);
        click.connect_pressed(move |g, _, x, y| {
            g.set_state(gtk::EventSequenceState::Claimed);
            menu_at(&sidebar, g, x, y);
        });
        list.add_controller(click);
        let press = gtk::GestureLongPress::builder().touch_only(true).build();
        let sidebar = Rc::downgrade(self);
        press.connect_pressed(move |g, x, y| {
            g.set_state(gtk::EventSequenceState::Claimed);
            menu_at(&sidebar, g, x, y);
        });
        list.add_controller(press);

        GroupView {
            shown: RefCell::new(Group {
                rows: Vec::new(),
                ..host.clone()
            }),
            widget,
            heading,
            name,
            away,
            new,
            list,
            rows: Vec::new(),
        }
    }

    /// The session of a row.
    fn place(&self, row: &gtk::ListBoxRow) -> Option<Place> {
        self.groups.borrow().iter().find_map(|g| {
            let row = g.rows.iter().find(|r| &r.widget == row)?;
            Some(Place {
                server: g.shown.borrow().server.clone(),
                session: row.shown.session.clone(),
            })
        })
    }

    fn connect_keys(self: &Rc<Self>) {
        let keys = gtk::EventControllerKey::new();
        let sidebar = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(s) = sidebar.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let focused = s
                .page
                .root()
                .and_then(|r| r.focus())
                .and_downcast::<gtk::ListBoxRow>();
            let place = focused.as_ref().and_then(|r| s.place(r));
            let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
            match (key, focused, place) {
                (gdk::Key::Escape, _, _) => {
                    (s.on_event)(SidebarEvent::Leave);
                    // Over the panes, the sidebar also goes.
                    return glib::Propagation::Proceed;
                }
                (gdk::Key::F2, _, Some(place)) => (s.on_event)(SidebarEvent::Rename(place)),
                (gdk::Key::Menu, Some(row), Some(place)) => s.menu(&row, place, None),
                (gdk::Key::F10, Some(row), Some(place)) if shift => s.menu(&row, place, None),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.page.add_controller(keys);
        // Back to showing where the window is.
        let focus = gtk::EventControllerFocus::new();
        let sidebar = Rc::downgrade(self);
        focus.connect_leave(move |_| {
            if let Some(s) = sidebar.upgrade() {
                s.select_current();
            }
        });
        self.page.add_controller(focus);
    }

    /// Shows the menu of a session: at a point in its row, or under it.
    fn menu(self: &Rc<Self>, row: &gtk::ListBoxRow, place: Place, at: Option<(f64, f64)>) {
        let (x, y) = at.unwrap_or((24.0, f64::from(row.height())));
        let Some(point) = row.compute_point(&self.hosts, &graphene::Point::new(x as f32, y as f32))
        else {
            return;
        };
        let actions = gio::SimpleActionGroup::new();
        let menu = gio::Menu::new();
        let sections: [&[MenuItem]; 2] = [
            &[
                (
                    "open-window",
                    "Open in New Window",
                    SidebarEvent::OpenWindow,
                ),
                ("rename", "Rename…", SidebarEvent::Rename),
            ],
            &[("close", "Close Session", SidebarEvent::Close)],
        ];
        for items in sections {
            let section = gio::Menu::new();
            for &(name, title, event) in items {
                section.append(Some(title), Some(&format!("row.{name}")));
                let action = gio::SimpleAction::new(name, None);
                let (sidebar, place) = (Rc::downgrade(self), place.clone());
                action.connect_activate(move |_, _| {
                    if let Some(s) = sidebar.upgrade() {
                        (s.on_event)(event(place.clone()));
                    }
                });
                actions.add_action(&action);
            }
            menu.append_section(None, &section);
        }
        // Rows come and go; what holds them stays.
        self.hosts.insert_action_group("row", Some(&actions));
        let menu = menus::popup(
            &self.hosts,
            &menu,
            f64::from(point.x()),
            f64::from(point.y()),
        );
        // A person who has the pointer has the keyboard in the terminal,
        // and GTK would leave it here.
        if at.is_some() {
            let sidebar = Rc::downgrade(self);
            menu.connect_closed(move |_| {
                let sidebar = sidebar.clone();
                glib::idle_add_local_once(move || {
                    if let Some(s) = sidebar.upgrade() {
                        (s.on_event)(SidebarEvent::Leave);
                    }
                });
            });
        }
    }
}

/// A line of text that is cut where the room ends.
fn label(classes: &[&str]) -> gtk::Label {
    let label = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    label.set_css_classes(classes);
    label
}

/// Shows the menu of the row that is there in the list.
fn menu_at(
    sidebar: &std::rc::Weak<Sidebar>,
    gesture: &impl IsA<gtk::EventController>,
    x: f64,
    y: f64,
) {
    let list = gesture.widget().and_downcast::<gtk::ListBox>();
    if let (Some(s), Some(list)) = (sidebar.upgrade(), list)
        && let Some(row) = list.row_at_y(y as i32)
        && let Some(place) = s.place(&row)
        && let Some(p) = list.compute_point(&row, &graphene::Point::new(x as f32, y as f32))
    {
        s.menu(&row, place, Some((f64::from(p.x()), f64::from(p.y()))));
    }
}

impl GroupView {
    /// `several` hosts are listed.
    fn update(&mut self, host: Group, several: bool) {
        self.name.set_text(&host.name);
        self.heading.set_tooltip_text(host.why.as_deref());
        self.new.set_visible(several && host.away.is_none());
        let new = format!("New Session on {}", host.name);
        self.new.set_tooltip_text(Some(&new));
        self.new
            .update_property(&[gtk::accessible::Property::Label(&new)]);
        self.away.set_text(host.away.unwrap_or_default());
        self.away.set_visible(host.away.is_some());
        let list = &self.list;
        self.rows.retain(|r| {
            let kept = host.rows.iter().any(|h| h.session == r.shown.session);
            if !kept {
                list.remove(&r.widget);
            }
            kept
        });
        for (i, row) in host.rows.iter().enumerate() {
            match self
                .rows
                .iter()
                .position(|r| r.shown.session == row.session)
            {
                Some(at) if at == i => {}
                Some(at) => {
                    let view = self.rows.remove(at);
                    list.remove(&view.widget);
                    list.insert(&view.widget, i as i32);
                    self.rows.insert(i, view);
                }
                None => {
                    let view = RowView::new(row);
                    list.insert(&view.widget, i as i32);
                    self.rows.insert(i, view);
                }
            }
            self.rows[i].update(row);
        }
        self.shown.replace(host);
    }
}

impl RowView {
    fn new(row: &Row) -> Self {
        let icon = gtk::Image::new();
        let spinner = gtk::Spinner::new();
        let status = gtk::Stack::builder().valign(gtk::Align::Center).build();
        status.add_child(&icon);
        status.add_child(&spinner);
        let name = label(&["session-name"]);
        let caption = label(&["caption", "dim-label"]);
        let text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        text.append(&name);
        text.append(&caption);
        let note = gtk::Label::builder()
            .css_classes(["caption", "numeric", "session-note"])
            .build();
        let content = gtk::Box::builder()
            .spacing(10)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        content.append(&status);
        content.append(&text);
        content.append(&note);
        let widget = gtk::ListBoxRow::builder().child(&content).build();
        let view = Self {
            shown: row.clone(),
            widget,
            status,
            icon,
            spinner,
            name,
            caption,
            note,
        };
        view.show(row);
        view
    }

    fn update(&mut self, row: &Row) {
        if &self.shown != row {
            self.show(row);
            self.shown = row.clone();
        }
    }

    fn show(&self, row: &Row) {
        self.spinner.set_spinning(row.badge.working);
        if row.badge.working {
            self.status.set_visible_child(&self.spinner);
        } else {
            let icon = row.badge.icon.unwrap_or("baud-idle-symbolic");
            self.icon.set_icon_name(Some(icon));
            self.status.set_visible_child(&self.icon);
        }
        self.name.set_text(&row.name);
        self.caption.set_text(&row.caption);
        self.note.set_text(row.note.as_deref().unwrap_or_default());
        self.note.set_visible(row.note.is_some());
        if row.needs_you() {
            self.note.add_css_class("needs-you");
        } else {
            self.note.remove_css_class("needs-you");
        }
        self.widget.set_tooltip_text(Some(&row.tooltip()));
        self.widget
            .update_property(&[gtk::accessible::Property::Label(&row.words())]);
    }
}

/// The session `by` places along from `from`, around the ends.
pub fn session_along(sessions: &[Session], from: &SessionId, by: isize) -> Option<SessionId> {
    let at = sessions.iter().position(|s| &s.id == from)?;
    let to = (at as isize + by).rem_euclid(sessions.len() as isize);
    Some(sessions[to as usize].id.clone())
}

/// The session a window goes to when the one it shows, which was `at` in
/// the list, has closed: the one that took its place, or else the nearest
/// before it, that no other window shows.
pub fn session_after(
    sessions: &[Session],
    closed: &SessionId,
    at: usize,
    elsewhere: &[SessionId],
) -> Option<SessionId> {
    let rest: Vec<&SessionId> = sessions
        .iter()
        .map(|s| &s.id)
        .filter(|id| *id != closed)
        .collect();
    let (before, after) = rest.split_at(at.min(rest.len()));
    after
        .iter()
        .chain(before.iter().rev())
        .find(|id| !elsewhere.contains(id))
        .map(|id| (*id).clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::tests::a_session;
    use baud_client_core::status::IdPath;

    fn summary(state: StatusState) -> Summary {
        Summary {
            state,
            block: "a".into(),
            id: IdPath::root(),
            app: Some("codex".into()),
            kind: None,
            progress: None,
            caption: Some("Run the tests".into()),
            blocked_blocks: usize::from(state == StatusState::Blocked),
        }
    }

    #[test]
    fn a_row_says_what_the_session_is_doing() {
        let s = a_session("s", Some("api"), &["vim", "logs", "sh"]);
        let row = Row::new(&s, 0, None);
        assert_eq!((row.name.as_str(), row.caption.as_str()), ("api", "vim"));
        assert_eq!(row.note.as_deref(), Some("3 tabs"));
        assert_eq!(row.words(), "api, vim");

        let mut working = summary(StatusState::Working);
        let row = Row::new(&s, 0, Some(&working));
        assert_eq!(row.caption, "Run the tests");
        assert_eq!(row.note.as_deref(), Some("3 tabs"));
        working.progress = Some(62);
        let row = Row::new(&s, 0, Some(&working));
        assert_eq!(row.note.as_deref(), Some("62%"));

        let row = Row::new(&s, 0, Some(&summary(StatusState::Blocked)));
        assert!(row.needs_you());
        assert_eq!(row.note.as_deref(), Some("needs you"));
        assert_eq!(row.words(), "api, codex, needs you, Run the tests");
    }

    #[test]
    fn an_idle_program_says_no_more_than_none() {
        let s = a_session("s", None, &["vim"]);
        let row = Row::new(&s, 1, Some(&summary(StatusState::Idle)));
        assert_eq!(row, Row::new(&s, 1, None));
        assert_eq!(row.name, "Session 2");
        assert_eq!(row.note, None);
    }

    #[test]
    fn a_closed_session_makes_way_for_its_neighbour() {
        let all = ["a", "b", "c"].map(|id| a_session(id, None, &["x"]));
        let after = |closed: &str, at, elsewhere: &[&str]| {
            let elsewhere: Vec<SessionId> = elsewhere.iter().map(|s| (*s).into()).collect();
            session_after(&all, &closed.into(), at, &elsewhere).map(|s| s.to_string())
        };
        // Whether the list still has it or not.
        assert_eq!(after("b", 1, &[]).as_deref(), Some("c"));
        assert_eq!(after("gone", 1, &[]).as_deref(), Some("b"));
        assert_eq!(after("c", 2, &[]).as_deref(), Some("b"));
        assert_eq!(after("gone", 3, &[]).as_deref(), Some("c"));
        // Another window has it.
        assert_eq!(after("b", 1, &["c"]).as_deref(), Some("a"));
        assert_eq!(after("b", 1, &["a", "c"]), None);
        assert_eq!(session_after(&[], &"a".into(), 0, &[]), None);
    }

    #[test]
    fn sessions_go_around() {
        let all = ["a", "b", "c"].map(|id| a_session(id, None, &["x"]));
        assert_eq!(session_along(&all, &"c".into(), 1), Some("a".into()));
        assert_eq!(session_along(&all, &"a".into(), -1), Some("c".into()));
        assert_eq!(session_along(&all, &"x".into(), 1), None);
    }
}
