# 隔离历史流的终端状态与显式分代恢复

- Status: accepted

注：`xp-ops xp history-stream-reset` 与隔离流恢复实现已随 ADR 0062 移除；本记录仅保留历史决定。

## 背景

接收方在 `(source_node_id, stream)` 上检测到 fork 后会写入 quarantine 并拒绝该流，
但 `next_epoch` 没有任何推进路径。源端 epoch 由确定性哈希导出，同一个冲突链会被永久重放：
日志反复出现 `ForkDetected`，outbox 永不排空，仓库 coverage 停止推进，管理员只看到
`partial` 和一个跨月的 permanent gap。

批量接收路径还会在段错误时回滚整个快照，把刚写入的 quarantine 一起丢掉，使每次重试都回到
「首次检测」，既无法稳定上报也无法被运维识别。

## 决定

把 fork 定义为按流的终端状态，并提供唯一的显式恢复入口，而不是放宽 fork 防护。

- `ProtocolError::ForkDetected` / `Quarantined` 携带 `StreamQuarantine`：
  源身份、流、被隔离 epoch、接收水位、`next_epoch`。
- 接收方在批量回滚之后重新持久化该 quarantine，使其跨重启保留；运行时状态暴露
  `quarantined_streams`。批量接收端点返回 `409 history_stream_quarantined`，
  `details.quarantine` 携带同一结构；重复冲突不再追加 gap 证据。
- 源端按流隔离：记录 quarantine、停止采集该流、从 replay 窗口、journal 页与未加载尾部判定中
  排除该流的行，并保留未 ACK 行作为证据。`source_delivery.state` 报告
  `stream_quarantined`。其他流、tombstone 与真实 ACK 语义不变。
- 解除隔离只允许本机签名命令 `xp-ops xp history-stream-reset`。预览给出被放弃 epoch、接收水位、
  目标 epoch、待删除行统计和一个绑定集群、源身份、流、两个 epoch 与接收水位的指纹。
  提交要求 `--apply --yes --expected-fingerprint`，在单个 SQLite 事务中删除该流旧 epoch 的
  全部 outbox 行并写入新的控制快照，然后把该流 epoch 设为 `next_epoch`、序号归零、
  前驱 hash 清空。
  指纹同时绑定待删除行数与字节数；提交在事务内重新核对，预览之后隔离身份或行集合变化
  则以冲突失败、不删除任何行，而不是删掉另一批不可替代的行。
- 目标 epoch 取被放弃 epoch + 1 与接收方建议值的较大者，避免控制快照丢失后 epoch 回退。
  被放弃 epoch 取该流本地 epoch 与 quarantine 记录 epoch 的较大者，因此一条流可以连续
  reset 多次而不会重复使用已放弃的 epoch。
- 接收方接受新 epoch 的条件是序号 0、无前驱 hash 的完整签名新链；满足该形状时允许前跳，
  按「已声明损失」记一条永久 gap。原因：源端可能对多个收集器先后 reset，落后一个 epoch 的
  收集器必须能收敛；`EpochGap` 不是隔离类错误，若要求严格 `+1`，该收集器会永久重试且没有
  任何 reset 入口可用。保留原严格 `+1` 的只有 retained-anchor 交接路径，它不属于分代恢复。
  接受时清除隔离，并记录 `stream_fork_reset` 永久 gap 覆盖被放弃的旧 epoch 后缀。
- 已提交的旧 epoch 记录保留可查；恢复不删除、不改写接收方历史，也不改变源身份、成员或
  删除意图。

## 代价与兼容性

- 被放弃的未 ACK 行是本机 outbox 的唯一副本，删除即丢失。命令要求显式指纹确认，仓库侧以
  `stream_fork_reset` 永久 gap 保留这一损失声明；历史继续 `partial`。
- 接受实时流名与 `tombstone`。重置 `tombstone` 会清空持久 marker 映射，下一次采集按新 epoch
  重新发出全部删除意图。`*-backfill-*` 与未知流名必须走各自的交接恢复入口。
- `LocalSourceState` 新增 `quarantined_streams`，`LocalSourceStreamState` 新增可选的 per-stream
  epoch。旧快照经 `serde(default)` 读取为「无隔离、沿用节点 epoch」，行为不变。
  旧版本读取包含隔离或 per-stream epoch 的快照会忽略这些字段并可能重放旧 epoch，
  因此发布该修复后不得把节点降级到缺少该字段理解的构建，除非先完成隔离流的恢复。
