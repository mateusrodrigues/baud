//! The gate: scenarios, checks, and the client and server they run.
//!
//! Each scenario starts its own server, with blocks that run:
//!
//! - an **echo pane**: `cat` with the terminal in raw mode, so every key
//!   typed comes back as one byte of output, the way a shell echoes in its
//!   line editor;
//! - a **shell pane**: a loop that prints `PROMPT<n>.`, waits for a line,
//!   then floods output (this binary, run with [`FLOOD_CHILD`]) until Ctrl-C.
//!
//! Each client connects through its own link proxy, so it sees the link's
//! delay, rate and loss, and acks every frame as it reads it. One clock
//! times both ends, since everything runs in this process.
//!
//! Two transports, one bar: by default each client speaks the data plane on
//! the local socket's single byte stream, behind a [`StreamProxy`]; with
//! `--quic` it is a paired device (`baud-transport`'s [`Connector`]) on the
//! server's QUIC listener, behind a UDP [`Proxy`], where input has a stream
//! of its own and each pane's output another. The scenarios and the checks
//! are the same for both.

use std::any::Any;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use baud_auth::{KeyAlgorithm, PublicKey, SigningKey};
use baud_netsim::{Profile, Proxy, StreamProxy, profiles, spawn_proxy, spawn_stream_proxy};
use baud_proto::PROTOCOL_VERSION;
use baud_proto::frame::{self, Frame, FrameType, PaneHandle};
use baud_server::daemon::{Daemon, DaemonConfig, DataStats, ShutdownHandle};
use baud_server::network::NetworkConfig;
use baud_server::pty::PtyCommand;
use baud_transport::KeySigner;
use baud_transport::client::{Connector, Server as Target};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The argument that makes this binary the shell pane's flood: it writes
/// lines of text at the given rate (bytes per second) until it is killed.
const FLOOD_CHILD: &str = "--flood-child";

/// Keys typed per run, and how far apart: 20 keys a second for 10 s.
const KEYS: usize = 200;
const KEY_GAP: Duration = Duration::from_millis(50);
/// How long after the last key a late echo still counts.
const GRACE: Duration = Duration::from_secs(3);
/// Ctrl-C rounds, and how long the pane floods before each.
const ROUNDS: u64 = 5;
const FLOOD_FOR: Duration = Duration::from_secs(2);
/// How long a prompt may take to show after Ctrl-C before the round fails.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(15);
/// How much slower than idle typing echo may be under flood, at p50, on
/// 3G. The QUIC prototype's limit is 100 ms; on one ordered stream a lost
/// segment of flood output also holds up the echo behind it, which adds
/// about 40 ms here (the server alone, with loss off, adds about 50 ms).
/// Over QUIC the echo has a stream of its own, but the bar stays the same,
/// so both transports are held to one.
const FLOOD_ECHO_LIMIT: Duration = Duration::from_millis(150);
/// How long setup steps (a call, a pane getting ready) may take.
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);

pub fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == FLOOD_CHILD) {
        let rate: f64 = args.get(i + 1).context("a rate")?.parse()?;
        flood(rate);
    }
    let flood_mb: f64 = match args.iter().position(|a| a == "--flood-mb") {
        Some(i) => args.get(i + 1).context("--flood-mb takes MB/s")?.parse()?,
        None => 10.0,
    };
    let transport = if args.iter().any(|a| a == "--quic") {
        Transport::Quic
    } else {
        Transport::Stream
    };
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
    };
    let gate = Gate {
        rt: runtime()?,
        clients: runtime()?,
        exe: std::env::current_exe()?,
        flood_rate: flood_mb * 1e6,
        transport,
        device: Arc::new(
            SigningKey::generate(KeyAlgorithm::Ed25519).map_err(|e| anyhow!("{e:?}"))?,
        ),
    };
    println!(
        "baud-server over simulated links ({}): flood {flood_mb} MB/s, {KEYS} keys {} ms apart\n",
        transport.describe(),
        KEY_GAP.as_millis()
    );
    gate.run()
}

/// How the gate's clients reach the server.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    /// The local socket: one ordered byte stream, behind a [`StreamProxy`].
    Stream,
    /// The QUIC listener, as a paired device, behind a UDP [`Proxy`].
    Quic,
}

impl Transport {
    fn describe(self) -> &'static str {
        match self {
            Transport::Stream => "local socket, one byte stream",
            Transport::Quic => "QUIC, a stream per pane",
        }
    }
}

// ---- Checks ----

struct Gate {
    /// Runs the link proxies.
    rt: tokio::runtime::Runtime,
    /// Runs the QUIC clients' endpoints and streams.
    clients: tokio::runtime::Runtime,
    /// This binary, which the shell pane runs as its flood.
    exe: PathBuf,
    flood_rate: f64,
    transport: Transport,
    /// The paired device's key, in every server's authorized_devices (QUIC).
    device: Arc<SigningKey>,
}

/// A measurement that never completed (no echo, no prompt) is `None`.
type Samples = Vec<Option<Duration>>;

impl Gate {
    fn run(&self) -> Result<()> {
        let ps = profiles();
        let lan = *ps.iter().find(|p| p.name == "lan").unwrap();
        let g3 = *ps.iter().find(|p| p.name == "3g").unwrap();
        let mut failures = vec![];
        let mut check = |ok: bool, what: String| {
            println!("{} {what}", if ok { "PASS" } else { "FAIL" });
            if !ok {
                failures.push(what);
            }
        };

        let idle = self.typing(g3, false)?;
        let flood = self.typing(g3, true)?;
        let (i50, f50) = (ms(pct(&idle.echo, 0.5)), ms(pct(&flood.echo, 0.5)));
        let limit = FLOOD_ECHO_LIMIT.as_secs_f64() * 1000.0;
        check(
            i50.is_finite() && f50.is_finite() && f50 - i50 <= limit,
            format!(
                "3g typing under flood: echo p50 {f50:.0} ms vs idle {i50:.0} ms (limit +{limit:.0} ms)"
            ),
        );
        check(
            flood.peak < MB,
            format!(
                "3g typing: server backlog peak {} (limit 1 MB)",
                mb(flood.peak)
            ),
        );

        let (rounds, peak) = self.interrupt(g3)?;
        let (c50, cmax) = (ms(pct(&rounds, 0.5)), ms(pct(&rounds, 1.0)));
        check(
            rounds.len() == ROUNDS as usize && c50 < 1000.0 && cmax < 2000.0,
            format!("3g Ctrl-C to prompt: p50 {c50:.0} ms, max {cmax:.0} ms (limits 1 s, 2 s)"),
        );
        check(
            peak < MB,
            format!("3g Ctrl-C: server backlog peak {} (limit 1 MB)", mb(peak)),
        );

        let (near, far, peak) = self.mixed(lan, g3)?;
        let l99 = ms(pct(&near.echo, 0.99));
        check(
            l99 < 10.0,
            format!("lan client next to a 3g client: echo p99 {l99:.1} ms (limit 10 ms)"),
        );
        check(
            peak < MB,
            format!(
                "mixed clients: server backlog peak {} (limit 1 MB)",
                mb(peak)
            ),
        );

        println!("\nper run:");
        for (name, r) in [
            ("3g typing, idle", &idle),
            ("3g typing, flood", &flood),
            ("lan typing beside 3g, flood", &near),
            ("3g typing beside lan, flood", &far),
        ] {
            println!("  {name}: {}", r.summary());
        }
        if failures.is_empty() {
            Ok(())
        } else {
            bail!("{} gate check(s) failed", failures.len())
        }
    }

    /// Types into an echo pane on `p`, while a shell pane on the same
    /// connection floods if `flood`.
    fn typing(&self, p: Profile, flood: bool) -> Result<Typing> {
        let server = self.server()?;
        let mut setup = Client::connect(&server.socket, None)?;
        let echo = setup.create(&echo_pane())?;
        let shell = setup.create(&self.shell_pane())?;
        let mut c = self.client(&server, p, 1)?;
        let e = c.subscribe(&echo)?;
        let s = c.subscribe(&shell)?;
        c.wait(e, "the echo pane", |v| v.ready)?;
        c.wait(s, "the first prompt", |v| v.prompts.contains_key(&0))?;
        if flood {
            c.input(s, b"\n")?;
            thread::sleep(Duration::from_millis(300));
            c.flooding(s, 1)?;
        }
        let sent = c.type_keys(e)?;
        thread::sleep(GRACE);
        Ok(c.typing_result(e, s, &sent, server.stats.peak_backlog()))
    }

    /// Floods the shell pane on `p` for 2 s, then presses Ctrl-C and times
    /// the next prompt, five times.
    fn interrupt(&self, p: Profile) -> Result<(Samples, usize)> {
        let server = self.server()?;
        let mut setup = Client::connect(&server.socket, None)?;
        let shell = setup.create(&self.shell_pane())?;
        let mut c = self.client(&server, p, 9)?;
        let s = c.subscribe(&shell)?;
        c.wait(s, "the first prompt", |v| v.prompts.contains_key(&0))?;
        let mut rounds = vec![];
        for n in 1..=ROUNDS {
            c.input(s, b"\n")?;
            thread::sleep(FLOOD_FOR);
            c.flooding(s, n)?;
            let pressed = Instant::now();
            c.input(s, b"\x03")?;
            let shown = loop {
                if let Some(t) = c.view(s, |v| v.prompts.get(&n).copied()) {
                    break Some(t.saturating_duration_since(pressed));
                }
                if pressed.elapsed() > PROMPT_TIMEOUT {
                    break None;
                }
                thread::sleep(Duration::from_millis(1));
            };
            rounds.push(shown);
            if shown.is_none() {
                break; // the backlog would spoil the rounds after it
            }
            thread::sleep(Duration::from_millis(500));
        }
        Ok((rounds, server.stats.peak_backlog()))
    }

    /// A client on `near` and one on `far` each type into their own echo
    /// pane while the shell pane both follow floods.
    fn mixed(&self, near: Profile, far: Profile) -> Result<(Typing, Typing, usize)> {
        let server = self.server()?;
        let mut setup = Client::connect(&server.socket, None)?;
        let shell = setup.create(&self.shell_pane())?;
        let (echo_a, echo_b) = (setup.create(&echo_pane())?, setup.create(&echo_pane())?);
        let mut a = self.client(&server, near, 2)?;
        let mut b = self.client(&server, far, 3)?;
        let (sa, ea) = (a.subscribe(&shell)?, a.subscribe(&echo_a)?);
        let (sb, eb) = (b.subscribe(&shell)?, b.subscribe(&echo_b)?);
        a.wait(ea, "the echo pane", |v| v.ready)?;
        b.wait(eb, "the echo pane", |v| v.ready)?;
        a.wait(sa, "the first prompt", |v| v.prompts.contains_key(&0))?;
        a.input(sa, b"\n")?;
        thread::sleep(Duration::from_millis(300));
        a.flooding(sa, 1)?;
        let (sent_a, sent_b) = thread::scope(|scope| {
            let ta = scope.spawn(|| a.type_keys(ea));
            let tb = scope.spawn(|| b.type_keys(eb));
            (ta.join().unwrap(), tb.join().unwrap())
        });
        let (sent_a, sent_b) = (sent_a?, sent_b?);
        thread::sleep(GRACE);
        let peak = server.stats.peak_backlog();
        Ok((
            a.typing_result(ea, sa, &sent_a, peak),
            b.typing_result(eb, sb, &sent_b, peak),
            peak,
        ))
    }

    fn shell_pane(&self) -> Vec<String> {
        // A trap (not an ignore) on SIGINT: the loop goes on, and the
        // flood, which gets the default action back on exec, dies.
        // The flood's path and rate go in as $1 and $2, unquoted nowhere.
        let script = format!(
            "trap : INT; n=0; while :; do printf 'PROMPT%d.\\n' \"$n\"; read x; \"$1\" {FLOOD_CHILD} \"$2\"; n=$((n + 1)); done"
        );
        vec![
            "sh".into(),
            "-c".into(),
            script,
            "sh".into(),
            self.exe.to_string_lossy().into_owned(),
            self.flood_rate.to_string(),
        ]
    }

    fn server(&self) -> Result<Server> {
        Server::start(match self.transport {
            Transport::Stream => None,
            Transport::Quic => Some(self.device.public_key()),
        })
    }

    /// A client on its own link to `server`, on profile `p` (the link's
    /// loss pattern from `seed`).
    fn client(&self, server: &Server, p: Profile, seed: u64) -> Result<Client> {
        match self.transport {
            Transport::Stream => {
                let path = server.run_dir().join(format!("link-{seed}.sock"));
                let proxy: StreamProxy = self
                    .rt
                    .block_on(async { spawn_stream_proxy(&path, &server.socket, p, seed).await })?;
                Client::connect(&proxy.path.clone(), Some(Box::new(proxy)))
            }
            Transport::Quic => {
                let (addr, host) = server.quic.as_ref().context("no QUIC listener")?;
                let proxy: Proxy = self
                    .rt
                    .block_on(async { spawn_proxy(*addr, p, seed).await })?;
                let connector = {
                    let _rt = self.clients.enter();
                    let device = Arc::clone(&self.device) as Arc<dyn KeySigner>;
                    Connector::bind("127.0.0.1:0".parse()?, device)?
                };
                let target = Target {
                    id: "gate",
                    addr: proxy.addr,
                    pins: std::slice::from_ref(host),
                };
                Client::connect_quic(&self.clients, connector, &target, Box::new(proxy))
            }
        }
    }
}

fn echo_pane() -> Vec<String> {
    let script = "stty raw -echo; printf READY; exec cat";
    vec!["sh".into(), "-c".into(), script.into()]
}

const MB: usize = 1_000_000;

fn mb(bytes: usize) -> String {
    format!("{:.2} MB", bytes as f64 / MB as f64)
}

/// Milliseconds, or infinity for a measurement that never completed.
fn ms(d: Option<Duration>) -> f64 {
    d.map(|d| d.as_secs_f64() * 1000.0).unwrap_or(f64::INFINITY)
}

/// The `p` quantile, counting `None` as longer than any sample.
fn pct(xs: &[Option<Duration>], p: f64) -> Option<Duration> {
    if xs.is_empty() {
        return None;
    }
    let mut v: Vec<Duration> = xs.iter().map(|x| x.unwrap_or(Duration::MAX)).collect();
    v.sort();
    let i = ((v.len() as f64 * p).ceil() as usize).clamp(1, v.len()) - 1;
    (v[i] != Duration::MAX).then_some(v[i])
}

/// What a client saw while typing.
struct Typing {
    echo: Samples,
    /// Snapshots-on-lag of the shell pane.
    lags: usize,
    bytes_down: u64,
    peak: usize,
}

impl Typing {
    fn summary(&self) -> String {
        let echoed = self.echo.iter().filter(|e| e.is_some()).count();
        format!(
            "echo p50 {:.0} ms, p99 {:.0} ms, {echoed}/{} echoed; {} snapshots-on-lag; {:.1} MB down; server backlog peak {}",
            ms(pct(&self.echo, 0.5)),
            ms(pct(&self.echo, 0.99)),
            self.echo.len(),
            self.lags,
            self.bytes_down as f64 / 1e6,
            mb(self.peak),
        )
    }
}

// ---- The flood ----

/// Writes lines of letters to stdout at `rate` bytes a second, in 10 ms
/// steps, until killed (or stdout goes away).
fn flood(rate: f64) -> ! {
    let text: Vec<u8> = (0..1024u32)
        .flat_map(|i| {
            let mut line = vec![b'a' + (i % 26) as u8; 79];
            line.push(b'\n');
            line
        })
        .collect();
    let step = Duration::from_millis(10);
    let per_step = ((rate * step.as_secs_f64()) as usize).max(1);
    let mut out = std::io::stdout().lock();
    let start = Instant::now();
    let mut at = 0;
    for n in 1u32.. {
        let mut left = per_step;
        while left > 0 {
            let take = left.min(text.len() - at);
            if out.write_all(&text[at..at + take]).is_err() {
                std::process::exit(0);
            }
            at = (at + take) % text.len();
            left -= take;
        }
        if out.flush().is_err() {
            std::process::exit(0);
        }
        let next = start + step * n;
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    unreachable!()
}

// ---- The server ----

/// A daemon on its own thread, with a scratch runtime and state directory;
/// stopped and removed on drop.
struct Server {
    root: PathBuf,
    socket: PathBuf,
    /// The QUIC listener's address and host key, if it runs.
    quic: Option<(SocketAddr, PublicKey)>,
    stats: Arc<DataStats>,
    shutdown: ShutdownHandle,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// Starts a server; with `device`, its QUIC listener too, on loopback,
    /// trusting that key with the full scope.
    fn start(device: Option<&PublicKey>) -> Result<Self> {
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "baud-gate-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(root.join("run"))?;
        // The listener works on the resolved path (macOS's temp dir sits
        // behind a symlink).
        let root = std::fs::canonicalize(root)?;
        let mut config = DaemonConfig::named("default", root.join("run"), &root.join("state"))
            .map_err(|e| anyhow!("{e:?}"))?;
        config.command = PtyCommand::new("cat");
        if let Some(device) = device {
            let devices = root.join("authorized_devices");
            std::fs::write(
                &devices,
                format!(
                    "{} label=\"gate\" scope=full added=2026-12-11\n",
                    device.to_openssh()
                ),
            )?;
            std::fs::set_permissions(&devices, std::fs::Permissions::from_mode(0o600))?;
            let mut network = NetworkConfig::new(devices, root.join("host_key"));
            network.bind = "127.0.0.1:0".parse()?;
            config.network = Some(network);
        }
        let daemon = Daemon::start(config).map_err(|e| anyhow!("{e:?}"))?;
        let quic = match device {
            Some(_) => Some((
                daemon
                    .network_addr()
                    .context("the QUIC listener's address")?,
                daemon.host_key().context("the host key")?,
            )),
            None => None,
        };
        let socket = daemon.socket_path().to_owned();
        let stats = daemon.data_stats();
        let shutdown = daemon.shutdown_handle();
        let thread = thread::spawn(move || {
            if let Err(e) = daemon.run() {
                eprintln!("the server stopped: {e:?}");
            }
        });
        Ok(Self {
            root,
            socket,
            quic,
            stats,
            shutdown,
            thread: Some(thread),
        })
    }

    fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ---- A client ----

/// A data plane client: whatever reads its frames acks each as it arrives
/// and keeps a [`PaneView`] per pane; calls and input go out from the
/// caller. On the local socket one reader thread reads everything; over
/// QUIC a task reads the control stream and one more each pane's stream.
struct Client {
    sink: Sink,
    responses: Receiver<Value>,
    panes: Arc<Mutex<HashMap<PaneHandle, PaneView>>>,
    bytes_down: Arc<AtomicU64>,
    /// Input bytes sent per pane: the next input frame's offset.
    inputs: HashMap<PaneHandle, u64>,
    next_id: i64,
    ends: Ends,
    /// The link proxy, dropped once the connection is closed.
    _link: Option<Box<dyn Any + Send>>,
}

/// Where a client's frames go: on the local socket, all on one stream;
/// over QUIC, control frames on the control stream, and input and acks on
/// the input stream (each written in order by a task of its own).
#[derive(Clone)]
enum Sink {
    Unix(Arc<Mutex<UnixStream>>),
    Quic {
        control: UnboundedSender<Vec<u8>>,
        input: UnboundedSender<Vec<u8>>,
    },
}

impl Sink {
    fn send(&self, f: &Frame) -> Result<()> {
        let bytes = f.to_bytes()?;
        match self {
            Sink::Unix(w) => w.lock().unwrap().write_all(&bytes)?,
            Sink::Quic { control, input } => {
                let stream = if matches!(f, Frame::Control(_)) {
                    control
                } else {
                    input
                };
                stream
                    .send(bytes)
                    .map_err(|_| anyhow!("the connection closed"))?;
            }
        }
        Ok(())
    }
}

/// How to end a client's connection.
enum Ends {
    Unix {
        stream: UnixStream,
        reader: Option<JoinHandle<()>>,
    },
    Quic {
        conn: quinn::Connection,
        /// Its endpoint, kept until the connection is closed.
        _connector: Box<Connector>,
    },
}

/// What every reader does with a frame: acks it, and updates the views.
#[derive(Clone)]
struct Inbox {
    sink: Sink,
    panes: Arc<Mutex<HashMap<PaneHandle, PaneView>>>,
    bytes_down: Arc<AtomicU64>,
    responses: mpsc::Sender<Value>,
}

impl Inbox {
    /// Handles `f`, read at `now`; false if the connection should end.
    fn frame(&self, f: Frame, now: Instant) -> bool {
        self.bytes_down
            .fetch_add(f.wire_len() as u64, Ordering::Relaxed);
        let ack = |pane, acked, seq| {
            let _ = self.sink.send(&Frame::Ack { pane, acked, seq });
        };
        match f {
            Frame::Control(text) => {
                let Ok(v) = serde_json::from_str(&text) else {
                    return false;
                };
                let _ = self.responses.send(v);
            }
            Frame::Output { pane, offset, data } => {
                ack(pane, FrameType::Output, offset);
                let mut panes = self.panes.lock().unwrap();
                panes.entry(pane).or_default().output(&data, now);
            }
            Frame::Snapshot {
                pane,
                offset,
                more,
                data,
            } => {
                let mut panes = self.panes.lock().unwrap();
                let view = panes.entry(pane).or_default();
                view.snapshot.extend_from_slice(&data);
                if !more {
                    ack(pane, FrameType::Snapshot, offset);
                    view.snapshot_done();
                }
            }
            _ => {}
        }
        true
    }
}

fn hello() -> Value {
    json!({"jsonrpc": "2.0", "id": 0, "method": "server.hello", "params": {
        "protocol": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION},
        "client": {"name": "baud-server-gate", "version": "0"},
        "framing": "frames",
    }})
}

impl Client {
    fn new(sink: Sink, ends: Ends, link: Option<Box<dyn Any + Send>>) -> (Self, Inbox) {
        let panes = Arc::new(Mutex::new(HashMap::new()));
        let bytes_down = Arc::new(AtomicU64::new(0));
        let (tx, responses) = mpsc::channel();
        let inbox = Inbox {
            sink: sink.clone(),
            panes: panes.clone(),
            bytes_down: bytes_down.clone(),
            responses: tx,
        };
        let client = Self {
            sink,
            responses,
            panes,
            bytes_down,
            inputs: HashMap::new(),
            next_id: 1,
            ends,
            _link: link,
        };
        (client, inbox)
    }

    /// Connects to the local socket (or a stream proxy in front of it) at
    /// `path`, and asks for frames in the handshake.
    fn connect(path: &Path, link: Option<Box<dyn Any + Send>>) -> Result<Self> {
        let stream = UnixStream::connect(path)
            .with_context(|| format!("connecting to {}", path.display()))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut writer = stream.try_clone()?;
        writer.write_all(format!("{}\n", hello()).as_bytes())?;
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let r: Value = serde_json::from_str(&line)?;
        if r.get("result").is_none() {
            bail!("the handshake failed: {r}");
        }
        let sink = Sink::Unix(Arc::new(Mutex::new(writer)));
        let ends = Ends::Unix {
            stream,
            reader: None,
        };
        let (mut client, inbox) = Self::new(sink, ends, link);
        let t = thread::spawn(move || {
            while let Ok(Some(f)) = frame::read_frame(&mut reader) {
                if !inbox.frame(f, Instant::now()) {
                    break;
                }
            }
        });
        if let Ends::Unix { reader, .. } = &mut client.ends {
            *reader = Some(t);
        }
        Ok(client)
    }

    /// Connects to `target` as a paired device, and asks for frames in the
    /// handshake. The streams' tasks run on `rt`.
    fn connect_quic(
        rt: &tokio::runtime::Runtime,
        connector: Connector,
        target: &Target<'_>,
        link: Box<dyn Any + Send>,
    ) -> Result<Self> {
        let (conn, control, replies) = rt.block_on(async {
            let conn = tokio::time::timeout(SETUP_TIMEOUT, connector.connect(target))
                .await
                .context("the QUIC handshake timed out")??;
            let (mut control, recv) = conn.open_bi().await?;
            control
                .write_all(format!("{}\n", hello()).as_bytes())
                .await?;
            let mut replies = Incoming::new(recv);
            let r = replies.line().await?;
            if r.get("result").is_none() {
                bail!("the handshake failed: {r}");
            }
            anyhow::Ok((conn, control, replies))
        })?;
        let (control_tx, control_rx) = unbounded_channel();
        let (input_tx, input_rx) = unbounded_channel();
        let sink = Sink::Quic {
            control: control_tx,
            input: input_tx,
        };
        let ends = Ends::Quic {
            conn: conn.clone(),
            _connector: Box::new(connector),
        };
        let (client, inbox) = Self::new(sink, ends, Some(link));
        rt.spawn(write_control(control, control_rx));
        rt.spawn(write_input(conn.clone(), input_rx));
        rt.spawn(read_frames(replies, inbox.clone()));
        rt.spawn(async move {
            // Each pane's output, snapshots and closed frame come on a
            // stream the server opens for it.
            while let Ok(recv) = conn.accept_uni().await {
                tokio::spawn(read_frames(Incoming::new(recv), inbox.clone()));
            }
        });
        Ok(client)
    }

    fn send(&self, f: &Frame) -> Result<()> {
        self.sink.send(f)
    }

    /// Calls `method` and returns its result.
    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&Frame::Control(req.to_string()))?;
        let deadline = Instant::now() + SETUP_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let r = match self.responses.recv_timeout(left) {
                Ok(r) => r,
                Err(RecvTimeoutError::Timeout) => bail!("{method}: no answer"),
                Err(RecvTimeoutError::Disconnected) => bail!("{method}: the connection closed"),
            };
            if r["id"] != json!(id) {
                continue;
            }
            return match r.get("result") {
                Some(result) => Ok(result.clone()),
                None => Err(anyhow!("{method} failed: {r}")),
            };
        }
    }

    /// Creates a session running `command`; returns its block.
    fn create(&mut self, command: &[String]) -> Result<String> {
        let r = self.call("session.create", json!({"command": command}))?;
        Ok(r["block"].as_str().context("a block")?.to_owned())
    }

    fn subscribe(&mut self, block: &str) -> Result<PaneHandle> {
        let r = self.call("block.subscribe", json!({"block": block}))?;
        let pane = r["pane"].as_u64().context("a pane handle")?;
        PaneHandle::new(u32::try_from(pane)?).context("a nonzero pane handle")
    }

    fn input(&mut self, pane: PaneHandle, data: &[u8]) -> Result<()> {
        let offset = self.inputs.entry(pane).or_default();
        let f = Frame::Input {
            pane,
            offset: *offset,
            data: data.to_vec(),
        };
        *offset += data.len() as u64;
        self.send(&f)
    }

    fn view<R>(&self, pane: PaneHandle, f: impl FnOnce(&PaneView) -> R) -> R {
        let mut panes = self.panes.lock().unwrap();
        f(panes.entry(pane).or_default())
    }

    /// Waits until `pane`'s view passes `ready`.
    fn wait(&self, pane: PaneHandle, what: &str, ready: impl Fn(&PaneView) -> bool) -> Result<()> {
        let start = Instant::now();
        while !self.view(pane, &ready) {
            if start.elapsed() > SETUP_TIMEOUT {
                bail!("timed out waiting for {what}");
            }
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    /// Fails unless the shell pane `pane` is flooding, waiting for Ctrl-C
    /// before prompt `next`: if the flood didn't start, the prompt is
    /// already there, and the run would measure an idle pane.
    fn flooding(&self, pane: PaneHandle, next: u64) -> Result<()> {
        if self.view(pane, |v| v.prompts.contains_key(&next)) {
            bail!("the shell pane's flood didn't start (prompt {next} came without Ctrl-C)");
        }
        Ok(())
    }

    /// Types [`KEYS`] letters into `pane`, [`KEY_GAP`] apart; returns when
    /// each was sent.
    fn type_keys(&mut self, pane: PaneHandle) -> Result<Vec<Instant>> {
        let start = Instant::now();
        let mut sent = Vec::with_capacity(KEYS);
        for k in 0..KEYS {
            let due = start + KEY_GAP * k as u32;
            thread::sleep(due.saturating_duration_since(Instant::now()));
            sent.push(Instant::now());
            self.input(pane, &[b'a' + (k % 26) as u8])?;
        }
        Ok(sent)
    }

    /// Each key's echo time in `echo`, keys sent at `sent`, and how the
    /// shell pane `shell` fared.
    fn typing_result(
        &self,
        echo: PaneHandle,
        shell: PaneHandle,
        sent: &[Instant],
        peak: usize,
    ) -> Typing {
        let echoes = self.view(echo, |v| v.echoes.clone());
        Typing {
            echo: sent
                .iter()
                .enumerate()
                .map(|(k, s)| echoes.get(k).map(|e| e.saturating_duration_since(*s)))
                .collect(),
            lags: self.view(shell, |v| v.snapshots.saturating_sub(1)),
            bytes_down: self.bytes_down.load(Ordering::Relaxed),
            peak,
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        match &mut self.ends {
            Ends::Unix { stream, reader } => {
                let _ = stream.shutdown(Shutdown::Both);
                if let Some(t) = reader.take() {
                    let _ = t.join();
                }
            }
            Ends::Quic { conn, .. } => conn.close(0u32.into(), b""),
        }
    }
}

// ---- QUIC streams ----

/// Writes the control stream's frames, in order.
async fn write_control(mut send: quinn::SendStream, mut rx: UnboundedReceiver<Vec<u8>>) {
    while let Some(bytes) = rx.recv().await {
        if send.write_all(&bytes).await.is_err() {
            break;
        }
    }
}

/// Writes input and acks, in order, on one input stream, opened when the
/// first frame is due (the server takes one at a time).
async fn write_input(conn: quinn::Connection, mut rx: UnboundedReceiver<Vec<u8>>) {
    let mut send = None;
    while let Some(bytes) = rx.recv().await {
        if send.is_none() {
            match conn.open_uni().await {
                Ok(s) => send = Some(s),
                Err(_) => break,
            }
        }
        if send.as_mut().unwrap().write_all(&bytes).await.is_err() {
            break;
        }
    }
}

/// Hands each frame on a stream to `inbox` until the stream ends.
async fn read_frames(mut stream: Incoming, inbox: Inbox) {
    while let Ok(Some(f)) = stream.frame().await {
        if !inbox.frame(f, Instant::now()) {
            break;
        }
    }
}

/// A QUIC stream's bytes, read as a line (the handshake) or as frames.
struct Incoming {
    recv: quinn::RecvStream,
    buf: Vec<u8>,
}

impl Incoming {
    fn new(recv: quinn::RecvStream) -> Self {
        Self {
            recv,
            buf: Vec::new(),
        }
    }

    /// Reads more; false at the end of the stream.
    async fn more(&mut self) -> Result<bool> {
        let mut chunk = [0u8; 16384];
        match self.recv.read(&mut chunk).await? {
            None => Ok(false),
            Some(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
        }
    }

    async fn line(&mut self) -> Result<Value> {
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=i).collect();
                return Ok(serde_json::from_slice(&line)?);
            }
            if !self.more().await? {
                bail!("the stream ended before the handshake's reply");
            }
        }
    }

    /// The next frame, or `None` at the end of the stream.
    async fn frame(&mut self) -> Result<Option<Frame>> {
        loop {
            if let Some((f, n)) = frame::decode(&self.buf).map_err(|e| anyhow!("{e:?}"))? {
                self.buf.drain(..n);
                return Ok(Some(f));
            }
            if !self.more().await? {
                return Ok(None);
            }
        }
    }
}

/// What a client saw of one pane: when its echo pane's output arrived,
/// byte by byte, and when its shell pane's prompts showed.
#[derive(Default)]
struct PaneView {
    /// The snapshot being received.
    snapshot: Vec<u8>,
    /// Snapshots received: the attach, then any snapshots-on-lag.
    snapshots: usize,
    /// The end of the output so far, for markers split across frames.
    tail: Vec<u8>,
    /// The echo pane printed `READY`: every output byte after it is an echo.
    ready: bool,
    /// When each echoed byte arrived.
    echoes: Vec<Instant>,
    /// When each `PROMPT<n>.` first showed, in output or a snapshot.
    prompts: HashMap<u64, Instant>,
}

impl PaneView {
    const READY: &[u8] = b"READY";
    const PROMPT: &[u8] = b"PROMPT";
    const TAIL: usize = 32;

    fn output(&mut self, data: &[u8], now: Instant) {
        let mut buf = std::mem::take(&mut self.tail);
        let before = buf.len();
        buf.extend_from_slice(data);
        let echoed = if self.ready {
            0
        } else if let Some(at) = find(&buf, Self::READY) {
            self.ready = true;
            (at + Self::READY.len()).saturating_sub(before)
        } else {
            data.len()
        };
        if self.ready {
            self.echoes
                .extend(std::iter::repeat_n(now, data.len() - echoed));
        }
        self.prompts_in(&buf, now);
        let keep = buf.len().saturating_sub(Self::TAIL);
        self.tail = buf.split_off(keep);
    }

    fn snapshot_done(&mut self) {
        let now = Instant::now();
        let snapshot = std::mem::take(&mut self.snapshot);
        self.snapshots += 1;
        self.tail.clear();
        if find(&snapshot, Self::READY).is_some() {
            self.ready = true;
        }
        self.prompts_in(&snapshot, now);
    }

    fn prompts_in(&mut self, buf: &[u8], now: Instant) {
        let mut from = 0;
        while let Some(at) = find(&buf[from..], Self::PROMPT) {
            let digits = from + at + Self::PROMPT.len();
            let len = buf[digits..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if len > 0
                && buf.get(digits + len) == Some(&b'.')
                && let Ok(n) = std::str::from_utf8(&buf[digits..digits + len])
                    .unwrap()
                    .parse()
            {
                self.prompts.entry(n).or_insert(now);
            }
            from = digits;
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
