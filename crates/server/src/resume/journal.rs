//! The resume journal: every block's resume records, kept across restarts.
//!
//! `resume.journal` in the server's state directory, next to the snapshot.
//! Each change to a block's records is appended and fsynced before its
//! event is published, because a crash gives no chance to save; so is the
//! mark that a record is about to be tried, before its program starts, so a
//! crash while resuming never runs it again.
//!
//! # Format
//!
//! The file starts with a [`HEADER_LEN`]-byte header: [`MAGIC`], the
//! [`Source`] of the key it is sealed under (one byte), seven zero bytes,
//! the key's [`check`](JournalKey::check) and 16 random bytes that name this
//! file. Each entry follows as a length (u32 LE), a CRC-32 of those four
//! bytes, a CRC-32 of the payload, then the payload: a 12-byte random nonce
//! and one JSON [`Entry`] sealed with ChaCha20-Poly1305 under the journal
//! key ([`super::key`]). The associated data is the header and the entry's
//! index in the file (u64 LE, from 0), so an entry can't be moved within a
//! file or into another one. Every rewrite starts a new file with a new
//! name.
//!
//! Reading stops at the first entry that is cut short, fails a check or
//! doesn't open, and the file is truncated there: records after damage are
//! lost, never made up. A journal sealed under a key the server doesn't
//! have is not read: nothing resumes, and it is replaced by an empty one.
//! A journal of the earlier, unsealed format ([`PLAIN_MAGIC`]: the same
//! entries with a bare JSON payload) is read once and sealed at once.
//!
//! The file is created 0600 (in the 0700 state directory). One that isn't a
//! regular file owned by the server's user, or that others can read or
//! write, is not read: nothing resumes, and it is replaced by an empty one.
//! A record accepted for another user is dropped on load.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use aws_lc_rs::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use baud_osc::resume::{CwdSource, Owner, ResumeRecord};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::key::{JournalKey, Keys, Source, untrusted};
use crate::model::BlockId;

/// The journal's name in the server's state directory.
pub const JOURNAL_FILE: &str = "resume.journal";
/// The first bytes of a sealed journal (format version 2).
pub const MAGIC: &[u8; 8] = b"BAUDRSM2";
/// The first bytes of an unsealed journal (format version 1), which is
/// only read, to seal it.
pub const PLAIN_MAGIC: &[u8; 8] = b"BAUDRSM1";
/// The length of a sealed journal's header.
pub const HEADER_LEN: usize = 40;
/// Past this size, the journal is rewritten with only the records that
/// still exist.
pub const COMPACT_AFTER: u64 = 1 << 20;
/// Larger entries are damage, not allocated.
const MAX_ENTRY: u32 = 4 << 20;
const FRAME_HEADER: usize = 12;
const TAG_LEN: usize = 16;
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
    /// Something to log: the file wasn't trusted, was damaged, was sealed
    /// under another key or not at all, or held another user's records.
    pub warnings: Vec<String>,
}

/// Seals and opens one journal file's entries.
struct Sealer {
    key: LessSafeKey,
    header: [u8; HEADER_LEN],
    /// The index of the next entry.
    next: u64,
}

impl Sealer {
    /// A new file's: its header names it with fresh random bytes.
    fn new(key: &JournalKey) -> io::Result<Self> {
        let mut header = [0u8; HEADER_LEN];
        header[..8].copy_from_slice(MAGIC);
        header[8] = key.source().to_byte();
        header[16..24].copy_from_slice(&key.check());
        getrandom::fill(&mut header[24..])
            .map_err(|e| io::Error::other(format!("no randomness: {e}")))?;
        Self::with_header(key, header)
    }

    fn with_header(key: &JournalKey, header: [u8; HEADER_LEN]) -> io::Result<Self> {
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, key.expose())
            .map_err(|_| io::Error::other("the journal key was refused"))?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
            header,
            next: 0,
        })
    }

    fn aad(&self, index: u64) -> [u8; HEADER_LEN + 8] {
        let mut aad = [0u8; HEADER_LEN + 8];
        aad[..HEADER_LEN].copy_from_slice(&self.header);
        aad[HEADER_LEN..].copy_from_slice(&index.to_le_bytes());
        aad
    }

    /// `entry`, sealed as the next entry and framed.
    fn seal(&mut self, entry: &Entry) -> io::Result<Vec<u8>> {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(format!("no randomness: {e}")))?;
        let mut sealed = Zeroizing::new(serde_json::to_vec(entry).expect("entries serialize"));
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(self.aad(self.next)),
                &mut *sealed,
            )
            .map_err(|_| io::Error::other("sealing a journal entry failed"))?;
        self.next += 1;
        let mut payload = Vec::with_capacity(NONCE_LEN + sealed.len());
        payload.extend_from_slice(&nonce);
        payload.extend_from_slice(&sealed);
        Ok(frame(&payload))
    }

    /// The entry a frame's payload holds, if it opens as the next one.
    fn open(&mut self, payload: &[u8]) -> Option<Entry> {
        if payload.len() < NONCE_LEN + TAG_LEN {
            return None;
        }
        let (nonce, sealed) = payload.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut buf = Zeroizing::new(sealed.to_vec());
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(self.aad(self.next)), &mut buf)
            .ok()?;
        let entry = serde_json::from_slice(plain).ok()?;
        self.next += 1;
        Some(entry)
    }
}

impl std::fmt::Debug for Sealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sealer")
            .field("next", &self.next)
            .finish_non_exhaustive()
    }
}

/// The open journal.
#[derive(Debug)]
pub struct Journal {
    dir: PathBuf,
    file: File,
    len: u64,
    key: JournalKey,
    sealer: Sealer,
    /// A failed append couldn't be cut back off, so a torn entry may sit at
    /// `len`: anything appended after it would be lost on the next load.
    /// Appends fail until a [`rewrite`](Self::rewrite) succeeds.
    poisoned: bool,
}

/// The [`Source`] of the key the journal in `dir` is sealed under, if
/// there is a sealed journal there that the server would read.
pub fn sealed_with(dir: &Path, uid: u32) -> Option<Source> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(dir.join(JOURNAL_FILE))
        .ok()?;
    if untrusted(&file, uid).is_some() {
        return None;
    }
    let mut header = [0u8; HEADER_LEN];
    (&file).read_exact(&mut header).ok()?;
    (header[..8] == MAGIC[..])
        .then(|| Source::from_byte(header[8]))
        .flatten()
}

impl Journal {
    /// Opens (or creates) the journal in `dir`, the server's state
    /// directory, and reads it with `keys`. A journal sealed under one of
    /// the old keys, or not sealed at all, is sealed again under the new
    /// one before this returns. Only a failure to create or write a usable
    /// journal is an error; what can't be trusted is left out of the
    /// records and named in the warnings.
    pub fn open(dir: &Path, uid: u32, keys: &Keys) -> io::Result<(Self, Loaded)> {
        let path = dir.join(JOURNAL_FILE);
        let mut loaded = Loaded::default();
        let opened = OpenOptions::new()
            .read(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path);
        let mut file = match opened {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok((Self::create(dir, &keys.seal)?, loaded));
            }
            // A symlink (ELOOP) or anything else odd: not ours to read.
            Err(e) => {
                loaded
                    .warnings
                    .push(format!("{} not read: {e}; nothing resumes", path.display()));
                return Ok((Self::create(dir, &keys.seal)?, loaded));
            }
        };
        if let Some(why) = untrusted(&file, uid) {
            loaded.warnings.push(format!(
                "{} not read: {why}; nothing resumes, and it is replaced",
                path.display()
            ));
            return Ok((Self::create(dir, &keys.seal)?, loaded));
        }

        // Plaintext only if the file is of the unsealed format.
        let mut bytes = Zeroizing::new(Vec::new());
        file.read_to_end(&mut bytes)?;
        let (entries, good, reseal, sealer) = if bytes.is_empty() {
            return Ok((Self::create(dir, &keys.seal)?, loaded));
        } else if bytes.starts_with(MAGIC) && bytes.len() >= HEADER_LEN {
            let header: [u8; HEADER_LEN] = bytes[..HEADER_LEN].try_into().expect("checked");
            let check = &header[16..24];
            let Some(key) = std::iter::once(&keys.seal)
                .chain(&keys.old)
                .find(|k| k.check()[..] == *check)
            else {
                loaded.warnings.push(format!(
                    "{} is sealed under a key this server doesn't have; nothing resumes, and \
                     it is replaced",
                    path.display()
                ));
                return Ok((Self::create(dir, &keys.seal)?, loaded));
            };
            let mut sealer = Sealer::with_header(key, header)?;
            let (entries, good) = read_entries(&bytes, HEADER_LEN, |p| sealer.open(p));
            let reseal = !std::ptr::eq(key, &keys.seal);
            (entries, good, reseal, Some(sealer))
        } else if bytes.starts_with(PLAIN_MAGIC) {
            let (entries, good) = read_entries(&bytes, PLAIN_MAGIC.len(), |p| {
                serde_json::from_slice(p).ok()
            });
            (entries, good, true, None)
        } else {
            loaded.warnings.push(format!(
                "{} is not a resume journal; nothing resumes, and it is replaced",
                path.display()
            ));
            return Ok((Self::create(dir, &keys.seal)?, loaded));
        };
        if good < bytes.len() {
            loaded.warnings.push(format!(
                "{}: dropped {} damaged bytes at its end",
                path.display(),
                bytes.len() - good
            ));
        }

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

        let journal = match sealer {
            Some(sealer) if !reseal => {
                if good < bytes.len() {
                    file.set_len(good as u64)?;
                    file.sync_all()?;
                }
                file.seek(SeekFrom::End(0))?;
                Self {
                    dir: dir.to_owned(),
                    file,
                    len: good as u64,
                    key: keys.seal.clone(),
                    sealer,
                    poisoned: false,
                }
            }
            _ => {
                // One atomic replace: the old journal stays until the new
                // one holds its records.
                let journal = Self::write_new(
                    dir,
                    &keys.seal,
                    loaded
                        .records
                        .iter()
                        .flat_map(|(b, rs)| rs.values().map(move |r| (*b, r))),
                )?;
                loaded.warnings.push(format!(
                    "{}: sealed under the {} key",
                    path.display(),
                    match keys.seal.source() {
                        Source::Keystore => "keystore's",
                        Source::File => "key file's",
                    }
                ));
                journal
            }
        };
        Ok((journal, loaded))
    }

    /// A new, empty journal in place of whatever was there.
    fn create(dir: &Path, key: &JournalKey) -> io::Result<Self> {
        Self::write_new(dir, key, [])
    }

    /// A new journal file holding only `records`, sealed under `key`,
    /// swapped atomically into place of whatever was there.
    fn write_new<'a>(
        dir: &Path,
        key: &JournalKey,
        records: impl IntoIterator<Item = (BlockId, &'a ResumeRecord)>,
    ) -> io::Result<Self> {
        let mut sealer = Sealer::new(key)?;
        let mut bytes = sealer.header.to_vec();
        for (block, record) in records {
            bytes.extend(sealer.seal(&Entry::set(block, record))?);
        }
        let mut file = replace(dir, &bytes)?;
        file.seek(SeekFrom::End(0))?;
        Ok(Self {
            dir: dir.to_owned(),
            file,
            len: bytes.len() as u64,
            key: key.clone(),
            sealer,
            poisoned: false,
        })
    }

    /// The key new entries are sealed under.
    pub fn key(&self) -> &JournalKey {
        &self.key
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
        let next = self.sealer.next;
        let mut out = Vec::new();
        for e in entries {
            match self.sealer.seal(e) {
                Ok(framed) => out.extend(framed),
                Err(err) => {
                    self.sealer.next = next;
                    return Err(err);
                }
            }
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
            self.sealer.next = next;
            return Err(e);
        }
        self.len += out.len() as u64;
        Ok(())
    }

    /// Whether the journal has grown past [`COMPACT_AFTER`].
    pub fn wants_compacting(&self) -> bool {
        self.len > COMPACT_AFTER
    }

    /// Replaces the journal, atomically, with a new file holding only
    /// `records`.
    pub fn rewrite<'a>(
        &mut self,
        records: impl IntoIterator<Item = (BlockId, &'a ResumeRecord)>,
    ) -> io::Result<()> {
        *self = Self::write_new(&self.dir, &self.key, records)?;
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

fn frame(payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).expect("an entry fits in 4 GiB");
    let mut out = Vec::with_capacity(FRAME_HEADER + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(&len.to_le_bytes()).to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// The entries framed in `bytes` from `pos` on, each payload turned into
/// one by `decode`, and how many of the bytes are good.
fn read_entries(
    bytes: &[u8],
    mut pos: usize,
    mut decode: impl FnMut(&[u8]) -> Option<Entry>,
) -> (Vec<Entry>, usize) {
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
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
        let Some(entry) = decode(payload) else {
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
    use std::os::unix::fs::PermissionsExt;

    struct Dir(PathBuf, JournalKey);

    impl Dir {
        fn new(name: &str) -> Self {
            let p =
                std::env::temp_dir().join(format!("baud-journal-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir(&p).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
            Self(p, JournalKey::generate(Source::File).unwrap())
        }

        fn keys(&self) -> Keys {
            keys(&self.1, &[])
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

    fn keys(seal: &JournalKey, old: &[&JournalKey]) -> Keys {
        Keys {
            seal: seal.clone(),
            old: old.iter().map(|&k| k.clone()).collect(),
            notes: Vec::new(),
            retire: None,
        }
    }

    fn open(d: &Dir) -> (Journal, Loaded) {
        Journal::open(&d.0, uid(), &d.keys()).unwrap()
    }

    fn reopen(d: &Dir) -> Loaded {
        open(d).1
    }

    #[test]
    fn changes_survive_a_reopen() {
        let d = Dir::new("reopen");
        let (a, b) = (BlockId::new(), BlockId::new());
        let (mut j, loaded) = open(&d);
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
        let (mut j, _) = open(&d);
        j.append(&[Entry::Drop { block: a }]).unwrap();
        drop(j);
        assert_eq!(reopen(&d).records.keys().collect::<Vec<_>>(), [&b]);
    }

    #[test]
    fn a_torn_end_is_cut_off() {
        let d = Dir::new("torn");
        let a = BlockId::new();
        let (mut j, _) = open(&d);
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
        let (mut j, _) = open(&d);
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
        let (mut j, _) = open(&d);
        j.append(&[Entry::set(a, &record(10, &["nvim"]))]).unwrap();
        drop(j);
        let loaded = Journal::open(&d.0, uid().wrapping_add(1), &d.keys())
            .unwrap()
            .1;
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
        let (mut j, _) = open(&d);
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
        let (mut j, _) = open(&d);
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
        let (mut j, _) = open(&d);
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

    /// The frames after the header, as (start, end) byte ranges.
    fn frames(bytes: &[u8]) -> Vec<(usize, usize)> {
        let mut pos = HEADER_LEN;
        let mut out = Vec::new();
        while pos < bytes.len() {
            let len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            out.push((pos, pos + FRAME_HEADER + len));
            pos += FRAME_HEADER + len;
        }
        out
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn entries_are_sealed() {
        let d = Dir::new("sealed");
        let a = BlockId::new();
        let (mut j, _) = open(&d);
        let mut r = record(10, &["nvim", "--secret-flag=hunter2"]);
        r.cwd = Some(PathBuf::from("/home/u/private-project"));
        j.append(&[Entry::set(a, &r)]).unwrap();
        j.append(&[Entry::attempted(a, r.owner)]).unwrap();
        drop(j);
        let bytes = fs::read(d.file()).unwrap();
        assert_eq!(&bytes[..8], MAGIC);
        assert_eq!(bytes[8], Source::File.to_byte());
        assert_eq!(bytes[16..24], d.1.check());
        for secret in [&b"hunter2"[..], b"nvim", b"private-project", b"argv"] {
            assert!(!contains(&bytes, secret), "{:?} in the clear", secret);
        }
        assert_eq!(frames(&bytes).len(), 2);
        assert_eq!(sealed_with(&d.0, uid()), Some(Source::File));
        // A rewrite names a new file: a different header.
        let (mut j, loaded) = open(&d);
        assert!(loaded.records[&a][&r.owner].attempted);
        j.rewrite([(a, &r)]).unwrap();
        drop(j);
        let after = fs::read(d.file()).unwrap();
        assert_ne!(after[24..HEADER_LEN], bytes[24..HEADER_LEN]);
        assert_eq!(after[..24], bytes[..24]);
    }

    #[test]
    fn a_journal_sealed_under_another_key_is_replaced() {
        let d = Dir::new("other-key");
        let a = BlockId::new();
        let (mut j, _) = open(&d);
        j.append(&[Entry::set(a, &record(10, &["nvim"]))]).unwrap();
        drop(j);
        let other = JournalKey::generate(Source::Keystore).unwrap();
        let (j, loaded) = Journal::open(&d.0, uid(), &keys(&other, &[])).unwrap();
        assert!(loaded.records.is_empty());
        assert!(
            loaded.warnings[0].contains("key this server doesn't have"),
            "{:?}",
            loaded.warnings
        );
        drop(j);
        // Replaced: an empty journal sealed under the new key.
        assert_eq!(sealed_with(&d.0, uid()), Some(Source::Keystore));
        let (_, loaded) = Journal::open(&d.0, uid(), &keys(&other, &[])).unwrap();
        assert!(loaded.warnings.is_empty() && loaded.records.is_empty());
    }

    #[test]
    fn an_old_key_is_read_once_then_replaced() {
        let d = Dir::new("old-key");
        let a = BlockId::new();
        let r = record(10, &["nvim"]);
        let (mut j, _) = open(&d);
        j.append(&[Entry::set(a, &r)]).unwrap();
        drop(j);
        let new = JournalKey::generate(Source::Keystore).unwrap();
        let (mut j, loaded) = Journal::open(&d.0, uid(), &keys(&new, &[&d.1])).unwrap();
        assert_eq!(loaded.records[&a].len(), 1);
        assert!(loaded.warnings[0].contains("sealed under the keystore's key"));
        j.append(&[Entry::attempted(a, r.owner)]).unwrap();
        drop(j);
        let bytes = fs::read(d.file()).unwrap();
        assert_eq!(bytes[16..24], new.check());
        assert_eq!(bytes[8], Source::Keystore.to_byte());
        // The new key alone reads all of it now.
        let (_, loaded) = Journal::open(&d.0, uid(), &keys(&new, &[])).unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert!(loaded.records[&a][&r.owner].attempted);
    }

    #[test]
    fn an_unsealed_journal_is_read_and_sealed() {
        let d = Dir::new("plain");
        let a = BlockId::new();
        let r = record(10, &["nvim", "-S", "Session.vim"]);
        let mut bytes = PLAIN_MAGIC.to_vec();
        for e in [Entry::set(a, &r), Entry::attempted(a, r.owner)] {
            bytes.extend(frame(&serde_json::to_vec(&e).unwrap()));
        }
        fs::write(d.file(), &bytes).unwrap();
        fs::set_permissions(d.file(), fs::Permissions::from_mode(0o600)).unwrap();
        let (_, loaded) = open(&d);
        assert!(loaded.records[&a][&r.owner].attempted);
        assert!(loaded.warnings[0].contains("sealed under the key file's key"));
        let sealed = fs::read(d.file()).unwrap();
        assert_eq!(&sealed[..8], MAGIC);
        assert!(!contains(&sealed, b"Session.vim"));
        let loaded = reopen(&d);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert!(loaded.records[&a][&r.owner].attempted);
    }

    #[test]
    fn entries_cannot_be_moved_or_spliced() {
        let d = Dir::new("moved");
        let a = BlockId::new();
        let (one, two) = (record(10, &["nvim"]), record(11, &["lazygit"]));
        let (mut j, _) = open(&d);
        j.append(&[Entry::set(a, &one)]).unwrap();
        j.append(&[Entry::set(a, &two)]).unwrap();
        drop(j);
        let bytes = fs::read(d.file()).unwrap();
        let f = frames(&bytes);
        // Swapped: the first frame no longer opens at index 0.
        let mut swapped = bytes[..HEADER_LEN].to_vec();
        swapped.extend(&bytes[f[1].0..f[1].1]);
        swapped.extend(&bytes[f[0].0..f[0].1]);
        fs::write(d.file(), &swapped).unwrap();
        let loaded = reopen(&d);
        assert!(loaded.records.is_empty());
        assert!(
            loaded.warnings[0].contains("damaged"),
            "{:?}",
            loaded.warnings
        );

        // Spliced from another file under the same key: its header differs.
        let e = Dir::new("moved-other");
        let (mut j, _) = Journal::open(&e.0, uid(), &d.keys()).unwrap();
        j.append(&[Entry::set(a, &two)]).unwrap();
        drop(j);
        let theirs = fs::read(e.file()).unwrap();
        let g = frames(&theirs);
        let mut spliced = bytes[..f[0].1].to_vec();
        spliced.extend(&theirs[g[0].0..g[0].1]);
        fs::write(d.file(), &spliced).unwrap();
        let loaded = reopen(&d);
        assert_eq!(loaded.records[&a].keys().collect::<Vec<_>>(), [&one.owner]);

        // A flipped ciphertext byte with its CRC fixed fails to open.
        let (mut j, _) = open(&d);
        j.append(&[Entry::set(a, &two)]).unwrap();
        drop(j);
        let mut bytes = fs::read(d.file()).unwrap();
        let (start, end) = frames(&bytes)[1];
        bytes[end - 1] ^= 1;
        let crc = crc32fast::hash(&bytes[start + FRAME_HEADER..end]);
        bytes[start + 8..start + 12].copy_from_slice(&crc.to_le_bytes());
        fs::write(d.file(), &bytes).unwrap();
        assert_eq!(reopen(&d).records[&a].len(), 1);
    }

    #[test]
    fn sealed_with_reads_only_a_trusted_sealed_journal() {
        let d = Dir::new("sealed-with");
        assert_eq!(sealed_with(&d.0, uid()), None);
        drop(open(&d));
        assert_eq!(sealed_with(&d.0, uid()), Some(Source::File));
        assert_eq!(sealed_with(&d.0, uid().wrapping_add(1)), None);
        fs::set_permissions(d.file(), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(sealed_with(&d.0, uid()), None);
    }
}
