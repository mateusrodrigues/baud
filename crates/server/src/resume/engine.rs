//! The resume engine as the daemon runs it: the trust rules, the journal
//! and the records it loaded, and the decision for each restored block.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use baud_osc::resume::{Owner, ResumeChange, ResumeRecord};

use super::gates::{self, Os, Plan, Reason, System};
use super::journal::{Entry, Journal, Records};
use super::rules::TrustRules;
use crate::model::BlockId;

/// How the daemon resumes programs after a restart.
#[derive(Clone, Debug)]
pub struct ResumeConfig {
    /// The trust rules file (`resume.toml`). A missing file, or `None`,
    /// means the built-in rules only.
    pub rules: Option<PathBuf>,
    /// The user's shell, which runs its startup files before a resumed
    /// program; [`crate::pty::user_shell`] when `None`.
    pub shell: Option<PathBuf>,
}

impl ResumeConfig {
    /// Rules from `rules`, the user's shell from the environment.
    pub fn new(rules: Option<PathBuf>) -> Self {
        Self { rules, shell: None }
    }
}

/// What a restored block gets.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Its chosen record passed every gate.
    Resume { owner: Owner, plan: Plan },
    /// A fresh default program, in the chosen record's folder when that
    /// still is the user's; `reason` says why, when there was a record.
    Fresh {
        cwd: Option<PathBuf>,
        reason: Option<Reason>,
    },
}

/// The engine: off (no journal) when the server runs as root.
#[derive(Debug)]
pub struct Engine {
    journal: Option<Journal>,
    rules: TrustRules,
    sys: Os,
    shell: PathBuf,
    restored: Records,
}

impl Engine {
    /// Loads the rules and opens the journal in `state_dir`. Returns the
    /// engine and what to log. Fails only if the journal can't be created
    /// or written.
    pub fn start(config: &ResumeConfig, state_dir: &Path) -> io::Result<(Self, Vec<String>)> {
        let sys = Os::current();
        let shell = config.shell.clone().unwrap_or_else(crate::pty::user_shell);
        let mut log = Vec::new();
        if sys.is_root() {
            log.push("running as root: program resume is off".to_owned());
            return Ok((
                Self {
                    journal: None,
                    rules: TrustRules::empty(),
                    sys,
                    shell,
                    restored: Records::new(),
                },
                log,
            ));
        }
        let rules = match &config.rules {
            Some(path) => TrustRules::load(path, sys.home.as_deref(), sys.uid),
            None => TrustRules::builtin(),
        };
        match rules.failure() {
            Some(why) => log.push(format!("resume rules failed, nothing resumes: {why}")),
            None => log.push(format!(
                "resume rules for: {}",
                rules.programs().collect::<Vec<_>>().join(", ")
            )),
        }
        let (journal, loaded) = Journal::open(state_dir, sys.uid)?;
        log.extend(loaded.warnings);
        Ok((
            Self {
                journal: Some(journal),
                rules,
                sys,
                shell,
                restored: loaded.records,
            },
            log,
        ))
    }

    /// Whether records are kept at all (not as root).
    pub fn is_on(&self) -> bool {
        self.journal.is_some()
    }

    /// The user's shell.
    pub fn shell(&self) -> &Path {
        &self.shell
    }

    /// Decides what restored `block` gets, taking its loaded records.
    pub fn outcome(&mut self, block: BlockId) -> Outcome {
        let Some(records) = self.restored.remove(&block) else {
            return Outcome::Fresh {
                cwd: None,
                reason: None,
            };
        };
        let Some(chosen) = gates::choose(records.values()) else {
            return Outcome::Fresh {
                cwd: None,
                reason: None,
            };
        };
        match gates::decide(chosen, &self.rules, &self.sys) {
            Ok(plan) => Outcome::Resume {
                owner: chosen.owner,
                plan,
            },
            Err(reason) => Outcome::Fresh {
                // As checked, links resolved.
                cwd: chosen
                    .cwd
                    .as_deref()
                    .and_then(|c| self.sys.check_cwd(c).ok()),
                reason: Some(reason),
            },
        }
    }

    /// Records, durably, that `owner`'s record of `block` is about to be
    /// tried. Its program must not start unless this succeeds.
    pub fn mark_attempted(&mut self, block: BlockId, owner: Owner) -> io::Result<()> {
        match &mut self.journal {
            Some(j) => j.append(&[Entry::attempted(block, owner)]),
            None => Err(io::Error::other("program resume is off")),
        }
    }

    /// Journals a block's record changes.
    pub fn changed(&mut self, block: BlockId, changes: &[ResumeChange]) -> io::Result<()> {
        let Some(j) = &mut self.journal else {
            return Ok(());
        };
        let entries: Vec<Entry> = changes
            .iter()
            .map(|c| match &c.record {
                Some(r) => Entry::set(block, r),
                None => Entry::remove(block, c.owner),
            })
            .collect();
        j.append(&entries)
    }

    /// Journals that these blocks, and every record they had, are gone.
    pub fn dropped(&mut self, blocks: impl IntoIterator<Item = BlockId>) -> io::Result<()> {
        let Some(j) = &mut self.journal else {
            return Ok(());
        };
        let entries: Vec<Entry> = blocks
            .into_iter()
            .map(|block| Entry::Drop { block })
            .collect();
        j.append(&entries)
    }

    /// Whether the journal should be rewritten with only the live records.
    pub fn wants_compacting(&self) -> bool {
        self.journal.as_ref().is_some_and(Journal::wants_compacting)
    }

    /// Rewrites the journal with only `records`. Loaded records not yet
    /// taken by [`outcome`](Self::outcome) are dropped.
    pub fn rewrite<'a>(
        &mut self,
        records: impl IntoIterator<Item = (BlockId, &'a ResumeRecord)>,
    ) -> io::Result<()> {
        self.restored = BTreeMap::new();
        match &mut self.journal {
            Some(j) => j.rewrite(records),
            None => Ok(()),
        }
    }
}
