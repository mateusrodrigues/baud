//! Protocol versions and the handshake's version choice.
//!
//! A protocol version is one integer, raised on every incompatible change.
//! Compatible additions (a new method, a new optional field) don't raise it;
//! peers find those through `api.list`. Both sides send the range they speak
//! and use the highest version in both.

use serde::{Deserialize, Serialize};

use schemars::JsonSchema;

/// A protocol version number.
pub type ProtocolVersion = u32;

/// The protocol version this build speaks. 0 while the protocol is
/// unstable: until 1.0 any change may break it, and peers must match.
pub const PROTOCOL_VERSION: ProtocolVersion = 0;

/// The versions this build accepts.
pub const SUPPORTED: VersionRange = VersionRange {
    min: PROTOCOL_VERSION,
    max: PROTOCOL_VERSION,
};

/// An inclusive range of protocol versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VersionRange {
    #[schemars(range(max = u32::MAX))]
    pub min: ProtocolVersion,
    #[schemars(range(max = u32::MAX))]
    pub max: ProtocolVersion,
}

impl VersionRange {
    /// The highest version in both ranges, if they overlap. An empty range
    /// (`min > max`) overlaps nothing.
    pub fn negotiate(self, other: VersionRange) -> Option<ProtocolVersion> {
        let lo = self.min.max(other.min);
        let hi = self.max.min(other.max);
        (lo <= hi).then_some(hi)
    }
}
