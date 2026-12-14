# T18 隔离恢复库检查点比对

`scripts/management-restore-compare.py` 离线读取指定的 JSON 文件，输出一份 JSON 到标准输出。适用的输入格式为 T17 的 `hiroute.isolated-pg-backup/v1`。在保留 T17 两集群演练结果的主机上，从本仓库根目录运行以下命令。`RUN` 指向**同一次** T17 主机演练的输出目录，`NEW_EPOCH` 是恢复方为这次演练选定的新代次。

```sh
python3 -B scripts/management-restore-compare.py \
  --manifest "$RUN/demo/backup/manifest.json" \
  --manifest-sha256 "$(cat "$RUN/demo/manifest.sha256")" \
  --receipt "$RUN/restore/receipt.json" \
  --restored-facts "$RUN/restore/restored-facts.json" \
  --old-control-epoch control-2 --new-control-epoch "$NEW_EPOCH"
```

示例中的 `control-2` 是 T17 demo 写入的旧代次。清单摘要取自备份时独立留存的记录。工具核对清单原始字节、T17 回执中的清单与归档摘要、源库标识、隔离目标标识、停写状态和检查点摘要。归档字节的校验由 T17 负责。T17 的恢复事实文件本身没有目标库标识或签名，需要从可信的演练目录取得，并与该次回执一起保管。输出中的 `input_sha256` 可以复核这次实际读入的文件。

如果 T17 尚未产出完成回执，仍可省略 `--receipt`，比较已取得的清单和隔离库事实。工具会保留检查点差异，并以 `incomplete` 和退出码 2 标明来源核验尚未完成。

## 两个采样时点

1. **重开写入前**，`--restored-facts` 对应所选备份恢复后的原始检查点。工具比较所有表的行数和内容摘要、schema 摘要、序列、配置与 Plan 版本、发布头、操作与补偿、账务版本和金额、正文、墓碑及持久 ACK。版本行以业务键配对，计费合计按币种配对。ACK 使用 `(workspace, control_epoch, producer_epoch, stream)` 四元组。备份中已存在的旧代前缀应保留原值，新增旧代坐标或推进旧代前缀都会产生差异。摘要变化可以检出行数相同的内容替换。
2. **重新同步并产生新调用后**，如果集成方另有来自同一隔离目标、按 T17 格式采样的事实文件，可追加 `--after-resync-facts "$AFTER"`。此阶段只比较 ACK。历史代次的全部前缀应冻结，新代至少有一个正水位。旧代的同一流从 2 增至 3 会报告 `old_epoch_advanced`，即使新代的同一生产者、同一流也已确认成功。没有新代正水位时，此阶段的正例证据不足。后续合法写入会改变业务表总量，要判断新增业务行的来源，还需要逐请求的 WAL、计费和删除回执。

| 退出码 | comparison | 含义 |
| --- | --- | --- |
| 0 | match | 指定检查点一致，若提供第二份采样，其 ACK 也符合上述条件 |
| 1 | different | 存在可定位的差异，`differences` 给出坐标、预期值、观测值和原因 |
| 2 | incomplete | 文件、摘要、回执、代次或采样不满足比较条件；见 `error`（参数用法错误见标准错误） |

`restore_accepted` 始终为 `false`。新代参数表达预期，不能证明控制面实际安装了该代次。T17 的实例、计费、正文和墓碑数据来自 `t17_demo`。完整 T18 还依赖真实恢复包、T07/T11 双进程换代与 Gateway 重同步、T12 的旧 WAL 拒收和新请求入账、Redis 新命名空间及仅续办备份内的补偿、恢复后内部授权和撤销状态对照。外部凭据效力需由供应商侧验证。

离线回归入口为 `python3 -B scripts/test-management-restore-compare.py -v`。测试使用合成的 T17 形状 JSON，覆盖比对器的退出码和差异证据。
