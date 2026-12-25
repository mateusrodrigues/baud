//! Resume trust rules: the built-in allowlist and the user's `resume.toml`.
//!
//! A rule names a program (the base name of a record's `argv[0]`), the
//! folders it may resume in, and how each flag is treated: allowed,
//! dropped (removed from `argv` before it runs) or banned (the record isn't
//! resumed). No rule, no resume.
//!
//! # The built-in allowlist
//!
//! `claude`, `codex`, `nvim` (`-S` only) and `lazygit`, in folders under the
//! home directory only (see [`builtin`]). Shells, interpreters, `ssh` and
//! `sudo` are never on it. Anything else is opt-in.
//!
//! # `resume.toml`
//!
//! Data only, no logic:
//!
//! ```toml
//! # The built-in rules apply unless this is false.
//! builtin = true
//!
//! [program.claude]          # replaces the built-in rule of that name
//! dirs = ["~/src", "/srv/work"]   # default: under the home directory
//! allow = ["--resume", "--continue", "--model"]
//! drop = ["--dangerously-skip-permissions"]
//! ban = []
//! ```
//!
//! - A flag is an argument that starts with `-` or `+` (`nvim +cmd`). Each
//!   one in a record must be allowed or dropped, or the record isn't
//!   resumed; `--name=value` matches the flag `--name`, and a `+` argument
//!   matches only itself. Other arguments ride on the rule.
//! - `dirs` are absolute, or start with `~/` for the home directory. A
//!   record resumes only in one of them or below it.
//! - Unknown keys, a flag listed twice, a relative folder or a bad program
//!   name make the file fail.
//!
//! The file must be a regular file owned by the server's user that no one
//! else can read or write (mode 0600), at most [`MAX_FILE_LEN`] bytes. A
//! missing file means the built-in rules only. Any other failure means no
//! rule at all, built-ins included: [`TrustRules::failed`] says why, and
//! every record is refused with `config_failed`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

/// The rules file's name, in Baud's config directory.
pub const RULES_FILE: &str = "resume.toml";

/// The largest rules file read, in bytes.
pub const MAX_FILE_LEN: u64 = 64 * 1024;

/// Where a program may resume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dirs {
    /// The home directory and anything below it.
    Home,
    /// One of these folders (absolute) or anything below it.
    Only(Vec<PathBuf>),
}

/// One program's rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    /// The base name it matches.
    pub program: String,
    pub dirs: Dirs,
    pub allow: BTreeSet<String>,
    pub drop: BTreeSet<String>,
    pub ban: BTreeSet<String>,
}

impl Rule {
    fn new(program: &str, dirs: Dirs, allow: &[&str], drop: &[&str]) -> Self {
        let set = |flags: &[&str]| flags.iter().map(|&f| f.to_owned()).collect();
        Self {
            program: program.to_owned(),
            dirs,
            allow: set(allow),
            drop: set(drop),
            ban: BTreeSet::new(),
        }
    }
}

/// The built-in allowlist, decided in the design docs. The flag names
/// still need checking against each program's documentation before a
/// release.
pub fn builtin() -> Vec<Rule> {
    vec![
        Rule::new(
            "claude",
            Dirs::Home,
            &["--resume", "--continue", "--model"],
            &["--dangerously-skip-permissions"],
        ),
        // `codex resume <id>`: `resume` and the id are plain arguments.
        Rule::new(
            "codex",
            Dirs::Home,
            &["--model"],
            &["--dangerously-bypass-approvals-and-sandbox"],
        ),
        Rule::new("nvim", Dirs::Home, &["-S"], &[]),
        Rule::new("lazygit", Dirs::Home, &[], &[]),
    ]
}

/// The rules in force: the built-ins and the user's file, or none at all
/// if the file failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustRules {
    rules: BTreeMap<String, Rule>,
    failed: Option<String>,
}

impl TrustRules {
    /// No rule at all: nothing resumes.
    pub fn empty() -> Self {
        Self {
            rules: BTreeMap::new(),
            failed: None,
        }
    }

    /// The built-in rules only.
    pub fn builtin() -> Self {
        Self::from_rules(builtin())
    }

    /// Exactly these rules.
    pub fn from_rules(rules: impl IntoIterator<Item = Rule>) -> Self {
        Self {
            rules: rules.into_iter().map(|r| (r.program.clone(), r)).collect(),
            failed: None,
        }
    }

    /// Rules that failed to load, for `why`: no rule applies.
    pub fn failed(why: impl Into<String>) -> Self {
        Self {
            rules: BTreeMap::new(),
            failed: Some(why.into()),
        }
    }

    /// Reads the rules file at `path`, expanding `~/` with `home`. Never
    /// fails: a missing file gives the built-ins, and anything wrong with
    /// it gives [`failed`](Self::failed) rules that trust nothing.
    pub fn load(path: &Path, home: Option<&Path>, uid: u32) -> Self {
        match read_checked(path, uid) {
            Ok(None) => Self::builtin(),
            Ok(Some(text)) => match parse(&text, home) {
                Ok(rules) => rules,
                Err(e) => Self::failed(format!("{}: {e}", path.display())),
            },
            Err(e) => Self::failed(format!("{}: {e}", path.display())),
        }
    }

    /// Why the rules file failed, if it did. Then nothing resumes.
    pub fn failure(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    /// The rule for a program's base name.
    pub fn get(&self, program: &str) -> Option<&Rule> {
        if self.failed.is_some() {
            return None;
        }
        self.rules.get(program)
    }

    /// The programs that have a rule, in order.
    pub fn programs(&self) -> impl Iterator<Item = &str> {
        self.rules.keys().map(String::as_str)
    }
}

/// Why the rules file couldn't be read.
#[derive(Debug)]
pub enum FileError {
    Io(io::Error),
    NotRegular,
    BadOwner(u32),
    BadMode(u32),
    TooLarge,
    NotUtf8,
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::NotRegular => f.write_str("not a regular file"),
            Self::BadOwner(uid) => write!(f, "owned by uid {uid}, not the server's user"),
            Self::BadMode(mode) => write!(
                f,
                "mode {mode:04o} lets others read or write it (chmod 600 it)"
            ),
            Self::TooLarge => write!(f, "larger than {MAX_FILE_LEN} bytes"),
            Self::NotUtf8 => f.write_str("not UTF-8"),
        }
    }
}

/// Opens and checks the file, then reads it; `None` if it doesn't exist.
/// The checks run on the open file, so the file read is the one checked.
fn read_checked(path: &Path, uid: u32) -> Result<Option<String>, FileError> {
    // Non-blocking, so a FIFO in its place can't hang the open; it is
    // refused as not a regular file.
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(FileError::Io(e)),
    };
    let meta = file.metadata().map_err(FileError::Io)?;
    if !meta.is_file() {
        return Err(FileError::NotRegular);
    }
    if meta.uid() != uid {
        return Err(FileError::BadOwner(meta.uid()));
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(FileError::BadMode(mode));
    }
    if meta.len() > MAX_FILE_LEN {
        return Err(FileError::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_LEN + 1)
        .read_to_end(&mut bytes)
        .map_err(FileError::Io)?;
    if bytes.len() as u64 > MAX_FILE_LEN {
        return Err(FileError::TooLarge);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| FileError::NotUtf8)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIn {
    #[serde(default = "yes")]
    builtin: bool,
    #[serde(default)]
    program: BTreeMap<String, RuleIn>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleIn {
    dirs: Option<Vec<String>>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    drop: Vec<String>,
    #[serde(default)]
    ban: Vec<String>,
}

fn yes() -> bool {
    true
}

/// Parses a rules file's text. `home` expands `~/` in `dirs`.
pub fn parse(text: &str, home: Option<&Path>) -> Result<TrustRules, String> {
    let file: FileIn = toml::from_str(text).map_err(|e| e.message().to_owned())?;
    let mut rules: BTreeMap<String, Rule> = if file.builtin {
        builtin()
            .into_iter()
            .map(|r| (r.program.clone(), r))
            .collect()
    } else {
        BTreeMap::new()
    };
    for (program, r) in file.program {
        check_program(&program)?;
        let dirs = match r.dirs {
            None => Dirs::Home,
            Some(dirs) if dirs.is_empty() => {
                return Err(format!(
                    "program {program:?}: dirs is empty; leave it out for the home directory"
                ));
            }
            Some(dirs) => Dirs::Only(
                dirs.iter()
                    .map(|d| dir(d, home).map_err(|e| format!("program {program:?}: {e}")))
                    .collect::<Result<_, _>>()?,
            ),
        };
        let mut seen = BTreeSet::new();
        let mut set = |list: Vec<String>| -> Result<BTreeSet<String>, String> {
            for flag in &list {
                check_flag(flag).map_err(|e| format!("program {program:?}: {e}"))?;
                if !seen.insert(flag.clone()) {
                    return Err(format!(
                        "program {program:?}: flag {flag:?} is listed twice"
                    ));
                }
            }
            Ok(list.into_iter().collect())
        };
        let rule = Rule {
            allow: set(r.allow)?,
            drop: set(r.drop)?,
            ban: set(r.ban)?,
            program: program.clone(),
            dirs,
        };
        rules.insert(program, rule);
    }
    Ok(TrustRules {
        rules,
        failed: None,
    })
}

fn check_program(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && !name.contains(['/', '\0']);
    if ok {
        Ok(())
    } else {
        Err(format!("{name:?} is not a program name"))
    }
}

fn check_flag(flag: &str) -> Result<(), String> {
    let ok = flag.starts_with(['-', '+'])
        && !flag.contains('=')
        && !flag.chars().any(|c| c.is_whitespace() || c.is_control());
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{flag:?} is not a flag (it must start with '-' or '+' and hold no '=' or spaces)"
        ))
    }
}

/// An allowed folder: absolute, or `~/…` under `home`, with no `..`.
fn dir(text: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let path = if text == "~" {
        home.ok_or("no home directory to expand \"~\" with")?
            .to_owned()
    } else if let Some(rest) = text.strip_prefix("~/") {
        home.ok_or_else(|| format!("no home directory to expand {text:?} with"))?
            .join(rest)
    } else {
        PathBuf::from(text)
    };
    if !path.is_absolute() {
        return Err(format!(
            "folder {text:?} is not absolute (start it with / or ~/)"
        ));
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(format!("folder {text:?} holds \"..\""));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> Option<&'static Path> {
        Some(Path::new("/home/u"))
    }

    #[test]
    fn the_builtins() {
        let rules = TrustRules::builtin();
        assert_eq!(
            rules.programs().collect::<Vec<_>>(),
            ["claude", "codex", "lazygit", "nvim"]
        );
        let claude = rules.get("claude").unwrap();
        assert!(claude.drop.contains("--dangerously-skip-permissions"));
        assert_eq!(claude.dirs, Dirs::Home);
        assert_eq!(
            rules.get("nvim").unwrap().allow,
            BTreeSet::from(["-S".to_owned()])
        );
        for never in ["sh", "bash", "zsh", "python", "node", "ssh", "sudo"] {
            assert!(rules.get(never).is_none(), "{never}");
        }
    }

    #[test]
    fn an_empty_file_is_the_builtins() {
        assert_eq!(parse("", home()).unwrap(), TrustRules::builtin());
        assert_eq!(
            parse("builtin = false", home()).unwrap(),
            TrustRules::empty()
        );
    }

    #[test]
    fn a_file_adds_and_replaces_rules() {
        let rules = parse(
            r#"
            [program.claude]
            allow = ["--resume"]

            [program.htop]
            dirs = ["~/src", "/srv/work", "~"]
            allow = ["-d"]
            drop = ["--no-color"]
            ban = ["--readonly"]
            "#,
            home(),
        )
        .unwrap();
        let claude = rules.get("claude").unwrap();
        assert_eq!(claude.allow, BTreeSet::from(["--resume".to_owned()]));
        assert!(claude.drop.is_empty(), "replaced, not merged");
        let htop = rules.get("htop").unwrap();
        assert_eq!(
            htop.dirs,
            Dirs::Only(vec![
                "/home/u/src".into(),
                "/srv/work".into(),
                "/home/u".into()
            ])
        );
        assert!(htop.ban.contains("--readonly"));
        assert!(rules.get("nvim").is_some(), "built-ins stay");
    }

    #[test]
    fn mistakes_fail_the_whole_file() {
        for (text, why) in [
            ("bultin = true", "unknown key"),
            ("[program.x]\nallowed = [\"-a\"]", "unknown rule key"),
            (
                "[program.x]\nallow = [\"-a\"]\ndrop = [\"-a\"]",
                "listed twice",
            ),
            ("[program.x]\nallow = [\"a\"]", "not a flag"),
            ("[program.x]\nallow = [\"+a b\"]", "space in a + flag"),
            ("[program.x]\nallow = [\"--a=b\"]", "flag with a value"),
            ("[program.x]\ndirs = [\"src\"]", "relative folder"),
            ("[program.x]\ndirs = [\"/a/../b\"]", "dot-dot"),
            ("[program.x]\ndirs = []", "empty dirs"),
            ("[program.\"a/b\"]", "slash in name"),
            ("[program.\"\"]", "empty name"),
            ("builtin = \"yes\"", "wrong type"),
            ("[[program]]", "wrong shape"),
            ("not toml", "syntax"),
        ] {
            assert!(parse(text, home()).is_err(), "{why}: {text}");
        }
        assert!(parse("[program.x]\ndirs = [\"~/a\"]", None).is_err());
    }

    #[test]
    fn failed_rules_trust_nothing() {
        let rules = TrustRules::failed("broken");
        assert_eq!(rules.failure(), Some("broken"));
        assert!(rules.get("claude").is_none());
    }

    mod files {
        use std::fs;
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        use super::*;

        struct Dir(PathBuf);

        impl Dir {
            fn new(name: &str) -> Self {
                let p =
                    std::env::temp_dir().join(format!("baud-rules-{name}-{}", std::process::id()));
                let _ = fs::remove_dir_all(&p);
                fs::create_dir(&p).unwrap();
                Self(p)
            }

            fn write(&self, mode: u32, text: &str) -> PathBuf {
                let path = self.0.join(RULES_FILE);
                let _ = fs::remove_file(&path);
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .open(&path)
                    .unwrap()
                    .write_all(text.as_bytes())
                    .unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                path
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

        #[test]
        fn a_missing_file_is_the_builtins() {
            let d = Dir::new("missing");
            let rules = TrustRules::load(&d.0.join(RULES_FILE), home(), uid());
            assert_eq!(rules, TrustRules::builtin());
        }

        #[test]
        fn a_private_file_loads() {
            let d = Dir::new("private");
            let path = d.write(0o600, "builtin = false\n[program.htop]\n");
            let rules = TrustRules::load(&path, home(), uid());
            assert_eq!(rules.programs().collect::<Vec<_>>(), ["htop"]);
        }

        #[test]
        fn a_file_others_can_open_fails() {
            let d = Dir::new("open");
            for mode in [0o644, 0o640, 0o620, 0o602, 0o660] {
                let path = d.write(mode, "");
                let rules = TrustRules::load(&path, home(), uid());
                let why = rules.failure().unwrap_or_default().to_owned();
                assert!(why.contains("chmod 600"), "{mode:o}: {why}");
                assert!(rules.get("claude").is_none(), "{mode:o}");
            }
        }

        #[test]
        fn a_file_of_another_user_fails() {
            let d = Dir::new("owner");
            let path = d.write(0o600, "");
            let rules = TrustRules::load(&path, home(), uid().wrapping_add(1));
            assert!(rules.failure().unwrap().contains("owned by uid"));
        }

        #[test]
        fn a_fifo_fails_without_hanging() {
            let d = Dir::new("fifo");
            let path = d.0.join(RULES_FILE);
            let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: a valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            let rules = TrustRules::load(&path, home(), uid());
            assert!(rules.failure().unwrap().contains("not a regular file"));
        }

        #[test]
        fn a_folder_or_a_large_or_bad_file_fails() {
            let d = Dir::new("bad");
            let rules = TrustRules::load(&d.0, home(), uid());
            assert!(rules.failure().is_some());
            let path = d.write(0o600, &"#".repeat(MAX_FILE_LEN as usize + 1));
            let rules = TrustRules::load(&path, home(), uid());
            assert!(rules.failure().unwrap().contains("larger"));
            let path = d.write(0o600, "builtin = maybe");
            assert!(TrustRules::load(&path, home(), uid()).failure().is_some());
        }
    }
}
