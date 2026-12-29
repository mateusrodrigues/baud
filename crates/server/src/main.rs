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
    use std::net::{IpAddr, SocketAddr};
    use std::os::fd::OwnedFd;
    use std::path::PathBuf;
    use std::process::ExitCode;

    use baud_proto::local;
    use baud_server::daemon::{Daemon, DaemonConfig};
    use baud_server::listener::{DEFAULT_NAME, activation};
    use baud_server::network::{DEFAULT_BIND, DEFAULT_PORT, NetworkConfig, devices, host_key};
    use baud_server::persist::paths;
    use baud_server::resume::{KeyChoice, ResumeConfig, rules};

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
  --quic              Listen for clients over the network, on QUIC with
                      mutual TLS 1.3: only devices listed in the
                      authorized_devices file get in. Binds 127.0.0.1:19200
                      (UDP) unless --quic-listen says otherwise. Off by
                      default, and refused when running as root
  --quic-listen ADDR  Listen on QUIC at ADDR: an IP address, with an
                      optional port (192.0.2.1, 0.0.0.0:19200, [::]:19200;
                      the port defaults to 19200). Implies --quic
  --authorized-devices FILE
                      The trusted device keys for --quic (default:
                      $XDG_CONFIG_HOME/baud/authorized_devices, else
                      ~/.config/baud/authorized_devices, created empty if
                      it doesn't exist; a FILE given here must exist).
                      `baud pair` adds devices to it. It must belong to the
                      server's user and not be writable by others; it is
                      re-read when it changes. The host key
                      clients pin is <server state dir>/host_key, created
                      on first use
  --osc7              Track each block's working directory from the OSC 7
                      reports shells send, for the event bus. Off by
                      default; reports naming another machine are ignored
  --resume-rules FILE The trust rules for program resume (default:
                      $XDG_CONFIG_HOME/baud/resume.toml, else
                      ~/.config/baud/resume.toml). Without the file, only
                      the built-in rules apply; a file that fails to load,
                      or that others can read or write, trusts nothing
  --resume-key-file   Keep the key that seals the resume journal in
                      <server state dir>/resume.key (0600) rather than the
                      OS keystore (the Secret Service, or the login keychain
                      on macOS); a journal sealed under a keystore key is
                      then given up. Without a keystore the key goes there
                      anyway, and a copy of the state directory carries it.
                      While the keystore is locked, restored blocks wait for
                      it without a program
  --no-resume         Don't resume programs or keep resume records: blocks
                      restored after a restart stay without a program.
                      Program resume is always off when running as root
  -h, --help          Print this help
  -V, --version       Print the version
";

    struct Args {
        name: String,
        runtime_dir: Option<PathBuf>,
        state_dir: Option<PathBuf>,
        /// Where QUIC listens, if it is on.
        quic: Option<SocketAddr>,
        authorized_devices: Option<PathBuf>,
        resume_rules: Option<PathBuf>,
        /// Keep the journal key in a file, not the OS keystore.
        resume_key_file: bool,
        no_resume: bool,
        /// Act on OSC 7 working directory reports.
        osc7: bool,
    }

    /// `ADDR` of `--quic-listen`: an IP address, optionally with a port.
    fn parse_listen(text: &str) -> Result<SocketAddr, String> {
        if let Ok(addr) = text.parse::<SocketAddr>() {
            return Ok(addr);
        }
        text.parse::<IpAddr>()
            .map(|ip| SocketAddr::new(ip, DEFAULT_PORT))
            .map_err(|_| {
                format!(
                    "invalid --quic-listen address {text:?}: expected an IP address, \
                     with an optional port"
                )
            })
    }

    /// `$XDG_CONFIG_HOME/baud/<name>`, else under `~/.config`.
    fn config_file(name: &str) -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|h| h.join(".config"))
            })?;
        Some(base.join("baud").join(name))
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
            quic: None,
            authorized_devices: None,
            resume_rules: None,
            resume_key_file: false,
            no_resume: false,
            osc7: false,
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
                "--quic" => {
                    out.quic.get_or_insert(DEFAULT_BIND);
                }
                "--quic-listen" => {
                    let text = value("--quic-listen")?;
                    out.quic = Some(parse_listen(&text.to_string_lossy())?);
                }
                "--authorized-devices" => {
                    out.authorized_devices = Some(value("--authorized-devices")?);
                }
                "--resume-rules" => out.resume_rules = Some(value("--resume-rules")?),
                "--resume-key-file" => out.resume_key_file = true,
                "--no-resume" => out.no_resume = true,
                "--osc7" => out.osc7 = true,
                other => return Err(format!("unexpected argument {other:?}")),
            }
        }
        if out.authorized_devices.is_some() && out.quic.is_none() {
            return Err("--authorized-devices needs --quic or --quic-listen".into());
        }
        if out.resume_rules.is_some() && out.no_resume {
            return Err("--resume-rules and --no-resume don't go together".into());
        }
        if out.resume_key_file && out.no_resume {
            return Err("--resume-key-file and --no-resume don't go together".into());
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
        config.cwd_reports = args.osc7;
        let mut default_devices = None;
        if let Some(bind) = args.quic {
            // A terminal server on the network running as root would hand
            // every paired device a root shell.
            if rustix::process::geteuid().is_root() {
                return Err("refusing to listen on the network as root".into());
            }
            let trusted = match args.authorized_devices {
                Some(path) => path,
                None => {
                    let path = config_file("authorized_devices").ok_or(
                        "cannot tell where the config directory is; pass --authorized-devices",
                    )?;
                    default_devices = Some(path.clone());
                    path
                }
            };
            if !trusted.is_absolute() {
                return Err("--authorized-devices must be an absolute path".into());
            }
            let mut network =
                NetworkConfig::new(trusted, config.state_dir.join(host_key::FILE_NAME));
            network.bind = bind;
            config.network = Some(network);
        }
        if !args.no_resume {
            let rules = match args.resume_rules {
                Some(path) if !path.is_absolute() => {
                    return Err("--resume-rules must be an absolute path".into());
                }
                Some(path) => Some(path),
                // No config directory: the built-in rules only.
                None => config_file(rules::RULES_FILE),
            };
            let mut resume = ResumeConfig::new(rules);
            if args.resume_key_file {
                resume.key = KeyChoice::File;
            }
            config.resume = Some(resume);
        }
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
        // The usual file, not there yet: start with nobody trusted, so that
        // `baud pair` can add the first device.
        if let Some(path) = default_devices
            && devices::create_empty(&path)
                .map_err(|e| format!("cannot create {}: {e}", path.display()))?
        {
            eprintln!(
                "baud-server: created {}, which trusts no device yet",
                path.display()
            );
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
        if let (Some(addr), Some(key)) = (daemon.network_addr(), daemon.host_key()) {
            eprintln!(
                "baud-server: listening on QUIC {addr} (UDP), host key {}",
                key.fingerprint()
            );
        }
        daemon.run()?;
        eprintln!("baud-server: stopped");
        Ok(())
    }
}
