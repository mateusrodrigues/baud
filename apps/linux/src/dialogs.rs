//! The questions the window asks.

use adw::prelude::*;
use gtk::glib;

use crate::names;

/// Asks before stopping programs. `then` runs if the person goes on.
pub fn confirm_stop(
    parent: &impl IsA<gtk::Widget>,
    heading: &str,
    body: &str,
    button: &str,
    then: impl Fn() + 'static,
) {
    let dialog = adw::AlertDialog::new(Some(heading), Some(body));
    dialog.add_responses(&[("cancel", "_Cancel"), ("close", button)]);
    dialog.set_response_appearance("close", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("close"));
    dialog.set_close_response("cancel");
    dialog.connect_response(Some("close"), move |_, _| then());
    dialog.present(Some(parent));
}

/// Asks for the name of something that is called `current`. `then` gets the
/// new one, or `None` for none, if the person changed it.
pub fn rename(
    parent: &impl IsA<gtk::Widget>,
    heading: &str,
    body: &str,
    current: Option<&str>,
    then: impl Fn(Option<String>) + 'static,
) {
    let current = current.unwrap_or_default().to_owned();
    let entry = gtk::Entry::builder()
        .text(&current)
        .activates_default(true)
        .build();
    entry.update_property(&[gtk::accessible::Property::Label("Name")]);
    let problem = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .css_classes(["caption", "error"])
        .build();
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .build();
    content.append(&entry);
    content.append(&problem);

    let dialog = adw::AlertDialog::new(Some(heading), Some(body));
    dialog.set_extra_child(Some(&content));
    dialog.add_responses(&[("cancel", "_Cancel"), ("rename", "_Rename")]);
    dialog.set_response_appearance("rename", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("rename"));
    dialog.set_close_response("cancel");
    dialog.set_focus(Some(&entry));

    let d = dialog.downgrade();
    entry.connect_changed(move |entry| {
        // A name is one word to the server: what a space is meant to do, a
        // hyphen does.
        let text = entry.text();
        if text.contains(' ') {
            let entry = entry.clone();
            // Not from within the change.
            glib::idle_add_local_once(move || {
                let at = entry.position();
                entry.set_text(&entry.text().replace(' ', "-"));
                entry.set_position(at);
            });
            return;
        }
        let why = names::label_problem(&text);
        problem.set_text(why.unwrap_or_default());
        if why.is_some() {
            entry.add_css_class("error");
        } else {
            entry.remove_css_class("error");
        }
        if let Some(d) = d.upgrade() {
            d.set_response_enabled("rename", why.is_none());
        }
    });
    dialog.connect_response(Some("rename"), move |_, _| {
        let name = entry.text();
        if name != current && names::label_problem(&name).is_none() {
            then((!name.is_empty()).then(|| name.to_string()));
        }
    });
    dialog.present(Some(parent));
}
