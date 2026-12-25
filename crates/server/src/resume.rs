//! OSC 7577 (program resume) in the server: each PTY's token, checking a
//! report's owner, and applying reports to the block's
//! [`ResumeTable`](baud_osc::resume::ResumeTable).
//!
//! Each PTY start gets a fresh token from the OS CSPRNG, set as
//! [`TOKEN_ENV`] in its first process's environment only, and kept in
//! memory only: it never goes into the snapshot, logs, events or the wire.
//! Any `OSC7577_TOKEN` in the server's own environment is removed from
//! every child (see [`crate::pty`]).
//!
//! A server running as root sets no token and ignores every OSC 7577
//! report, so nothing ever records a command to resume as root. There is no
//! opt-in.
//!
//! Reports are checked on the pane thread ([`on_osc`]): the MAC, the time,
//! the strict parse, then the reported pid is looked up. The main loop then
//! checks the owner against the pane ([`apply`]): alive, of the server's
//! user, and in the session whose controlling terminal is this block's PTY.
//! The lookup is implemented on Linux (procfs); elsewhere no owner can be
//! confirmed, so every report is rejected.
//!
//! The resume engine ([`engine`]) runs once per restored block when the
//! server starts again: it picks the block's outermost record and runs it
//! through the seven gates ([`gates`]) against the trust rules ([`rules`]:
//! the built-in allowlist and `resume.toml`), and starts what passes on the
//! block's PTY ([`run`]); anything else gets a fresh shell. Records reach a
//! restart through the resume journal ([`journal`]), sealed under a key
//! from the OS keystore ([`key`]), and a record is tried at most once. None
//! of it runs as root.

pub mod engine;
pub mod gates;
pub mod journal;
pub mod key;
pub mod rules;
pub mod run;

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use baud_osc::resume::{
    Applied, Authenticated, Owner, OwnerCheck, OwnerInfo, ResumeChange, ResumeTable,
};
pub use baud_osc::resume::{OSC_NUMBER, TOKEN_ENV, Token};
use baud_vt::{Osc, OscTerminator};
pub use engine::ResumeConfig;
pub use key::KeyChoice;
use zeroize::Zeroizing;

/// Whether the server runs as root, which turns OSC 7577 off.
pub fn is_root() -> bool {
    #[cfg(unix)]
    {
        rustix::process::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        // Windows (SYSTEM, elevated tokens) isn't a server target yet:
        // refuse rather than guess.
        true
    }
}

/// A fresh token for a new PTY, or `None` when the server runs as root or
/// the CSPRNG fails (then the PTY's programs can't register commands).
pub fn new_token() -> Option<Token> {
    if is_root() {
        return None;
    }
    let mut bytes = Zeroizing::new([0u8; 32]);
    match getrandom::fill(&mut bytes[..]) {
        Ok(()) => Some(Token::from_random(&bytes)),
        Err(e) => {
            // Logged the way the daemon logs: to stderr.
            eprintln!("baud-server: cannot read random bytes for an OSC 7577 token: {e}");
            None
        }
    }
}

/// An authenticated OSC 7577 sequence on its way from the pane thread to
/// the main loop, with what the pane thread found out about its pid.
#[derive(Debug)]
pub struct Report {
    auth: Authenticated,
    process: Option<Process>,
    /// The server clock when it arrived.
    now: u64,
}

/// A process as the OS describes it. Its `Debug` output leaves out the
/// working directory, which may be private.
#[derive(Clone, PartialEq, Eq)]
pub struct Process {
    pub owner: Owner,
    /// The user it runs as, when its real, effective, saved and filesystem
    /// user IDs all agree; `None` otherwise.
    pub uid: Option<u32>,
    /// Its session, and its controlling terminal's device number (0 for
    /// none).
    pub session: i32,
    pub tty: u64,
    /// Its parent, grandparent and so on, nearest first.
    pub ancestors: Vec<Owner>,
    pub cwd: Option<PathBuf>,
}

impl std::fmt::Debug for Process {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Process")
            .field("owner", &self.owner)
            .field("uid", &self.uid)
            .field("session", &self.session)
            .field("tty", &self.tty)
            .field("ancestors", &self.ancestors)
            .field(
                "cwd",
                &self.cwd.as_ref().map(|_| format_args!("<redacted>")),
            )
            .finish()
    }
}

/// Checks an OSC 7577 sequence on the pane thread. `None` when it is to be
/// ignored without a trace (not a report, a bad MAC, a bad or stale time,
/// cut short by another escape sequence).
pub fn on_osc(token: &Token, osc: &Osc<'_>) -> Option<Report> {
    let terminator = match osc.terminator {
        OscTerminator::Bel => baud_osc::Terminator::Bel,
        OscTerminator::St => baud_osc::Terminator::St,
        // Cut short: the spec's terminators are BEL and ST only, and a
        // partial report is ignored.
        OscTerminator::Esc => return None,
    };
    let now = now();
    let auth = baud_osc::resume::parse_osc(osc.data, terminator, token, now).ok()?;
    let process = auth.pid.and_then(lookup);
    Some(Report { auth, process, now })
}

/// Applies a report to a block's table, on the main loop. `pane_pid` is the
/// pid of the PTY's first process, the leader of the session whose
/// controlling terminal the PTY is; `uid` the server's user.
pub fn apply(
    table: &mut ResumeTable,
    report: Report,
    pane_pid: u32,
    uid: u32,
) -> Vec<ResumeChange> {
    let Report { auth, process, now } = report;
    let owner = auth.pid.map(|_| check(process, pane_pid, uid));
    match table.apply(auth, owner, now) {
        Applied::Accepted(changes) | Applied::Rejected { changes, .. } => changes,
        Applied::Ignored(_) => Vec::new(),
    }
}

/// Whether `process` may own a record on the pane whose first process is
/// `pane_pid`: of the server's user, in that process's session, with a
/// controlling terminal (which the session's is: this PTY).
pub fn check(process: Option<Process>, pane_pid: u32, uid: u32) -> OwnerCheck {
    let Some(p) = process else {
        return OwnerCheck::Invalid(None);
    };
    let on_pty = u32::try_from(p.session).is_ok_and(|s| s == pane_pid) && p.tty != 0;
    if !on_pty || p.uid != Some(uid) {
        return OwnerCheck::Invalid(Some(p.owner));
    }
    OwnerCheck::Valid(OwnerInfo {
        first_on_pty: u32::try_from(p.owner.pid).is_ok_and(|pid| pid == pane_pid),
        owner: p.owner,
        uid,
        ancestors: p.ancestors,
        cwd: p.cwd,
    })
}

/// The server's effective user ID.
pub fn server_uid() -> u32 {
    #[cfg(unix)]
    {
        rustix::process::geteuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        u32::MAX
    }
}

/// Seconds since the Unix epoch by the server clock.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Looks `pid` up: `None` if there is no such process (or it changed while
/// it was read), or the platform has no lookup.
pub fn lookup(pid: i32) -> Option<Process> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        procfs::lookup(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod procfs {
    use std::fs;
    use std::io::Read;

    use baud_osc::resume::MAX_ANCESTORS;

    use super::{Owner, Process};

    /// What `/proc/<pid>/stat` says.
    struct Stat {
        /// Exited: a zombie (`Z`) or dead (`X`, `x`). Such a process still
        /// has its stat and status files until it is reaped.
        gone: bool,
        ppid: i32,
        session: i32,
        tty: u64,
        start_time: u64,
    }

    pub(super) fn lookup(pid: i32) -> Option<Process> {
        if pid <= 0 {
            return None;
        }
        let stat = stat(pid).filter(|s| !s.gone)?;
        let uid = uid(pid)?;
        let cwd = fs::read_link(format!("/proc/{pid}/cwd")).ok();
        let owner = Owner {
            pid,
            start_time: stat.start_time,
        };
        let mut ancestors = Vec::new();
        let mut at = stat.ppid;
        while at > 0 && ancestors.len() < MAX_ANCESTORS {
            let Some(s) = self::stat(at) else { break };
            ancestors.push(Owner {
                pid: at,
                start_time: s.start_time,
            });
            at = s.ppid;
        }
        // The same live process from start to end, not a new one with its
        // pid, and it didn't exit while it was read.
        let end = self::stat(pid)?;
        if end.gone || end.start_time != stat.start_time {
            return None;
        }
        Some(Process {
            owner,
            uid,
            session: stat.session,
            tty: stat.tty,
            ancestors,
            cwd,
        })
    }

    fn read(path: &str) -> Option<String> {
        let mut s = String::new();
        fs::File::open(path)
            .ok()?
            .take(16 * 1024)
            .read_to_string(&mut s)
            .ok()?;
        Some(s)
    }

    fn stat(pid: i32) -> Option<Stat> {
        let s = read(&format!("/proc/{pid}/stat"))?;
        // `pid (comm) state ppid pgrp session tty_nr …`: comm may hold
        // spaces and parentheses, so fields count from its last `)`.
        let rest = &s[s.rfind(')')? + 1..];
        let f: Vec<&str> = rest.split_ascii_whitespace().collect();
        Some(Stat {
            gone: matches!(*f.first()?, "Z" | "X" | "x"),
            ppid: f.get(1)?.parse().ok()?,
            session: f.get(3)?.parse().ok()?,
            // Printed as a signed 32-bit int (`new_encode_dev`), so a high
            // minor number reads negative; 0 means none.
            tty: u64::from(f.get(4)?.parse::<i32>().ok()?.cast_unsigned()),
            start_time: f.get(19)?.parse().ok()?,
        })
    }

    /// `Some(uid)` when all four user IDs agree, `Some(None)` when they
    /// don't, `None` when the process is gone.
    #[allow(clippy::option_option)]
    fn uid(pid: i32) -> Option<Option<u32>> {
        let s = read(&format!("/proc/{pid}/status"))?;
        let line = s.lines().find_map(|l| l.strip_prefix("Uid:"))?;
        let ids: Vec<u32> = line
            .split_ascii_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        Some(match ids.as_slice() {
            [first, rest @ ..] if !rest.is_empty() && rest.iter().all(|i| i == first) => {
                Some(*first)
            }
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(session: i32, tty: u64, uid: Option<u32>) -> Process {
        Process {
            owner: Owner {
                pid: 42,
                start_time: 7,
            },
            uid,
            session,
            tty,
            ancestors: Vec::new(),
            cwd: None,
        }
    }

    #[test]
    fn owners_must_be_ours_and_on_this_pty() {
        let owner = Owner {
            pid: 42,
            start_time: 7,
        };
        assert!(matches!(
            check(Some(process(10, 1, Some(1000))), 10, 1000),
            OwnerCheck::Valid(OwnerInfo {
                first_on_pty: false,
                ..
            })
        ));
        assert!(matches!(
            check(Some(process(42, 1, Some(1000))), 42, 1000),
            OwnerCheck::Valid(OwnerInfo {
                first_on_pty: true,
                ..
            })
        ));
        for (p, why) in [
            (process(11, 1, Some(1000)), "another session"),
            (process(10, 0, Some(1000)), "no controlling terminal"),
            (process(10, 1, Some(1001)), "another user"),
            (process(10, 1, None), "mixed user IDs"),
        ] {
            assert_eq!(
                check(Some(p), 10, 1000),
                OwnerCheck::Invalid(Some(owner)),
                "{why}"
            );
        }
        assert_eq!(check(None, 10, 1000), OwnerCheck::Invalid(None));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn looks_up_this_process() {
        let me = lookup(i32::try_from(std::process::id()).unwrap()).expect("found");
        assert_eq!(me.uid, Some(server_uid()));
        assert_eq!(me.cwd, std::env::current_dir().ok());
        assert!(!me.ancestors.is_empty());
        assert_eq!(lookup(0), None);
        assert_eq!(lookup(-1), None);
    }

    /// An exited child that hasn't been reaped still has its procfs files;
    /// it is not a live owner.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_zombie_is_not_an_owner() {
        use std::time::{Duration, Instant};

        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let zombie = loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let state = stat
                .rfind(')')
                .and_then(|i| stat[i + 1..].split_ascii_whitespace().next())
                .map(str::to_owned);
            if state.as_deref() == Some("Z") || Instant::now() > deadline {
                break state;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(zombie.as_deref(), Some("Z"), "the child never exited");
        assert_eq!(lookup(pid), None);
        child.wait().unwrap();
    }

    #[test]
    fn root_gets_no_token() {
        assert_eq!(new_token().is_none(), is_root());
        if let (Some(a), Some(b)) = (new_token(), new_token()) {
            assert_ne!(a, b);
            assert_eq!(a.expose().len(), 43);
        }
    }
}
