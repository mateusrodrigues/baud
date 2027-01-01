//! Pairing this device with a server, from the link a server that is
//! pairing shows (`baud pair`, as a QR code or text), or from its address
//! and the code's twelve words. [`join`] is all an app needs; what goes
//! over the network is in [`baud_transport::pairing`].

use std::fmt;
use std::sync::Arc;

use baud_auth::Fingerprint;
use baud_auth::authorized_devices::Label;
use baud_transport::pairing as wire;

pub use baud_auth::pairing::{
    Address, AddressError, Code, Confirmation, Link, LinkError, WORDS, WordsError, count_words,
};
pub use baud_transport::pairing::{ConnectFailure, Invitation, PairError, Paired};

use crate::servers::{Name, SavedServer, Servers, StoreError};

/// The port of an address that names none.
pub const DEFAULT_PORT: u16 = baud_transport::DEFAULT_PORT;

/// A server this device has just paired with.
#[derive(Clone, Debug)]
pub struct Joined {
    /// The server as it was saved.
    pub server: SavedServer,
    /// What the server said, and the digits to show next to its own.
    pub paired: Paired,
    /// This device's key, as the server lists it.
    pub device: Fingerprint,
}

/// Why this device didn't pair.
#[derive(Debug)]
pub enum JoinError {
    /// This device's key or its servers can't be used. Nothing was sent.
    Store(StoreError),
    /// Not a label a device can have. Nothing was sent.
    Label(String),
    Pair(PairError),
    /// The server trusts this device now, but it couldn't be saved here.
    NotSaved(StoreError),
}

impl fmt::Display for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(e) => e.fmt(f),
            Self::Label(e) => write!(f, "invalid label: {e}"),
            Self::Pair(e) => e.fmt(f),
            Self::NotSaved(e) => write!(
                f,
                "the server trusts this device now, but it can't be saved here: {e}"
            ),
        }
    }
}

impl std::error::Error for JoinError {}

/// Pairs this device with the server `invitation` came from, and saves the
/// server in `servers`: as `name`, or if there is none, after what the
/// server calls itself. The server will call this device `label`, unless
/// whoever started the pairing chose another.
///
/// Blocks for up to about 20 seconds. Everything on this side is checked
/// before the code is used.
pub fn join(
    servers: &Servers,
    invitation: &Invitation,
    label: &str,
    name: Option<&str>,
) -> Result<Joined, JoinError> {
    if let Some(name) = name
        && !crate::servers::is_valid_name(name)
    {
        return Err(JoinError::Store(StoreError::Name(name.to_owned())));
    }
    Label::new(label).map_err(|e| JoinError::Label(e.to_string()))?;
    servers.list().map_err(JoinError::Store)?;
    let device = servers.device_key().map_err(JoinError::Store)?;
    let fingerprint = device.public_key().fingerprint();

    let setup = |e: std::io::Error| JoinError::Pair(PairError::Setup(e.to_string()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(setup)?;
    let paired = runtime.block_on(wire::pair(Arc::new(device), invitation, label));
    // Not dropped, which would wait for a name lookup that is still running.
    runtime.shutdown_background();
    let paired = paired.map_err(JoinError::Pair)?;

    // The address that worked first, then the others: the server may be
    // somewhere else tomorrow.
    let mut addresses = vec![paired.address.clone()];
    for a in &invitation.addresses {
        if !addresses.contains(a) {
            addresses.push(a.clone());
        }
    }
    let name = name.map_or(Name::Like(&paired.server), Name::Exactly);
    let server = servers
        .save(paired.host.clone(), addresses, name)
        .map_err(JoinError::NotSaved)?;
    Ok(Joined {
        server,
        paired,
        device: fingerprint,
    })
}

/// What to call this device: its host name, made to fit a label's rules.
pub fn this_device() -> String {
    let name = host_name();
    let name = name.trim().trim_end_matches(".local");
    match Label::new(name) {
        Ok(label) => label.as_str().to_owned(),
        Err(_) => "Baud client".to_owned(),
    }
}

#[cfg(unix)]
fn host_name() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// Windows sets it for every process.
#[cfg(windows)]
fn host_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}
