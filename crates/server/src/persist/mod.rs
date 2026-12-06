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
//!   record is a length, a CRC-32 and a JSON list of upserts and removals.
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
//! drops a torn last record (a crash in the middle of an append) and
//! truncates it away. A journal from an older generation, left by a crash
//! between writing a new snapshot and starting its journal, is already in
//! the snapshot and is discarded. Files from another format version are
//! refused, never overwritten.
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
}

impl Store {
    /// Opens the state in `dir`, creating `dir` (0700) and an empty snapshot
    /// and journal (0600) if there are none, and returns the restored model.
    /// Restored blocks have no terminal, and there are no clients.
    pub fn open<H>(
        dir: impl AsRef<Path>,
        options: Options,
    ) -> Result<(Self, Model<H>), PersistError> {
        let dir = dir.as_ref().to_owned();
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
        let (generation, mut image) = if snapshot_path.exists() {
            file::read_snapshot(&snapshot_path)?
        } else if journal_path.exists() {
            return Err(PersistError::Corrupt {
                path: journal_path,
                reason: "journal without a snapshot".into(),
            });
        } else {
            recovery.created = true;
            let image = Image::default();
            file::write_snapshot(&dir, 0, &image)?;
            (0, image)
        };
        recovery.generation = generation;

        let mut next_seq = 1;
        let (journal, journal_len) = if !journal_path.exists() {
            recovery.journal_recreated = !recovery.created;
            (file::create_journal(&dir, generation)?, JOURNAL_HEADER_LEN)
        } else {
            let contents = file::read_journal(&journal_path)?;
            if contents.generation > generation {
                return Err(PersistError::Corrupt {
                    path: journal_path,
                    reason: format!(
                        "journal is for snapshot generation {}, newer than the snapshot's {generation}",
                        contents.generation
                    ),
                });
            }
            if contents.generation < generation {
                recovery.stale_journal_discarded = true;
                (file::create_journal(&dir, generation)?, JOURNAL_HEADER_LEN)
            } else {
                recovery.records_replayed = contents.records.len() as u64;
                next_seq += recovery.records_replayed;
                for record in contents.records {
                    image.apply(record.ops);
                }
                let journal = file::open_journal(&journal_path)?;
                if contents.good_len < contents.file_len {
                    recovery.torn_bytes_discarded = contents.file_len - contents.good_len;
                    journal
                        .set_len(contents.good_len)
                        .and_then(|()| journal.sync_all())
                        .map_err(io_err(&journal_path))?;
                }
                (journal, contents.good_len)
            }
        };

        let model = image.to_model().map_err(PersistError::Invalid)?;
        let mut store = Self {
            dir,
            options,
            journal,
            journal_len,
            generation,
            next_seq,
            recorded: image,
            recovery,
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
    /// Compacts afterwards if the journal is due. If writing fails, the state
    /// is as of the last successful call, and the next call journals the
    /// changes again. A failed compaction leaves the record durable and is
    /// retried on the next call.
    pub fn record<H>(&mut self, model: &Model<H>) -> Result<bool, PersistError> {
        let next = Image::of(model);
        let ops = self.recorded.diff(&next);
        if ops.is_empty() {
            return Ok(false);
        }
        let frame = file::frame(&Record {
            seq: self.next_seq,
            ops,
        });
        let written = self
            .journal
            .write_all(&frame)
            .and_then(|()| self.journal.sync_data());
        if let Err(source) = written {
            // Take back any partial write so later records don't land behind
            // a damaged one, which recovery would treat as the end.
            let _ = self.journal.set_len(self.journal_len);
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
    pub fn compact(&mut self) -> Result<(), PersistError> {
        let generation = self.generation + 1;
        file::write_snapshot(&self.dir, generation, &self.recorded)?;
        // A crash here leaves the old journal, which recovery sees as stale.
        self.journal = file::create_journal(&self.dir, generation)?;
        self.journal_len = JOURNAL_HEADER_LEN;
        self.generation = generation;
        self.next_seq = 1;
        Ok(())
    }

    fn compact_if_due(&mut self) -> Result<(), PersistError> {
        if self.journal_len > self.options.compact_after_bytes {
            self.compact()?;
        }
        Ok(())
    }
}
