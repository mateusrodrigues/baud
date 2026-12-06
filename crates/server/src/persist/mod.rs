//! Persistence of the object model across server restarts.
//!
//! Each server keeps two files in its own state directory ([`paths`]):
//!
//! - `snapshot`: the sessions, windows (with their layouts) and blocks, with
//!   their labels, as JSON with a format name, a [`FORMAT_VERSION`] and a
//!   generation number. It is only ever replaced whole and atomically
//!   (temporary file, fsync, rename, fsync of the directory).
//! - `snapshot.journal`: the changes made since that snapshot, appended and
//!   fsynced as they happen, because a crash gives no chance to save. It
//!   starts with a header naming the snapshot generation it belongs to; each
//!   record is a length with its own CRC-32, a CRC-32 of the payload, and a
//!   JSON list of upserts and removals.
//!
//! Clients are not persisted: none are connected after a restart. Terminal
//! contents, scrollback and processes are not persisted either. A restored
//! block is not running (it has no terminal handle) until the runtime starts
//! a process for it; bringing programs back is the resume engine's job.
//!
//! [`Store::record`] doesn't need to know which operation ran: it compares the
//! model with the last recorded state and journals the difference, as one
//! record that is replayed whole or not at all. When the journal passes
//! [`Options::compact_after_bytes`], the store writes a new snapshot with the
//! next generation and starts an empty journal.
//!
//! Recovery ([`Store::open`]) reads the snapshot and replays the journal. It
//! drops a torn last record (a crash in the middle of an append: a record cut
//! short, a last record failing its checksum, or a zero-filled tail) and
//! truncates it away. Damage with whole records after it is refused instead,
//! since dropping it would drop them too. A journal from an older
//! generation, left by a crash between writing a new snapshot and starting
//! its journal, is already in the snapshot and is discarded. Files from
//! another format version, and state that doesn't make a valid model, are
//! refused; recovery checks everything before it repairs anything, so
//! refused files are left as they were.
//!
//! One server process must own a state directory at a time; the store does
//! not lock it.

mod file;
mod image;
pub mod paths;

use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::model::{InvariantError, Model};
pub use file::{FORMAT_VERSION, JOURNAL_FILE, SNAPSHOT_FILE};
use file::{JOURNAL_HEADER_LEN, Record};
use image::Image;

/// Tuning for a [`Store`].
#[derive(Clone, Debug)]
pub struct Options {
    /// Write a new snapshot once the journal is longer than this many bytes.
    pub compact_after_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            compact_after_bytes: 1 << 20,
        }
    }
}

/// What [`Store::open`] found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    /// No snapshot existed, so the store started empty.
    pub created: bool,
    /// Generation of the snapshot that was loaded (or written, if created).
    pub generation: u64,
    /// Journal records replayed on top of the snapshot.
    pub records_replayed: u64,
    /// Bytes of a torn last record that were dropped and truncated away.
    pub torn_bytes_discarded: u64,
    /// The journal belonged to an older snapshot and was replaced.
    pub stale_journal_discarded: bool,
    /// The journal was missing and was recreated empty.
    pub journal_recreated: bool,
}

/// Why loading or saving state failed.
#[derive(Debug)]
pub enum PersistError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// A file is damaged in a way a crash can't explain.
    Corrupt {
        path: PathBuf,
        reason: String,
    },
    /// A file was written by a build with another format version.
    UnsupportedVersion {
        path: PathBuf,
        found: u32,
        supported: u32,
    },
    /// The snapshot plus journal don't make a valid model.
    Invalid(InvariantError),
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Corrupt { path, reason } => write!(f, "{} is corrupt: {reason}", path.display()),
            Self::UnsupportedVersion {
                path,
                found,
                supported,
            } => write!(
                f,
                "{} has format version {found}; this build reads version {supported}",
                path.display()
            ),
            Self::Invalid(e) => write!(f, "saved state: {e}"),
        }
    }
}

impl std::error::Error for PersistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Invalid(e) => Some(e),
            _ => None,
        }
    }
}

/// A server's snapshot and journal, open for recording changes.
#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    options: Options,
    journal: File,
    journal_len: u64,
    generation: u64,
    next_seq: u64,
    /// The state as of the last durable record.
    recorded: Image,
    recovery: Recovery,
    /// An append or compaction failed part way: nothing more may be
    /// appended until a compaction succeeds.
    unfinished_compaction: bool,
}

impl Store {
    /// Opens the state in `dir`, creating `dir` (0700) and an empty snapshot
    /// and journal (0600) if there are none, and returns the restored model.
    /// Restored blocks have no terminal, and there are no clients.
    pub fn open<H>(
        dir: impl AsRef<Path>,
        options: Options,
    ) -> Result<(Self, Model<H>), PersistError> {
        // Absolute, so the store keeps working if the current directory
        // changes, and every directory it creates has a parent to sync.
        let dir = std::path::absolute(dir.as_ref()).map_err(|source| PersistError::Io {
            path: dir.as_ref().to_owned(),
            source,
        })?;
        let io_err = |path: &Path| {
            let path = path.to_owned();
            move |source| PersistError::Io { path, source }
        };
        file::ensure_private_dir(&dir).map_err(io_err(&dir))?;
        for name in [SNAPSHOT_FILE, JOURNAL_FILE] {
            let tmp = file::temp_path(&dir, name);
            match std::fs::remove_file(&tmp) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io_err(&tmp)(e)),
                _ => {}
            }
        }

        let snapshot_path = dir.join(SNAPSHOT_FILE);
        let journal_path = dir.join(JOURNAL_FILE);
        let mut recovery = Recovery::default();

        // Read and check everything before writing anything, so refused
        // state is left exactly as it was found.
        let (generation, mut image) = if snapshot_path.exists() {
            file::read_snapshot(&snapshot_path)?
        } else if journal_path.exists() {
            return Err(PersistError::Corrupt {
                path: journal_path,
                reason: "journal without a snapshot".into(),
            });
        } else {
            recovery.created = true;
            (0, Image::default())
        };
        recovery.generation = generation;
        let contents = if journal_path.exists() {
            Some(file::read_journal(&journal_path)?)
        } else {
            recovery.journal_recreated = !recovery.created;
            None
        };
        let mut next_seq = 1;
        // The good length of a journal that belongs to this snapshot.
        let mut keep_journal = None;
        if let Some(c) = contents {
            if c.generation > generation {
                return Err(PersistError::Corrupt {
                    path: journal_path,
                    reason: format!(
                        "journal is for snapshot generation {}, newer than the snapshot's {generation}",
                        c.generation
                    ),
                });
            }
            if c.generation < generation {
                recovery.stale_journal_discarded = true;
            } else {
                recovery.records_replayed = c.records.len() as u64;
                recovery.torn_bytes_discarded = c.file_len - c.good_len;
                next_seq += recovery.records_replayed;
                for record in c.records {
                    image.apply(record.ops);
                }
                keep_journal = Some(c.good_len);
            }
        }
        let model = image.to_model().map_err(PersistError::Invalid)?;

        // Now repair: write a first snapshot, start a fresh journal, or cut
        // off a torn record.
        if recovery.created {
            file::write_snapshot(&dir, 0, &image)?;
        } else {
            file::restrict_path(&snapshot_path)?;
        }
        let (journal, journal_len) = match keep_journal {
            Some(good_len) => {
                let journal = file::open_journal(&journal_path)?;
                if recovery.torn_bytes_discarded > 0 {
                    journal
                        .set_len(good_len)
                        .and_then(|()| journal.sync_all())
                        .map_err(io_err(&journal_path))?;
                }
                (journal, good_len)
            }
            None => (file::create_journal(&dir, generation)?, JOURNAL_HEADER_LEN),
        };

        let mut store = Self {
            dir,
            options,
            journal,
            journal_len,
            generation,
            next_seq,
            recorded: image,
            recovery,
            unfinished_compaction: false,
        };
        store.compact_if_due()?;
        Ok((store, model))
    }

    /// What [`open`](Self::open) found and did.
    pub fn recovery(&self) -> &Recovery {
        &self.recovery
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Generation of the current snapshot. Each compaction adds one.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Current journal length in bytes, header included.
    pub fn journal_len(&self) -> u64 {
        self.journal_len
    }

    /// Makes `model`'s current state durable: appends one journal record with
    /// everything that changed since the last call, and fsyncs it. Returns
    /// whether anything changed. Call it after every model operation, or
    /// batch of operations that should be restored together.
    ///
    /// A change too large for one journal record goes into a new snapshot
    /// instead. Compacts afterwards if the journal is due. If writing fails,
    /// the state is as of the last successful call, and the next call
    /// records the changes again. After a failed append or compaction the
    /// journal can't be trusted, so the next call writes a snapshot rather
    /// than appending.
    pub fn record<H>(&mut self, model: &Model<H>) -> Result<bool, PersistError> {
        let next = Image::of(model);
        let ops = self.recorded.diff(&next);
        if ops.is_empty() {
            // Nothing new, but a failed compaction may have left a snapshot
            // ahead of the recorded state; finish it before reporting success.
            if self.unfinished_compaction {
                self.compact()?;
            }
            return Ok(false);
        }
        let record = Record {
            seq: self.next_seq,
            ops,
        };
        let frame = file::frame(&record, self.options.compact_after_bytes);
        let Some(frame) = frame.filter(|_| !self.unfinished_compaction) else {
            let previous = std::mem::replace(&mut self.recorded, next);
            if let Err(e) = self.compact() {
                self.recorded = previous;
                return Err(e);
            }
            return Ok(true);
        };
        let written = self
            .journal
            .write_all(&frame)
            .and_then(|()| self.journal.sync_data());
        if let Err(source) = written {
            // Part of the frame may be on disk; appending after it would make
            // recovery refuse the journal.
            self.unfinished_compaction = true;
            return Err(PersistError::Io {
                path: self.dir.join(JOURNAL_FILE),
                source,
            });
        }
        self.journal_len += frame.len() as u64;
        self.next_seq += 1;
        self.recorded = next;
        self.compact_if_due()?;
        Ok(true)
    }

    /// Writes a snapshot of the last recorded state with the next generation
    /// and starts an empty journal. Call [`record`](Self::record) first to
    /// include the latest changes.
    ///
    /// If it fails, the next [`record`](Self::record) compacts again instead
    /// of appending: the new snapshot may already be in place, which would
    /// make anything appended to the old journal stale.
    pub fn compact(&mut self) -> Result<(), PersistError> {
        self.unfinished_compaction = true;
        let generation = self.generation + 1;
        file::write_snapshot(&self.dir, generation, &self.recorded)?;
        // A crash here leaves the old journal, which recovery sees as stale.
        self.journal = file::create_journal(&self.dir, generation)?;
        self.journal_len = JOURNAL_HEADER_LEN;
        self.generation = generation;
        self.next_seq = 1;
        self.unfinished_compaction = false;
        Ok(())
    }

    fn compact_if_due(&mut self) -> Result<(), PersistError> {
        if self.journal_len > self.options.compact_after_bytes {
            self.compact()?;
        }
        Ok(())
    }
}
