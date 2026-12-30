//! The window's actions: what they are called, their shortcuts, and the
//! menus and the shortcuts window that list them.
//!
//! App shortcuts use Ctrl+Shift, which programs in a terminal can't expect
//! to get. GTK gives a window's actions their shortcuts before the pane sees
//! the key. The desktop comes before both, and GNOME has some of its own with
//! Ctrl+Shift: Ctrl+Shift+Alt with an arrow moves the window to another
//! workspace, and with R records the screen.

use baud_proto::methods::session::Direction;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use crate::search::ActionEntry;

/// Something the person can do in a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    GoToSession,
    NewSession,
    CloseSession,
    RenameSession,
    NextSession,
    PreviousSession,
    ToggleSidebar,
    FocusSidebar,
    NewTab,
    CloseTab,
    RenameTab,
    NextTab,
    PreviousTab,
    MoveTabLeft,
    MoveTabRight,
    Split(Direction),
    ClosePane,
    Focus(Direction),
    Resize(Direction),
    Copy,
    Paste,
    /// Try to connect at once, rather than when it is next due.
    Retry,
    About,
}

/// An action, its name, title and shortcut.
pub struct Entry {
    pub action: Action,
    pub name: &'static str,
    title: &'static str,
    accel: &'static str,
}

const fn entry(
    action: Action,
    name: &'static str,
    title: &'static str,
    accel: &'static str,
) -> Entry {
    Entry {
        action,
        name,
        title,
        accel,
    }
}

/// Opens the session picker, and closes it again.
pub const PICKER_ACCEL: &str = "<Ctrl><Shift>k";

/// Those that a tab has too are the tab's with Alt, but for renaming.
const SESSIONS: &[Entry] = &[
    entry(
        Action::GoToSession,
        "go-to-session",
        "Go to Session…",
        PICKER_ACCEL,
    ),
    entry(
        Action::NewSession,
        "new-session",
        "New Session",
        "<Ctrl><Shift>n",
    ),
    entry(
        Action::CloseSession,
        "close-session",
        "Close Session",
        "<Ctrl><Shift><Alt>q",
    ),
    entry(
        Action::RenameSession,
        "rename-session",
        "Rename Session…",
        "<Ctrl><Shift><Alt>n",
    ),
    entry(
        Action::NextSession,
        "next-session",
        "Next Session",
        "<Ctrl><Shift><Alt>Page_Down",
    ),
    entry(
        Action::PreviousSession,
        "previous-session",
        "Previous Session",
        "<Ctrl><Shift><Alt>Page_Up",
    ),
    entry(
        Action::ToggleSidebar,
        "toggle-sidebar",
        "Show or Hide the Sidebar",
        "<Ctrl><Shift>b",
    ),
    entry(
        Action::FocusSidebar,
        "focus-sidebar",
        "Go to the Sidebar",
        "<Ctrl><Shift>l",
    ),
];

/// Moving one is going along with Super, as it is for a divider.
const TABS: &[Entry] = &[
    entry(Action::NewTab, "new-tab", "New Tab", "<Ctrl><Shift>t"),
    entry(Action::CloseTab, "close-tab", "Close Tab", "<Ctrl><Shift>q"),
    entry(
        Action::RenameTab,
        "rename-tab",
        "Rename Tab…",
        "<Ctrl><Shift>F2",
    ),
    entry(
        Action::NextTab,
        "next-tab",
        "Next Tab",
        "<Ctrl><Shift>Page_Down",
    ),
    entry(
        Action::PreviousTab,
        "previous-tab",
        "Previous Tab",
        "<Ctrl><Shift>Page_Up",
    ),
    entry(
        Action::MoveTabLeft,
        "move-tab-left",
        "Move Tab Left",
        "<Ctrl><Shift><Super>Page_Up",
    ),
    entry(
        Action::MoveTabRight,
        "move-tab-right",
        "Move Tab Right",
        "<Ctrl><Shift><Super>Page_Down",
    ),
];

const PANES: &[Entry] = &[
    entry(
        Action::Split(Direction::Right),
        "split-right",
        "Split Right",
        "<Ctrl><Shift>o",
    ),
    entry(
        Action::Split(Direction::Down),
        "split-down",
        "Split Down",
        "<Ctrl><Shift>e",
    ),
    entry(
        Action::ClosePane,
        "close-pane",
        "Close Pane",
        "<Ctrl><Shift>w",
    ),
    entry(
        Action::Focus(Direction::Left),
        "focus-left",
        "Go to the Pane on the Left",
        "<Ctrl><Shift>Left",
    ),
    entry(
        Action::Focus(Direction::Right),
        "focus-right",
        "Go to the Pane on the Right",
        "<Ctrl><Shift>Right",
    ),
    entry(
        Action::Focus(Direction::Up),
        "focus-up",
        "Go to the Pane Above",
        "<Ctrl><Shift>Up",
    ),
    entry(
        Action::Focus(Direction::Down),
        "focus-down",
        "Go to the Pane Below",
        "<Ctrl><Shift>Down",
    ),
    entry(
        Action::Resize(Direction::Left),
        "resize-left",
        "Move the Divider Left",
        "<Ctrl><Shift><Super>Left",
    ),
    entry(
        Action::Resize(Direction::Right),
        "resize-right",
        "Move the Divider Right",
        "<Ctrl><Shift><Super>Right",
    ),
    entry(
        Action::Resize(Direction::Up),
        "resize-up",
        "Move the Divider Up",
        "<Ctrl><Shift><Super>Up",
    ),
    entry(
        Action::Resize(Direction::Down),
        "resize-down",
        "Move the Divider Down",
        "<Ctrl><Shift><Super>Down",
    ),
];

const TEXT: &[Entry] = &[
    entry(Action::Copy, "copy", "Copy", "<Ctrl><Shift>c"),
    entry(Action::Paste, "paste", "Paste", "<Ctrl><Shift>v"),
];

const CONNECTION: &[Entry] = &[entry(Action::Retry, "retry", "Retry Now", "<Ctrl><Shift>r")];

const ABOUT: Entry = entry(Action::About, "about", "About Baud", "");

/// The app's action that opens the preferences.
pub const PREFERENCES: &str = "preferences";

const COMMA: &str = "<Ctrl><Shift>comma";

/// What the comma's key types with Shift, which is what GTK compares: `<`
/// on some layouts, `;` on most others.
const SHIFTED_COMMA: [&str; 2] = ["<Ctrl><Shift>less", "<Ctrl><Shift>semicolon"];

/// The app's own: a title, an action and a shortcut. GTK gives the window
/// that lists the shortcuts its action.
const APP: &[(&str, &str, &str)] = &[
    ("Preferences", "app.preferences", COMMA),
    (
        "Keyboard Shortcuts",
        "win.show-help-overlay",
        "<Ctrl><Shift>question",
    ),
];

/// Shortcuts that aren't actions: the pane has them.
const PANE_KEYS: &[(&str, &str)] = &[
    ("Scroll Back", "<Shift>Page_Up"),
    ("Scroll Forward", "<Shift>Page_Down"),
];

pub fn entries() -> impl Iterator<Item = &'static Entry> {
    SESSIONS
        .iter()
        .chain(TABS)
        .chain(PANES)
        .chain(TEXT)
        .chain(CONNECTION)
        .chain(std::iter::once(&ABOUT))
}

/// Gives the actions their shortcuts, in every window of the app.
pub fn set_shortcuts(app: &impl IsA<gtk::Application>) {
    for e in entries().filter(|e| !e.accel.is_empty()) {
        app.set_accels_for_action(&format!("win.{}", e.name), &[e.accel]);
    }
    for (_, action, accel) in APP {
        let mut accels = vec![*accel];
        if *accel == COMMA {
            accels.extend(SHIFTED_COMMA);
        }
        app.set_accels_for_action(action, &accels);
    }
}

/// The actions the session picker offers: all of them but itself.
pub fn searchable() -> Vec<ActionEntry> {
    use Action::*;
    let shortcut = |accel: &str| {
        gtk::accelerator_parse(accel)
            .map(|(key, modifiers)| gtk::accelerator_get_label(key, modifiers).to_string())
            .unwrap_or_default()
    };
    let mut all: Vec<ActionEntry> = entries()
        .filter(|e| e.action != GoToSession)
        .map(|e| ActionEntry {
            name: format!("win.{}", e.name),
            title: e.title.to_owned(),
            icon: match e.action {
                NewSession => "list-add-symbolic",
                NewTab => "tab-new-symbolic",
                Split(_) => "view-dual-symbolic",
                _ => "system-run-symbolic",
            },
            shortcut: shortcut(e.accel),
            common: matches!(e.action, NewSession | NewTab | Split(_)),
        })
        .collect();
    all.extend(APP.iter().map(|(title, action, accel)| ActionEntry {
        name: (*action).to_owned(),
        title: (*title).to_owned(),
        icon: "system-run-symbolic",
        shortcut: shortcut(accel),
        common: false,
    }));
    all
}

/// The menu of the header bar.
pub fn main_menu() -> gio::Menu {
    use Action::*;
    let menu = menu(&[
        &[
            NewSession,
            NewTab,
            Split(Direction::Right),
            Split(Direction::Down),
        ],
        &[GoToSession, RenameTab, RenameSession],
        &[ClosePane, CloseTab, CloseSession],
    ]);
    let app = gio::Menu::new();
    for (title, action, _) in APP {
        app.append(Some(title), Some(action));
    }
    append(&app, About);
    menu.append_section(None, &app);
    menu
}

/// The menu a right click on a tab shows. Its actions are for that tab
/// while it is open.
pub fn tab_menu() -> gio::Menu {
    use Action::*;
    menu(&[&[MoveTabLeft, MoveTabRight], &[RenameTab], &[CloseTab]])
}

/// The menu a right click on a pane shows.
pub fn pane_menu() -> gio::Menu {
    use Action::*;
    menu(&[
        &[Copy, Paste],
        &[Split(Direction::Right), Split(Direction::Down)],
        &[ClosePane],
    ])
}

fn menu(sections: &[&[Action]]) -> gio::Menu {
    let menu = gio::Menu::new();
    for actions in sections {
        let section = gio::Menu::new();
        for a in *actions {
            append(&section, *a);
        }
        menu.append_section(None, &section);
    }
    menu
}

fn append(menu: &gio::Menu, action: Action) {
    if let Some(e) = entries().find(|e| e.action == action) {
        menu.append(Some(e.title), Some(&format!("win.{}", e.name)));
    }
}

/// A button for an action, in a header bar.
pub fn button(icon: &str, action: Action) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name(icon)
        // The keyboard stays with the pane.
        .focus_on_click(false)
        .build();
    if let Some(e) = entries().find(|e| e.action == action) {
        button.set_tooltip_text(Some(e.title));
        button.set_action_name(Some(&format!("win.{}", e.name)));
    }
    button
}

/// Shows a menu at a point in a widget.
pub fn popup(widget: &impl IsA<gtk::Widget>, menu: &gio::Menu, x: f64, y: f64) -> gtk::PopoverMenu {
    let menu = gtk::PopoverMenu::from_model(Some(menu));
    menu.set_parent(widget);
    menu.set_has_arrow(false);
    menu.set_halign(gtk::Align::Start);
    menu.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    // Once the chosen item's action has run: it is found through the menu.
    menu.connect_closed(|m| {
        let m = m.clone();
        glib::idle_add_local_once(move || remove(&m));
    });
    // GTK adds the lines between sections when it is next idle, and doesn't
    // make a menu on screen larger for them.
    let shown = menu.clone();
    glib::idle_add_local_full(glib::Priority::LOW, move || {
        // The widget may have gone since.
        if shown.parent().is_some_and(|p| p.is_mapped()) {
            shown.popup();
        } else {
            remove(&shown);
        }
        glib::ControlFlow::Break
    });
    menu
}

/// Takes a menu off its widget, unless the widget went first.
fn remove(menu: &gtk::PopoverMenu) {
    if menu.parent().is_some() {
        menu.unparent();
    }
}

/// The window that lists every shortcut.
pub fn shortcuts_window() -> Option<gtk::ShortcutsWindow> {
    let builder = gtk::Builder::from_string(&shortcuts_ui());
    builder.object("shortcuts")
}

fn shortcuts_ui() -> String {
    let groups = [
        ("Sessions", SESSIONS),
        ("Tabs", TABS),
        ("Panes", PANES),
        ("Text", TEXT),
        ("Connection", CONNECTION),
    ];
    let mut ui = String::from(
        "<interface><object class=\"GtkShortcutsWindow\" id=\"shortcuts\">\
         <property name=\"modal\">1</property><child>\
         <object class=\"GtkShortcutsSection\"><property name=\"section-name\">all</property>",
    );
    let shortcut = |ui: &mut String, title: &str, accel: &str| {
        let accel = accel.replace('<', "&lt;").replace('>', "&gt;");
        ui.push_str(&format!(
            "<child><object class=\"GtkShortcutsShortcut\">\
             <property name=\"title\">{title}</property>\
             <property name=\"accelerator\">{accel}</property></object></child>"
        ));
    };
    for (title, entries) in groups {
        ui.push_str(&format!(
            "<child><object class=\"GtkShortcutsGroup\"><property name=\"title\">{title}</property>"
        ));
        for e in entries {
            shortcut(&mut ui, e.title, e.accel);
        }
        if title == "Text" {
            for (title, accel) in PANE_KEYS {
                shortcut(&mut ui, title, accel);
            }
        }
        ui.push_str("</object></child>");
    }
    ui.push_str(
        "<child><object class=\"GtkShortcutsGroup\"><property name=\"title\">App</property>",
    );
    for (title, _, accel) in APP {
        shortcut(&mut ui, title, accel);
    }
    ui.push_str("</object></child></object></child></object></interface>");
    ui
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_shortcut_is_for_the_app_and_its_own() {
        let mut seen = HashSet::new();
        for e in entries().filter(|e| e.action != Action::About) {
            assert!(e.accel.starts_with("<Ctrl><Shift>"), "{}", e.name);
            assert!(seen.insert(e.accel), "{}", e.name);
        }
        for (title, _, accel) in APP {
            assert!(accel.starts_with("<Ctrl><Shift>"), "{title}");
            assert!(seen.insert(accel), "{title}");
        }
        let names: HashSet<_> = entries().map(|e| e.name).collect();
        assert_eq!(names.len(), entries().count());
    }

    #[test]
    fn no_shortcut_is_one_gnome_takes() {
        // The defaults with Ctrl+Shift in GNOME 46's schemas.
        let theirs = ["Left", "Right", "Up", "Down", "r", "Tab", "Escape"];
        for key in theirs {
            let accel = format!("<Ctrl><Shift><Alt>{key}");
            assert!(entries().all(|e| e.accel != accel), "{accel}");
        }
    }

    #[test]
    fn menus_list_their_actions() {
        let count = |m: gio::Menu| -> Vec<i32> {
            (0..m.n_items())
                .map(|i| {
                    let section = m.item_link(i, "section").unwrap();
                    section.n_items()
                })
                .collect()
        };
        assert_eq!(count(main_menu()), [4, 3, 3, 3]);
        assert_eq!(count(tab_menu()), [2, 1, 1]);
        assert_eq!(count(pane_menu()), [2, 2, 1]);
    }
}
