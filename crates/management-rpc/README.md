# Enterprise management RPCs

Management exposes `NodeEnrollment.Enroll` and `NodeEnrollment.Renew`
on the existing TLS listener. Enrollment requires an enabled workspace join grant and
a signed CSR. Renewal and business calls require an authenticated client
certificate and current node authorization in PostgreSQL. The caller cannot
choose a workspace by changing request fields. Service-account tokens and
request metadata do not establish a node identity.

A revoked identity returns `PERMISSION_DENIED` with `hiroute-node-revoked: 1`.
A business rejection without that marker does not retire the node. Expired or
missing client certificates cannot authorize business calls.

Usage reporting always uses the direct, loss-tolerant Tier 1 path. Each immutable
batch has a content-addressed identity. PostgreSQL commits its records and
idempotency checks before Management returns an acknowledgement. Retrying a lost
response cannot charge the same event twice. Acknowledgements do not make the
Gateway's unacknowledged in-memory backlog durable across a crash.

Optional `GatewayBilling.Append` records content-free shadow accounting evidence.
The service uses the same mTLS authorization and verifies the active workspace,
process and offered bundle before Management stamps the source identity. Its
appender returns a Stream ID only after Redis persistence confirmation. It is
disabled unless the process supplies a billing appender for that workspace.
Successful SyncConfig replies advertise `hiroute-billing-shadow: v1` only for
those workspaces. Direct remains the authoritative accounting source during
shadow validation. Historical Stream consumers use the authenticated envelope
and can continue after the originating Gateway has been replaced.

Optional Tier 2 lifecycle/content and raw upstream captures share the authenticated
listener. Their policies come from Management. Fresh process coordinates are
validated against the committed configuration and workload identity. Tier 2
bindings are derived from that identity in PostgreSQL, with no operator-owned
volume assignment or producer-registration file.

PostgreSQL supplies the workspace/control-epoch fence. Configuration
snapshots remain memory-only at Gateway, and every new process must obtain a full
valid snapshot before readiness.

See [management SyncConfig](../../docs/management-gateway-sync.md),
[cluster state](../../docs/gateway-enterprise-state.md), and
[Helm deployment](../../docs/enterprise-helm.zh-CN.md) for the serving contracts.

## Validation

Workload authentication and TLS lifecycle scenarios are in tests/workload_auth.rs
and tests/tls_listener.rs. Billing admission unit cases are in
src/usage/billing/tests.rs; the workload suite also covers the new service
and per-workspace capability negotiation. The isolated PostgreSQL scenario in tests/usage_postgres.rs
covers commit failure, lost acknowledgement retry and database restart. Tier 2
source and producer coordinate guards live in src/tier2/tests.rs.

Old WAL authority, reload/checkpoint and loss-evidence RPC configurations are
unsupported and rejected as unknown input fields. Deploy matching Management,
Gateway and manifests as one upgrade, drain pending historical usage before
retiring the prior binaries, and retain the original volume evidence under the
operator's data-retention policy. Startup does not replay old volume contents.
