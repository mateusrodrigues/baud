//! The session picker: a search popover over the panes, for going to a
//! session or a tab and for finding an action. What it lists is decided in
//! `search`; this is the widget.
//!
//! The keyboard stays in the search field. The arrows move the selection in
//! the list below it, which a screen reader hears as it moves.

use std::cell::RefCell;
use std::rc::Rc;

use baud_client_core::status::StatusState;
use gtk::prelude::*;
use gtk::{gdk, glib, pango};

use crate::search::{self, ActionEntry, Group, Item, Server, Target};
use crate::{badge, menus};

/// As wide as the design has it, where there is room.
const WIDTH: i32 = 600;
/// The space left around it in a narrow window.
const MARGIN: i32 = 12;
/// Between it and what is above it.
const GAP: i32 = 6;
/// The list scrolls past this height.
const LIST_HEIGHT: i32 = 420;
/// How many rows Page Up and Page Down move.
const PAGE: isize = 8;

/// The picker while it is open.
pub struct Picker {
    popover: gtk::Popover,
    entry: gtk::SearchEntry,
    list: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    /// In place of the list when nothing matches.
    nothing: gtk::Label,
    content: RefCell<Content>,
    rows: RefCell<Vec<Row>>,
}

#[derive(Default)]
struct Content {
    servers: Vec<Server>,
    actions: Vec<ActionEntry>,
}

/// What the person chose, and whether they want it in a window of its own.
pub struct Choice {
    pub target: Target,
    pub new_window: bool,
}

impl Picker {
    /// Opens it over `parent`, `top` from its top. `choose` runs once it has
    /// closed on a choice, and `closed` whenever it has.
    pub fn open(
        parent: &impl IsA<gtk::Widget>,
        top: i32,
        servers: Vec<Server>,
        actions: Vec<ActionEntry>,
        choose: impl Fn(Choice) + 'static,
        closed: impl Fn() + 'static,
    ) -> Rc<Self> {
        let entry = gtk::SearchEntry::builder()
            .placeholder_text("Search sessions, tabs and actions")
            .hexpand(true)
            // The list follows every letter: it is all here already.
            .search_delay(0)
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Browse)
            // Clicks choose; the keyboard stays in the field.
            .can_focus(false)
            .css_classes(["navigation-sidebar", "sessions"])
            .build();
        list.update_property(&[gtk::accessible::Property::Label("Results")]);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(
                LIST_HEIGHT
                    .min(parent.as_ref().height() - top - 120)
                    .max(80),
            )
            .child(&list)
            .build();
        let nothing = gtk::Label::builder()
            .css_classes(["dim-label"])
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(12)
            .margin_end(12)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .visible(false)
            .build();
        let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
        column.append(&entry);
        column.append(&scroller);
        column.append(&nothing);
        column.append(&hints());

        let popover = gtk::Popover::builder()
            .child(&column)
            .has_arrow(false)
            .position(gtk::PositionType::Bottom)
            .css_classes(["picker"])
            .width_request(WIDTH.min(parent.as_ref().width() - 2 * MARGIN))
            .build();
        popover.update_property(&[gtk::accessible::Property::Label("Go to Session")]);
        popover.set_parent(parent);
        let middle = gdk::Rectangle::new(parent.as_ref().width() / 2, top + GAP, 1, 1);
        popover.set_pointing_to(Some(&middle));

        let picker = Rc::new(Self {
            popover,
            entry,
            list,
            scroller,
            nothing,
            content: RefCell::new(Content { servers, actions }),
            rows: RefCell::default(),
        });
        picker.connect(Rc::new(choose), closed);
        picker.fill(true);
        picker.popover.popup();
        picker.entry.grab_focus();
        picker
    }

    fn connect(self: &Rc<Self>, choose: Rc<dyn Fn(Choice)>, closed: impl Fn() + 'static) {
        let w = Rc::downgrade(self);
        self.list.set_header_func(move |row, before| {
            let Some(p) = w.upgrade() else { return };
            let group = |row: &gtk::ListBoxRow| p.group(row);
            let own = group(row);
            let new = own != before.and_then(group);
            let header = own.filter(|_| new).map(|g| group_header(g.title()));
            row.set_header(header.as_ref());
        });
        let w = Rc::downgrade(self);
        self.entry.connect_changed(move |_| {
            if let Some(p) = w.upgrade() {
                p.fill(true);
            }
        });
        // Escape, which the field would otherwise keep to itself.
        let popover = self.popover.downgrade();
        self.entry.connect_stop_search(move |_| {
            if let Some(p) = popover.upgrade() {
                p.popdown();
            }
        });

        let chosen: Rc<RefCell<Option<Choice>>> = Rc::default();
        let w = Rc::downgrade(self);
        let c = Rc::clone(&chosen);
        let pick = Rc::new(move |new_window: bool| {
            let Some(p) = w.upgrade() else { return };
            let Some(target) = p.selected() else { return };
            c.replace(Some(Choice { target, new_window }));
            p.popover.popdown();
        });
        let on_click = Rc::clone(&pick);
        self.list.connect_row_activated(move |list, row| {
            list.select_row(Some(row));
            on_click(false);
        });

        let on_enter = Rc::clone(&pick);
        self.entry.connect_activate(move |_| on_enter(false));
        // After the field: its input method comes first, which has uses of
        // its own for these keys while it composes.
        let keys = gtk::EventControllerKey::new();
        let w = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(p) = w.upgrade() else {
                return glib::Propagation::Proceed;
            };
            match step(key) {
                Some(by) => p.step(by),
                // The window's shortcuts don't reach in here.
                None if is_picker_accel(key, state) => p.close(),
                None if is_enter(key) && state.contains(gdk::ModifierType::CONTROL_MASK) => {
                    pick(true);
                }
                None => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.entry.add_controller(keys);

        self.popover.connect_closed(move |popover| {
            // GTK is still closing it. What was chosen may open something
            // of its own, which has to come after.
            let popover = popover.clone();
            let choice = chosen.take();
            let choose = Rc::clone(&choose);
            closed();
            glib::idle_add_local_once(move || {
                if popover.parent().is_some() {
                    popover.unparent();
                }
                if let Some(choice) = choice {
                    choose(choice);
                }
            });
        });
    }

    pub fn close(&self) {
        self.popover.popdown();
    }

    /// Takes it away at once, before the window goes.
    pub fn remove(&self) {
        if self.popover.parent().is_some() {
            self.popover.unparent();
        }
    }

    /// The sessions, or what runs in them, changed.
    pub fn update(&self, servers: Vec<Server>) {
        if self.content.borrow().servers != servers {
            self.content.borrow_mut().servers = servers;
            self.fill(false);
        }
    }

    /// Lists what matches. Rows that stay are changed in place: a spinner
    /// goes on turning, and what is under the pointer stays there.
    ///
    /// What the person `typed` starts at the best match. A change that comes
    /// from the server leaves the selection on its row and the list where it
    /// was scrolled to.
    fn fill(&self, typed: bool) {
        let query = self.entry.text();
        let items = {
            let c = self.content.borrow();
            search::search(&query, &c.servers, &c.actions)
        };
        let before = self.selected().filter(|_| !typed);
        let scrolled = self.scroller.vadjustment().value();

        let same = {
            let rows = self.rows.borrow();
            rows.len() == items.len()
                && rows.iter().zip(&items).all(|(r, i)| {
                    let item = r.item.borrow();
                    item.group == i.group && item.target.is_same(&i.target)
                })
        };
        if same {
            for (row, item) in self.rows.borrow().iter().zip(&items) {
                row.show(item);
            }
        } else {
            // Emptied first: removing rows moves the selection.
            self.rows.take();
            self.list.remove_all();
            let rows: Vec<Row> = items.iter().map(Row::new).collect();
            let widgets: Vec<gtk::ListBoxRow> = rows.iter().map(|r| r.row.clone()).collect();
            // Before the list has them: it asks which group they are in.
            self.rows.replace(rows);
            for w in &widgets {
                self.list.append(w);
            }
        }
        self.scroller.set_visible(!items.is_empty());
        self.nothing.set_visible(items.is_empty());
        if items.is_empty() {
            let text = match query.trim() {
                "" => "There are no sessions".to_owned(),
                q => format!("Nothing matches “{q}”"),
            };
            self.nothing.set_text(&text);
        }

        let at = before.and_then(|t| items.iter().position(|i| i.target.is_same(&t)));
        match at {
            Some(_) if same => {}
            Some(at) => {
                self.select(at);
                let scroller = self.scroller.downgrade();
                // Rows that are new have no place yet.
                glib::idle_add_local_once(move || {
                    if let Some(s) = scroller.upgrade() {
                        s.vadjustment().set_value(scrolled);
                    }
                });
            }
            None => self.go_to(search::first(&query, &items)),
        }
    }

    fn group(&self, row: &gtk::ListBoxRow) -> Option<Group> {
        let rows = self.rows.borrow();
        let group = rows.iter().find(|r| &r.row == row)?.item.borrow().group;
        Some(group)
    }

    fn selected(&self) -> Option<Target> {
        let at = self.list.selected_row()?.index();
        let rows = self.rows.borrow();
        let row = rows.get(usize::try_from(at).ok()?)?;
        Some(row.item.borrow().target.clone())
    }

    /// Moves the selection. One row on from the last is the first; more at
    /// a time stop at the ends.
    fn step(&self, by: isize) {
        let len = self.rows.borrow().len();
        if len == 0 {
            return;
        }
        let at = self.list.selected_row().map_or(0, |r| r.index() as isize);
        let last = len as isize - 1;
        let to = match by {
            1 | -1 => (at + by).rem_euclid(len as isize),
            _ => (at + by).clamp(0, last),
        };
        self.go_to(to as usize);
        if let Some(row) = self.rows.borrow().get(to as usize) {
            // The focus doesn't move, so nothing else would say it.
            self.entry.announce(
                &row.item.borrow().words(),
                gtk::AccessibleAnnouncementPriority::Medium,
            );
        }
    }

    fn select(&self, at: usize) -> Option<gtk::ListBoxRow> {
        let row = self.rows.borrow().get(at)?.row.clone();
        self.list.select_row(Some(&row));
        Some(row)
    }

    /// Selects a row and brings it into view.
    fn go_to(&self, at: usize) {
        let Some(row) = self.select(at) else { return };
        // Rows that are new have no place yet.
        let scroller = self.scroller.downgrade();
        let list = self.list.downgrade();
        glib::idle_add_local_once(move || {
            if let (Some(scroller), Some(list)) = (scroller.upgrade(), list.upgrade()) {
                scroll_to(&scroller, &list, &row, at == 0);
            }
        });
    }
}

/// Which way, and how far, a key moves the selection.
fn step(key: gdk::Key) -> Option<isize> {
    match key {
        gdk::Key::Down | gdk::Key::KP_Down => Some(1),
        gdk::Key::Up | gdk::Key::KP_Up => Some(-1),
        gdk::Key::Page_Down | gdk::Key::KP_Page_Down => Some(PAGE),
        gdk::Key::Page_Up | gdk::Key::KP_Page_Up => Some(-PAGE),
        _ => None,
    }
}

fn is_enter(key: gdk::Key) -> bool {
    matches!(
        key,
        gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter
    )
}

fn is_picker_accel(key: gdk::Key, state: gdk::ModifierType) -> bool {
    let held = state & gtk::accelerator_get_default_mod_mask();
    gtk::accelerator_parse(menus::PICKER_ACCEL) == Some((key.to_lower(), held))
}

/// Brings a row into view, and for the first one the title above it.
fn scroll_to(
    scroller: &gtk::ScrolledWindow,
    list: &gtk::ListBox,
    row: &gtk::ListBoxRow,
    first: bool,
) {
    let adjustment = scroller.vadjustment();
    if first {
        return adjustment.set_value(0.0);
    }
    // It may have gone since.
    let Some(place) = row.parent().and_then(|_| row.compute_bounds(list)) else {
        return;
    };
    let (top, bottom) = (f64::from(place.y()), f64::from(place.y() + place.height()));
    adjustment.clamp_page(top, bottom);
}

fn group_header(title: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .css_classes(["caption-heading", "dim-label"])
        .margin_top(9)
        .margin_bottom(3)
        .margin_start(12)
        .build()
}

/// The line under the list that says what the keys do.
fn hints() -> gtk::Box {
    let line = gtk::Box::builder()
        .spacing(18)
        .margin_start(6)
        .margin_end(6)
        .css_classes(["dim-label", "caption"])
        // The keys work without being told, and the rows are read out.
        .accessible_role(gtk::AccessibleRole::Presentation)
        .build();
    for (key, does) in [
        ("↑↓", "Move"),
        ("Enter", "Open"),
        ("Ctrl+Enter", "Open in New Window"),
    ] {
        let hint = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let key = gtk::Label::builder().label(key).css_classes(["key"]);
        hint.append(&key.build());
        hint.append(&gtk::Label::new(Some(does)));
        line.append(&hint);
    }
    line
}

/// A row, which keeps its place while what it says changes.
struct Row {
    row: gtk::ListBoxRow,
    icon: gtk::Image,
    spinner: gtk::Spinner,
    name: gtk::Label,
    detail: gtk::Label,
    shortcut: gtk::Label,
    item: RefCell<Item>,
}

impl Row {
    fn new(item: &Item) -> Self {
        let text = |classes: &[&str]| {
            gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(classes.to_vec())
                .build()
        };
        let icon = gtk::Image::new();
        let spinner = gtk::Spinner::new();
        let name = text(&[]);
        let detail = text(&["dim-label", "caption"]);
        detail.set_hexpand(true);
        let shortcut = text(&["dim-label", "caption"]);
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 9);
        line.append(&icon);
        line.append(&spinner);
        line.append(&name);
        line.append(&detail);
        line.append(&shortcut);
        let row = gtk::ListBoxRow::builder().child(&line).build();
        let this = Self {
            row,
            icon,
            spinner,
            name,
            detail,
            shortcut,
            item: RefCell::new(item.clone()),
        };
        this.show(item);
        this
    }

    fn show(&self, item: &Item) {
        let working = item.state == Some(StatusState::Working);
        self.spinner.set_visible(working);
        self.spinner.set_spinning(working);
        self.icon.set_visible(!working);
        let icon = item.icon.or_else(|| badge::icon(item.state?));
        self.icon
            .set_icon_name(Some(icon.unwrap_or("baud-idle-symbolic")));
        // As text, never markup: programs wrote some of it.
        self.name.set_text(&item.name);
        self.detail.set_text(&item.detail);
        let end = match item.current {
            true => "This window",
            false => &item.shortcut,
        };
        self.shortcut.set_text(end);
        if item.state == Some(StatusState::Blocked) {
            self.row.add_css_class("blocked");
        } else {
            self.row.remove_css_class("blocked");
        }
        self.row
            .update_property(&[gtk::accessible::Property::Label(&item.words())]);
        self.item.replace(item.clone());
    }
}
