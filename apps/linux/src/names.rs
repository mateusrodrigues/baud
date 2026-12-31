//! What sessions, windows and panes are called on screen.

use baud_client_core::session::{Block, Session, Window};
use baud_client_core::status::sanitize;

/// The longest name shown, in characters.
const MAX: usize = 200;

/// The app window's title, which the desktop shows: the program's title,
/// else the block's or the session's label.
pub fn title(session: Option<&Session>, block: Option<&Block>) -> String {
    first(
        [
            block.and_then(|b| b.title.as_deref()),
            block.and_then(|b| b.label.as_deref()),
            session.and_then(|s| s.label.as_deref()),
        ],
        "Baud",
    )
}

/// The title in the window's header bar: the session's label, else the
/// program's title, else the session's number (`at`, as in [`session`]).
pub fn heading(session: &Session, at: usize, block: Option<&Block>) -> String {
    first(
        [
            session.label.as_deref(),
            block.and_then(|b| b.title.as_deref()),
            block.and_then(|b| b.label.as_deref()),
        ],
        &self::session(session, at),
    )
}

/// A tab's title: the label a person gave it, else what its focused pane
/// is called.
pub fn window(window: &Window) -> String {
    let block = window.blocks.iter().find(|b| b.id == window.focused);
    first(
        [
            window.label.as_deref(),
            block.and_then(|b| b.title.as_deref()),
            block.and_then(|b| b.label.as_deref()),
        ],
        "Terminal",
    )
}

/// What a pane is called to those who can't see where it is: its
/// program's title, else its label.
pub fn pane(block: &Block) -> String {
    let names = [block.title.as_deref(), block.label.as_deref(), None];
    first(names, "Terminal")
}

/// A session's name in lists and notifications: its label, else its number
/// in the server's order, `at` counting from 0.
pub fn session(session: &Session, at: usize) -> String {
    match &session.label {
        Some(label) => sanitize(label, MAX),
        None => format!("Session {}", at + 1),
    }
}

/// The first of these names that says something, safe to show: a program
/// can put anything in its title.
fn first(names: [Option<&str>; 3], otherwise: &str) -> String {
    names
        .into_iter()
        .flatten()
        .find(|t| !t.trim().is_empty())
        .map_or_else(|| otherwise.to_owned(), |t| sanitize(t, MAX))
}

/// What is wrong with a label a person typed, in words for them, or `None`
/// for one the server takes.
pub fn label_problem(label: &str) -> Option<&'static str> {
    let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if !label.chars().all(fits) {
        Some("Use letters, digits, “-”, “_” and “.”")
    } else if label.starts_with(['-', '.']) {
        Some("Start with a letter, a digit or “_”")
    } else if !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit()) {
        Some("Use more than digits: a number is a position")
    } else if label.len() > 64 {
        Some("Use at most 64 characters")
    } else {
        None
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use baud_proto::methods::session::{CellArea, CellSize};

    pub fn a_block(id: &str, title: Option<&str>) -> Block {
        Block {
            id: id.into(),
            label: None,
            area: CellArea {
                col: 0,
                row: 0,
                cols: 80,
                rows: 24,
            },
            running: true,
            title: title.map(str::to_owned),
            cwd: None,
        }
    }

    pub fn a_window(id: &str, blocks: Vec<Block>) -> Window {
        Window {
            id: id.into(),
            label: None,
            size: CellSize { cols: 80, rows: 24 },
            focused: blocks[0].id.clone(),
            blocks,
        }
    }

    /// With a window of one pane for each of `titles`, on the first.
    pub fn a_session(id: &str, label: Option<&str>, titles: &[&str]) -> Session {
        let windows: Vec<Window> = titles
            .iter()
            .enumerate()
            .map(|(i, t)| a_window(&format!("{id}{i}"), vec![a_block("a", Some(t))]))
            .collect();
        Session {
            id: id.into(),
            label: label.map(str::to_owned),
            active_window: windows[0].id.clone(),
            windows,
        }
    }

    #[test]
    fn titles_are_shown_safely() {
        let mut w = a_window("1", vec![a_block("a", Some("vim \u{202e}x"))]);
        assert_eq!(window(&w), "vim <U+202E>x");
        assert_eq!(title(None, w.blocks.first()), "vim <U+202E>x");
        w.label = Some("logs".into());
        assert_eq!(window(&w), "logs");
        let w = a_window("1", vec![a_block("a", Some("  "))]);
        assert_eq!(window(&w), "Terminal");
        assert_eq!(title(None, None), "Baud");
    }

    #[test]
    fn a_session_is_its_label_or_else_its_number() {
        let s = a_session("s", Some("api"), &["vim"]);
        let block = s.windows[0].blocks.first();
        assert_eq!(session(&s, 1), "api");
        assert_eq!(heading(&s, 1, block), "api");
        assert_eq!(title(Some(&s), block), "vim");
        let s = Session { label: None, ..s };
        assert_eq!(session(&s, 1), "Session 2");
        assert_eq!(heading(&s, 1, s.windows[0].blocks.first()), "vim");
        assert_eq!(heading(&s, 1, None), "Session 2");
    }

    #[test]
    fn labels_the_server_would_refuse_are_told_apart() {
        for ok in ["", "api", "_x", "3d", "v1.2-rc_1"] {
            assert_eq!(label_problem(ok), None, "{ok}");
        }
        let long = "x".repeat(65);
        for bad in ["a b", "é", "-x", ".x", "12", &long] {
            assert!(label_problem(bad).is_some(), "{bad}");
        }
    }
}
