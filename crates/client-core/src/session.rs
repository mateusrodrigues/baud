//! The server's sessions, windows and blocks, as this client last heard.
//!
//! The server lists them whole (`session.list`) and then says what changes
//! (`events.event`). An event that says how things are now (a title, a
//! label, the focus, the layout of blocks the model has) is applied as it
//! comes. One that changes what there is names the objects but doesn't
//! describe them, so it makes the model *stale* instead:
//! [`SessionModel::apply`] says so, and the
//! [`Engine`](crate::engine::Engine) lists again.

use std::collections::HashMap;

use baud_proto::methods::events::{BlockArea, Event};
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
    /// The `seq` of the events that set them, 0 for none: a list from
    /// before them doesn't undo them.
    title_seq: u64,
    cwd_seq: u64,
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
    /// a block missing from it no longer exist. `event_seq` is the answer's:
    /// its titles and directories replace those events set before it.
    /// Returns whether anything changed.
    pub fn replace(&mut self, list: Vec<SessionInfo>, current: bool, event_seq: u64) -> bool {
        for b in list.iter().flat_map(|s| &s.windows).flat_map(|w| &w.blocks) {
            let id = BlockId::from(b.id.as_str());
            let title = b.title.clone().filter(|t| !t.is_empty());
            let cwd = b.cwd.clone().filter(|c| !c.is_empty());
            if title.is_none() && cwd.is_none() && !self.extra.contains_key(&id) {
                continue;
            }
            let extra = self.extra.entry(id).or_default();
            if extra.title_seq <= event_seq {
                extra.title = title;
            }
            if extra.cwd_seq <= event_seq {
                extra.cwd = cwd;
            }
        }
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

    /// Applies an event that no list overrides: as if numbered after any.
    pub fn apply(&mut self, event: &Event) -> Change {
        self.apply_at(u64::MAX, event)
    }

    /// Applies the event numbered `seq` (its `events.event` notification's).
    pub fn apply_at(&mut self, seq: u64, event: &Event) -> Change {
        match event {
            Event::SessionCreated { .. }
            | Event::SessionClosed { .. }
            | Event::WindowCreated { .. }
            | Event::WindowClosed { .. }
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
                self.set_extra(block, |e| (e.title, e.title_seq) = (title, seq))
            }
            Event::CwdChanged { block, cwd, .. } => {
                let cwd = (!cwd.is_empty()).then(|| cwd.clone());
                self.set_extra(block, |e| (e.cwd, e.cwd_seq) = (cwd, seq))
            }
            Event::LabelChanged { object, label, .. } => self.set_label(object, label),
            Event::LayoutChanged {
                window,
                effective_size,
                blocks,
                ..
            } => self.set_layout(window, *effective_size, blocks),
            Event::FocusChanged { window, block, .. } => {
                let block = BlockId::from(block.as_str());
                match self.window_mut(window) {
                    Some(w) if w.blocks.iter().any(|b| b.id == block) => set(&mut w.focused, block),
                    _ => Change::Stale,
                }
            }
            Event::ActiveWindowChanged { session, window } => {
                let window = WindowId::from(window.as_str());
                match self.sessions.iter_mut().find(|s| s.id.as_str() == session) {
                    Some(s) if s.windows.iter().any(|w| w.id == window) => {
                        set(&mut s.active_window, window)
                    }
                    _ => Change::Stale,
                }
            }
            Event::WindowOrderChanged { session, windows } => self.set_order(session, windows),
            // The window's layout follows, with its size.
            Event::WindowResized { .. }
            | Event::StatusChanged { .. }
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
        let before = (extra.title.clone(), extra.cwd.clone());
        set(extra);
        if (&extra.title, &extra.cwd) == (&before.0, &before.1) {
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

    fn window_mut(&mut self, id: &str) -> Option<&mut Window> {
        self.sessions
            .iter_mut()
            .flat_map(|s| &mut s.windows)
            .find(|w| w.id.as_str() == id)
    }

    /// Lays a window out anew. Stale if the layout has other blocks than
    /// the model: it says where they are, not what they are.
    fn set_layout(&mut self, window: &str, size: CellSize, areas: &[BlockArea]) -> Change {
        let Some(w) = self.window_mut(window) else {
            return Change::Stale;
        };
        if areas.len() != w.blocks.len() {
            return Change::Stale;
        }
        let mut blocks = Vec::with_capacity(areas.len());
        for a in areas {
            let Some(b) = w.blocks.iter().find(|b| b.id.as_str() == a.block) else {
                return Change::Stale;
            };
            blocks.push(Block {
                area: a.area,
                ..b.clone()
            });
        }
        match (set(&mut w.size, size), set(&mut w.blocks, blocks)) {
            (Change::None, Change::None) => Change::None,
            _ => Change::Updated,
        }
    }

    /// Puts a session's windows in another order. Stale if they aren't the
    /// ones the model has.
    fn set_order(&mut self, session: &str, order: &[String]) -> Change {
        let Some(s) = self.sessions.iter_mut().find(|s| s.id.as_str() == session) else {
            return Change::Stale;
        };
        let place = |w: &Window| order.iter().position(|id| id == w.id.as_str());
        let mut places: Vec<_> = s.windows.iter().filter_map(place).collect();
        places.sort_unstable();
        if order.len() != s.windows.len() || !places.into_iter().eq(0..order.len()) {
            return Change::Stale;
        }
        if s.windows.is_sorted_by_key(place) {
            return Change::None;
        }
        s.windows.sort_by_key(place);
        Change::Updated
    }

    fn set_label(&mut self, object: &str, label: &Option<String>) -> Change {
        for s in &mut self.sessions {
            if s.id.as_str() == object {
                return set(&mut s.label, label.clone());
            }
            for w in &mut s.windows {
                if w.id.as_str() == object {
                    return set(&mut w.label, label.clone());
                }
                if let Some(b) = w.blocks.iter_mut().find(|b| b.id.as_str() == object) {
                    return set(&mut b.label, label.clone());
                }
            }
        }
        // Something the model doesn't have yet; the list that has it is on
        // its way.
        Change::None
    }
}

fn set<T: PartialEq>(slot: &mut T, value: T) -> Change {
    if *slot == value {
        return Change::None;
    }
    *slot = value;
    Change::Updated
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
                        title: None,
                        cwd: None,
                        status: None,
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
        assert!(m.replace(list(&["block:1"]), false, 0));
        assert!(m.replace(list(&["block:1", "block:2"]), true, 0));
        assert_eq!(title_of(&m, "block:2").as_deref(), Some("vim"));
        assert!(!m.replace(list(&["block:1", "block:2"]), true, 0));
        assert_eq!(m.apply(&title("block:2", "vim")), Change::None);
        assert_eq!(m.apply(&title("block:2", "")), Change::Updated);
        assert_eq!(title_of(&m, "block:2"), None);
    }

    #[test]
    fn a_restarted_server_has_no_old_titles() {
        let mut m = SessionModel::default();
        m.replace(list(&["block:1"]), true, 0);
        m.apply(&title("block:1", "vim"));
        m.forget_programs();
        assert!(m.replace(list(&["block:1"]), true, 0));
        assert_eq!(title_of(&m, "block:1"), None);
    }

    #[test]
    fn a_restarted_block_has_no_old_title() {
        let mut m = SessionModel::default();
        m.replace(list(&["block:1"]), true, 0);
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
        assert!(m.replace(list(&["block:1"]), true, 0));
        assert_eq!(title_of(&m, "block:1"), None);
    }

    #[test]
    fn lists_carry_titles_but_not_over_newer_events() {
        let mut m = SessionModel::default();
        let mut l = list(&["block:1", "block:2"]);
        l[0].windows[0].blocks[0].title = Some("vim".into());
        l[0].windows[0].blocks[1].cwd = Some("/src".into());
        assert!(m.replace(l.clone(), true, 10));
        assert_eq!(title_of(&m, "block:1").as_deref(), Some("vim"));
        let (_, _, b) = m.block(&"block:2".into()).unwrap();
        assert_eq!(b.cwd.as_deref(), Some("/src"));

        // An event after the list wins over a list from before it ...
        assert_eq!(m.apply_at(12, &title("block:1", "top")), Change::Updated);
        assert!(!m.replace(l.clone(), true, 11));
        assert_eq!(title_of(&m, "block:1").as_deref(), Some("top"));
        // ... and a later list wins over the event.
        l[0].windows[0].blocks[0].title = None;
        assert!(m.replace(l, true, 12));
        assert_eq!(title_of(&m, "block:1"), None);
    }

    #[test]
    fn what_a_closed_block_said_is_forgotten() {
        let mut m = SessionModel::default();
        m.replace(list(&["block:1", "block:2"]), true, 0);
        m.apply(&title("block:2", "vim"));
        m.replace(list(&["block:1"]), true, 0);
        assert!(m.extra.is_empty());
    }

    #[test]
    fn labels_apply_at_every_level() {
        let mut m = SessionModel::default();
        m.replace(list(&["block:1"]), true, 0);
        let label = |object: &str, label: Option<&str>| Event::LabelChanged {
            session: "session:1".into(),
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
    fn layouts_focus_and_the_active_window_apply_to_known_objects() {
        let mut m = SessionModel::default();
        let mut l = list(&["block:1", "block:2"]);
        let mut second = l[0].windows[0].clone();
        second.id = "window:2".into();
        second.focused = "block:3".into();
        second.blocks.truncate(1);
        second.blocks[0].id = "block:3".into();
        l[0].windows.push(second);
        m.replace(l, true, 0);
        m.apply(&title("block:1", "vim"));

        let area = |row| CellArea {
            col: 0,
            row,
            cols: 100,
            rows: 15,
        };
        let layout = |window: &str, blocks: &[(&str, CellArea)]| Event::LayoutChanged {
            session: "session:1".into(),
            window: window.into(),
            size: SIZE,
            effective_size: CellSize {
                cols: 100,
                rows: 30,
            },
            blocks: blocks
                .iter()
                .map(|&(b, area)| BlockArea {
                    block: b.into(),
                    area,
                })
                .collect(),
        };
        let swapped = layout("window:1", &[("block:2", area(0)), ("block:1", area(15))]);
        assert_eq!(m.apply(&swapped), Change::Updated);
        assert_eq!(m.apply(&swapped), Change::None);
        let w = &m.sessions()[0].windows[0];
        assert_eq!((w.size.cols, w.size.rows), (100, 30));
        let blocks: Vec<_> = w.blocks.iter().map(|b| (b.id.as_str(), b.area)).collect();
        assert_eq!(blocks, [("block:2", area(0)), ("block:1", area(15))]);
        assert_eq!(title_of(&m, "block:1").as_deref(), Some("vim"));

        let focus = |window: &str, block: &str| Event::FocusChanged {
            session: "session:1".into(),
            window: window.into(),
            block: block.into(),
        };
        assert_eq!(m.apply(&focus("window:1", "block:2")), Change::Updated);
        assert_eq!(m.apply(&focus("window:1", "block:2")), Change::None);
        assert_eq!(m.sessions()[0].windows[0].focused.as_str(), "block:2");

        let active = |window: &str| Event::ActiveWindowChanged {
            session: "session:1".into(),
            window: window.into(),
        };
        assert_eq!(m.apply(&active("window:2")), Change::Updated);
        assert_eq!(m.sessions()[0].active_window.as_str(), "window:2");

        let order = |windows: &[&str]| Event::WindowOrderChanged {
            session: "session:1".into(),
            windows: windows.iter().map(|w| (*w).into()).collect(),
        };
        assert_eq!(m.apply(&order(&["window:2", "window:1"])), Change::Updated);
        assert_eq!(m.apply(&order(&["window:2", "window:1"])), Change::None);
        assert_eq!(m.sessions()[0].windows[0].id.as_str(), "window:2");
        assert_eq!(m.apply(&order(&["window:1", "window:2"])), Change::Updated);

        // Anything the model doesn't have: only a list describes it.
        let before = m.sessions().to_vec();
        for e in [
            layout("window:9", &[("block:1", area(0))]),
            layout("window:1", &[("block:1", area(0))]),
            layout("window:1", &[("block:1", area(0)), ("block:9", area(15))]),
            focus("window:1", "block:3"),
            focus("window:9", "block:1"),
            active("window:9"),
            order(&["window:2"]),
            order(&["window:2", "window:9"]),
            order(&["window:2", "window:2"]),
        ] {
            assert_eq!(m.apply(&e), Change::Stale, "{e:?}");
        }
        assert_eq!(m.sessions(), before);
    }

    #[test]
    fn a_closed_block_only_says_the_model_is_stale() {
        let mut m = SessionModel::default();
        m.replace(list(&["block:1"]), true, 0);
        let e = Event::BlockClosed {
            session: "session:1".into(),
            window: "window:1".into(),
            block: "block:1".into(),
        };
        assert_eq!(m.apply(&e), Change::Stale);
        assert_eq!(m.blocks().count(), 1);
    }
}
