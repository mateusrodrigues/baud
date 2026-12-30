//! The window's actions: what they are called, their shortcuts, and the
//! menus and the shortcuts window that list them.
//!
//! App shortcuts use Ctrl+Shift, which programs in a terminal can't expect
//! to get. GTK gives a window's actions their shortcuts before the pane sees
//! the key.

use baud_proto::methods::session::Direction;
use gtk::gio;
use gtk::prelude::*;

/// Something the person can do in a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    NewTab,
    CloseTab,
    NextTab,
    PreviousTab,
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

const TABS: &[Entry] = &[
    entry(Action::NewTab, "new-tab", "New Tab", "<Ctrl><Shift>t"),
    entry(Action::CloseTab, "close-tab", "Close Tab", "<Ctrl><Shift>q"),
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
        "<Ctrl><Shift><Alt>Left",
    ),
    entry(
        Action::Resize(Direction::Right),
        "resize-right",
        "Move the Divider Right",
        "<Ctrl><Shift><Alt>Right",
    ),
    entry(
        Action::Resize(Direction::Up),
        "resize-up",
        "Move the Divider Up",
        "<Ctrl><Shift><Alt>Up",
    ),
    entry(
        Action::Resize(Direction::Down),
        "resize-down",
        "Move the Divider Down",
        "<Ctrl><Shift><Alt>Down",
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
    TABS.iter()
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

/// The menu of the header bar.
pub fn main_menu() -> gio::Menu {
    use Action::*;
    let menu = menu(&[
        &[NewTab, Split(Direction::Right), Split(Direction::Down)],
        &[ClosePane, CloseTab],
    ]);
    let app = gio::Menu::new();
    for (title, action, _) in APP {
        app.append(Some(title), Some(action));
    }
    append(&app, About);
    menu.append_section(None, &app);
    menu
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

/// The window that lists every shortcut.
pub fn shortcuts_window() -> Option<gtk::ShortcutsWindow> {
    let builder = gtk::Builder::from_string(&shortcuts_ui());
    builder.object("shortcuts")
}

fn shortcuts_ui() -> String {
    let groups = [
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
    fn menus_list_their_actions() {
        let count = |m: gio::Menu| -> Vec<i32> {
            (0..m.n_items())
                .map(|i| {
                    let section = m.item_link(i, "section").unwrap();
                    section.n_items()
                })
                .collect()
        };
        assert_eq!(count(main_menu()), [3, 2, 3]);
        assert_eq!(count(pane_menu()), [2, 2, 1]);
    }
}
