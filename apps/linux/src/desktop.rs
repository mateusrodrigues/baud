//! What the desktop says about how the app should look: its monospace font
//! and whether it prefers dark.

use baud_render::{FontConfig, Theme};
use gtk::{gio, pango, prelude::*};

use crate::settings::{Settings, ThemeChoice};

const INTERFACE_SCHEMA: &str = "org.gnome.desktop.interface";
const MONOSPACE_KEY: &str = "monospace-font-name";

/// Points per inch.
const POINTS: f64 = 72.0;

/// GNOME's interface settings, when the schema is installed (it isn't
/// outside GNOME, or in a bare container).
pub fn interface_settings() -> Option<gio::Settings> {
    let source = gio::SettingsSchemaSource::default()?;
    source.lookup(INTERFACE_SCHEMA, true)?;
    Some(gio::Settings::new(INTERFACE_SCHEMA))
}

/// Calls `f` when the desktop's monospace font changes.
pub fn on_font_changed(settings: &gio::Settings, f: impl Fn(&gio::Settings) + 'static) {
    settings.connect_changed(Some(MONOSPACE_KEY), move |s, _| f(s));
}

/// The screen's resolution for text, in dots per inch: GTK's Xft DPI, which
/// carries GNOME's text scaling factor; 96 when unset.
pub fn text_dpi() -> f64 {
    let dpi = gtk::Settings::default().map_or(-1, |s| s.gtk_xft_dpi());
    if dpi > 0 {
        f64::from(dpi) / 1024.0
    } else {
        96.0
    }
}

/// The name of the desktop's monospace font setting ("Source Code Pro 11"),
/// if it has one.
pub fn monospace(interface: Option<&gio::Settings>) -> Option<String> {
    let name = interface?.string(MONOSPACE_KEY).to_string();
    (!name.trim().is_empty()).then_some(name)
}

/// The font to draw panes in, at a scale factor of 1: the one the person
/// chose, else the desktop's monospace font setting (the plan's choice for
/// Linux), or the renderer's default.
pub fn font(interface: Option<&gio::Settings>, chosen: &Settings) -> FontConfig {
    let name = chosen.font.clone().or_else(|| monospace(interface));
    FontConfig {
        ligatures: chosen.ligatures,
        ..font_from(name.as_deref(), text_dpi())
    }
}

/// The font a Pango font name (`"Source Code Pro 11"`) asks for, at `dpi`.
pub fn font_from(name: Option<&str>, dpi: f64) -> FontConfig {
    let mut config = FontConfig::default();
    let Some(name) = name.filter(|n| !n.trim().is_empty()) else {
        return config;
    };
    let desc = pango::FontDescription::from_string(name);
    if let Some(family) = desc.family() {
        // Pango names a list: "Fira Code, Monospace". Generic names are
        // fontconfig aliases, which the renderer falls back to anyway.
        config.families = family
            .split(',')
            .map(str::trim)
            .filter(|f| !f.is_empty() && !is_generic(f))
            .map(str::to_owned)
            .collect();
    }
    let size = f64::from(desc.size()) / f64::from(pango::SCALE);
    if size > 0.0 {
        let px = if desc.is_size_absolute() {
            size
        } else {
            size * dpi / POINTS
        };
        config.size = px.clamp(4.0, 200.0) as f32;
    }
    config
}

fn is_generic(family: &str) -> bool {
    ["monospace", "mono", "sans", "sans-serif", "serif"]
        .iter()
        .any(|g| family.eq_ignore_ascii_case(g))
}

/// The terminal theme: for the desktop's style, Baud Night when it prefers
/// dark and Baud Day otherwise.
pub fn theme(choice: ThemeChoice, dark: bool) -> Theme {
    let night = match choice {
        ThemeChoice::Desktop => dark,
        ThemeChoice::Night => true,
        ThemeChoice::Day => false,
    };
    if night {
        Theme::baud_night()
    } else {
        Theme::baud_day()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_become_logical_pixels() {
        let f = font_from(Some("Source Code Pro 12"), 96.0);
        assert_eq!(f.families, ["Source Code Pro"]);
        assert_eq!(f.size, 16.0);
        // GNOME's large text doubles the DPI GTK reports.
        assert_eq!(font_from(Some("Source Code Pro 12"), 192.0).size, 32.0);
    }

    #[test]
    fn generic_families_fall_back_to_the_system_font() {
        let f = font_from(Some("Monospace 11"), 96.0);
        assert!(f.families.is_empty());
        assert!((f.size - 14.666_667).abs() < 0.001);
        let f = font_from(Some("Fira Code, Monospace 10"), 96.0);
        assert_eq!(f.families, ["Fira Code"]);
    }

    #[test]
    fn a_chosen_theme_stays_whatever_the_desktop_does() {
        let (night, day) = (Theme::baud_night(), Theme::baud_day());
        assert_eq!(theme(ThemeChoice::Desktop, true), night);
        assert_eq!(theme(ThemeChoice::Desktop, false), day);
        assert_eq!(theme(ThemeChoice::Night, false), night);
        assert_eq!(theme(ThemeChoice::Day, true), day);
    }

    #[test]
    fn no_setting_keeps_the_default() {
        assert_eq!(font_from(None, 96.0), FontConfig::default());
        assert_eq!(font_from(Some(""), 96.0), FontConfig::default());
        // A name without a size keeps the default size.
        assert_eq!(
            font_from(Some("Iosevka"), 96.0).size,
            FontConfig::default().size
        );
    }
}
