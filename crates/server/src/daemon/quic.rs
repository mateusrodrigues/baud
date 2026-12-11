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
//! 2. The re-check. A resumed session skipped the verifier, so the key the
//!    ticket restored is looked up again, on every connection, resumed or
//!    not. The connection is registered for revocation first and checked
//!    after, so a reload can't slip in between.
//! 3. The control stream: the first bidirectional stream the client opens.
//!    Only now does anything read what the client sends.
//! 4. A connection thread serves it with `conn::serve_on`, as the local
//!    socket's are served, with the device's [`Authority`].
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
//! 0-RTT (#61), handshake rate limits and the idle timeout policy (#63),
//! and the WebSocket fallback (#62). quinn's defaults hold meanwhile: Cubic
//! congestion control, a 30-second idle timeout, connection migration on
//! (the device key, not the address, is the identity).

use std::collections::{HashMap, HashSet};
use std::io::{self, BufReader, Read, Write};
use std::net::SocketAddr;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use baud_auth::PublicKey;
use baud_proto::frame::{self, Frame, FrameType, HEADER_LEN, Header, PaneHandle, ReadError};
use baud_transport::{ALPN, close, peer_key};
use tokio::runtime::{Handle, Runtime};

use super::conn::{self, FrameSink, FrameSource, FramesIo};
use super::core::Msg;
use super::data::{DataStats, Outbox};
use super::{Connections, StartError, log};
use crate::network::devices::Devices;
use crate::network::{Authority, Device, NetworkConfig, NetworkStats};

/// How many client frames may wait for the connection thread.
const FRAME_QUEUE: usize = 64;

/// How long a finished control stream may take to reach the client before
/// the connection closes anyway.
const LINGER: Duration = Duration::from_secs(2);

/// The running listener.
pub(super) struct Network {
    runtime: Runtime,
    endpoint: quinn::Endpoint,
    devices: Arc<Devices>,
    stats: Arc<NetworkStats>,
    host_key: PublicKey,
    reload_interval: Duration,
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
            .map_err(|e| fail("cannot load the host key", &e))?;
        let host_key = host.public_key().clone();
        let tls = baud_transport::server_config(Arc::new(host), devices.clone())
            .map_err(|e| fail("cannot set up TLS", &e))?;
        let crypto =
            baud_transport::quic_server_crypto(tls).map_err(|e| fail("cannot set up QUIC", &e))?;
        let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        // The control stream, and one input stream at a time.
        transport.max_concurrent_bidi_streams(1u8.into());
        transport.max_concurrent_uni_streams(1u8.into());
        server.transport_config(Arc::new(transport));
        server.migration(true);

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
        Ok(Self {
            runtime,
            endpoint,
            devices,
            stats,
            host_key,
            reload_interval: config.reload_interval,
        })
    }

    pub(super) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    pub(super) fn host_key(&self) -> &PublicKey {
        &self.host_key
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

    /// Stops accepting and closes every connection's transport. Their
    /// threads end on their own; the daemon joins them.
    pub(super) fn stop_accepting(&self) {
        self.endpoint
            .close(close::SHUTDOWN.into(), b"the server is shutting down");
    }

    /// Once the connection threads are done: stops the runtime.
    pub(super) fn shutdown(self) {
        let Self {
            runtime, endpoint, ..
        } = self;
        drop(endpoint);
        runtime.shutdown_timeout(Duration::from_secs(1));
    }
}

/// What each connection's task needs.
struct Ctx {
    handle: Handle,
    devices: Arc<Devices>,
    stats: Arc<NetworkStats>,
    /// A `Mutex` only to make it `Sync`; each connection clones it.
    tx: Mutex<Sender<Msg>>,
    conns: Connections,
    data: Arc<DataStats>,
}

async fn handle(incoming: quinn::Incoming, ctx: Arc<Ctx>) {
    let remote = incoming.remote_address();
    let connecting = match incoming.accept() {
        Ok(c) => c,
        Err(e) => {
            log(format_args!("QUIC connection from {remote} refused: {e}"));
            return;
        }
    };
    let connection = match connecting.await {
        Ok(c) => c,
        Err(e) => {
            NetworkStats::bump(&ctx.stats.failed_handshakes);
            log(format_args!("QUIC handshake from {remote} failed: {e}"));
            return;
        }
    };
    NetworkStats::bump(&ctx.stats.handshakes);

    // The re-check, before anything the client sends is read.
    let refuse = |why: String| {
        NetworkStats::bump(&ctx.stats.refused_by_recheck);
        log(format_args!(
            "QUIC connection from {remote} refused before any request: {why}"
        ));
        connection.close(close::UNAUTHORIZED.into(), b"not authorized");
    };
    let Some(key) = peer_key(&connection) else {
        return refuse("no device key".into());
    };
    let Some(device) = ctx.devices.get(&key) else {
        return refuse(format!(
            "key {} is not trusted (a resumed session skips the TLS check)",
            key.fingerprint()
        ));
    };
    if baud_transport::alpn(&connection).as_deref() != Some(ALPN) {
        return refuse("the connection didn't negotiate ALPN baud/1".into());
    }
    let registration = ctx.devices.register(device.clone(), {
        let c = connection.clone();
        Box::new(move || c.close(close::REVOKED.into(), b"device no longer trusted"))
    });
    if !registration.recheck() {
        return refuse(format!(
            "key {} stopped being trusted while it connected",
            key.fingerprint()
        ));
    }
    log(format_args!("QUIC connection from {remote}: {device:?}"));

    let (send, recv) = match connection.accept_bi().await {
        Ok(streams) => streams,
        Err(e) => {
            log(format_args!(
                "QUIC connection from {remote} ended before its control stream: {e}"
            ));
            return;
        }
    };
    NetworkStats::bump(&ctx.stats.served);
    let tx = ctx
        .tx
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let closer = {
        let c = connection.clone();
        Box::new(move || c.close(close::SHUTDOWN.into(), b"the server is shutting down"))
    };
    let (handle, data) = (ctx.handle.clone(), Arc::clone(&ctx.data));
    let served = ctx.conns.spawn_with(closer, move || {
        serve(&handle, &connection, send, recv, device, &tx, &data);
        connection.close(close::NORMAL.into(), b"");
        drop(registration);
    });
    if let Err(e) = served {
        log(format_args!("cannot serve a QUIC connection: {e}"));
    }
}

/// Serves one connection on the connection thread.
fn serve(
    handle: &Handle,
    connection: &quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    device: Device,
    tx: &Sender<Msg>,
    stats: &Arc<DataStats>,
) {
    let reader = BufReader::new(BlockingRecv {
        handle: handle.clone(),
        recv,
    });
    let writer = ControlSend {
        handle: handle.clone(),
        send,
    };
    conn::serve_on(
        Authority::Device(device),
        reader,
        writer,
        tx,
        stats,
        |reader, writer| {
            // What the reader took in past the handshake's line is frames.
            let leftover = reader.buffer().to_vec();
            let recv = reader.into_inner().recv;
            let (frames_tx, frames_rx) = tokio::sync::mpsc::channel(FRAME_QUEUE);
            handle.spawn(pump_control(
                AsyncFrames::new(leftover, recv),
                frames_tx.clone(),
            ));
            handle.spawn(pump_input(connection.clone(), frames_tx));
            let control = writer;
            // Replies and errors go ahead of pane output.
            let _ = control.send.set_priority(1);
            let retired = Arc::new(Mutex::new(Vec::new()));
            let stopper = connection.clone();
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
                stop: Box::new(move || stopper.close(close::NORMAL.into(), b"")),
                retired: Some(retired),
            })
        },
    );
}

/// The control stream's receiving half, read from the connection thread.
struct BlockingRecv {
    handle: Handle,
    recv: quinn::RecvStream,
}

impl Read for BlockingRecv {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.handle.block_on(self.recv.read(buf)) {
            Ok(Some(n)) => Ok(n),
            Ok(None) => Ok(0),
            Err(e) => Err(io::Error::other(e)),
        }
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

/// A stream's frames, read as they come.
struct AsyncFrames {
    buf: Vec<u8>,
    recv: quinn::RecvStream,
    ended: bool,
}

impl AsyncFrames {
    fn new(leftover: Vec<u8>, recv: quinn::RecvStream) -> Self {
        Self {
            buf: leftover,
            recv,
            ended: false,
        }
    }

    /// The next frame; `Ok(None)` at a clean end of the stream. A header
    /// is checked as soon as it is in, so a bad length never buffers more
    /// than one frame's worth.
    async fn next(&mut self) -> Result<Option<Frame>, ReadError> {
        let mut chunk = [0u8; 16 * 1024];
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
            match self.recv.read(&mut chunk).await {
                Ok(Some(n)) => self.buf.extend_from_slice(&chunk[..n]),
                Ok(None) => self.ended = true,
                Err(e) => return Err(ReadError::Io(io::Error::other(e))),
            }
        }
    }
}

type FrameQueue = tokio::sync::mpsc::Sender<Result<Option<Frame>, ReadError>>;

/// Forwards the control stream's frames. Its end ends the connection.
async fn pump_control(mut frames: AsyncFrames, tx: FrameQueue) {
    loop {
        let next = frames.next().await;
        let last = !matches!(next, Ok(Some(_)));
        if tx.send(next).await.is_err() || last {
            return;
        }
    }
}

/// Forwards the frames of each input stream the client opens, one after
/// another. An input stream's end doesn't end the connection.
async fn pump_input(connection: quinn::Connection, tx: FrameQueue) {
    while let Ok(recv) = connection.accept_uni().await {
        let mut frames = AsyncFrames::new(Vec::new(), recv);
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
struct QuicSource(tokio::sync::mpsc::Receiver<Result<Option<Frame>, ReadError>>);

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
        let sent = match header.pane {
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
