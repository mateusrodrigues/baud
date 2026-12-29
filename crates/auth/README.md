# baud-auth

Device keys, fingerprints, signing keys and the files they are kept in,
access scopes, the authorized_devices parser, the opt-in
`~/.ssh/authorized_keys` source and the merge of the two, and the pairing
code with its link and words. Audit types come later; peer
verification is in `baud-transport`, and the scope checker, which decides
what each scope may call, in `baud-server` (`network::scopes`, tabled in
`spec/scopes.md`).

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
- `Signature`: the 64 bytes, and their base64 (`to_base64`,
  `ed25519_from_base64`) for signatures sent outside TLS, such as a host
  key rotation.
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

`authorized_devices::edit` changes a file one device at a time, keeping
every other line byte for byte (comments, CRLF, rejected lines), for the
server's `devices.*` methods:

- `add` appends an entry's line, and refuses a key the file mentions on
  any line, valid or rejected.
- `remove` takes out every line that mentions the key, rejected ones too,
  so fixing a forgotten broken line later can't trust a revoked key again.
- `set_scope` rewrites the key's one valid line with a new scope; a key
  with no valid line, or on several lines, has nothing to rescope.

They are pure (bytes in, bytes out); writing the file is the caller's job.
Property tests check that each changes only its own key.

## ~/.ssh/authorized_keys

Opt-in (`auth.ssh_authorized_keys = true`). Its keys get read-only scope
unless the config says full (server security model, decided 2026-12-04):
`auth.ssh_authorized_keys_scope = "read-only" | "full"`, default
`"read-only"`, any other value a config error. The scope is a typed
`SshKeysScope` the caller passes, parsed from that value; nothing in the
file can change it.
`authorized_keys::parse` is pure and total like the authorized_devices
parser, with rules for what sshd's file holds:

- `[options] <type> <base64> [comment]`, LF or CRLF, lines up to 4096
  bytes, `#` comments.
- `ssh-ed25519` and `ecdsa-sha2-nistp256` keys load. RSA, DSA, other ECDSA
  curves, `sk-` keys, certificates and unknown types are skipped with a
  notice; they are not errors and the rest of the file loads.
- Options: a line loads only if, without its options, it grants Baud no
  more than sshd would with them. Only `no-agent-forwarding`,
  `no-port-forwarding`, `no-x11-forwarding` and `no-user-rc` pass (they
  turn off sshd features Baud doesn't have). Every other option is an
  error with its line number and the line loads nothing: `restrict`,
  `no-pty`, `command=`, `from=`, `environment=`, `principals=`,
  `expiry-time=`, `permitopen=`, `permitlisten=`, `tunnel=`,
  `cert-authority`, the security-key options and unknown options.
- A key named on any line that doesn't load (an error, or a skipped line
  that mentions it; comments don't count) loads from no line, so a copy
  left behind can't outlive a line the user restricted. A key on several
  valid lines loads once, from the first.
- The comment is the label if it is a valid `Label`; otherwise (none, too
  long, control or text-direction characters, not UTF-8) the label is the
  key's `SHA256:` fingerprint and a notice says why. Comments are never
  altered to fit. Bytes before the comment that aren't ASCII make the line
  an error.

`trust::load` merges the two files for the server:

1. Every valid authorized_devices entry is trusted as written.
2. A key authorized_devices refused (rejected line, or on several lines) is
   trusted by neither file.
3. A key in both files resolves to its authorized_devices entry alone (its
   label and scope), even when the authorized_keys line was rejected for
   its options; the authorized_keys line is reported as shadowed.
4. Other authorized_keys keys get the configured scope.

Rule 3 can give a key more than the configured authorized_keys scope (a
`full` device, authorized_keys at read-only). That is deliberate:
authorized_devices is the deliberate source, its lines name a scope, and
authorized_keys says nothing about Baud scopes. Taking the narrower of the
two would let turning the option on demote a paired device whose key is
also used for SSH. The reverse holds too: authorized_keys can never widen a
paired device's scope.

`ssh_file::read_authorized_keys(home)` reads `<home>/.ssh/authorized_keys`
with sshd's `StrictModes` checks: never as root; home, `~/.ssh` and the
file owned by the user (or root) and not writable by group or others;
symlinks followed but the real file and every directory on its real path
checked (up to the real home, or `/` for a file outside it); the open
handle re-checked against the checked inode; at most 1 MiB. What the server
must do: read the file only when the config opts in, with its own home
directory; treat `NotFound` as an empty file and any other error as "trust
no key from this file", logged; pass the bytes to `trust::load`; and read
it again, with the same checks, whenever it reloads authorized_devices.

## Fuzzing

The cargo-fuzz crate is in `fuzz/`, its own workspace outside the root one.
It needs nightly and `cargo install cargo-fuzz`:

```sh
cd crates/auth/fuzz
# New inputs go to the first directory; keep the committed seeds clean.
mkdir -p /tmp/ad-corpus
cargo +nightly fuzz run authorized_devices /tmp/ad-corpus corpus/authorized_devices -- -max_total_time=600
mkdir -p /tmp/ak-corpus
cargo +nightly fuzz run authorized_keys /tmp/ak-corpus corpus/authorized_keys -- -max_total_time=600
```

The `authorized_keys` target's first byte picks the configured scope; a
0xff byte splits authorized_devices (before) from authorized_keys (after),
so it also fuzzes the merge.

CI's `fuzz` job runs every target for 10 minutes on each PR that touches
`crates/auth/`, on the nightly pinned in `.github/workflows/ci.yml` (bump
it and cargo-fuzz together there). Its corpus carries over between runs in
the Actions cache. The property tests in `src/authorized_devices/tests.rs`,
`src/authorized_keys/tests.rs` and `src/trust/tests.rs` check the same
invariants (no panic, every line accounted for, no scope other than the
configured one, the merge rules) on stable, so the `server` job covers
them too.
