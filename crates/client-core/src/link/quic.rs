//! QUIC: a server this device has paired with, reached over the network
//! with no ssh.
//!
//! [`QuicDialer`] is given a name from [`Servers`]. For each connection it
//! reads anew what is saved for it: the host keys to trust, and the
//! addresses, which it tries until one leads to a server with such a key
//! ([`Connector::reach`]). Both sides prove their keys in the TLS
//! handshake, so there is no password and nobody to ask.
//!
//! The control stream, the input stream and each pane's stream become the
//! one sequence of frames that the rest of the core reads
//! ([`FrameSource`]): a pane's frames wait until the answer to its
//! `block.subscribe`, which comes on another stream, has gone ahead.
//!
//! When the server replaces its host key, the connection notes the new one
//! in [`Servers`] by itself, if the old one signed it. A client that wasn't
//! connected then has to pair again.
//!
//! Not here yet: resuming panes in QUIC 0-RTT data
//! ([`Connector::resync`]), which saves a round trip when connecting again.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use baud_proto::ErrorObject;
use baud_proto::Message;
use baud_proto::frame::{Frame, HEADER_LEN, Header, PaneHandle, ReadError};
use baud_proto::methods::client::HostKeyRotated;
use baud_proto::methods::{Framing, HelloResult, ServerNotification, Software};
use baud_transport::client::{Connector, Ended, ReachError, Unreached};
use baud_transport::rotation::Rotation;
use baud_transport::{close, peer_key};
use quinn::{Connection, RecvStream, SendStream};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};

use super::{Dial, FrameSink, FrameSource, HelloError, Link, MAX_HELLO, hello_answer, hello_line};
use crate::connection::DialError;
use crate::servers::{SavedServer, Servers, StoreError};

/// How long the server may take to answer the handshake, once connected.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// How long [`FrameSink::finish`] waits for the server to have everything.
const FINISH_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the last packet of a connection, which says that it is closed,
/// gets to leave this machine before the sockets go. Without it the server
/// waits 30 seconds for this client.
const LAST_PACKET: Duration = Duration::from_millis(20);

/// How many frames may wait for the reader, from all streams.
const FRAME_QUEUE: usize = 64;

/// Why there is no connection.
#[derive(Debug)]
pub enum ConnectError {
    /// No server with this name is saved here.
    NotPaired(String),
    /// This device's key or its servers can't be used.
    Store(StoreError),
    /// The server shares no protocol version with this build.
    Unsupported(ErrorObject),
    Failed {
        /// For the person.
        message: String,
        /// Dialing again won't help until something changes: this device
        /// and the server don't trust each other's key.
        fatal: bool,
    },
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPaired(name) => {
                write!(f, "this device has not paired with a server called {name}")
            }
            Self::Store(e) => e.fmt(f),
            Self::Unsupported(e) => write!(f, "{} ({})", e.message, e.code.name()),
            Self::Failed { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for ConnectError {}

impl From<ConnectError> for DialError {
    fn from(e: ConnectError) -> Self {
        DialError {
            message: e.to_string(),
            fatal: match e {
                ConnectError::NotPaired(_)
                | ConnectError::Store(_)
                | ConnectError::Unsupported(_) => true,
                ConnectError::Failed { fatal, .. } => fatal,
            },
        }
    }
}

/// Dials a server this device has paired with.
pub struct QuicDialer {
    servers: Servers,
    name: String,
    client: Software,
    /// Made for the first connection, and kept for the ones after it.
    network: Mutex<Option<Arc<Network>>>,
}

/// The UDP sockets, and the runtime they and every connection run on. It
/// lasts until the dialer and its connections are gone.
struct Network {
    /// `None` only while it is dropped.
    runtime: Option<Runtime>,
    connector: Connector,
}

impl Network {
    fn start(servers: &Servers) -> Result<Arc<Self>, ConnectError> {
        let device = servers.device_key().map_err(ConnectError::Store)?;
        let failed = |e: io::Error| ConnectError::Failed {
            message: format!("cannot use the network: {e}"),
            fatal: false,
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("baud-quic")
            .enable_all()
            .build()
            .map_err(failed)?;
        let connector = {
            let _guard = runtime.enter();
            Connector::bind_any(Arc::new(device)).map_err(failed)?
        };
        Ok(Arc::new(Self {
            runtime: Some(runtime),
            connector,
        }))
    }

    fn runtime(&self) -> &Runtime {
        self.runtime.as_ref().expect("taken only by drop")
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        // An app that drops it on a runtime of its own can't wait there.
        if tokio::runtime::Handle::try_current().is_err() {
            runtime.block_on(async {
                let _ = tokio::time::timeout(LAST_PACKET, self.connector.wait_idle()).await;
            });
        }
        // Doesn't wait for a name lookup that is still running.
        runtime.shutdown_background();
    }
}

impl fmt::Debug for QuicDialer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicDialer")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl Dial for QuicDialer {
    fn dial(&self) -> Result<Link, DialError> {
        Ok(self.connect()?)
    }
}

impl QuicDialer {
    /// A dialer for the server saved as `name` in `servers`, for an app that
    /// calls itself `client` in the handshake.
    pub fn new(servers: Servers, name: impl Into<String>, client: Software) -> Self {
        Self {
            servers,
            name: name.into(),
            client,
            network: Mutex::new(None),
        }
    }

    /// Connects, as [`Dial::dial`] does, and says what went wrong in more
    /// detail. Must not be called on a Tokio runtime.
    pub fn connect(&self) -> Result<Link, ConnectError> {
        let server = self
            .servers
            .get(&self.name)
            .map_err(ConnectError::Store)?
            .ok_or_else(|| ConnectError::NotPaired(self.name.clone()))?;
        let network = self.network()?;
        network
            .runtime()
            .block_on(self.connect_to(&server, &network))
    }

    fn network(&self) -> Result<Arc<Network>, ConnectError> {
        let mut network = self.network.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = &*network {
            return Ok(Arc::clone(n));
        }
        let n = Network::start(&self.servers)?;
        *network = Some(Arc::clone(&n));
        Ok(n)
    }

    async fn connect_to(
        &self,
        server: &SavedServer,
        network: &Arc<Network>,
    ) -> Result<Link, ConnectError> {
        let (connection, address) = network
            .connector
            .reach(&self.name, &server.keys, &server.addresses)
            .await
            .map_err(|e| unreached(&self.name, e))?;
        let greeted = tokio::time::timeout(
            HELLO_TIMEOUT,
            greet(
                &connection,
                hello_line(self.client.clone(), Framing::Frames),
            ),
        )
        .await
        .unwrap_or_else(|_| {
            Err(HelloError::Failed(format!(
                "no answer within {} s",
                HELLO_TIMEOUT.as_secs()
            )))
        });
        let (hello, control, replies) = match greeted {
            Ok(greeted) => greeted,
            Err(e) => {
                let ended = connection.close_reason().map(|e| Ended::from(&e));
                close::connection(&connection, close::NORMAL, b"");
                return Err(refused(&self.name, e, ended));
            }
        };
        if let Some(key) = peer_key(&connection) {
            // Only bookkeeping: if it can't be saved, the next connection
            // does it.
            let _ = tokio::task::block_in_place(|| self.servers.reached(server, &key, &address));
        }

        let (tx, frames) = mpsc::channel(FRAME_QUEUE);
        let (answered, panes) = watch::channel(HashSet::new());
        tokio::spawn(read_control(
            connection.clone(),
            replies,
            self.servers.clone(),
            tx.clone(),
            answered,
        ));
        tokio::spawn(accept_panes(connection.clone(), tx, panes));
        let stop = {
            let (connection, network) = (connection.clone(), Arc::clone(network));
            move || {
                close::connection(&connection, close::NORMAL, b"");
                // Its sockets are needed until then.
                let _ = &network;
            }
        };
        Ok(Link {
            hello,
            source: Box::new(QuicSource {
                frames,
                _network: Arc::clone(network),
            }),
            sink: Box::new(QuicSink {
                connection,
                control,
                input: None,
                network: Arc::clone(network),
            }),
            stop: Box::new(stop),
        })
    }
}

/// Opens the control stream and does the handshake on it.
async fn greet(
    connection: &Connection,
    line: String,
) -> Result<(HelloResult, SendStream, BufReader<RecvStream>), HelloError> {
    let failed = |e: String| HelloError::Failed(e);
    let (mut send, recv) = connection
        .open_bi()
        .await
        .map_err(|e| failed(e.to_string()))?;
    send.write_all(line.as_bytes())
        .await
        .map_err(|e| failed(e.to_string()))?;
    let mut recv = BufReader::new(recv);
    let mut answer = Vec::new();
    (&mut recv)
        .take(MAX_HELLO)
        .read_until(b'\n', &mut answer)
        .await
        .map_err(|e| failed(e.to_string()))?;
    Ok((hello_answer(&answer)?, send, recv))
}

/// Why no address led to `name`.
fn unreached(name: &str, e: ReachError) -> ConnectError {
    let tried = match e {
        ReachError::Config(message) => {
            return ConnectError::Failed {
                message,
                fatal: true,
            };
        }
        ReachError::Unreached(tried) => tried,
    };
    // Only a server that has proved its host key can say this. It says so
    // after the handshake, so `greet` is where it shows; should the client
    // ever hear it earlier, it means the same.
    let untrusted = |why: &Unreached| match why {
        Unreached::Connection(e @ quinn::ConnectionError::ApplicationClosed(_)) => {
            Ended::from(e) == Ended::Untrusted
        }
        _ => false,
    };
    if tried.iter().any(|(_, why)| untrusted(why)) {
        return not_trusted(name);
    }
    // Some other server may have one of its addresses for now, on another
    // network say. If that is all there is, dialing again won't help.
    let fatal = !tried.is_empty()
        && tried
            .iter()
            .all(|(_, why)| matches!(why, Unreached::OtherHost(_)));
    let tried: Vec<String> = tried.iter().map(|(a, why)| format!("{a}: {why}")).collect();
    let tried = tried.join("; ");
    ConnectError::Failed {
        message: if fatal {
            format!(
                "not connecting to {name}, which isn't the server this device paired with: \
                 {tried}. If its host key was replaced, pair with it again"
            )
        } else {
            format!("cannot reach {name}: {tried}")
        },
        fatal,
    }
}

/// Why the handshake on an open connection failed, which `ended` meanwhile
/// if the server closed it.
fn refused(name: &str, e: HelloError, ended: Option<Ended>) -> ConnectError {
    match (e, ended) {
        (HelloError::Unsupported(e), _) => ConnectError::Unsupported(e),
        (_, Some(Ended::Untrusted)) => not_trusted(name),
        (_, Some(ended)) => ConnectError::Failed {
            message: format!("{name}: {ended}"),
            fatal: false,
        },
        (e, None) => ConnectError::Failed {
            message: format!("{name}: handshake failed: {e}"),
            fatal: false,
        },
    }
}

fn not_trusted(name: &str) -> ConnectError {
    ConnectError::Failed {
        message: format!(
            "{name} doesn't trust this device any more: it was revoked there. Pair with it again"
        ),
        fatal: true,
    }
}

type Received = Result<Option<Frame>, ReadError>;

/// Forwards the control stream's frames; its end is the connection's. Adds
/// each pane the server answers a `block.subscribe` with to `answered`, once
/// the answer is on its way.
async fn read_control(
    connection: Connection,
    mut control: BufReader<RecvStream>,
    servers: Servers,
    tx: mpsc::Sender<Received>,
    answered: watch::Sender<HashSet<PaneHandle>>,
) {
    loop {
        let next = read_frame(&connection, &mut control).await;
        let mut pane = None;
        if let Ok(Some(Frame::Control(text))) = &next {
            pane = subscribed(text);
            if let Some(rotation) = rotation(text) {
                // A small file. If it can't be written, the person pairs
                // again, as if this client had been away.
                let _ = tokio::task::block_in_place(|| servers.rotated(&rotation));
            }
        }
        let last = !matches!(next, Ok(Some(_)));
        if tx.send(next).await.is_err() || last {
            return;
        }
        if let Some(pane) = pane {
            answered.send_modify(|panes| {
                panes.insert(pane);
            });
        }
    }
}

/// The pane that `text` starts, if it is the answer to a `block.subscribe`.
/// The only other result with a `pane` is `block.unsubscribe`'s, about a pane
/// that was started before.
fn subscribed(text: &str) -> Option<PaneHandle> {
    #[derive(Deserialize)]
    struct Answer {
        result: Started,
    }
    #[derive(Deserialize)]
    struct Started {
        pane: u32,
    }
    let answer: Answer = serde_json::from_str(text).ok()?;
    PaneHandle::new(answer.result.pane)
}

/// What `text` says about a new host key, if anything. Not verified.
fn rotation(text: &str) -> Option<Rotation> {
    if !text.contains(HostKeyRotated::NAME) {
        return None;
    }
    let Ok(Message::Notification(n)) = Message::parse(text) else {
        return None;
    };
    if n.method != HostKeyRotated::NAME {
        return None;
    }
    Rotation::from_params(&n.server_params::<HostKeyRotated>().ok()?).ok()
}

/// Takes the stream the server opens for each pane.
async fn accept_panes(
    connection: Connection,
    tx: mpsc::Sender<Received>,
    answered: watch::Receiver<HashSet<PaneHandle>>,
) {
    // Its end is the connection's, which the control stream reports.
    while let Ok(stream) = connection.accept_uni().await {
        tokio::spawn(read_pane(
            connection.clone(),
            BufReader::new(stream),
            tx.clone(),
            answered.clone(),
        ));
    }
}

/// Forwards a pane's frames, once the answer that names the pane has gone
/// ahead. The stream's end is the pane's, not the connection's.
async fn read_pane(
    connection: Connection,
    mut stream: BufReader<RecvStream>,
    tx: mpsc::Sender<Received>,
    mut answered: watch::Receiver<HashSet<PaneHandle>>,
) {
    let mut own = None;
    loop {
        let next = match read_frame(&connection, &mut stream).await {
            Ok(None) => return,
            Ok(Some(f)) if f.pane().is_none() || own.is_some_and(|own| f.pane() != Some(own)) => {
                Err(ReadError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a {} frame on another pane's stream", f.frame_type()),
                )))
            }
            next => next,
        };
        if let (None, Ok(Some(f))) = (own, &next) {
            own = f.pane();
            // Fails once the control stream is done: nobody will ask for
            // the frame.
            let ready = |panes: &HashSet<PaneHandle>| own.is_some_and(|own| panes.contains(&own));
            if answered.wait_for(ready).await.is_err() {
                return;
            }
        }
        let failed = next.is_err();
        if tx.send(next).await.is_err() || failed {
            return;
        }
    }
}

/// The next frame of a stream; `Ok(None)` at a clean end of it, or once the
/// server has closed the connection because it was done.
async fn read_frame(
    connection: &Connection,
    stream: &mut BufReader<RecvStream>,
) -> Result<Option<Frame>, ReadError> {
    let read = async {
        if stream.fill_buf().await.map_err(ReadError::Io)?.is_empty() {
            return Ok(None);
        }
        let mut header = [0; HEADER_LEN];
        stream
            .read_exact(&mut header)
            .await
            .map_err(ReadError::Io)?;
        let header = Header::parse(&header).map_err(ReadError::Frame)?;
        let mut payload = vec![0; header.len as usize];
        stream
            .read_exact(&mut payload)
            .await
            .map_err(ReadError::Io)?;
        header
            .with_payload(payload)
            .map(Some)
            .map_err(ReadError::Frame)
    };
    match (read.await, connection.close_reason()) {
        (Err(ReadError::Io(_)), Some(why)) => match Ended::from(&why) {
            Ended::Done => Ok(None),
            ended => Err(ReadError::Io(io::Error::other(ended.to_string()))),
        },
        (read, _) => read,
    }
}

struct QuicSource {
    frames: mpsc::Receiver<Received>,
    _network: Arc<Network>,
}

impl FrameSource for QuicSource {
    fn read(&mut self) -> Received {
        self.frames.blocking_recv().unwrap_or(Ok(None))
    }
}

/// Control frames go on the control stream, all others on the input stream,
/// so a key never waits behind a call.
struct QuicSink {
    connection: Connection,
    control: SendStream,
    /// Opened for the first frame that goes on it.
    input: Option<SendStream>,
    network: Arc<Network>,
}

impl Drop for QuicSink {
    /// A client that can't send any more is gone: says so, rather than leave
    /// the server to wait for it.
    fn drop(&mut self) {
        close::connection(&self.connection, close::NORMAL, b"");
    }
}

impl FrameSink for QuicSink {
    fn write(&mut self, frames: &[Frame]) -> io::Result<()> {
        let (mut control, mut input) = (Vec::new(), Vec::new());
        for frame in frames {
            let bytes = match frame {
                Frame::Control(_) => &mut control,
                _ => &mut input,
            };
            frame
                .encode(bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        }
        let Self {
            connection,
            control: control_stream,
            input: input_stream,
            network,
        } = self;
        let send_control = async { control_stream.write_all(&control).await };
        let send_input = async {
            if input.is_empty() {
                return Ok(());
            }
            let stream = match input_stream {
                Some(stream) => stream,
                None => {
                    let stream = connection.open_uni().await?;
                    let _ = stream.set_priority(1);
                    input_stream.insert(stream)
                }
            };
            stream.write_all(&input).await
        };
        network
            .runtime()
            .block_on(async { tokio::try_join!(send_input, send_control) })
            .map(|_| ())
            .map_err(|e| match connection.close_reason() {
                Some(why) => io::Error::other(Ended::from(&why).to_string()),
                None => io::Error::other(e),
            })
    }

    /// The input first: the server is done with the connection as soon as
    /// the control stream ends, and closes it.
    fn finish(&mut self) {
        let Self {
            connection,
            control,
            input,
            network,
        } = self;
        let finished = async {
            if let Some(input) = input
                && input.finish().is_ok()
            {
                let _ = input.stopped().await;
            }
            if control.finish().is_ok() {
                connection.closed().await;
            }
        };
        let _ = network
            .runtime()
            .block_on(async { tokio::time::timeout(FINISH_TIMEOUT, finished).await });
    }
}

#[cfg(test)]
mod tests {
    use baud_auth::pairing::Address;
    use quinn::{ApplicationClose, ConnectionError};

    use super::*;

    #[test]
    fn a_refusal_while_connecting_is_final_whatever_other_addresses_said() {
        let closed = |code: u32| {
            Unreached::Connection(ConnectionError::ApplicationClosed(ApplicationClose {
                error_code: code.into(),
                reason: Default::default(),
            }))
        };
        let why = |all: Vec<Unreached>| {
            let at = |i| Address::parse("10.0.0.1", i).unwrap();
            let tried = (1..).map(at).zip(all).collect();
            match unreached("desk", ReachError::Unreached(tried)) {
                ConnectError::Failed { message, fatal } => (message, fatal),
                e => panic!("{e}"),
            }
        };
        let (message, fatal) = why(vec![Unreached::Timeout, closed(close::UNAUTHORIZED)]);
        assert!(message.contains("doesn't trust this device"), "{message}");
        assert!(fatal);
        let (message, fatal) = why(vec![closed(close::SHUTDOWN)]);
        assert!(message.contains("cannot reach desk"), "{message}");
        assert!(!fatal);
    }
}
