# 集群长期历史数据仓库演进历史

> 这里记录影响后续实现的关键决策；规范正文仍以 `./SPEC.md` 为准。

## Decision Trace

- 按 [ADR 0059](../../adr/0059-gha-resource-evidence-release-provenance.md)，`release.yml` 改为直接
  校验并消费 `.github/workflows/resource-evidence.yml` 在 `main` 上产出的
  `resource-evidence-<run_id>` artifact（`push` 与 owner `workflow_dispatch` 均须匹配
  `head_sha == target_sha` 以对齐 `resource-evidence.yml` tip-only 约束，支持自动解析或可选
  `resource_evidence_run_id` 固定，分页与元数据缺失均 fail closed，安全解压并严格要求恰好包含
  `resource-evidence.json` 与 `resource-workload.log`），移除手工 GPG 签名证据 commit 与硬编码
  指纹；release 资产保留两份证据文件和 `resource-evidence-manifest.txt`（含摘要校验来源），全部
  v2 摘要与 10x 门禁不变。
- 生产 v3.52.5 观测显示 retention cursor 落后约 30 天，约 21 页/24h 低于当前
  ~60k rows/day 的新增量，backlog 单调增长；分区摘要又在每次 retention 改写后
  全量失效，启动时的进程内 backlog flag 为 false，导致重建与 retention 并发并反复
  从空缓存开始。修复为：retention 由专用五秒 worker 每本地两秒片最多推进 8 页，
  每页同时受 1024 行与 decoded payload 8 MiB 限制，且不被 historical ingest 或
  source backfill 门禁；分区重建 barrier 由持久 retention cursor 在启动时重建，
  cursor 清空后才从空缓存一次重建。runtime status 暴露 backlog/lag/partition 完成位。
- 生产 v3.52.3 观测到一个 `runtime` summary 块解压后约 108.8 MB，旧路径每块
  0.86–1.16 s 的 `serde_json::Value` 全量解析与重序列化占满维护预算；活跃尾块反复
  标脏，按 source 字典序选择又让后续块长期饥饿。摘要改为 dirty/append_only 语义：
  尾块从已提交 digest 续算，更新、删除、tombstone、迟到插入和 predecessor 行强制整块
  重建；dirty 按首次标脏时间最老优先。canonical 顶层 `RawValue` 路径与旧路径逐字节
  相同。v3 页仍以 `dirty=1` 对旧二进制可见，deep verification 由新客户端以
  `sequence_blocks=all` 显式启用 4096 块页，旧客户端保留 1024 块 v1 回退，2 MiB
  direct-response 预算由发送端回退/拒绝强制执行。
- 生产观测显示大仓库的维护页与 source 投递状态每次提交都重写整份控制快照：仓库节点
  11 小时写入 304 GB（单次约 20.75 MiB），源节点每次 ACK/状态更新约 1.7 MiB，而同期净数据
  只有 KB/s 级。控制状态改为按持久化紧迫性分级：采集进度、接收水位、tombstone、gap 和回填
  游标仍与行同事务立即提交；维护游标与投递可观测状态合并到固定五分钟边界，崩溃只重放有界
  幂等维护。内容及聚合元信息未变化且无过期行的 retention 页不再开启重写历史行的事务，但仍会
  清理过期修复缓存段；ACK 只删除 journal 行并更新持久投递状态，有界重放窗口由 hydration 重建；
  待投递头部只读取匹配投递顺序索引的游标列，仅旧格式空游标行回退读取一次 wire；分区摘要重建
  改为 2048 行页，五秒复制 worker 在本地两秒片内最多推进 16 页；存在 retention backlog 时
  暂停重建，收敛后再继续，避免变更页反复清空进度。控制快照
  格式与关键提交原子性不变，旧二进制仍可安全回滚。

- 分析生产仓库的实际占用后，将分钟级 rollup 保留从 7 天收紧为 3 天；90 天五分钟级、随后小时级和 24 小时 signed wire 修复缓存保持不变，避免把配额上限误当作合理容量。

- gap 查询在计算元数据上限前按完整标记身份去重，避免恢复账本与活动 gap 重复造成错误拒绝；独立原因和独立 gap 的硬上限保持有效。

- 首个历史仓库基线回填改为独立的签名 backfill 流：schema stream 使用带 source 标识的 backfill
  stream，tombstone 使用 `tombstone-backfill-<source_node_id>`；实时 source sequence/outbox
  不再被历史页占用。页 wire 在应用前持久化，恢复时重验身份、签名、归属、epoch、sequence 和
  hash-chain，记录导入、ACK 与 cursor 只在同一成功提交中完成，未确认原文保留到真实 ACK。
- 旧格式 source-journal 页恢复要求当前本地派生 identity，整页接收失败时回滚已应用段；其拥有的
  journal wire 不被普通 source ACK 提前删除。新格式本地页在 Ready peer catch-up 前优先恢复，历史
  source 的 mesh、IP 与 endpoint 工作集保持有界；stale rebuild 先于读取下一页 cursor，未确认页
  存在时阻止重建并保留原文，采集期间状态变化则丢弃采集结果并重试。
- 无条件排除本地 standby 会阻断 Ready US 的连续接收；保留 Ready 本地备用，失败后下一周期回到 primary，源 epoch 与未 ACK 原文不变。
- 持续写入会让等待空页的摘要完成位饥饿；最后一页提交后即检查 dirty 集合并持久化完成，保留有界预算、旧 peer fallback 与永久 gap 语义。

- 修复 source delivery 在公网 primary 恢复后仍沿用本地 standby 的状态循环：若选择结果是本地仓库而
  primary 是远端，worker 回退到已注册的公网 HTTPS primary，避免已前进的 source chain 在本地接收器上
  触发 `HashChainMismatch`；pending outbox、源连续性和恢复 generation 均保持不变。

- 101 的 consumed recovery generation 继续使用已有 summary checkpoint，不重新 arm generation；
  repair 每次尝试把 pending 数量、游标、进度时间、响应身份变化、明确不可用、无进展、HTTPS
  失败和 SQLite 存储失败写入现有控制快照。无进展响应只保留 pending 并按固定预算重试，避免
  长期停在无诊断的 `64`；永久 gap、`partial` 和 `replica_converged=false` 语义不变。
- 兼容旧版 consumed summary checkpoint：64 个 pending ID 与下一页游标不一致时原地标记同页
  revisit，避免跳过同一摘要页中尚未修复的 ID；generation、源绑定、水位和永久 gap 不变。
- Follow-up 修复让同一 consumed checkpoint 在首次锚点尝试留下精确非永久 sequence gap 后，
  仅凭 source 的 `history_truncated=true` 封存该已观测范围并继续当前 pending page；未知或
  新范围仍 fail closed，不会重新 arm generation 或创建第二次 handoff。
- 修复 source delivery 在已持久化 `source_retention_expired` 边界后的首段拒绝：首个待投递页可携带与
  该 segment 精确相邻的既有永久 gap，接收端只跨越这一次已审计范围，后续页继续严格校验；不新增、删除
  或改写 gap，不改变 source epoch、outbox、generation 或 `partial` 语义。
- 进一步限定 source bridge 只能使用 `source_retention_expired` 证据；当 tombstone 或其他 stream
  在轮转页中排在前面时，首个请求携带同页可桥接证据并保持 tombstone-first，避免改变删除优先级；发布
  readiness 同时把资源工作负载日志中的实际计数器与签名 10x 声明逐项绑定，伪造或截短日志 fail closed。
- 后续生产观察发现保留窗口会在延迟重试期间继续前移。新增有界、独立摘要绑定的
  `retained_stream_boundaries`，只有源端声明的最小保留序号与首个返回 segment 精确相等时，
  consumed checkpoint 才能原地封存新证据范围；v1 `response_id` 和旧 peer fallback 保持不变。
- 修复服务端单个 segment 超出 256 KiB wire 预算时的静默空响应：在生成 response identity
  前返回 storage error，避免接收方把空响应误判为可消费的 repair 页；不改变历史行、配额或
  source outbox。

- A restart regression reproduced a completed handoff with its predecessor receiver watermark.
- Handoff completion now snapshots the receiver in the same transaction as gap and consumption.
- Storage-failure coverage verifies rollback and a successful retry without another crossing.
- Production repair returned expired original IDs immediately after the final export page.
- Keep the existing bounded export lease during the handoff and let it expire naturally.
- Signed recovery may finish an exactly audited predecessor partial commit before a new generation.
- Recovery apply tolerates live capacity telemetry changes and keeps the admission guard.

- Production sampling showed a reused 1.36 GiB WAL with only 22 current frames.
- Automatic checkpointing alone retains peak allocation; a retained-journal limit releases it.
- Safe reset preserves active frames, physical quota accounting and durable payloads.

- Live recovery exposed a refresh failure after concatenating two valid 64-gap responses.
- Preserve each wire page's bound and merge both inside the atomic checkpoint transaction.

- Production writes exposed migration rewind; two-store tests proved arrival-time hash drift.
- Canonical v3 negotiation and prefixed metadata preserve mixed-version safety.
- An independent bounded worker preserves migration progress across late writes.
- Retained-data verification is distinct from complete-history convergence.

- Production v3.43.1 recovery exposed a tombstone-first page that preempted the armed connections
  gap. The follow-up corrects eligible handoff selection and preserves recovery binding when a
  different stream finishes.

- Container recovery reads existing identity through explicit `--data-dir`, without `xp.env`.

- Recovery of a stale retained-anchor checkpoint is an explicit one-time generation on the existing
  `history.sqlite3`; it never creates a second database, changes quota, deletes source outbox rows,
  or rewrites permanent gaps.
- Deep verification uses additive SQLite 4096-sequence Merkle blocks with resumable dirty-block
  rebuilding and v1 peer fallback.
- v3 block rebuilds normalize the serialized record wrapper before hashing so replica-local
  `received_at_unix_seconds` cannot make otherwise identical retained records diverge.
- A persisted canonical payload revision marks predecessor v3 blocks dirty once and rebuilds them
  in bounded pages without re-arming recovery.

- 选择 SQLite 作为普通节点和仓库的统一本地存储；迁移必须可回退且不改变普通节点数据策略。
- 选择 Zstandard level 1 作为新同步唯一压缩算法；小 payload 或压缩无收益时使用 identity。既有 GZIP 仅用于嵌入式 Web 静态资源。
- 将目标节点注册的公网 HTTPS `api_base_url` 作为 History 同步唯一 direct path；公网失败时保留
  durable checkpoint/outbox，等待有界重试，不打开 History Mesh、Reverse 或 dynamic relay。
- 将临时传输故障和有界 outbox 满载定义为可恢复积压；只有 source 与 ready 仓库均无法再提供已过期
  cursor 范围时才定义为永久 gap。
- 选择 eventual consistency、source/observer 双身份、tombstone 和 anti-entropy，而不是 quorum 或 last-write-wins。
- 将 raw IP 限制为短期细节并长期匿名聚合，避免仓库无限膨胀和不必要的隐私暴露。

- Expired armed-recovery repair pages retain existing IDs and add bounded current IDs.
  Refresh commits gaps and checkpoint atomically, preserves generation, and re-reads the same
  summary cursor after draining so a partial refresh cannot skip current segments.

- Tiered exports now use canonical SQLite retention-start ordering and continuation.
- Old raw-time continuations use bounded idempotent restart to prevent skipped rows.

- History delivery throughput is now measured from durable cumulative generated, source-ACK and
  repository-apply counters. Counters commit with their journal or receiver state, remain additive
  for old peers, and expose categorized transport, response, unavailable and storage failures.
  Source and repository workers use bounded 5-second scheduling. Local source delivery drains at
  most sixteen local working pages; local receiver commits use four segments with a 50ms yield
  while remote protocol pages retain the 256-segment and 1 MiB wire limits. A 300-second sample
  must prove both delivery stages at 10x generated segment
  and byte rates; pending depth alone is not a throughput claim.
- Runtime status also exposes the completed or elapsed 300-second window for each source/stream/
  target scope, preventing aggregate progress from masking a starved target.
- Five-minute throughput windows persist the highest generated segment and byte deltas in the
  current counter epoch; 10x acceptance cannot be satisfied by waiting for a quieter window.
- Byte counters now use the signed segment's canonical payload size, while wire bytes remain the
  journal capacity and page-budget unit. Existing databases migrate by resetting only the
  cumulative delivery counters, completed windows, and scoped counters into a new canonical
  counter epoch; journal rows, checkpoints, gaps, payloads, and source outbox state remain intact.
- Source journal order repair now commits up to sixteen bounded pages per five-second source cycle,
  preserving the durable repair cursor and pausing delivery until the repair completes.
- Original observation time, source identity and recovery generation remain unchanged.
- Release readiness now fails closed without an exact-target resource attestation recording the
  300-second no-swap resource run, workload-log digest, and all four segment/byte 10x gates. The
  earlier manual GPG-signed evidence-commit transport has since been superseded by ADR 0059's
  direct GitHub Actions artifact provenance check while keeping all v2 attestation invariants.

## Key Reasons / Replacements

- 本主题新增一个长期数据边界，不 supersede 既有 node history、traffic 或 Mesh Spec；它们作为输入和兼容约束继续有效。
- Issue #248 的多 Ticket Initiative 采用 SQLite 基座、控制面、传输、复制和管理集成五个顺序 Wave，以降低跨模块公共契约变更风险。

[ADR 0019](../../adr/0019-history-handoff-completion-and-recovery-preflight.md) 继承 ADR 0018。

它明确旧版部分提交的审计修复、最终页有界 repair grace 和 signed voter/version/quorum preflight。生产验收不以单元测试替代。

[ADR 0022](../../adr/0022-signed-retained-stream-boundary.md) 记录 delayed consumed-generation
repair 的源端保留边界证明。

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
- Issue #248: https://github.com/IvanLi-CN/xp/issues/248

- PR #453 的回填调度审查发现低进度失败来源可永久占据三个名额；改为内存遍历调度，保留每轮上限与真实 ACK 语义。
- 同一调度根因的错误退出复核要求逐来源记录实际尝试，避免整批预记后首个导入失败继续饿死未请求来源。

## 显式普通源前缀恢复

- ADR 0034 将普通源无法找回的签名前缀与保留期证据分开，新增明确损失的人工恢复边界。聚合内容通过有界证据保留，避免把重叠贡献误当成互斥样本。

- 补齐恢复账本的升级与自动回滚兼容性保护，覆盖持久证据保留、不兼容目标拒绝和备份版本实际检查。

## 查询窗口与库内元数据分离

- 生产仓库 `101` 持有当前唯一 Ready 成员身份与 5 GB 历史库。显式前缀恢复（ADR 0034）在该库中留下
  一条从纪元 0 开始、跨度 20764 天的永久 Gap，并标记 `operator_confirmed_unrecoverable_prefix`。

- 查询层把该 Gap 当作请求区间校验，导致该仓库对任何 query window 都返回
  `invalid_request: RangeTooLarge`，包括零长度区间。调用方无法区分"仓库拒绝"与"仓库不可达"，
  静默丢弃 peer 响应后只剩本地五分钟窗口，对外表现为 `local_only` 与管理员面板的 8 秒超时。

- ADR 0037 把两种语义拆开：请求窗口继续受两年上限约束，Coverage、Gap 与 watermark 只要求有序。
  响应体与完整性判定改为共用同一谓词。实现过程中发现，起点为纪元 0 的前缀 gap 不能按相交过滤：
  它的下界无法证明，end 只是首个保留记录的观测时间而非缺失记录的边界，过滤后窄窗口会在记录仍缺失
  时被报成 `complete`。因此前缀 gap 无条件上报并计入完整性，其余 gap 只在相交时上报。

- 同一处的 `(?N IS NULL OR column = ?N)` 谓词形式被确认为第二个独立缺陷：时间边界永远非 NULL，
  于是 SQLite 无法把 OR 转成范围定位，只能扫过整条索引。5 GB 库在缓存释放后实测单次查询 71.6 秒。
  合成库对照显示，加入可下推的 `observed_start` 下界后 subject 分页从 878 ms 降到 10.4 ms。

- 全仓库 Coverage 原为单次全索引聚合（合成库 1140 ms）。改为四次独立索引边界 seek 后实测 0.11 ms。
  多仓库查询每次都要拉取每个 ready peer 的 Coverage，因此这条路径随仓库数量线性放大。

- 拒绝的两个备选：写入时截断超限 Gap（等于改写已签名证据），以及把库内上限调大到某个固定值
  （只是把同一个混淆后的常量调大，更早的 Gap 仍会复发）。

- 分页继续使用 `(observed_start, source_node_id, source_epoch, stream, sequence)` 对外顺序。
  复用既有 `repository_history_records_query` 并调整 ORDER BY 可省一个索引，但会改变已发布合同，
  且 `OFFSET 4096` 实测仅 12 ms，收益不足。

## 仓库隔离历史流后的显式恢复

- 生产仓库 `101` 持续出现 `ForkDetected` 重试：日志每 10 秒重复、source outbox 永不排空、
  coverage 停止推进 30 小时以上，而仓库侧仍保留跨数月的 permanent gap。
- 根因不是传输失败。接收方在 `ForkDetected` 时只写入 quarantine 并拒绝该流，`next_epoch`
  没有任何推进路径；源端 epoch 由确定性哈希导出，因此同一条冲突链会被永久重放。
  批量接收路径还会在 rollback 中丢弃刚写入的 quarantine，使重复尝试始终只能观察到首次 fork。
- 修复分两段。第一段把 fork 变成可操作的终端状态：协议错误携带源身份、流、被隔离 epoch 与
  接收水位；仓库持久化并暴露该状态，HTTP 返回 409 `history_stream_quarantined`；
  源端按流隔离，停止采集并排除该流的投递页，其他流继续排空。
- 第二段提供唯一的解除入口：本机签名的 `xp-ops xp history-stream-reset` 预览并提交，
  在单个 SQLite 事务中删除该流旧 epoch 的 outbox 行、写入新的控制快照并推进该流 epoch。
  仓库接受严格 `+1`、序号 0、无前驱 hash 的新链，清除隔离并记录 `stream_fork_reset`
  永久 gap。已提交的旧 epoch 记录不会被删除或改写。
- 拒绝的备选：把 quarantine 改成自动免隔离会放宽 fork 防护；删除仓库旧 epoch 记录会
  丢失唯一可核验的副本；整源 epoch 轮转会为每条流写入永久 gap。
- 后续生产排查发现：自动采用 `ForkDetected { next_epoch }` 时只推进了 epoch 并归零序号，
  未清空前驱 hash，也未删除旧 epoch 的 journal 行；旧行排在投递顺序最前，每轮都被接收方
  以 `history_stream_quarantined` 拒绝，outbox 填满后进入 `journal_capacity_guard`，
  同时旧的 `quarantined_epoch < stream_epoch` 使本地隔离记录被忽略，形成无法自动恢复的死锁。
  修复：采用 epoch 时在同一事务中删除非隔离流的旧 epoch 行、清空前驱 hash，重置 tombstone 流
  时清空 marker 映射，并为已隔离流固定被放弃的 epoch；加载 journal 前对旧版本遗留的非隔离流
  「序号 0 仍带前驱 hash」状态做一次性修复，同时清理其旧行、replay cursor 和 tombstone marker。
- 后续生产排查发现：source 采集只在 tombstone 流上按 192 KiB canonical 上限拆分批次，
  其他流直接返回 `SegmentCanonicalLimit`；uptime 一次取 512 条观测（约 225 KiB）再加最多
  512 条 capture gap（同流最多 1024 条，超过 1000 条记录上限）时每个采集周期都失败且仅记录
  debug 日志，观测永远不会标记 enqueued，pending 持续增长直到 `capture_suspended`。
  修复：任意流在 `SegmentCanonicalLimit` 或 `SegmentRecordLimit` 且记录数大于 1 时二分拆分，
  使每个签名 segment 都满足 1000 条 / 192 KiB 上限；单条记录本身超限时仍拒绝并回滚。
- 后续生产排查发现：同一投递页包含同一流多个新 epoch segment 时，
  `local_source_receiver_repair_gaps` 在 `sequence == 0` 的早退分支前未把该流标记为已见，
  同页后续 segment 被误判为缺失前缀，生成覆盖 `0..N-1` 的 `source_retention_expired` 永久 gap；
  该 gap 与同页首个 segment 重叠并返回 `PermanentGap`，批次回滚后 gap 丢失、下一轮重复失败，
  source 队列持续增长直到 `journal_capacity_guard`。修复：先记录流已见再跳过 `sequence == 0`
  的 fresh chain 起始段；同页内该流首个 segment 为 `sequence == 0` 时不再生成修复 gap，
  首个 segment 为 `sequence > 0` 且接收方无该 epoch 连续水位时仍按既有规则声明缺失前缀 gap。
- 后续生产排查发现：`reopen_retention_compaction_for_late_record` 把任何超过 15 分钟的 segment
  都当作迟到记录，而 retention 只改写超过 minute 保留窗口（3 天）的记录；积压的 18 小时级
  source journal 被逐批接受时每次都登记迟到代次。`prune_sqlite_retention` 又在迟到代次变化时
  立即把 `retention_compaction_cursor` 重置为 `None`，于是 sweep 在到达 cutoff 前被反复重启
  （cursor lag 在约 50–130 天之间来回），`history.sqlite3` 长期贴着 9.9 GB 准入配额，
  `WriteStopped(QuotaReached)` 阻塞所有 source 投递。修复：迟到判定改用 retention cutoff
  与当前游标（窗口内的 segment 不再登记），进行中的 sweep 不再被反复重置，能够到达 cutoff
  并释放空间；低于 cutoff 或落后于游标的历史 segment 仍触发一次有界后续 sweep 以重新合并
  已压缩桶。
