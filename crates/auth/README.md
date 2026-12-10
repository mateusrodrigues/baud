# baud-auth

Device keys, access scopes and the authorized_devices parser. Pairing, peer
verification, the scope checker and audit types come later.

## authorized_devices

One trusted device per line, in the OpenSSH public-key format (so
`ssh-keygen -lf` shows fingerprints), then a label, a scope and the date the
key was added:

```text
# Comments and blank lines are ignored.
ssh-ed25519 AAAAC3Nz... label="Pixel 9" scope=full added=2026-12-04
ecdsa-sha2-nistp256 AAAAE2Vj... label="iPhone" scope=read-only added=2026-12-05
```

- Key types: `ssh-ed25519`, and `ecdsa-sha2-nistp256` for hardware keystores
  that can't hold Ed25519. Others, and OpenSSH options before the key
  (`restrict`, `command="..."`, ...), are errors.
- Attributes: exactly `label`, `scope` and `added`, each once, any order.
  `label` is double-quoted (escapes: `\"`, `\\`), 1 to 64 characters, with no
  control or text-direction characters. Unknown attributes are errors.
- Scopes: `full`, `input`, `read-only`, `session:<uuid>` (read-only within
  that session).
- `added`: a real `YYYY-MM-DD` date.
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
