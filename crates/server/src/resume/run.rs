//! The seventh gate: how a resumed program is started on its block's PTY.
//!
//! The argv array reaches the program as is, never spliced into shell
//! source, and no environment variable comes from the record: the PTY gets
//! the environment any new pane gets (plus its own fresh OSC 7577 token).
//!
//! When the user's shell is a POSIX shell (`sh`, `bash`, `zsh`, `dash`,
//! `ksh` and the like), it is started as a login shell, so its startup
//! files run first, with a fixed script that takes the folder and the argv
//! as positional parameters:
//!
//! - owner was the PTY's first process:
//!   `command cd -- "$1" && shift && exec "$@"; exec "$0"`, so the program
//!   becomes the PTY's first process again;
//! - otherwise: `trap : INT; command cd -- "$1" && shift && command "$@";
//!   trap - INT; exec "$0"`, so the program runs as the shell's job and an
//!   interactive shell follows it. The shell has no job control, so Ctrl-C
//!   reaches it too: the trap keeps it alive to start that shell, and the
//!   program still gets Ctrl-C as it normally would (a caught signal is
//!   reset when a program starts).
//!
//! `command cd` passes over a `cd` function from the startup files.
//!
//! `$0` is the shell itself: if the folder is gone by then, the pane gets
//! an interactive shell instead.
//!
//! The program is passed as an absolute path, so neither a shell function
//! nor an alias of the same name can stand in for it, and `PATH` set by the
//! startup files changes nothing.
//!
//! Any other shell (fish, nushell, tcsh, …) gets the program started
//! directly as the PTY's first process, without startup files.

use std::ffi::OsStr;
use std::path::Path;

use super::gates::Plan;
use crate::pty::PtyCommand;

/// The script a POSIX login shell runs when the program replaces it.
const EXEC: &str = r#"command cd -- "$1" && shift && exec "$@"; exec "$0""#;
/// The script a POSIX login shell runs when the program is its job.
const JOB: &str =
    r#"trap : INT; command cd -- "$1" && shift && command "$@"; trap - INT; exec "$0""#;

/// Shells that take [`EXEC`] and [`JOB`] as they are.
const POSIX: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "ksh93", "mksh", "oksh", "loksh", "yash", "ash",
];

/// Whether `shell` runs the scripts above.
pub fn is_posix(shell: &Path) -> bool {
    shell
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| POSIX.contains(&name))
}

/// The command that resumes `plan` with `shell` as the user's shell.
pub fn command(plan: &Plan, shell: &Path) -> PtyCommand {
    let args = &plan.argv[1..];
    if !is_posix(shell) {
        let mut cmd = PtyCommand::new(&plan.program);
        cmd.args(args).cwd(&plan.cwd);
        return cmd;
    }
    let name = shell.file_name().unwrap_or(shell.as_os_str());
    let mut arg0 = std::ffi::OsString::from("-");
    arg0.push(name);
    let mut cmd = PtyCommand::new(shell);
    cmd.arg0(arg0)
        .arg("-c")
        .arg(if plan.first_on_pty { EXEC } else { JOB })
        .arg(shell)
        .arg(&plan.cwd)
        .arg(&plan.program)
        .args(args)
        // Where the shell starts, before its startup files run; the script
        // changes to it again after them.
        .cwd(&plan.cwd);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(first: bool) -> Plan {
        Plan {
            program: "/usr/bin/nvim".into(),
            argv: vec!["nvim".into(), "-S".into(), "$(touch x)".into()],
            cwd: "/home/u/src".into(),
            first_on_pty: first,
        }
    }

    #[test]
    fn posix_shells() {
        assert!(is_posix(Path::new("/bin/bash")));
        assert!(is_posix(Path::new("/usr/bin/zsh")));
        assert!(!is_posix(Path::new("/usr/bin/fish")));
        assert!(!is_posix(Path::new("/")));
    }

    #[test]
    fn a_posix_login_shell_runs_the_argv_as_parameters() {
        let shown = format!("{:?}", command(&plan(true), Path::new("/bin/bash")));
        for part in [
            "\"/bin/bash\"",
            "\"-bash\"",
            "\"-c\"",
            "exec \\\"$@\\\"; exec \\\"$0\\\"",
            "\"/home/u/src\"",
            "\"/usr/bin/nvim\"",
            "\"$(touch x)\"",
        ] {
            assert!(shown.contains(part), "{part} in {shown}");
        }
        let job = format!("{:?}", command(&plan(false), Path::new("/bin/sh")));
        assert!(job.contains("trap : INT;"), "{job}");
        assert!(
            job.contains("command \\\"$@\\\"; trap - INT; exec \\\"$0\\\""),
            "{job}"
        );
    }

    /// The scripts run the program by its path with its arguments as they
    /// are, even when the shell has a function of that very name (bash
    /// allows slashes in function names), and change to the folder after
    /// the startup files moved elsewhere.
    #[test]
    fn the_scripts_run_the_binary_not_a_function() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        use crate::resume::gates::{Os, System};

        let Ok(bash) = Os::current().find("bash") else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("baud-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let prog = dir.join("prog");
        std::fs::write(&prog, "#!/bin/sh\nprintf '%s|' \"$PWD\" \"$@\" > out\n").unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
        // What a user's startup files might do.
        let env = dir.join("env.sh");
        std::fs::write(
            &env,
            format!(
                "{p}() {{ echo function > \"{d}/out\"; }}\nprog() {{ {p}; }}\ncd /\n",
                p = prog.display(),
                d = dir.display()
            ),
        )
        .unwrap();
        for script in [EXEC, JOB] {
            let _ = std::fs::remove_file(dir.join("out"));
            let status = Command::new(&bash)
                .env("BASH_ENV", &env)
                .arg("-c")
                .arg(script)
                // `$0`: what JOB execs afterwards; `true` ends at once.
                .arg("true")
                .arg(&dir)
                .arg(&prog)
                .args(["$(touch pwned)", "a b", ""])
                .current_dir("/")
                .status()
                .unwrap();
            assert!(status.success(), "{script}");
            let out = std::fs::read_to_string(dir.join("out")).unwrap();
            assert_eq!(
                out,
                format!("{}|$(touch pwned)|a b||", dir.display()),
                "{script}"
            );
            assert!(!dir.join("pwned").exists() && !Path::new("/pwned").exists());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Ctrl-C reaches the whole foreground group: a program it kills
    /// still leaves the job script alive to start the interactive shell.
    #[test]
    fn ctrl_c_in_a_job_still_ends_in_a_shell() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        use crate::resume::gates::{Os, System};

        let dir = std::env::temp_dir().join(format!("baud-run-int-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let script = |name: &str, body: &str| {
            let p = dir.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
            p
        };
        // Like Ctrl-C: SIGINT to the whole process group.
        let prog = script("prog", "kill -INT 0; sleep 1");
        let after = script("after", "touch shell-started");
        for shell in ["sh", "bash", "dash"] {
            let Ok(shell) = Os::current().find(shell) else {
                continue;
            };
            let _ = std::fs::remove_file(dir.join("shell-started"));
            let status = Command::new(&shell)
                .arg("-c")
                .arg(JOB)
                .arg(&after)
                .arg(&dir)
                .arg(&prog)
                .process_group(0)
                .status()
                .unwrap();
            assert!(
                dir.join("shell-started").exists(),
                "{}: {status:?}",
                shell.display()
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn other_shells_start_the_program_directly() {
        let shown = format!("{:?}", command(&plan(false), Path::new("/usr/bin/fish")));
        assert!(shown.contains("\"/usr/bin/nvim\""), "{shown}");
        assert!(!shown.contains("-c"), "{shown}");
    }
}
