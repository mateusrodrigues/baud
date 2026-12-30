//! A client that reaches the server over the network, as a device that has
//! paired with it.

use std::path::Path;

use baud_auth::PublicKey;
use baud_client_core::link::quic::QuicDialer;
use baud_client_core::pairing::Address;
use baud_client_core::servers::{Name, Servers};
use baud_proto::methods::NoParams;
use baud_proto::methods::devices::{DevicesList, DevicesRevoke, DevicesRevokeParams};
use baud_proto::methods::server::{RotateHostKey, RotateHostKeyResult};

use super::*;

/// A server with a network listener, and a device that it trusts.
struct Paired {
    server: Server,
    servers: Servers,
}

impl Paired {
    fn start() -> Self {
        let server = Server::start_on(None);
        // Its scratch directory first, for the trusted device's key.
        let servers = Servers::at(server.root.join("client"));
        let mut paired = Self { server, servers };
        paired.server.stop();
        let device = paired.servers.device_key().unwrap();
        trust(&paired.server.root, device.public_key());
        paired.server.network = Some("127.0.0.1:0".parse().unwrap());
        paired.server.resume();
        let at = vec![paired.address()];
        paired
            .servers
            .save(paired.host_key(), at, Name::Exactly("desk"))
            .unwrap();
        paired
    }

    fn address(&self) -> Address {
        self.server.network.unwrap().try_into().unwrap()
    }

    fn host_key(&self) -> PublicKey {
        let key = baud_auth::key_file::load_or_create(
            &self.server.root.join("host_key"),
            baud_auth::key_file::Kind::Host,
        );
        key.unwrap().public_key().clone()
    }

    fn keys(&self) -> Vec<PublicKey> {
        self.servers.get("desk").unwrap().unwrap().keys
    }

    fn dialer(&self) -> QuicDialer {
        let client = Software {
            name: "core-test".into(),
            version: "0".into(),
        };
        QuicDialer::new(self.servers.clone(), "desk", client)
    }

    fn shell(&self) -> Shell {
        let mut shell = Shell::start(self.dialer(), quick());
        shell.connected();
        shell
    }

    /// A client on the local socket.
    fn local(&self) -> Shell {
        let mut shell = Shell::start(self.server.dialer(), quick());
        shell.connected();
        shell
    }
}

fn trust(root: &Path, key: &PublicKey) {
    let path = root.join("devices");
    baud_server::network::devices::create_empty(&path).unwrap();
    let line = format!(
        "{} label=\"laptop\" scope=full added=2026-12-29\n",
        key.to_openssh()
    );
    std::fs::write(&path, line).unwrap();
}

fn call<M>(shell: &Shell, params: M::Params) -> M::Result
where
    M: baud_proto::Method,
    M::Params: Send + 'static,
    M::Result: Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    shell.client.call::<M>(params, move |r| {
        let _ = tx.send(r);
    });
    rx.recv_timeout(TIMEOUT).unwrap().unwrap()
}

fn gave_up(shell: &mut Shell) -> String {
    shell.wait("the end of its tries", |e| match e {
        Event::Connection(ConnectionState::Offline {
            reason,
            retrying: false,
        }) => Some(reason.clone()),
        _ => None,
    })
}

#[test]
fn a_paired_device_types_and_reads() {
    let paired = Paired::start();
    let mut shell = paired.shell();
    let block = shell.open(None);
    shell.type_text(&block, "hello\n");
    shell.wait_screen(&block, |s| s == "hello\nhello");
    // Panes started and left again, with their output on streams of its
    // own, next to one that stays.
    for i in 0..20 {
        let other = shell.open(Some(&format!("echo pane {i}; exec cat")));
        shell.wait_screen(&other, |s| s == format!("pane {i}"));
        if i % 2 == 0 {
            shell.client.unwatch(other);
        }
    }
    shell.type_text(&block, "again\n");
    shell.wait_screen(&block, |s| s.ends_with("again\nagain"));

    // One that exits.
    let gone = shell.open(Some("read x; echo bye"));
    shell.type_text(&gone, "\n");
    shell.wait_pane(&gone, |s| *s == PaneState::Closed);
    assert!(shell.screen(&gone).ends_with("bye"));
    assert_eq!(
        call::<DevicesList>(&shell, NoParams {}).devices[0].connections,
        1
    );
}

#[test]
fn a_flood_and_a_large_paste_get_through() {
    let paired = Paired::start();
    let mut shell = paired.shell();
    let block = shell.open(Some(
        "read x; i=0; while [ $i -lt 40000 ]; do \
         echo \"line $i of a flood that outruns any window\"; i=$((i+1)); done; \
         stty raw -echo; echo ready; head -c 600000 | wc -c; stty sane; exec cat",
    ));
    shell.type_text(&block, "\n");
    shell.wait_screen(&block, |s| s.ends_with("ready"));
    for _ in 0..6 {
        shell.client.paste(block.clone(), "x".repeat(100_000));
        // The server queues so much for a program and no more.
        thread::sleep(Duration::from_millis(100));
    }
    shell.wait_screen(&block, |s| s.contains("600000"));
    shell.seen.extend(shell.events.try_iter());
    let reconnected = |e: &Event| matches!(e, Event::Connection(_));
    assert!(!shell.seen.iter().any(reconnected), "{:?}", shell.seen);
}

#[test]
fn dropping_the_client_tells_the_server() {
    let paired = Paired::start();
    let mut first = paired.shell();
    let block = first.open(None);
    first.type_text(&block, "last words\n");
    first.wait_screen(&block, |s| s == "last words\nlast words");
    drop(first);
    let local = paired.local();
    let deadline = Instant::now() + Duration::from_secs(5);
    // Long before the server would give up on a silent client.
    while call::<DevicesList>(&local, NoParams {}).devices[0].connections > 0 {
        assert!(Instant::now() < deadline, "the server still waits for it");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn it_connects_again_after_a_restart() {
    let mut paired = Paired::start();
    let mut shell = paired.shell();
    for _ in 0..2 {
        let block = shell.open(None);
        shell.type_text(&block, "hello\n");
        shell.wait_screen(&block, |s| s == "hello\nhello");
        paired.server.stop();
        let reason = shell.wait("loss", |e| match e {
            Event::Connection(ConnectionState::Reconnecting { reason }) => Some(reason.clone()),
            _ => None,
        });
        assert!(reason.contains("the server"), "{reason}");
        paired.server.resume();
        shell.connected();
    }
}

#[test]
fn a_new_host_key_is_followed() {
    let mut paired = Paired::start();
    let mut shell = paired.shell();
    let local = paired.local();
    let old = paired.host_key();
    let RotateHostKeyResult { notified, .. } = call::<RotateHostKey>(&local, NoParams {});
    assert_eq!(notified, 2);
    shell.wait("the new key", |e| match e {
        Event::HostKeyRotated(_) => Some(()),
        _ => None,
    });
    // Saved before the shell heard of it.
    let new = paired.host_key();
    assert_ne!(old, new);
    assert_eq!(paired.keys(), [old, new.clone()]);
    drop(local);
    paired.server.stop();
    paired.server.resume();
    shell.connected();
    assert_eq!(paired.keys(), [new]);

    // Away during the next one, it doesn't trust the key.
    drop(shell);
    call::<RotateHostKey>(&paired.local(), NoParams {});
    let mut shell = Shell::start(paired.dialer(), quick());
    let reason = gave_up(&mut shell);
    let fingerprint = paired.host_key().fingerprint().to_string();
    assert!(reason.contains(&fingerprint), "{reason}");
    assert!(reason.contains("pair with it again"), "{reason}");
}

#[test]
fn a_revoked_device_gives_up() {
    let paired = Paired::start();
    let mut shell = paired.shell();
    let device = paired.servers.device_key().unwrap();
    call::<DevicesRevoke>(
        &paired.local(),
        DevicesRevokeParams {
            device: device.public_key().fingerprint().to_string(),
        },
    );
    let reason = shell.wait("loss", |e| match e {
        Event::Connection(ConnectionState::Reconnecting { reason }) => Some(reason.clone()),
        _ => None,
    });
    assert!(reason.contains("revoked this device"), "{reason}");
    let reason = gave_up(&mut shell);
    assert!(reason.contains("doesn't trust this device"), "{reason}");
    // A client that was never connected hears the same.
    let mut shell = Shell::start(paired.dialer(), quick());
    let reason = gave_up(&mut shell);
    assert!(reason.contains("doesn't trust this device"), "{reason}");
}

#[test]
fn any_address_will_do_and_the_one_that_worked_goes_first() {
    let paired = Paired::start();
    // Nobody answers there.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let silent = Address::try_from(silent.local_addr().unwrap()).unwrap();
    let nowhere = Address::parse("baud.invalid", 1).unwrap();
    let addresses = vec![nowhere.clone(), silent.clone(), paired.address()];
    let save = |addresses| {
        paired
            .servers
            .save(paired.host_key(), addresses, Name::Exactly("desk"))
            .unwrap()
    };
    save(addresses);
    drop(paired.shell());
    assert_eq!(
        paired.servers.get("desk").unwrap().unwrap().addresses,
        [paired.address(), nowhere.clone(), silent]
    );

    // None does: it says why, and keeps trying.
    save(vec![nowhere]);
    let mut shell = Shell::start(paired.dialer(), quick());
    let reason = shell.wait("offline", |e| match e {
        Event::Connection(ConnectionState::Offline {
            reason,
            retrying: true,
        }) => Some(reason.clone()),
        _ => None,
    });
    assert!(
        reason.contains("cannot reach desk: baud.invalid:1: "),
        "{reason}"
    );

    paired.servers.remove("desk").unwrap();
    let mut shell = Shell::start(paired.dialer(), quick());
    let reason = gave_up(&mut shell);
    assert!(reason.contains("has not paired"), "{reason}");
}
