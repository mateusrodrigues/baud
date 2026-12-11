//! The network listener's pieces that don't depend on the main loop: its
//! configuration, who a connection is ([`Authority`]), the trusted devices
//! ([`devices`]) and the server's host key ([`host_key`]). The QUIC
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
//!   any JSON-RPC is read.
//! - **Every connection re-checked.** A resumed TLS session skips the
//!   verifier, so the key the session restores is looked up again, on
//!   every connection, before the control stream is even accepted.
//! - **Revocation.** The file is re-read when it changes (polled, every
//!   [`NetworkConfig::reload_interval`]). A key that is gone, or whose
//!   scope changed, can't connect from then on, and its open connections
//!   are closed (a changed scope reconnects with the new one). `baud
//!   devices revoke` and its one-second guarantee are #56's.
//! - **Conservative authority until #55.** See [`Authority::check`].
//!
//! [`DaemonConfig::network`]: crate::daemon::DaemonConfig::network

pub mod devices;
pub mod host_key;

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use baud_auth::{PublicKey, Scope};
use baud_proto::methods::{ApiDescribe, ApiList, Hello, Method};
use baud_proto::{ErrorCode, ErrorObject};

pub use baud_transport::DEFAULT_PORT;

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
}

impl NetworkConfig {
    /// A config on [`DEFAULT_BIND`], checking authorized_devices every
    /// second.
    pub fn new(authorized_devices: impl Into<PathBuf>, host_key: impl Into<PathBuf>) -> Self {
        Self {
            bind: DEFAULT_BIND,
            authorized_devices: authorized_devices.into(),
            host_key: host_key.into(),
            reload_interval: Duration::from_secs(1),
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
/// when the connection is accepted and fixed for its life.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Authority {
    /// The local socket: its peer credentials matched the server's user,
    /// who may do anything.
    Local,
    /// A network connection, authenticated by a device key.
    Device(Device),
}

impl Authority {
    /// Whether a call to `method` may go ahead.
    ///
    /// The scope checker (#55) will decide this per method for every scope.
    /// Until it lands, the rule is conservative and fails closed:
    ///
    /// - The local socket may make every call.
    /// - A device with scope `full` may make every call: `full` grants
    ///   everything, the server API included, so this gives no device more
    ///   than its scope.
    /// - Any other scope (`input`, `read-only`, `session:<uuid>:...`) may
    ///   make only the handshake and the introspection calls (`api.list`,
    ///   `api.describe`), which read nothing from sessions; everything
    ///   else is refused with `permission_denied`. That is less than those
    ///   scopes grant, never more: telling which blocks belong to a
    ///   granted session, and which calls only read, is #55's job.
    ///
    /// The list is an allowlist, so a method added later is refused to
    /// narrow scopes until #55 says otherwise.
    pub fn check(&self, method: &str) -> Result<(), ErrorObject> {
        const ALWAYS: &[&str] = &[Hello::NAME, ApiList::NAME, ApiDescribe::NAME];
        match self {
            Self::Local => Ok(()),
            Self::Device(d) if d.scope == Scope::Full => Ok(()),
            Self::Device(_) if ALWAYS.contains(&method) => Ok(()),
            Self::Device(d) => Err(ErrorObject::new(
                ErrorCode::PermissionDenied,
                format!(
                    "this device's scope ({}) doesn't allow {method} on a network connection yet",
                    d.scope
                ),
            )),
        }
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

    #[test]
    fn local_and_full_may_call_everything() {
        for m in methods::all() {
            Authority::Local.check(m.name).unwrap();
            device("full").check(m.name).unwrap();
        }
        // Unknown methods too: dispatch answers those.
        device("full").check("no.such.method").unwrap();
    }

    #[test]
    fn narrower_scopes_get_introspection_only() {
        let scopes = [
            "input",
            "read-only",
            "session:0192c7a0-0000-7000-8000-000000000001:input",
            "session:0192c7a0-0000-7000-8000-000000000001:read-only",
        ];
        for scope in scopes {
            let a = device(scope);
            for m in methods::all() {
                let allowed = a.check(m.name).is_ok();
                let introspection =
                    [Hello::NAME, ApiList::NAME, ApiDescribe::NAME].contains(&m.name);
                assert_eq!(allowed, introspection, "{scope} {}", m.name);
                if !allowed {
                    assert_eq!(
                        a.check(m.name).unwrap_err().code,
                        ErrorCode::PermissionDenied
                    );
                }
            }
            assert!(a.check("no.such.method").is_err());
        }
    }
}
