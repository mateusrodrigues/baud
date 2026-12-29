//! The network listener's pieces that don't depend on the main loop: its
//! configuration, who a connection is ([`Authority`]), the trusted devices
//! ([`devices`]), the server's host key ([`host_key`]) and the open
//! pairing, if any ([`pairing`]). The QUIC
//! listener itself runs inside the daemon (`daemon::quic`), since it hands
//! each connection to the same code that serves the local socket.
//!
//! # The rules it keeps
//!
//! - **Off unless asked for.** [`DaemonConfig::network`] is `None` by
//!   default; the `baud-server` binary turns it on only with `--quic` or
//!   `--quic-listen`. Its address defaults to loopback, so turning it on
//!   never exposes the server to the network by accident.
//! - **No network listener without key authentication.** The listener
//!   doesn't start without an authorized_devices file it can read (an
//!   empty one starts, and lets nobody in); there is no anonymous mode
//!   (#63). Mutual TLS 1.3 refuses every key the file doesn't list before
//!   any JSON-RPC is read. The one exception is a device that is pairing:
//!   only while a pairing the user opened is, on a connection that can do
//!   nothing else, and it must prove that it has the single-use code.
//! - **Every connection re-checked.** A resumed TLS session skips the
//!   verifier, so the key the session restores is looked up again, on
//!   every connection, before the control stream is even accepted.
//! - **Revocation within a second.** `devices.revoke` and
//!   `devices.set_scope` (`baud devices`) change the file and close the
//!   device's open connections before they return. A hand edit is noticed
//!   by polling the file, every [`NetworkConfig::reload_interval`] (250
//!   ms by default). Either way a key that is gone, or whose scope
//!   changed, can't connect from then on, its open connections are closed
//!   with code 2 (a changed scope reconnects with the new one), and what
//!   they had sent but the server hadn't handled yet is dropped.
//! - **Every request checked against the device's scope** ([`scopes`]),
//!   on the server, before the method runs. See [`Authority::permit`].
//!
//! [`DaemonConfig::network`]: crate::daemon::DaemonConfig::network

pub mod devices;
pub mod host_key;
pub mod pairing;
pub mod scopes;

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use baud_auth::{PublicKey, Scope};
use baud_proto::methods::Access;
use baud_proto::{ErrorCode, ErrorObject};

pub use baud_transport::DEFAULT_PORT;
pub use scopes::Reach;

/// The address the QUIC listener binds unless told otherwise: loopback, on
/// the default port. Listening on the network takes an explicit address.
pub const DEFAULT_BIND: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_PORT);

/// The network listener's configuration.
#[derive(Clone, Debug)]
pub struct NetworkConfig {
    /// The UDP address QUIC listens on.
    pub bind: SocketAddr,
    /// The file of trusted device keys. It must exist and be readable for
    /// the listener to start.
    pub authorized_devices: PathBuf,
    /// The server's host key, created (Ed25519) if it doesn't exist.
    pub host_key: PathBuf,
    /// How often authorized_devices is checked for changes.
    pub reload_interval: Duration,
    /// How long a pairing stays open ([`pairing::LIFETIME`]).
    pub pairing_lifetime: Duration,
}

impl NetworkConfig {
    /// A config on [`DEFAULT_BIND`], checking authorized_devices every
    /// 250 ms, so a hand edit takes effect well within a second.
    pub fn new(authorized_devices: impl Into<PathBuf>, host_key: impl Into<PathBuf>) -> Self {
        Self {
            bind: DEFAULT_BIND,
            authorized_devices: authorized_devices.into(),
            host_key: host_key.into(),
            reload_interval: Duration::from_millis(250),
            pairing_lifetime: pairing::LIFETIME,
        }
    }
}

/// A device that authenticated with its key.
#[derive(Clone, PartialEq, Eq)]
pub struct Device {
    pub key: PublicKey,
    /// Its label in authorized_devices.
    pub label: String,
    pub scope: Scope,
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Device({:?}, {}, scope {})",
            self.label,
            self.key.fingerprint(),
            self.scope
        )
    }
}

/// Who is on the other end of a connection, and so what it may do. Set
/// when the connection is accepted and fixed for its life: a device whose
/// scope changes is disconnected and reconnects with the new one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Authority {
    /// The local socket: its peer credentials matched the server's user.
    /// It has scope `full`, as the security model says: local socket
    /// access already means the same user, who could run anything anyway.
    Local,
    /// A network connection, authenticated by a device key.
    Device(Device),
}

impl Authority {
    /// The scope the connection's calls are checked against.
    pub fn scope(&self) -> Scope {
        match self {
            Self::Local => Scope::Full,
            Self::Device(d) => d.scope,
        }
    }

    /// Whether a call that needs `access` may go ahead, and if so what it
    /// may reach. The refusal is `permission_denied` naming only the scope
    /// and the call, nothing about any session.
    pub fn permit(&self, access: Access, call: &str) -> Result<Reach, ErrorObject> {
        scopes::decide(self.scope(), access).ok_or_else(|| {
            ErrorObject::new(
                ErrorCode::PermissionDenied,
                format!("scope {} doesn't allow {call}", self.scope()),
            )
        })
    }
}

/// What the network listener has done, for logs and tests.
#[derive(Debug, Default)]
pub struct NetworkStats {
    /// Handshakes that completed.
    pub handshakes: AtomicU64,
    /// Handshakes that failed, a refused key included (but not one the
    /// server itself ended, as the re-check does).
    pub failed_handshakes: AtomicU64,
    /// Keys the TLS verifier refused (included in `failed_handshakes`).
    pub refused_by_verifier: AtomicU64,
    /// Connections whose key the re-check refused: a resumed session of a
    /// device no longer authorized, refused on its ClientHello.
    pub refused_by_recheck: AtomicU64,
    /// Connections handed to the control plane.
    pub served: AtomicU64,
    /// Connections whose resync request (QUIC 0-RTT) was acted on before
    /// their handshake had completed.
    pub early_resyncs: AtomicU64,
    /// Connections that sent something other than a resync request before
    /// their handshake had completed. It waited for the handshake, and was
    /// thrown away if the handshake failed.
    pub early_held: AtomicU64,
    /// Times authorized_devices was loaded after the start.
    pub reloads: AtomicU64,
    /// Open connections closed because their device was revoked or its
    /// scope changed.
    pub closed_by_reload: AtomicU64,
    /// Devices that paired.
    pub paired: AtomicU64,
    /// Requests on pairing connections that were refused.
    pub refused_pairings: AtomicU64,
}

impl NetworkStats {
    pub fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::SeqCst)
    }

    pub(crate) fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_auth::{KeyAlgorithm, SigningKey};
    use baud_proto::methods;

    fn device(scope: &str) -> Authority {
        let key = SigningKey::generate(KeyAlgorithm::Ed25519).unwrap();
        Authority::Device(Device {
            key: key.public_key().clone(),
            label: "test".into(),
            scope: scope.parse().unwrap(),
        })
    }

    /// The local socket is full scope: every method, every session.
    #[test]
    fn local_is_full() {
        assert_eq!(Authority::Local.scope(), Scope::Full);
        for m in methods::all() {
            assert_eq!(Authority::Local.permit(m.access, m.name), Ok(Reach::All));
            assert_eq!(device("full").permit(m.access, m.name), Ok(Reach::All));
        }
    }

    #[test]
    fn refusal_is_permission_denied() {
        let e = device("read-only")
            .permit(Access::Sessions, "session.create")
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::PermissionDenied);
        assert_eq!(e.message, "scope read-only doesn't allow session.create");
    }
}
