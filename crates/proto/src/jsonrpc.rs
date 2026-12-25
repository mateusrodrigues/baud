//! The JSON-RPC 2.0 envelope the control plane uses.
//!
//! These types follow <https://www.jsonrpc.org/specification>: a request has
//! an `id` and expects one response, a notification has no `id` and expects
//! none, and a response carries exactly one of `result` or `error`.
//!
//! Params and results are kept as [`serde_json::Value`] here. Each method's
//! typed params and result live in [`crate::methods`]; use
//! [`Request::call`] and [`Response::into_result`] to move between the two.

use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{self, DeserializeOwned, Deserializer};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::ErrorCode;
use crate::methods::{Method, ServerNotification};
use crate::strict;

/// The `"jsonrpc": "2.0"` member every message carries. Any other value is
/// rejected when parsing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct V2;

impl Serialize for V2 {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("2.0")
    }
}

impl<'de> Deserialize<'de> for V2 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = Cow::<str>::deserialize(d)?;
        if s == "2.0" {
            Ok(V2)
        } else {
            Err(de::Error::invalid_value(
                de::Unexpected::Str(&s),
                &"the string \"2.0\"",
            ))
        }
    }
}

impl JsonSchema for V2 {
    fn schema_name() -> Cow<'static, str> {
        "JsonRpcVersion".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "JSON-RPC protocol version; always \"2.0\".",
            "const": "2.0"
        })
    }
}

/// A request id: a string or an integer.
///
/// JSON-RPC also allows fractional numbers but discourages them; Baud
/// rejects them, and rejects `null` in a request (a request with a null id is
/// not a request).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Id {
    Number(#[schemars(range(min = i64::MIN, max = i64::MAX))] i64),
    String(String),
}

impl From<i64> for Id {
    fn from(n: i64) -> Self {
        Id::Number(n)
    }
}

impl From<&str> for Id {
    fn from(s: &str) -> Self {
        Id::String(s.to_owned())
    }
}

impl From<String> for Id {
    fn from(s: String) -> Self {
        Id::String(s)
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Id::Number(n) => write!(f, "{n}"),
            Id::String(s) => write!(f, "{s:?}"),
        }
    }
}

/// `params`: JSON-RPC requires a structured value (object or array) when
/// present. Baud's own methods take an object (named params).
fn structured_params<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    match Value::deserialize(d)? {
        v @ (Value::Object(_) | Value::Array(_)) => Ok(Some(v)),
        _ => Err(de::Error::custom("params must be an object or an array")),
    }
}

/// A call that expects a response with the same `id`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(remote = "Self", deny_unknown_fields)]
#[schemars(title = "Request")]
pub struct Request {
    pub jsonrpc: V2,
    pub id: Id,
    pub method: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "structured_params"
    )]
    #[schemars(schema_with = "params_schema")]
    pub params: Option<Value>,
}

impl Request {
    /// A request for method `M` with typed params.
    pub fn call<M: Method>(id: impl Into<Id>, params: &M::Params) -> Self {
        Request {
            jsonrpc: V2,
            id: id.into(),
            method: M::NAME.to_owned(),
            params: params_value(params),
        }
    }

    /// Typed params for method `M`. Fails with `invalid_params` if they don't
    /// fit. Missing params are read as an empty object, so a method whose
    /// params are all optional can be called without any.
    pub fn params<M: Method>(&self) -> Result<M::Params, ErrorObject> {
        parse_params::<M>(&self.params)
    }
}

/// A one-way message: no `id`, no response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(remote = "Self", deny_unknown_fields)]
#[schemars(title = "Notification")]
pub struct Notification {
    pub jsonrpc: V2,
    pub method: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "structured_params"
    )]
    #[schemars(schema_with = "params_schema")]
    pub params: Option<Value>,
}

impl Notification {
    /// A notification for method `M` with typed params.
    pub fn new<M: Method>(params: &M::Params) -> Self {
        Notification {
            jsonrpc: V2,
            method: M::NAME.to_owned(),
            params: params_value(params),
        }
    }

    /// Typed params for method `M`; see [`Request::params`].
    pub fn params<M: Method>(&self) -> Result<M::Params, ErrorObject> {
        parse_params::<M>(&self.params)
    }

    /// The server's notification `N` with typed params.
    pub fn server<N: ServerNotification>(params: &N::Params) -> Self {
        Notification {
            jsonrpc: V2,
            method: N::NAME.to_owned(),
            params: params_value(params),
        }
    }

    /// Typed params for the server's notification `N`, as strictly as
    /// [`params`](Self::params) reads a method's.
    pub fn server_params<N: ServerNotification>(&self) -> Result<N::Params, ErrorObject> {
        let v = self
            .params
            .clone()
            .unwrap_or_else(|| Value::Object(Map::new()));
        strict::from_value(v).map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))
    }
}

fn params_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "description": "Method parameters. Baud's methods take an object (named parameters).",
        "type": ["object", "array"]
    })
}

/// Params that serialize to `null` (such as `()`) aren't allowed by
/// JSON-RPC; leave the member out instead.
fn params_value<P: Serialize>(params: &P) -> Option<Value> {
    match serde_json::to_value(params).expect("params serialize to JSON") {
        Value::Null => None,
        v => Some(v),
    }
}

fn parse_params<M: Method>(params: &Option<Value>) -> Result<M::Params, ErrorObject> {
    let v = params.clone().unwrap_or_else(|| Value::Object(Map::new()));
    strict::from_value(v).map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))
}

/// The answer to a [`Request`]: exactly one of `result` or `error`.
#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub jsonrpc: V2,
    /// The request's id. `None` (serialized as `null`) only when the server
    /// couldn't read the id, as for a parse error.
    pub id: Option<Id>,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Result(Value),
    Error(ErrorObject),
}

impl Response {
    pub fn ok(id: Id, result: Value) -> Self {
        Response {
            jsonrpc: V2,
            id: Some(id),
            outcome: Outcome::Result(result),
        }
    }

    /// A successful response to method `M` with a typed result.
    pub fn result<M: Method>(id: Id, result: &M::Result) -> Self {
        Self::ok(
            id,
            serde_json::to_value(result).expect("result serializes to JSON"),
        )
    }

    pub fn error(id: Option<Id>, error: ErrorObject) -> Self {
        Response {
            jsonrpc: V2,
            id,
            outcome: Outcome::Error(error),
        }
    }

    /// The typed result of method `M`, or the error the server sent. A result
    /// that doesn't fit `M::Result` becomes an `internal_error` on this side.
    pub fn into_result<M: Method>(self) -> Result<M::Result, ErrorObject> {
        match self.outcome {
            Outcome::Result(v) => strict::from_value(v).map_err(|e| {
                ErrorObject::new(
                    ErrorCode::InternalError,
                    format!("bad result for {}: {e}", M::NAME),
                )
            }),
            Outcome::Error(e) => Err(e),
        }
    }
}

impl Serialize for Response {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(3))?;
        m.serialize_entry("jsonrpc", &self.jsonrpc)?;
        m.serialize_entry("id", &self.id)?;
        match &self.outcome {
            Outcome::Result(v) => m.serialize_entry("result", v)?,
            Outcome::Error(e) => m.serialize_entry("error", e)?,
        }
        m.end()
    }
}

/// Maps a present member to `Some`, even when its value is `null`; with
/// `#[serde(default)]` a missing member stays `None`. A `null` result is a
/// valid result.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// A response's `id`: the member is required, its value may be `null`.
/// (`Option` fields are otherwise optional in serde, but not with
/// `deserialize_with` and no `default`.)
fn nullable_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Id>, D::Error> {
    Option::<Id>::deserialize(d)
}

fn present_error<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ErrorObject>, D::Error> {
    ErrorObject::deserialize(d).map(Some)
}

impl<'de> Deserialize<'de> for Response {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            jsonrpc: V2,
            // Required, but may be null.
            #[serde(deserialize_with = "nullable_id")]
            id: Option<Id>,
            #[serde(default, deserialize_with = "present")]
            result: Option<Value>,
            // `"error": null` is an error, not a missing member.
            #[serde(default, deserialize_with = "present_error")]
            error: Option<ErrorObject>,
        }
        let raw: Raw = strict::from_value(Value::deserialize(d)?).map_err(de::Error::custom)?;
        let outcome = match (raw.result, raw.error) {
            (Some(r), None) => Outcome::Result(r),
            (None, Some(e)) => Outcome::Error(e),
            (Some(_), Some(_)) => {
                return Err(de::Error::custom(
                    "a response has either result or error, not both",
                ));
            }
            (None, None) => {
                return Err(de::Error::custom("a response needs result or error"));
            }
        };
        if raw.id.is_none() && matches!(outcome, Outcome::Result(_)) {
            return Err(de::Error::custom("a successful response needs an id"));
        }
        Ok(Response {
            jsonrpc: raw.jsonrpc,
            id: raw.id,
            outcome,
        })
    }
}

impl JsonSchema for Response {
    fn schema_name() -> Cow<'static, str> {
        "Response".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let version = generator.subschema_for::<V2>();
        let id = generator.subschema_for::<Id>();
        let error = generator.subschema_for::<ErrorObject>();
        json_schema!({
            "title": "Response",
            "description": "The answer to a request: exactly one of `result` or `error`. `id` is null only when the request's id couldn't be read.",
            "type": "object",
            "oneOf": [
                {
                    "properties": {
                        "jsonrpc": version,
                        "id": id,
                        "result": true
                    },
                    "required": ["jsonrpc", "id", "result"],
                    "additionalProperties": false
                },
                {
                    "properties": {
                        "jsonrpc": version,
                        "id": { "anyOf": [id, { "type": "null" }] },
                        "error": error
                    },
                    "required": ["jsonrpc", "id", "error"],
                    "additionalProperties": false
                }
            ]
        })
    }
}

/// The `error` member of a failed response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(remote = "Self", deny_unknown_fields)]
#[schemars(title = "Error")]
pub struct ErrorObject {
    pub code: ErrorCode,
    /// A short, human-readable description. Clients match on `code`, never on
    /// this text.
    pub message: String,
    /// Extra detail, shaped per error code. An explicit `null` is kept
    /// apart from a missing member.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub data: Option<Value>,
}

impl ErrorObject {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        ErrorObject {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// An error with the code's default message.
    pub fn from_code(code: ErrorCode) -> Self {
        Self::new(code, code.default_message())
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    /// The `data` member decoded as `T` (such as
    /// [`UnsupportedVersionData`](crate::methods::UnsupportedVersionData)),
    /// accepting structs only as objects, like every other decode in this
    /// crate. `None` if the error carries no `data`.
    pub fn data_as<T: DeserializeOwned>(&self) -> Option<Result<T, serde_json::Error>> {
        self.data.clone().map(strict::from_value)
    }
}

impl fmt::Display for ErrorObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}): {}",
            self.code.name(),
            self.code.code(),
            self.message
        )
    }
}

impl std::error::Error for ErrorObject {}

/// Any single control plane message, as read off the wire.
///
/// JSON-RPC batches (a top-level array) are not parsed yet; see the spec's
/// open question on batches.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Message {
    Request(Request),
    Notification(Notification),
    Response(Response),
}

impl Message {
    /// Parses one message, classifying it by its members: `method` and `id`
    /// make a request, `method` alone a notification, anything else a
    /// response. On failure, returns the error the receiver should answer
    /// with (`parse_error` or `invalid_request`) and the request id if one
    /// could be read.
    pub fn parse(text: &str) -> Result<Message, (Option<Id>, ErrorObject)> {
        let v: Value = serde_json::from_str(text)
            .map_err(|e| (None, ErrorObject::new(ErrorCode::ParseError, e.to_string())))?;
        Self::from_value(v)
    }

    /// Like [`Message::parse`], from an already-parsed JSON value.
    pub fn from_value(v: Value) -> Result<Message, (Option<Id>, ErrorObject)> {
        let Value::Object(map) = v else {
            return Err((
                None,
                ErrorObject::new(ErrorCode::InvalidRequest, "a message must be a JSON object"),
            ));
        };
        let id = map.get("id").and_then(|id| Id::deserialize(id).ok());
        let invalid = |e: serde_json::Error| {
            (
                id.clone(),
                ErrorObject::new(ErrorCode::InvalidRequest, e.to_string()),
            )
        };
        let kind = classify(&map);
        let v = Value::Object(map);
        match kind {
            Kind::Request => from_value(v).map(Message::Request).map_err(invalid),
            Kind::Notification => from_value(v).map(Message::Notification).map_err(invalid),
            Kind::Response => from_value(v).map(Message::Response).map_err(invalid),
        }
    }
}

enum Kind {
    Request,
    Notification,
    Response,
}

fn classify(map: &Map<String, Value>) -> Kind {
    match (map.contains_key("method"), map.contains_key("id")) {
        (true, true) => Kind::Request,
        (true, false) => Kind::Notification,
        (false, _) => Kind::Response,
    }
}

fn from_value<T: DeserializeOwned>(v: Value) -> Result<T, serde_json::Error> {
    strict::from_value(v)
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        Message::from_value(v).map_err(|(_, e)| de::Error::custom(e.message))
    }
}

/// `Request`, `Notification` and `ErrorObject` derive their serde code with
/// `#[serde(remote = "Self")]`, which makes it inherent functions instead of
/// trait impls. These impls wrap them: serializing is unchanged, and
/// deserializing goes through [`strict`] so that an array is never accepted
/// where the schema wants an object.
macro_rules! strict_serde {
    ($($t:ident),*) => {$(
        impl Serialize for $t {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                $t::serialize(self, s)
            }
        }

        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let v = Value::deserialize(d)?;
                $t::deserialize(strict::ObjectOnly(v)).map_err(de::Error::custom)
            }
        }
    )*};
}

strict_serde!(Request, Notification, ErrorObject);
