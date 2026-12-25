//! The resume engine's decision: which record of a block to resume, and
//! whether it passes the seven gates, as a pure function of the record, the
//! trust rules and what the system says about files ([`System`]).
//!
//! The gates, in order; the first that fails names the [`Reason`]:
//!
//! 1. **Server identity.** The server isn't root, the rules loaded, and the
//!    record was accepted for the server's own user.
//! 2. **One attempt.** The record hasn't been tried before.
//! 3. **Program.** `argv[0]` resolves to an executable: an absolute path as
//!    is, a bare name on the server's `PATH` (absolute entries only). The
//!    file and every folder on its path, as found and with links resolved,
//!    belong to root or the user and are writable by no one else (a sticky
//!    folder of root's, such as `/tmp`, is fine: no one else can rename
//!    what is the user's in it).
//! 4. **Wrapper.** The program doesn't run another one: not `sudo`, `env`,
//!    `nohup` and the like, not a shell with arguments, not `ssh` with a
//!    remote command ([`wrapper`]). Checked before the rule, so such a
//!    record reads `wrapped` even without one.
//! 5. **Rule and directory.** A rule names the program's base name; the
//!    working directory exists, belongs to the user and is in the rule's
//!    folders.
//! 6. **Flags.** No flag is banned, and every flag is allowed or dropped;
//!    dropped flags are removed.
//! 7. **Execution** is [`super::run`]'s: the argv array as is, after the
//!    user's shell startup files, in a fresh environment.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use baud_osc::resume::ResumeRecord;

use super::rules::{Dirs, TrustRules};

/// Why a record wasn't resumed. [`as_str`](Self::as_str) is the name the
/// logs, and later the resume inspector, use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    /// The server runs as root.
    Root,
    /// The rules file failed to load, so nothing is trusted.
    ConfigFailed,
    /// The record was accepted for another user.
    OtherUser,
    /// The record was tried before.
    AlreadyTried,
    /// `argv[0]` isn't an executable file, or isn't on `PATH`.
    ProgramNotFound,
    /// The program, or a folder on its path, belongs to someone else or is
    /// writable by others.
    ProgramUnsafe,
    /// The program runs another one (`sudo`, `env`, a shell's `-c`, …).
    Wrapped,
    /// No rule names the program.
    NoRule,
    /// The working directory is gone, or was never known.
    CwdGone,
    /// The working directory belongs to someone else.
    CwdNotOwned,
    /// The working directory isn't in the rule's folders.
    CwdNotAllowed,
    /// A flag is banned by the rule.
    FlagBanned,
    /// A flag is neither allowed nor dropped by the rule.
    FlagNotListed,
    /// The mark that the record is being tried couldn't be saved, so it
    /// isn't tried: a crash could run it twice.
    JournalFailed,
    /// Its program couldn't be started.
    StartFailed,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::ConfigFailed => "config_failed",
            Self::OtherUser => "other_user",
            Self::AlreadyTried => "already_tried",
            Self::ProgramNotFound => "program_not_found",
            Self::ProgramUnsafe => "program_unsafe",
            Self::Wrapped => "wrapped",
            Self::NoRule => "no_rule",
            Self::CwdGone => "cwd_gone",
            Self::CwdNotOwned => "cwd_not_owned",
            Self::CwdNotAllowed => "cwd_not_allowed",
            Self::FlagBanned => "flag_banned",
            Self::FlagNotListed => "flag_not_listed",
            Self::JournalFailed => "journal_failed",
            Self::StartFailed => "start_failed",
        }
    }
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What to run for a record that passed every gate. Its `Debug` output
/// leaves out `argv` and `cwd`, which may hold secrets.
#[derive(Clone, PartialEq, Eq)]
pub struct Plan {
    /// The program, as an absolute path (as found, links not resolved).
    pub program: PathBuf,
    /// The record's `argv` without dropped flags; `argv[0]` as reported.
    pub argv: Vec<String>,
    /// The working directory, as checked: absolute, links resolved.
    pub cwd: PathBuf,
    /// Whether the owner was the PTY's first process: then the program is
    /// too; otherwise it runs as the shell's job.
    pub first_on_pty: bool,
}

impl std::fmt::Debug for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plan")
            .field("program", &"<redacted>")
            .field("argv", &format_args!("<{} elements>", self.argv.len()))
            .field("cwd", &"<redacted>")
            .field("first_on_pty", &self.first_on_pty)
            .finish()
    }
}

/// What the gates need to know about the system. [`Os`] asks the real
/// one; tests give their own.
pub trait System {
    /// Whether the server runs as root.
    fn is_root(&self) -> bool;
    /// The server's user.
    fn uid(&self) -> u32;
    /// The home directory, for rules limited to it.
    fn home(&self) -> Option<PathBuf>;
    /// Finds a program: an absolute path as is, a bare name on `PATH`.
    fn find(&self, program: &str) -> Result<PathBuf, Reason>;
    /// Whether a found program is safe to run: [`Reason::ProgramUnsafe`]
    /// if it isn't.
    fn check_program(&self, path: &Path) -> Result<(), Reason>;
    /// A working directory, with links resolved: [`Reason::CwdGone`] if it
    /// isn't a directory, [`Reason::CwdNotOwned`] if it isn't the user's.
    fn check_cwd(&self, path: &Path) -> Result<PathBuf, Reason>;
    /// An allowed folder with links resolved, if it exists.
    fn resolve_dir(&self, path: &Path) -> Option<PathBuf>;
}

/// Runs the gates on one record.
pub fn decide(
    record: &ResumeRecord,
    rules: &TrustRules,
    sys: &impl System,
) -> Result<Plan, Reason> {
    // 1. Server identity.
    if sys.is_root() {
        return Err(Reason::Root);
    }
    if rules.failure().is_some() {
        return Err(Reason::ConfigFailed);
    }
    if record.uid != sys.uid() {
        return Err(Reason::OtherUser);
    }
    // 2. One attempt.
    if record.attempted {
        return Err(Reason::AlreadyTried);
    }
    // 3. Program.
    let Some(argv0) = record.argv.first() else {
        return Err(Reason::ProgramNotFound);
    };
    let program = sys.find(argv0)?;
    sys.check_program(&program)?;
    // 4. Wrapper.
    if wrapper(&record.argv) {
        return Err(Reason::Wrapped);
    }
    // 5. Rule and directory.
    let name = Path::new(argv0)
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or(Reason::NoRule)?;
    let rule = rules.get(name).ok_or(Reason::NoRule)?;
    let cwd = record.cwd.as_deref().ok_or(Reason::CwdGone)?;
    let real = sys.check_cwd(cwd)?;
    let allowed: Vec<PathBuf> = match &rule.dirs {
        Dirs::Home => sys.home().into_iter().collect(),
        Dirs::Only(dirs) => dirs.clone(),
    };
    let inside = allowed
        .iter()
        .filter_map(|d| sys.resolve_dir(d))
        .any(|d| real.starts_with(d));
    if !inside {
        return Err(Reason::CwdNotAllowed);
    }
    // 6. Flags.
    let args = &record.argv[1..];
    if args
        .iter()
        .any(|a| flag(a).is_some_and(|f| rule.ban.contains(f)))
    {
        return Err(Reason::FlagBanned);
    }
    let mut argv = vec![argv0.clone()];
    for arg in args {
        match flag(arg) {
            None => argv.push(arg.clone()),
            Some(f) if rule.allow.contains(f) => argv.push(arg.clone()),
            Some(f) if rule.drop.contains(f) => {}
            Some(_) => return Err(Reason::FlagNotListed),
        }
    }
    Ok(Plan {
        program,
        argv,
        // The folder as checked, links resolved: a link on the way can't
        // be pointed elsewhere between the check and the start.
        cwd: real,
        first_on_pty: record.first_on_pty,
    })
}

/// The flag an argument is, if it is one: everything up to a `=` for a
/// `--name=value`, else the whole argument. Arguments that start with `+`
/// count too: some programs run them as commands (`nvim +cmd`, `less
/// +cmd`), so one must be listed like any flag.
fn flag(arg: &str) -> Option<&str> {
    if !arg.starts_with(['-', '+']) {
        return None;
    }
    match arg.split_once('=') {
        Some((name, _)) if arg.starts_with("--") => Some(name),
        _ => Some(arg),
    }
}

/// Programs that run another program they are given.
const WRAPPERS: &[&str] = &[
    "sudo",
    "doas",
    "su",
    "sg",
    "pkexec",
    "runuser",
    "newgrp",
    "env",
    "nohup",
    "setsid",
    "nice",
    "ionice",
    "chrt",
    "taskset",
    "timeout",
    "stdbuf",
    "unbuffer",
    "script",
    "time",
    "chroot",
    "unshare",
    "nsenter",
    "bwrap",
    "firejail",
    "flatpak",
    "flatpak-spawn",
    "systemd-run",
    "toolbox",
    "distrobox",
    "docker",
    "podman",
    "xargs",
    "watch",
    "strace",
    "ltrace",
    "gdb",
    "lldb",
    "valgrind",
    "torsocks",
    "proxychains",
    "proxychains4",
    "dbus-run-session",
    "ssh-agent",
    "caffeinate",
    "sandbox-exec",
    "arch",
    "busybox",
    "exec",
    "command",
    "builtin",
];

/// Shells: a shell with any argument runs code it is given.
const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "ksh93",
    "mksh",
    "oksh",
    "loksh",
    "yash",
    "ash",
    "fish",
    "csh",
    "tcsh",
    "rc",
    "es",
    "nu",
    "elvish",
    "xonsh",
    "pwsh",
    "powershell",
];

/// Remote shells: more than one argument that isn't a flag is a remote
/// command (or a flag's value, which is refused too).
const REMOTE: &[&str] = &["ssh", "mosh", "et", "autossh"];

/// Whether `argv` runs another program, by its `argv[0]`'s base name: a
/// known wrapper, a shell with arguments, or a remote shell with a remote
/// command.
pub fn wrapper(argv: &[String]) -> bool {
    let Some(name) = argv
        .first()
        .and_then(|a| Path::new(a).file_name())
        .and_then(OsStr::to_str)
    else {
        return false;
    };
    let args = &argv[1..];
    if WRAPPERS.contains(&name) {
        return true;
    }
    if SHELLS.contains(&name) {
        return !args.is_empty();
    }
    if REMOTE.contains(&name) {
        return args.iter().filter(|a| !a.starts_with('-')).count() > 1;
    }
    false
}

/// Which of a block's records to resume: the outermost, whose owner is not
/// a descendant of another record's owner. Of several (unrelated records),
/// the one with the fewest ancestors, then the earliest, then the lowest
/// pid. Records of descendants and unrelated records are not resumed.
pub fn choose<'a>(records: impl IntoIterator<Item = &'a ResumeRecord>) -> Option<&'a ResumeRecord> {
    let records: Vec<&ResumeRecord> = records.into_iter().collect();
    records
        .iter()
        .copied()
        .filter(|r| {
            !records
                .iter()
                .any(|other| other.owner != r.owner && r.ancestors.contains(&other.owner))
        })
        .min_by_key(|r| (r.ancestors.len(), r.accepted_at, r.owner))
}

/// The real system.
#[derive(Clone, Debug)]
pub struct Os {
    pub uid: u32,
    pub root: bool,
    pub home: Option<PathBuf>,
    /// The `PATH` bare names are looked up on.
    pub path: Option<std::ffi::OsString>,
}

impl Os {
    /// This process: its user, its `PATH`, and the home directory panes
    /// start in.
    pub fn current() -> Self {
        Self {
            uid: super::server_uid(),
            root: super::is_root(),
            home: crate::pty::user_home(),
            path: std::env::var_os("PATH"),
        }
    }

    /// Owned by root or the user, writable by neither group nor others.
    fn safe(&self, meta: &fs::Metadata) -> bool {
        (meta.uid() == 0 || meta.uid() == self.uid) && meta.permissions().mode() & 0o022 == 0
    }

    /// Resolves `path` (absolute) one component at a time, without
    /// following anything unchecked: each folder on the way is
    /// [`safe`](Self::safe), or a sticky folder of root's such as `/tmp`,
    /// where no one else can rename or remove what is the user's; each
    /// symbolic link belongs to root or the user (another user's link in a
    /// sticky folder could be pointed elsewhere), and its target is walked
    /// the same way; the file at the end is a safe regular file.
    fn walk(&self, path: &Path, hops: &mut u32) -> Result<(), Reason> {
        use std::path::Component;

        let parts: Vec<Component<'_>> = path.components().collect();
        let mut at = PathBuf::from("/");
        for (i, part) in parts.iter().enumerate() {
            let name = match part {
                Component::Normal(name) => name,
                Component::ParentDir => {
                    // `at` holds no links, so going up is going up.
                    at.pop();
                    continue;
                }
                _ => continue,
            };
            let next = at.join(name);
            let meta = fs::symlink_metadata(&next).map_err(|_| Reason::ProgramNotFound)?;
            if meta.file_type().is_symlink() {
                *hops += 1;
                if *hops > 40 || !(meta.uid() == 0 || meta.uid() == self.uid) {
                    return Err(Reason::ProgramUnsafe);
                }
                let target = fs::read_link(&next).map_err(|_| Reason::ProgramNotFound)?;
                let mut rest = at.join(target);
                rest.extend(&parts[i + 1..]);
                return self.walk(&rest, hops);
            }
            let sticky = meta.uid() == 0 && meta.permissions().mode() & 0o1000 != 0;
            let ok = if meta.is_dir() {
                sticky || self.safe(&meta)
            } else {
                meta.is_file() && self.safe(&meta)
            };
            if !ok {
                return Err(Reason::ProgramUnsafe);
            }
            at = next;
        }
        // It must end at a file, not a folder.
        match fs::symlink_metadata(&at) {
            Ok(m) if m.is_file() => Ok(()),
            _ => Err(Reason::ProgramNotFound),
        }
    }
}

impl System for Os {
    fn is_root(&self) -> bool {
        self.root
    }

    fn uid(&self) -> u32 {
        self.uid
    }

    fn home(&self) -> Option<PathBuf> {
        self.home.clone()
    }

    fn find(&self, program: &str) -> Result<PathBuf, Reason> {
        let executable = |p: &Path| {
            fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        };
        let path = Path::new(program);
        if path.is_absolute() {
            return if executable(path) {
                Ok(path.to_owned())
            } else {
                Err(Reason::ProgramNotFound)
            };
        }
        if program.contains('/') {
            // The parser refuses these; never look one up relative to
            // anything.
            return Err(Reason::ProgramNotFound);
        }
        let search = self.path.as_deref().ok_or(Reason::ProgramNotFound)?;
        std::env::split_paths(search)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(program))
            .find(|p| executable(p))
            .ok_or(Reason::ProgramNotFound)
    }

    fn check_program(&self, path: &Path) -> Result<(), Reason> {
        if !path.is_absolute() {
            return Err(Reason::ProgramNotFound);
        }
        let root = fs::symlink_metadata("/").map_err(|_| Reason::ProgramUnsafe)?;
        if !self.safe(&root) {
            return Err(Reason::ProgramUnsafe);
        }
        self.walk(path, &mut 0)
    }

    fn check_cwd(&self, path: &Path) -> Result<PathBuf, Reason> {
        let real = fs::canonicalize(path).map_err(|_| Reason::CwdGone)?;
        let meta = fs::metadata(&real).map_err(|_| Reason::CwdGone)?;
        if !meta.is_dir() {
            return Err(Reason::CwdGone);
        }
        if meta.uid() != self.uid {
            return Err(Reason::CwdNotOwned);
        }
        Ok(real)
    }

    fn resolve_dir(&self, path: &Path) -> Option<PathBuf> {
        fs::canonicalize(path).ok()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use baud_osc::resume::{CwdSource, Owner};

    use super::super::rules::{Rule, parse};
    use super::*;

    const UID: u32 = 1000;

    /// A system where `/usr/bin` and `/home/u/bin` hold the programs named,
    /// `/home/u/bin/unsafe` is writable by others, and every folder under
    /// `/home/u` and `/srv` exists and is the user's except `/srv/theirs`.
    struct Fake {
        root: bool,
        programs: BTreeMap<&'static str, &'static str>,
    }

    impl Fake {
        fn new() -> Self {
            let programs = [
                ("claude", "/home/u/.local/bin/claude"),
                ("codex", "/usr/bin/codex"),
                ("nvim", "/usr/bin/nvim"),
                ("lazygit", "/usr/bin/lazygit"),
                ("htop", "/usr/bin/htop"),
                ("sudo", "/usr/bin/sudo"),
                ("env", "/usr/bin/env"),
                ("bash", "/usr/bin/bash"),
                ("ssh", "/usr/bin/ssh"),
                ("unsafe", "/home/u/bin/unsafe"),
            ]
            .into_iter()
            .collect();
            Self {
                root: false,
                programs,
            }
        }
    }

    impl System for Fake {
        fn is_root(&self) -> bool {
            self.root
        }
        fn uid(&self) -> u32 {
            UID
        }
        fn home(&self) -> Option<PathBuf> {
            Some("/home/u".into())
        }
        fn find(&self, program: &str) -> Result<PathBuf, Reason> {
            if program.starts_with('/') {
                return if self.programs.values().any(|p| *p == program) {
                    Ok(program.into())
                } else {
                    Err(Reason::ProgramNotFound)
                };
            }
            self.programs
                .get(program)
                .map(PathBuf::from)
                .ok_or(Reason::ProgramNotFound)
        }
        fn check_program(&self, path: &Path) -> Result<(), Reason> {
            if path.ends_with("unsafe") {
                Err(Reason::ProgramUnsafe)
            } else {
                Ok(())
            }
        }
        fn check_cwd(&self, path: &Path) -> Result<PathBuf, Reason> {
            if path.starts_with("/srv/theirs") {
                Err(Reason::CwdNotOwned)
            } else if path.starts_with("/home/u") || path.starts_with("/srv") {
                Ok(path.to_owned())
            } else {
                Err(Reason::CwdGone)
            }
        }
        fn resolve_dir(&self, path: &Path) -> Option<PathBuf> {
            Some(path.to_owned())
        }
    }

    fn record(argv: &[&str], cwd: &str) -> ResumeRecord {
        ResumeRecord {
            owner: Owner {
                pid: 100,
                start_time: 1,
            },
            ancestors: vec![Owner {
                pid: 10,
                start_time: 1,
            }],
            argv: argv.iter().map(|&a| a.to_owned()).collect(),
            cwd: Some(cwd.into()),
            cwd_source: Some(CwdSource::Report),
            uid: UID,
            first_on_pty: false,
            accepted_at: 1,
            attempted: false,
        }
    }

    fn run(argv: &[&str], cwd: &str) -> Result<Vec<String>, Reason> {
        decide(&record(argv, cwd), &TrustRules::builtin(), &Fake::new()).map(|p| p.argv)
    }

    #[test]
    fn builtins_resume_in_home() {
        let plan = decide(
            &record(&["claude", "--resume", "abc"], "/home/u/src"),
            &TrustRules::builtin(),
            &Fake::new(),
        )
        .unwrap();
        assert_eq!(plan.program, Path::new("/home/u/.local/bin/claude"));
        assert_eq!(plan.argv, ["claude", "--resume", "abc"]);
        assert_eq!(plan.cwd, Path::new("/home/u/src"));
        assert!(!plan.first_on_pty);
        assert_eq!(
            run(&["nvim", "-S", "/home/u/s.vim"], "/home/u").unwrap(),
            ["nvim", "-S", "/home/u/s.vim"]
        );
        assert!(run(&["/usr/bin/lazygit"], "/home/u/src").is_ok());
        assert_eq!(
            run(&["codex", "resume", "123", "--model=o9"], "/home/u").unwrap(),
            ["codex", "resume", "123", "--model=o9"]
        );
    }

    #[test]
    fn dropped_flags_are_removed() {
        assert_eq!(
            run(
                &["claude", "--dangerously-skip-permissions", "--continue"],
                "/home/u"
            )
            .unwrap(),
            ["claude", "--continue"]
        );
    }

    #[test]
    fn each_gate_refuses() {
        use Reason::*;
        for (argv, cwd, reason) in [
            (&["htop"][..], "/home/u", NoRule),
            (&["nope"], "/home/u", ProgramNotFound),
            (&["/usr/bin/nope"], "/home/u", ProgramNotFound),
            (&["unsafe"], "/home/u", ProgramUnsafe),
            (&["sudo", "nvim"], "/home/u", Wrapped),
            (&["env", "nvim"], "/home/u", Wrapped),
            (&["bash", "-c", "nvim"], "/home/u", Wrapped),
            (&["ssh", "devbox", "rm"], "/home/u", Wrapped),
            (&["nvim"], "/srv/work", CwdNotAllowed),
            (&["nvim"], "/home/elsewhere", CwdGone),
            (&["nvim"], "/srv/theirs", CwdNotOwned),
            (&["nvim", "-R"], "/home/u", FlagNotListed),
            (&["nvim", "--", "-S"], "/home/u", FlagNotListed),
            (&["nvim", "-"], "/home/u", FlagNotListed),
            (&["lazygit", "--debug"], "/home/u", FlagNotListed),
            // nvim runs `+cmd` as a command.
            (&["nvim", "+!id"], "/home/u", FlagNotListed),
            (
                &["nvim", "-S", "s.vim", "+lua os.exit()"],
                "/home/u",
                FlagNotListed,
            ),
        ] {
            assert_eq!(run(argv, cwd), Err(reason), "{argv:?} in {cwd}");
        }
    }

    #[test]
    fn identity_and_attempt_come_first() {
        let r = record(&["nvim"], "/home/u");
        let mut root = Fake::new();
        root.root = true;
        assert_eq!(decide(&r, &TrustRules::builtin(), &root), Err(Reason::Root));
        assert_eq!(
            decide(&r, &TrustRules::failed("bad"), &Fake::new()),
            Err(Reason::ConfigFailed)
        );
        let mut other = r.clone();
        other.uid = UID + 1;
        assert_eq!(
            decide(&other, &TrustRules::builtin(), &Fake::new()),
            Err(Reason::OtherUser)
        );
        let mut tried = r.clone();
        tried.attempted = true;
        assert_eq!(
            decide(&tried, &TrustRules::builtin(), &Fake::new()),
            Err(Reason::AlreadyTried)
        );
        let mut nowhere = r;
        nowhere.cwd = None;
        assert_eq!(
            decide(&nowhere, &TrustRules::builtin(), &Fake::new()),
            Err(Reason::CwdGone)
        );
    }

    #[test]
    fn user_rules() {
        let rules = parse(
            r#"
            [program.htop]
            dirs = ["/srv"]
            allow = ["-d"]
            ban = ["--tree"]
            [program.nvim]
            allow = ["+42"]
            [program.ssh]
            [program.bash]
            "#,
            Some(Path::new("/home/u")),
        )
        .unwrap();
        let go = |argv: &[&str], cwd: &str| {
            decide(&record(argv, cwd), &rules, &Fake::new()).map(|p| p.argv)
        };
        assert!(go(&["htop", "-d", "10"], "/srv/work").is_ok());
        assert_eq!(go(&["htop"], "/home/u"), Err(Reason::CwdNotAllowed));
        assert_eq!(
            go(&["htop", "--tree", "--nope"], "/srv"),
            Err(Reason::FlagBanned)
        );
        // A listed `+` argument matches only itself.
        assert!(go(&["nvim", "+42", "notes.md"], "/home/u").is_ok());
        assert_eq!(go(&["nvim", "+!id"], "/home/u"), Err(Reason::FlagNotListed));
        // A wrapper stays one with a rule; without arguments it isn't.
        assert!(go(&["ssh", "devbox"], "/home/u").is_ok());
        assert_eq!(
            go(&["ssh", "devbox", "ls"], "/home/u"),
            Err(Reason::Wrapped)
        );
        assert!(go(&["bash"], "/home/u").is_ok());
        assert_eq!(go(&["bash", "x.sh"], "/home/u"), Err(Reason::Wrapped));
    }

    /// The security model's property tests: an empty config trusts
    /// nothing, and adding a ban never lets more records through.
    #[test]
    fn empty_rules_trust_nothing_and_bans_only_refuse() {
        let argvs: Vec<Vec<&str>> = vec![
            vec!["claude"],
            vec!["claude", "--resume", "x"],
            vec!["claude", "--dangerously-skip-permissions"],
            vec!["nvim", "-S", "f"],
            vec!["nvim", "-R"],
            vec!["htop", "-d", "1"],
            vec!["lazygit", "--debug"],
            vec!["codex", "--model=m", "resume"],
            vec!["sudo", "nvim"],
        ];
        let cwds = ["/home/u", "/home/u/src", "/srv/work", "/tmp"];
        let flags = [
            "--resume",
            "--dangerously-skip-permissions",
            "-S",
            "-R",
            "-d",
            "--model",
            "--debug",
        ];
        let sys = Fake::new();
        for argv in &argvs {
            for cwd in cwds {
                let r = record(argv, cwd);
                assert!(
                    decide(&r, &TrustRules::empty(), &sys).is_err(),
                    "{argv:?} in {cwd}"
                );
                let base = TrustRules::builtin();
                let passed = decide(&r, &base, &sys).is_ok();
                for program in ["claude", "nvim", "lazygit", "codex"] {
                    for flag in flags {
                        let banned: Vec<Rule> = base
                            .programs()
                            .map(|p| {
                                let mut rule = base.get(p).unwrap().clone();
                                if p == program {
                                    rule.allow.remove(flag);
                                    rule.drop.remove(flag);
                                    rule.ban = BTreeSet::from([flag.to_owned()]);
                                }
                                rule
                            })
                            .collect();
                        let more = TrustRules::from_rules(banned);
                        if decide(&r, &more, &sys).is_ok() {
                            assert!(passed, "banning {flag} for {program} let {argv:?} through");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn wrappers() {
        let w = |argv: &[&str]| wrapper(&argv.iter().map(|&a| a.to_owned()).collect::<Vec<_>>());
        assert!(w(&["/usr/bin/sudo", "-u", "x", "nvim"]));
        assert!(w(&["nohup", "x"]));
        assert!(w(&["zsh", "-lc", "x"]));
        assert!(w(&["sh", "script.sh"]));
        assert!(!w(&["zsh"]));
        assert!(w(&["ssh", "-p", "22", "host"]), "a flag's value counts");
        assert!(!w(&["ssh", "-A", "host"]));
        assert!(!w(&["nvim", "sudo"]));
        assert!(!w(&[]));
    }

    #[test]
    fn the_outermost_record_is_chosen() {
        let owner = |pid| Owner { pid, start_time: 1 };
        let mut shell = record(&["bash"], "/home/u");
        shell.owner = owner(10);
        shell.ancestors = vec![owner(1)];
        shell.first_on_pty = true;
        let mut child = record(&["nvim"], "/home/u");
        child.owner = owner(20);
        child.ancestors = vec![owner(10), owner(1)];
        let mut grandchild = record(&["lazygit"], "/home/u");
        grandchild.owner = owner(30);
        grandchild.ancestors = vec![owner(20), owner(10), owner(1)];
        let all = [grandchild.clone(), child.clone(), shell.clone()];
        assert_eq!(choose(&all).map(|r| r.owner), Some(owner(10)));
        assert_eq!(choose(&all[..2]).map(|r| r.owner), Some(owner(20)));
        // Unrelated records: the one nearest the PTY.
        let mut other = record(&["htop"], "/home/u");
        other.owner = owner(40);
        other.ancestors = vec![owner(10), owner(1)];
        assert_eq!(
            choose(&[other.clone(), grandchild]).map(|r| r.owner),
            Some(owner(40))
        );
        assert_eq!(choose(&[]), None);
    }

    mod os {
        use std::os::unix::fs::PermissionsExt;

        use super::*;

        fn os() -> Os {
            Os {
                uid: rustix::process::geteuid().as_raw(),
                root: false,
                home: None,
                path: Some("relative:/nonexistent:/bin:/usr/bin".into()),
            }
        }

        #[test]
        fn finds_programs_on_absolute_path_entries_only() {
            let sh = os().find("sh").unwrap();
            assert!(sh.is_absolute() && sh.ends_with("sh"));
            assert_eq!(os().find(&sh.to_string_lossy()), Ok(sh.clone()));
            assert_eq!(os().find("no-such-program-x"), Err(Reason::ProgramNotFound));
            assert_eq!(os().find("bin/sh"), Err(Reason::ProgramNotFound));
            assert_eq!(os().find("/"), Err(Reason::ProgramNotFound));
            let none = Os { path: None, ..os() };
            assert_eq!(none.find("sh"), Err(Reason::ProgramNotFound));
        }

        #[test]
        fn programs_others_can_write_are_unsafe() {
            let sh = os().find("sh").unwrap();
            assert_eq!(os().check_program(&sh), Ok(()));
            let dir = std::env::temp_dir().join(format!("baud-gates-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            let prog = dir.join("prog");
            fs::write(&prog, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&prog, fs::Permissions::from_mode(0o700)).unwrap();
            // Under the temporary directory, which is sticky (or private).
            assert_eq!(os().check_program(&prog), Ok(()));
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
            assert_eq!(os().check_program(&prog), Err(Reason::ProgramUnsafe));
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&prog, fs::Permissions::from_mode(0o722)).unwrap();
            assert_eq!(os().check_program(&prog), Err(Reason::ProgramUnsafe));
            let other = Os {
                uid: os().uid.wrapping_add(1),
                ..os()
            };
            fs::set_permissions(&prog, fs::Permissions::from_mode(0o700)).unwrap();
            if os().uid != 0 {
                assert_eq!(other.check_program(&prog), Err(Reason::ProgramUnsafe));
            }
            // Links of the user's own are followed and their targets
            // checked; a folder is not a program.
            let link = dir.join("link");
            std::os::unix::fs::symlink(&sh, &link).unwrap();
            assert_eq!(os().check_program(&link), Ok(()));
            let dirlink = dir.join("dirlink");
            std::os::unix::fs::symlink(sh.parent().unwrap(), &dirlink).unwrap();
            let via = dirlink.join(sh.file_name().unwrap());
            assert_eq!(os().check_program(&via), Ok(()));
            let up = dir.join("..").join(dir.file_name().unwrap()).join("prog");
            assert_eq!(os().check_program(&up), Ok(()));
            assert_eq!(os().check_program(&dir), Err(Reason::ProgramNotFound));
            let looped = dir.join("loop");
            std::os::unix::fs::symlink(&looped, &looped).unwrap();
            assert_eq!(os().check_program(&looped), Err(Reason::ProgramUnsafe));
            // Another user's link could be pointed elsewhere at any time.
            if os().uid == 0 {
                for l in [&link, &dirlink] {
                    std::os::unix::fs::lchown(l, Some(12345), None).unwrap();
                }
                assert_eq!(os().check_program(&link), Err(Reason::ProgramUnsafe));
                assert_eq!(os().check_program(&via), Err(Reason::ProgramUnsafe));
            }
            assert_eq!(os().check_cwd(&dir), Ok(fs::canonicalize(&dir).unwrap()));
            assert_eq!(os().check_cwd(&prog), Err(Reason::CwdGone));
            assert_eq!(other.check_cwd(&dir), Err(Reason::CwdNotOwned));
            fs::remove_dir_all(&dir).unwrap();
            assert_eq!(os().check_cwd(&dir), Err(Reason::CwdGone));
        }
    }
}
