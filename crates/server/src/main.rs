//! `baud-server`: runs a Baud server in the foreground until SIGTERM or
//! SIGINT. Service units (systemd, launchd, rc.d) start this binary; the
//! `baud` CLI talks to it over its socket.
//!
//! All the work is in [`baud_server::daemon`]; this only reads the command
//! line and the environment, including the socket a service manager may
//! have passed (socket activation, see
//! [`baud_server::listener::activation`]).

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    unix::main()
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("baud-server: only Unix systems are supported so far");
    std::process::ExitCode::FAILURE
}

#[cfg(unix)]
mod unix {
    use std::ffi::OsString;
    use std::os::fd::OwnedFd;
    use std::path::PathBuf;
    use std::process::ExitCode;

    use baud_proto::local;
    use baud_server::daemon::{Daemon, DaemonConfig};
    use baud_server::listener::{DEFAULT_NAME, activation};
    use baud_server::persist::paths;

    const USAGE: &str = "\
Usage: baud-server [OPTIONS]

Runs a Baud server in the foreground until SIGTERM or SIGINT.

Under socket activation (LISTEN_PID and LISTEN_FDS, as systemd sets them),
it serves on the socket passed in, which must be the Unix socket it would
otherwise bind itself: <runtime dir>/baud/NAME.sock.

Options:
  --name NAME         Server name: the socket is <runtime dir>/baud/NAME.sock
                      and the state is in <state dir>/servers/NAME
                      (default: default)
  --runtime-dir DIR   Where the socket's directory goes (default:
                      $XDG_RUNTIME_DIR, else /run/user/<uid>, else
                      <state base>/hosts/<machine key>/run, or
                      <state base>/run on macOS)
  --state-dir DIR     Where saved state goes (default: <state base>/hosts/
                      <machine key>, where the state base is
                      $XDG_STATE_HOME/baud, ~/.local/state/baud, or
                      ~/Library/Application Support/baud on macOS, and the
                      machine key is a hash of /etc/machine-id or the like,
                      so hosts sharing a home over NFS don't collide)
  -h, --help          Print this help
  -V, --version       Print the version
";

    struct Args {
        name: String,
        runtime_dir: Option<PathBuf>,
        state_dir: Option<PathBuf>,
    }

    enum Parsed {
        Run(Args),
        Exit(ExitCode),
    }

    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Parsed, String> {
        let mut out = Args {
            name: DEFAULT_NAME.to_owned(),
            runtime_dir: None,
            state_dir: None,
        };
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let arg = arg
                .into_string()
                .map_err(|a| format!("unexpected argument {a:?}"))?;
            let mut value = |flag: &str| {
                args.next()
                    .ok_or_else(|| format!("{flag} needs a value"))
                    .map(PathBuf::from)
            };
            match arg.as_str() {
                "-h" | "--help" => {
                    print!("{USAGE}");
                    return Ok(Parsed::Exit(ExitCode::SUCCESS));
                }
                "-V" | "--version" => {
                    println!("baud-server {}", env!("CARGO_PKG_VERSION"));
                    return Ok(Parsed::Exit(ExitCode::SUCCESS));
                }
                "--name" => {
                    out.name = value("--name")?
                        .into_os_string()
                        .into_string()
                        .map_err(|n| format!("invalid server name {n:?}"))?;
                }
                "--runtime-dir" => out.runtime_dir = Some(value("--runtime-dir")?),
                "--state-dir" => out.state_dir = Some(value("--state-dir")?),
                other => return Err(format!("unexpected argument {other:?}")),
            }
        }
        Ok(Parsed::Run(out))
    }

    pub fn main() -> ExitCode {
        // SAFETY: first thing in main: no other thread exists yet, and
        // nothing has touched descriptor 3.
        let activated = match unsafe { activation::take_from_env() } {
            Ok(fd) => fd,
            Err(e) => {
                eprintln!("baud-server: {e}");
                return ExitCode::FAILURE;
            }
        };
        let args = match parse(std::env::args_os().skip(1)) {
            Ok(Parsed::Run(args)) => args,
            Ok(Parsed::Exit(code)) => return code,
            Err(e) => {
                eprintln!("baud-server: {e}\n\n{USAGE}");
                return ExitCode::from(2);
            }
        };
        match run(args, activated) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("baud-server: {e}");
                ExitCode::FAILURE
            }
        }
    }

    fn run(args: Args, activated: Option<OwnedFd>) -> Result<(), Box<dyn std::error::Error>> {
        // $XDG_RUNTIME_DIR, /run/user/<uid>, then a directory under the
        // state directory (containers, FreeBSD, macOS): the same chain the
        // clients follow to find the socket. Nothing is created until every
        // argument has been checked.
        let (runtime_dir, found) = match args.runtime_dir {
            Some(dir) => (dir, None),
            None => {
                let found = local::runtime_dir().ok_or(
                    "no runtime directory: XDG_RUNTIME_DIR is not set, \
                     /run/user/<uid> is missing, and home or the machine ID \
                     can't be found; pass --runtime-dir",
                )?;
                (found.path.clone(), Some(found))
            }
        };
        let state_dir = match args.state_dir {
            Some(dir) => dir,
            None => paths::state_dir()
                .ok_or("cannot tell where home is or which machine this is; pass --state-dir")?,
        };
        if !runtime_dir.is_absolute() || !state_dir.is_absolute() {
            return Err("--runtime-dir and --state-dir must be absolute paths".into());
        }
        let mut config = DaemonConfig::named(&args.name, &runtime_dir, &state_dir)?;
        config.stop_on_signals = true;
        // A socket handed over by systemd already exists where systemd made
        // it, so there is nothing to create.
        if let (Some(found), None) = (&found, &activated) {
            paths::create_runtime_dir(found).map_err(|e| {
                format!(
                    "cannot create runtime directory {}: {e}",
                    found.path.display()
                )
            })?;
        }
        let server_dir = config.state_dir.clone();
        let how = if activated.is_some() {
            " (socket activation)"
        } else {
            ""
        };
        let daemon = match activated {
            Some(socket) => Daemon::start_activated(config, socket)?,
            None => Daemon::start(config)?,
        };
        let r = daemon.recovery();
        if r.created {
            eprintln!("baud-server: new state in {}", server_dir.display());
        } else {
            eprintln!(
                "baud-server: restored state from {} (generation {}, {} journal records)",
                server_dir.display(),
                r.generation,
                r.records_replayed
            );
        }
        eprintln!(
            "baud-server: listening on {}{how}",
            daemon.socket_path().display()
        );
        daemon.run()?;
        eprintln!("baud-server: stopped");
        Ok(())
    }
}
