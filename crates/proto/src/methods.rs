//! Control plane methods: each has a name, typed params and a typed result,
//! and the JSON Schemas in `spec/schemas/methods/` are generated from them.
//!
//! So far: the version handshake, the two introspection calls behind
//! `baud api list` and `baud api describe`, the first object methods in
//! [`session`] (sessions, windows and blocks, their layout, focus and
//! labels, and attaching to a session so its windows fit the client), streaming a block's output over the
//! data plane, reading its screen and typing into it ([`block`]), event
//! subscriptions ([`events`]), the trusted devices ([`devices`]) and host
//! key rotation ([`server`]). Their shapes are provisional
//! until protocol version 1; the spec tracks the open questions.
//!
//! The server also sends notifications of its own ([`ServerNotification`]):
//! `client.set_clipboard`, `client.host_key_rotated` and
//! `client.pairing_ended` ([`client`]) and the events of a subscription (`events.event`, `events.lagged`:
//! [`events`]). They get no response and
//! aren't in `api.list`, which lists what clients may call.
//!
//! Naming: `family.verb`, lowercase, words in snake_case (`session.new_split`).
//!
//! Every method declares what it needs from the caller's access scope
//! ([`Method::ACCESS`], an [`Access`]). The constant has no default, so a
//! method that doesn't declare one doesn't compile. The server checks it on
//! every request before the method runs, and `spec/scopes.md`, the table of
//! every method against every scope, is generated from these declarations.

use schemars::{JsonSchema, Schema, schema_for};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::version::{ProtocolVersion, VersionRange};

pub mod block;
pub mod client;
pub mod devices;
pub mod events;
pub mod server;
pub mod session;

/// A control plane method.
pub trait Method {
    /// The wire name, such as `server.hello`.
    const NAME: &'static str;
    /// One line for `baud api list`.
    const SUMMARY: &'static str;
    /// What the caller's scope must grant for the call to run.
    const ACCESS: Access;
    type Params: Serialize + DeserializeOwned + JsonSchema;
    type Result: Serialize + DeserializeOwned + JsonSchema;
}

/// A notification the server sends to a client: no `id` and no response.
/// Its schema is generated like a method's params, under
/// `spec/schemas/notifications/`.
pub trait ServerNotification {
    /// The wire name, such as `client.set_clipboard`.
    const NAME: &'static str;
    /// One line for the spec.
    const SUMMARY: &'static str;
    type Params: Serialize + DeserializeOwned + JsonSchema;
}

/// A server notification's name, summary and params schema.
#[derive(Clone, Copy)]
pub struct NotificationInfo {
    pub name: &'static str,
    pub summary: &'static str,
    pub params_schema: fn() -> Schema,
}

impl NotificationInfo {
    pub fn of<N: ServerNotification>() -> Self {
        NotificationInfo {
            name: N::NAME,
            summary: N::SUMMARY,
            params_schema: || schema_for!(N::Params),
        }
    }
}

/// Every notification the server sends, sorted by name.
pub fn notifications() -> Vec<NotificationInfo> {
    let mut v = vec![
        NotificationInfo::of::<client::SetClipboard>(),
        NotificationInfo::of::<client::HostKeyRotated>(),
        NotificationInfo::of::<client::PairingEnded>(),
        NotificationInfo::of::<events::EventNotification>(),
        NotificationInfo::of::<events::Lagged>(),
    ];
    v.sort_by_key(|n| n.name);
    v
}

/// What a call needs from the caller's access scope: one of the columns of
/// the server security model's scope table, plus [`Access::Connection`] for
/// the calls every authenticated connection may make.
///
/// Which scope grants what is the server's decision (it checks every
/// request, never the client); `spec/scopes.md` shows the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Nothing beyond an authenticated connection: the handshake and
    /// introspection. These reveal nothing about sessions.
    Connection,
    /// Read output and state of sessions ("Read output"). A per-session
    /// grant may, for its own session only.
    Read(Target),
    /// Send input to a block ("Send input"). A per-session grant may with
    /// base scope `input`, in its own session only.
    Input(Target),
    /// Start, close or lay out sessions, windows and blocks ("Start or kill
    /// sessions").
    Sessions,
    /// The server's own API and config ("Server API and config").
    Server,
    /// Pair or revoke devices, or change their scopes.
    Devices,
}

/// Which session a [`Access::Read`] or [`Access::Input`] call touches: what
/// a per-session grant (`session:<uuid>:…`) is checked against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// The block the `block` param names. The server resolves the target
    /// within the grant's session, then checks the block it found is in
    /// it, so no form of target (ID, label, position, suffix) reaches past
    /// the grant.
    BlockParam,
    /// A pane handle this connection got from `block.subscribe`, which
    /// checked the block when it gave the handle out.
    PaneHandle,
    /// The window the `window` param names, resolved within the grant's
    /// session as [`Target::BlockParam`] is.
    WindowParam,
    /// Every session: the server leaves out of the result whatever the
    /// grant doesn't reach.
    Filtered,
    /// The session the `session` param names, resolved within the grant's
    /// session as [`Target::BlockParam`] is.
    SessionParam,
    /// The session this connection attached to with `session.attach`,
    /// which checked it then.
    Attached,
    /// An event subscription this connection got from `events.subscribe`,
    /// which filtered it by the grant when it was made.
    Subscription,
}

/// What an input frame needs: it writes to the pane.
pub const INPUT_FRAME_ACCESS: Access = Access::Input(Target::PaneHandle);
/// What an ack frame needs: it only paces the pane's output.
pub const ACK_FRAME_ACCESS: Access = Access::Read(Target::PaneHandle);
/// What a viewport frame needs: under the size policy, the client's
/// viewport can set the size of the attached session's windows, and so
/// what its programs see, which a viewer may not change.
pub const VIEWPORT_FRAME_ACCESS: Access = Access::Input(Target::Attached);

/// The data plane frames a client sends, by the name `spec/scopes.md`
/// gives them, with what each needs. Output, snapshot and closed frames
/// come from the server only.
pub const DATA_PLANE: &[(&str, Access)] = &[
    ("input frame", INPUT_FRAME_ACCESS),
    ("ack frame", ACK_FRAME_ACCESS),
    ("viewport frame", VIEWPORT_FRAME_ACCESS),
];

/// Params for a method that takes none. Sent as `{}` or left out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoParams {}

/// A program and its version, as each side reports it in the handshake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Software {
    /// Program name, such as `baud-gtk` or `baud-server`.
    pub name: String,
    /// Its release version, such as `0.3.0`. Informational only: peers decide
    /// compatibility by protocol version, never by this.
    pub version: String,
}

/// `server.hello`: the version handshake. The client's first call on every
/// connection.
pub struct Hello;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HelloParams {
    /// The protocol versions the client speaks.
    pub protocol: VersionRange,
    pub client: Software,
    /// How messages are framed after the handshake. Default: `lines`.
    #[serde(default, skip_serializing_if = "Framing::is_lines")]
    pub framing: Framing,
}

/// How a single-stream connection frames its messages once the handshake
/// succeeds. The handshake itself is always one line (see
/// `spec/protocol.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Framing {
    /// One JSON-RPC message per line, and no data plane.
    #[default]
    Lines,
    /// Data plane frames in both directions, the control plane in `control`
    /// frames ([`crate::frame`]). Both sides switch right after the
    /// handshake's response line.
    Frames,
}

impl Framing {
    pub fn is_lines(&self) -> bool {
        *self == Framing::Lines
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HelloResult {
    /// The version both sides use from here on: the highest one in both
    /// ranges.
    #[schemars(range(max = u32::MAX))]
    pub protocol: ProtocolVersion,
    pub server: Software,
    /// The connection's access scope, as authorized_devices writes it:
    /// `full`, `input`, `read-only`, `session:<uuid>:read-only` or
    /// `session:<uuid>:input`. A local socket connection's is `full`. For
    /// clients to hide what they can't do; the server checks every call
    /// whatever the client shows.
    pub scope: String,
    /// Which run of the server this is: an opaque string, made when
    /// the server starts and never used again. While it stays the same, so do the
    /// programs in its blocks, and output offsets a client got on an
    /// earlier connection still count; with another one (or none, from a
    /// server that doesn't say) the client takes a snapshot instead of
    /// resuming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}

impl Method for Hello {
    const NAME: &'static str = "server.hello";
    const ACCESS: Access = Access::Connection;
    const SUMMARY: &'static str = "Agree on a protocol version; the first call on a connection";
    type Params = HelloParams;
    type Result = HelloResult;
}

/// The `data` of an `unsupported_version` error: what the server speaks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnsupportedVersionData {
    pub supported: VersionRange,
}

/// `api.list`: every method this server offers.
pub struct ApiList;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApiListResult {
    pub methods: Vec<MethodSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MethodSummary {
    pub name: String,
    pub summary: String,
}

impl Method for ApiList {
    const NAME: &'static str = "api.list";
    const ACCESS: Access = Access::Connection;
    const SUMMARY: &'static str = "List the methods this server offers";
    type Params = NoParams;
    type Result = ApiListResult;
}

/// `api.describe`: one method's schemas.
pub struct ApiDescribe;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApiDescribeParams {
    /// The method name, such as `server.hello`.
    pub method: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApiDescribeResult {
    pub name: String,
    pub summary: String,
    /// JSON Schema (draft 2020-12) for the method's params.
    pub params: serde_json::Value,
    /// JSON Schema (draft 2020-12) for the method's result.
    pub result: serde_json::Value,
}

impl Method for ApiDescribe {
    const NAME: &'static str = "api.describe";
    const ACCESS: Access = Access::Connection;
    const SUMMARY: &'static str = "Describe one method: its params and result schemas";
    type Params = ApiDescribeParams;
    type Result = ApiDescribeResult;
}

/// A method's name, summary and schemas, without its Rust types.
#[derive(Clone, Copy)]
pub struct MethodInfo {
    pub name: &'static str,
    pub summary: &'static str,
    /// What the caller's scope must grant ([`Method::ACCESS`]).
    pub access: Access,
    pub params_schema: fn() -> Schema,
    pub result_schema: fn() -> Schema,
}

impl MethodInfo {
    pub fn of<M: Method>() -> Self {
        MethodInfo {
            name: M::NAME,
            summary: M::SUMMARY,
            access: M::ACCESS,
            params_schema: || schema_for!(M::Params),
            result_schema: || schema_for!(M::Result),
        }
    }

    pub fn summary(&self) -> MethodSummary {
        MethodSummary {
            name: self.name.to_owned(),
            summary: self.summary.to_owned(),
        }
    }

    pub fn describe(&self) -> ApiDescribeResult {
        ApiDescribeResult {
            name: self.name.to_owned(),
            summary: self.summary.to_owned(),
            params: (self.params_schema)().to_value(),
            result: (self.result_schema)().to_value(),
        }
    }
}

/// Every method in this crate, sorted by name.
pub fn all() -> Vec<MethodInfo> {
    let mut v = vec![
        MethodInfo::of::<Hello>(),
        MethodInfo::of::<ApiList>(),
        MethodInfo::of::<ApiDescribe>(),
        MethodInfo::of::<block::Capture>(),
        MethodInfo::of::<block::MarkViewed>(),
        MethodInfo::of::<block::Scrollback>(),
        MethodInfo::of::<block::SendText>(),
        MethodInfo::of::<block::SetLabel>(),
        MethodInfo::of::<block::Subscribe>(),
        MethodInfo::of::<block::Unsubscribe>(),
        MethodInfo::of::<devices::DevicesAdd>(),
        MethodInfo::of::<devices::DevicesCancelPairing>(),
        MethodInfo::of::<devices::DevicesList>(),
        MethodInfo::of::<devices::DevicesPair>(),
        MethodInfo::of::<devices::DevicesRevoke>(),
        MethodInfo::of::<devices::DevicesSetScope>(),
        MethodInfo::of::<events::Subscribe>(),
        MethodInfo::of::<events::Unsubscribe>(),
        MethodInfo::of::<server::RotateHostKey>(),
        MethodInfo::of::<session::SessionCreate>(),
        MethodInfo::of::<session::SessionList>(),
        MethodInfo::of::<session::Attach>(),
        MethodInfo::of::<session::Detach>(),
        MethodInfo::of::<session::SessionClose>(),
        MethodInfo::of::<session::NewWindow>(),
        MethodInfo::of::<session::SelectWindow>(),
        MethodInfo::of::<session::MoveWindow>(),
        MethodInfo::of::<session::FocusBlock>(),
        MethodInfo::of::<session::SetLabel>(),
        MethodInfo::of::<session::SetWindowLabel>(),
        MethodInfo::of::<session::NewSplit>(),
        MethodInfo::of::<session::ResizeBlock>(),
        MethodInfo::of::<session::CloseBlock>(),
    ];
    v.sort_by_key(|m| m.name);
    v
}

/// Looks up a method by its wire name.
pub fn find(name: &str) -> Option<MethodInfo> {
    all().into_iter().find(|m| m.name == name)
}

/// Whether `name` follows the naming rule: `family.verb` and optionally more
/// dot-separated segments, each lowercase ASCII letters, digits and `_`,
/// starting with a letter.
pub fn is_valid_name(name: &str) -> bool {
    let mut segments = 0;
    for seg in name.split('.') {
        let mut chars = seg.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !first.is_ascii_lowercase()
            || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return false;
        }
        segments += 1;
    }
    segments >= 2
}
