# spec

The wire protocol specification, documentation for Baud's OSC 7501 and
OSC 7577 support, and the test vectors that server and client both run against.

- [protocol.md](protocol.md): overview, transports, connection lifecycle and
  the version handshake. Start here.
- [control-plane.md](control-plane.md): JSON-RPC 2.0 envelope, method naming,
  methods and error codes.
- [data-plane.md](data-plane.md): binary frames, acks, flow control, attach.
- [scopes.md](scopes.md): which calls and frames each access scope may
  make, generated from the methods' declared access. Don't edit by hand;
  regenerate with `BAUD_UPDATE_SCOPES=1 cargo test -p baud-server --test scopes`.
- [osc-7501.md](osc-7501.md): OSC 7501 (program status) as Baud implements
  it, and the format of its conformance vectors in
  [vectors/osc-7501.json](vectors/osc-7501.json).
- [osc-7577.md](osc-7577.md): OSC 7577 (program resume) as Baud implements
  it (tokens, reports, records, the resume journal and the resume engine
  with its trust rules), and the format of its conformance vectors in
  [vectors/osc-7577.json](vectors/osc-7577.json).
- [sequences.md](sequences.md): the other sequences the server acts on:
  OSC 133 prompts, OSC 9;4 progress, OSC 7 working directories (opt-in)
  and OSC 52 clipboard writes, relayed to the active client.
- [schemas/](schemas/): JSON Schemas for the control plane, generated from
  `crates/proto`. Don't edit by hand; regenerate with
  `BAUD_UPDATE_SCHEMAS=1 cargo test -p baud-proto --test schemas`.

The protocol is a skeleton: open questions are marked **TODO** with the issue
that tracks them.
