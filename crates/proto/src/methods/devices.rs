//! `devices.*`: the devices the server trusts over the network, as its
//! authorized_devices file lists them. Listing, adding, revoking and
//! rescoping a device all need scope `full` (the local socket has it, which
//! is how a user whose only full device is lost recovers: from a shell on
//! the server).
//!
//! A change is written to authorized_devices before the call returns, and
//! takes effect at once: a revoked or rescoped device's open connections
//! are closed with QUIC application error code 2 before the reply is sent
//! (a rescoped device reconnects with its new scope). Comments and other
//! lines in the file are kept as they were.
//!
//! A device is named by a *device target*: its key's fingerprint as
//! `ssh-keygen -lf` prints it (`SHA256:` and 43 base64 characters), or its
//! label. Labels may repeat; a label several devices share is `ambiguous`,
//! and the error's `data` lists their fingerprints. No match is
//! `not_found`.
//!
//! These methods need the server's network listener: without it the server
//! trusts no device, and they fail with `method_not_found`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Access, Method, NoParams};

/// A trusted device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeviceInfo {
    /// The key's SHA-256 fingerprint, as `ssh-keygen -lf` prints it.
    pub fingerprint: String,
    /// The public key in OpenSSH form: `ssh-ed25519 <base64>` or
    /// `ecdsa-sha2-nistp256 <base64>`.
    pub key: String,
    pub label: String,
    /// `full`, `input`, `read-only`, `session:<uuid>:read-only` or
    /// `session:<uuid>:input`.
    pub scope: String,
    /// When the device was added, `YYYY-MM-DD`.
    pub added: String,
    /// How many network connections the device has open now.
    #[schemars(range(max = u32::MAX))]
    pub connections: u32,
}

/// The `data` of an `ambiguous` error from a device target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AmbiguousDeviceData {
    /// The fingerprints of the devices the label matched.
    pub fingerprints: Vec<String>,
}

// ---- devices.list ----

/// `devices.list`: every device the server trusts now.
pub struct DevicesList;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DevicesListResult {
    /// In the order of the file.
    pub devices: Vec<DeviceInfo>,
}

impl Method for DevicesList {
    const NAME: &'static str = "devices.list";
    const SUMMARY: &'static str = "List the devices this server trusts";
    const ACCESS: Access = Access::Devices;
    type Params = NoParams;
    type Result = DevicesListResult;
}

// ---- devices.add ----

/// `devices.add`: trust a device key, given over a channel the user
/// already trusts (pasted over SSH, say). Pairing (`baud pair`) is the
/// usual way; this is for a device that can't scan a code, and for
/// recovery.
pub struct DevicesAdd;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DevicesAddParams {
    /// The public key in OpenSSH form, `<type> <base64>`, optionally
    /// followed by a comment (as in a `.pub` file), which is ignored. An
    /// Ed25519 or P-256 key only. A key the file already mentions is
    /// `invalid_params`.
    pub key: String,
    /// The device's label: 1 to 64 characters, no control characters and
    /// no leading or trailing blanks. May repeat another device's.
    pub label: String,
    /// What the device may do: `full`, `input`, `read-only`,
    /// `session:<uuid>:read-only` or `session:<uuid>:input`.
    pub scope: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DevicesAddResult {
    pub device: DeviceInfo,
}

impl Method for DevicesAdd {
    const NAME: &'static str = "devices.add";
    const SUMMARY: &'static str = "Trust a device key with a label and a scope";
    const ACCESS: Access = Access::Devices;
    type Params = DevicesAddParams;
    type Result = DevicesAddResult;
}

// ---- devices.revoke ----

/// `devices.revoke`: stop trusting a device. Its line goes, and its open
/// connections are closed (code 2) before the reply. Only a trusted
/// device can be named: a key the file refuses (on a rejected line, or on
/// more than one line) is trusted by no one already, and is cleaned up by
/// editing the file.
pub struct DevicesRevoke;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DevicesRevokeParams {
    /// The device: a fingerprint or a label.
    pub device: String,
}

/// What a revoke or a rescope did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeviceChanged {
    /// The device as it is now (for a revoke: as it was, with
    /// `connections` 0).
    pub device: DeviceInfo,
    /// How many of its connections were closed.
    #[schemars(range(max = u32::MAX))]
    pub closed: u32,
}

impl Method for DevicesRevoke {
    const NAME: &'static str = "devices.revoke";
    const SUMMARY: &'static str = "Stop trusting a device and close its connections";
    const ACCESS: Access = Access::Devices;
    type Params = DevicesRevokeParams;
    type Result = DeviceChanged;
}

// ---- devices.set_scope ----

/// `devices.set_scope`: change what a device may do. Its open connections
/// are closed (code 2) before the reply, since a connection's scope is
/// fixed for its life; it reconnects with the new one. Setting the scope
/// it already has changes nothing and closes nothing.
pub struct DevicesSetScope;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DevicesSetScopeParams {
    /// The device: a fingerprint or a label.
    pub device: String,
    /// The new scope, as for `devices.add`.
    pub scope: String,
}

impl Method for DevicesSetScope {
    const NAME: &'static str = "devices.set_scope";
    const SUMMARY: &'static str = "Change a device's scope and reconnect it";
    const ACCESS: Access = Access::Devices;
    type Params = DevicesSetScopeParams;
    type Result = DeviceChanged;
}
