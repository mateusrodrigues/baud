//! `baud devices` and `baud server`: the devices the server trusts over the
//! network, and its host key. Run from a shell on the server, these work
//! even when every paired device is lost (the local socket has scope
//! `full`).

use std::fmt::Write;

use baud_proto::methods::NoParams;
use baud_proto::methods::devices::{
    DeviceChanged, DeviceInfo, DevicesAdd, DevicesAddParams, DevicesList, DevicesListResult,
    DevicesRevoke, DevicesRevokeParams, DevicesSetScope, DevicesSetScopeParams,
};
use baud_proto::methods::server::{RotateHostKey, RotateHostKeyResult};
use clap::Subcommand;

use crate::cli::Output;
use crate::client::Client;
use crate::failure::Failure;

#[derive(Subcommand)]
pub enum DevicesCommand {
    /// List the devices the server trusts
    #[command(alias = "ls")]
    List,
    /// Trust a device key, pasted from a channel you trust (such as SSH)
    Add {
        /// The public key, as in a .pub file: TYPE BASE64 [COMMENT]
        key: String,
        /// A name for the device
        #[arg(long, short)]
        label: String,
        /// full, input, read-only, session:<uuid>:read-only or
        /// session:<uuid>:input
        #[arg(long, short)]
        scope: String,
    },
    /// Stop trusting a device and close its connections at once
    Revoke {
        /// The device: its fingerprint (SHA256:...) or its label
        device: String,
    },
    /// Change a device's scope; its connections reconnect with it
    SetScope {
        /// The device: its fingerprint (SHA256:...) or its label
        device: String,
        /// full, input, read-only, session:<uuid>:read-only or
        /// session:<uuid>:input
        scope: String,
    },
}

#[derive(Subcommand)]
pub enum ServerCommand {
    /// Replace the host key; connected clients re-pin it, signed by the old
    /// key, and other clients must pair again
    RotateKey,
}

pub fn devices(client: &mut Client, out: &Output, cmd: DevicesCommand) -> Result<String, Failure> {
    match cmd {
        DevicesCommand::List => {
            let r = client.call::<DevicesList>(&NoParams {})?;
            Ok(out.typed(&r, list))
        }
        DevicesCommand::Add { key, label, scope } => {
            let r = client.call::<DevicesAdd>(&DevicesAddParams { key, label, scope })?;
            Ok(out.typed(&r, |r| format!("trusted {}\n", one(&r.device))))
        }
        DevicesCommand::Revoke { device } => {
            let r = client.call::<DevicesRevoke>(&DevicesRevokeParams { device })?;
            Ok(out.typed(&r, |r| changed("revoked", r)))
        }
        DevicesCommand::SetScope { device, scope } => {
            let r = client.call::<DevicesSetScope>(&DevicesSetScopeParams { device, scope })?;
            Ok(out.typed(&r, |r| changed("now", r)))
        }
    }
}

pub fn server(client: &mut Client, out: &Output, cmd: ServerCommand) -> Result<String, Failure> {
    match cmd {
        ServerCommand::RotateKey => {
            let r = client.call::<RotateHostKey>(&NoParams {})?;
            Ok(out.typed(&r, rotated))
        }
    }
}

fn list(r: &DevicesListResult) -> String {
    if r.devices.is_empty() {
        return "no trusted devices\n".into();
    }
    let lw = r
        .devices
        .iter()
        .map(|d| d.label.chars().count())
        .max()
        .unwrap_or(0);
    let sw = r.devices.iter().map(|d| d.scope.len()).max().unwrap_or(0);
    let mut out = String::new();
    for d in &r.devices {
        let label = format!("{:lw$}", d.label);
        let _ = write!(
            out,
            "{label}  {:sw$}  {}  added {}",
            d.scope, d.fingerprint, d.added
        );
        if d.connections > 0 {
            let _ = write!(out, "  connected ({})", d.connections);
        }
        out.push('\n');
    }
    out
}

fn one(d: &DeviceInfo) -> String {
    format!("{} ({}, scope {})", d.label, d.fingerprint, d.scope)
}

fn changed(verb: &str, r: &DeviceChanged) -> String {
    let closed = match r.closed {
        0 => String::new(),
        1 => "; closed 1 connection".into(),
        n => format!("; closed {n} connections"),
    };
    format!("{verb} {}{closed}\n", one(&r.device))
}

fn rotated(r: &RotateHostKeyResult) -> String {
    format!(
        "new host key {}\nreplaces {}\ntold {} connected client(s); others will see the new key \
         and must pair again\n",
        r.fingerprint, r.previous_fingerprint, r.notified
    )
}
