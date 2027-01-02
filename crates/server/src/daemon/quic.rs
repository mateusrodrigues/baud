//! The QUIC listener: mutual TLS 1.3 with pinned device keys, then the same
//! control and data plane as the local socket.
//!
//! quinn runs on a small Tokio runtime of its own (threads `baud-quic`).
//! Each connection goes through these steps, and is dropped at the first
//! that fails:
//!
//! 1. The TLS handshake. The verifier (`baud_transport::DeviceVerifier`)
//!    refuses every key authorized_devices doesn't list, so an unknown key
//!    never gets past the handshake code. A failed handshake is logged with
//!    the remote address and the error, which names the key's fingerprint
//!    when one was presented.
//! 2. The re-check, on every connection, before anything the client sent
//!    is read. A resumed session skipped the verifier, so the key its
//!    ticket restored is looked up again as soon as the ClientHello is in;
//!    a new session's once the handshake has succeeded. The connection is
//!    registered for revocation first and checked after, so a reload can't
//!    slip in between. A refused resumed session is closed once its
//!    handshake is over, so the client gets the close code (a close during
//!    the handshake carries none), or after 10 seconds if it isn't over by
//!    then; nothing it sent is read meanwhile.
//! 3. The control stream: the first bidirectional stream the client opens.
//!    A resumed connection may open it in 0-RTT early data, with a resync
//!    request (see below): then it is served from here on before the
//!    handshake has completed.
//! 4. A connection thread serves it with `conn::serve_on`, as the local
//!    socket's are served, with the device's [`Authority`].
//!
//! A pairing connection (ALPN `baud-pair/1`) leaves this path right after
//! its ClientHello.
//!
//! # Pairing
//!
//! While a pairing is open (`devices.pair`, [`Pairing`]), each connection
//! is accepted with a TLS config of its own that also takes
//! `baud-pair/1`, on which alone an unknown key gets through the handshake
//! (`baud_transport::pairing`). [`enroll_on`] serves such a connection: it
//! reads one `pairing.enroll` request, checks the proof it carries, adds
//! the key to authorized_devices, answers and closes. It never reaches the
//! control plane: a device that paired connects again, as any other. The
//! rest of the time the listener doesn't know `baud-pair/1`, and refuses
//! such connections in the handshake.
//!
//! # 0-RTT
//!
//! Early data is replayable, so before the handshake has completed
//! successfully the server acts on one thing only: a resync request at the
//! start of the control stream (`baud_transport::resync` defines it: the
//! handshake line, then `block.subscribe` calls that carry `resume`).
//! Everything else waits: the rest of the control stream, and the input
//! stream, which isn't even accepted until then. If the handshake fails,
//! what waited is thrown away without reaching a handler. Once it has
//! succeeded, the server can't tell what came early from what didn't
//! (quinn hides which packets bytes came in), and doesn't need to: a
//! replayed flight never completes the handshake. So a client that sent
//! more than a resync early has it handled late, never early.
//!
//! "Completed successfully" means quinn's `ZeroRttAccepted` future has
//! resolved and the connection's `close_reason()` is still `None`: on a
//! server that future also resolves when the handshake fails. Nothing here
//! looks at `RecvStream::is_0rtt()`, which only says whether the handshake
//! was still running when a stream was accepted.
//!
//! The re-check covers early data too: a revoked device that still holds a
//! ticket gets through TLS, and is refused on its ClientHello, before its
//! resync is read.
//!
//! # Streams
//!
//! As `spec/data-plane.md` sketches it: the handshake is a line on the
//! control stream, which then carries control frames both ways (or lines,
//! if the client asked for none). Input and acks come on a unidirectional
//! stream the client opens (one at a time). Each subscribed pane's output,
//! snapshots and closed frame go on a unidirectional stream the server
//! opens for that pane on its first frame, and finishes after its closed
//! frame or when the client unsubscribes. Frames are the same as on the
//! local socket and name their pane, so nothing depends on which stream a
//! frame came on. The control stream has a higher send priority than pane
//! output.
//!
//! The flow control rules don't change: each pane's window still comes
//! from app-level acks. Writes go into quinn's send buffers, which block a
//! writer only when the client's stream flow control is full; the window
//! keeps a pane well under that.
//!
//! # Not here yet
//!
//! Handshake rate limits and the idle timeout policy (#63), and the
//! WebSocket fallback (#62). quinn's defaults hold meanwhile: Cubic
//! congestion control, a 30-second idle timeout, connection migration on
//! (the device key, not the address, is the identity).

use std::collections::{HashMap, HashSet};
use std::io::{self, BufReader, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use baud_auth::authorized_devices::Label;
use baud_auth::pairing::Proof;
use baud_auth::{Entry, Fingerprint, PublicKey, SigningKey};
use baud_proto::frame::{self, Frame, FrameType, HEADER_LEN, Header, PaneHandle, ReadError};
use baud_proto::methods::client::{PairingEndedParams, PairingOutcome};
use baud_proto::pairing::{Enroll, EnrollParams, EnrollResult, MAX_LINE};
use baud_proto::{ErrorCode, ErrorObject, Id, Message, Method, Response};
use baud_transport::pairing::{self as wire, PAIR_ALPN};
use baud_transport::resync::{Scan, Scanner};
use baud_transport::rotation::Rotation;
use baud_transport::{ALPN, close, peer_key};
use rustls::server::StoresServerSessions;
use tokio::runtime::{Handle, Runtime};
use tokio::sync::{mpsc, oneshot, watch};

use super::conn::{self, Cutoff, FrameSink, FrameSource, FramesIo};
use super::core::Msg;
use super::data::{DataStats, Outbox};
use super::{Connections, StartError, admin, log};
use crate::network::devices::{Devices, Registration};
use crate::network::pairing::{Attempt, Offer, Pairing, ended};
use crate::network::{Authority, Device, NetworkConfig, NetworkStats};

/// How many client frames may wait for the connection thread.
const FRAME_QUEUE: usize = 64;

/// How long the last packets, which tell the clients that the server is
/// shutting down, get to leave this machine before the socket goes. A client
/// that misses its own waits for its idle timeout before it connects again.
const LAST_PACKETS: Duration = Duration::from_millis(100);

/// How long a finished control stream may take to reach the client before
/// the connection closes anyway.
const LINGER: Duration = Duration::from_secs(2);

/// How long a refused resumed session may take to finish its handshake
/// before it is closed anyway (without a code the client can read).
const REFUSED_HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);

/// How long a pairing connection may take from its handshake to its whole
/// request.
const PAIRING_LIMIT: Duration = Duration::from_secs(10);

/// The running listener.
pub(super) struct Network {
    runtime: Runtime,
    endpoint: quinn::Endpoint,
    devices: Arc<Devices>,
    stats: Arc<NetworkStats>,
    admin: Admin,
    reload_interval: Duration,
}

/// What the main loop changes in the running listener: the trusted
/// devices (`devices.*`), the pairing (`devices.pair`) and the host key
/// (`server.rotate_host_key`).
#[derive(Clone)]
pub(super) struct Admin {
    pub(super) devices: Arc<Devices>,
    pub(super) pairing: Arc<Pairing>,
    pub(super) pairing_lifetime: Duration,
    host: Arc<HostKey>,
    /// The listener's runtime, for a pairing's timer.
    handle: Handle,
}

struct HostKey {
    endpoint: quinn::Endpoint,
    path: PathBuf,
    current: Mutex<CurrentKey>,
}

/// The host key, and the session cache of the config that presents it: a
/// rotation starts with an empty one.
struct CurrentKey {
    key: Arc<SigningKey>,
    sessions: Arc<dyn StoresServerSessions>,
}

impl Admin {
    /// The host key new connections get.
    pub(super) fn host_key(&self) -> PublicKey {
        self.host
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .key
            .public_key()
            .clone()
    }

    /// The address the listener is bound to.
    pub(super) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.host.endpoint.local_addr()
    }

    /// Opens a pairing, which ends by itself after
    /// [`pairing_lifetime`](Self::pairing_lifetime). False if another is
    /// open.
    pub(super) fn open_pairing(&self, offer: Offer, now: Instant) -> bool {
        let expires = now + self.pairing_lifetime;
        let Some(id) = self.pairing.open(offer, expires, now) else {
            return false;
        };
        let pairing = Arc::clone(&self.pairing);
        self.handle.spawn(async move {
            tokio::time::sleep_until(expires.into()).await;
            if pairing.expire(id) {
                log(format_args!("the pairing expired: no device used its code"));
            }
        });
        true
    }

    /// While a pairing is open, the config for the next connection, which
    /// may be the device that pairs, and the host key it presents. A
    /// config is good for one connection.
    fn pairing_config(&self) -> Option<(Arc<quinn::ServerConfig>, Fingerprint)> {
        if !self.pairing.is_open(Instant::now()) {
            return None;
        }
        let (key, sessions) = {
            let current = self
                .host
                .current
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (Arc::clone(&current.key), Arc::clone(&current.sessions))
        };
        let host = key.public_key().fingerprint();
        let config = wire::server_config(key, Arc::clone(&self.devices) as _, sessions)
            .map_err(|e| format!("cannot set up TLS: {e}"))
            .and_then(quic_config);
        match config {
            Ok(config) => Some((Arc::new(config), host)),
            // The connection is served as if no pairing were open.
            Err(e) => {
                log(format_args!("cannot pair: {e}"));
                None
            }
        }
    }

    /// Replaces the host key: a new one on disk, signed by the old one,
    /// then a TLS config with it for every new connection. Open
    /// connections keep theirs, and an open pairing, whose link names the
    /// old key, ends. Returns the signed rotation, for the clients.
    pub(super) fn rotate_host_key(&self) -> Result<Rotation, String> {
        let mut current = self
            .host
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let new = crate::network::host_key::replace(&self.host.path)
            .map(Arc::new)
            .map_err(|e| format!("cannot write the new host key: {e}"))?;
        let rotation =
            Rotation::sign(&current.key, new.public_key().clone()).map_err(|e| e.to_string())?;
        let (config, sessions) = server_config(Arc::clone(&new), Arc::clone(&self.devices))?;
        self.host.endpoint.set_server_config(Some(config));
        log(format_args!(
            "host key rotated: {} replaces {}",
            new.public_key().fingerprint(),
            current.key.public_key().fingerprint()
        ));
        *current = CurrentKey { key: new, sessions };
        drop(current);
        self.pairing
            .cancel_any("the server's host key was replaced; start again");
        Ok(rotation)
    }
}

/// The QUIC server config for `host` and `devices`, and its session cache.
fn server_config(
    host: Arc<SigningKey>,
    devices: Arc<Devices>,
) -> Result<(quinn::ServerConfig, Arc<dyn StoresServerSessions>), String> {
    let tls = baud_transport::server_config(host, devices)
        .map_err(|e| format!("cannot set up TLS: {e}"))?;
    let sessions = Arc::clone(&tls.session_storage);
    Ok((quic_config(tls)?, sessions))
}

/// The QUIC side of a server config: the same whatever its TLS side.
fn quic_config(tls: rustls::ServerConfig) -> Result<quinn::ServerConfig, String> {
    let crypto =
        baud_transport::quic_server_crypto(tls).map_err(|e| format!("cannot set up QUIC: {e}"))?;
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let mut transport = baud_transport::transport_config();
    // The control stream, and one input stream at a time.
    transport.max_concurrent_bidi_streams(1u8.into());
    transport.max_concurrent_uni_streams(1u8.into());
    server.transport_config(Arc::new(transport));
    server.migration(true);
    Ok(server)
}

impl Network {
    /// Loads the host key and authorized_devices, and binds the UDP socket.
    /// Fails if any of it can't be done: the server doesn't start rather
    /// than run without the listener it was asked for.
    pub(super) fn start(config: &NetworkConfig) -> Result<Self, StartError> {
        let fail =
            |what: &str, e: &dyn std::fmt::Display| StartError::Network(format!("{what}: {e}"));
        if config.reload_interval.is_zero() {
            return Err(StartError::Network(
                "the authorized_devices reload interval can't be zero".into(),
            ));
        }
        // The trusted devices first: a listener that can't start creates
        // nothing, not even its host key.
        let stats = Arc::new(NetworkStats::default());
        let devices = Devices::open(&config.authorized_devices, Arc::clone(&stats))
            .map(Arc::new)
            .map_err(|e| {
                fail(
                    &format!(
                        "cannot load the trusted devices from {}",
                        config.authorized_devices.display()
                    ),
                    &e,
                )
            })?;
        let host = crate::network::host_key::load_or_create(&config.host_key)
            .map(Arc::new)
            .map_err(|e| fail("cannot load the host key", &e))?;
        let (server, sessions) =
            server_config(Arc::clone(&host), Arc::clone(&devices)).map_err(StartError::Network)?;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("baud-quic")
            .enable_all()
            .build()?;
        let endpoint = {
            let _guard = runtime.enter();
            quinn::Endpoint::server(server, config.bind)
                .map_err(|e| fail(&format!("cannot listen on UDP {}", config.bind), &e))?
        };
        let admin = Admin {
            devices: Arc::clone(&devices),
            pairing: Arc::default(),
            pairing_lifetime: config.pairing_lifetime,
            host: Arc::new(HostKey {
                endpoint: endpoint.clone(),
                path: config.host_key.clone(),
                current: Mutex::new(CurrentKey {
                    key: host,
                    sessions,
                }),
            }),
            handle: runtime.handle().clone(),
        };
        Ok(Self {
            runtime,
            endpoint,
            devices,
            stats,
            admin,
            reload_interval: config.reload_interval,
        })
    }

    pub(super) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    pub(super) fn admin(&self) -> Admin {
        self.admin.clone()
    }

    pub(super) fn stats(&self) -> Arc<NetworkStats> {
        Arc::clone(&self.stats)
    }

    /// Starts accepting connections and watching authorized_devices.
    pub(super) fn serve(&self, tx: Sender<Msg>, conns: Connections, data: Arc<DataStats>) {
        let ctx = Arc::new(Ctx {
            handle: self.runtime.handle().clone(),
            devices: Arc::clone(&self.devices),
            stats: Arc::clone(&self.stats),
            admin: self.admin.clone(),
            tx: Mutex::new(tx),
            conns,
            data,
        });
        let endpoint = self.endpoint.clone();
        self.runtime.spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                // Handshake rate limits per source address go here (#63).
                tokio::spawn(handle(incoming, Arc::clone(&ctx)));
            }
        });
        let devices = Arc::clone(&self.devices);
        let interval = self.reload_interval;
        self.runtime.spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                // Reading a small file: quick enough not to need a blocking
                // thread.
                devices.reload_if_changed();
            }
        });
    }

    /// Stops accepting, and closes the connections that no thread serves:
    /// those in their handshake, or pairing. The daemon has closed the rest
    /// by now ([`close::connection`] says why not here).
    pub(super) fn stop_accepting(&self) {
        self.endpoint
            .close(close::SHUTDOWN.into(), b"the server is shutting down");
    }

    /// Once the connection threads are done: lets their last packets leave,
    /// and stops the runtime.
    pub(super) fn shutdown(self) {
        let Self {
            runtime, endpoint, ..
        } = self;
        runtime.block_on(async {
            let _ = tokio::time::timeout(LAST_PACKETS, endpoint.wait_idle()).await;
        });
        drop(endpoint);
        runtime.shutdown_timeout(Duration::from_secs(1));
    }
}

/// What each connection's task needs.
struct Ctx {
    handle: Handle,
    devices: Arc<Devices>,
    stats: Arc<NetworkStats>,
    admin: Admin,
    /// A `Mutex` only to make it `Sync`; each connection clones it.
    tx: Mutex<Sender<Msg>>,
    conns: Connections,
    data: Arc<DataStats>,
}

/// Where a connection's handshake is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handshake {
    Running,
    /// Completed successfully: `ZeroRttAccepted` resolved and the
    /// connection wasn't closed.
    Succeeded,
    /// Failed, or the connection closed before it completed.
    Failed,
}

/// How a handshake ended, once quinn's `ZeroRttAccepted` has resolved:
/// on a server that future also resolves when the handshake fails (its
/// bool means nothing there), and quinn records the error first, so
/// success is no close reason.
///
/// Whoever decides what to act on awaits that future itself, with a
/// biased `select`, rather than reading the watch the others read: quinn
/// resolves it in the same pass that completes the handshake, before any
/// data sent after the handshake can be read, so no such data is ever
/// taken for early.
fn outcome(connection: &quinn::Connection) -> Handshake {
    match connection.close_reason() {
        None => Handshake::Succeeded,
        Some(_) => Handshake::Failed,
    }
}

/// Waits until the handshake has succeeded or failed.
async fn settled(handshake: &mut watch::Receiver<Handshake>) -> Handshake {
    match handshake.wait_for(|h| *h != Handshake::Running).await {
        Ok(h) => *h,
        // Dropped without a word: the connection was given up before its
        // handshake ended. Trust nothing.
        Err(_) => Handshake::Failed,
    }
}

async fn handle(incoming: quinn::Incoming, ctx: Arc<Ctx>) {
    let remote = incoming.remote_address();
    let (accepted, pairing_host) = match ctx.admin.pairing_config() {
        Some((config, host)) => (incoming.accept_with(config), Some(host)),
        None => (incoming.accept(), None),
    };
    let mut connecting = match accepted {
        Ok(c) => c,
        Err(e) => {
            log(format_args!("QUIC connection from {remote} refused: {e}"));
            return;
        }
    };
    // The ClientHello. After it the server knows whether the session
    // resumed, and if so the device key the ticket restored.
    let hello = match connecting.handshake_data().await {
        Ok(hello) => hello,
        Err(e) => {
            NetworkStats::bump(&ctx.stats.failed_handshakes);
            log(format_args!("QUIC handshake from {remote} failed: {e}"));
            return;
        }
    };
    // A device that wants to pair: its connection does nothing else.
    let alpn = hello
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .ok()
        .and_then(|h| h.protocol);
    if let (Some(host), Some(PAIR_ALPN)) = (pairing_host, alpn.as_deref()) {
        enroll_on(connecting, host, remote, &ctx).await;
        return;
    }
    // On a server `into_0rtt` always succeeds: it hands over the connection
    // while the handshake runs, so a resync in early data can be read.
    let (connection, mut established) = match connecting.into_0rtt() {
        Ok((c, established)) => (c, Some(established)),
        Err(connecting) => match connecting.await {
            Ok(c) => (c, None),
            Err(e) => {
                NetworkStats::bump(&ctx.stats.failed_handshakes);
                log(format_args!("QUIC handshake from {remote} failed: {e}"));
                return;
            }
        },
    };
    let (state, handshake) = watch::channel(match established {
        Some(_) => Handshake::Running,
        None => Handshake::Succeeded,
    });
    if established.is_none() {
        NetworkStats::bump(&ctx.stats.handshakes);
    }

    // The re-check, before anything the client sent is read. A resumed
    // session skipped the verifier; its key, from the ticket, is checked
    // now. A new one's is checked once the handshake has succeeded.
    let mut trusted = None;
    if peer_key(&connection).is_some() {
        match recheck(&connection, &ctx) {
            Ok(t) => trusted = Some(t),
            Err(why) => {
                // Nothing is read. The close waits for the handshake, for
                // at most REFUSED_HANDSHAKE_LIMIT, so a live client gets the
                // code: a close during the handshake carries none (RFC 9000,
                // section 10.2.3).
                refused(&ctx, remote, &why);
                if let Some(pending) = established.take()
                    && tokio::time::timeout(REFUSED_HANDSHAKE_LIMIT, pending)
                        .await
                        .is_ok()
                {
                    count(&ctx.stats, &connection, remote, outcome(&connection));
                }
                close::connection(&connection, close::UNAUTHORIZED, b"not authorized");
                return;
            }
        }
    }

    // The control stream as 0-RTT data, or the end of the handshake,
    // whichever comes first. If both, the handshake.
    let mut early = None;
    if let Some(pending) = established.as_mut() {
        let done = tokio::select! {
            biased;
            _ = &mut *pending => true,
            streams = connection.accept_bi(), if trusted.is_some() => {
                early = streams.ok();
                false
            }
        };
        if done || early.is_none() {
            if !done {
                pending.await;
            }
            established = None;
            let ended = outcome(&connection);
            state.send_replace(ended);
            count(&ctx.stats, &connection, remote, ended);
            if ended != Handshake::Succeeded {
                return;
            }
        }
    }
    let (device, registration, cutoff) = match trusted {
        Some(t) => t,
        None => match recheck(&connection, &ctx) {
            Ok(t) => t,
            Err(why) => {
                refused(&ctx, remote, &why);
                close::connection(&connection, close::UNAUTHORIZED, b"not authorized");
                return;
            }
        },
    };
    log(format_args!(
        "QUIC connection from {remote}: {device:?}{}",
        if early.is_some() { " (0-RTT)" } else { "" }
    ));

    let (send, recv) = match early {
        Some(streams) => streams,
        None => match connection.accept_bi().await {
            Ok(streams) => streams,
            Err(e) => {
                log(format_args!(
                    "QUIC connection from {remote} ended before its control stream: {e}"
                ));
                return;
            }
        },
    };
    NetworkStats::bump(&ctx.stats.served);
    let control = gate_control(
        recv,
        Pending {
            established,
            state,
            connection: connection.clone(),
            stats: Arc::clone(&ctx.stats),
            remote,
        },
        &ctx.handle,
    );
    let tx = ctx
        .tx
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let closer = {
        let c = connection.clone();
        Box::new(move || close::connection(&c, close::SHUTDOWN, b"the server is shutting down"))
    };
    let (handle, data) = (ctx.handle.clone(), Arc::clone(&ctx.data));
    let served = ctx.conns.spawn_with(closer, move || {
        serve(
            &handle,
            &connection,
            handshake,
            send,
            control,
            device,
            cutoff,
            &tx,
            &data,
        );
        close::connection(&connection, close::NORMAL, b"");
        drop(registration);
    });
    if let Err(e) = served {
        log(format_args!("cannot serve a QUIC connection: {e}"));
    }
}

/// Serves a pairing connection: one `pairing.enroll`, once the handshake
/// has completed (what came earlier could be a replay), and its answer.
async fn enroll_on(
    connecting: quinn::Connecting,
    host: Fingerprint,
    remote: SocketAddr,
    ctx: &Ctx,
) {
    let connection = match connecting.await {
        Ok(c) => c,
        Err(e) => {
            NetworkStats::bump(&ctx.stats.failed_handshakes);
            log(format_args!("QUIC handshake from {remote} failed: {e}"));
            return;
        }
    };
    NetworkStats::bump(&ctx.stats.handshakes);
    let request = tokio::time::timeout(PAIRING_LIMIT, async {
        let (send, mut recv) = connection.accept_bi().await?;
        io::Result::Ok((send, read_line(&mut recv).await?))
    })
    .await;
    match request {
        Ok(Ok((mut send, line))) => {
            let (id, outcome) = match parse_enroll(&line) {
                Ok((id, params)) => (Some(id), enroll(&connection, host, params, ctx)),
                Err((id, e)) => (id, Err(e)),
            };
            let response = match outcome {
                Ok(result) => Response::result::<Enroll>(
                    id.expect("a request that was served has an ID"),
                    &result,
                ),
                Err(e) => {
                    NetworkStats::bump(&ctx.stats.refused_pairings);
                    // Quoted: it may repeat what a stranger sent.
                    log(format_args!(
                        "pairing with {remote} refused: {:?}",
                        e.message
                    ));
                    Response::error(id, e)
                }
            };
            let mut answer = serde_json::to_vec(&response).expect("a response serializes");
            answer.push(b'\n');
            if send.write_all(&answer).await.is_ok() && send.finish().is_ok() {
                // Until the client has it all.
                let _ = tokio::time::timeout(LINGER, send.stopped()).await;
            }
        }
        // It may be one of several addresses the device tried, and it uses
        // another.
        Ok(Err(e)) => log(format_args!(
            "pairing connection from {remote} ended without a request: {e}"
        )),
        Err(_) => log(format_args!(
            "pairing connection from {remote} sent no request in time"
        )),
    }
    close::connection(&connection, close::NORMAL, b"");
}

/// Reads a line of at most [`MAX_LINE`] bytes, or what comes before the
/// end of the stream.
async fn read_line(recv: &mut quinn::RecvStream) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    while let Some(chunk) = recv.read_chunk(MAX_LINE, true).await? {
        line.extend_from_slice(&chunk.bytes);
        if let Some(end) = line.iter().position(|&b| b == b'\n') {
            line.truncate(end);
        } else if line.len() <= MAX_LINE {
            continue;
        }
        break;
    }
    if line.len() > MAX_LINE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the request is too long",
        ));
    }
    Ok(line)
}

fn parse_enroll(line: &[u8]) -> Result<(Id, EnrollParams), (Option<Id>, ErrorObject)> {
    let text = std::str::from_utf8(line).map_err(|e| {
        (
            None,
            ErrorObject::new(ErrorCode::ParseError, format!("not UTF-8: {e}")),
        )
    })?;
    let Message::Request(request) = Message::parse(text)? else {
        let e = ErrorObject::new(ErrorCode::InvalidRequest, "not a request");
        return Err((None, e));
    };
    if request.method != Enroll::NAME {
        let e = ErrorObject::new(
            ErrorCode::MethodNotFound,
            format!("a pairing connection takes only {}", Enroll::NAME),
        );
        return Err((Some(request.id), e));
    }
    match request.params::<Enroll>() {
        Ok(params) => Ok((request.id, params)),
        Err(e) => Err((Some(request.id), e)),
    }
}

/// Trusts the device on the other end of `connection`, if it proves that
/// it has the open pairing's code, and tells whoever opened the pairing.
fn enroll(
    connection: &quinn::Connection,
    host: Fingerprint,
    params: EnrollParams,
    ctx: &Ctx,
) -> Result<EnrollResult, ErrorObject> {
    let internal =
        |e: &dyn std::fmt::Display| ErrorObject::new(ErrorCode::InternalError, e.to_string());
    let key = peer_key(connection).ok_or_else(|| internal(&"no device key"))?;
    let binding = wire::binding(connection, host, key.fingerprint()).map_err(|e| internal(&e))?;
    let digits = wire::confirmation(connection, &binding).map_err(|e| internal(&e))?;
    // Checked before the proof: a bad label mustn't use the code up.
    let own_label = Label::new(params.label)
        .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, format!("invalid label: {e}")))?;
    let proof = Proof::from_base64(&params.proof);
    let grant = match ctx
        .admin
        .pairing
        .attempt(&binding, proof.as_ref(), Instant::now())
    {
        Attempt::Right(grant) => grant,
        Attempt::Wrong { closed } => {
            if closed {
                log(format_args!("pairing closed: too many wrong codes"));
            }
            return Err(ErrorObject::new(
                ErrorCode::PermissionDenied,
                "the pairing code is wrong",
            ));
        }
        Attempt::Closed => {
            return Err(ErrorObject::new(
                ErrorCode::NotFound,
                "no pairing is open: the code was used already, expired or was closed",
            ));
        }
    };
    let entry = Entry {
        key,
        label: grant.label.unwrap_or(own_label),
        scope: grant.scope,
        added: admin::today(),
        push: None,
        line: 0,
    };
    // Writes a small file. The runtime has another thread for the
    // connections meanwhile.
    let enrolled = tokio::task::block_in_place(|| ctx.devices.enroll(&entry));
    let entry = match enrolled {
        Ok(entry) => entry,
        Err(e) => {
            let message = format!("cannot trust the device: {e}");
            (grant.report)(ended(PairingOutcome::Failed, Some(&message)));
            return Err(internal(&message));
        }
    };
    NetworkStats::bump(&ctx.stats.paired);
    log(format_args!(
        "paired device {:?} ({}) with scope {}",
        entry.label.as_str(),
        entry.key.fingerprint(),
        entry.scope
    ));
    (grant.report)(PairingEndedParams {
        device: Some(admin::info(&entry, ctx.devices.connections(&entry.key))),
        confirmation: Some(digits.to_string()),
        ..ended(PairingOutcome::Paired, None)
    });
    Ok(EnrollResult {
        proof: grant.proof.to_base64(),
        label: entry.label.as_str().to_owned(),
        scope: entry.scope.to_string(),
        server: super::core::host_name(),
    })
}

/// Looks the connection's key up in authorized_devices, and registers the
/// connection to be closed if the device is revoked. Registered first and
/// checked after, so a reload can't slip in between.
fn recheck(connection: &quinn::Connection, ctx: &Ctx) -> Result<Trusted, String> {
    let key = peer_key(connection).ok_or("no device key")?;
    let device = ctx.devices.get(&key).ok_or_else(|| {
        format!(
            "key {} is not trusted (a resumed session skips the TLS check)",
            key.fingerprint()
        )
    })?;
    if baud_transport::alpn(connection).as_deref() != Some(ALPN) {
        return Err("the connection didn't negotiate ALPN baud/1".into());
    }
    let cutoff = Cutoff::default();
    let registration = ctx.devices.register(device.clone(), {
        let c = connection.clone();
        let cutoff = cutoff.clone();
        Box::new(move || {
            // First, so the connection thread handles nothing more it has
            // queued, then the transport.
            cutoff.cut();
            close::connection(&c, close::REVOKED, b"device no longer trusted");
        })
    });
    if !registration.recheck() {
        return Err(format!(
            "key {} stopped being trusted while it connected",
            key.fingerprint()
        ));
    }
    Ok((device, registration, cutoff))
}

/// A connection's device, its registration for revocation, and what the
/// revocation sets.
type Trusted = (Device, Registration, Cutoff);

fn refused(ctx: &Ctx, remote: SocketAddr, why: &str) {
    NetworkStats::bump(&ctx.stats.refused_by_recheck);
    log(format_args!(
        "QUIC connection from {remote} refused before any request: {why}"
    ));
}

/// Counts a handshake that has settled, and logs a failure. One the server
/// ended itself (the re-check, a revocation, a shutdown) isn't counted as
/// failed: that is counted where it was ended.
fn count(
    stats: &NetworkStats,
    connection: &quinn::Connection,
    remote: SocketAddr,
    ended: Handshake,
) {
    match ended {
        Handshake::Succeeded => NetworkStats::bump(&stats.handshakes),
        Handshake::Running | Handshake::Failed => match connection.close_reason() {
            None | Some(quinn::ConnectionError::LocallyClosed) => {}
            Some(e) => {
                NetworkStats::bump(&stats.failed_handshakes);
                log(format_args!("QUIC handshake from {remote} failed: {e}"));
            }
        },
    }
}

/// How many chunks of the control stream may wait for the connection
/// thread.
const CHUNK_QUEUE: usize = 4;

/// The control stream's bytes, as the gate lets them through.
type Chunks = mpsc::Receiver<io::Result<Vec<u8>>>;

/// The handshake, for the gate: still running if `established` is there.
struct Pending {
    established: Option<quinn::ZeroRttAccepted>,
    /// Where the gate publishes how it ended, for the others.
    state: watch::Sender<Handshake>,
    connection: quinn::Connection,
    stats: Arc<NetworkStats>,
    remote: SocketAddr,
}

/// Starts the gate on the control stream: until the handshake has
/// succeeded it lets through a resync request and nothing else; then the
/// rest, as it comes. If the handshake fails, nothing more gets through.
fn gate_control(recv: quinn::RecvStream, handshake: Pending, handle: &Handle) -> Chunks {
    let (tx, rx) = mpsc::channel(CHUNK_QUEUE);
    handle.spawn(run_gate(recv, handshake, tx));
    rx
}

async fn run_gate(
    mut recv: quinn::RecvStream,
    mut handshake: Pending,
    tx: mpsc::Sender<io::Result<Vec<u8>>>,
) {
    const CHUNK: usize = 16 * 1024;
    let stats = Arc::clone(&handshake.stats);
    let mut scanner = Scanner::new();
    let mut held = Vec::new();
    let (mut scanning, mut ended, mut released) = (true, false, false);
    let mut failed = None;
    // Before the handshake has succeeded: whatever the client sent came as
    // 0-RTT data.
    while let Some(pending) = handshake.established.as_mut() {
        if scanning {
            match scanner.next(&held) {
                Scan::Release(n) => {
                    if !released {
                        released = true;
                        NetworkStats::bump(&stats.early_resyncs);
                    }
                    if tx.send(Ok(held.drain(..n).collect())).await.is_err() {
                        return;
                    }
                    continue;
                }
                Scan::NeedMore => {}
                Scan::Stop => {
                    scanning = false;
                    NetworkStats::bump(&stats.early_held);
                }
            }
        }
        tokio::select! {
            biased;
            _ = &mut *pending => {
                handshake.established = None;
                let ended = outcome(&handshake.connection);
                handshake.state.send_replace(ended);
                count(&stats, &handshake.connection, handshake.remote, ended);
            }
            chunk = recv.read_chunk(CHUNK, true), if scanning && !ended => match chunk {
                Ok(Some(c)) => held.extend_from_slice(&c.bytes),
                Ok(None) => ended = true,
                Err(e) => {
                    ended = true;
                    failed = Some(io::Error::other(e));
                }
            },
        }
    }
    if *handshake.state.borrow() != Handshake::Succeeded {
        // Failed: what waited never reaches a handler.
        return;
    }
    drop(handshake);
    if !held.is_empty() && tx.send(Ok(held)).await.is_err() {
        return;
    }
    if let Some(e) = failed {
        let _ = tx.send(Err(e)).await;
        return;
    }
    while !ended {
        let next = match recv.read_chunk(CHUNK, true).await {
            Ok(Some(c)) => Ok(c.bytes.to_vec()),
            Ok(None) => return,
            Err(e) => {
                ended = true;
                Err(io::Error::other(e))
            }
        };
        if tx.send(next).await.is_err() {
            return;
        }
    }
}

/// Serves one connection on the connection thread.
#[allow(clippy::too_many_arguments)]
fn serve(
    handle: &Handle,
    connection: &quinn::Connection,
    handshake: watch::Receiver<Handshake>,
    send: quinn::SendStream,
    control: Chunks,
    device: Device,
    cutoff: Cutoff,
    tx: &Sender<Msg>,
    stats: &Arc<DataStats>,
) {
    let reader = BufReader::new(BlockingChunks {
        rx: control,
        chunk: Vec::new(),
        pos: 0,
    });
    let writer = ControlSend {
        handle: handle.clone(),
        send,
    };
    conn::serve_on(
        Authority::Device(device),
        cutoff,
        reader,
        writer,
        tx,
        stats,
        |reader, writer| {
            // What the reader took in past the handshake's line is frames.
            let mut leftover = reader.buffer().to_vec();
            let chunks = reader.into_inner();
            leftover.extend_from_slice(&chunks.chunk[chunks.pos..]);
            let (frames_tx, frames_rx) = mpsc::channel(FRAME_QUEUE);
            let (control_ended, ending) = oneshot::channel();
            let input = pump_input(connection.clone(), handshake, ending, frames_tx.clone());
            let input = handle.spawn(input);
            handle.spawn(pump_control(
                AsyncFrames::new(leftover, Source::Gated(chunks.rx)),
                control_ended,
                input,
                frames_tx,
            ));
            let control = writer;
            // Replies and errors go ahead of pane output.
            let _ = control.send.set_priority(1);
            let retired = Arc::new(Mutex::new(Vec::new()));
            let close = {
                let connection = connection.clone();
                move || close::connection(&connection, close::NORMAL, b"")
            };
            Ok(FramesIo {
                source: Box::new(QuicSource(frames_rx)),
                sink: Box::new(QuicSink {
                    handle: handle.clone(),
                    connection: connection.clone(),
                    control,
                    panes: HashMap::new(),
                    done: HashSet::new(),
                    retired: Arc::clone(&retired),
                }),
                stop: Box::new(close.clone()),
                write_failed: Box::new(close),
                retired: Some(retired),
            })
        },
    );
}

/// The control stream's receiving half, read from the connection thread
/// through the gate.
struct BlockingChunks {
    rx: Chunks,
    chunk: Vec<u8>,
    pos: usize,
}

impl Read for BlockingChunks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.chunk.len() {
            match self.rx.blocking_recv() {
                None => return Ok(0),
                Some(chunk) => {
                    self.chunk = chunk?;
                    self.pos = 0;
                }
            }
        }
        let n = buf.len().min(self.chunk.len() - self.pos);
        buf[..n].copy_from_slice(&self.chunk[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// The control stream's sending half, written from the connection thread.
///
/// Dropping it finishes the stream and waits, for at most [`LINGER`], until
/// the client has it all: closing a QUIC connection throws away what it
/// hasn't sent yet, and the last thing written may be an error the client
/// needs (`unsupported_version`, a protocol error).
struct ControlSend {
    handle: Handle,
    send: quinn::SendStream,
}

impl Drop for ControlSend {
    fn drop(&mut self) {
        if self.send.finish().is_ok() {
            // The timer must be made inside the runtime.
            let send = &mut self.send;
            let _ = self
                .handle
                .block_on(async { tokio::time::timeout(LINGER, send.stopped()).await });
        }
    }
}

impl Write for ControlSend {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.handle
            .block_on(self.send.write_all(buf))
            .map(|()| buf.len())
            .map_err(io::Error::other)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Where a stream's bytes come from.
enum Source {
    /// An input stream, accepted once the handshake had succeeded.
    Stream(quinn::RecvStream),
    /// The control stream, through the gate.
    Gated(Chunks),
}

impl Source {
    /// Appends what comes next to `buf`; `Ok(false)` at the end.
    async fn read_into(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
        match self {
            Self::Stream(recv) => {
                let mut chunk = [0u8; 16 * 1024];
                match recv.read(&mut chunk).await {
                    Ok(Some(n)) => {
                        buf.extend_from_slice(&chunk[..n]);
                        Ok(true)
                    }
                    Ok(None) => Ok(false),
                    Err(e) => Err(io::Error::other(e)),
                }
            }
            Self::Gated(rx) => match rx.recv().await {
                Some(chunk) => {
                    buf.extend_from_slice(&chunk?);
                    Ok(true)
                }
                None => Ok(false),
            },
        }
    }
}

/// A stream's frames, read as they come.
struct AsyncFrames {
    buf: Vec<u8>,
    source: Source,
    ended: bool,
}

impl AsyncFrames {
    fn new(leftover: Vec<u8>, source: Source) -> Self {
        Self {
            buf: leftover,
            source,
            ended: false,
        }
    }

    /// The next frame; `Ok(None)` at a clean end of the stream. A header
    /// is checked as soon as it is in, so a bad length never buffers more
    /// than one frame's worth.
    async fn next(&mut self) -> Result<Option<Frame>, ReadError> {
        loop {
            match frame::decode(&self.buf) {
                Err(e) => return Err(ReadError::Frame(e)),
                Ok(Some((f, n))) => {
                    self.buf.drain(..n);
                    return Ok(Some(f));
                }
                Ok(None) => {}
            }
            if self.ended {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err(ReadError::Io(io::ErrorKind::UnexpectedEof.into()))
                };
            }
            match self.source.read_into(&mut self.buf).await {
                Ok(true) => {}
                Ok(false) => self.ended = true,
                Err(e) => return Err(ReadError::Io(e)),
            }
        }
    }
}

type FrameQueue = mpsc::Sender<Result<Option<Frame>, ReadError>>;

/// Forwards the control stream's frames. Its end ends the connection, but
/// streams are read apart, so what the client typed before may still be
/// unread then: it tells [`pump_input`] with `ended`, and waits for it to
/// finish, for at most [`LINGER`] if the client left its input open.
async fn pump_control(
    mut frames: AsyncFrames,
    ended: oneshot::Sender<()>,
    input: tokio::task::JoinHandle<()>,
    tx: FrameQueue,
) {
    let mut end = Some((ended, input));
    loop {
        let next = frames.next().await;
        let last = !matches!(next, Ok(Some(_)));
        if let Ok(None) = next
            && let Some((ended, input)) = end.take()
        {
            let _ = ended.send(());
            let _ = tokio::time::timeout(LINGER, input).await;
        }
        if tx.send(next).await.is_err() || last {
            return;
        }
    }
}

/// Forwards the frames of each input stream the client opens, one after
/// another. An input stream's end doesn't end the connection. Input is
/// never part of a resync, so no input stream is accepted before the
/// handshake has succeeded. Once `ending` says the control stream has
/// ended, it reads the streams that are already there and returns.
async fn pump_input(
    connection: quinn::Connection,
    mut handshake: watch::Receiver<Handshake>,
    mut ending: oneshot::Receiver<()>,
    tx: FrameQueue,
) {
    if settled(&mut handshake).await != Handshake::Succeeded {
        return;
    }
    loop {
        let recv = tokio::select! {
            biased;
            recv = connection.accept_uni() => recv,
            Ok(()) = &mut ending => return,
        };
        let Ok(recv) = recv else { return };
        let mut frames = AsyncFrames::new(Vec::new(), Source::Stream(recv));
        loop {
            match frames.next().await {
                Ok(None) => break,
                next => {
                    let failed = next.is_err();
                    if tx.send(next).await.is_err() || failed {
                        return;
                    }
                }
            }
        }
    }
}

/// The client's frames, from both pumps, for the connection thread.
struct QuicSource(mpsc::Receiver<Result<Option<Frame>, ReadError>>);

impl FrameSource for QuicSource {
    fn read(&mut self) -> Result<Option<Frame>, ReadError> {
        self.0.blocking_recv().unwrap_or(Ok(None))
    }
}

/// Sends control frames on the control stream and each pane's frames on
/// its own stream.
struct QuicSink {
    handle: Handle,
    connection: quinn::Connection,
    control: ControlSend,
    panes: HashMap<PaneHandle, quinn::SendStream>,
    /// Panes whose stream was finished: nothing more goes to them.
    done: HashSet<PaneHandle>,
    retired: Arc<Mutex<Vec<PaneHandle>>>,
}

impl QuicSink {
    fn send_pane(&mut self, pane: PaneHandle, closed: bool, frame: &[u8]) -> io::Result<()> {
        if self.done.contains(&pane) {
            return Ok(());
        }
        let stream = match self.panes.entry(pane) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let s = self
                    .handle
                    .block_on(self.connection.open_uni())
                    .map_err(io::Error::other)?;
                e.insert(s)
            }
        };
        self.handle
            .block_on(stream.write_all(frame))
            .map_err(io::Error::other)?;
        if closed {
            self.finish(pane);
        }
        Ok(())
    }

    fn finish(&mut self, pane: PaneHandle) {
        if let Some(mut s) = self.panes.remove(&pane) {
            let _ = s.finish();
        }
        self.done.insert(pane);
    }
}

impl FrameSink for QuicSink {
    fn write(&mut self, _outbox: &Outbox, frame: &[u8]) -> io::Result<()> {
        let header = frame
            .first_chunk::<HEADER_LEN>()
            .and_then(|h| Header::parse(h).ok())
            .ok_or_else(|| io::Error::other("the server built a bad frame"))?;
        // Input acks go on the control stream, ahead of any pane's output.
        let sent = match header.pane.filter(|_| header.ty != FrameType::InputAck) {
            None => self
                .handle
                .block_on(self.control.send.write_all(frame))
                .map_err(io::Error::other),
            Some(pane) => self.send_pane(pane, header.ty == FrameType::Closed, frame),
        };
        // After the frame: the unsubscribe response comes after the pane's
        // last frame, so a pane retired by then has nothing more to send.
        let retired =
            std::mem::take(&mut *self.retired.lock().unwrap_or_else(PoisonError::into_inner));
        for pane in retired {
            self.finish(pane);
        }
        sent
    }
}
