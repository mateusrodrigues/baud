//! The server's sessions, windows and blocks, as this client last heard.
//!
//! The server lists them whole (`session.list`) and then says what changes
//! (`events.event`). An event that only sets something (a title, a label)
//! is applied as it comes. One that changes what there is or how it is laid
//! out names the objects but not the new layout, so it makes the model
//! *stale* instead: [`SessionModel::apply`] says so, and the
//! [`Engine`](crate::engine::Engine) lists again.

use std::collections::HashMap;

use baud_proto::methods::events::Event;
use baud_proto::methods::session::{CellArea, CellSize, SessionInfo};

use crate::ids::{BlockId, SessionId, WindowId};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    pub label: Option<String>,
    pub active_window: WindowId,
    /// In order.
    pub windows: Vec<Window>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub id: WindowId,
    pub label: Option<String>,
    /// The size its blocks are laid out in.
    pub size: CellSize,
    pub focused: BlockId,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub id: BlockId,
    pub label: Option<String>,
    /// Where it is in the window, in cells.
    pub area: CellArea,
    /// Whether it has a program: a block restored after a server restart
    /// may not.
    pub running: bool,
    /// The title its program set, as it set it: a shell sanitizes it before
    /// showing it ([`crate::status::sanitize`]). Known only for one set
    /// while this client was connected: the server reports changes, not
    /// what the title is.
    pub title: Option<String>,
    /// The directory its program reported, with the same limit.
    pub cwd: Option<String>,
}

/// What an event did to the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Nothing in it changed.
    None,
    /// It changed, and is up to date.
    Updated,
    /// It is out of date: list the sessions again.
    Stale,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Extra {
    title: Option<String>,
    cwd: Option<String>,
}

/// Every session this client can see.
#[derive(Clone, Debug, Default)]
pub struct SessionModel {
    sessions: Vec<Session>,
    /// What only events tell, kept across lists. May name a block the
    /// model doesn't have yet: its event can come before the list that has
    /// it.
    extra: HashMap<BlockId, Extra>,
}

impl SessionModel {
    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    pub fn session(&self, id: &SessionId) -> Option<&Session> {
        self.sessions.iter().find(|s| &s.id == id)
    }

    /// Every block, with where it is.
    pub fn blocks(&self) -> impl Iterator<Item = (&Session, &Window, &Block)> {
        self.sessions.iter().flat_map(|s| {
            s.windows
                .iter()
                .flat_map(move |w| w.blocks.iter().map(move |b| (s, w, b)))
        })
    }

    pub fn block(&self, id: &BlockId) -> Option<(&Session, &Window, &Block)> {
        self.blocks().find(|(_, _, b)| &b.id == id)
    }

    /// Replaces the sessions with a `session.list` answer. `current` says
    /// no event since the call made it out of date already: only then does
    /// a block missing from it no longer exist. Returns whether anything
    /// changed.
    pub fn replace(&mut self, list: Vec<SessionInfo>, current: bool) -> bool {
        let new: Vec<Session> = list.into_iter().map(|s| self.session_from(s)).collect();
        let changed = new != self.sessions;
        self.sessions = new;
        if current {
            let blocks: std::collections::HashSet<&BlockId> = self
                .sessions
                .iter()
                .flat_map(|s| &s.windows)
                .flat_map(|w| &w.blocks)
                .map(|b| &b.id)
                .collect();
            self.extra.retain(|id, _| blocks.contains(id));
        }
        changed
    }

    /// The server started again, and its programs with it: what the old
    /// ones reported no longer holds. The next list shows it.
    pub fn forget_programs(&mut self) {
        self.extra.clear();
    }

    fn session_from(&self, s: SessionInfo) -> Session {
        let windows = s.windows.into_iter().map(|w| Window {
            id: w.id.into(),
            label: w.label,
            size: w.effective_size,
            focused: w.focused.into(),
            blocks: w
                .blocks
                .into_iter()
                .map(|b| {
                    let id = BlockId::from(b.id);
                    let extra = self.extra.get(&id).cloned().unwrap_or_default();
                    Block {
                        id,
                        label: b.label,
                        area: b.area,
                        running: b.running,
                        title: extra.title,
                        cwd: extra.cwd,
                    }
                })
                .collect(),
        });
        Session {
            windows: windows.collect(),
            id: s.id.into(),
            label: s.label,
            active_window: s.active_window.into(),
        }
    }

    /// Applies an event.
    pub fn apply(&mut self, event: &Event) -> Change {
        match event {
            Event::SessionCreated { .. }
            | Event::SessionClosed { .. }
            | Event::WindowCreated { .. }
            | Event::WindowClosed { .. }
            | Event::WindowResized { .. }
            | Event::BlockCreated { .. }
            | Event::BlockClosed { .. }
            | Event::BlockMoved { .. } => Change::Stale,
            // The program that set them is gone. The next list shows it.
            Event::BlockRestarted { block, .. } => {
                self.extra.remove(&BlockId::from(block.as_str()));
                Change::Stale
            }
            Event::TitleChanged { block, title, .. } => {
                let title = (!title.is_empty()).then(|| title.clone());
                self.set_extra(block, |e| e.title = title)
            }
            Event::CwdChanged { block, cwd, .. } => {
                let cwd = (!cwd.is_empty()).then(|| cwd.clone());
                self.set_extra(block, |e| e.cwd = cwd)
            }
            Event::LabelChanged { object, label } => self.set_label(object, label),
            Event::StatusChanged { .. }
            | Event::ResumeChanged { .. }
            | Event::ProcessExited { .. }
            | Event::ClientConnected { .. }
            | Event::ClientDisconnected { .. }
            | Event::ClientAttached { .. }
            | Event::ClientDetached { .. } => Change::None,
        }
    }

    fn set_extra(&mut self, block: &str, set: impl FnOnce(&mut Extra)) -> Change {
        let id = BlockId::from(block);
        let extra = self.extra.entry(id.clone()).or_default();
        let before = extra.clone();
        set(extra);
        if *extra == before {
            return Change::None;
        }
        let extra = extra.clone();
        let block = self
            .sessions
            .iter_mut()
            .flat_map(|s| &mut s.windows)
            .flat_map(|w| &mut w.blocks)
            .find(|b| b.id == id);
        match block {
            Some(b) => {
                (b.title, b.cwd) = (extra.title, extra.cwd);
                Change::Updated
            }
            // Kept for the list that will have the block.
            None => Change::None,
        }
    }

    fn set_label(&mut self, object: &str, label: &Option<String>) -> Change {
        for s in &mut self.sessions {
            if s.id.as_str() == object {
                return set(&mut s.label, label);
            }
            for w in &mut s.windows {
                if w.id.as_str() == object {
                    return set(&mut w.label, label);
                }
                if let Some(b) = w.blocks.iter_mut().find(|b| b.id.as_str() == object) {
                    return set(&mut b.label, label);
                }
            }
        }
        // Something the model doesn't have yet; the list that has it is on
        // its way.
        fn set(slot: &mut Option<String>, label: &Option<String>) -> Change {
            if slot == label {
                return Change::None;
            }
            slot.clone_from(label);
            Change::Updated
        }
        Change::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_proto::methods::session::{BlockInfo, WindowInfo};

    const SIZE: CellSize = CellSize { cols: 80, rows: 24 };

    fn list(blocks: &[&str]) -> Vec<SessionInfo> {
        vec![SessionInfo {
            id: "session:1".into(),
            label: None,
            active_window: "window:1".into(),
            windows: vec![WindowInfo {
                id: "window:1".into(),
                label: Some("w".into()),
                size: SIZE,
                effective_size: SIZE,
                focused: blocks[0].into(),
                blocks: blocks
                    .iter()
                    .map(|b| BlockInfo {
                        id: (*b).into(),
                        label: None,
                        area: CellArea {
                            col: 0,
                            row: 0,
                            cols: 80,
                            rows: 24,
                        },
                        running: true,
                    })
                    .collect(),
            }],
        }]
    }

    fn title(block: &str, title: &str) -> Event {
        Event::TitleChanged {
            session: "session:1".into(),
            window: "window:1".into(),
            block: block.into(),
            title: title.into(),
        }
    }

    fn title_of(m: &SessionModel, block: &str) -> Option<String> {
        m.block(&block.into()).unwrap().2.title.clone()
    }

    #[test]
    fn titles_outlive_lists_and_may_come_before_them() {
        let mut m = SessionModel::default();
        assert_eq!(m.apply(&title("block:2", "vim")), Change::None);
        // A list from before block 2 was made, already known to be old.
        assert!(m.replace(list(&["block:1"]), false));
        assert!(m.replace(list(&["block:1", "block:2"]), true));
        assert_eq!(title_of(&m, "block:2").as_deref(), Some("vim"));
        assert!(!m.replace(list(&["block:1", "block:2"]), true));
        assert_eq!(m.apply(&title("block:2", "vim")), Change::None);
        assert_eq!(m.apply(&title("block:2", "")), Change::Updated);
        assert_eq!(title_of(&m, "block:2"), None);
    }

    #[test]
    fn a_restarted_server_has_no_old_titles() {
        let mut m = SessionModel::default();
        m.replace(list(&["block:1"]), true);
        m.apply(&title("block:1", "vim"));
        m.forget_programs();
        assert!(m.replace(list(&["block:1"]), true));
        assert_eq!(title_of(&m, "block:1"), None);
    }

    #[test]
    fn a_restarted_block_has_no_old_title() {
        let mut m = SessionModel::default();
        m.replace(list(&["block:1"]), true);
        m.apply(&title("block:1", "vim"));
        let restarted = Event::BlockRestarted {
            session: "session:1".into(),
            window: "window:1".into(),
            block: "block:1".into(),
            reason: None,
            resumed: false,
        };
        assert_eq!(m.apply(&restarted), Change::Stale);
        // Nothing else changed, but this did.
        assert!(m.replace(list(&["block:1"]), true));
        assert_eq!(title_of(&m, "block:1"), None);
    }

    #[test]
    fn what_a_closed_block_said_is_forgotten() {
        let mut m = SessionModel::default();
        m.replace(list(&["block:1", "block:2"]), true);
        m.apply(&title("block:2", "vim"));
        m.replace(list(&["block:1"]), true);
        assert!(m.extra.is_empty());
    }

    #[test]
    fn labels_apply_at_every_level() {
        let mut m = SessionModel::default();
        m.replace(list(&["block:1"]), true);
        let label = |object: &str, label: Option<&str>| Event::LabelChanged {
            object: object.into(),
            label: label.map(Into::into),
        };
        for id in ["session:1", "block:1"] {
            assert_eq!(m.apply(&label(id, Some("x"))), Change::Updated);
        }
        assert_eq!(m.apply(&label("window:1", None)), Change::Updated);
        assert_eq!(m.apply(&label("window:1", None)), Change::None);
        assert_eq!(m.apply(&label("window:9", Some("y"))), Change::None);
        let (s, w, b) = m.block(&"block:1".into()).unwrap();
        assert_eq!(s.label.as_deref(), Some("x"));
        assert_eq!(w.label, None);
        assert_eq!(b.label.as_deref(), Some("x"));
    }

    #[test]
    fn layout_events_only_say_the_model_is_stale() {
        let mut m = SessionModel::default();
        m.replace(list(&["block:1"]), true);
        let e = Event::BlockClosed {
            session: "session:1".into(),
            window: "window:1".into(),
            block: "block:1".into(),
        };
        assert_eq!(m.apply(&e), Change::Stale);
        assert_eq!(m.blocks().count(), 1);
    }
}
