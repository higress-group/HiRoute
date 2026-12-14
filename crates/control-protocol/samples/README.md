# Wire samples

These four textproto/binary pairs exercise the shared Protobuf layout and both
generated RPC methods. All identities and authorization bytes are synthetic.
The publication, pricing and network bodies are wire fixtures with deliberately
unsupported schemas. They are never accepted as production BundleManifest inputs.
The contract's state vectors are in the crate README. Production snapshot,
authentication, PostgreSQL and accounting evidence comes from their own adapters.

Regenerate each `.pb` with the pinned vendored `protoc` selected by build.rs,
passing the associated message name to `--encode` and its `.textproto` on stdin.
For example, from the crate directory, with `PROTOC_PATH` set to that executable,

```sh
"$PROTOC_PATH" --proto_path=proto \
  --encode=hiroute.control.v1.SyncConfigRequest \
  proto/hiroute/control/v1/control.proto \
  < samples/sync-request.textproto > samples/sync-request.pb
```

The other message names are `SyncConfigResponse`, `ReportUsageBatchRequest` and
`ReportUsageBatchResponse`. The wire_roundtrip integration test exchanges these
protoc-produced bytes over a real loopback gRPC listener using the generated
Rust client and server. The plaintext listener belongs exclusively to that
interoperability fixture. Production enterprise RPC requires the documented TLS
and workload identity boundary.

The SyncConfigResponse sample includes field 10's explicit SharedDecision source
credential membership and a synthetic HMAC value with the existing exact 32-byte
shape. The schema-valid material fields remain part of the overall synthetic
wire fixture with deliberately unsupported business publication payloads.
