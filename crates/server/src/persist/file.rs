//! On-disk formats and file handling: the snapshot, the journal, atomic
//! writes and permissions.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::PersistError;
use super::image::{Image, Op};
use crate::model::{Block, Session, Window};

/// File name of the snapshot inside a server's state directory.
pub const SNAPSHOT_FILE: &str = "snapshot";
/// File name of the journal of changes since the snapshot.
pub const JOURNAL_FILE: &str = "snapshot.journal";

/// Version of the snapshot and journal formats this build reads and writes.
///
/// Bump it whenever the serialized form of a session, window, block or
/// layout changes, or the framing below does.
pub const FORMAT_VERSION: u32 = 1;

const SNAPSHOT_FORMAT: &str = "baud-snapshot";
const JOURNAL_MAGIC: &[u8; 8] = b"BAUDJRNL";
/// Magic, version (u32 LE), generation (u64 LE).
pub const JOURNAL_HEADER_LEN: u64 = 20;
/// Payload length (u32 LE), CRC-32 of those 4 length bytes (u32 LE), CRC-32
/// of the payload (u32 LE). The length has its own checksum so a damaged
/// length can't pass for a record cut short by a crash.
const FRAME_HEADER_LEN: usize = 12;
/// Larger records are treated as damage, not allocated.
const MAX_RECORD_LEN: u32 = 64 << 20;

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> PersistError + '_ {
    move |source| PersistError::Io {
        path: path.to_owned(),
        source,
    }
}

fn corrupt(path: &Path, reason: impl Into<String>) -> PersistError {
    PersistError::Corrupt {
        path: path.to_owned(),
        reason: reason.into(),
    }
}

// ---- Snapshot ----

#[derive(Serialize)]
struct SnapshotOut<'a> {
    format: &'a str,
    version: u32,
    generation: u64,
    sessions: Vec<&'a Session>,
    windows: Vec<&'a Window>,
    blocks: Vec<&'a Block<()>>,
}

/// Read first, so a snapshot from another version is reported as such rather
/// than as unparseable.
#[derive(Deserialize)]
struct SnapshotHeader {
    format: String,
    version: u32,
}

#[derive(Deserialize)]
struct SnapshotIn {
    generation: u64,
    sessions: Vec<Session>,
    windows: Vec<Window>,
    blocks: Vec<Block<()>>,
}

pub fn write_snapshot(dir: &Path, generation: u64, image: &Image) -> Result<(), PersistError> {
    let snapshot = SnapshotOut {
        format: SNAPSHOT_FORMAT,
        version: FORMAT_VERSION,
        generation,
        sessions: image.sessions.values().collect(),
        windows: image.windows.values().collect(),
        blocks: image.blocks.values().collect(),
    };
    let mut bytes = serde_json::to_vec(&snapshot).expect("the model serializes");
    bytes.push(b'\n');
    write_atomic(dir, SNAPSHOT_FILE, &bytes)
}

/// Reads the snapshot: its generation and contents.
pub fn read_snapshot(path: &Path) -> Result<(u64, Image), PersistError> {
    let bytes = fs::read(path).map_err(io_err(path))?;
    let header: SnapshotHeader =
        from_json(&bytes).map_err(|e| corrupt(path, format!("not a snapshot: {e}")))?;
    if header.format != SNAPSHOT_FORMAT {
        return Err(corrupt(path, format!("unknown format {:?}", header.format)));
    }
    check_version(path, header.version)?;
    let s: SnapshotIn = from_json(&bytes).map_err(|e| corrupt(path, e.to_string()))?;
    let image = Image::from_lists(s.sessions, s.windows, s.blocks).map_err(|e| corrupt(path, e))?;
    Ok((s.generation, image))
}

fn check_version(path: &Path, found: u32) -> Result<(), PersistError> {
    if found == FORMAT_VERSION {
        Ok(())
    } else {
        Err(PersistError::UnsupportedVersion {
            path: path.to_owned(),
            found,
            supported: FORMAT_VERSION,
        })
    }
}

// ---- Journal ----

#[derive(Serialize, Deserialize)]
pub struct Record {
    /// 1 for a journal's first record, then counting up.
    pub seq: u64,
    pub ops: Vec<Op>,
}

/// What reading a journal found.
pub struct JournalContents {
    pub generation: u64,
    pub records: Vec<Record>,
    /// Length of the header plus every whole record. Anything after it is a
    /// torn write.
    pub good_len: u64,
    pub file_len: u64,
}

/// Creates an empty journal for `generation`, replacing any old one
/// atomically, and opens it for appending.
pub fn create_journal(dir: &Path, generation: u64) -> Result<File, PersistError> {
    let mut header = Vec::with_capacity(JOURNAL_HEADER_LEN as usize);
    header.extend_from_slice(JOURNAL_MAGIC);
    header.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    header.extend_from_slice(&generation.to_le_bytes());
    write_atomic(dir, JOURNAL_FILE, &header)?;
    open_journal(&dir.join(JOURNAL_FILE))
}

/// Opens an existing journal for appending.
pub fn open_journal(path: &Path) -> Result<File, PersistError> {
    let file = OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(io_err(path))?;
    restrict_file(&file).map_err(io_err(path))?;
    Ok(file)
}

/// Cuts a journal to its first `len` bytes. It opens the file itself, because
/// Windows does not let a handle opened for appending shorten it.
pub fn truncate_journal(path: &Path, len: u64) -> Result<(), PersistError> {
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(io_err(path))?;
    file.set_len(len)
        .and_then(|()| file.sync_all())
        .map_err(io_err(path))
}

/// Reads a journal. What a crash in the middle of an append leaves ends it:
/// a frame cut short by the end of the file, a last frame failing its
/// checksum, or zeros where the rest of a frame should be (a file extended
/// but not yet written). Anything else that doesn't check out is corruption,
/// because dropping it would also drop the whole records that follow.
pub fn read_journal(path: &Path) -> Result<JournalContents, PersistError> {
    let bytes = fs::read(path).map_err(io_err(path))?;
    let header_len = JOURNAL_HEADER_LEN as usize;
    if bytes.len() < header_len || &bytes[..8] != JOURNAL_MAGIC {
        return Err(corrupt(path, "not a journal"));
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes"));
    check_version(path, version)?;
    let generation = u64::from_le_bytes(bytes[12..20].try_into().expect("8 bytes"));
    let zeros_from = |i: usize| {
        bytes
            .get(i..)
            .is_none_or(|rest| rest.iter().all(|&b| b == 0))
    };
    let u32_at = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().expect("4 bytes"));

    let mut records = Vec::new();
    let mut pos = header_len;
    while pos < bytes.len() {
        if zeros_from(pos) || bytes.len() - pos < FRAME_HEADER_LEN {
            break;
        }
        let len = u32_at(pos);
        if crc32fast::hash(&bytes[pos..pos + 4]) != u32_at(pos + 4) {
            if zeros_from(pos + 4) {
                break;
            }
            return Err(corrupt(
                path,
                format!("record at byte {pos} has a damaged length"),
            ));
        }
        if len > MAX_RECORD_LEN {
            return Err(corrupt(
                path,
                format!("record at byte {pos} is {len} bytes long"),
            ));
        }
        let start = pos + FRAME_HEADER_LEN;
        let end = start + len as usize;
        let Some(payload) = bytes.get(start..end) else {
            break;
        };
        if crc32fast::hash(payload) != u32_at(pos + 8) {
            if end == bytes.len() {
                break;
            }
            return Err(corrupt(
                path,
                format!("record at byte {pos} fails its checksum and is not the last"),
            ));
        }
        let record: Record =
            from_json(payload).map_err(|e| corrupt(path, format!("record at byte {pos}: {e}")))?;
        let expected = records.len() as u64 + 1;
        if record.seq != expected {
            return Err(corrupt(
                path,
                format!(
                    "record at byte {pos} has seq {}, expected {expected}",
                    record.seq
                ),
            ));
        }
        records.push(record);
        pos = end;
    }
    Ok(JournalContents {
        generation,
        records,
        good_len: pos as u64,
        file_len: bytes.len() as u64,
    })
}

/// Parses JSON with no nesting limit: deep split trees are valid layouts, and
/// whatever the writer produced must read back.
fn from_json<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> serde_json::Result<T> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    de.disable_recursion_limit();
    let value = T::deserialize(&mut de)?;
    de.end()?;
    Ok(value)
}

/// A record framed for appending to the journal, or `None` if it is longer
/// than `limit` (or than recovery accepts), and so belongs in a snapshot.
pub fn frame(record: &Record, limit: u64) -> Option<Vec<u8>> {
    let payload = serde_json::to_vec(record).expect("the model serializes");
    let len = u32::try_from(payload.len())
        .ok()
        .filter(|&len| len <= MAX_RECORD_LEN && u64::from(len) <= limit)?;
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(&len.to_le_bytes()).to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
    out.extend_from_slice(&payload);
    Some(out)
}

// ---- Files and directories ----

/// Writes `name` in `dir` so that a crash leaves either the old file or the
/// new one: write a temporary file, fsync it, rename it over, fsync the
/// directory.
fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), PersistError> {
    let tmp = temp_path(dir, name);
    let path = dir.join(name);
    let mut file = create_private(&tmp).map_err(io_err(&tmp))?;
    file.write_all(bytes).map_err(io_err(&tmp))?;
    file.sync_all().map_err(io_err(&tmp))?;
    drop(file);
    fs::rename(&tmp, &path).map_err(io_err(&path))?;
    sync_dir(dir).map_err(io_err(dir))
}

pub fn temp_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.tmp"))
}

/// Creates (or truncates) a file readable and writable by its owner only.
fn create_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path)?;
    // `mode` only applies to new files; an old temporary file keeps its own.
    restrict_file(&file)?;
    Ok(file)
}

/// Makes an existing file owner-only.
pub fn restrict_path(path: &Path) -> Result<(), PersistError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(io_err(path))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn restrict_file(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

/// Creates `dir` and any missing parents as owner-only directories, and
/// makes `dir` itself owner-only if it already existed. Each directory it
/// creates is synced into its parent, so a crash can't lose it after a
/// record in it was reported durable.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let missing: Vec<&Path> = dir.ancestors().take_while(|d| !d.exists()).collect();
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    // Outermost first, so each parent's own entry is durable before it.
    for created in missing.iter().rev() {
        if let Some(parent) = created.parent() {
            // A relative path's first component lives in the current directory.
            sync_dir(if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            })?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Makes a rename or a new file in `dir` durable.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
