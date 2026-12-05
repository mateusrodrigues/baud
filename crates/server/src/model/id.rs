//! Typed object IDs.
//!
//! Every object gets a permanent ID that is never reused: a UUIDv7, so IDs
//! sort by creation time. Each object kind has its own ID type, so a
//! [`BlockId`] can't be passed where a [`WindowId`] is expected. The text form
//! is `<kind>:<uuid>`, for example
//! `block:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a`, and that is also the serde
//! form.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// The four kinds of object in the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObjectKind {
    Session,
    Window,
    Block,
    Client,
}

impl ObjectKind {
    /// The prefix used in an ID's text form (`session`, `window`, ...).
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Window => "window",
            Self::Block => "block",
            Self::Client => "client",
        }
    }
}

impl fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.prefix())
    }
}

/// A string that isn't a valid `<kind>:<uuid>` ID of the expected kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseIdError {
    expected: ObjectKind,
}

impl ParseIdError {
    /// The kind of ID that was expected.
    pub fn expected(&self) -> ObjectKind {
        self.expected
    }
}

impl fmt::Display for ParseIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "expected an ID of the form {}:<uuid>", self.expected)
    }
}

impl std::error::Error for ParseIdError {}

macro_rules! define_id {
    ($(#[$doc:meta])* $name:ident, $kind:expr) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);

        impl $name {
            /// The kind of object this ID names.
            pub const KIND: ObjectKind = $kind;

            /// A fresh UUIDv7 ID. IDs made in one process sort in creation
            /// order.
            #[allow(clippy::new_without_default)]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// Wraps an existing UUID, for example one read back from storage.
            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// The underlying UUID.
            pub const fn as_uuid(&self) -> &Uuid {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}:{}", Self::KIND.prefix(), self.0.hyphenated())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }

        impl FromStr for $name {
            type Err = ParseIdError;

            /// Parses the `<kind>:<uuid>` form. The prefix must match.
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                let err = ParseIdError { expected: Self::KIND };
                let rest = s
                    .strip_prefix(Self::KIND.prefix())
                    .and_then(|r| r.strip_prefix(':'))
                    .ok_or_else(|| err.clone())?;
                Uuid::try_parse(rest).map(Self).map_err(|_| err)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }

        impl From<$name> for ObjectId {
            fn from(id: $name) -> Self {
                ObjectId::$name(id)
            }
        }
    };
}

define_id!(
    /// Names a [`Session`](super::Session).
    SessionId,
    ObjectKind::Session
);
define_id!(
    /// Names a [`Window`](super::Window).
    WindowId,
    ObjectKind::Window
);
define_id!(
    /// Names a [`Block`](super::Block).
    BlockId,
    ObjectKind::Block
);
define_id!(
    /// Names a [`Client`](super::Client).
    ClientId,
    ObjectKind::Client
);

/// An ID of any kind, for operations that apply to every object (labels).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[allow(clippy::enum_variant_names)]
pub enum ObjectId {
    SessionId(SessionId),
    WindowId(WindowId),
    BlockId(BlockId),
    ClientId(ClientId),
}

impl ObjectId {
    /// The kind of object this ID names.
    pub fn kind(&self) -> ObjectKind {
        match self {
            Self::SessionId(_) => ObjectKind::Session,
            Self::WindowId(_) => ObjectKind::Window,
            Self::BlockId(_) => ObjectKind::Block,
            Self::ClientId(_) => ObjectKind::Client,
        }
    }

    /// The underlying UUID.
    pub fn as_uuid(&self) -> &Uuid {
        match self {
            Self::SessionId(id) => id.as_uuid(),
            Self::WindowId(id) => id.as_uuid(),
            Self::BlockId(id) => id.as_uuid(),
            Self::ClientId(id) => id.as_uuid(),
        }
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionId(id) => id.fmt(f),
            Self::WindowId(id) => id.fmt(f),
            Self::BlockId(id) => id.fmt(f),
            Self::ClientId(id) => id.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_v7_and_ordered() {
        let a = BlockId::new();
        let b = BlockId::new();
        assert_eq!(a.as_uuid().get_version_num(), 7);
        assert!(a < b);
    }

    #[test]
    fn text_form_round_trips() {
        let id = WindowId::new();
        let s = id.to_string();
        assert!(s.starts_with("window:"));
        assert_eq!(s.parse::<WindowId>().unwrap(), id);
    }

    #[test]
    fn wrong_prefix_is_rejected() {
        let s = SessionId::new().to_string();
        assert_eq!(
            s.parse::<BlockId>().unwrap_err().expected(),
            ObjectKind::Block
        );
        let bare = SessionId::new().as_uuid().to_string();
        assert!(bare.parse::<SessionId>().is_err());
        assert!("session:".parse::<SessionId>().is_err());
        assert!("session:nope".parse::<SessionId>().is_err());
    }

    #[test]
    fn serde_uses_text_form() {
        let id = ClientId::new();
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"{id}\""));
        assert_eq!(serde_json::from_str::<ClientId>(&json).unwrap(), id);
        let wrong = serde_json::to_string(&BlockId::new()).unwrap();
        assert!(serde_json::from_str::<ClientId>(&wrong).is_err());
    }
}
