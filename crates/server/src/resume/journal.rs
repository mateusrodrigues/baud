//! The resume journal: every block's resume records, kept across restarts.
//!
//! `resume.journal` in the server's state directory, next to the snapshot.
//! Each change to a block's records is appended and fsynced before its
//! event is published, because a crash gives no chance to save; so is the
//! mark that a record is about to be tried, before its program starts, so a
//! crash while resuming never runs it again.
//!
//! The file starts with [`MAGIC`]; each entry is a length (u32 LE), a CRC-32
//! of those four bytes, a CRC-32 of the payload, then the payload: one JSON
//! [`Entry`]. Reading stops at the first entry that is cut short or fails a
//! check, and the file is truncated there: records after damage are lost,
//! never made up.
//!
//! The file is created 0600 (in the 0700 state directory). One that isn't a
//! regular file owned by the server's user, or that others can read or
//! write, is not read: nothing resumes, and it is replaced by an empty one.
//! A record accepted for another user is dropped on load.
//!
//! Records are stored as they are: `argv` and `cwd` in the clear, in a file
//! only the user can read. Sealing entries under a key from the OS
//! keystore is #72.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use baud_osc::resume::{CwdSource, Owner, ResumeRecord};
use serde::{Deserialize, Serialize};

use crate::model::BlockId;

/// The journal's name in the server's state directory.
pub const JOURNAL_FILE: &str = "resume.journal";
/// The first bytes of a journal (format version 1).
pub const MAGIC: &[u8; 8] = b"BAUDRSM1";
/// Past this size, the journal is rewritten with only the records that
/// still exist.
pub const COMPACT_AFTER: u64 = 1 << 20;
/// Larger entries are damage, not allocated.
const MAX_ENTRY: u32 = 4 << 20;
const FRAME_HEADER: usize = 12;

/// One change, as stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Entry {
    /// A record was stored or replaced.
    Set {
        block: BlockId,
        record: StoredRecord,
    },
    /// A record was removed.
    Remove { block: BlockId, owner: (i32, u64) },
    /// A record is about to be tried.
    Attempted { block: BlockId, owner: (i32, u64) },
    /// Every record of a block went with it.
    Drop { block: BlockId },
}

impl Entry {
    pub fn set(block: BlockId, record: &ResumeRecord) -> Self {
        Self::Set {
            block,
            record: StoredRecord::from(record),
        }
    }

    pub fn remove(block: BlockId, owner: Owner) -> Self {
        Self::Remove {
            block,
            owner: (owner.pid, owner.start_time),
        }
    }

    pub fn attempted(block: BlockId, owner: Owner) -> Self {
        Self::Attempted {
            block,
            owner: (owner.pid, owner.start_time),
        }
    }
}

/// A [`ResumeRecord`] as stored. The folder is kept as bytes, since it
/// needn't be UTF-8.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredRecord {
    owner: (i32, u64),
    ancestors: Vec<(i32, u64)>,
    argv: Vec<String>,
    cwd: Option<Vec<u8>>,
    cwd_source: Option<String>,
    uid: u32,
    first_on_pty: bool,
    accepted_at: u64,
    attempted: bool,
}

impl std::fmt::Debug for StoredRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredRecord")
            .field("owner", &self.owner)
            .field("argv", &format_args!("<{} elements>", self.argv.len()))
            .finish_non_exhaustive()
    }
}

fn owner((pid, start_time): (i32, u64)) -> Owner {
    Owner { pid, start_time }
}

impl From<&ResumeRecord> for StoredRecord {
    fn from(r: &ResumeRecord) -> Self {
        Self {
            owner: (r.owner.pid, r.owner.start_time),
            ancestors: r.ancestors.iter().map(|o| (o.pid, o.start_time)).collect(),
            argv: r.argv.clone(),
            cwd: r.cwd.as_ref().map(|c| c.as_os_str().as_bytes().to_vec()),
            cwd_source: r.cwd_source.map(|s| s.as_str().to_owned()),
            uid: r.uid,
            first_on_pty: r.first_on_pty,
            accepted_at: r.accepted_at,
            attempted: r.attempted,
        }
    }
}

impl From<StoredRecord> for ResumeRecord {
    fn from(r: StoredRecord) -> Self {
        Self {
            owner: owner(r.owner),
            ancestors: r.ancestors.into_iter().map(owner).collect(),
            argv: r.argv,
            cwd: r
                .cwd
                .map(|c| PathBuf::from(std::ffi::OsString::from_vec(c))),
            cwd_source: match r.cwd_source.as_deref() {
                Some("report") => Some(CwdSource::Report),
                Some("process") => Some(CwdSource::Process),
                _ => None,
            },
            uid: r.uid,
            first_on_pty: r.first_on_pty,
            accepted_at: r.accepted_at,
            attempted: r.attempted,
        }
    }
}

/// Every block's records, by owner.
pub type Records = BTreeMap<BlockId, BTreeMap<Owner, ResumeRecord>>;

/// What opening the journal found.
#[derive(Debug, Default)]
pub struct Loaded {
    pub records: Records,
    /// Something to log: the file wasn't trusted, was damaged, or held
    /// another user's records.
    pub warnings: Vec<String>,
}

/// The open journal.
#[derive(Debug)]
pub struct Journal {
    dir: PathBuf,
    file: File,
    len: u64,
    /// A failed append couldn't be cut back off, so a torn entry may sit at
    /// `len`: anything appended after it would be lost on the next load.
    /// Appends fail until a [`rewrite`](Self::rewrite) succeeds.
    poisoned: bool,
}

impl Journal {
    /// Opens (or creates) the journal in `dir`, the server's state
    /// directory, and reads it. Only a failure to create or write a usable
    /// journal is an error; what can't be trusted is left out of the
    /// records and named in the warnings.
    pub fn open(dir: &Path, uid: u32) -> io::Result<(Self, Loaded)> {
        let path = dir.join(JOURNAL_FILE);
        let mut loaded = Loaded::default();
        let opened = OpenOptions::new()
            .read(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path);
        let mut file = match opened {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok((Self::create(dir)?, loaded));
            }
            // A symlink (ELOOP) or anything else odd: not ours to read.
            Err(e) => {
                loaded
                    .warnings
                    .push(format!("{} not read: {e}; nothing resumes", path.display()));
                return Ok((Self::create(dir)?, loaded));
            }
        };
        let meta = file.metadata()?;
        let mode = meta.permissions().mode() & 0o7777;
        let untrusted = if !meta.is_file() {
            Some("it isn't a regular file".to_owned())
        } else if meta.uid() != uid {
            Some(format!("it belongs to uid {}", meta.uid()))
        } else if mode & 0o077 != 0 {
            Some(format!("its mode {mode:04o} lets others open it"))
        } else {
            None
        };
        if let Some(why) = untrusted {
            loaded.warnings.push(format!(
                "{} not read: {why}; nothing resumes, and it is replaced",
                path.display()
            ));
            return Ok((Self::create(dir)?, loaded));
        }

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let (entries, good) = match bytes.get(..MAGIC.len()) {
            Some(m) if m == MAGIC => read_entries(&bytes),
            _ if bytes.is_empty() => (Vec::new(), 0),
            _ => {
                loaded.warnings.push(format!(
                    "{} is not a resume journal; nothing resumes, and it is replaced",
                    path.display()
                ));
                return Ok((Self::create(dir)?, loaded));
            }
        };
        if good < bytes.len() {
            loaded.warnings.push(format!(
                "{}: dropped {} damaged bytes at its end",
                path.display(),
                bytes.len() - good
            ));
        }
        let mut journal = Self {
            dir: dir.to_owned(),
            file,
            len: good as u64,
            poisoned: false,
        };
        if bytes.is_empty() {
            journal.file.write_all(MAGIC)?;
            journal.file.sync_all()?;
            journal.len = MAGIC.len() as u64;
        } else if good < bytes.len() {
            journal.file.set_len(good as u64)?;
            journal.file.sync_all()?;
        }
        journal.file.seek(SeekFrom::End(0))?;

        let mut others = 0;
        for entry in entries {
            apply(&mut loaded.records, entry);
        }
        for records in loaded.records.values_mut() {
            let before = records.len();
            records.retain(|_, r| r.uid == uid);
            others += before - records.len();
        }
        loaded.records.retain(|_, r| !r.is_empty());
        if others > 0 {
            loaded.warnings.push(format!(
                "{}: dropped {others} records accepted for another user",
                path.display()
            ));
        }
        Ok((journal, loaded))
    }

    /// A new, empty journal in place of whatever was there.
    fn create(dir: &Path) -> io::Result<Self> {
        let mut journal = Self {
            dir: dir.to_owned(),
            file: replace(dir, MAGIC)?,
            len: MAGIC.len() as u64,
            poisoned: false,
        };
        journal.file.seek(SeekFrom::End(0))?;
        Ok(journal)
    }

    /// Appends `entries` and fsyncs them, as one write.
    pub fn append(&mut self, entries: &[Entry]) -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        if self.poisoned {
            return Err(io::Error::other(
                "an earlier append left a torn entry; waiting for a rewrite",
            ));
        }
        let mut out = Vec::new();
        for e in entries {
            out.extend(frame(e));
        }
        if let Err(e) = self
            .file
            .write_all(&out)
            .and_then(|()| self.file.sync_data())
        {
            // Don't leave half an entry for the next append to follow; if
            // that fails too, append nothing more until a rewrite.
            if self.file.set_len(self.len).is_err() {
                self.poisoned = true;
            }
            return Err(e);
        }
        self.len += out.len() as u64;
        Ok(())
    }

    /// Whether the journal has grown past [`COMPACT_AFTER`].
    pub fn wants_compacting(&self) -> bool {
        self.len > COMPACT_AFTER
    }

    /// Replaces the journal, atomically, with one holding only `records`.
    pub fn rewrite<'a>(
        &mut self,
        records: impl IntoIterator<Item = (BlockId, &'a ResumeRecord)>,
    ) -> io::Result<()> {
        let mut bytes = MAGIC.to_vec();
        for (block, record) in records {
            bytes.extend(frame(&Entry::set(block, record)));
        }
        let mut file = replace(&self.dir, &bytes)?;
        file.seek(SeekFrom::End(0))?;
        self.file = file;
        self.len = bytes.len() as u64;
        self.poisoned = false;
        Ok(())
    }
}

/// Folds one entry into the records.
fn apply(records: &mut Records, entry: Entry) {
    match entry {
        Entry::Set { block, record } => {
            let record = ResumeRecord::from(record);
            records
                .entry(block)
                .or_default()
                .insert(record.owner, record);
        }
        Entry::Remove { block, owner: o } => {
            if let Some(r) = records.get_mut(&block) {
                r.remove(&owner(o));
            }
        }
        Entry::Attempted { block, owner: o } => {
            if let Some(r) = records.get_mut(&block).and_then(|r| r.get_mut(&owner(o))) {
                r.attempted = true;
            }
        }
        Entry::Drop { block } => {
            records.remove(&block);
        }
    }
}

fn frame(entry: &Entry) -> Vec<u8> {
    let payload = serde_json::to_vec(entry).expect("entries serialize");
    let len = u32::try_from(payload.len()).expect("an entry fits in 4 GiB");
    let mut out = Vec::with_capacity(FRAME_HEADER + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(&len.to_le_bytes()).to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

/// The entries of a journal that starts with [`MAGIC`], and how many of its
/// bytes are good.
fn read_entries(bytes: &[u8]) -> (Vec<Entry>, usize) {
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
    let mut pos = MAGIC.len();
    let mut entries = Vec::new();
    while bytes.len() - pos >= FRAME_HEADER {
        let len = u32_at(pos);
        if crc32fast::hash(&bytes[pos..pos + 4]) != u32_at(pos + 4) || len > MAX_ENTRY {
            break;
        }
        let start = pos + FRAME_HEADER;
        let Some(payload) = bytes.get(start..start + len as usize) else {
            break;
        };
        if crc32fast::hash(payload) != u32_at(pos + 8) {
            break;
        }
        let Ok(entry) = serde_json::from_slice::<Entry>(payload) else {
            break;
        };
        entries.push(entry);
        pos = start + len as usize;
    }
    (entries, pos)
}

/// Writes `bytes` to a new 0600 file and renames it over the journal,
/// fsyncing the file and the directory. Returns the new file, open for
/// appending.
fn replace(dir: &Path, bytes: &[u8]) -> io::Result<File> {
    let path = dir.join(JOURNAL_FILE);
    let temp = dir.join(format!(".{JOURNAL_FILE}.tmp"));
    let _ = fs::remove_file(&temp);
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temp)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temp, &path))
        .and_then(|()| File::open(dir)?.sync_all());
    if let Err(e) = written {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let p =
                std::env::temp_dir().join(format!("baud-journal-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir(&p).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
            Self(p)
        }

        fn file(&self) -> PathBuf {
            self.0.join(JOURNAL_FILE)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn uid() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    fn record(pid: i32, argv: &[&str]) -> ResumeRecord {
        ResumeRecord {
            owner: Owner { pid, start_time: 7 },
            ancestors: vec![Owner {
                pid: 1,
                start_time: 0,
            }],
            argv: argv.iter().map(|&a| a.to_owned()).collect(),
            cwd: Some(PathBuf::from(std::ffi::OsString::from_vec(
                b"/home/u/\xff".to_vec(),
            ))),
            cwd_source: Some(CwdSource::Process),
            uid: uid(),
            first_on_pty: true,
            accepted_at: 42,
            attempted: false,
        }
    }

    fn reopen(d: &Dir) -> Loaded {
        Journal::open(&d.0, uid()).unwrap().1
    }

    #[test]
    fn changes_survive_a_reopen() {
        let d = Dir::new("reopen");
        let (a, b) = (BlockId::new(), BlockId::new());
        let (mut j, loaded) = Journal::open(&d.0, uid()).unwrap();
        assert!(loaded.records.is_empty() && loaded.warnings.is_empty());
        let mode = fs::metadata(d.file()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let one = record(10, &["nvim", "-S", "x"]);
        let two = record(11, &["lazygit"]);
        j.append(&[Entry::set(a, &one), Entry::set(a, &two)])
            .unwrap();
        j.append(&[Entry::set(b, &one), Entry::attempted(a, one.owner)])
            .unwrap();
        j.append(&[Entry::remove(a, two.owner)]).unwrap();
        drop(j);
        let loaded = reopen(&d);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let mut tried = one.clone();
        tried.attempted = true;
        assert_eq!(
            loaded.records,
            Records::from([
                (a, BTreeMap::from([(one.owner, tried)])),
                (b, BTreeMap::from([(one.owner, one.clone())])),
            ])
        );
        // And appending after a reopen continues the same file.
        let (mut j, _) = Journal::open(&d.0, uid()).unwrap();
        j.append(&[Entry::Drop { block: a }]).unwrap();
        drop(j);
        assert_eq!(reopen(&d).records.keys().collect::<Vec<_>>(), [&b]);
    }

    #[test]
    fn a_torn_end_is_cut_off() {
        let d = Dir::new("torn");
        let a = BlockId::new();
        let (mut j, _) = Journal::open(&d.0, uid()).unwrap();
        j.append(&[Entry::set(a, &record(10, &["nvim"]))]).unwrap();
        j.append(&[Entry::set(a, &record(11, &["htop"]))]).unwrap();
        drop(j);
        let len = fs::metadata(d.file()).unwrap().len();
        let f = OpenOptions::new().write(true).open(d.file()).unwrap();
        f.set_len(len - 3).unwrap();
        let loaded = reopen(&d);
        assert_eq!(loaded.records[&a].len(), 1);
        assert_eq!(loaded.warnings.len(), 1, "{:?}", loaded.warnings);
        // It was truncated, so the next open is clean.
        assert!(reopen(&d).warnings.is_empty());
        // A flipped payload byte stops reading there too.
        let mut bytes = fs::read(d.file()).unwrap();
        let last = bytes.len() - 2;
        bytes[last] ^= 1;
        fs::write(d.file(), &bytes).unwrap();
        assert!(reopen(&d).records.is_empty());
    }

    #[test]
    fn an_untrusted_file_is_not_read() {
        let d = Dir::new("untrusted");
        let a = BlockId::new();
        let (mut j, _) = Journal::open(&d.0, uid()).unwrap();
        j.append(&[Entry::set(a, &record(10, &["nvim"]))]).unwrap();
        drop(j);
        fs::set_permissions(d.file(), fs::Permissions::from_mode(0o644)).unwrap();
        let loaded = reopen(&d);
        assert!(loaded.records.is_empty());
        assert!(loaded.warnings[0].contains("0644"), "{:?}", loaded.warnings);
        // Replaced by an empty, private journal.
        let mode = fs::metadata(d.file()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(reopen(&d).warnings.is_empty());

        // Another user's file (as far as this check knows).
        let (mut j, _) = Journal::open(&d.0, uid()).unwrap();
        j.append(&[Entry::set(a, &record(10, &["nvim"]))]).unwrap();
        drop(j);
        let loaded = Journal::open(&d.0, uid().wrapping_add(1)).unwrap().1;
        assert!(loaded.records.is_empty());
        assert!(loaded.warnings[0].contains("belongs to uid"));

        // A symlink is not followed.
        fs::remove_file(d.file()).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.file()).unwrap();
        let loaded = reopen(&d);
        assert!(loaded.records.is_empty() && !loaded.warnings.is_empty());
        assert!(!fs::symlink_metadata(d.file()).unwrap().is_symlink());

        // Not a journal at all.
        fs::write(d.file(), b"hello").unwrap();
        assert!(!reopen(&d).warnings.is_empty());
    }

    #[test]
    fn records_of_another_user_are_dropped() {
        let d = Dir::new("other-user");
        let a = BlockId::new();
        let mut theirs = record(10, &["nvim"]);
        theirs.uid = uid().wrapping_add(1);
        let (mut j, _) = Journal::open(&d.0, uid()).unwrap();
        j.append(&[
            Entry::set(a, &theirs),
            Entry::set(a, &record(11, &["htop"])),
        ])
        .unwrap();
        drop(j);
        let loaded = reopen(&d);
        assert_eq!(loaded.records[&a].len(), 1);
        assert!(loaded.warnings[0].contains("another user"));
    }

    #[test]
    fn a_poisoned_journal_appends_nothing_until_rewritten() {
        let d = Dir::new("poisoned");
        let a = BlockId::new();
        let r = record(10, &["nvim"]);
        let (mut j, _) = Journal::open(&d.0, uid()).unwrap();
        j.poisoned = true;
        assert!(j.append(&[Entry::set(a, &r)]).is_err());
        j.rewrite([]).unwrap();
        j.append(&[Entry::set(a, &r)]).unwrap();
        drop(j);
        assert_eq!(reopen(&d).records[&a].len(), 1);
    }

    #[test]
    fn rewriting_keeps_only_what_is_given() {
        let d = Dir::new("rewrite");
        let a = BlockId::new();
        let keep = record(10, &["nvim"]);
        let (mut j, _) = Journal::open(&d.0, uid()).unwrap();
        for i in 0..100 {
            j.append(&[Entry::set(a, &record(1000 + i, &["x"]))])
                .unwrap();
        }
        j.rewrite([(a, &keep)]).unwrap();
        j.append(&[Entry::attempted(a, keep.owner)]).unwrap();
        drop(j);
        let loaded = reopen(&d);
        assert_eq!(loaded.records[&a].len(), 1);
        assert!(loaded.records[&a][&keep.owner].attempted);
        let mode = fs::metadata(d.file()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
