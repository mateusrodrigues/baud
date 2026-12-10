//! `baud-server`: runs a Baud server in the foreground until SIGTERM or
//! SIGINT. Service units (systemd, launchd, rc.d) start this binary; the
//! `baud` CLI talks to it over its socket.
//!
//! All the work is in [`baud_server::daemon`]; this only reads the command
//! line and the environment.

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
    use std::os::unix::fs::DirBuilderExt;
    use std::path::PathBuf;
    use std::process::ExitCode;

    use baud_proto::local;
    use baud_server::daemon::{Daemon, DaemonConfig};
    use baud_server::listener::DEFAULT_NAME;
    use baud_server::persist::paths;

    const USAGE: &str = "\
Usage: baud-server [OPTIONS]

Runs a Baud server in the foreground until SIGTERM or SIGINT.

Options:
  --name NAME         Server name: the socket is <runtime dir>/baud/NAME.sock
                      and the state is in <state dir>/servers/NAME
                      (default: default)
  --runtime-dir DIR   Where the socket's directory goes
                      (default: $XDG_RUNTIME_DIR; on macOS and FreeBSD,
                      if that is unset, run/ in the default state dir)
  --state-dir DIR     Where saved state goes (default: $XDG_STATE_HOME/baud,
                      ~/.local/state/baud, or ~/Library/Application
                      Support/baud on macOS)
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

    /// `<state dir>/run` (see [`local::fallback_runtime_dir`]), created
    /// owner-only if missing. Nobody else provides it, unlike
    /// `$XDG_RUNTIME_DIR`. The listener checks it like any runtime
    /// directory, so an existing one that is someone else's, or that others
    /// can write to, still stops the server.
    fn fallback_runtime_dir() -> Result<PathBuf, Box<dyn std::error::Error>> {
        let dir = local::fallback_runtime_dir()
            .ok_or("XDG_RUNTIME_DIR is not set and neither is HOME; pass --runtime-dir")?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        Ok(dir)
    }

    pub fn main() -> ExitCode {
        let args = match parse(std::env::args_os().skip(1)) {
            Ok(Parsed::Run(args)) => args,
            Ok(Parsed::Exit(code)) => return code,
            Err(e) => {
                eprintln!("baud-server: {e}\n\n{USAGE}");
                return ExitCode::from(2);
            }
        };
        match run(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("baud-server: {e}");
                ExitCode::FAILURE
            }
        }
    }

    fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
        let runtime_dir = match args.runtime_dir {
            Some(dir) => dir,
            // Relative or empty values are ignored, as the XDG spec asks.
            None => match local::runtime_dir_from_env() {
                Some(dir) => dir,
                None if local::HAS_RUNTIME_DIR_FALLBACK => fallback_runtime_dir()?,
                None => return Err("XDG_RUNTIME_DIR is not set; pass --runtime-dir".into()),
            },
        };
        let state_dir = match args.state_dir {
            Some(dir) => dir,
            None => paths::state_dir().ok_or("cannot tell where home is; pass --state-dir")?,
        };
        if !runtime_dir.is_absolute() || !state_dir.is_absolute() {
            return Err("--runtime-dir and --state-dir must be absolute paths".into());
        }
        let mut config = DaemonConfig::named(&args.name, runtime_dir, &state_dir)?;
        config.stop_on_signals = true;
        let server_dir = config.state_dir.clone();
        let daemon = Daemon::start(config)?;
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
            "baud-server: listening on {}",
            daemon.socket_path().display()
        );
        daemon.run()?;
        eprintln!("baud-server: stopped");
        Ok(())
    }
}
