use proptest::prelude::*;

use super::*;
use crate::authorized_keys::LabelSource;

const ED: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea";
const P256: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=";

fn key(text: &str) -> PublicKey {
    let (t, b) = text.split_once(' ').unwrap();
    PublicKey::from_openssh(t, b).unwrap()
}

fn device(key: &str, scope: &str) -> String {
    format!("{key} label=\"dev\" scope={scope} added=2026-12-04\n")
}

fn ssh(contents: &str, scope: SshKeysScope) -> Option<SshKeys<'_>> {
    Some(SshKeys {
        contents: contents.as_bytes(),
        scope,
    })
}

#[test]
fn without_opt_in_authorized_keys_is_not_read() {
    let t = load(device(ED, "full").as_bytes(), None);
    assert_eq!(t.ssh_keys, None);
    assert_eq!(t.keys.len(), 1);
    assert_eq!(t.keys[0].source, Source::AuthorizedDevices { line: 1 });
}

#[test]
fn authorized_keys_alone_gets_the_configured_scope() {
    for (cfg, scope) in [
        (SshKeysScope::ReadOnly, Scope::ReadOnly),
        (SshKeysScope::Full, Scope::Full),
    ] {
        let keys = format!("{ED} me@laptop\n");
        let t = load(b"", ssh(&keys, cfg));
        assert_eq!(t.keys.len(), 1);
        let k = &t.keys[0];
        assert_eq!(k.key, key(ED));
        assert_eq!(k.scope, scope);
        assert_eq!(k.label, "me@laptop");
        assert_eq!(k.source, Source::AuthorizedKeys { line: 1 });
        assert_eq!(
            t.ssh_keys.as_ref().unwrap().entries[0].label_source,
            LabelSource::Comment
        );
    }
}

#[test]
fn authorized_devices_wins_when_narrower() {
    // The config would give full; the paired device is read-only.
    let devices = device(ED, "read-only");
    let keys = format!("{ED} me\n");
    let t = load(devices.as_bytes(), ssh(&keys, SshKeysScope::Full));
    assert_eq!(t.keys.len(), 1);
    assert_eq!(t.keys[0].scope, Scope::ReadOnly);
    assert_eq!(t.keys[0].label, "dev");
    assert_eq!(t.keys[0].source, Source::AuthorizedDevices { line: 1 });
    assert_eq!(
        t.shadowed,
        [Shadowed {
            line: 1,
            reason: ShadowReason::InAuthorizedDevices { line: 1 }
        }]
    );
}

#[test]
fn authorized_devices_wins_when_wider() {
    // Documented: the paired device keeps its scope.
    let devices = device(ED, "full");
    let keys = format!("{ED} me\n");
    let t = load(devices.as_bytes(), ssh(&keys, SshKeysScope::ReadOnly));
    assert_eq!(t.keys.len(), 1);
    assert_eq!(t.keys[0].scope, Scope::Full);
    assert_eq!(t.keys[0].source, Source::AuthorizedDevices { line: 1 });
}

#[test]
fn authorized_devices_wins_over_a_restricted_ssh_line() {
    let devices = device(ED, "input");
    let keys = format!("from=\"10.0.0.1\" {ED} me\n");
    let t = load(devices.as_bytes(), ssh(&keys, SshKeysScope::Full));
    assert_eq!(t.keys.len(), 1);
    assert_eq!(t.keys[0].scope, Scope::Input);
    assert_eq!(t.keys[0].source, Source::AuthorizedDevices { line: 1 });
}

#[test]
fn a_key_authorized_devices_refused_is_not_trusted_from_ssh() {
    // A broken edit (unknown scope) and a duplicate both refuse the key.
    for devices in [
        format!("{ED} label=\"dev\" scope=read-onyl added=2026-12-04\n"),
        format!("{}{}", device(ED, "read-only"), device(ED, "full")),
        format!("restrict {ED} label=\"dev\" scope=read-only added=2026-12-04\n"),
    ] {
        let keys = format!("{P256}\n{ED} me\n");
        let t = load(devices.as_bytes(), ssh(&keys, SshKeysScope::Full));
        assert!(t.get(&key(ED)).is_none(), "{devices}");
        assert_eq!(t.keys.len(), 1);
        assert_eq!(t.keys[0].key, key(P256));
        assert_eq!(t.shadowed.len(), 1);
        assert_eq!(t.shadowed[0].line, 2);
        assert!(matches!(
            t.shadowed[0].reason,
            ShadowReason::RefusedByAuthorizedDevices { line: 1 }
        ));
    }
}

#[test]
fn both_sources_in_order() {
    let devices = device(P256, "input");
    let keys = format!("{ED}\n");
    let t = load(devices.as_bytes(), ssh(&keys, SshKeysScope::ReadOnly));
    assert_eq!(t.keys.len(), 2);
    assert_eq!(t.keys[0].key, key(P256));
    assert_eq!(t.keys[0].scope, Scope::Input);
    assert_eq!(t.keys[1].key, key(ED));
    assert_eq!(t.keys[1].scope, Scope::ReadOnly);
    assert_eq!(
        t.get(&key(ED)).unwrap().source,
        Source::AuthorizedKeys { line: 1 }
    );
    assert!(t.shadowed.is_empty());
}

fn arb_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..256),
        proptest::collection::vec(
            prop_oneof![
                Just(device(ED, "full")),
                Just(device(ED, "read-only")),
                Just(device(P256, "input")),
                Just(format!("{ED} me\n")),
                Just(format!("{P256}\n")),
                Just(format!("restrict {ED}\n")),
                Just(format!("command=\"x\" {P256} c\n")),
                Just("ssh-rsa AAAAB3Nz c\n".to_owned()),
                Just("garbage\n".to_owned()),
            ],
            0..5,
        )
        .prop_map(|l| l.concat().into_bytes()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    /// Whatever the two files hold: each key is trusted once; a key that
    /// authorized_devices loads is decided by it alone; a key it refused is
    /// not trusted; and anything from authorized_keys has exactly the
    /// configured scope.
    #[test]
    fn merge_rules(
        devices in arb_bytes(),
        keys in arb_bytes(),
        cfg in prop_oneof![Just(SshKeysScope::ReadOnly), Just(SshKeysScope::Full)],
    ) {
        let t = load(&devices, Some(SshKeys { contents: &keys, scope: cfg }));
        let alone = authorized_devices::parse(&devices);
        for (i, k) in t.keys.iter().enumerate() {
            prop_assert!(t.keys[i + 1..].iter().all(|o| o.key != k.key));
            match k.source {
                Source::AuthorizedDevices { line } => {
                    let e = alone.entries.iter().find(|e| e.line == line).unwrap();
                    prop_assert_eq!(&e.key, &k.key);
                    prop_assert_eq!(e.scope, k.scope);
                }
                Source::AuthorizedKeys { .. } => {
                    prop_assert_eq!(k.scope, cfg.scope());
                    prop_assert!(alone.entries.iter().all(|e| e.key != k.key));
                    // Not mentioned on any rejected authorized_devices line.
                    for err in &alone.errors {
                        let raw = devices.split(|&b| b == b'\n').nth(err.line - 1).unwrap();
                        prop_assert!(!authorized_devices::keys_mentioned(raw).contains(&k.key));
                    }
                }
            }
        }
        prop_assert_eq!(&t.devices, &alone);
        // Without the opt-in, only authorized_devices counts.
        let only = load(&devices, None);
        let from_devices =
            |k: &TrustedKey| matches!(k.source, Source::AuthorizedDevices { .. });
        prop_assert!(only.keys.iter().all(from_devices));
        prop_assert_eq!(only.keys.len(), alone.entries.len());
    }
}
