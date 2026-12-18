# Enterprise Kubernetes deployment

Follow the [cluster startup guide](../../docs/enterprise-kubernetes.zh-CN.md) to supply PostgreSQL, Redis, TLS material and matching Linux images. Apply the rendered manifests in stages.

1. `bootstrap.yaml` initializes the database schema.
2. `management.yaml` starts the management service. Publish the first Plan and issue employee access.
3. `gateway.yaml` starts two independent Gateways. Complete [WAL registration](../../docs/enterprise-wal-registration.zh-CN.md) before opening traffic.

Use matching builds that support managed Tier 2. Gateway prepares its sender on the
existing isolated content volume. Management starts in sync-only mode and gains
managed receiving with the trusted WAL mount in the final configuration. The
workspace capture policy defaults to OFF and is independent of this provisioning.

The trusted deployment operator can run the [WAL registrar and v2 receiver](../../docs/enterprise-wal-registration.zh-CN.md#4-启用自动登记与热刷新)
to pick up same-Pod restarts automatically. A replacement Pod on an existing claim
requires a fenced holder transfer and a scoped takeover proof. Retain previous
producer bindings and verify durable receipts before reopening traffic.

The [Helm registrar](../../docs/enterprise-helm.zh-CN.md#可选的集群内-wal-登记器)
can run in the cluster after the v2 receiver has accepted its initial checkpoint.
It is disabled by default. Start with `walRegistrar.enabled=true` and
`walRegistrar.apply=false`. Verify the pinned workload identities and stop any
external writer before enabling updates. Even preview requires trusted command
execution in the two Gateway Pods and the named Management Pod. A Management Pod
replacement requires an updated name in the release values.

For an existing kind deployment, adapt the [example migration profile](local-kind/wal-registration.json)
to the trusted deployment baseline, then follow the [staged cutover runbook](../../docs/enterprise-wal-local-kind.zh-CN.md).
Set its context, namespace, workspace and minimum retained producer count from the operator inventory before use.
