//! The preferences: an Adwaita dialog whose choices hold at once, in every
//! window, and are kept by the settings' [`Store`]. Its page of hosts and
//! devices is in [`hosts`](crate::hosts).

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use baud_client_core::link::local::LocalDialer;
use gtk::{gio, glib, pango};

use crate::desktop;
use crate::hosts::Hosts;
use crate::settings::{Settings, Store, ThemeChoice};

/// The sizes to choose from, in points.
const SIZES: (f64, f64) = (6.0, 72.0);

/// What to call the desktop's font when it has no setting for one.
const NO_FONT: &str = "Monospace 10";

/// The dialog, about the app and the server on this computer `server`,
/// which it connects to with `dialer` for as long as it is open.
pub fn dialog(
    store: &Rc<Store>,
    interface: Option<&gio::Settings>,
    server: &str,
    dialer: LocalDialer,
) -> adw::PreferencesDialog {
    let dialog = adw::PreferencesDialog::builder()
        .title("Preferences")
        .content_width(720)
        .content_height(672)
        .build();
    let form = Form {
        store: Rc::clone(store),
        dialog: dialog.downgrade(),
    };
    dialog.add(&form.general());
    dialog.add(&form.appearance(interface));
    let hosts = Hosts::start(&dialog, server, dialer);
    dialog.add(hosts.page());
    dialog.add(&form.notifications());
    // Its connection, and a pairing open on it, end with the dialog.
    let keep = RefCell::new(Some(hosts));
    dialog.connect_closed(move |_| drop(keep.take()));
    dialog
}

/// Makes rows that change the settings.
#[derive(Clone)]
struct Form {
    store: Rc<Store>,
    dialog: glib::WeakRef<adw::PreferencesDialog>,
}

impl Form {
    fn change(&self, f: impl FnOnce(&mut Settings)) {
        if let Err(e) = self.store.change(f)
            && let Some(dialog) = self.dialog.upgrade()
        {
            toast(&dialog, &format!("Can't save your choice: {e}"));
        }
    }

    fn switch(
        &self,
        title: &str,
        subtitle: &str,
        on: bool,
        set: impl Fn(&mut Settings, bool) + 'static,
    ) -> adw::SwitchRow {
        let row = adw::SwitchRow::builder()
            .title(title)
            .subtitle(subtitle)
            .active(on)
            .build();
        let form = self.clone();
        row.connect_active_notify(move |row| form.change(|s| set(s, row.is_active())));
        row
    }

    fn general(&self) -> adw::PreferencesPage {
        let now = self.store.get();
        let page = page("General", "preferences-system-symbolic");
        let programs = group("Programs");
        programs.add(&self.switch(
            "Programs Can Copy to the Clipboard",
            "Editors and shells can copy text from any machine. They can never read the clipboard",
            now.programs_set_clipboard,
            |s, on| s.programs_set_clipboard = on,
        ));
        page.add(&programs);
        let tabs = group("Tabs and Sessions");
        tabs.add(&self.switch(
            "Ask Before Closing Several Panes",
            "Closing a tab or a session stops the programs in all of its panes",
            now.confirm_close,
            |s, on| s.confirm_close = on,
        ));
        page.add(&tabs);
        page
    }

    fn appearance(&self, interface: Option<&gio::Settings>) -> adw::PreferencesPage {
        let now = self.store.get();
        let page = page("Appearance", "applications-graphics-symbolic");

        let colors = group("Colors");
        let titles = ThemeChoice::ALL.map(ThemeChoice::title);
        let theme = adw::ComboRow::builder()
            .title("Terminal Theme")
            .subtitle("Following the desktop, Baud Night when it is dark, else Baud Day")
            .model(&gtk::StringList::new(&titles))
            .selected(place(&ThemeChoice::ALL, &now.theme))
            .build();
        let form = self.clone();
        theme.connect_selected_notify(move |row| {
            if let Some(choice) = ThemeChoice::ALL.get(row.selected() as usize) {
                form.change(|s| s.theme = *choice);
            }
        });
        colors.add(&theme);
        page.add(&colors);

        let text = group("Text");
        let desktops = desktop::monospace(interface).unwrap_or_else(|| NO_FONT.to_owned());
        let follow = adw::SwitchRow::builder()
            .title("Use the Desktop's Font")
            .subtitle(&desktops)
            .use_markup(false)
            .active(now.font.is_none())
            .build();
        let font = pango::FontDescription::from_string(now.font.as_ref().unwrap_or(&desktops));
        let picker = gtk::FontDialog::builder()
            .title("Terminal Font")
            .filter(&monospace_only())
            .build();
        // GTK has a button for this, but it loses the keyboard focus while
        // its dialog is open, and then the preferences don't hear Escape.
        let family = gtk::Button::builder()
            .label(font.family().as_deref().unwrap_or("Monospace"))
            .valign(gtk::Align::Center)
            .build();
        let family_row = adw::ActionRow::builder()
            .title("Font")
            .activatable_widget(&family)
            .build();
        family_row.add_suffix(&family);
        let size = adw::SpinRow::with_range(SIZES.0, SIZES.1, 1.0);
        size.set_title("Size");
        size.set_subtitle("In points; the desktop's text scaling applies too");
        size.set_value(points(&font));
        for row in [family_row.upcast_ref::<gtk::Widget>(), size.upcast_ref()] {
            follow
                .bind_property("active", row, "sensitive")
                .sync_create()
                .invert_boolean()
                .build();
        }
        let apply = {
            let form = self.clone();
            let (follow, family, size) = (follow.downgrade(), family.downgrade(), size.downgrade());
            move || {
                let (Some(follow), Some(family), Some(size)) =
                    (follow.upgrade(), family.upgrade(), size.upgrade())
                else {
                    return;
                };
                let family = family.label().unwrap_or_default();
                let font = (!follow.is_active()).then(|| font_name(&family, size.value()));
                form.change(|s| s.font = font);
            }
        };
        let f = apply.clone();
        follow.connect_active_notify(move |_| f());
        let f = apply.clone();
        family.connect_label_notify(move |_| f());
        family.connect_clicked(move |button| {
            let window = button.root().and_downcast::<gtk::Window>();
            let button = button.clone();
            let current = button
                .label()
                .and_then(|name| button.pango_context().font_map()?.family(&name));
            picker.choose_family(
                window.as_ref(),
                current.as_ref(),
                gio::Cancellable::NONE,
                move |chosen| {
                    // An error is the person changing their mind.
                    if let Ok(family) = chosen {
                        button.set_label(&family.name());
                    }
                },
            );
        });
        size.connect_value_notify(move |_| apply());
        text.add(&follow);
        text.add(&family_row);
        text.add(&size);
        text.add(&self.switch(
            "Ligatures",
            "Draw sequences such as -> and != as one sign, in fonts that have them",
            now.ligatures,
            |s, on| s.ligatures = on,
        ));
        page.add(&text);
        page
    }

    fn notifications(&self) -> adw::PreferencesPage {
        let now = self.store.get();
        let page = page("Notifications", "preferences-system-notifications-symbolic");
        let group = group("Programs");
        group.set_description(Some(
            "Tabs show what programs report, whatever you choose here",
        ));
        group.add(&self.switch(
            "When a Program Needs You",
            "It asks a question or for permission. At most one a minute from each session",
            now.notify_blocked,
            |s, on| s.notify_blocked = on,
        ));
        group.add(&self.switch(
            "When a Program Finishes or Fails",
            "Shown quietly",
            now.notify_finished,
            |s, on| s.notify_finished = on,
        ));
        page.add(&group);
        page
    }
}

pub fn page(title: &str, icon: &str) -> adw::PreferencesPage {
    adw::PreferencesPage::builder()
        .title(title)
        .icon_name(icon)
        .build()
}

pub fn group(title: &str) -> adw::PreferencesGroup {
    adw::PreferencesGroup::builder().title(title).build()
}

/// Shows a line of text at the foot of the dialog for a moment.
pub fn toast(dialog: &adw::PreferencesDialog, text: &str) {
    dialog.add_toast(adw::Toast::builder().title(text).use_markup(false).build());
}

/// Where `x` is in `all`, for a combo row.
fn place<T: PartialEq>(all: &[T], x: &T) -> u32 {
    all.iter().position(|a| a == x).unwrap_or(0) as u32
}

/// Offers only fonts whose characters are all one width.
fn monospace_only() -> gtk::CustomFilter {
    gtk::CustomFilter::new(|item| {
        let family = item.downcast_ref::<pango::FontFamily>().cloned();
        family
            .or_else(|| Some(item.downcast_ref::<pango::FontFace>()?.family()))
            .is_some_and(|f| f.is_monospace())
    })
}

/// A font's size, to the nearest one that can be chosen.
fn points(font: &pango::FontDescription) -> f64 {
    let size = f64::from(font.size()) / f64::from(pango::SCALE);
    if size > 0.0 && !font.is_size_absolute() {
        size.round().clamp(SIZES.0, SIZES.1)
    } else {
        10.0
    }
}

/// The setting for a family at a size. The terminal chooses the weight and
/// the slant.
fn font_name(family: &str, points: f64) -> String {
    let mut font = pango::FontDescription::new();
    font.set_family(family);
    font.set_size((points * f64::from(pango::SCALE)) as i32);
    font.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_font_is_named_by_family_and_size() {
        assert_eq!(font_name("Hack", 12.0), "Hack 12");
        // A family that ends like a style, or a size, stays one.
        for family in ["Iosevka Light", "Font 5"] {
            let name = font_name(family, 12.0);
            let font = desktop::font_from(Some(&name), 96.0);
            assert_eq!((font.families, font.size), (vec![family.into()], 16.0));
        }
    }

    #[test]
    fn sizes_fit_what_can_be_chosen() {
        let points = |name| super::points(&pango::FontDescription::from_string(name));
        assert_eq!(points("Hack 10.5"), 11.0);
        assert_eq!(points("Hack 2"), 6.0);
        assert_eq!(points("Hack"), 10.0);
        assert_eq!(points("Hack 20px"), 10.0);
    }
}
