mod metrics;
mod proto;
mod server;

use baud_netsim as netsim;

use anyhow::Result;
use metrics::{Metrics, fmt, pct};
use netsim::{Profile, Proxy};
use proto::*;
use server::{PANES, Server};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

#[derive(Clone, Copy)]
struct Variant {
    mode: Mode,
    bbr: bool,
}
impl Variant {
    fn name(&self) -> String {
        format!("{}{}", self.mode.name(), if self.bbr { "+bbr" } else { "" })
    }
}

fn transport(bbr: bool) -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_secs(1)));
    t.max_idle_timeout(Some(Duration::from_secs(60).try_into().unwrap()));
    if bbr {
        t.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    }
    Arc::new(t)
}

struct Certs {
    cert: rustls::pki_types::CertificateDer<'static>,
    key: Vec<u8>,
}

fn certs() -> Certs {
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    Certs {
        cert: ck.cert.der().clone(),
        key: ck.signing_key.serialize_der(),
    }
}

struct Run {
    server: Arc<Server>,
    endpoint: quinn::Endpoint,
    addr: SocketAddr,
    tasks: Vec<JoinHandle<()>>,
}
impl Drop for Run {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"done");
        for t in &self.tasks {
            t.abort();
        }
    }
}

fn start_server(v: Variant, certs: &Certs, metrics: Arc<Metrics>, flood_rate: f64) -> Result<Run> {
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(certs.key.clone().into());
    let mut sc = quinn::ServerConfig::with_single_cert(vec![certs.cert.clone()], key)?;
    sc.transport_config(transport(v.bbr));
    let endpoint = quinn::Endpoint::server(sc, "127.0.0.1:0".parse()?)?;
    let addr = endpoint.local_addr()?;
    let server = Server::new(v.mode, metrics, flood_rate);
    let mut tasks = vec![tokio::spawn(server.clone().run_producer())];
    let ep = endpoint.clone();
    let srv = server.clone();
    tasks.push(tokio::spawn(async move {
        while let Some(inc) = ep.accept().await {
            let srv = srv.clone();
            tokio::spawn(async move {
                if let Ok(conn) = inc.await {
                    let _ = srv.handle(conn).await;
                }
            });
        }
    }));
    Ok(Run {
        server,
        endpoint,
        addr,
        tasks,
    })
}

struct Client {
    input: Arc<tokio::sync::Mutex<quinn::SendStream>>,
    endpoint: quinn::Endpoint,
    metrics: Arc<Metrics>,
    bytes_rx: Arc<AtomicU64>,
    tasks: Vec<JoinHandle<()>>,
    _proxy: Proxy,
}
impl Drop for Client {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"done");
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// Finds \x01E<id>\x02 and \x01P<id>\x02 markers across frame boundaries.
struct Scanner {
    carry: Vec<u8>,
    /// Only count markers for keys this client sent (ids carry the client index).
    owner: u64,
}
impl Scanner {
    fn scan(&mut self, data: &[u8], m: &Metrics) {
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(data);
        let mut i = 0;
        while let Some(s) = buf[i..].iter().position(|&b| b == 1).map(|p| p + i) {
            match buf[s..].iter().position(|&b| b == 2) {
                Some(e) => {
                    let body = &buf[s + 1..s + e];
                    if body.len() > 1
                        && let Ok(id) = std::str::from_utf8(&body[1..])
                            .unwrap_or("x")
                            .parse::<u64>()
                        && id >> 32 == self.owner
                    {
                        m.shown(id);
                    }
                    i = s + e + 1;
                }
                None => {
                    if buf.len() - s < 32 {
                        self.carry = buf[s..].to_vec();
                    }
                    return;
                }
            }
        }
    }
}

async fn connect(
    v: Variant,
    run: &Run,
    p: Profile,
    certs: &Certs,
    metrics: Arc<Metrics>,
    owner: u64,
) -> Result<Client> {
    let proxy = netsim::spawn_proxy(run.addr, p, owner).await?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certs.cert.clone())?;
    let mut cc = quinn::ClientConfig::with_root_certificates(Arc::new(roots))?;
    cc.transport_config(transport(v.bbr));
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
    endpoint.set_default_client_config(cc);
    let conn = endpoint.connect(proxy.addr, "localhost")?.await?;
    let bytes_rx = Arc::new(AtomicU64::new(0));
    let mut tasks = vec![];
    let input;
    match v.mode {
        Mode::Naive => {
            let (mut send, mut recv) = conn.open_bi().await?;
            send.write_all(&frame(T_HELLO, 0, 0, &[])).await?;
            input = Arc::new(tokio::sync::Mutex::new(send));
            let m = metrics.clone();
            let rx = bytes_rx.clone();
            tasks.push(tokio::spawn(async move {
                let mut sc: Vec<Scanner> = (0..PANES)
                    .map(|_| Scanner {
                        carry: vec![],
                        owner,
                    })
                    .collect();
                while let Ok(Some(f)) = read_frame(&mut recv).await {
                    rx.fetch_add(f.wire_len as u64, Ordering::Relaxed);
                    sc[(f.pane as usize).min(PANES - 1)].scan(&f.payload, &m);
                }
            }));
        }
        Mode::Streams | Mode::Baud => {
            let mut send = conn.open_uni().await?;
            send.write_all(&frame(T_HELLO, 0, 0, &[])).await?;
            input = Arc::new(tokio::sync::Mutex::new(send));
            let m = metrics.clone();
            let rx = bytes_rx.clone();
            let inp = input.clone();
            let ack = v.mode == Mode::Baud;
            let conn2 = conn.clone();
            tasks.push(tokio::spawn(async move {
                while let Ok(mut recv) = conn2.accept_uni().await {
                    let m = m.clone();
                    let rx = rx.clone();
                    let inp = inp.clone();
                    tokio::spawn(async move {
                        let mut sc = Scanner {
                            carry: vec![],
                            owner,
                        };
                        let mut wire = 0u64;
                        while let Ok(Some(f)) = read_frame(&mut recv).await {
                            wire += f.wire_len as u64;
                            rx.fetch_add(f.wire_len as u64, Ordering::Relaxed);
                            if f.t == T_SNAPSHOT {
                                sc.carry.clear();
                            }
                            sc.scan(&f.payload, &m);
                            if ack {
                                let _ = inp
                                    .lock()
                                    .await
                                    .write_all(&frame(T_ACK, f.pane, wire, &[]))
                                    .await;
                            }
                        }
                    });
                }
            }));
        }
    }
    Ok(Client {
        input,
        endpoint,
        metrics,
        bytes_rx,
        tasks,
        _proxy: proxy,
    })
}

impl Client {
    async fn send(&self, t: u8, pane: u8, id: u64) {
        if t == T_CHAR || t == T_INTERRUPT {
            self.metrics.sent(id);
        }
        let _ = self
            .input
            .lock()
            .await
            .write_all(&frame(t, pane, id, &[]))
            .await;
    }
}

const KEYS: u64 = 200;
const KEY_GAP: Duration = Duration::from_millis(50);
const GRACE: Duration = Duration::from_secs(3);

struct TypingResult {
    echo: Vec<Option<Duration>>,
    arrive: Vec<Option<Duration>>,
    mb_down: f64,
}

/// Type into the quiet pane 1 at 20 keys/s while pane 0 optionally floods.
async fn typing(c: &Client, idx: u64, flood: bool) -> Vec<u64> {
    if flood {
        c.send(T_FLOOD, 0, 0).await;
        sleep(Duration::from_millis(300)).await;
    }
    let mut ids = vec![];
    let mut tick = tokio::time::interval(KEY_GAP);
    for n in 0..KEYS {
        tick.tick().await;
        let id = (idx << 32) | n;
        c.send(T_CHAR, 1, id).await;
        ids.push(id);
    }
    sleep(GRACE).await;
    ids
}

fn collect(c: &Client, ids: &[u64]) -> TypingResult {
    let mut echo = vec![];
    let mut arrive = vec![];
    for &id in ids {
        let r = c.metrics.get(id);
        let s = r.sent.unwrap();
        echo.push(r.shown.map(|t| t - s));
        arrive.push(r.arrived.map(|t| t - s));
    }
    TypingResult {
        echo,
        arrive,
        mb_down: c.bytes_rx.load(Ordering::Relaxed) as f64 / 1e6,
    }
}

fn peak_queue_mb(run: &Run) -> f64 {
    run.server
        .all_subs
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.q.lock().unwrap().peak)
        .sum::<usize>() as f64
        / 1e6
}

fn row(r: &TypingResult) -> String {
    let cap = KEY_GAP * KEYS as u32 + GRACE;
    let shown = r.echo.iter().filter(|x| x.is_some()).count();
    format!(
        "{} | {} | {} | {} | {} | {}/{}",
        fmt(pct(&r.echo, 0.5), cap),
        fmt(pct(&r.echo, 0.95), cap),
        fmt(pct(&r.echo, 0.99), cap),
        fmt(pct(&r.arrive, 0.5), cap),
        fmt(pct(&r.arrive, 0.99), cap),
        shown,
        r.echo.len()
    )
}

async fn scenario_typing(
    v: Variant,
    p: Profile,
    flood: bool,
    certs: &Certs,
    flood_rate: f64,
) -> Result<(String, TypingResult, f64)> {
    let m = Arc::new(Metrics::default());
    let run = start_server(v, certs, m.clone(), flood_rate)?;
    let c = connect(v, &run, p, certs, m.clone(), 1).await?;
    let ids = typing(&c, 1, flood).await;
    let r = collect(&c, &ids);
    let snaps = run.server.snapshots.load(Ordering::Relaxed);
    let peak = peak_queue_mb(&run);
    let line = format!(
        "| {} | {} | {} | {} | {:.1} | {:.1} | {} |",
        p.name,
        v.name(),
        if flood { "flood" } else { "idle" },
        row(&r),
        r.mb_down,
        peak,
        snaps
    );
    Ok((line, r, peak))
}

/// Flood pane 0 for 2 s, press Ctrl-C, time until the prompt is on screen.
async fn scenario_interrupt(
    v: Variant,
    p: Profile,
    certs: &Certs,
    flood_rate: f64,
) -> Result<(String, Vec<Option<Duration>>, f64)> {
    let m = Arc::new(Metrics::default());
    let run = start_server(v, certs, m.clone(), flood_rate)?;
    let c = connect(v, &run, p, certs, m.clone(), 9).await?;
    let timeout = Duration::from_secs(15);
    let mut res = vec![];
    for n in 0..5u64 {
        c.send(T_FLOOD, 0, 0).await;
        sleep(Duration::from_secs(2)).await;
        let id = (9 << 32) | n;
        c.send(T_INTERRUPT, 0, id).await;
        let t0 = Instant::now();
        while m.get(id).shown.is_none() && t0.elapsed() < timeout {
            sleep(Duration::from_millis(2)).await;
        }
        let r = m.get(id);
        res.push(r.shown.map(|t| t - r.sent.unwrap()));
        if r.shown.is_none() {
            break; // backlog would poison later rounds
        }
        sleep(Duration::from_millis(500)).await;
    }
    let shown = res.iter().filter(|x| x.is_some()).count();
    let peak = peak_queue_mb(&run);
    let line = format!(
        "| {} | {} | {} | {} | {}/{} | {:.1} | {:.1} |",
        p.name,
        v.name(),
        fmt(pct(&res, 0.5), timeout),
        fmt(pct(&res, 1.0), timeout),
        shown,
        res.len(),
        c.bytes_rx.load(Ordering::Relaxed) as f64 / 1e6,
        peak
    );
    Ok((line, res, peak))
}

/// A LAN client and a 3G client type into the same server while pane 0 floods.
async fn scenario_mixed(
    v: Variant,
    certs: &Certs,
    flood_rate: f64,
) -> Result<(Vec<String>, TypingResult, f64)> {
    let ps = netsim::profiles();
    let lan = ps.iter().find(|p| p.name == "lan").copied().unwrap();
    let g3 = ps.iter().find(|p| p.name == "3g").copied().unwrap();
    let m = Arc::new(Metrics::default());
    let run = start_server(v, certs, m.clone(), flood_rate)?;
    let a = connect(v, &run, lan, certs, m.clone(), 2).await?;
    let b = connect(v, &run, g3, certs, m.clone(), 3).await?;
    let (ia, ib) = tokio::join!(typing(&a, 2, true), typing(&b, 3, false));
    let ra = collect(&a, &ia);
    let rb = collect(&b, &ib);
    let q = peak_queue_mb(&run);
    let lines = vec![
        format!(
            "| lan (with 3g peer) | {} | {} | {:.1} | {:.1} |",
            v.name(),
            row(&ra),
            ra.mb_down,
            q
        ),
        format!(
            "| 3g (with lan peer) | {} | {} | {:.1} | {:.1} |",
            v.name(),
            row(&rb),
            rb.mb_down,
            q
        ),
    ];
    Ok((lines, ra, q))
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> Result<()> {
    // ring keeps the build free of a C toolchain; post-quantum key exchange
    // does not matter for a loopback benchmark.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let args: Vec<String> = std::env::args().collect();
    let flood_mb: f64 = args
        .iter()
        .position(|a| a == "--flood-mb")
        .map(|i| args[i + 1].parse().unwrap())
        .unwrap_or(10.0);
    let only: Option<String> = args
        .iter()
        .position(|a| a == "--only")
        .map(|i| args[i + 1].clone());
    let scen: Option<String> = args
        .iter()
        .position(|a| a == "--scenario")
        .map(|i| args[i + 1].clone());
    if let Some(i) = args.iter().position(|a| a == "--snap-kb") {
        let kb: usize = args[i + 1].parse().expect("--snap-kb takes a number of KB");
        server::set_snap_bytes(kb * 1024);
    }
    let flood_rate = flood_mb * 1e6;
    let certs = certs();
    if args.iter().any(|a| a == "--gate") {
        return gate(&certs, flood_rate).await;
    }
    let variants = [
        Variant {
            mode: Mode::Naive,
            bbr: false,
        },
        Variant {
            mode: Mode::Streams,
            bbr: false,
        },
        Variant {
            mode: Mode::Baud,
            bbr: false,
        },
        Variant {
            mode: Mode::Baud,
            bbr: true,
        },
    ];
    let profiles: Vec<Profile> = netsim::profiles()
        .into_iter()
        .filter(|p| {
            only.as_deref()
                .is_none_or(|o| o.split(',').any(|x| x == p.name))
        })
        .collect();
    let want = |s: &str| scen.as_deref().is_none_or(|x| x.split(',').any(|y| y == s));
    println!(
        "flood rate {flood_mb} MB/s, {KEYS} keys at {} ms intervals, {} KB snapshots\n",
        KEY_GAP.as_millis(),
        server::snap_bytes() / 1024
    );

    if want("typing") {
        println!("## Typing in a quiet pane while another pane floods\n");
        println!(
            "| link | design | load | echo p50 | echo p95 | echo p99 | key arrive p50 | key arrive p99 | echoed | MB down | server peak queue MB | snapshots |"
        );
        println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
        for p in &profiles {
            for v in &variants {
                for flood in [false, true] {
                    if !flood && v.bbr {
                        continue;
                    }
                    println!(
                        "{}",
                        scenario_typing(*v, *p, flood, &certs, flood_rate).await?.0
                    );
                }
            }
        }
    }
    if want("interrupt") {
        println!("\n## Ctrl-C a 2 s flood: keypress to prompt on screen\n");
        println!("| link | design | p50 | max | rounds ok | MB down | server peak queue MB |");
        println!("|---|---|---|---|---|---|---|");
        for p in &profiles {
            for v in &variants {
                println!(
                    "{}",
                    scenario_interrupt(*v, *p, &certs, flood_rate).await?.0
                );
            }
        }
    }
    if want("mixed") {
        println!("\n## Two clients at different speeds on one flooding server\n");
        println!(
            "| client | design | echo p50 | echo p95 | echo p99 | key arrive p50 | key arrive p99 | echoed | MB down | server peak queue MB |"
        );
        println!("|---|---|---|---|---|---|---|---|---|---|");
        for v in &variants {
            for l in scenario_mixed(*v, &certs, flood_rate).await?.0 {
                println!("{l}");
            }
        }
    }
    Ok(())
}

/// CI gate: the baud design on LAN and 3G, about two minutes. Exits non-zero
/// when a threshold from the prototype findings is broken.
async fn gate(certs: &Certs, flood_rate: f64) -> Result<()> {
    let v = Variant {
        mode: Mode::Baud,
        bbr: false,
    };
    let ps = netsim::profiles();
    let g3 = ps.iter().find(|p| p.name == "3g").copied().unwrap();
    let mut failures = vec![];
    let mut check = |ok: bool, what: String| {
        println!("{} {what}", if ok { "PASS" } else { "FAIL" });
        if !ok {
            failures.push(what);
        }
    };
    let ms = |d: Option<Duration>| d.map(|d| d.as_secs_f64() * 1000.0).unwrap_or(f64::INFINITY);

    let (_, idle, _) = scenario_typing(v, g3, false, certs, flood_rate).await?;
    let (_, flood, peak) = scenario_typing(v, g3, true, certs, flood_rate).await?;
    let (i50, f50) = (ms(pct(&idle.echo, 0.5)), ms(pct(&flood.echo, 0.5)));
    check(
        f50 - i50 <= 100.0,
        format!("3g typing under flood: p50 {f50:.0} ms vs idle {i50:.0} ms (limit +100 ms)"),
    );
    check(
        peak < 1.0,
        format!("3g typing: server backlog peak {peak:.2} MB (limit 1 MB)"),
    );

    let (_, rounds, peak) = scenario_interrupt(v, g3, certs, flood_rate).await?;
    let (c50, cmax) = (ms(pct(&rounds, 0.5)), ms(pct(&rounds, 1.0)));
    check(
        rounds.len() == 5 && c50 < 1000.0 && cmax < 2000.0,
        format!("3g Ctrl-C to prompt: p50 {c50:.0} ms, max {cmax:.0} ms (limits 1 s, 2 s)"),
    );
    check(
        peak < 1.0,
        format!("3g Ctrl-C: server backlog peak {peak:.2} MB (limit 1 MB)"),
    );

    let (_, lan, peak) = scenario_mixed(v, certs, flood_rate).await?;
    let l99 = ms(pct(&lan.echo, 0.99));
    check(
        l99 < 10.0,
        format!("lan client next to a 3g client: echo p99 {l99:.1} ms (limit 10 ms)"),
    );
    check(
        peak < 1.0,
        format!("mixed clients: server backlog peak {peak:.2} MB (limit 1 MB)"),
    );

    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{} gate check(s) failed", failures.len())
    }
}
