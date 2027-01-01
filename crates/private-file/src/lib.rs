//! Files and directories that only this user can open: what secret keys and
//! the list of trusted servers are kept in.
//!
//! On Unix that is mode 0600, and 0700 for a directory. On Windows it is an
//! access control list (ACL) that grants the user full access, grants nobody
//! else anything and inherits nothing, with the user as the owner. Either
//! way the file is created so: there is no moment when others can open it.
//!
//! [`check`] is for reading: it refuses a file that someone else owns or can
//! reach, so a key that leaked or a list that was tampered with isn't used.
//! It looks at the open file, not at the path, so the file can't be swapped
//! in between. On Windows it lets SYSTEM and the Administrators group
//! through, which are in the ACL of nearly every file a user has and, like
//! root, can open any file anyway.

#![deny(unsafe_op_in_unsafe_fn)]

use std::fmt;
use std::fs::File;
use std::io;
use std::path::Path;

#[cfg(unix)]
#[path = "unix.rs"]
mod sys;
#[cfg(windows)]
#[path = "windows.rs"]
mod sys;

/// What [`check`] lets other users do with a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Others {
    /// Nothing: the file is a secret.
    Nothing,
    /// Anything but change it: the file is trusted, not secret.
    Read,
}

/// Why [`check`] refused a file.
#[derive(Debug)]
pub enum Refused {
    /// Its owner and permissions couldn't be read.
    Io(io::Error),
    /// It isn't a regular file, or others can do more with it than they
    /// may. Says which, for the person.
    Untrusted(String),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Untrusted(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Refused {}

/// Creates the directory `path`, and those above it that are missing, for
/// this user only. Leaves one that is already there as it is.
pub fn create_dir_all(path: &Path) -> io::Result<()> {
    sys::create_dir_all(path)
}

/// Creates the file `path` for this user only, and opens it for writing. An
/// error if there is something there already.
pub fn create_new(path: &Path) -> io::Result<File> {
    sys::create_new(path)
}

/// Opens the file `path` for writing as it is, or creates it for this user
/// only.
pub fn open_or_create(path: &Path) -> io::Result<File> {
    sys::open_or_create(path)
}

/// Opens the file `path` for reading. Something else in its place, such as a
/// FIFO, can't hang the caller. Nothing is checked yet: see [`check`].
pub fn open(path: &Path) -> io::Result<File> {
    sys::open(path)
}

/// Checks that `file`, opened for reading, is a regular file of this user's
/// with which others can do no more than `others`.
pub fn check(file: &File, others: Others) -> Result<(), Refused> {
    let meta = file.metadata().map_err(Refused::Io)?;
    if !meta.is_file() {
        return Err(Refused::Untrusted("not a regular file".into()));
    }
    sys::check(file, &meta, others)
}

/// Waits until the names in the directory `path` are on disk, after a file
/// in it was created or renamed. Windows has no such call and does nothing:
/// NTFS journals its directories.
pub fn sync_dir(path: &Path) -> io::Result<()> {
    sys::sync_dir(path)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    fn refused(path: &Path, others: Others) -> String {
        match check(&open(path).unwrap(), others) {
            Err(Refused::Untrusted(why)) => why,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn what_it_creates_passes_its_check() {
        let dir = tempfile::tempdir().unwrap();
        let inner = dir.path().join("a/b");
        create_dir_all(&inner).unwrap();
        create_dir_all(&inner).unwrap();

        let path = inner.join("new");
        create_new(&path).unwrap().write_all(b"secret").unwrap();
        let e = create_new(&path).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        let mut file = open(&path).unwrap();
        check(&file, Others::Nothing).unwrap();
        check(&file, Others::Read).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "secret");

        // Opening keeps what is in it.
        let path = inner.join("lock");
        for _ in 0..2 {
            open_or_create(&path).unwrap().write_all(b"x").unwrap();
            check(&open(&path).unwrap(), Others::Nothing).unwrap();
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"x");

        // A file is still private under another name.
        let renamed = inner.join("renamed");
        std::fs::rename(inner.join("new"), &renamed).unwrap();
        check(&open(&renamed).unwrap(), Others::Nothing).unwrap();
        sync_dir(&inner).unwrap();
    }

    #[test]
    fn missing_and_misplaced_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = open(&dir.path().join("none")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        let file = dir.path().join("file");
        create_new(&file).unwrap();
        assert!(create_dir_all(&file).is_err());
        assert!(create_dir_all(&file.join("below")).is_err());
        // A directory can't be opened as a file on Windows.
        if let Ok(opened) = open(dir.path()) {
            assert!(check(&opened, Others::Read).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_what_others_can_reach() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        create_new(&path).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        create_dir_all(&dir.path().join("d/e")).unwrap();
        assert_eq!(mode(&dir.path().join("d")), 0o700);
        assert_eq!(mode(&dir.path().join("d/e")), 0o700);

        let set = |mode| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set(0o644);
        assert!(refused(&path, Others::Nothing).contains("0600"));
        check(&open(&path).unwrap(), Others::Read).unwrap();
        set(0o620);
        assert!(refused(&path, Others::Read).contains("write"));
    }

    /// Runs icacls, with everyone as `*S-1-1-0`: the group's name depends on
    /// the system's language.
    #[cfg(windows)]
    fn icacls(path: &Path, args: &[&str]) {
        let out = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    /// Windows' own view of who has access: one entry, with full access.
    #[cfg(windows)]
    fn assert_one_entry(path: &Path) {
        let out = std::process::Command::new("icacls")
            .arg(path)
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(listed.matches(":(").count(), 1, "{listed}");
        assert!(listed.contains("(F)"), "{listed}");
    }

    #[cfg(windows)]
    #[test]
    fn refuses_what_others_can_reach() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        create_new(&path).unwrap();
        assert_one_entry(&path);

        icacls(&path, &["/grant", "*S-1-1-0:R"]);
        refused(&path, Others::Nothing);
        check(&open(&path).unwrap(), Others::Read).unwrap();
        for right in ["(WD)", "(AD)", "(D)", "(WDAC)", "(WO)", "M", "F"] {
            icacls(&path, &["/grant:r", &format!("*S-1-1-0:{right}")]);
            assert!(refused(&path, Others::Read).contains("write"), "{right}");
        }
        // SYSTEM and the administrators may, as with most files.
        icacls(&path, &["/remove:g", "*S-1-1-0"]);
        icacls(&path, &["/grant", "*S-1-5-18:F", "*S-1-5-32-544:F"]);
        check(&open(&path).unwrap(), Others::Nothing).unwrap();
    }

    /// What others get from the directory above doesn't reach what is made
    /// in it, and a file made there by other means has the same one entry.
    /// Its owner may be another, so it isn't checked for that: an elevated
    /// process makes files that belong to the Administrators group, unless
    /// it says otherwise, as this crate does.
    #[cfg(windows)]
    #[test]
    fn inherits_nothing_and_passes_its_own_on() {
        let dir = tempfile::tempdir().unwrap();
        icacls(dir.path(), &["/grant", "*S-1-1-0:(OI)(CI)F"]);
        let open_to_all = dir.path().join("plain");
        std::fs::write(&open_to_all, b"").unwrap();
        refused(&open_to_all, Others::Read);

        let file = dir.path().join("file");
        create_new(&file).unwrap();
        check(&open(&file).unwrap(), Others::Nothing).unwrap();
        let inner = dir.path().join("inner");
        create_dir_all(&inner).unwrap();
        let plain = inner.join("plain");
        std::fs::write(&plain, b"").unwrap();
        assert_one_entry(&plain);
    }

    #[cfg(windows)]
    #[test]
    fn long_and_relative_paths_work() {
        let dir = tempfile::tempdir().unwrap();
        let deep = (0..8).fold(dir.path().to_owned(), |d, _| d.join("x".repeat(50)));
        create_dir_all(&deep).unwrap();
        create_new(&deep.join("f")).unwrap();
        check(&open(&deep.join("f")).unwrap(), Others::Nothing).unwrap();
        // Relative to the crate's directory, where tests run.
        let e = create_new(Path::new("Cargo.toml")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert!(create_new(Path::new("a\0b")).is_err());
    }
}
