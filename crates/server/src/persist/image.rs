//! The persisted part of the model, and the changes between two states of it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::model::{
    Block, BlockId, InvariantError, Model, Scope, Session, SessionId, Window, WindowId,
};

/// The sessions, windows and blocks of a model, without clients or terminal
/// handles. This is what the snapshot holds and what journal records change.
#[derive(Debug, Default)]
pub(super) struct Image {
    pub sessions: BTreeMap<SessionId, Session>,
    pub windows: BTreeMap<WindowId, Window>,
    pub blocks: BTreeMap<BlockId, Block<()>>,
}

/// One change to an [`Image`]. A journal record holds every change one
/// [`Store::record`](super::Store::record) call found, and is applied whole.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Op {
    PutSession(Session),
    PutWindow(Window),
    PutBlock(Block<()>),
    RemoveSession(SessionId),
    RemoveWindow(WindowId),
    RemoveBlock(BlockId),
}

impl Image {
    /// The persisted part of `model`.
    pub fn of<H>(model: &Model<H>) -> Self {
        let mut image = Self::default();
        for s in model.sessions() {
            image.sessions.insert(s.id(), s.clone());
        }
        for w in model.windows_in(Scope::Server) {
            let w = model.window(w).expect("listed windows exist");
            image.windows.insert(w.id(), w.clone());
        }
        for b in model.blocks_in(Scope::Server) {
            let b = model.block(b).expect("blocks in layouts exist");
            image.blocks.insert(b.id(), b.without_terminal());
        }
        image
    }

    /// Builds an image from snapshot contents, refusing duplicate IDs.
    pub fn from_lists(
        sessions: Vec<Session>,
        windows: Vec<Window>,
        blocks: Vec<Block<()>>,
    ) -> Result<Self, String> {
        let mut image = Self::default();
        for s in sessions {
            if let Some(s) = image.sessions.insert(s.id(), s) {
                return Err(format!("{} appears more than once", s.id()));
            }
        }
        for w in windows {
            if let Some(w) = image.windows.insert(w.id(), w) {
                return Err(format!("{} appears more than once", w.id()));
            }
        }
        for b in blocks {
            if let Some(b) = image.blocks.insert(b.id(), b) {
                return Err(format!("{} appears more than once", b.id()));
            }
        }
        Ok(image)
    }

    /// The changes that turn `self` into `next`.
    pub fn diff(&self, next: &Self) -> Vec<Op> {
        let mut ops = Vec::new();
        for (id, s) in &next.sessions {
            if self.sessions.get(id) != Some(s) {
                ops.push(Op::PutSession(s.clone()));
            }
        }
        for (id, w) in &next.windows {
            if self.windows.get(id) != Some(w) {
                ops.push(Op::PutWindow(w.clone()));
            }
        }
        for (id, b) in &next.blocks {
            let same = self
                .blocks
                .get(id)
                .is_some_and(|old| old.label() == b.label() && old.window() == b.window());
            if !same {
                ops.push(Op::PutBlock(b.without_terminal()));
            }
        }
        ops.extend(
            self.sessions
                .keys()
                .filter(|id| !next.sessions.contains_key(id))
                .map(|&id| Op::RemoveSession(id)),
        );
        ops.extend(
            self.windows
                .keys()
                .filter(|id| !next.windows.contains_key(id))
                .map(|&id| Op::RemoveWindow(id)),
        );
        ops.extend(
            self.blocks
                .keys()
                .filter(|id| !next.blocks.contains_key(id))
                .map(|&id| Op::RemoveBlock(id)),
        );
        ops
    }

    pub fn apply(&mut self, ops: Vec<Op>) {
        for op in ops {
            match op {
                Op::PutSession(s) => {
                    self.sessions.insert(s.id(), s);
                }
                Op::PutWindow(w) => {
                    self.windows.insert(w.id(), w);
                }
                Op::PutBlock(b) => {
                    self.blocks.insert(b.id(), b);
                }
                Op::RemoveSession(id) => {
                    self.sessions.remove(&id);
                }
                Op::RemoveWindow(id) => {
                    self.windows.remove(&id);
                }
                Op::RemoveBlock(id) => {
                    self.blocks.remove(&id);
                }
            }
        }
    }

    /// A model holding this image, with every block not running.
    pub fn to_model<H>(&self) -> Result<Model<H>, InvariantError> {
        Model::from_parts(
            self.sessions.values().cloned(),
            self.windows.values().cloned(),
            self.blocks.values().map(Block::without_terminal),
        )
    }
}
