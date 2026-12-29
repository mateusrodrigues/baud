//! What a tab shows of the program status in it, after the design system's
//! StatusIndicator: an icon before the title, and the progress after it.

use baud_client_core::status::{StatusState, Summary};
use gtk::{gio, glib};

/// How a tab looks for the program status in its window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Badge {
    /// From the app's own icons (`data/icons`).
    pub icon: Option<&'static str>,
    /// The platform's spinner in place of the icon.
    pub working: bool,
    /// The one state that asks for the person.
    pub attention: bool,
    /// Percent.
    pub progress: Option<u8>,
    /// The state in words, for the tooltip and whoever can't see the icon:
    /// "codex, needs you", and what about.
    pub words: Vec<String>,
}

/// The app's icon for a state, for those that have one: work shows the
/// platform's spinner.
pub fn icon(state: StatusState) -> Option<&'static str> {
    match state {
        StatusState::Blocked => Some("baud-blocked-symbolic"),
        StatusState::Error => Some("baud-error-symbolic"),
        StatusState::Done => Some("baud-done-symbolic"),
        StatusState::Working | StatusState::Idle => None,
    }
}

impl Badge {
    pub fn new(summary: Option<&Summary>) -> Self {
        // An idle program says no more than none.
        let Some(s) = summary.filter(|s| s.state != StatusState::Idle) else {
            return Self::default();
        };
        let mut state = s.accessible_label();
        if s.blocked_blocks > 1 {
            state.push_str(&format!(" ({} panes)", s.blocked_blocks));
        }
        Self {
            icon: icon(s.state),
            working: s.state == StatusState::Working,
            attention: s.state == StatusState::Blocked,
            progress: s.progress.filter(|_| s.state == StatusState::Working),
            words: std::iter::once(state).chain(s.caption.clone()).collect(),
        }
    }

    /// The tab's title: "tests · 62%".
    pub fn title(&self, name: &str) -> String {
        match self.progress {
            Some(p) => format!("{name} · {p}%"),
            None => name.to_owned(),
        }
    }

    /// The tab's tooltip, as Pango markup: programs wrote parts of it.
    pub fn tooltip(&self, name: &str) -> String {
        std::iter::once(name)
            .chain(self.words.iter().map(String::as_str))
            .map(|line| glib::markup_escape_text(line).to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Puts it on a tab called `name`.
    pub fn show(&self, tab: &adw::TabPage, name: &str) {
        tab.set_title(&self.title(name));
        tab.set_tooltip(&self.tooltip(name));
        tab.set_icon(self.icon.map(gio::ThemedIcon::new).as_ref());
        tab.set_loading(self.working);
        // The tab on screen has it.
        tab.set_needs_attention(self.attention && !tab.is_selected());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_client_core::status::IdPath;

    fn summary(state: StatusState) -> Summary {
        Summary {
            state,
            block: "a".into(),
            id: IdPath::root(),
            app: Some("codex".into()),
            kind: None,
            progress: None,
            caption: None,
            blocked_blocks: usize::from(state == StatusState::Blocked),
        }
    }

    #[test]
    fn only_a_blocked_program_asks_for_attention() {
        use StatusState::*;
        for state in [Idle, Working, Done, Error, Blocked] {
            let b = Badge::new(Some(&summary(state)));
            assert_eq!(b.attention, state == Blocked, "{state:?}");
            assert_eq!(b.working, state == Working, "{state:?}");
            let shows = b.working || b.icon.is_some();
            assert_eq!(shows, state != Idle, "{state:?}");
        }
        assert_eq!(Badge::new(None), Badge::default());
        assert_eq!(
            Badge::new(Some(&summary(Idle))).tooltip("vim"),
            "vim",
            "nothing to add"
        );
    }

    #[test]
    fn progress_follows_the_title() {
        let mut s = summary(StatusState::Working);
        s.progress = Some(62);
        assert_eq!(Badge::new(Some(&s)).title("tests"), "tests · 62%");
        // Work that stopped to ask isn't shown as going on.
        s.state = StatusState::Blocked;
        assert_eq!(Badge::new(Some(&s)).title("tests"), "tests");
    }

    #[test]
    fn the_tooltip_says_it_in_words_and_escapes_them() {
        let mut s = summary(StatusState::Blocked);
        s.caption = Some("Apply <b>3</b> changes?".into());
        s.blocked_blocks = 2;
        assert_eq!(
            Badge::new(Some(&s)).tooltip("a&b"),
            "a&amp;b\ncodex, needs you (2 panes)\nApply &lt;b&gt;3&lt;/b&gt; changes?"
        );
    }
}
