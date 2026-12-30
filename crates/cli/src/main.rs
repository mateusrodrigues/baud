//! The `baud` command-line interface: a client of a server's control
//! plane.
//!
//! Every verb connects to the server's Unix socket, or with `--host` to a
//! server on another machine: over the network if this machine has paired
//! with it, else by running `ssh host baud proxy`. It then does the
//! `server.hello` handshake and makes its calls. `--json` prints the call's
//! result as one line of JSON on stdout, in the shape `baud api describe`
//! gives for the method; without it the output is for people and may
//! change. Errors go to stderr (as JSON with `--json`), and the exit status
//! says what kind of failure it was (see [`failure`] and `baud --help`).
//!
//! The verbs for scripts and agents (`run`, `wait`, `capture`, `send`,
//! `events`) are in [`verbs`]; `wait`, `events` and `run --wait` follow
//! the server's events. `attach`, a terminal client for people, is in
//! [`attach`].
//!
//! `baud devices` and `baud server rotate-key` manage the devices the
//! server trusts and its host key ([`devices`]). `baud pair` lets a new
//! device in, and `baud pair join` is that device's end ([`pair`]). `baud
//! hosts` lists the servers this machine has paired with ([`hosts`]). `baud
//! proxy` is the other end of `--host` through ssh ([`proxy`]).

#[cfg(unix)]
mod attach;
#[cfg(unix)]
mod client;
#[cfg(unix)]
mod devices;
#[cfg(unix)]
mod failure;
#[cfg(unix)]
mod hosts;
#[cfg(unix)]
mod human;
#[cfg(unix)]
mod pair;
#[cfg(unix)]
mod proxy;
#[cfg(unix)]
mod verbs;

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    cli::main()
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("baud: only Unix systems are supported so far");
    std::process::ExitCode::FAILURE
}

#[cfg(unix)]
mod cli {
    use std::io::{self, Read, Write};
    use std::path::PathBuf;
    use std::process::ExitCode;

    use baud_proto::local;
    use baud_proto::methods::session::{
        CloseBlock, CloseBlockParams, Direction, NewSplit, NewSplitParams, NewWindow,
        NewWindowParams, ResizeBlock, ResizeBlockParams, SessionClose, SessionCloseParams,
        SessionCreate, SessionCreateParams, SessionList,
    };
    use baud_proto::methods::{ApiDescribe, ApiDescribeParams, ApiList, Framing, NoParams};
    use clap::error::ErrorKind;
    use clap::{Args, Parser, Subcommand, ValueEnum};
    use serde::Serialize;
    use serde_json::Value;

    use baud_client_core::link::ssh::SshTarget;

    use crate::client::{Client, Target};
    use crate::devices::{self, DevicesCommand, ServerCommand};
    use crate::failure::{EXIT_USAGE, Failure};
    use crate::hosts::{self, HostsCommand};
    use crate::{human, verbs};

    const EXIT_CODES: &str = "\
Exit status:
  0    success
  1    failed: the server couldn't do it, or the connection broke
  2    bad usage: arguments, params, or a method the server doesn't have
  3    target not found or ambiguous
  4    server unreachable
  130  interrupted
`wait` and `run --wait` exit with the program's status instead when it
exits: its code, or 128 + the signal that ended it.

With --json, a result is one line of JSON on stdout, shaped as
`baud api describe <method>` says; an error is one line on stderr:
{\"error\": {\"name\", \"message\", \"code\"?, \"data\"?}}.
`events --json` prints one line per event.";

    #[derive(Parser)]
    #[command(
        name = "baud",
        version,
        about = "Drive a Baud server from the command line",
        after_help = EXIT_CODES,
        propagate_version = true
    )]
    struct Cli {
        #[command(flatten)]
        global: Global,
        #[command(subcommand)]
        command: Command,
    }

    #[derive(Args)]
    struct Global {
        /// Print the result as one line of JSON, and errors as JSON on stderr
        #[arg(long, global = true)]
        json: bool,
        /// Which server: its socket is <runtime dir>/baud/NAME.sock
        #[arg(long, global = true, value_name = "NAME", default_value = local::DEFAULT_SERVER)]
        server: String,
        /// Where the server's socket directory is [default: $XDG_RUNTIME_DIR,
        /// else /run/user/<uid>, else <state dir>/hosts/<machine key>/run, or
        /// ~/Library/Application Support/baud/run on macOS]
        #[arg(long, global = true, value_name = "DIR")]
        runtime_dir: Option<PathBuf>,
        /// Reach a server on another machine: the name of one this machine
        /// has paired with (see `baud hosts`), or ssh://[user@]host[:port] or
        /// [user@]host for one to reach with ssh, which runs `baud proxy`
        /// there
        #[arg(long, short = 'H', global = true, value_name = "TARGET")]
        host: Option<String>,
        /// With --host and ssh, the command that runs baud there, for when it
        /// isn't on the PATH of non-interactive shells [default: baud]
        #[arg(long, global = true, value_name = "COMMAND", requires = "host")]
        remote_command: Option<String>,
    }

    #[derive(Subcommand)]
    enum Command {
        /// Run a program in a new block: a new session, a new window in a
        /// session (--session), or a split (--split with --block)
        Run(verbs::RunArgs),
        /// Wait for a block's program to exit, and exit with its status
        Wait {
            /// The block: ID, label, position or ID suffix
            block: String,
        },
        /// Print a block's screen, and optionally its scrollback, as text
        Capture(verbs::CaptureArgs),
        /// Type text into a block, as if from its keyboard
        Send(verbs::SendArgs),
        /// Stream the server's events, one per line, until interrupted
        Events(verbs::EventsArgs),
        /// Inspect the server's API and call any method
        #[command(subcommand)]
        Api(ApiCommand),
        /// Create, list and close sessions, windows and blocks
        #[command(subcommand)]
        Session(SessionCommand),
        /// List, add, revoke and rescope the devices the server trusts
        #[command(subcommand)]
        Devices(DevicesCommand),
        /// Pair a new device with the server: show a QR code, a link and 12
        /// words, any of which lets one device in, once, within 5 minutes
        Pair(crate::pair::PairArgs),
        /// List and forget the servers this machine has paired with, which
        /// --host reaches by name
        #[command(subcommand)]
        Hosts(HostsCommand),
        /// Manage the server itself: its host key
        #[command(subcommand)]
        Server(ServerCommand),
        /// Use a session in this terminal, until the detach key (Ctrl-\)
        Attach(crate::attach::AttachArgs),
        /// Pass stdin and stdout through to the server's socket: what
        /// `--host` runs through ssh
        Proxy,
    }

    #[derive(Subcommand)]
    enum ApiCommand {
        /// List the methods the server offers
        List,
        /// Describe a method: its params and result
        Describe {
            /// The method, such as session.create
            method: String,
        },
        /// Call a method and print its result
        Call {
            /// The method, such as session.list
            method: String,
            /// Params as a JSON object, or - to read them from stdin
            /// [default: none]
            params: Option<String>,
        },
    }

    #[derive(Subcommand)]
    enum SessionCommand {
        /// Create a session with one window running a program
        Create {
            #[command(flatten)]
            new: NewBlock,
        },
        /// List sessions with their windows and blocks
        #[command(alias = "ls")]
        List,
        /// Close a session and stop its programs
        Close {
            /// The session: ID, label, position or ID suffix
            session: String,
        },
        /// Add a window (tab) to a session, running a program
        NewWindow {
            /// The session: ID, label, position or ID suffix
            session: String,
            #[command(flatten)]
            new: NewBlock,
        },
        /// Split a block, running a program in the new half
        NewSplit {
            /// The block to split: ID, label, position or ID suffix
            block: String,
            /// Which side of the block the new one goes on
            #[arg(long, short)]
            direction: Side,
            #[command(flatten)]
            new: NewBlock,
        },
        /// Move the divider on one side of a block
        ResizeBlock {
            /// The block: ID, label, position or ID suffix
            block: String,
            /// The side whose divider moves
            #[arg(long, short)]
            direction: Side,
            /// How far, as a fraction of the split: 0.1 grows the block,
            /// -0.1 shrinks it
            #[arg(long, allow_negative_numbers = true, value_parser = finite)]
            delta: f64,
        },
        /// Close a block and stop its program
        CloseBlock {
            /// The block: ID, label, position or ID suffix
            block: String,
        },
    }

    /// What every verb that makes a block takes.
    #[derive(Args)]
    struct NewBlock {
        /// A label for the new object
        #[arg(long, short)]
        label: Option<String>,
        /// The program to run, after `--` [default: your login shell]
        #[arg(last = true, value_name = "COMMAND")]
        command: Vec<String>,
    }

    impl NewBlock {
        fn command(&self) -> Option<Vec<String>> {
            (!self.command.is_empty()).then(|| self.command.clone())
        }
    }

    #[derive(Clone, Copy, ValueEnum)]
    pub(crate) enum Side {
        Left,
        Right,
        #[value(alias = "above")]
        Up,
        #[value(alias = "below")]
        Down,
    }

    impl From<Side> for Direction {
        fn from(s: Side) -> Self {
            match s {
                Side::Left => Direction::Left,
                Side::Right => Direction::Right,
                Side::Up => Direction::Up,
                Side::Down => Direction::Down,
            }
        }
    }

    /// Parses a finite number, so `--delta NaN` is a usage error caught
    /// before connecting.
    fn finite(s: &str) -> Result<f64, String> {
        match s.parse::<f64>() {
            Ok(v) if v.is_finite() => Ok(v),
            Ok(_) => Err("must be a finite number".into()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn main() -> ExitCode {
        let cli = match Cli::try_parse() {
            Ok(cli) => cli,
            Err(e) => {
                // --help and --version land here too, on stdout with 0.
                if e.use_stderr() && json_requested() {
                    // For a missing subcommand clap's text is the help, whose
                    // first line is the command's description.
                    let message = if e.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                    {
                        "a subcommand is missing (see --help)".to_owned()
                    } else {
                        first_line(&e.to_string()).to_owned()
                    };
                    print_error(&Failure::Usage(message), true);
                    return ExitCode::from(EXIT_USAGE);
                }
                let _ = e.print();
                return ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(EXIT_USAGE));
            }
        };
        let json = cli.global.json;
        match run(cli).and_then(|out| write_stdout(&out.stdout).map(|()| out.code)) {
            Ok(code) => ExitCode::from(code),
            Err(f) => {
                print_error(&f, json);
                ExitCode::from(f.exit_code())
            }
        }
    }

    /// What a command leaves for the end: what goes on stdout, and the
    /// exit status.
    pub(crate) struct Done {
        pub(crate) stdout: String,
        pub(crate) code: u8,
    }

    impl From<String> for Done {
        fn from(stdout: String) -> Self {
            Done { stdout, code: 0 }
        }
    }

    /// Whether `--json` is on a command line clap couldn't parse, so that a
    /// usage error comes out as JSON too. Arguments after `--` belong to the
    /// program to run, not to baud.
    fn json_requested() -> bool {
        std::env::args_os()
            .skip(1)
            .take_while(|a| a != "--")
            .any(|a| a == "--json")
    }

    fn first_line(s: &str) -> &str {
        let s = s.trim();
        let s = s.strip_prefix("error: ").unwrap_or(s);
        s.lines().next().unwrap_or(s)
    }

    fn print_error(f: &Failure, json: bool) {
        let text = if json {
            f.to_json().to_string()
        } else {
            format!("baud: {f}")
        };
        let _ = writeln!(io::stderr().lock(), "{text}");
    }

    pub(crate) fn write_stdout(out: &str) -> Result<(), Failure> {
        let mut stdout = io::stdout().lock();
        match stdout
            .write_all(out.as_bytes())
            .and_then(|()| stdout.flush())
        {
            // A reader that stopped early (`baud api list | head -1`) is fine.
            Err(e) if e.kind() != io::ErrorKind::BrokenPipe => {
                Err(Failure::Failed(format!("cannot write the output: {e}")))
            }
            _ => Ok(()),
        }
    }

    /// Runs the command and returns what goes on stdout.
    fn run(cli: Cli) -> Result<Done, Failure> {
        let Global {
            json,
            server,
            runtime_dir,
            host,
            remote_command,
        } = cli.global;
        // Check what we can before touching the server.
        if !local::is_valid_server_name(&server) {
            return Err(Failure::Usage(format!(
                "invalid server name {server:?}: use 1 to 64 letters, digits, '-', '_' and '.', \
                 not starting with '.'"
            )));
        }
        let api_params = match &cli.command {
            Command::Api(ApiCommand::Call { params, .. }) => api_params(params.as_deref())?,
            _ => None,
        };
        // Check what we can before touching the server, read stdin too.
        let send_text = match &cli.command {
            Command::Send(args) => Some(args.text()?),
            _ => None,
        };
        if let Some(host) = host {
            if matches!(cli.command, Command::Proxy) {
                return Err(Failure::Usage(
                    "baud proxy is the end that --host reaches; it takes no --host".into(),
                ));
            }
            if runtime_dir.is_some() {
                return Err(Failure::Usage(
                    "--runtime-dir names a directory on this machine; with --host, baud on the \
                     other one finds its own"
                        .into(),
                ));
            }
            if matches!(cli.command, Command::Hosts(_)) {
                return Err(Failure::Usage(
                    "baud hosts is about this machine; it takes no --host".into(),
                ));
            }
            let target = match hosts::paired(&host)? {
                Some((servers, name)) => {
                    let ssh_only = if remote_command.is_some() {
                        Some("--remote-command")
                    } else if server != local::DEFAULT_SERVER {
                        Some("--server")
                    } else {
                        None
                    };
                    if let Some(option) = ssh_only {
                        return Err(Failure::Usage(format!(
                            "{name} is a server this machine has paired with, so {option} doesn't \
                             apply; to go through ssh, use --host ssh://{name}"
                        )));
                    }
                    Target::Paired(servers, name)
                }
                None => {
                    let mut target = SshTarget::parse(&host)
                        .map_err(|e| Failure::Usage(format!("--host: {e}")))?;
                    target.server = (server != local::DEFAULT_SERVER).then_some(server);
                    if let Some(command) = remote_command {
                        target.remote_command = command;
                    }
                    Target::Ssh(target)
                }
            };
            return connect_and_run(cli.command, &target, json, api_params, send_text);
        }
        if let Command::Hosts(command) = cli.command {
            return hosts::run(command, &Output { json }).map(Done::from);
        }
        // The new device's end: it has no server to call yet.
        if let Command::Pair(args) = &cli.command
            && let Some(join) = args.join()
        {
            return crate::pair::join(join, json).map(Done::from);
        }
        let runtime_dir = match runtime_dir {
            Some(dir) if dir.is_absolute() => dir,
            Some(dir) => {
                return Err(Failure::Usage(format!(
                    "--runtime-dir must be an absolute path, not {}",
                    dir.display()
                )));
            }
            // The server's own chain: $XDG_RUNTIME_DIR, /run/user/<uid>,
            // then the per-machine directory under the state directory.
            None => local::runtime_dir().map(|d| d.path).ok_or_else(|| {
                Failure::Unreachable(format!(
                    "{} is not set, /run/user/<uid> is missing, and home or the machine ID \
                     can't be found, so the server's socket can't be found; pass --runtime-dir",
                    local::RUNTIME_DIR_VAR
                ))
            })?,
        };
        let socket = local::socket_path(&runtime_dir, &server);
        if let Command::Proxy = cli.command {
            return crate::proxy::run(&socket).map(|()| Done::from(String::new()));
        }
        connect_and_run(
            cli.command,
            &Target::Local(socket),
            json,
            api_params,
            send_text,
        )
    }

    /// Connects to the server at `target` and runs the command there.
    fn connect_and_run(
        command: Command,
        target: &Target,
        json: bool,
        api_params: Option<Value>,
        send_text: Option<String>,
    ) -> Result<Done, Failure> {
        // `attach` makes its own connection, with frames.
        if let Command::Attach(args) = command {
            return crate::attach::run(target, json, args).map(Done::from);
        }
        // So does `pair`, whose answer comes as a notification.
        if let Command::Pair(args) = command {
            return crate::pair::run(target, json, args).map(Done::from);
        }
        // Verbs that follow events need a frames connection.
        let framing = match &command {
            Command::Wait { .. } | Command::Events(_) => Framing::Frames,
            Command::Run(args) if args.wait => Framing::Frames,
            _ => Framing::Lines,
        };
        let (mut client, _hello) = Client::connect(target, framing)?;
        let out = Output { json };

        let stdout = match command {
            Command::Run(args) => return verbs::run(&mut client, json, args),
            Command::Wait { block } => return verbs::wait(&mut client, json, block),
            Command::Capture(args) => verbs::capture(&mut client, json, args)?,
            Command::Send(args) => {
                let text = send_text.expect("read before connecting");
                verbs::send(&mut client, json, args, &text)?
            }
            Command::Events(args) => return verbs::events(&mut client, json, args),
            Command::Api(_) | Command::Session(_) | Command::Devices(_) | Command::Server(_) => {
                commands(&mut client, &out, command, api_params)?
            }
            Command::Attach(_) | Command::Pair(_) | Command::Hosts(_) | Command::Proxy => {
                unreachable!("handled above")
            }
        };
        Ok(stdout.into())
    }

    /// The `api` and `session` commands: one call each.
    fn commands(
        client: &mut Client,
        out: &Output,
        command: Command,
        api_params: Option<Value>,
    ) -> Result<String, Failure> {
        match command {
            Command::Api(cmd) => match cmd {
                ApiCommand::List => {
                    let r = client.call::<ApiList>(&NoParams {})?;
                    Ok(out.typed(&r, human::api_list))
                }
                ApiCommand::Describe { method } => {
                    let r = client.call::<ApiDescribe>(&ApiDescribeParams { method })?;
                    Ok(out.typed(&r, human::api_describe))
                }
                ApiCommand::Call { method, .. } => {
                    let r = client.call_raw(&method, api_params)?;
                    Ok(out.typed(&r, human::json))
                }
            },
            Command::Session(cmd) => match cmd {
                SessionCommand::Create { new } => {
                    let r = client.call::<SessionCreate>(&SessionCreateParams {
                        label: new.label.clone(),
                        command: new.command(),
                    })?;
                    Ok(out.typed(&r, |r| {
                        human::ids([r.session.as_str(), &r.window, &r.block])
                    }))
                }
                SessionCommand::List => {
                    let r = client.call::<SessionList>(&NoParams {})?;
                    Ok(out.typed(&r, human::session_list))
                }
                SessionCommand::Close { session } => {
                    let r = client.call::<SessionClose>(&SessionCloseParams { session })?;
                    Ok(out.typed(&r, human::closed))
                }
                SessionCommand::NewWindow { session, new } => {
                    let r = client.call::<NewWindow>(&NewWindowParams {
                        session,
                        label: new.label.clone(),
                        command: new.command(),
                    })?;
                    Ok(out.typed(&r, |r| human::ids([r.window.as_str(), &r.block])))
                }
                SessionCommand::NewSplit {
                    block,
                    direction,
                    new,
                } => {
                    let r = client.call::<NewSplit>(&NewSplitParams {
                        block,
                        direction: direction.into(),
                        label: new.label.clone(),
                        command: new.command(),
                    })?;
                    Ok(out.typed(&r, |r| human::ids([r.block.as_str()])))
                }
                SessionCommand::ResizeBlock {
                    block,
                    direction,
                    delta,
                } => {
                    let r = client.call::<ResizeBlock>(&ResizeBlockParams {
                        block,
                        direction: direction.into(),
                        delta: Some(delta),
                        to: None,
                    })?;
                    Ok(out.typed(&r, |r| format!("ratio {}\n", r.ratio)))
                }
                SessionCommand::CloseBlock { block } => {
                    let r = client.call::<CloseBlock>(&CloseBlockParams { block })?;
                    Ok(out.typed(&r, human::closed))
                }
            },
            Command::Devices(cmd) => devices::devices(client, out, cmd),
            Command::Server(cmd) => devices::server(client, out, cmd),
            _ => unreachable!("the other verbs are run by `run`"),
        }
    }

    /// `api call`'s params: a JSON object, from the argument or stdin.
    fn api_params(arg: Option<&str>) -> Result<Option<Value>, Failure> {
        let text = match arg {
            None => return Ok(None),
            Some("-") => {
                let mut s = String::new();
                io::stdin()
                    .read_to_string(&mut s)
                    .map_err(|e| Failure::Usage(format!("cannot read params from stdin: {e}")))?;
                s
            }
            Some(s) => s.to_owned(),
        };
        match serde_json::from_str(&text) {
            Ok(v @ Value::Object(_)) => Ok(Some(v)),
            Ok(_) => Err(Failure::Usage("params must be a JSON object".into())),
            Err(e) => Err(Failure::Usage(format!("params are not valid JSON: {e}"))),
        }
    }

    pub(crate) struct Output {
        pub(crate) json: bool,
    }

    impl Output {
        /// The result as `--json` prints it, or in human form.
        pub(crate) fn typed<T: Serialize>(
            &self,
            r: &T,
            human: impl FnOnce(&T) -> String,
        ) -> String {
            if self.json {
                let mut s = serde_json::to_string(r).expect("results serialize to JSON");
                s.push('\n');
                s
            } else {
                human(r)
            }
        }
    }
}
