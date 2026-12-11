# baud-auth

Device keys, fingerprints, in-memory signing keys, access scopes and the
authorized_devices parser. Pairing, peer verification, the scope checker and
audit types come later.

## Device keys

Two algorithms (plan, Decisions): Ed25519 everywhere, and ECDSA P-256 with
SHA-256 where a hardware keystore (Secure Enclave, StrongBox) can't hold
Ed25519.

- `PublicKey`: reads and writes the OpenSSH `<type> <base64>` form and the
  DER SubjectPublicKeyInfo that TLS raw public keys (RFC 7250) carry and pin
  lists hold. A P-256 point that is off the curve, outside the field or the
  identity is refused at parse time, as OpenSSH refuses it.
- `Fingerprint`: `SHA256:` and unpadded base64 of SHA-256 over the key's
  wire blob, the same string `ssh-keygen -lf` prints. Parsing accepts only
  that exact spelling.
- `SigningKey`: generates a key from the OS random generator or loads one
  from its 32 secret bytes, signs, and hands out its `PublicKey`. Secrets
  stay in memory and are zeroed on drop; `Debug` shows only the algorithm
  and fingerprint, and the secret can't be read back. Signing is
  deterministic for both algorithms (RFC 8032, and RFC 6979 nonces for
  P-256).
- `PublicKey::verify`: strict Ed25519 (no small-order keys, no
  non-canonical `S`); P-256 ECDSA over SHA-256 with a fixed 64-byte `r || s`
  signature. DER signatures (TLS, keystores) are for their callers to
  convert.

Tests use RFC 8032 and RFC 6979 known answers, a signature made by OpenSSL,
and fingerprints printed by `ssh-keygen -lf` (OpenSSH 9.6p1).

## authorized_devices

One trusted device per line, in the OpenSSH public-key format (so
`ssh-keygen -lf` shows fingerprints), then a label, a scope, the date the
key was added and, once the device registers for push, its push handle and
key:

```text
# Comments and blank lines are ignored.
ssh-ed25519 AAAAC3Nz... label="Pixel 9" scope=full added=2026-12-04
ecdsa-sha2-nistp256 AAAAE2Vj... label="iPhone" scope=read-only added=2026-12-05 push-handle=00112233445566778899aabbccddeeff push-key=hSDwCYkw...
ssh-ed25519 AAAAC3Nz... label="Tablet" scope=session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:input added=2026-12-10
```

- Key types: `ssh-ed25519`, and `ecdsa-sha2-nistp256` for hardware keystores
  that can't hold Ed25519 (the point must be on the curve). Others, and OpenSSH options before the key
  (`restrict`, `command="..."`, ...), are errors.
- Attributes: `label`, `scope` and `added`, each exactly once, plus
  `push-handle` and `push-key`, both or neither; any order. `label` is
  double-quoted (escapes: `\"`, `\\`), 1 to 64 characters, with no control
  or text-direction characters. Labels may repeat: the key is the identity.
  Unknown attributes are errors.
- Scopes: `full`, `input`, `read-only`, and per-session grants
  `session:<uuid>:read-only` and `session:<uuid>:input`. The base scope is
  always written out: a bare `session:<uuid>` is an error, as is
  `input-only`.
- `added`: a real `YYYY-MM-DD` date.
- `push-handle`: the 128-bit push relay handle, 32 lowercase hex digits.
  `push-key`: the device's X25519 push public key, canonical padded base64
  of 32 bytes. Errors never quote either value.
- LF or CRLF line endings; lines up to 4096 bytes; UTF-8 only.
- A key on two lines loads from neither, even when one of them is rejected
  for some other reason.
- Labels are a validated `Label` type, so `Entry::to_line()` always writes
  one line that parses back to the same entry.

`authorized_devices::parse` takes bytes and returns the valid entries and one
error per rejected line, with its line number. It never panics and never
skips a line silently; a line with any error grants nothing.

## Fuzzing

The cargo-fuzz crate is in `fuzz/`, its own workspace outside the root one.
It needs nightly and `cargo install cargo-fuzz`:

```sh
cd crates/auth/fuzz
# New inputs go to the first directory; keep the committed seeds clean.
mkdir -p /tmp/ad-corpus
cargo +nightly fuzz run authorized_devices /tmp/ad-corpus corpus/authorized_devices -- -max_total_time=600
```

CI's `fuzz` job runs every target for 10 minutes on each PR that touches
`crates/auth/`, on the nightly pinned in `.github/workflows/ci.yml` (bump
it and cargo-fuzz together there). Its corpus carries over between runs in
the Actions cache. The property tests in `src/authorized_devices/tests.rs`
check the same invariants (no panic, every line accounted for, entries
round-trip) on stable, so the `server` job covers them too.
