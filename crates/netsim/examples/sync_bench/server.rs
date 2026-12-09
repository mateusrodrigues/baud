//! Minimal Baud-like server: fake panes (a flood generator stands in for the
//! PTY + libghostty-vt), per-client output queues, and three forwarding modes.

use crate::metrics::Metrics;
use crate::proto::*;
use bytes::Bytes;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

pub const PANES: usize = 2;
/// Bytes of "screen" a snapshot carries (stands in for a snapshot-on-lag:
/// the VT bytes of a screen without scrollback). 16 KB, the budget set in
/// issue #33, unless `--snap-kb` says otherwise; measured sizes are in
/// `crates/vt/README.md`.
static SNAP_BYTES: AtomicUsize = AtomicUsize::new(16 * 1024);

pub fn set_snap_bytes(n: usize) {
    SNAP_BYTES.store(n, Ordering::Relaxed);
}

pub fn snap_bytes() -> usize {
    SNAP_BYTES.load(Ordering::Relaxed)
}

/// Output coalescing interval (about one frame at 60 Hz).
pub const FRAME: Duration = Duration::from_millis(16);

#[derive(Default)]
pub struct SubQ {
    chunks: VecDeque<(u8, u64, Bytes)>,
    bytes: usize,
    pub peak: usize,
    /// Baud mode: backlog cap; past it the backlog is dropped and the writer
    /// sends a snapshot instead. 0 = unbounded (naive, streams).
    limit: usize,
    overflowed: bool,
}

/// One client's queue for one pane (or for all panes in naive mode).
#[derive(Default)]
pub struct Sub {
    pub q: Mutex<SubQ>,
    notify: Notify,
    /// Set when the user just typed into this pane: flush without waiting
    /// for the coalescing frame, so echo never pays the frame delay.
    urgent: std::sync::atomic::AtomicBool,
    urgent_notify: Notify,
}

impl Sub {
    fn push(&self, pane: u8, off: u64, data: Bytes) {
        let mut q = self.q.lock().unwrap();
        q.bytes += data.len();
        q.chunks.push_back((pane, off, data));
        if q.limit > 0 && q.bytes > q.limit {
            q.chunks.clear();
            q.bytes = 0;
            q.overflowed = true;
        }
        q.peak = q.peak.max(q.bytes);
        drop(q);
        self.notify.notify_one();
    }
    fn drain(&self) -> (Vec<(u8, u64, Bytes)>, usize, bool) {
        let mut q = self.q.lock().unwrap();
        let n = q.bytes;
        q.bytes = 0;
        let ovf = std::mem::take(&mut q.overflowed);
        (q.chunks.drain(..).collect(), n, ovf)
    }
    fn peek(&self) -> (usize, bool) {
        let q = self.q.lock().unwrap();
        (q.bytes, q.overflowed)
    }
    fn set_limit(&self, l: usize) {
        self.q.lock().unwrap().limit = l;
    }
    fn is_empty(&self) -> bool {
        let q = self.q.lock().unwrap();
        q.chunks.is_empty() && !q.overflowed
    }
    async fn wait_nonempty(&self) {
        while self.is_empty() {
            self.notify.notified().await;
        }
    }
}

struct Pane {
    flooding: bool,
    offset: u64,
    screen: VecDeque<u8>,
    subs: Vec<Arc<Sub>>,
}

pub struct Server {
    panes: Mutex<Vec<Pane>>,
    pub mode: Mode,
    pub metrics: Arc<Metrics>,
    pub all_subs: Mutex<Vec<Arc<Sub>>>,
    pub snapshots: AtomicU64,
    pub flood_rate: f64,
    flood: Bytes,
    /// Bytes of the snapshot a client gets when it attaches to pane 1, the
    /// pane it types into (0: none). Stands in for `block.subscribe`'s
    /// snapshot: the screen, plus any scrollback it carries.
    pub attach_bytes: AtomicUsize,
}

impl Server {
    pub fn new(mode: Mode, metrics: Arc<Metrics>, flood_rate: f64) -> Arc<Self> {
        let mut text = Vec::new();
        let mut i = 0u64;
        while text.len() < 1 << 20 {
            text.extend_from_slice(
                format!(
                    "[{i:08}] build: compiling crate_{} ... ok (lorem ipsum dolor sit amet)\r\n",
                    i % 977
                )
                .as_bytes(),
            );
            i += 1;
        }
        let panes = (0..PANES)
            .map(|_| Pane {
                flooding: false,
                offset: 0,
                screen: VecDeque::with_capacity(snap_bytes()),
                subs: vec![],
            })
            .collect();
        Arc::new(Server {
            panes: Mutex::new(panes),
            mode,
            metrics,
            all_subs: Mutex::new(vec![]),
            snapshots: AtomicU64::new(0),
            flood_rate,
            flood: Bytes::from(text),
            attach_bytes: AtomicUsize::new(0),
        })
    }

    fn emit(p: &mut Pane, id: u8, data: Bytes) {
        let off = p.offset;
        p.offset += data.len() as u64;
        let snap = snap_bytes();
        let tail = &data[data.len().saturating_sub(snap)..];
        p.screen.extend(tail.iter().copied());
        let excess = p.screen.len().saturating_sub(snap);
        p.screen.drain(..excess);
        for s in &p.subs {
            s.push(id, off, data.clone());
        }
    }

    /// Stand-in for the PTY reader: never blocks on clients.
    pub async fn run_producer(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_millis(1));
        let mut last = Instant::now();
        let mut pos = 0usize;
        let mut carry = 0.0f64;
        loop {
            tick.tick().await;
            let now = Instant::now();
            let dt = (now - last).as_secs_f64();
            last = now;
            let mut panes = self.panes.lock().unwrap();
            for (i, p) in panes.iter_mut().enumerate() {
                if !p.flooding {
                    continue;
                }
                carry += self.flood_rate * dt;
                let mut n = carry as usize;
                carry -= n as f64;
                while n > 0 {
                    let take = n.min(self.flood.len() - pos);
                    let chunk = self.flood.slice(pos..pos + take);
                    pos = (pos + take) % self.flood.len();
                    n -= take;
                    Self::emit(p, i as u8, chunk);
                }
            }
        }
    }

    pub fn on_input(&self, t: u8, pane: u8, id: u64) {
        let pane_i = (pane as usize).min(PANES - 1);
        let mut panes = self.panes.lock().unwrap();
        let p = &mut panes[pane_i];
        for sub in &p.subs {
            sub.urgent.store(true, Ordering::Relaxed);
            sub.urgent_notify.notify_one();
        }
        match t {
            T_CHAR => {
                self.metrics.arrived(id);
                Self::emit(p, pane, Bytes::from(format!("\x01E{id}\x02")));
            }
            T_INTERRUPT => {
                self.metrics.arrived(id);
                p.flooding = false;
                Self::emit(p, pane, Bytes::from(format!("^C\r\n$ \x01P{id}\x02")));
            }
            T_FLOOD => p.flooding = true,
            _ => {}
        }
    }

    fn subscribe(&self, panes: &[usize]) -> Arc<Sub> {
        let s = Arc::new(Sub::default());
        let mut ps = self.panes.lock().unwrap();
        for &i in panes {
            ps[i].subs.push(s.clone());
        }
        self.all_subs.lock().unwrap().push(s.clone());
        s
    }

    /// Drain a pane queue and take a snapshot atomically, so no chunk older
    /// than the snapshot survives and none newer is lost.
    fn snapshot_and_drain(&self, pane: usize, sub: &Sub) -> (u64, Vec<u8>) {
        let ps = self.panes.lock().unwrap();
        let p = &ps[pane];
        sub.drain();
        (p.offset, p.screen.iter().copied().collect())
    }

    pub async fn handle(self: Arc<Self>, conn: quinn::Connection) -> anyhow::Result<()> {
        match self.mode {
            Mode::Naive => {
                let (mut send, mut recv) = conn.accept_bi().await?;
                let sub = self.subscribe(&(0..PANES).collect::<Vec<_>>());
                let srv = self.clone();
                tokio::spawn(async move {
                    while let Ok(Some(f)) = read_frame(&mut recv).await {
                        srv.on_input(f.t, f.pane, f.a);
                    }
                });
                loop {
                    sub.wait_nonempty().await;
                    let (chunks, _, _) = sub.drain();
                    for (pane, off, data) in chunks {
                        send.write_all(&frame(T_DATA, pane, off, &data)).await?;
                    }
                }
            }
            Mode::Streams | Mode::Baud => {
                // Scrollback reads (block.scrollback) on a bidirectional
                // stream, like the control plane on QUIC: one answer per read.
                let c = conn.clone();
                tokio::spawn(async move {
                    while let Ok((mut send, mut recv)) = c.accept_bi().await {
                        tokio::spawn(async move {
                            while let Ok(Some(f)) = read_frame(&mut recv).await {
                                if f.t != T_HISTORY_READ {
                                    continue;
                                }
                                let lines = vec![b'.'; f.a as usize];
                                if send
                                    .write_all(&frame(T_HISTORY, 1, 0, &lines))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        });
                    }
                });
                let mut input = conn.accept_uni().await?;
                let flows: Arc<Vec<Flow>> = Arc::new((0..PANES).map(|_| Flow::default()).collect());
                for pane in 0..PANES {
                    let sub = self.subscribe(&[pane]);
                    let mut send = conn.open_uni().await?;
                    let srv = self.clone();
                    let flows = flows.clone();
                    tokio::spawn(async move {
                        let r = if srv.mode == Mode::Streams {
                            streams_writer(pane, &sub, &mut send).await
                        } else {
                            srv.baud_writer(pane, &sub, &flows[pane], &mut send).await
                        };
                        let _ = r;
                    });
                }
                while let Some(f) = read_frame(&mut input).await? {
                    if f.t == T_ACK {
                        flows[(f.pane as usize).min(PANES - 1)].on_ack(f.a);
                    } else {
                        self.on_input(f.t, f.pane, f.a);
                    }
                }
                Ok(())
            }
        }
    }

    async fn baud_writer(
        &self,
        pane: usize,
        sub: &Sub,
        flow: &Flow,
        send: &mut quinn::SendStream,
    ) -> anyhow::Result<()> {
        // Announce the stream so the client can accept it before any output.
        let hello = frame(T_HELLO, pane as u8, 0, &[]);
        send.write_all(&hello).await?;
        let mut wire_sent = hello.len() as u64;
        let mut last_send = Instant::now() - FRAME;
        // Delay-based window (LEDBAT/Vegas-like, at the application layer so
        // it works the same over QUIC, WebSocket or an SSH pipe): grow while
        // the window is the bottleneck and RTT stays near its minimum; shrink
        // when RTT shows a standing queue in the network.
        let mut cap: u64 = 32 * 1024;
        let mut slow_start = true;
        let mut min_rtt = Duration::from_secs(10);
        let mut last_adjust = Instant::now();
        let mut limited = false;
        // (wire end offset, send time) for each frame, to time app-level acks.
        // This RTT includes the QUIC send buffer and congestion-control wait,
        // which the transport's own RTT does not see.
        let mut pending: VecDeque<(u64, Instant)> = VecDeque::new();
        let mut rtt = Duration::from_millis(100);
        let attach = self.attach_bytes.load(Ordering::Relaxed);
        if pane == 1 && attach > 0 {
            let off = self.panes.lock().unwrap()[pane].offset;
            let f = frame(T_SNAPSHOT, pane as u8, off, &vec![b'.'; attach]);
            send.write_all(&f).await?;
            wire_sent += f.len() as u64;
            last_send = Instant::now();
            pending.push_back((wire_sent, last_send));
        }
        loop {
            sub.set_limit((2 * cap as usize).max(4 * snap_bytes()));
            sub.wait_nonempty().await;
            // Coalesce: at most one send per frame interval.
            let since = last_send.elapsed();
            if since < FRAME && !sub.urgent.swap(false, Ordering::Relaxed) {
                tokio::select! {
                    _ = tokio::time::sleep(FRAME - since) => {}
                    _ = sub.urgent_notify.notified() => {}
                }
                sub.urgent.store(false, Ordering::Relaxed);
            }
            loop {
                let acked = flow.acked.load(Ordering::Relaxed);
                while pending.front().is_some_and(|(end, _)| *end <= acked) {
                    rtt = pending.pop_front().unwrap().1.elapsed();
                    min_rtt = min_rtt.min(rtt);
                }
                // An old unacked frame is a queue too, even before its ack arrives.
                if let Some((_, t)) = pending.front() {
                    rtt = rtt.max(t.elapsed());
                }
                if last_adjust.elapsed() >= rtt.max(FRAME) {
                    if rtt > min_rtt + QUEUE_TARGET {
                        cap = (cap * 3 / 4).max(16 * 1024);
                        slow_start = false;
                    } else if limited {
                        let grow = if slow_start { cap } else { cap / 8 };
                        cap = (cap + grow).min(16 << 20);
                    }
                    limited = false;
                    last_adjust = Instant::now();
                    sub.set_limit((2 * cap as usize).max(4 * snap_bytes()));
                }
                let inflight = wire_sent.saturating_sub(flow.acked.load(Ordering::Relaxed));
                if inflight < cap {
                    let (queued, _) = sub.peek();
                    if inflight + queued as u64 >= cap {
                        limited = true;
                    }
                    break;
                }
                limited = true;
                tokio::select! {
                    _ = flow.ack_notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
            let lag_limit = (2 * cap as usize).max(4 * snap_bytes());
            let (queued, ovf) = sub.peek();
            let mut snap = ovf || queued > lag_limit;
            let mut data = None;
            if !snap {
                let (chunks, n, ovf) = sub.drain();
                if ovf {
                    snap = true;
                } else if !chunks.is_empty() {
                    let off = chunks[0].1;
                    let mut buf = Vec::with_capacity(n);
                    for (_, _, d) in &chunks {
                        buf.extend_from_slice(d);
                    }
                    data = Some(frame(T_DATA, pane as u8, off, &buf));
                }
            }
            let f = if snap {
                limited = true;
                // Snapshot-on-lag: skip the backlog, send the current screen.
                let (off, screen) = self.snapshot_and_drain(pane, sub);
                self.snapshots.fetch_add(1, Ordering::Relaxed);
                frame(T_SNAPSHOT, pane as u8, off, &screen)
            } else if let Some(d) = data {
                d
            } else {
                continue;
            };
            send.write_all(&f).await?;
            wire_sent += f.len() as u64;
            last_send = Instant::now();
            pending.push_back((wire_sent, last_send));
        }
    }
}

/// Standing network queue the baud writer tolerates above min RTT.
const QUEUE_TARGET: Duration = Duration::from_millis(50);

async fn streams_writer(
    pane: usize,
    sub: &Sub,
    send: &mut quinn::SendStream,
) -> anyhow::Result<()> {
    send.write_all(&frame(T_HELLO, pane as u8, 0, &[])).await?;
    loop {
        sub.wait_nonempty().await;
        let (chunks, _, _) = sub.drain();
        for (p, off, data) in chunks {
            send.write_all(&frame(T_DATA, p, off, &data)).await?;
        }
    }
}

/// Per-pane ack state for the baud mode.
#[derive(Default)]
pub struct Flow {
    acked: AtomicU64,
    ack_notify: Notify,
}

impl Flow {
    fn on_ack(&self, total: u64) {
        self.acked.fetch_max(total, Ordering::Relaxed);
        self.ack_notify.notify_one();
    }
}
