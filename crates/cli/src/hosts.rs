//! `baud hosts`: the servers this machine has paired with (`baud pair
//! join`), which `--host` reaches over the network by the names listed
//! here.

use std::fmt::Write as _;

use baud_client_core::servers::{SavedServer, Servers, StoreError, is_valid_name};
use clap::Subcommand;
use serde::Serialize;

use crate::cli::Output;
use crate::failure::Failure;

#[derive(Subcommand)]
pub enum HostsCommand {
    /// List them: name, addresses and host key
    #[command(alias = "ls")]
    List,
    /// Forget one. It still trusts this machine: revoke it there with `baud
    /// devices revoke`
    Remove {
        /// The name, as `baud hosts list` shows it
        name: String,
    },
}

/// What `hosts list` prints with `--json`.
#[derive(Serialize)]
struct HostsJson {
    hosts: Vec<HostJson>,
}

#[derive(Serialize)]
struct HostJson {
    name: String,
    /// The best first.
    addresses: Vec<String>,
    /// Its host keys' fingerprints, the newest last: more than one only
    /// until the first connection after the server replaced its key.
    fingerprints: Vec<String>,
}

impl From<&SavedServer> for HostJson {
    fn from(s: &SavedServer) -> Self {
        Self {
            name: s.name.clone(),
            addresses: s.addresses.iter().map(ToString::to_string).collect(),
            fingerprints: s.keys.iter().map(|k| k.fingerprint().to_string()).collect(),
        }
    }
}

pub fn run(command: HostsCommand, out: &Output) -> Result<String, Failure> {
    let failed = |e: StoreError| Failure::Failed(e.to_string());
    let servers = Servers::of_this_user().map_err(failed)?;
    match command {
        HostsCommand::List => {
            let hosts = HostsJson {
                hosts: servers
                    .list()
                    .map_err(failed)?
                    .iter()
                    .map(HostJson::from)
                    .collect(),
            };
            Ok(out.typed(&hosts, list))
        }
        HostsCommand::Remove { name } => match servers.remove(&name).map_err(failed)? {
            Some(removed) => Ok(out.typed(&HostJson::from(&removed), |h| {
                format!(
                    "forgot {}. It still trusts this machine; revoke it there with `baud devices \
                     revoke`\n",
                    h.name
                )
            })),
            None => Err(Failure::NoHost(format!(
                "this machine has not paired with a server called {name:?} (see `baud hosts list`)"
            ))),
        },
    }
}

/// The paired server that `--host text` names, if it names one. A name
/// wins over a machine that ssh knows by it; `ssh://name` is always ssh's.
pub fn paired(text: &str) -> Result<Option<(Servers, String)>, Failure> {
    if !is_valid_name(text) {
        return Ok(None);
    }
    let servers = match Servers::of_this_user() {
        Ok(servers) => servers,
        // There is nowhere they could be saved.
        Err(StoreError::NoDirectory) => return Ok(None),
        Err(e) => return Err(Failure::Failed(e.to_string())),
    };
    // Not ssh instead: which server it is mustn't depend on a file that
    // happens to be damaged.
    match servers.get(text) {
        Ok(found) => Ok(found.map(|_| (servers, text.to_owned()))),
        Err(e) => Err(Failure::Failed(format!(
            "cannot tell whether {text} is a paired server: {e} (ssh://{text} goes through ssh)"
        ))),
    }
}

fn list(r: &HostsJson) -> String {
    if r.hosts.is_empty() {
        return "no paired servers; `baud pair join` adds one\n".into();
    }
    let width = r.hosts.iter().map(|h| h.name.len()).max().unwrap_or(0);
    let mut out = String::new();
    for h in &r.hosts {
        let _ = writeln!(
            out,
            "{:width$}  {}  {}",
            h.name,
            h.fingerprints.join(", "),
            h.addresses.join(", ")
        );
    }
    out
}
