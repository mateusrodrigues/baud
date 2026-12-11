//! The keys a server trusts: authorized_devices merged with the user's
//! `~/.ssh/authorized_keys` when the config opts in.
//!
//! The merge rule, in order:
//!
//! 1. Every valid authorized_devices entry is trusted with its own label
//!    and scope.
//! 2. A key authorized_devices refused (on a rejected line, or on several
//!    lines) is trusted by neither file. An edit that meant to narrow a
//!    device but broke its line can't leave the key trusted through
//!    authorized_keys instead, perhaps at `full`.
//! 3. A key in both files resolves to its authorized_devices entry alone:
//!    that file's label and scope, whatever the authorized_keys line says
//!    or however it failed. The authorized_keys line is reported as
//!    [`Shadowed`].
//! 4. Every other key that authorized_keys loads is trusted with the
//!    configured [`SshKeysScope`].
//!
//! Why rule 3 takes authorized_devices' scope even when it is wider than
//! the configured authorized_keys scope: authorized_devices is the
//! deliberate source. Only `baud pair` and `baud devices` (run from a full
//! device or a local shell) write it, and each line names a scope, while
//! authorized_keys says nothing about Baud scopes: its keys get one
//! configured default. Taking the narrower of the two would let turning on
//! `auth.ssh_authorized_keys` silently demote a paired device whose key is
//! also used for SSH (the mobile clients' embedded SSH can use the device
//! key). The reverse matters more and holds: when authorized_devices gives
//! a key less than the configured scope (a read-only device with
//! authorized_keys set to full), the key stays at the authorized_devices
//! scope. So no key is ever trusted at a scope wider than the file that
//! decided it says, and nothing authorized_keys holds can widen a paired
//! device. Options on an authorized_keys line (`from=`, `command=`, ...)
//! restrict sshd's use of the key; they don't revoke a device the user
//! paired with Baud, so they don't block rule 3.

use std::collections::{HashMap, HashSet};

use crate::authorized_devices::{self, Label};
use crate::authorized_keys::{self, SshKeysScope};
use crate::key::PublicKey;
use crate::scope::Scope;

/// One trusted key and what it may do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedKey {
    pub key: PublicKey,
    pub label: Label,
    pub scope: Scope,
    /// The file and line that decided it.
    pub source: Source,
}

/// Which file a trusted key came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// authorized_devices, at this line.
    AuthorizedDevices { line: usize },
    /// `~/.ssh/authorized_keys`, at this line.
    AuthorizedKeys { line: usize },
}

/// The authorized_keys contents and the scope the config gives its keys.
/// Passing one is the opt-in (`auth.ssh_authorized_keys = true`).
#[derive(Clone, Copy, Debug)]
pub struct SshKeys<'a> {
    /// The file's bytes, read with [`crate::ssh_file::read_authorized_keys`].
    pub contents: &'a [u8],
    /// The configured scope; [`SshKeysScope::ReadOnly`] unless the config
    /// says full.
    pub scope: SshKeysScope,
}

/// An authorized_keys key that authorized_devices decides instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shadowed {
    /// The authorized_keys line that loaded the key.
    pub line: usize,
    /// What authorized_devices says about the key.
    pub reason: ShadowReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadowReason {
    /// authorized_devices trusts the key at this line, with its own scope.
    InAuthorizedDevices { line: usize },
    /// authorized_devices refused the key at this line, so it isn't
    /// trusted at all.
    RefusedByAuthorizedDevices { line: usize },
}

/// Both files, parsed, and the keys they trust together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trust {
    /// authorized_devices as parsed, errors included.
    pub devices: authorized_devices::Parsed,
    /// authorized_keys as parsed, if it was given.
    pub ssh_keys: Option<authorized_keys::Parsed>,
    /// Every trusted key, once each: authorized_devices entries in file
    /// order, then authorized_keys entries in file order.
    pub keys: Vec<TrustedKey>,
    /// authorized_keys entries that authorized_devices decided instead.
    pub shadowed: Vec<Shadowed>,
}

impl Trust {
    /// The trusted key `key`, if any.
    pub fn get(&self, key: &PublicKey) -> Option<&TrustedKey> {
        self.keys.iter().find(|k| &k.key == key)
    }
}

/// Parses authorized_devices and, if given, authorized_keys, and merges
/// them by the rule in the module docs.
pub fn load(devices: &[u8], ssh_keys: Option<SshKeys<'_>>) -> Trust {
    let (devices, refused) = authorized_devices::parse_with_blocked(devices);
    let mut keys: Vec<TrustedKey> = devices
        .entries
        .iter()
        .map(|e| TrustedKey {
            key: e.key.clone(),
            label: e.label.clone(),
            scope: e.scope,
            source: Source::AuthorizedDevices { line: e.line },
        })
        .collect();
    let device_lines: HashMap<&PublicKey, usize> =
        devices.entries.iter().map(|e| (&e.key, e.line)).collect();

    let mut shadowed = Vec::new();
    let ssh_parsed = ssh_keys.map(|s| authorized_keys::parse(s.contents, s.scope));
    if let Some(parsed) = &ssh_parsed {
        let mut seen: HashSet<&PublicKey> = HashSet::new();
        for e in &parsed.entries {
            // authorized_keys::parse loads each key once; keep the check so
            // this function's own promise doesn't rest on it.
            if !seen.insert(&e.key) {
                continue;
            }
            let reason = if let Some(&line) = device_lines.get(&e.key) {
                Some(ShadowReason::InAuthorizedDevices { line })
            } else {
                refused
                    .get(&e.key)
                    .map(|&line| ShadowReason::RefusedByAuthorizedDevices { line })
            };
            match reason {
                Some(reason) => shadowed.push(Shadowed {
                    line: e.line,
                    reason,
                }),
                None => keys.push(TrustedKey {
                    key: e.key.clone(),
                    label: e.label.clone(),
                    scope: e.scope,
                    source: Source::AuthorizedKeys { line: e.line },
                }),
            }
        }
    }
    Trust {
        devices,
        ssh_keys: ssh_parsed,
        keys,
        shadowed,
    }
}

#[cfg(test)]
mod tests;
