//! Byte-stream links: a proxy between a client and a server's Unix socket
//! that carries the bytes as a TCP connection over a [`Link`] would, so a
//! server that speaks a single ordered stream (Baud's local socket, the SSH
//! bridge, WebSocket) can be tested on a slow link without root.
//!
//! The bytes are cut into segments of [`SEGMENT`] bytes, and each one is
//! paced at the link's rate, then delayed by its one-way delay and jitter;
//! segments are never reordered. Where the UDP proxy drops a packet, a
//! stream can't lose bytes, so:
//!
//! - **Loss** delays the segment by a retransmission ([`retransmit_delay`]),
//!   and everything behind it waits (head-of-line blocking), as TCP would.
//! - **A full bottleneck buffer** stops the proxy reading from the sender,
//!   so the sender's socket fills and its writes block, as a TCP sender's do
//!   when its congestion window fills the buffer. The link never queues more
//!   than its `queue_ms` at its rate.
//!
//! What this leaves out: TCP's congestion window (the sender fills the
//! buffer as fast as the proxy reads, as Cubic does on a bloated buffer) and
//! the bandwidth retransmissions take.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use crate::{Link, LinkStats, Profile, Rng};

/// Bytes per segment: TCP's usual maximum segment size on Ethernet.
pub const SEGMENT: usize = 1448;

/// The most the proxy reads from a sender at once.
const READ_MAX: usize = 64 * 1024;

/// How much later than its due time a lost segment arrives on `p`: one
/// round trip, and at least 200 ms, Linux's least retransmission timeout.
pub fn retransmit_delay(p: &Profile) -> Duration {
    let rtt = Duration::from_secs_f64((p.up.delay_ms + p.down.delay_ms) / 1000.0);
    rtt.max(Duration::from_millis(200))
}

/// One direction of a byte-stream link. In [`LinkStats`], `packets` counts
/// segments, `dropped_loss` the segments retransmitted, and `dropped_queue`
/// stays 0: a stream doesn't drop.
pub(crate) struct StreamShaper {
    link: Link,
    retransmit: Duration,
    /// When the bottleneck has sent everything admitted so far.
    free_at: Instant,
    last_deliver: Instant,
    rng: Rng,
    stats: Arc<Mutex<LinkStats>>,
}

impl StreamShaper {
    pub(crate) fn new(
        link: Link,
        retransmit: Duration,
        seed: u64,
        stats: Arc<Mutex<LinkStats>>,
    ) -> Self {
        let now = Instant::now();
        Self {
            link,
            retransmit,
            free_at: now,
            last_deliver: now,
            rng: Rng::new(seed),
            stats,
        }
    }

    fn rate(&self) -> Option<f64> {
        (self.link.bw_mbps > 0.0).then_some(self.link.bw_mbps * 1e6 / 8.0)
    }

    /// How many bytes the bottleneck buffer takes at `now`: at least a
    /// segment when it is empty, none when it is full.
    pub(crate) fn room(&self, now: Instant) -> usize {
        let Some(rate) = self.rate() else {
            return READ_MAX;
        };
        let queued = self.free_at.saturating_duration_since(now).as_secs_f64();
        let free = self.link.queue_ms / 1000.0 - queued;
        let room = (free.max(0.0) * rate) as usize;
        if queued == 0.0 {
            room.max(SEGMENT)
        } else {
            room
        }
        .min(READ_MAX)
    }

    /// When the buffer will have room for a segment again.
    pub(crate) fn room_at(&self) -> Instant {
        let Some(rate) = self.rate() else {
            return Instant::now();
        };
        let queue = Duration::from_secs_f64(self.link.queue_ms / 1000.0);
        let segment = Duration::from_secs_f64(SEGMENT as f64 / rate);
        // Never past `free_at`: an empty buffer takes a segment.
        self.free_at
            .checked_sub(queue.saturating_sub(segment))
            .unwrap_or(self.free_at)
    }

    /// Sends one segment of `len` bytes at `now`; returns when it arrives.
    pub(crate) fn admit(&mut self, len: usize, now: Instant) -> Instant {
        let mut stats = self.stats.lock().unwrap();
        stats.packets += 1;
        stats.bytes += len as u64;
        self.free_at = match self.rate() {
            Some(rate) => self.free_at.max(now) + Duration::from_secs_f64(len as f64 / rate),
            None => now,
        };
        let jitter = self.rng.f() * self.link.jitter_ms;
        let mut at = self.free_at + Duration::from_secs_f64((self.link.delay_ms + jitter) / 1000.0);
        if self.rng.f() < self.link.loss {
            stats.dropped_loss += 1;
            at += self.retransmit;
        }
        // In order: a segment behind a retransmitted one waits for it.
        at = at.max(self.last_deliver);
        self.last_deliver = at;
        at
    }
}

/// A proxy on a Unix socket in front of a server's Unix socket. Every
/// connection to [`path`](Self::path) gets its own connection to the server,
/// carried over the profile's link. Stops, and removes its socket, on drop.
pub struct StreamProxy {
    pub path: PathBuf,
    /// Client to server, summed over connections.
    pub up: Arc<Mutex<LinkStats>>,
    /// Server to client, summed over connections.
    pub down: Arc<Mutex<LinkStats>>,
    task: JoinHandle<()>,
}

impl Drop for StreamProxy {
    fn drop(&mut self) {
        // Its connections' tasks are in the accept task's JoinSet, which
        // aborts them as it drops.
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Listens on `path` and carries each connection to `server` over `p`.
/// `seed` fixes the jitter and loss patterns (each connection gets its own).
pub async fn spawn_stream_proxy(
    path: &Path,
    server: &Path,
    p: Profile,
    seed: u64,
) -> anyhow::Result<StreamProxy> {
    let listener = UnixListener::bind(path)?;
    let up = Arc::new(Mutex::new(LinkStats::default()));
    let down = Arc::new(Mutex::new(LinkStats::default()));
    let retransmit = retransmit_delay(&p);
    let task = tokio::spawn({
        let server = server.to_owned();
        let (up, down) = (up.clone(), down.clone());
        async move {
            let mut conns = JoinSet::new();
            let mut n = 0u64;
            while let Ok((client, _)) = listener.accept().await {
                let Ok(upstream) = UnixStream::connect(&server).await else {
                    continue;
                };
                n += 1;
                let seed = seed.wrapping_add(n.wrapping_mul(0x9E37_79B9));
                let (client_rx, client_tx) = client.into_split();
                let (server_rx, server_tx) = upstream.into_split();
                let up = StreamShaper::new(p.up, retransmit, seed, up.clone());
                let down = StreamShaper::new(p.down, retransmit, seed ^ 0xABCDEF, down.clone());
                conns.spawn(pump(client_rx, server_tx, up));
                conns.spawn(pump(server_rx, client_tx, down));
            }
        }
    });
    Ok(StreamProxy {
        path: path.to_owned(),
        up,
        down,
        task,
    })
}

/// Carries `from`'s bytes to `to` through `shaper`, until `from` ends; then
/// ends `to`'s writing half once everything read has arrived. Reading and
/// delivering run in this one task, so aborting it stops both.
async fn pump(
    mut from: impl AsyncReadExt + Unpin,
    mut to: impl AsyncWriteExt + Unpin,
    mut shaper: StreamShaper,
) {
    let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let deliver = async move {
        while let Some((at, data)) = rx.recv().await {
            tokio::time::sleep_until(at).await;
            if to.write_all(&data).await.is_err() {
                return;
            }
        }
        let _ = to.shutdown().await;
    };
    let read = async move {
        let mut buf = vec![0u8; READ_MAX];
        loop {
            let room = shaper.room(Instant::now());
            if room == 0 {
                tokio::time::sleep_until(shaper.room_at()).await;
                continue;
            }
            let n = match from.read(&mut buf[..room]).await {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            // Segments due at the same time (a link with no rate cap or
            // jitter) go as one write, so a fast link costs the proxy little.
            let now = Instant::now();
            let mut run: Option<(Instant, Vec<u8>)> = None;
            for segment in buf[..n].chunks(SEGMENT) {
                let at = shaper.admit(segment.len(), now);
                match &mut run {
                    Some((due, data)) if *due == at => data.extend_from_slice(segment),
                    _ => {
                        if let Some(done) = run.replace((at, segment.to_vec()))
                            && tx.send(done).is_err()
                        {
                            return;
                        }
                    }
                }
            }
            if let Some(done) = run
                && tx.send(done).is_err()
            {
                return;
            }
        }
        // Dropping `tx` here lets `deliver` finish what is queued.
    };
    tokio::join!(read, deliver);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(delay_ms: f64, loss: f64, bw_mbps: f64, queue_ms: f64) -> Link {
        Link {
            delay_ms,
            jitter_ms: 0.0,
            loss,
            bw_mbps,
            queue_ms,
        }
    }

    fn shaper(l: Link, retransmit_ms: u64) -> (StreamShaper, Arc<Mutex<LinkStats>>) {
        let stats = Arc::new(Mutex::new(LinkStats::default()));
        let s = StreamShaper::new(l, Duration::from_millis(retransmit_ms), 3, stats.clone());
        (s, stats)
    }

    fn ms(d: Duration) -> f64 {
        d.as_secs_f64() * 1000.0
    }

    #[tokio::test]
    async fn segments_are_paced_at_the_rate_and_delayed() {
        // A 1448-byte segment takes 11.584 ms at 1 Mbit/s.
        let (mut s, _) = shaper(link(50.0, 0.0, 1.0, 500.0), 200);
        let now = Instant::now();
        let first = s.admit(SEGMENT, now);
        let tenth = (1..10).map(|_| s.admit(SEGMENT, now)).last().unwrap();
        assert!((ms(first - now) - 61.584).abs() < 0.1, "{first:?}");
        assert!((ms(tenth - first) - 9.0 * 11.584).abs() < 0.1);
    }

    #[tokio::test]
    async fn a_full_buffer_takes_nothing_until_it_drains() {
        // 100 ms at 1 Mbit/s is 12,500 bytes.
        let (mut s, _) = shaper(link(0.0, 0.0, 1.0, 100.0), 200);
        let now = Instant::now();
        assert_eq!(s.room(now), 12_500);
        while s.room(now) > 0 {
            s.admit(SEGMENT, now);
        }
        // Full: under one segment past the buffer.
        let queued = ms(s.free_at - now);
        assert!(
            (100.0..100.0 + 11.6).contains(&queued),
            "{queued} ms queued"
        );
        let again = s.room_at();
        assert!(s.room(again) >= SEGMENT, "room at {again:?}");
    }

    #[tokio::test]
    async fn a_buffer_shorter_than_a_segment_takes_one_as_soon_as_it_empties() {
        let (mut s, _) = shaper(link(0.0, 0.0, 1.0, 0.0), 200);
        let now = Instant::now();
        assert_eq!(s.room(now), SEGMENT);
        s.admit(SEGMENT, now);
        assert_eq!(s.room(now), 0);
        assert_eq!(s.room_at(), s.free_at, "not a segment later");
        assert_eq!(s.room(s.room_at()), SEGMENT);
    }

    #[tokio::test]
    async fn a_lost_segment_holds_up_the_ones_behind_it() {
        let (mut s, stats) = shaper(link(10.0, 1.0, 0.0, 0.0), 200);
        let now = Instant::now();
        let lost = s.admit(100, now);
        assert!((ms(lost - now) - 210.0).abs() < 0.1);
        s.link.loss = 0.0;
        let next = s.admit(100, now + Duration::from_millis(1));
        assert_eq!(next, lost, "in order, behind the retransmission");
        assert_eq!(stats.lock().unwrap().dropped_loss, 1);
    }

    #[test]
    fn retransmission_takes_a_round_trip_but_at_least_200_ms() {
        let ps = crate::profiles();
        let p = |n| *ps.iter().find(|p| p.name == n).unwrap();
        assert_eq!(retransmit_delay(&p("lan")), Duration::from_millis(200));
        assert_eq!(retransmit_delay(&p("3g")), Duration::from_millis(200));
        let slow = Profile {
            name: "slow",
            up: link(150.0, 0.0, 0.0, 0.0),
            down: link(150.0, 0.0, 0.0, 0.0),
        };
        assert_eq!(retransmit_delay(&slow), Duration::from_millis(300));
    }

    #[tokio::test]
    async fn the_proxy_carries_both_ways_with_the_delay() {
        let dir = std::env::temp_dir().join(format!("baud-netsim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let server_path = dir.join("server.sock");
        let _ = std::fs::remove_file(&server_path);
        let server = UnixListener::bind(&server_path).unwrap();
        tokio::spawn(async move {
            let (mut s, _) = server.accept().await.unwrap();
            let mut buf = [0u8; 64];
            while let Ok(n) = s.read(&mut buf).await {
                if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });
        let p = Profile {
            name: "t",
            up: link(20.0, 0.0, 0.0, 0.0),
            down: link(20.0, 0.0, 0.0, 0.0),
        };
        let proxy_path = dir.join("proxy.sock");
        let _ = std::fs::remove_file(&proxy_path);
        let proxy = spawn_stream_proxy(&proxy_path, &server_path, p, 1)
            .await
            .unwrap();
        let mut c = UnixStream::connect(&proxy.path).await.unwrap();
        let t = Instant::now();
        c.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        c.read_exact(&mut buf).await.unwrap();
        let rtt = t.elapsed();
        assert_eq!(&buf, b"ping");
        assert!(
            rtt >= Duration::from_millis(40) && rtt < Duration::from_millis(80),
            "rtt {rtt:?}"
        );
        drop(proxy);
        assert!(!proxy_path.exists(), "the proxy removes its socket");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
