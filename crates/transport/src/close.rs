//! Closing a connection: the codes, and a close that always gets out.
//!
//! The codes are the QUIC application error codes a Baud server closes a
//! connection with. The client reads them from
//! `quinn::ConnectionError::ApplicationClosed`.
//!
//! quinn-proto 0.11 holds CONNECTION_CLOSE back like stream data while
//! there is stream data left to send and the congestion window is full.
//! Closed, a connection reads no more acks, so the window never opens: the
//! close is never sent, and a peer that waits quietly finds out only when
//! its idle timeout runs out, 30 seconds later (quinn issue 2785, fixed on
//! its main branch but in no 0.11 release so far). [`connection`] gets around it with a
//! congestion controller that stops limiting once the connection closes,
//! which [`transport_config`](crate::transport_config) puts in place. Both
//! can go, for quinn's own, once a release has the fix.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use quinn::congestion::{Controller, ControllerFactory, ControllerMetrics, CubicConfig};
use quinn_proto::RttEstimator;

/// The connection is done (either side).
pub const NORMAL: u32 = 0;
/// The device's key isn't trusted: a resumed session of a device that
/// was revoked meanwhile, refused before any request.
pub const UNAUTHORIZED: u32 = 1;
/// The device was revoked, or its scope changed, while connected.
pub const REVOKED: u32 = 2;
/// The server is shutting down.
pub const SHUTDOWN: u32 = 3;

/// Closes `connection` with one of the codes above. What it hasn't sent yet
/// is thrown away, as with [`quinn::Connection::close`], but the close
/// itself goes out even if the congestion window is full.
pub fn connection(connection: &quinn::Connection, code: u32, reason: &[u8]) {
    if let Some(c) = connection
        .congestion_state()
        .into_any()
        .downcast_ref::<Closable>()
    {
        c.closing.store(true, Ordering::Relaxed);
    }
    connection.close(code.into(), reason);
}

/// quinn's default congestion control, made [`Closable`].
#[derive(Default)]
pub(crate) struct ClosableConfig(Arc<CubicConfig>);

impl ControllerFactory for ClosableConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Closable {
            inner: Arc::clone(&self.0).build(now, current_mtu),
            closing: Arc::default(),
        })
    }
}

/// A congestion controller whose window has no limit once `closing` is set.
/// Its copies share `closing`: quinn hands out copies only.
struct Closable {
    inner: Box<dyn Controller>,
    closing: Arc<AtomicBool>,
}

impl Controller for Closable {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.inner.on_sent(now, bytes, last_packet_number);
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.inner.on_ack(now, sent, bytes, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.inner
            .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.inner
            .on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.inner.on_mtu_update(new_mtu);
    }

    fn window(&self) -> u64 {
        if self.closing.load(Ordering::Relaxed) {
            // quinn doesn't pace a window this large either.
            u64::MAX
        } else {
            self.inner.window()
        }
    }

    fn metrics(&self) -> ControllerMetrics {
        self.inner.metrics()
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self {
            inner: self.inner.clone_box(),
            closing: Arc::clone(&self.closing),
        })
    }

    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Duration;

    use baud_auth::{KeyAlgorithm, PublicKey, SigningKey};
    use tokio::net::UdpSocket;
    use tokio::sync::{mpsc, watch};
    use tokio::time::timeout;

    use super::*;
    use crate::{
        DeviceLookup, KeySigner, SERVER_NAME, client_config, quic_client_crypto,
        quic_server_crypto, server_config, transport_config,
    };

    #[derive(Debug)]
    struct Anybody;

    impl DeviceLookup for Anybody {
        fn is_authorized(&self, _: &PublicKey) -> bool {
            true
        }
    }

    fn signer() -> Arc<dyn KeySigner> {
        Arc::new(SigningKey::generate(KeyAlgorithm::Ed25519).unwrap())
    }

    /// Passes packets between one client and `server`, but keeps the
    /// server's back while `held` is true, and tells `kept` of each.
    async fn relay(
        front: UdpSocket,
        server: SocketAddr,
        mut held: watch::Receiver<bool>,
        kept: mpsc::UnboundedSender<()>,
    ) {
        let back = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut client = None;
        let mut queue: Vec<Vec<u8>> = Vec::new();
        let (mut up, mut down) = (vec![0; 65536], vec![0; 65536]);
        loop {
            tokio::select! {
                r = held.changed() => {
                    if r.is_err() { return }
                    if !*held.borrow_and_update() {
                        for d in queue.drain(..) {
                            let _ = front.send_to(&d, client.unwrap()).await;
                        }
                    }
                }
                r = front.recv_from(&mut up) => {
                    let (n, from) = r.unwrap();
                    client = Some(from);
                    let _ = back.send_to(&up[..n], server).await;
                }
                r = back.recv_from(&mut down) => {
                    let (n, _) = r.unwrap();
                    if *held.borrow() {
                        queue.push(down[..n].to_vec());
                        let _ = kept.send(());
                    } else {
                        let _ = front.send_to(&down[..n], client.unwrap()).await;
                    }
                }
            }
        }
    }

    /// A server with more to send than its congestion window takes closes
    /// the connection, and the client hears so at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_gets_out_of_a_full_congestion_window() {
        let host = signer();
        let pin = host.public_key().clone();
        let tls = server_config(host, Arc::new(Anybody)).unwrap();
        let mut config =
            quinn::ServerConfig::with_crypto(Arc::new(quic_server_crypto(tls).unwrap()));
        config.transport_config(Arc::new(transport_config()));
        let server = quinn::Endpoint::server(config, (Ipv4Addr::LOCALHOST, 0).into()).unwrap();

        let front = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = front.local_addr().unwrap();
        let (hold, held) = watch::channel(false);
        let (kept_tx, mut kept) = mpsc::unbounded_channel();
        tokio::spawn(relay(front, server.local_addr().unwrap(), held, kept_tx));

        let tls = client_config(signer(), vec![pin]).unwrap();
        let mut config = quinn::ClientConfig::new(Arc::new(quic_client_crypto(tls).unwrap()));
        config.transport_config(Arc::new(transport_config()));
        let client = quinn::Endpoint::client((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let (there, here) = tokio::join!(
            async {
                client
                    .connect_with(config, addr, SERVER_NAME)
                    .unwrap()
                    .await
            },
            async { server.accept().await.unwrap().await },
        );
        let (there, here) = (there.unwrap(), here.unwrap());

        // Nothing is acked, so the window fills up.
        hold.send_replace(true);
        let mut send = here.open_uni().await.unwrap();
        send.write_all(&vec![0; 512 * 1024]).await.unwrap();
        kept.recv().await.unwrap();
        while timeout(Duration::from_millis(50), kept.recv())
            .await
            .is_ok()
        {}
        connection(&here, REVOKED, b"");
        hold.send_replace(false);

        let ended = timeout(Duration::from_secs(5), there.closed())
            .await
            .expect("the client never hears of the close");
        assert!(
            matches!(&ended, quinn::ConnectionError::ApplicationClosed(c) if c.error_code == REVOKED.into()),
            "{ended}"
        );
    }
}
