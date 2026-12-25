//! The resume engine as the daemon runs it: the trust rules, the journal
//! and the records it loaded, and the decision for each restored block.
//!
//! The journal opens once its key is in hand ([`super::key`]). While the
//! keystore is locked the engine waits: nothing is read or journaled, and
//! the daemon leaves restored blocks not running. A thread asks the
//! keystore again now and then ([`Engine::watch_key`]); once it answers,
//! [`Engine::unlock`] opens the journal and the daemon restarts the blocks.
//! Records of panes started meanwhile reach the journal then, when it is
//! rewritten with the live records.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use baud_osc::resume::{Owner, ResumeChange, ResumeRecord};

use super::gates::{self, Os, Plan, Reason, System};
use super::journal::{Entry, Journal, Records};
use super::key::{self, KeyChoice, Keys, Resolution};
use super::rules::TrustRules;
use crate::model::BlockId;

/// How long the key watcher waits before asking the keystore again: this,
/// doubling each time, up to [`KEY_RETRY_MAX`].
pub const KEY_RETRY_FIRST: Duration = Duration::from_secs(1);
/// The longest wait between two asks.
pub const KEY_RETRY_MAX: Duration = Duration::from_secs(30);

/// How the daemon resumes programs after a restart.
#[derive(Clone, Debug)]
pub struct ResumeConfig {
    /// The trust rules file (`resume.toml`). A missing file, or `None`,
    /// means the built-in rules only.
    pub rules: Option<PathBuf>,
    /// The user's shell, which runs its startup files before a resumed
    /// program; [`crate::pty::user_shell`] when `None`.
    pub shell: Option<PathBuf>,
    /// Where the journal's key is kept: the OS keystore by default.
    pub key: KeyChoice,
}

impl ResumeConfig {
    /// Rules from `rules`, the user's shell from the environment, the key
    /// in the OS keystore.
    pub fn new(rules: Option<PathBuf>) -> Self {
        Self {
            rules,
            shell: None,
            key: KeyChoice::os(),
        }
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

/// Where the journal stands.
#[derive(Debug)]
enum Store {
    /// No journal: the server runs as root, or the journal couldn't be
    /// opened once its key came.
    Off,
    /// The key isn't here yet.
    Waiting,
    Open(Journal),
}

/// The engine: off (no journal) when the server runs as root.
#[derive(Debug)]
pub struct Engine {
    store: Store,
    rules: TrustRules,
    sys: Os,
    shell: PathBuf,
    restored: Records,
    key: KeyChoice,
    state_dir: PathBuf,
    /// The key watcher, stopped and joined when dropped.
    watch: Option<Watch>,
}

/// The thread that asks for the journal key while the engine waits.
#[derive(Debug)]
struct Watch {
    /// Dropped to wake the thread from its wait between asks.
    stop: Option<Sender<()>>,
    /// Set first, so an ask in flight writes no key file.
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watch {
    /// Waits for the thread, so nothing of it outlives the server (and its
    /// lock on the state directory): at most one ask, [`key::TIMEOUT`].
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.stop = None;
        if let Some(t) = self.thread.take() {
            // Dropped by the thread itself after it delivered the key.
            if t.thread().id() != thread::current().id() {
                let _ = t.join();
            }
        }
    }
}

impl Engine {
    /// Loads the rules, finds the journal key and opens the journal in
    /// `state_dir`. Returns the engine and what to log. Fails only if the
    /// journal or its key file can't be created or written. If the
    /// keystore can't give the key yet, the engine
    /// [waits](Self::is_waiting).
    pub fn start(config: &ResumeConfig, state_dir: &Path) -> io::Result<(Self, Vec<String>)> {
        let sys = Os::current();
        let shell = config.shell.clone().unwrap_or_else(crate::pty::user_shell);
        let mut log = Vec::new();
        let mut engine = Self {
            store: Store::Off,
            rules: TrustRules::empty(),
            sys,
            shell,
            restored: Records::new(),
            key: config.key.clone(),
            state_dir: state_dir.to_owned(),
            watch: None,
        };
        if engine.sys.is_root() {
            log.push("running as root: program resume is off".to_owned());
            return Ok((engine, log));
        }
        let sys = &engine.sys;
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
        engine.rules = rules;
        match key::resolve(&engine.key, state_dir, engine.sys.uid)? {
            Resolution::Ready(keys) => log.extend(engine.open(keys)?),
            Resolution::Waiting(why) => {
                log.push(format!(
                    "program resume waits for the journal key: {why}; blocks restored from \
                     the last run stay not running until it comes"
                ));
                engine.store = Store::Waiting;
            }
        }
        Ok((engine, log))
    }

    /// Opens the journal with `keys`, taking its records. Returns what to
    /// log.
    fn open(&mut self, keys: Keys) -> io::Result<Vec<String>> {
        let mut log = keys.notes.clone();
        let (journal, loaded) = Journal::open(&self.state_dir, self.sys.uid, &keys)?;
        log.extend(loaded.warnings);
        // The journal is sealed under the new key now: the old one can go.
        if let Some(path) = &keys.retire {
            match std::fs::remove_file(path) {
                Ok(()) => log.push(format!(
                    "{}: removed, the journal key is in the keystore now",
                    path.display()
                )),
                Err(e) => log.push(format!("cannot remove {}: {e}", path.display())),
            }
        }
        self.restored = loaded.records;
        self.store = Store::Open(journal);
        Ok(log)
    }

    /// Whether records are kept at all (not as root).
    pub fn is_on(&self) -> bool {
        !matches!(self.store, Store::Off)
    }

    /// Whether the engine waits for the journal key: restored blocks must
    /// stay not running until [`unlock`](Self::unlock).
    pub fn is_waiting(&self) -> bool {
        matches!(self.store, Store::Waiting)
    }

    /// While the engine waits, starts a thread that asks for the key again
    /// now and then, and hands it to `deliver` once it comes; `deliver`
    /// returns false if no one takes it anymore. The thread stops then, or
    /// when the engine is dropped.
    pub fn watch_key(&mut self, deliver: impl Fn(Keys) -> bool + Send + 'static) -> io::Result<()> {
        if !self.is_waiting() || self.watch.is_some() {
            return Ok(());
        }
        let (stop, stopped) = mpsc::channel::<()>();
        let stopping = Arc::new(AtomicBool::new(false));
        let choice = self.key.clone();
        let dir = self.state_dir.clone();
        let uid = self.sys.uid;
        let flag = Arc::clone(&stopping);
        let thread = thread::Builder::new()
            .name("baud-resume-key".into())
            .spawn(move || {
                let mut delay = KEY_RETRY_FIRST;
                let mut said = String::new();
                let stopped_now = || flag.load(Ordering::SeqCst);
                loop {
                    match stopped.recv_timeout(delay) {
                        Err(RecvTimeoutError::Timeout) => {}
                        // The engine is gone.
                        _ => return,
                    }
                    delay = (delay * 2).min(KEY_RETRY_MAX);
                    let why = match key::resolve_unless(&choice, &dir, uid, &stopped_now) {
                        Ok(Resolution::Ready(keys)) => {
                            if !stopped_now() {
                                deliver(keys);
                            }
                            return;
                        }
                        Ok(Resolution::Waiting(why)) => why,
                        Err(e) => format!("cannot write the journal key: {e}"),
                    };
                    if stopped_now() {
                        return;
                    }
                    // Say it once, not on every ask.
                    if why != said {
                        crate::daemon::log(format_args!("program resume still waits: {why}"));
                        said = why;
                    }
                }
            })?;
        self.watch = Some(Watch {
            stop: Some(stop),
            stopping,
            thread: Some(thread),
        });
        Ok(())
    }

    /// The key came: opens the journal and takes its records. Returns what
    /// to log. If the journal can't be opened, program resume goes off,
    /// and restored blocks get fresh programs.
    pub fn unlock(&mut self, keys: Keys) -> Vec<String> {
        self.watch = None;
        if !self.is_waiting() {
            return Vec::new();
        }
        match self.open(keys) {
            Ok(mut log) => {
                log.insert(0, "the journal key came: program resume goes on".to_owned());
                log
            }
            Err(e) => {
                self.store = Store::Off;
                vec![format!(
                    "cannot open the resume journal: {e}; program resume is off"
                )]
            }
        }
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
        match &mut self.store {
            Store::Open(j) => j.append(&[Entry::attempted(block, owner)]),
            _ => Err(io::Error::other("the resume journal isn't open")),
        }
    }

    /// Journals a block's record changes. While the engine waits for its
    /// key they aren't: the journal is rewritten with every live record
    /// when it opens.
    pub fn changed(&mut self, block: BlockId, changes: &[ResumeChange]) -> io::Result<()> {
        let Store::Open(j) = &mut self.store else {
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
        let Store::Open(j) = &mut self.store else {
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
        matches!(&self.store, Store::Open(j) if j.wants_compacting())
    }

    /// Rewrites the journal with only `records`. Loaded records not yet
    /// taken by [`outcome`](Self::outcome) are dropped. Does nothing while
    /// the engine waits for its key.
    pub fn rewrite<'a>(
        &mut self,
        records: impl IntoIterator<Item = (BlockId, &'a ResumeRecord)>,
    ) -> io::Result<()> {
        match &mut self.store {
            Store::Open(j) => {
                self.restored = BTreeMap::new();
                j.rewrite(records)
            }
            Store::Off => {
                self.restored = BTreeMap::new();
                Ok(())
            }
            Store::Waiting => Ok(()),
        }
    }
}
