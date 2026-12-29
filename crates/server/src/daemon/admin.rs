//! The calls that change the network listener rather than the model: the
//! trusted devices (`devices.*`) and the host key
//! (`server.rotate_host_key`). The main loop runs them, since a rotation
//! tells every frames connection, and only the main loop knows them.
//!
//! `devices.*` change authorized_devices through
//! [`Devices`](crate::network::devices::Devices), which closes a revoked
//! or rescoped device's connections before the call returns. Without the
//! listener there are no trusted devices and no host key, and every one of
//! these calls is `method_not_found`.
//!
//! `devices.pair` opens a pairing ([`Pairing`](crate::network::pairing)),
//! which the listener then lets one device use (`quic::enroll_on`). It
//! belongs to the connection that called it, which hears how it ended.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use baud_auth::authorized_devices::edit::EditError;
use baud_auth::authorized_devices::{Date, Label};
use baud_auth::pairing::{Address, Code, Link, MAX_ADDRESSES};
use baud_auth::{Entry, PublicKey, Scope};
use baud_proto::frame::Frame;
use baud_proto::methods::client::{HostKeyRotated, PairingEnded, PairingEndedParams};
use baud_proto::methods::devices::{
    AmbiguousDeviceData, DeviceChanged, DeviceInfo, DevicesAdd, DevicesAddParams, DevicesAddResult,
    DevicesCancelPairing, DevicesCancelPairingResult, DevicesList, DevicesListResult, DevicesPair,
    DevicesPairParams, DevicesPairResult, DevicesRevoke, DevicesRevokeParams, DevicesSetScope,
    DevicesSetScopeParams,
};
use baud_proto::methods::server::{RotateHostKey, RotateHostKeyResult};
use baud_proto::methods::{Method, NoParams};
use baud_proto::{ErrorCode, ErrorObject, Notification};
use serde::Serialize;

use super::clipboard::Recipient;
use super::conn::Cutoff;
use super::core::CallResult;
use super::data::Outbox;
use super::log;
use super::quic::Admin;
use crate::model::ClientId;
use crate::network::devices::{ChangeError, FindError};
use crate::network::pairing::{self, Offer};

/// The admin calls, with their typed params.
pub(super) enum AdminCall {
    DevicesList,
    DevicesAdd(DevicesAddParams),
    DevicesRevoke(DevicesRevokeParams),
    DevicesSetScope(DevicesSetScopeParams),
    DevicesPair(DevicesPairParams, PairingOwner),
    DevicesCancelPairing(ClientId),
    RotateHostKey(NoParams),
}

/// The connection a pairing belongs to.
pub(super) struct PairingOwner {
    pub(super) client: ClientId,
    /// Where it hears how the pairing ended.
    pub(super) outbox: Arc<Outbox>,
    /// Set if its device is revoked: then the pairing is worth nothing.
    pub(super) cutoff: Cutoff,
}

impl AdminCall {
    fn name(&self) -> &'static str {
        match self {
            Self::DevicesList => DevicesList::NAME,
            Self::DevicesAdd(_) => DevicesAdd::NAME,
            Self::DevicesRevoke(_) => DevicesRevoke::NAME,
            Self::DevicesSetScope(_) => DevicesSetScope::NAME,
            Self::DevicesPair(..) => DevicesPair::NAME,
            Self::DevicesCancelPairing(_) => DevicesCancelPairing::NAME,
            Self::RotateHostKey(_) => RotateHostKey::NAME,
        }
    }
}

/// Runs `call` on the listener `admin` (none if it is off). A rotation's
/// notification goes to every connection in `recipients`.
pub(super) fn call(
    admin: Option<&Admin>,
    call: AdminCall,
    recipients: &HashMap<ClientId, Recipient>,
) -> CallResult {
    let Some(admin) = admin else {
        return Err(ErrorObject::new(
            ErrorCode::MethodNotFound,
            format!(
                "{} needs the network listener: without it this server trusts no device \
                 (start it with --quic)",
                call.name()
            ),
        ));
    };
    match call {
        AdminCall::DevicesList => {
            let devices = admin
                .devices
                .list()
                .into_iter()
                .map(|l| info(&l.entry, l.connections))
                .collect();
            json(&DevicesListResult { devices })
        }
        AdminCall::DevicesAdd(p) => {
            let entry = Entry {
                key: parse_key(&p.key)?,
                label: Label::new(p.label)
                    .map_err(|e| invalid_params(format!("invalid label: {e}")))?,
                scope: parse_scope(&p.scope)?,
                added: today(),
                push: None,
                line: 0,
            };
            admin.devices.add(&entry).map_err(change_error)?;
            log(format_args!(
                "trusting device {:?} ({}) with scope {}",
                entry.label.as_str(),
                entry.key.fingerprint(),
                entry.scope
            ));
            json(&DevicesAddResult {
                device: info(&entry, 0),
            })
        }
        AdminCall::DevicesRevoke(p) => {
            let entry = admin
                .devices
                .find(&p.device)
                .map_err(|e| find_error(&p.device, e))?;
            let closed = admin.devices.revoke(&entry.key).map_err(change_error)?;
            log(format_args!(
                "revoked device {:?} ({}); closed {closed} connections",
                entry.label.as_str(),
                entry.key.fingerprint()
            ));
            json(&DeviceChanged {
                device: info(&entry, 0),
                closed: count(closed),
            })
        }
        AdminCall::DevicesSetScope(p) => {
            let scope = parse_scope(&p.scope)?;
            let mut entry = admin
                .devices
                .find(&p.device)
                .map_err(|e| find_error(&p.device, e))?;
            let closed = admin
                .devices
                .set_scope(&entry.key, scope)
                .map_err(change_error)?;
            if entry.scope != scope {
                log(format_args!(
                    "device {:?} ({}) now has scope {scope}; closed {closed} connections",
                    entry.label.as_str(),
                    entry.key.fingerprint()
                ));
            }
            entry.scope = scope;
            let connections = admin.devices.connections(&entry.key);
            json(&DeviceChanged {
                device: info(&entry, connections),
                closed: count(closed),
            })
        }
        AdminCall::DevicesPair(p, owner) => pair(admin, p, owner),
        AdminCall::DevicesCancelPairing(client) => {
            if !admin.pairing.cancel(client) {
                return Err(ErrorObject::new(
                    ErrorCode::NotFound,
                    "this connection has no pairing open",
                ));
            }
            log(format_args!("pairing cancelled"));
            json(&DevicesCancelPairingResult {})
        }
        AdminCall::RotateHostKey(NoParams {}) => {
            let rotation = admin
                .rotate_host_key()
                .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e))?;
            let params = rotation.to_params();
            let text = serde_json::to_string(&Notification::server::<HostKeyRotated>(&params))
                .expect("a notification serializes");
            let frame = Frame::Control(text)
                .to_bytes()
                .expect("a host key notification fits in a frame");
            let notified = recipients
                .values()
                .filter(|r| r.outbox.push_control(frame.clone()))
                .count();
            json(&RotateHostKeyResult {
                key: rotation.key.to_openssh(),
                fingerprint: rotation.key.fingerprint().to_string(),
                previous: rotation.previous.to_openssh(),
                previous_fingerprint: rotation.previous.fingerprint().to_string(),
                notified: count(notified),
            })
        }
    }
}

/// Opens a pairing for `owner`.
fn pair(admin: &Admin, p: DevicesPairParams, owner: PairingOwner) -> CallResult {
    let scope = parse_scope(&p.scope)?;
    let label = p
        .label
        .map(Label::new)
        .transpose()
        .map_err(|e| invalid_params(format!("invalid label: {e}")))?;
    let addresses = pairing_addresses(admin, &p.addresses)?;
    let code =
        Code::generate().map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))?;
    let link = Link {
        addresses,
        host: admin.host_key().fingerprint(),
        code: code.clone(),
    };
    let PairingOwner {
        client,
        outbox,
        cutoff,
    } = owner;
    let offer = Offer {
        code,
        scope,
        label,
        owner: client,
        allowed: Box::new(move || !cutoff.is_cut()),
        report: Box::new(move |ended| {
            outbox.push_control(pairing_ended(&ended));
        }),
    };
    let now = Instant::now();
    if !admin.open_pairing(offer, now) {
        return Err(ErrorObject::new(
            ErrorCode::InvalidRequest,
            "another pairing is open: finish or close it first",
        ));
    }
    log(format_args!(
        "pairing opened for a device with scope {scope}, for {} s",
        admin.pairing_lifetime.as_secs()
    ));
    json(&DevicesPairResult {
        link: link.to_text().to_string(),
        words: link.code.to_words().to_string(),
        addresses: link.addresses.iter().map(ToString::to_string).collect(),
        fingerprint: link.host.to_string(),
        scope: scope.to_string(),
        expires_in: u32::try_from(admin.pairing_lifetime.as_secs()).unwrap_or(u32::MAX),
    })
}

/// The addresses for the link: those the caller gave, or else those found.
fn pairing_addresses(admin: &Admin, given: &[String]) -> Result<Vec<Address>, ErrorObject> {
    let bound = admin.local_addr().map_err(|e| {
        ErrorObject::new(
            ErrorCode::InternalError,
            format!("cannot tell the listener's address: {e}"),
        )
    })?;
    if given.len() > MAX_ADDRESSES {
        return Err(invalid_params(format!("at most {MAX_ADDRESSES} addresses")));
    }
    if !given.is_empty() {
        return given
            .iter()
            .map(|text| {
                Address::parse(text, bound.port())
                    .map_err(|e| invalid_params(format!("{text:?}: {e}")))
            })
            .collect();
    }
    let interfaces = pairing::interfaces().unwrap_or_else(|e| {
        log(format_args!("cannot list the network interfaces: {e}"));
        Vec::new()
    });
    let found = pairing::reachable(bound, &interfaces);
    if found.is_empty() {
        return Err(ErrorObject::new(
            ErrorCode::InvalidRequest,
            "this machine has no network address another device could use; name one",
        ));
    }
    Ok(found)
}

/// The `client.pairing_ended` control frame, encoded.
fn pairing_ended(params: &PairingEndedParams) -> Vec<u8> {
    let text = serde_json::to_string(&Notification::server::<PairingEnded>(params))
        .expect("a notification serializes");
    Frame::Control(text)
        .to_bytes()
        .expect("a pairing notification fits in a frame")
}

pub(super) fn info(e: &Entry, connections: u32) -> DeviceInfo {
    DeviceInfo {
        fingerprint: e.key.fingerprint().to_string(),
        key: e.key.to_openssh(),
        label: e.label.as_str().to_owned(),
        scope: e.scope.to_string(),
        added: e.added.to_string(),
        connections,
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// `<type> <base64>`, and maybe a comment after it, as in a `.pub` file.
fn parse_key(text: &str) -> Result<PublicKey, ErrorObject> {
    let mut words = text.split_ascii_whitespace();
    let (Some(type_name), Some(b64)) = (words.next(), words.next()) else {
        return Err(invalid_params(
            "the key must be `<type> <base64>`, as in a .pub file",
        ));
    };
    PublicKey::from_openssh(type_name, b64).map_err(|e| invalid_params(format!("invalid key: {e}")))
}

fn parse_scope(text: &str) -> Result<Scope, ErrorObject> {
    text.parse()
        .map_err(|e| invalid_params(format!("invalid scope {text:?}: {e}")))
}

/// Today's date in UTC, for `added=`.
pub(super) fn today() -> Date {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86_400);
    Date::from_unix_days(i64::try_from(days).unwrap_or(0))
        .or_else(|| Date::new(1970, 1, 1))
        .expect("1970-01-01 is a date")
}

fn find_error(target: &str, e: FindError) -> ErrorObject {
    match e {
        FindError::NotFound => ErrorObject::new(
            ErrorCode::NotFound,
            format!("no trusted device has the fingerprint or label {target:?}"),
        ),
        FindError::Ambiguous(fps) => {
            let fingerprints: Vec<String> = fps.iter().map(ToString::to_string).collect();
            let data = AmbiguousDeviceData {
                fingerprints: fingerprints.clone(),
            };
            ErrorObject::new(
                ErrorCode::Ambiguous,
                format!(
                    "{} devices are labelled {target:?}; name one by its fingerprint: {}",
                    fingerprints.len(),
                    fingerprints.join(", ")
                ),
            )
            .with_data(serde_json::to_value(data).expect("serializes"))
        }
    }
}

fn change_error(e: ChangeError) -> ErrorObject {
    match e {
        ChangeError::Edit(EditError::AlreadyListed { line }) => invalid_params(format!(
            "the key is already in authorized_devices, on line {line}"
        )),
        // The device went between the lookup and the edit (a hand edit).
        ChangeError::Edit(EditError::NotListed) => ErrorObject::new(
            ErrorCode::NotFound,
            "the device is no longer in authorized_devices",
        ),
        other => ErrorObject::new(
            ErrorCode::InternalError,
            format!("cannot change authorized_devices: {other}"),
        ),
    }
}

fn invalid_params(message: impl Into<String>) -> ErrorObject {
    ErrorObject::new(ErrorCode::InvalidParams, message)
}

fn json<T: Serialize>(value: &T) -> CallResult {
    serde_json::to_value(value).map_err(|e| {
        ErrorObject::new(
            ErrorCode::InternalError,
            format!("cannot encode result: {e}"),
        )
    })
}
