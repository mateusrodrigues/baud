//! In-process UDP network simulator: a per-client proxy between a QUIC client
//! and the server that applies one-way delay, jitter, random loss, a bandwidth
//! cap and a drop-tail bottleneck queue, independently in each direction.
//! Runs in user space, so it works in CI without root or `tc netem`.
//!
//! [`stream`] does the same for a byte stream on a Unix socket.
//!
//! `examples/sync_bench` uses it to compare sync-protocol designs; run
//! `cargo run --release --example sync_bench -- --gate` for the CI gate.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

#[cfg(unix)]
pub mod stream;
#[cfg(unix)]
pub use stream::{StreamProxy, spawn_stream_proxy};

#[derive(Clone, Copy, Debug)]
pub struct Link {
    /// One-way propagation delay.
    pub delay_ms: f64,
    /// Extra uniform delay in [0, jitter_ms]; packets are never reordered.
    pub jitter_ms: f64,
    /// Random loss probability per packet.
    pub loss: f64,
    /// Bottleneck rate; 0 means unlimited.
    pub bw_mbps: f64,
    /// Bottleneck buffer, expressed as time at the link rate (bufferbloat).
    pub queue_ms: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Profile {
    pub name: &'static str,
    pub up: Link,
    pub down: Link,
}

pub fn profiles() -> Vec<Profile> {
    let l = |delay_ms, jitter_ms, loss, bw_mbps, queue_ms| Link {
        delay_ms,
        jitter_ms,
        loss,
        bw_mbps,
        queue_ms,
    };
    vec![
        Profile {
            name: "lan",
            up: l(0.5, 0.0, 0.0, 0.0, 0.0),
            down: l(0.5, 0.0, 0.0, 0.0, 0.0),
        },
        Profile {
            name: "wifi",
            up: l(5.0, 3.0, 0.005, 50.0, 100.0),
            down: l(5.0, 3.0, 0.005, 50.0, 100.0),
        },
        Profile {
            name: "lte",
            up: l(25.0, 10.0, 0.01, 5.0, 200.0),
            down: l(25.0, 10.0, 0.01, 10.0, 200.0),
        },
        Profile {
            name: "3g",
            up: l(75.0, 25.0, 0.02, 0.5, 500.0),
            down: l(75.0, 25.0, 0.02, 1.0, 500.0),
        },
        Profile {
            name: "lossy",
            up: l(40.0, 10.0, 0.10, 5.0, 200.0),
            down: l(40.0, 10.0, 0.10, 5.0, 200.0),
        },
    ]
}

pub struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1)
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    pub fn f(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct LinkStats {
    pub packets: u64,
    pub bytes: u64,
    pub dropped_loss: u64,
    pub dropped_queue: u64,
}

struct Shaper {
    link: Link,
    free_at: Instant,
    last_deliver: Instant,
    rng: Rng,
    stats: Arc<Mutex<LinkStats>>,
}

impl Shaper {
    fn admit(&mut self, len: usize) -> Option<Instant> {
        let now = Instant::now();
        let mut st = self.stats.lock().unwrap();
        if self.rng.f() < self.link.loss {
            st.dropped_loss += 1;
            return None;
        }
        if self.link.bw_mbps > 0.0 {
            let start = self.free_at.max(now);
            if (start - now).as_secs_f64() * 1000.0 > self.link.queue_ms {
                st.dropped_queue += 1;
                return None;
            }
            let tx = Duration::from_secs_f64(len as f64 * 8.0 / (self.link.bw_mbps * 1e6));
            self.free_at = start + tx;
        } else {
            self.free_at = now;
        }
        st.packets += 1;
        st.bytes += len as u64;
        let jitter = self.rng.f() * self.link.jitter_ms;
        let mut at = self.free_at + Duration::from_secs_f64((self.link.delay_ms + jitter) / 1000.0);
        if at < self.last_deliver {
            at = self.last_deliver;
        }
        self.last_deliver = at;
        Some(at)
    }
}

pub struct Proxy {
    pub addr: SocketAddr,
    pub up: Arc<Mutex<LinkStats>>,
    pub down: Arc<Mutex<LinkStats>>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

fn shaper(link: Link, seed: u64) -> (Shaper, Arc<Mutex<LinkStats>>) {
    let stats = Arc::new(Mutex::new(LinkStats::default()));
    let now = Instant::now();
    (
        Shaper {
            link,
            free_at: now,
            last_deliver: now,
            rng: Rng::new(seed),
            stats: stats.clone(),
        },
        stats,
    )
}

pub async fn spawn_proxy(server: SocketAddr, p: Profile, seed: u64) -> anyhow::Result<Proxy> {
    let a = Arc::new(UdpSocket::bind("127.0.0.1:0").await?); // client-facing
    let b = Arc::new(UdpSocket::bind("127.0.0.1:0").await?); // server-facing
    b.connect(server).await?;
    let addr = a.local_addr()?;
    let client: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let (mut up_sh, up_stats) = shaper(p.up, seed);
    let (mut down_sh, down_stats) = shaper(p.down, seed ^ 0xABCDEF);
    let (up_tx, mut up_rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let (down_tx, mut down_rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let mut tasks = Vec::new();

    // client -> proxy -> shaper
    {
        let a = a.clone();
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                let Ok((n, from)) = a.recv_from(&mut buf).await else {
                    continue;
                };
                *client.lock().unwrap() = Some(from);
                if let Some(at) = up_sh.admit(n) {
                    let _ = up_tx.send((at, buf[..n].to_vec()));
                }
            }
        }));
    }
    // shaper -> server
    {
        let b = b.clone();
        tasks.push(tokio::spawn(async move {
            while let Some((at, pkt)) = up_rx.recv().await {
                tokio::time::sleep_until(at).await;
                let _ = b.send(&pkt).await;
            }
        }));
    }
    // server -> proxy -> shaper
    {
        let b = b.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                let Ok(n) = b.recv(&mut buf).await else {
                    continue;
                };
                if let Some(at) = down_sh.admit(n) {
                    let _ = down_tx.send((at, buf[..n].to_vec()));
                }
            }
        }));
    }
    // shaper -> client
    {
        let a = a.clone();
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            while let Some((at, pkt)) = down_rx.recv().await {
                tokio::time::sleep_until(at).await;
                let to = *client.lock().unwrap();
                if let Some(to) = to {
                    let _ = a.send_to(&pkt, to).await;
                }
            }
        }));
    }
    Ok(Proxy {
        addr,
        up: up_stats,
        down: down_stats,
        tasks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn echo_server() -> SocketAddr {
        let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = s.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, from)) = s.recv_from(&mut buf).await {
                let _ = s.send_to(&buf[..n], from).await;
            }
        });
        addr
    }

    fn link(delay_ms: f64, loss: f64, bw_mbps: f64, queue_ms: f64) -> Link {
        Link {
            delay_ms,
            jitter_ms: 0.0,
            loss,
            bw_mbps,
            queue_ms,
        }
    }

    #[tokio::test]
    async fn adds_round_trip_delay() {
        let p = Profile {
            name: "t",
            up: link(20.0, 0.0, 0.0, 0.0),
            down: link(20.0, 0.0, 0.0, 0.0),
        };
        let proxy = spawn_proxy(echo_server().await, p, 1).await.unwrap();
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut buf = [0u8; 16];
        let t = Instant::now();
        c.send_to(b"ping", proxy.addr).await.unwrap();
        c.recv_from(&mut buf).await.unwrap();
        let rtt = t.elapsed();
        assert!(
            rtt >= Duration::from_millis(40) && rtt < Duration::from_millis(80),
            "rtt {rtt:?}"
        );
    }

    #[test]
    fn loss_rate_matches_setting() {
        let (mut sh, stats) = shaper(link(0.0, 0.1, 0.0, 0.0), 42);
        for _ in 0..20_000 {
            sh.admit(100);
        }
        let s = *stats.lock().unwrap();
        let rate = s.dropped_loss as f64 / 20_000.0;
        assert!((0.09..0.11).contains(&rate), "loss {rate}");
    }

    #[tokio::test]
    async fn bandwidth_cap_paces_and_tail_drops() {
        // 1 Mbit/s with a 100 ms buffer holds about 12.5 KB.
        let (mut sh, stats) = shaper(link(0.0, 0.0, 1.0, 100.0), 7);
        let mut last = None;
        for _ in 0..100 {
            if let Some(at) = sh.admit(1250) {
                last = Some(at);
            }
        }
        let s = *stats.lock().unwrap();
        assert!((9..=12).contains(&s.packets), "admitted {}", s.packets);
        assert_eq!(s.packets + s.dropped_queue, 100);
        // Each 1250-byte packet takes 10 ms at 1 Mbit/s.
        let span = last.unwrap() - Instant::now();
        assert!(span >= Duration::from_millis(80), "span {span:?}");
    }
}
