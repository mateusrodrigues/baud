//! What the person chose in the app, kept in `$XDG_CONFIG_HOME/baud/gtk.ini`
//! until there are preferences to do it properly.

use std::path::{Path, PathBuf};

use gtk::glib;

const NOTIFICATIONS: &str = "notifications";
const FINISHED: &str = "finished";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// Notify quietly when a program finishes or fails, as well as when
    /// one is blocked.
    pub notify_finished: bool,
}

pub fn path() -> PathBuf {
    glib::user_config_dir().join("baud").join("gtk.ini")
}

impl Settings {
    /// Reads them; what isn't there, or can't be read, is the default.
    pub fn load(path: &Path) -> Self {
        let file = glib::KeyFile::new();
        let _ = file.load_from_file(path, glib::KeyFileFlags::NONE);
        Self {
            notify_finished: file.boolean(NOTIFICATIONS, FINISHED).unwrap_or(false),
        }
    }

    /// Writes them, keeping whatever else the file says.
    pub fn save(self, path: &Path) -> Result<(), String> {
        let file = glib::KeyFile::new();
        let _ = file.load_from_file(path, glib::KeyFileFlags::KEEP_COMMENTS);
        file.set_boolean(NOTIFICATIONS, FINISHED, self.notify_finished);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        file.save_to_file(path).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_are_kept_and_the_rest_of_the_file_with_them() {
        let dir = std::env::temp_dir().join(format!("baud-gtk-settings-{}", std::process::id()));
        let path = dir.join("baud/gtk.ini");
        assert_eq!(Settings::load(&path), Settings::default());
        let on = Settings {
            notify_finished: true,
        };
        on.save(&path).unwrap();
        assert_eq!(Settings::load(&path), on);

        std::fs::write(&path, "[other]\nkey=1\n").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        on.save(&path).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("key=1"));
        assert_eq!(Settings::load(&path), on);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
