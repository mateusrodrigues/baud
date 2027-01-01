//! Pairs this machine with a real server and checks a connection to it over
//! QUIC: for platforms with no app or `baud` command yet, such as Windows.
//!
//! ```sh
//! cargo run -p baud-client-core --example remote -- reach ADDRESS
//! cargo run -p baud-client-core --example remote -- pair [ADDRESS]
//! cargo run -p baud-client-core --example remote -- check NAME
//! ```
//!
//! `reach` says whether a Baud server answers at ADDRESS, with no pairing.
//! `pair` reads the link that `baud pair` shows on the server, or with the
//! server's ADDRESS the twelve words, and saves the server for every Baud
//! client of this user. `check` makes a session of its own there, and closes
//! it at the end.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use baud_auth::{KeyAlgorithm, SigningKey};
use baud_client_core::BlockId;
use baud_client_core::client::Client;
use baud_client_core::connection::{ConnectionState, DialError};
use baud_client_core::engine::{EngineConfig, Event, PaneState};
use baud_client_core::link::quic::{ConnectError, QuicDialer};
use baud_client_core::link::{Dial, Link};
use baud_client_core::pairing::{self, Address, Code, DEFAULT_PORT, Invitation, join, this_device};
use baud_client_core::servers::{Name, Servers};
use baud_client_core::vt::{Key, KeyEvent, Mods, Terminal};
use baud_proto::Method;
use baud_proto::methods::Software;
use baud_proto::methods::session::{
    CellSize, SessionClose, SessionCloseParams, SessionCreate, SessionCreateParams,
};

type Error = Box<dyn std::error::Error>;

const TIMEOUT: Duration = Duration::from_secs(20);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match args[..] {
        ["reach", address] => reach(address),
        ["pair"] => pair(None),
        ["pair", address] => pair(Some(address)),
        ["check", name] => check(name),
        _ => Err("usage: remote pair [ADDRESS] | remote check NAME | remote reach ADDRESS".into()),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Connects as a device nobody knows, expecting a host key nobody has: a
/// server that answers is refused for its key, before it learns anything.
fn reach(address: &str) -> Result<(), Error> {
    let dir = std::env::temp_dir().join(format!("baud-reach-{}", std::process::id()));
    let servers = Servers::at(&dir);
    let key = SigningKey::generate(KeyAlgorithm::Ed25519)?;
    let address = Address::parse(address, DEFAULT_PORT)?;
    let said = servers
        .save(
            key.public_key().clone(),
            vec![address],
            Name::Exactly("server"),
        )
        .map(|_| QuicDialer::new(servers, "server", software()).connect());
    // Not there if nothing could be saved, which `said` then tells.
    let _ = std::fs::remove_dir_all(&dir);
    match said? {
        Err(ConnectError::Failed { fatal: true, .. }) => {
            println!("a server answers there");
            Ok(())
        }
        Err(e) => Err(e.into()),
        Ok(_) => Err("a server with a key it can't have".into()),
    }
}

fn software() -> Software {
    Software {
        name: "baud-remote-check".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

fn pair(address: Option<&str>) -> Result<(), Error> {
    let what = match address {
        Some(_) => "Type the twelve words",
        None => "Paste the link",
    };
    eprint!("{what} that `baud pair` shows, then press Enter: ");
    io::stderr().flush()?;
    let mut text = String::new();
    io::stdin().lock().read_line(&mut text)?;
    let invitation = match address {
        Some(address) => Invitation {
            addresses: vec![Address::parse(address, DEFAULT_PORT)?],
            host: None,
            code: Code::from_words(&text)?,
        },
        None => text.parse::<pairing::Link>()?.into(),
    };
    let joined = join(&Servers::of_this_user()?, &invitation, &this_device(), None)?;
    println!("Paired with {}.", joined.server.name);
    println!("Address: {}", joined.paired.address);
    println!("Digits:  {}", joined.paired.confirmation);
    println!("The server shows digits too: check that they are the same.");
    Ok(())
}

fn check(name: &str) -> Result<(), Error> {
    let cable = Cable {
        dialer: Arc::new(QuicDialer::new(Servers::of_this_user()?, name, software())),
        state: Arc::default(),
    };
    let (tx, events) = mpsc::channel();
    let started = Instant::now();
    let client = Client::start(cable.clone(), EngineConfig::default(), move |e| {
        let _ = tx.send(e);
    });
    let shell = Shell { client, events };
    shell.connected()?;
    println!("connected in {:.1?}", started.elapsed());

    let program = "stty -echo; echo ready; while read -r line; do case $line in \
                   size) stty size;; \
                   flood) i=0; while [ $i -lt 20000 ]; do echo \"line $i\"; i=$((i+1)); done; \
                   echo flooded;; \
                   *) echo \"got $line\";; esac; done";
    let made = shell.call::<SessionCreate>(SessionCreateParams {
        label: None,
        command: Some(vec!["sh".into(), "-c".into(), program.into()]),
    })?;
    let session = made.session;
    let done = shell.exercise(&cable, &session, &made.block.into());
    // Whatever happened, the session goes.
    let closed = shell.call::<SessionClose>(SessionCloseParams { session });
    done?;
    closed?;
    println!("everything works");
    Ok(())
}

/// A client and the events it sent.
struct Shell {
    client: Client,
    events: Receiver<Event>,
}

impl Shell {
    fn exercise(&self, cable: &Cable, session: &str, block: &BlockId) -> Result<(), Error> {
        let size = CellSize {
            cols: 100,
            rows: 30,
        };
        self.client.set_viewport(Some(size), true);
        self.client.attach(session);
        self.client.watch(block.clone());
        self.live(block)?;
        self.screen_with(block, "ready")?;
        println!("a program's output shows up");

        let mut times = Vec::new();
        for i in 0..20 {
            let sent = Instant::now();
            self.type_line(block, &format!("ping-{i}"));
            self.screen_with(block, &format!("got ping-{i}"))?;
            times.push(sent.elapsed());
        }
        times.sort();
        println!(
            "20 typed lines answered: median {:.1?}, slowest {:.1?}",
            times[times.len() / 2],
            times[times.len() - 1]
        );

        self.type_line(block, "size");
        self.screen_with(block, "30 100")?;
        println!("the pane takes this client's size");

        let sent = Instant::now();
        self.type_line(block, "flood");
        self.screen_with(block, "flooded")?;
        println!("20000 lines of output in {:.1?}", sent.elapsed());

        cable.cut();
        self.state("the loss of the connection", |s| {
            matches!(s, ConnectionState::Reconnecting { .. })
        })?;
        self.type_line(block, "while-away");
        cable.mend();
        self.connected()?;
        self.screen_with(block, "got while-away")?;
        println!("it connects again, and what was typed meanwhile arrives");
        Ok(())
    }

    fn call<M>(&self, params: M::Params) -> Result<M::Result, Error>
    where
        M: Method,
        M::Params: Send + 'static,
        M::Result: Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        self.client.call::<M>(params, move |r| {
            let _ = tx.send(r);
        });
        let answer = rx
            .recv_timeout(TIMEOUT)
            .map_err(|_| format!("no answer to {}", M::NAME))?;
        answer.map_err(|e| format!("{}: {e:?}", M::NAME).into())
    }

    fn type_line(&self, block: &BlockId, line: &str) {
        for c in line.chars() {
            self.client
                .key(block.clone(), KeyEvent::text(c.to_string()));
        }
        let enter = KeyEvent::press(Key::Enter, Mods::NONE);
        self.client.key(block.clone(), enter);
    }

    /// Waits for an event that `f` takes.
    fn wait(&self, what: &str, f: impl Fn(&Event) -> bool) -> Result<(), Error> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self
                .events
                .recv_timeout(left)
                .map_err(|_| format!("timed out waiting for {what}"))?;
            if f(&event) {
                return Ok(());
            }
            if let Event::Connection(ConnectionState::Offline {
                reason,
                retrying: false,
            }) = event
            {
                return Err(reason.into());
            }
        }
    }

    fn state(&self, what: &str, f: impl Fn(&ConnectionState) -> bool) -> Result<(), Error> {
        self.wait(what, |e| matches!(e, Event::Connection(s) if f(s)))
    }

    fn connected(&self) -> Result<(), Error> {
        self.state("a connection", |s| *s == ConnectionState::Connected)
    }

    fn live(&self, block: &BlockId) -> Result<(), Error> {
        self.wait(
            "the pane",
            |e| matches!(e, Event::Pane { block: b, state: PaneState::Live } if b == block),
        )
    }

    /// Waits until a line of the block's screen is `line`.
    fn screen_with(&self, block: &BlockId, line: &str) -> Result<(), Error> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let id = block.clone();
            let screen: Vec<String> = self.client.with(move |e| {
                let terminal = e.pane(&id).and_then(|p| p.terminal);
                let rows = terminal.map(|t| t.snapshot().rows);
                rows.iter().flatten().map(|r| r.text()).collect()
            });
            if screen.iter().any(|row| row.trim_end() == line) {
                return Ok(());
            }
            if Instant::now() > deadline {
                let screen = screen.join("\n");
                return Err(format!("no {line:?} on the screen:\n{}", screen.trim_end()).into());
            }
            // Any event may be the one that changed it.
            let _ = self.events.recv_timeout(Duration::from_millis(5));
        }
    }
}

/// The dialer, with a plug to pull.
#[derive(Clone)]
struct Cable {
    dialer: Arc<QuicDialer>,
    /// What stops the connection up now, and whether new ones are refused.
    state: Arc<Mutex<(Option<Stop>, bool)>>,
}

type Stop = Arc<dyn Fn() + Send + Sync>;

impl Cable {
    fn cut(&self) {
        let mut state = self.state.lock().unwrap();
        state.1 = true;
        if let Some(stop) = state.0.take() {
            stop();
        }
    }

    fn mend(&self) {
        self.state.lock().unwrap().1 = false;
    }
}

impl Dial for Cable {
    fn dial(&self) -> Result<Link, DialError> {
        let mut state = self.state.lock().unwrap();
        if state.1 {
            return Err(DialError {
                message: "the cable is cut".into(),
                fatal: false,
            });
        }
        let mut link = self.dialer.dial()?;
        let stop: Stop = Arc::from(std::mem::replace(&mut link.stop, Box::new(|| {})));
        state.0 = Some(Arc::clone(&stop));
        link.stop = Box::new(move || stop());
        Ok(link)
    }
}
