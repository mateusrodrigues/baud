//! Feeds arbitrary bytes to the authorized_keys parser, and to the merge
//! with authorized_devices, and checks what must hold for any input: no
//! panic, no key loaded with a scope other than the configured one, each
//! key loaded once, every reported line exists, and authorized_devices
//! decides every key it loads.
//!
//! The first byte's low bit picks the configured scope. The rest is the
//! authorized_keys file; if it holds a 0xff byte, what comes before the
//! first one is authorized_devices and what follows is authorized_keys.

#![no_main]

use baud_auth::authorized_devices;
use baud_auth::authorized_keys::{SshKeysScope, parse};
use baud_auth::trust::{self, SshKeys, Source};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&first, rest)) = data.split_first() else {
        return;
    };
    let scope = if first & 1 == 0 {
        SshKeysScope::ReadOnly
    } else {
        SshKeysScope::Full
    };
    let (devices, keys) = match rest.iter().position(|&b| b == 0xff) {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (&[][..], rest),
    };

    let parsed = parse(keys, scope);
    let total = keys.split(|&b| b == b'\n').count();
    for (i, e) in parsed.entries.iter().enumerate() {
        assert_eq!(e.scope, scope.scope());
        assert!((1..=total).contains(&e.line));
        assert!(parsed.entries[i + 1..].iter().all(|o| o.key != e.key));
    }
    for e in &parsed.errors {
        assert!((1..=total).contains(&e.line));
        assert!(parsed.entries.iter().all(|x| x.line != e.line));
        let _ = e.to_string();
    }
    for n in &parsed.notices {
        assert!((1..=total).contains(&n.line));
        let _ = n.to_string();
    }

    let t = trust::load(devices, Some(SshKeys { contents: keys, scope }));
    let alone = authorized_devices::parse(devices);
    for (i, k) in t.keys.iter().enumerate() {
        assert!(t.keys[i + 1..].iter().all(|o| o.key != k.key));
        match k.source {
            Source::AuthorizedDevices { line } => {
                let e = alone.entries.iter().find(|e| e.line == line).unwrap();
                assert_eq!(e.key, k.key);
                assert_eq!(e.scope, k.scope);
            }
            Source::AuthorizedKeys { .. } => {
                assert_eq!(k.scope, scope.scope());
                assert!(alone.entries.iter().all(|e| e.key != k.key));
            }
        }
    }
});
