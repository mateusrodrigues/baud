//! `block.*`: what happens inside a block. So far, streaming a terminal
//! block's output over the data plane.
//!
//! Both methods need a connection that switched to frames in the handshake
//! ([`Framing::Frames`](super::Framing::Frames)); on a line-framed
//! connection they fail with `method_not_found`. They are provisional: attach
//! (#26) adds the snapshot and scrollback a client needs to show a pane that
//! was running before it subscribed.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::Method;

// ---- block.subscribe ----

/// `block.subscribe`: stream a block's output to this connection.
pub struct Subscribe;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeParams {
    /// The block: a target, resolved like `session.close_block`'s.
    pub block: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeResult {
    /// The block's ID.
    pub block: String,
    /// The pane handle that names the block in data plane frames on this
    /// connection, until a `closed` frame or `block.unsubscribe` retires it.
    /// Never 0.
    #[schemars(range(min = 1, max = u32::MAX))]
    pub pane: u32,
    /// The output offset the stream starts at: the first output frame's
    /// `seq`, unless the server had to drop output since.
    #[schemars(range(max = u64::MAX))]
    pub offset: u64,
}

impl Method for Subscribe {
    const NAME: &'static str = "block.subscribe";
    const SUMMARY: &'static str = "Stream a block's output to this connection as data plane frames";
    type Params = SubscribeParams;
    type Result = SubscribeResult;
}

// ---- block.unsubscribe ----

/// `block.unsubscribe`: stop streaming a block's output.
pub struct Unsubscribe;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeParams {
    /// The pane handle `block.subscribe` returned.
    #[schemars(range(min = 1, max = u32::MAX))]
    pub pane: u32,
}

/// No fields: no output frame for the handle follows the response.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeResult {}

impl Method for Unsubscribe {
    const NAME: &'static str = "block.unsubscribe";
    const SUMMARY: &'static str = "Stop streaming a block's output to this connection";
    type Params = UnsubscribeParams;
    type Result = UnsubscribeResult;
}
