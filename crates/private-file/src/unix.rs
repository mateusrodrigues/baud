//! Modes and owners.

use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

use rustix::fs::OFlags;

use crate::{Others, Refused};

pub fn create_dir_all(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

pub fn create_new(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

pub fn open_or_create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

pub fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NONBLOCK.bits() as i32)
        .open(path)
}

pub fn check(_: &File, meta: &Metadata, others: Others) -> Result<(), Refused> {
    let euid = rustix::process::geteuid().as_raw();
    let mode = meta.mode() & 0o7777;
    let why = if meta.uid() != euid {
        format!("owned by uid {}, not {euid}", meta.uid())
    } else if others == Others::Nothing && mode & 0o077 != 0 {
        format!("mode {mode:o}: other users can reach it; it must be 0600")
    } else if mode & 0o022 != 0 {
        "other users can write to it; run chmod go-w on it".into()
    } else {
        return Ok(());
    };
    Err(Refused::Untrusted(why))
}

pub fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}
