//! Opening a PTY and starting a program in it (Unix).
//!
//! The server opens only the master. The child opens the slave itself, by
//! path, between `fork` and `exec`, so nothing but the child and what it
//! starts ever holds the slave: not the server, and not a process that
//! another thread forks at the same moment (which inherits every fd the
//! server has open, close-on-exec or not, until it execs).
//!
//! That matters on FreeBSD. When a session leader exits, the kernel revokes
//! its controlling terminal if anything else still holds it open, and
//! revoking a terminal discards the output the master hasn't read yet. A
//! program that prints and exits at once (`echo hi`) would lose its output
//! whenever it exited before the server closed its own copy of the slave.
//! With the slave only ever open in the child, the child's own exit closes
//! the last copy and the kernel drains the output instead.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustix::fs::{Access, Mode, OFlags};
use rustix::pty::OpenptFlags;
use rustix::termios::Winsize;

use super::{EnvOp, PtyCommand, PtySize};

/// Opens a PTY master, returning it and the slave's path. Only the master
/// is open; [`command`] has the child open the slave and set the initial
/// window size.
pub(super) fn open_master() -> io::Result<(OwnedFd, CString)> {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd"
    ))]
    let master =
        rustix::pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
    // No O_CLOEXEC for posix_openpt here, so set it right after (as openpty
    // does). Until then a concurrent fork-and-exec could inherit the master.
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd"
    )))]
    let master = {
        let master = rustix::pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
        rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;
        master
    };
    rustix::pty::grantpt(&master)?;
    rustix::pty::unlockpt(&master)?;
    let slave = rustix::pty::ptsname(&master, Vec::new())?;
    Ok((master, slave))
}

/// Sets the window size through the master; the kernel sends the
/// foreground process group SIGWINCH.
///
/// macOS refuses this (ENOTTY) until the slave has been opened once, which
/// is why the child sets the initial size; by the time `spawn` returns, the
/// child has opened the slave and resizing through the master works.
pub(super) fn set_size(master: impl AsFd, size: PtySize) -> io::Result<()> {
    Ok(rustix::termios::tcsetwinsize(master, winsize(size))?)
}

fn winsize(size: PtySize) -> Winsize {
    Winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.pixel_width,
        ws_ypixel: size.pixel_height,
    }
}

/// The window size as the kernel has it.
pub(super) fn get_size(master: impl AsFd) -> io::Result<PtySize> {
    let w = rustix::termios::tcgetwinsize(master)?;
    Ok(PtySize::new(w.ws_col, w.ws_row).with_pixels(w.ws_xpixel, w.ws_ypixel))
}

/// Builds the `Command` that runs `cmd` with the PTY whose slave is at
/// `slave` as its controlling terminal and stdio.
///
/// The environment is the server's (or empty after `env_clear`) with
/// `cmd`'s changes applied, plus `SHELL` if that leaves it unset. The
/// server's own `OSC7577_TOKEN`, if it has one, is never passed on: a
/// child gets a token only when `cmd` sets one (each PTY its own). The
/// working directory is `cmd`'s, else the child's `$HOME`, else the passwd
/// entry's home directory. The program is looked up on the child's `PATH`
/// (relative entries against the working directory) unless it contains a
/// `/`, in which case a relative path is taken from the working directory.
pub(super) fn command(cmd: &PtyCommand, slave: CString) -> io::Result<Command> {
    let mut env = child_env(std::env::vars_os(), &cmd.env);
    let passwd = Passwd::current();

    let shell = shell_from(&env, passwd.as_ref());
    env.entry("SHELL".into()).or_insert_with(|| shell.clone());

    let dir: PathBuf = match &cmd.cwd {
        Some(cwd) => cwd.clone(),
        None => home_from(&env, passwd.as_ref()).unwrap_or_else(|| "/".into()),
    };

    let mut command = match &cmd.program {
        None => {
            // A login shell: argv[0] is `-` plus the shell's name.
            let name = Path::new(&shell).file_name().unwrap_or(shell.as_os_str());
            let mut arg0 = OsString::from("-");
            arg0.push(name);
            let mut command = Command::new(&shell);
            command.arg0(arg0);
            command
        }
        Some(program) => {
            let path = resolve(program, &dir, env.get(OsStr::new("PATH")))?;
            let mut command = Command::new(path);
            command
                .arg0(cmd.arg0.as_ref().unwrap_or(program))
                .args(&cmd.args);
            command
        }
    };
    command.current_dir(&dir).env_clear().envs(&env);

    let size = winsize(cmd.size);
    // SAFETY: `child_setup` makes only async-signal-safe calls (signal,
    // setsid, open, ioctl, dup2, close) and allocates nothing.
    unsafe {
        command.pre_exec(move || child_setup(&slave, size));
    }
    Ok(command)
}

/// The child's environment: `server` (the server's own), without any
/// `OSC7577_TOKEN`, then `ops` applied in order.
fn child_env(
    server: impl Iterator<Item = (OsString, OsString)>,
    ops: &[EnvOp],
) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> = server
        .filter(|(key, _)| key != baud_osc::resume::TOKEN_ENV)
        .collect();
    for op in ops {
        match op {
            EnvOp::Set(key, value) => {
                env.insert(key.clone(), value.clone());
            }
            EnvOp::Remove(key) => {
                env.remove(key);
            }
            EnvOp::Clear => env.clear(),
        }
    }
    env
}

/// Runs in the child between `fork` and `exec`: starts a new session, makes
/// the slave its controlling terminal and stdio, and sets the initial window
/// size (through the slave, since macOS refuses it on the master until the
/// slave has been opened).
fn child_setup(slave: &CStr, size: Winsize) -> io::Result<()> {
    // Handlers reset on exec by themselves, but a disposition the server
    // set to "ignore" would carry over; a program in a terminal expects
    // these at their defaults. (std already cleared the signal mask.)
    for signal in [
        libc::SIGCHLD,
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGTERM,
        libc::SIGALRM,
    ] {
        // SAFETY: SIG_DFL is a valid disposition for each of these.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }

    rustix::process::setsid()?;
    // Not close-on-exec: it becomes the program's stdio below.
    let tty = rustix::fs::open(slave, OFlags::RDWR, Mode::empty())?;
    rustix::process::ioctl_tiocsctty(&tty)?;
    rustix::termios::tcsetwinsize(&tty, size)?;
    rustix::stdio::dup2_stdin(&tty)?;
    rustix::stdio::dup2_stdout(&tty)?;
    rustix::stdio::dup2_stderr(&tty)?;
    if tty.as_raw_fd() <= 2 {
        // It already is one of the stdio fds; closing it would undo that.
        std::mem::forget(tty);
    }
    Ok(())
}

/// Finds the executable `program` names, as described on [`command`].
fn resolve(program: &OsStr, dir: &Path, path: Option<&OsString>) -> io::Result<PathBuf> {
    if program.as_bytes().contains(&b'/') {
        let candidate = dir.join(program);
        return if is_executable(&candidate) {
            Ok(candidate)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is not an executable file", candidate.display()),
            ))
        };
    }
    let Some(path) = path else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no PATH to look up {} on; give it as a path",
                Path::new(program).display()
            ),
        ));
    };
    std::env::split_paths(path)
        .map(|entry| dir.join(entry).join(program))
        .find(|candidate| is_executable(candidate))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} not found on PATH", Path::new(program).display()),
            )
        })
}

/// The shell a login shell runs: `SHELL` from `env` if it is executable,
/// else the passwd entry's shell if it is, else `/bin/sh`.
fn shell_from(env: &BTreeMap<OsString, OsString>, passwd: Option<&Passwd>) -> OsString {
    env.get(OsStr::new("SHELL"))
        .filter(|shell| is_executable(Path::new(shell)))
        .cloned()
        .or_else(|| {
            passwd
                .map(|p| p.shell.clone())
                .filter(|shell| is_executable(Path::new(shell)))
        })
        .unwrap_or_else(|| "/bin/sh".into())
}

/// The home directory: `HOME` from `env`, else the passwd entry's.
fn home_from(env: &BTreeMap<OsString, OsString>, passwd: Option<&Passwd>) -> Option<PathBuf> {
    env.get(OsStr::new("HOME"))
        .filter(|home| !home.is_empty())
        .cloned()
        .or_else(|| {
            passwd
                .map(|p| p.home.clone())
                .filter(|home| !home.is_empty())
        })
        .map(PathBuf::from)
}

/// The shell a child started with the server's own environment gets as its
/// login shell, as [`command`] picks it.
pub(super) fn user_shell() -> PathBuf {
    let env = child_env(std::env::vars_os(), &[]);
    shell_from(&env, Passwd::current().as_ref()).into()
}

/// The home directory a child started with the server's own environment
/// starts in, as [`command`] picks it.
pub(super) fn user_home() -> Option<PathBuf> {
    let env = child_env(std::env::vars_os(), &[]);
    home_from(&env, Passwd::current().as_ref())
}

fn is_executable(path: &Path) -> bool {
    !path.is_dir() && rustix::fs::access(path, Access::EXEC_OK).is_ok()
}

/// The server user's passwd entry: the fallbacks for `HOME` and `SHELL`.
struct Passwd {
    home: OsString,
    shell: OsString,
}

impl Passwd {
    fn current() -> Option<Self> {
        let uid = rustix::process::getuid().as_raw();
        let mut buf = vec![0u8; 4096];
        loop {
            // SAFETY: an all-zero passwd is a valid value to be overwritten.
            let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
            let mut result: *mut libc::passwd = std::ptr::null_mut();
            // SAFETY: every pointer is valid for the call, and `buf` outlives
            // the reads of `entry`'s strings below.
            let rc = unsafe {
                libc::getpwuid_r(
                    uid,
                    &mut entry,
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    &mut result,
                )
            };
            if rc == libc::ERANGE && buf.len() < 1 << 20 {
                buf.resize(buf.len() * 2, 0);
                continue;
            }
            if rc != 0 || result.is_null() {
                return None;
            }
            // SAFETY: on success the fields point to NUL-terminated strings
            // in `buf`.
            let field = |ptr: *const libc::c_char| {
                if ptr.is_null() {
                    OsString::new()
                } else {
                    OsString::from_vec(unsafe { CStr::from_ptr(ptr) }.to_bytes().to_vec())
                }
            };
            return Some(Self {
                home: field(entry.pw_dir),
                shell: field(entry.pw_shell),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(env: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        env.iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect()
    }

    #[test]
    fn the_servers_own_resume_token_is_never_passed_on() {
        let server = pairs(&[("OSC7577_TOKEN", "x"), ("PATH", "/bin")]);
        let env = child_env(server.clone().into_iter(), &[]);
        assert_eq!(env.get(OsStr::new("OSC7577_TOKEN")), None);
        assert_eq!(env.get(OsStr::new("PATH")), Some(&"/bin".into()));
        // A PTY's own token, set on its command, is.
        let ops = [EnvOp::Set("OSC7577_TOKEN".into(), "fresh".into())];
        let env = child_env(server.into_iter(), &ops);
        assert_eq!(env.get(OsStr::new("OSC7577_TOKEN")), Some(&"fresh".into()));
    }

    #[test]
    fn an_empty_home_falls_back_to_the_passwd_entry() {
        let passwd = Passwd {
            home: "/home/p".into(),
            shell: "/bin/sh".into(),
        };
        let env = |home: &str| child_env(pairs(&[("HOME", home)]).into_iter(), &[]);
        assert_eq!(home_from(&env(""), Some(&passwd)), Some("/home/p".into()));
        assert_eq!(home_from(&env("/h"), Some(&passwd)), Some("/h".into()));
        assert_eq!(home_from(&env(""), None), None);
    }

    #[test]
    fn env_values_stay_out_of_debug_output() {
        let mut cmd = PtyCommand::new("sh");
        cmd.env("OSC7577_TOKEN", "sekrit").env_remove("X");
        let shown = format!("{cmd:?}");
        assert!(!shown.contains("sekrit"), "{shown}");
        assert!(shown.contains("OSC7577_TOKEN"), "{shown}");
    }
}
