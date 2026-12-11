use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

/// A home directory (0700, from tempfile) with `.ssh` (0700) and, if given,
/// an authorized_keys file (0600).
fn home(contents: Option<&[u8]>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let ssh = dir.path().join(".ssh");
    fs::create_dir(&ssh).unwrap();
    chmod(&ssh, 0o700);
    if let Some(c) = contents {
        let f = ssh.join("authorized_keys");
        fs::write(&f, c).unwrap();
        chmod(&f, 0o600);
    }
    dir
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn read(home: &Path) -> Result<Vec<u8>, FileError> {
    read_checked(home, me())
}

#[test]
fn reads_a_well_kept_file() {
    let h = home(Some(b"ssh-ed25519 AAAA me\n"));
    assert_eq!(read(h.path()).unwrap(), b"ssh-ed25519 AAAA me\n");
    // 0644 and 0400 are fine too: only write bits for others matter.
    let f = authorized_keys_path(h.path());
    for mode in [0o644, 0o400, 0o604] {
        chmod(&f, mode);
        assert!(read(h.path()).is_ok(), "{mode:o}");
    }
}

#[test]
fn missing_file_is_not_found() {
    let h = home(None);
    assert!(matches!(read(h.path()), Err(FileError::NotFound)));
    // No .ssh either.
    let d = tempfile::tempdir().unwrap();
    assert!(matches!(read(d.path()), Err(FileError::NotFound)));
}

#[test]
fn group_or_world_writable_file_is_refused() {
    let h = home(Some(b""));
    let f = authorized_keys_path(h.path());
    for mode in [0o620, 0o602, 0o666] {
        chmod(&f, mode);
        assert!(
            matches!(read(h.path()), Err(FileError::Writable { ref path, .. }) if path.ends_with("authorized_keys")),
            "{mode:o}"
        );
    }
}

#[test]
fn writable_directories_are_refused() {
    let h = home(Some(b""));
    chmod(&h.path().join(".ssh"), 0o770);
    assert!(
        matches!(read(h.path()), Err(FileError::Writable { ref path, .. }) if path.ends_with(".ssh"))
    );
    chmod(&h.path().join(".ssh"), 0o700);
    chmod(h.path(), 0o777);
    assert!(
        matches!(read(h.path()), Err(FileError::Writable { ref path, .. }) if path == h.path())
    );
    // Sticky doesn't help, as with sshd.
    chmod(h.path(), 0o1777);
    assert!(matches!(read(h.path()), Err(FileError::Writable { .. })));
    chmod(h.path(), 0o700);
    assert!(read(h.path()).is_ok());
}

#[test]
fn relative_home_is_refused() {
    assert!(matches!(
        read(Path::new("home/me")),
        Err(FileError::RelativeHome(_))
    ));
}

#[test]
fn a_directory_is_not_a_file() {
    let h = home(None);
    fs::create_dir(authorized_keys_path(h.path())).unwrap();
    assert!(matches!(read(h.path()), Err(FileError::WrongType(_))));
}

#[test]
fn symlink_inside_home_is_followed_and_checked() {
    let h = home(None);
    let dots = h.path().join("dotfiles");
    fs::create_dir(&dots).unwrap();
    chmod(&dots, 0o755);
    let target = dots.join("authorized_keys");
    fs::write(&target, b"linked").unwrap();
    chmod(&target, 0o644);
    symlink(&target, authorized_keys_path(h.path())).unwrap();
    assert_eq!(read(h.path()).unwrap(), b"linked");
    // The target's own mode counts, not the link's.
    chmod(&target, 0o666);
    assert!(matches!(read(h.path()), Err(FileError::Writable { .. })));
    chmod(&target, 0o644);
    // And so does every directory on its real path.
    chmod(&dots, 0o775);
    assert!(
        matches!(read(h.path()), Err(FileError::Writable { ref path, .. }) if path.ends_with("dotfiles"))
    );
}

#[test]
fn symlink_out_of_home_is_checked_up_to_the_root() {
    // The other temp dir sits in the system temp dir, which is world
    // writable (sticky), so the link is refused as sshd would refuse it.
    let h = home(None);
    let elsewhere = tempfile::tempdir().unwrap();
    let target = elsewhere.path().join("keys");
    fs::write(&target, b"x").unwrap();
    chmod(&target, 0o600);
    symlink(&target, authorized_keys_path(h.path())).unwrap();
    let tmp_mode = fs::metadata(elsewhere.path().parent().unwrap())
        .unwrap()
        .permissions()
        .mode();
    let r = read(h.path());
    if tmp_mode & 0o022 != 0 {
        assert!(matches!(r, Err(FileError::Writable { .. })), "{r:?}");
    } else {
        assert!(r.is_ok(), "{r:?}");
    }
}

#[test]
fn dangling_symlink_is_not_found() {
    let h = home(None);
    symlink(h.path().join("nowhere"), authorized_keys_path(h.path())).unwrap();
    assert!(matches!(read(h.path()), Err(FileError::NotFound)));
}

#[test]
fn size_limit() {
    let h = home(Some(&vec![b'#'; MAX_FILE_LEN as usize]));
    assert_eq!(read(h.path()).unwrap().len() as u64, MAX_FILE_LEN);
    let h = home(Some(&vec![b'#'; MAX_FILE_LEN as usize + 1]));
    assert!(matches!(read(h.path()), Err(FileError::TooLarge)));
}

#[test]
fn owner_must_be_the_user_or_root() {
    if me() != 0 {
        // Only root can give a file away; the check runs in CI containers
        // that test as root, and is the same code either way.
        return;
    }
    let h = home(Some(b""));
    let f = authorized_keys_path(h.path());
    let user = 4242;
    // Root-owned files are accepted, as sshd accepts them.
    assert!(read_checked(h.path(), user).is_ok());
    std::os::unix::fs::chown(&f, Some(4343), None).unwrap();
    assert!(matches!(
        read_checked(h.path(), user),
        Err(FileError::BadOwner { uid: 4343, .. })
    ));
    std::os::unix::fs::chown(&f, Some(user), None).unwrap();
    assert!(read_checked(h.path(), user).is_ok());
    std::os::unix::fs::chown(h.path().join(".ssh"), Some(4343), None).unwrap();
    assert!(matches!(
        read_checked(h.path(), user),
        Err(FileError::BadOwner { uid: 4343, .. })
    ));
    std::os::unix::fs::chown(h.path().join(".ssh"), Some(0), None).unwrap();
    std::os::unix::fs::chown(h.path(), Some(4343), None).unwrap();
    assert!(matches!(
        read_checked(h.path(), user),
        Err(FileError::BadOwner { uid: 4343, .. })
    ));
}

#[test]
fn never_as_root() {
    let h = home(Some(b"x"));
    let r = read_authorized_keys(h.path());
    if me() == 0 {
        assert!(matches!(r, Err(FileError::Root)));
    } else {
        assert_eq!(r.unwrap(), b"x");
    }
}

#[test]
fn errors_display() {
    for e in [
        FileError::NotFound,
        FileError::Root,
        FileError::TooLarge,
        FileError::Changed,
        FileError::Writable {
            path: "/h/.ssh".into(),
            mode: 0o40775,
        },
    ] {
        assert!(!e.to_string().is_empty());
    }
    assert!(
        FileError::Writable {
            path: "/h".into(),
            mode: 0o40775
        }
        .to_string()
        .contains("mode 775")
    );
}
