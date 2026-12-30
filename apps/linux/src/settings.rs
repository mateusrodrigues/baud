//! What the person chose in the preferences, kept in
//! `$XDG_CONFIG_HOME/baud/gtk.ini` and shared by the app's windows.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use gtk::glib;

const GENERAL: &str = "general";
const CLIPBOARD: &str = "programs-set-clipboard";
const CONFIRM: &str = "confirm-close";
const APPEARANCE: &str = "appearance";
const THEME: &str = "theme";
const FONT: &str = "font";
const LIGATURES: &str = "ligatures";
const NOTIFICATIONS: &str = "notifications";
const BLOCKED: &str = "blocked";
const FINISHED: &str = "finished";
const WINDOW: &str = "window";
const SIDEBAR: &str = "sidebar";

/// The terminal theme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeChoice {
    /// Baud Night when the desktop is dark, else Baud Day.
    #[default]
    Desktop,
    Night,
    Day,
}

impl ThemeChoice {
    pub const ALL: [Self; 3] = [Self::Desktop, Self::Night, Self::Day];

    fn name(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Night => "baud-night",
            Self::Day => "baud-day",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Desktop => "Follow the Desktop",
            Self::Night => "Baud Night",
            Self::Day => "Baud Day",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Programs may write to the clipboard (OSC 52).
    pub programs_set_clipboard: bool,
    /// Ask before closing a tab or a session that has several panes.
    pub confirm_close: bool,
    pub theme: ThemeChoice,
    /// The panes' font as Pango names it ("Hack 12"); `None` is the
    /// desktop's monospace font.
    pub font: Option<String>,
    pub ligatures: bool,
    /// Notify when a program is blocked on the person.
    pub notify_blocked: bool,
    /// Notify quietly when a program finishes or fails.
    pub notify_finished: bool,
    /// Windows wide enough for it open with the sidebar.
    pub sidebar: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            programs_set_clipboard: true,
            confirm_close: true,
            theme: ThemeChoice::default(),
            font: None,
            ligatures: true,
            notify_blocked: true,
            notify_finished: false,
            sidebar: true,
        }
    }
}

pub fn path() -> PathBuf {
    glib::user_config_dir().join("baud").join("gtk.ini")
}

impl Settings {
    /// Reads them; what isn't there, or can't be read, is the default.
    pub fn load(path: &Path) -> Self {
        let file = glib::KeyFile::new();
        let _ = file.load_from_file(path, glib::KeyFileFlags::NONE);
        let default = Self::default();
        let on = |group, key, otherwise| file.boolean(group, key).unwrap_or(otherwise);
        let text = |key| file.string(APPEARANCE, key).ok();
        let theme = text(THEME);
        Self {
            programs_set_clipboard: on(GENERAL, CLIPBOARD, default.programs_set_clipboard),
            confirm_close: on(GENERAL, CONFIRM, default.confirm_close),
            theme: ThemeChoice::ALL
                .into_iter()
                .find(|t| theme.as_deref() == Some(t.name()))
                .unwrap_or_default(),
            font: text(FONT).filter(|f| !f.trim().is_empty()).map(Into::into),
            ligatures: on(APPEARANCE, LIGATURES, default.ligatures),
            notify_blocked: on(NOTIFICATIONS, BLOCKED, default.notify_blocked),
            notify_finished: on(NOTIFICATIONS, FINISHED, default.notify_finished),
            sidebar: on(WINDOW, SIDEBAR, default.sidebar),
        }
    }

    /// Writes them, keeping whatever else the file says.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let file = glib::KeyFile::new();
        let _ = file.load_from_file(path, glib::KeyFileFlags::KEEP_COMMENTS);
        file.set_boolean(GENERAL, CLIPBOARD, self.programs_set_clipboard);
        file.set_boolean(GENERAL, CONFIRM, self.confirm_close);
        file.set_string(APPEARANCE, THEME, self.theme.name());
        match &self.font {
            Some(font) => file.set_string(APPEARANCE, FONT, font),
            // Fails if it isn't there, which is as well.
            None => drop(file.remove_key(APPEARANCE, FONT)),
        }
        file.set_boolean(APPEARANCE, LIGATURES, self.ligatures);
        file.set_boolean(NOTIFICATIONS, BLOCKED, self.notify_blocked);
        file.set_boolean(NOTIFICATIONS, FINISHED, self.notify_finished);
        file.set_boolean(WINDOW, SIDEBAR, self.sidebar);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        file.save_to_file(path).map_err(|e| e.to_string())
    }
}

type Changed = Box<dyn Fn(&Settings, &Settings)>;

/// The settings in use, and the file they are kept in.
pub struct Store {
    path: PathBuf,
    now: RefCell<Settings>,
    changed: RefCell<Option<Changed>>,
}

impl Store {
    pub fn open(path: PathBuf) -> Self {
        Self {
            now: RefCell::new(Settings::load(&path)),
            path,
            changed: RefCell::default(),
        }
    }

    pub fn get(&self) -> Settings {
        self.now.borrow().clone()
    }

    /// Calls `f` with the settings before and after each change.
    pub fn connect_changed(&self, f: impl Fn(&Settings, &Settings) + 'static) {
        self.changed.replace(Some(Box::new(f)));
    }

    /// Makes a change, which holds at once, and keeps it for next time:
    /// the error says why that failed.
    pub fn change(&self, f: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let old = self.get();
        let mut new = old.clone();
        f(&mut new);
        if new == old {
            return Ok(());
        }
        self.now.replace(new.clone());
        if let Some(changed) = self.changed.borrow().as_ref() {
            changed(&old, &new);
        }
        new.save(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let name = format!("baud-gtk-{name}-{}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }

        fn file(&self) -> PathBuf {
            self.0.join("baud/gtk.ini")
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Nothing at its default.
    fn other() -> Settings {
        Settings {
            programs_set_clipboard: false,
            confirm_close: false,
            theme: ThemeChoice::Day,
            font: Some("Hack 12".into()),
            ligatures: false,
            notify_blocked: false,
            notify_finished: true,
            sidebar: false,
        }
    }

    #[test]
    fn choices_are_kept_and_the_rest_of_the_file_with_them() {
        let dir = Dir::new("settings");
        let path = dir.file();
        assert_eq!(Settings::load(&path), Settings::default());
        other().save(&path).unwrap();
        assert_eq!(Settings::load(&path), other());

        std::fs::write(&path, "[other]\nkey=1\n").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        other().save(&path).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("key=1"));
        assert_eq!(Settings::load(&path), other());
        // Back to the desktop's font.
        Settings::default().save(&path).unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
    }

    #[test]
    fn a_file_of_before_or_with_nonsense_still_counts_for_the_rest() {
        let dir = Dir::new("settings-old");
        let path = dir.file();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = "[notifications]\nfinished=true\n[appearance]\ntheme=pink\nfont=\n";
        std::fs::write(&path, text).unwrap();
        let expected = Settings {
            notify_finished: true,
            ..Settings::default()
        };
        assert_eq!(Settings::load(&path), expected);
    }

    #[test]
    fn a_change_is_told_once_and_holds_even_if_it_cant_be_kept() {
        let dir = Dir::new("settings-store");
        let store = Store::open(dir.file());
        let told = Rc::new(RefCell::new(Vec::new()));
        let t = Rc::clone(&told);
        store.connect_changed(move |old, new| {
            t.borrow_mut().push((old.ligatures, new.ligatures));
        });
        store.change(|s| s.ligatures = false).unwrap();
        store.change(|s| s.ligatures = false).unwrap();
        assert_eq!(*told.borrow(), [(true, false)]);
        assert!(!Settings::load(&dir.file()).ligatures);

        // A folder in the file's place.
        std::fs::remove_file(dir.file()).unwrap();
        std::fs::create_dir(dir.file()).unwrap();
        assert!(store.change(|s| s.ligatures = true).is_err());
        assert!(store.get().ligatures);
    }
}
