# 企业 PostgreSQL 容量预检与迁移门槛

在安装、迁移或维护前，用 [enterprise_pg_capacity.py](../scripts/enterprise_pg_capacity.py)
评估管理端 PostgreSQL 的目标卷。工具读取指定的 PGDATA 元数据或容量证据，
输出 JSON。数据库、Kubernetes 和存储后端的证据由已授权的部署方提供。

一次 kind 交付审查记录了约 2.4 GiB 的 PGDATA、约 2.03 GiB 的管理数据库、
1 GiB 的 PVC 标称请求，以及约 886.2 MiB / 2 GiB 的采集使用量和上限。
kind 的本地存储可从节点共享文件系统继续分配块。按 1 GiB 配额实际限制的卷
无法容纳已有数据。实际扩容需求须以本次测量和维护预算为准。

## 采集同一目标的证据

部署方记录集群、namespace、Pod/容器与 PVC/PV UID、PostgreSQL 实例、挂载路径、
采集时间和候选版本，把这些身份绑定到证据文件。对照 PG 实例的 `SHOW data_directory`，
在其 Linux 挂载命名空间内，以 PostgreSQL 的运行身份采集。只传明确的目录参数。
测量适用于全新卷上已准备好的空 PGDATA 目录，也适用于已初始化实例。

```sh
python3 -B scripts/enterprise_pg_capacity.py measure --mode existing --directory "$PGDATA"
```

首次初始化前使用 `--mode fresh`，验证目标目录为空。仅在退出码为 0 且
`status=measured` 时使用输出的 `filesystem`。检查 Pod 中该路径实际位于目标
PVC，核对 PVC 到 PV 的双向绑定及 UID。卷重新绑定、节点变化、重启、扩容和维护
计划变化后重新采集。离线评估可复用同一份输入以复核计算，任何部署动作都需要
来自当前目标的采集。活动实例扫描期间若文件消失或权限不足，应协调写入方并重采。
扫描前后无法提供原子快照，部署方应预留采样期间的写入，并在停写后、变更前再采一次。

| 证据 | 字段及口径 |
| --- | --- |
| PGDATA 和 PostgreSQL WAL | `filesystem.pgdata_allocated_bytes` 源自目录树中文件与目录的已分配块（`st_blocks × 512`），同一 inode 只计一次。包含所有库、索引、TOAST、系统文件及同目录下的 WAL。WAL 子集为 `filesystem.wal_allocated_bytes`。独立 WAL 挂载、外置表空间、嵌套挂载或无法完整遍历的目录保持拒绝，须由部署方逐卷评估。此处 WAL 指 PostgreSQL 的 `pg_wal`。 |
| 当前文件系统空间 | `filesystem.available_bytes` 源自 `statvfs` 的 `f_bavail × f_frsize`，使用普通运行身份可用块。共享卷上的其他租户可消耗同一余量。 `filesystem.mount_writable` 反映只读挂载标识。测量还会用 `access(2)` 核对当前真实 UID 对可写挂载的目录写入与搜索权限。部署方另行核对实际运行身份和存储驱动的写入权限。 |
| PVC 请求与已绑定容量 | `pvc.request_bytes` 取 `spec.resources.requests.storage`，`pvc.bound_bytes` 取现用 Bound PVC 的 `status.capacity.storage`。统一换算字节。 `pvc.ready` 仅在卷绑定与身份验证完成、PVC 无待决或失败的扩容条件、驱动和节点确认扩容完成时为 `true`。已知待处理或失败传 `false`，无法判断传 `null`。 `pvc.allow_expansion` 来自该 PVC 实际绑定的 StorageClass 的 `allowVolumeExpansion`，已确认省略或不支持时为 `false`，无权读取或无法确认时为 `null`。 |
| 真实硬配额 | 后端或文件系统实际限制写入时传 `quota.kind=enforced`，同时提供同一配额范围的 `quota.limit_bytes` 和 `quota.used_bytes`。用后端、CSI 或文件系统的权威用量与限值，单位和分配口径须与测量可比较，范围须覆盖全部 PGDATA。多个配额时须核实各范围并提供剩余字节最少的一组。已核实卷没有独立硬配额时传 `none`，权限、驱动口径或最紧配额无法确认时传 `unknown`。有多个文件系统时逐卷评估并保持本工具的门槛拒绝。 |
| 数据库及索引 | `postgres.database_bytes` 用当前管理库的 `pg_database_size`。 `postgres.indexes_bytes` 可用同一数据库中的索引大小汇总，仍属于库内占用。SQL 大小与物理分配的口径可能有差异。 |
| 采集占用与上限 | `capture.used_bytes` 与 `capture.limit_bytes` 取同一管理 workspace 的[采集容量和保留策略](web-console.md#capture-capacity-and-retention)，仅用于解释采集状态。采集主体会影响 PG 增量预算，同时保留账务、收据、索引、WAL 及其他数据库增长预算。 |

数据库和索引用量可在已有授权的 PG 会话中采集。沿用现有身份与
`verify-full` TLS 设置，超时或权限不足时记录缺项。只保留查询得到的数字。

```sql
BEGIN READ ONLY;
SET LOCAL statement_timeout = '15s';
SELECT pg_database_size(current_database()) AS database_bytes;
SELECT COALESCE(sum(pg_total_relation_size(oid)), 0)::bigint AS indexes_bytes
FROM pg_class
WHERE relkind = 'i' AND NOT relisshared;
COMMIT;
```

在共享文件系统上，评估工具同时使用文件系统的实际余量和已核实的配额。
命名空间 ResourceQuota、后端总池可分配容量、inode 数、快照空间及备份目标空间
由部署方另外核对。目录块统计可能受文件系统的压缩、共享块、延迟分配和快照影响。
遇到口径不兼容的驱动，保留未知结果并获取驱动数据。

## 计算预留

以下四项由部署方按业务量、采样窗口和维护方案配置，单位为字节。每项均须明确填写。

- `reserve.data_growth_bytes` 是当前占用以外预计新增的非 WAL 物理块。包括采集带来的
  增长、索引及其他共用空间的可预见增长。新装要覆盖初始化后的数据和系统目录。
  迁移到新空卷时，按隔离恢复演练测量整个目标非 WAL 占用及增长后填入。
- `reserve.wal_peak_bytes` 是同一 PGDATA 文件系统上计划覆盖的 WAL 总量，大于零。
  获取正常写入、迁移和备份期间的 WAL 高位，并纳入归档滞后、复制槽和最长停顿场景。
  PostgreSQL 的 `max_wal_size` 是检查点控制目标，实际 WAL 可超过它。
- `reserve.maintenance_bytes` 是同时存在的额外非 WAL 峰值，比如索引重建、
  表重写、迁移临时文件以及放在同一卷上的备份暂存。基于演练测量实际峰值。
  某项已计入数据增长时只保留一次。不同卷上的备份和并行恢复另算。
- `reserve.safety_bytes` 覆盖测量误差、采样到维护之间的不可预测写入和共享卷余量波动。
  只有明确无增量的项目才填零。预留耗尽或实测增长超出预算时，保持停写并重算。

```text
额外 WAL = max(0, WAL 总量预算 - 当前 WAL 已分配块)
额外所需 = 数据增长 + 额外 WAL + 维护空间 + 安全预留
最低 PVC = 当前 PGDATA 已分配块 + 额外所需
严格配额可用 = 硬配额 - 同一配额的当前占用
有效可用 = min(文件系统可用, 严格配额可用)  # 有真实硬配额时
```

无硬配额时有效可用等于文件系统可用。最低 PVC 与 PVC 请求、已绑定容量分别比较。
有效可用与额外所需比较。配额或文件系统满时拒绝。建议 PVC 请求取最低 PVC、现有请求
和已绑定容量的最大值，可按驱动最小增量向上取整。数据库、索引和采集指标单列。
采集上限内的会话也会产生行、索引、收据和 WAL，不能从该上限推导出 PG 卷的上限。

## Helm 和上线工具接口

在启动 `bootstrap.yaml` 或运行管理端迁移前，在部署流水线中调用 `assess`。
Helm 用部署方审核后的字节建议设置实际 PG PVC 申请值。仓库的
[Kubernetes 启动清单](enterprise-kubernetes.zh-CN.md) 接入已有 PostgreSQL，
管理状态 PVC 与 Gateway WAL PVC 各有自己的用途。扩容计划须指向实际 PG PVC。

```sh
python3 -B scripts/enterprise_pg_capacity.py assess pg-capacity-evidence.json
# 也可将同一 JSON 从 stdin 传给 assess -
```

输入是 `schema_version: 1` 的单一 JSON 对象，`mode` 取 `fresh` 或 `existing`。
数值使用非负字节整数（小于 2^63）。布尔量使用 JSON 布尔值。数值或状态未知时传
`null` 或省略该字段，采集不全时可省略整个分组。硬配额以外的 `quota` 分组只传
`kind`。示例使用接近审查记录的合成数字，四项预留仅用于演示。

```json
{
  "schema_version": 1,
  "mode": "existing",
  "filesystem": {
    "pgdata_allocated_bytes": 2577399808,
    "wal_allocated_bytes": 268435456,
    "available_bytes": 8589934592,
    "mount_writable": true
  },
  "pvc": {
    "request_bytes": 1073741824,
    "bound_bytes": 1073741824,
    "ready": true,
    "allow_expansion": false
  },
  "quota": {"kind": "none"},
  "postgres": {"database_bytes": 2180000000, "indexes_bytes": 251658240},
  "capture": {"used_bytes": 929248051, "limit_bytes": 2147483648},
  "reserve": {
    "data_growth_bytes": 268435456,
    "wal_peak_bytes": 536870912,
    "maintenance_bytes": 402653184,
    "safety_bytes": 134217728
  }
}
```

上线工具只在 `assess` 退出码为 0、JSON 的 `schema_version=1` 且 `status=pass`，
并核实证据绑定到当前目标后继续。连续部署阶段分别核对变更后的输入。
保留 `blockers`、`unknowns` 和 `warnings` 供审查。

| `assess` 退出码 | `status` | 处置 |
| --- | --- | --- |
| 0 | `pass` | 通过本次容量门槛。已有环境还需完成备份、恢复演练和回滚预案。 |
| 1 | `blocked` | 已知空间不足、挂载只读、或 PVC 尚未完成绑定或扩容。保留拒绝并解决相应原因。 |
| 2 | `unknown` | 容量关键证据缺失或无法读取。获取证据并重跑。 |
| 2 | `invalid` | 输入版本、类型或数据约束错误。修正证据后重跑。 |

- 新装可用 `calculation.minimum_pvc_bytes` 输出提前定尺，容量评估仍须等实际绑定、
  确认可写挂载、空目录测量和配额证据。已有环境必须读取真实目录占用，PG SQL
  大小或 PVC 状态不能替代目录测量。
- PVC 的诊断和步骤在 `blockers` 与 `pvc_action`。已知需要较大 PVC 且现用类支持扩容时
  输出 `plan_expansion`，已知不能扩容时输出 `plan_replacement_volume`，信息不足时
  输出 `verify_expansion_support`。已经请求较大容量时要核对绑定与节点扩容完成，再采集真实余量。
- 驱动权限、PGDATA 读权限、配额、PVC 状态和大小、预留缺失都会阻止上线。SQL 数据库
  与索引汇总、采集监视数据缺失是诊断告警。PVC 已足够时，StorageClass 能否扩容不影响本次门槛。

## 已有环境的维护和回滚

1. 记录当前版本及摘要、PG/PVC/PV 身份、管理端发布检查点、权限、账务和 durable ACK 水位。
   按[生产冻结与备份指南](management-pg-recovery.md#production-management-freeze-and-cut)
   持续关闭写入接纳、排空已接纳操作及回复，并保存可校验的受保护备份。
   确保备份包括回滚所需的配置、角色、密钥引用和匹配的管理端版本。备份目标单独预检。
2. 在隔离目标使用授权的备份恢复流程，比较 schema、实际业务数据、权限、账务和每流 ACK 坐标，
   并用匹配版本演练启动和回滚。测量恢复、迁移和索引操作期间的峰值并更新预留。
   测试目录中的样例恢复只覆盖其已声明的 fixture 范围。生产恢复需相应的隔离目标与业务证据。
3. 支持扩容时，经审批只增大实际 PG PVC 请求。等控制器和节点扩容完成，读取实际文件系统余量、
   PVC 状态和配额后重跑。不能扩容时，单独配置较大目标卷，保留原卷和备份，核实旧 PV 的回收策略及
   所属控制器的 PVC 保留策略，并按[恢复并切换管理代](management-pg-recovery.md#promote-a-restored-management-epoch)
   在隔离的新目标执行恢复和验证。切换前分别评估复制或恢复期间的源和目标。
4. 验证管理端 schema、数据和发布结果，以及真实 Gateway 收据、账务和 ACK 进度后，再按生产恢复
   流程开放。若容量、恢复比对或迁移失败，持续保持写入围栏，按检查点决定恢复旧卷或从验证过的
   备份还原。若新代已经接收写入或 ACK，先处置差异并恢复一致的业务水位，避免把流量直接切回旧卷。
   经审批完成留存期和回滚窗口后再处置旧卷。容量预检和失败处置禁止自动清库、删卷或缩卷。
