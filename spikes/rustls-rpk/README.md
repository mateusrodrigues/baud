# Spike: rustls raw public keys over QUIC and WebSocket (issue #8)

Mutual TLS 1.3 with RFC 7250 raw public keys (RPK) works in rustls 0.23.48.
It works on both crypto providers, with Ed25519 and P-256 keys, through
quinn and through tokio-rustls + tokio-tungstenite, using one rustls config
per side for both paths. Peers are pinned by a custom verifier, and every
negative case below is refused during the handshake. Three things Baud
must handle itself: session resumption (and so 0-RTT) skips the pin check on
both sides, quinn doesn't turn on 0-RTT for a custom rustls config, and
quinn's per-stream 0-RTT flag can't tell the server which data was early.

This is throwaway code that answers questions with tests. It isn't the shape
of `baud-auth`.

## Where it lives and how to run it

`spikes/rustls-rpk` is a standalone crate with its own `[workspace]` and
`Cargo.lock`. It's outside `crates/*`, so it isn't a member of the root
workspace. It doesn't touch the root `Cargo.lock`, `cargo build` or
`cargo xtask`, and it doesn't touch CI, which is being changed in another
branch. I chose this over `crates/netsim/examples/` because the spike pulls in
aws-lc-rs, tokio-rustls and tokio-tungstenite, and those would have landed in
netsim's dev-dependencies and CI job.

```sh
cd spikes/rustls-rpk
cargo test                                    # 20 tests, about 10 s
cargo clippy --all-targets -- -D warnings
cargo fmt --check
cargo run --release --example rpk_demo        # size/CPU table below
```

Every listener binds `127.0.0.1:0` and always has the pinned client verifier
with mandatory client auth. No test runs a listener without key
authentication.

| File | What it shows |
|---|---|
| `src/lib.rs` | Device keys, `PinStore`, the two pinning verifiers, the client and server configs, and QUIC/WebSocket helpers |
| `tests/handshake.rs` | Positive matrix and the negative cases (questions 1, 3, 4) |
| `tests/resumption.rs` | 0-RTT, ALPN on resumption, revocation against session tickets on both sides (question 2). The 0-RTT tests run through `Gate` (`tests/common/mod.rs`), a loopback UDP relay that holds the client's Handshake and 1-RTT packets, so the server always inspects early data mid-handshake |
| `tests/external_signer.rs` | A P-256 key that only exposes "sign this", as Secure Enclave and StrongBox do |
| `examples/rpk_demo.rs` | Bytes and CPU: RPK compared with the self-signed certificate fallback |

## Versions

| Crate | Version | Note |
|---|---|---|
| rustls | 0.23.48 | Latest release; 0.24 is only `-dev` so far |
| quinn / quinn-proto | 0.11.12 / 0.11.19 | Same as `sync_bench` in the root lock |
| tokio-rustls | 0.26.6 | |
| tokio-tungstenite / tungstenite | 0.30.0 | |
| ring | 0.17.14 | |
| aws-lc-rs / aws-lc-sys | 1.19.0 / 0.47.0 | Built here with the C toolchain present (cc, cmake, clang); not tried for iOS, Android, Windows or FreeBSD |
| rcgen | 0.14.11 | Key generation and fallback certificates only |

Toolchain: stable Rust 1.97 (from `rust-toolchain.toml`).

## 1. rustls: mutual TLS 1.3 with raw public keys

**Yes, on both sides, with both providers and both key types.**

- The API is
  `rustls::client::AlwaysResolvesClientRawPublicKeys` and
  `rustls::server::AlwaysResolvesServerRawPublicKeys`. Each wraps a
  `CertifiedKey` whose single "certificate" is the SPKI DER. The verifiers
  return `true` from `requires_raw_public_keys()` and check signatures with
  `rustls::crypto::verify_tls13_signature_with_raw_key`.
- There is no built-in pinning verifier. Both directions are custom code:
  `ServerCertVerifier` on the client, which needs `.dangerous()`, and
  `ClientCertVerifier` on the server. Together they're about 150 lines in
  `src/lib.rs`. The pin is the SPKI DER. A peer must send exactly one key,
  and the key must be Ed25519 or P-256.
- `signature_algorithms` is limited to `ED25519` and
  `ECDSA_NISTP256_SHA256`. This also makes a P-384 or RSA peer fail before its
  key is looked at (see question 4).
- RPK in rustls is TLS 1.3 only. The configs allow only TLS 1.3, and the
  TLS 1.2 verifier hooks return an error.
- After the handshake, `peer_certificates()` (rustls) and `peer_identity()`
  (quinn) return the peer's SPKI. The server maps that to a device and its
  scope.
- The TLS exporter works on both transports and both sides agree on it. That
  covers the 6-digit pairing confirmation number in the security model.
- SNI is turned off (`enable_sni = false`). The `ServerName` is a fixed
  placeholder that is never checked, so no host name leaves the client.
- Hardware keystores work. A `SigningKey` with a P-256 public key and a
  "sign this" callback that returns DER ECDSA (what Secure Enclave and
  StrongBox produce) handshakes on both providers and both transports
  (`tests/external_signer.rs`). It takes one keystore signature per full
  handshake and none on resumption.

### Providers

| | ring | aws-lc-rs |
|---|---|---|
| Ed25519 sign and verify | yes | yes |
| P-256 (ECDSA SHA-256) sign and verify | yes | yes |
| QUIC initial suite (AES-128-GCM) | yes | yes |
| Post-quantum key exchange | no; `crypto::ring::default_provider()` is **deprecated in 0.23.48** for this reason | yes, X25519MLKEM768 in the default provider |
| Handshake size (Ed25519, RPK, client to server / server to client) | 495 / 447 B | 1652 / 1470 B (the hybrid key share) |
| CPU per in-memory mutual handshake (release build, this container) | about 1.5 ms | about 0.35 ms |
| Interop with the other provider | yes | yes |

ring's default key exchange order put secp384r1 first in the trace, which
probably explains its higher CPU time. Both providers support everything the
design needs. aws-lc-rs is the provider rustls now recommends, and it adds
post-quantum key exchange; its cost is about 1.1 KB more per direction and a
C/CMake build.

## 2. Through quinn (QUIC), ALPN and 0-RTT

**Yes, quinn works unchanged with raw public keys.**
`QuicClientConfig::try_from` and `QuicServerConfig::try_from` accept the same
rustls configs.

- **ALPN:** `baud/1` is negotiated on both sides, including on resumed and
  0-RTT connections. A wrong ALPN is refused with alert 120. A client with no
  ALPN is refused over QUIC (RFC 9001 makes ALPN mandatory). Over TCP it is
  accepted with ALPN `None`, so the TCP server must refuse it itself.
- **0-RTT works with raw public keys** on both providers and both key types.
  - The server sees the device's SPKI while the early data is still arriving;
    rustls restores it from the ticket.
  - **The hook for #61 is the handshake state, not `RecvStream::is_0rtt()`.**
    On the server, quinn 0.11 sets `is_0rtt()` from `is_handshaking()` at the
    moment the application *accepts* the stream, not from the packets the
    data came in. A stream the client sent as 0-RTT but the server accepts
    after the handshake completes reports `false`
    (`is_0rtt_reflects_accept_time`). That case is safe: a replayed 0-RTT
    flight can never complete the handshake, so anything handled after
    completion comes from a live, authenticated client. But "completion" has
    to mean *success*: on the server, the `ZeroRttAccepted` future from
    `into_0rtt()` also resolves when the handshake fails (its bool is
    meaningless there), and buffered streams can still be accepted from a
    closed connection. So the rule for #61 is: before successful
    establishment, act only on a resync request; await `ZeroRttAccepted`,
    then require `close_reason().is_none()` before handling anything else.
    `is_0rtt() == true` is a correct "accepted early" signal, but `false`
    doesn't mean "not early data".
- **Gotcha 1:** quinn's `QuicServerConfig::try_from(rustls::ServerConfig)`
  keeps `max_early_data_size` as given, which is 0 by default. Only quinn's own
  `with_single_cert` helpers set `u32::MAX`. So with a custom rustls config,
  0-RTT stays off until the server sets `max_early_data_size = u32::MAX`
  (`quic::server_endpoint(cfg, zero_rtt)`). That's a safe default.
- **Gotcha 2: resumption skips the client verifier.** A TLS 1.3 resumed
  handshake doesn't ask for the client's key again, so a device that was
  unpinned while it still holds a ticket resumes successfully. Over QUIC its
  0-RTT request reaches the application before anything has checked the pin
  store. This applies to TCP too (`tcp_resumption_skips_verifier_too`). The
  restored `peer_certificates()` still names the device, so the fix is cheap:
  the server re-checks the pin store on every connection, resumed or not,
  before acting on any request, 0-RTT included. Tests cover both the gap and
  the re-check.
- **The client has the same gap.** A client that unpins a server key but
  keeps using the same `ClientConfig`, and so the same session cache, still
  resumes to that server and sends it 0-RTT data. `verify_server_cert` isn't
  run on resumption either
  (`client_resumes_to_unpinned_server_unless_config_rebuilt`). The exposure
  is limited: resuming needs the server's own session state. It matters
  when a server key is rotated or reported compromised. The fix: build a new
  `ClientConfig`, with a fresh session cache, whenever the client's pin set
  for a server changes. Re-checking `peer_identity()` after connecting comes
  too late, because the 0-RTT data has already been sent.
- **Rejection reasons don't reach the client.** If the server rejects a
  client key, the client has already finished its side of the TLS 1.3
  handshake, so it sees "connection lost". quinn reports the connect itself as
  successful. An application close during the handshake (the re-check above)
  is sent as a bare APPLICATION_ERROR with no reason (RFC 9000 §10.2.3). A
  client UI can't tell "revoked" from a network fault.

## 3. The same config for WebSocket over TLS

**Yes.** The same `Arc<rustls::ClientConfig>` and `Arc<rustls::ServerConfig>`
go into `tokio_rustls::TlsConnector` and `TlsAcceptor`. `tokio-tungstenite`'s
`client_async` and `accept_async` then run over the TLS stream. The pins are
checked during the TLS handshake, before any HTTP is parsed. Every positive
and negative case in `tests/handshake.rs` runs on both transports with the
same results. The TCP path differs from QUIC in three ways:

- TLS early data is off on TCP (`max_early_data_size` stays 0). Only QUIC gets
  0-RTT.
- A missing ALPN isn't refused by rustls on TCP (see question 2).
- In this spike the WebSocket path also uses ALPN `baud/1`. Strictly,
  WebSocket over HTTP/1.1 would use `http/1.1`.

## 4. What breaks, and that it breaks

Each case runs on both providers and both transports; most also run in
certificate mode.

| Case | Result | Who refuses, and why |
|---|---|---|
| Client key not pinned | refused | Server verifier: `NotPinned` (alert 46) |
| Server key not pinned (impostor) | refused | Client verifier: `NotPinned` (alert 46) |
| P-384 client key | refused | `PinStore::pin` won't enroll it. Even when forced into the store, the client can't sign with an advertised scheme, sends no certificate, and the server fails with "peer sent no certificates" (alert 116) |
| P-384 server key, even if pinned | refused | Server can't sign with the client's schemes: `NoSignatureSchemesInCommon` (alert 40) |
| RPK client against a server presenting a certificate (same key) | refused | `IncorrectCertificateTypeExtension` (alert 40) |
| Client presenting a certificate (same key) against an RPK server | refused | `IncorrectCertificateTypeExtension` (alert 40) |
| Client with no key | refused | RPK mode: at ClientHello (`IncorrectCertificateTypeExtension`). Certificate mode: "peer sent no certificates" |
| Wrong ALPN | refused | Alert 120 |
| No ALPN | refused on QUIC, **accepted on TCP** | The TCP server must check it |
| Revoked device with a session ticket | **TLS accepts**, server re-check refuses | See question 2 |

**A fallback to certificates can't happen.** rustls offers one certificate
type per side, not a list. An RPK client sends `server_certificate_type =
[RawPublicKey]` only. An RPK server requires `client_certificate_type` to
contain RawPublicKey and otherwise sends a fatal alert. There is no
downgrade negotiation to attack (`rustls/src/{client,server}/hs.rs`,
`process_cert_type_extension`).

### Fallback measured: self-signed certificate wrapping the device key

Raw public keys work, so the fallback isn't needed. It also works in this
spike (the whole matrix runs in `SelfSignedCert` mode too, pinning the
certificate's SPKI and ignoring the rest), so here is what it costs.
`rpk_demo`, one run, release build, loopback:

| Provider | Key | Mode | TLS client to server B | TLS server to client B | QUIC tx datagrams/B | QUIC rx datagrams/B | CPU µs per handshake |
|---|---|---|---|---|---|---|---|
| ring | Ed25519 | RPK | 495 | 447 | 8/5374 | 5/2734 | 1571 |
| ring | Ed25519 | cert | 702 | 656 | 8/5374 | 5/2742 | 1553 |
| ring | P-256 | RPK | 548 | 501 | 8/5374 | 5/2736 | 1650 |
| ring | P-256 | cert | 772 | 726 | 9/6802 | 7/4157 | 1405 |
| aws-lc-rs | Ed25519 | RPK | 1652 | 1470 | 9/6582 | 6/3934 | 353 |
| aws-lc-rs | Ed25519 | cert | 1859 | 1679 | 10/6608 | 6/3934 | 327 |
| aws-lc-rs | P-256 | RPK | 1707 | 1525 | 9/6574 | 6/3934 | 424 |
| aws-lc-rs | P-256 | cert | 1930 | 1751 | 13/9514 | 10/6813 | 405 |

- TLS bytes are an exact in-memory handshake with no session tickets.
- QUIC figures are a handshake plus a 4-byte echo, from the client's UDP
  stats (Initial packets are padded to 1200 bytes).
- CPU times are a mean over 300 handshakes and are noisy.

The certificate costs about 210 bytes per direction for Ed25519 and 225 for
P-256. With P-256 it pushes the QUIC handshake into extra datagrams. CPU time
is about the same in both modes.

## Gaps and open questions

- **Ticket eviction on revocation.** rustls' default `ServerSessionMemoryCache`
  can't drop tickets per device. The re-check above makes this safe. A custom
  `StoresServerSessions` that drops a device's tickets would also stop the
  revoked device's 0-RTT data from reaching the app at all. Setting
  `send_tls13_tickets = 0` turns off resumption and 0-RTT completely.
- **Error UX.** A rejected client can't learn why (question 2). If the
  clients need to show "this device was removed", that needs a design.
- **aws-lc-rs cross-builds** for iOS, Android, Windows and FreeBSD weren't
  tried. ring also has C and assembly, but fewer build requirements.
- **Non-rustls peers.** Every client goes through the shared Rust core, so
  this doesn't matter today. Platform TLS stacks (Network.framework,
  SChannel, browsers) don't offer RFC 7250, so a client that isn't on rustls
  would need the certificate fallback.
- **rustls 0.24** is in development. The RPK API may move; re-check when it
  ships.
- Not covered: handshake rate limiting, connection migration, and the server
  host key's storage format.

## Recommendation

**#60 (QUIC listener).** Use quinn with rustls and raw public keys as in
`src/lib.rs`:

- TLS 1.3 only, the aws-lc-rs provider (ring is the fallback if aws-lc-rs
  cross-builds fail), ALPN `baud/1`, SNI off.
- A custom pinning verifier on each side that also enforces Ed25519 or P-256,
  with `signature_algorithms` limited to those two.
- Re-check the pin store on every connection, resumed or not, before handling
  any request, and log the SPKI fingerprint of every failure.
- Turn on 0-RTT (`max_early_data_size = u32::MAX`) only together with #61.
  Before the handshake has completed successfully, the server acts only on a
  resync request, after the pin re-check. Everything else waits until
  `ZeroRttAccepted` has resolved and `close_reason()` is `None`. Don't rely
  on `RecvStream::is_0rtt()` for this (see question 2).
- On the client, rebuild the `ClientConfig` (fresh session cache) whenever
  the pins for a server change, so a cached ticket can't resume to an
  unpinned server.

**#62 (WebSocket fallback).** Use tokio-rustls with tokio-tungstenite, built
from the same client and server configs. Leave early data off and refuse
connections whose ALPN isn't `baud/1`. One open question for #62: since
mutual TLS with pinned raw keys can't pass through a TLS-terminating proxy,
WebSocket framing adds little over a plain TLS stream on TCP 19200, unless an
HTTP-level proxy hop is a goal.

Don't build the self-signed certificate fallback for now; RPK works
everywhere Baud's own code runs.
