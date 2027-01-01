# 集群长期历史数据仓库

> 当前有效规范以本文为准；实现覆盖与当前状态见 `./IMPLEMENTATION.md`。
> 关键演进原因见 `./HISTORY.md`。

## Context and Scope

XP 节点当前以本地窗口保存状态、健康、流量、连接数、入站 IP 和 Mesh 观测。
普通节点通常运行在 NAT LXC VPS 上，磁盘、内存和上行流量有限。
本地窗口不能作为长期集群历史，也不能在节点失联后提供完整查询。
Issue #248 要求一个或多个节点保存完整历史，多仓库最终收敛，并以增量同步降低网络成本。

### Context

### Goals

- 以 SQLite 替换相关 JSON 持久化，同时保持普通节点现有采样、精度、
  保留和清理语义。
- 由 Raft 明确管理仓库角色、生命周期、容量状态和副本可用性。
- 以游标、不可拆 segment、签名哈希链和低开销压缩传输增量数据。
- 让 ready 仓库通过 anti-entropy、tombstone 和分层聚合最终收敛。
- 为历史查询和管理界面返回完整性、覆盖范围、缺口和同步质量。

### Gap classification and reporting

历史缺口本身不是统一的运行故障。实现和运维报告必须把缺口分为三类：`recoverable_gap` 表示按当前
保留策略仍有可验证的原始 wire、有效 source journal 或 Ready 仓库副本，必须继续重试或执行正式 recovery；
`permanent_gap` 表示已通过签名、保留边界和来源证据确认原始前缀不可恢复，允许保留并继续提供已知并集，
但受影响查询必须保持 `partial` 且 `replica_converged=false`；`unclassified_gap` 表示证据不足，
必须继续调查，不能当作永久缺口，也不能报告为已解决。

只有 `recoverable_gap`、`unclassified_gap` 或伴随 transport、storage、ACK、outbox、quota、worker 停滞的状态
才应报告为当前异常。已确认的 `permanent_gap` 应报告为“设计允许的历史不完整性”，同时单独列出数量、
来源、stream、序号范围和确认依据；它不是新的运行告警，也不能通过删除 gap、伪造 ACK、改写 checkpoint
或降低完整性标志来消除。

当报告“历史同步正常”时，必须同时说明实时投递、可恢复缺口和永久缺口三项结果。`ready`、无新错误或
数据库空间下降都不能单独证明历史完整收敛；只有 `unclassified_gap=0`、`recoverable_gap=0`，并且没有
未解释的 `history_truncated` 或待处理 repair，才可以报告“没有未解决的同步异常”。

### Non-goals

- 不改变普通节点数据保留策略或业务流量配额。
- 不提供 quorum 读写、强一致查询、自动提升普通节点、任意 SQL、整库下载或
  内建云备份。
- 不保留任何本机控制面代理；不使用 GZIP 作为新同步编码。
- 不引入 SQLCipher、透明 SQLite 压缩扩展或例行 full `VACUUM`。

### In scope

- 节点历史、Mesh 遥测、入站 IP、TCP 连接历史的 SQLite 存储和原子 JSON 迁移。
- 仓库角色、Ed25519 节点身份、同步状态、退役和容量护栏。
- cursor/segment 同步、Zstandard level 1，以及固定使用公网 HTTPS `api_base_url` 的
  repository direct path。
- primary/standby、五分钟 anti-entropy、分层保留、聚合、查询选择和管理 API/Web。
- systemd、OpenRC、Docker/Compose 的持久卷和启动自检兼容性。

### Out of scope

- 普通节点采样器重写、生产部署和发布自动化、云端备份服务、任意历史导出。

## Requirements

### MUST

- `REQ-PREFIX-LOSS`: 显式普通源前缀恢复必须遵循 ADR 0034，保存源签名聚合证据并明确不可恢复缺失；
  聚合证据不能重复参与统计，只有原始 wire 的真实 ACK 才允许源 outbox 删除。预览绑定集群、地址、版本、删除保护、接收水位与首个原始待发段；变更或事务失败必须拒绝。

- Linux/glibc XP 在创建 Tokio worker 前将 allocator arena 默认限制为两个，保留显式
  `MALLOC_ARENA_MAX`；musl 与其他 allocator 不调用 glibc 配置入口。
- 签名 membership 能力检查不得等待 history replica 锁；锁忙时仅暂不广告可选的 ready-summary 能力。
- SQLite live capture 与 replay 在接收方建立回滚快照前释放重复 wire window；只有真实 ACK 删除 journal，JSON fallback 保留唯一副本。
- 本地重放证明逐条解码原始 wire，仅保留链证明元数据；包括超出 receiver watermark 的条目在内，全部 wire 解码成功后才能接受证明。
- 普通节点迁移失败继续使用 JSON；迁移不双写，成功后原子切换，旧 JSON 备份
  保留 30 天。
- SQLite 使用 WAL 与 `auto_vacuum=INCREMENTAL`，仅执行有界 checkpoint/incremental vacuum，
  不执行例行 full `VACUUM`。
  incremental vacuum 必须耗尽返回行，普通提交仅在存在 free pages 时最多释放 64 页、迁移页之后最多
  512 页；零预算不执行回收。
- 仓库 record 和 signed-segment 的本地 payload BLOB 在有收益时使用带校验和的 Zstandard level 1 envelope。
  编码只作用于物理存储；读取须逐字节恢复原 JSON 和 signed wire，再计算摘要、导出或验证签名。
  旧 JSON 与压缩行可共存；校验失败返回存储错误，解码大小最多 16 MiB。
  旧行迁移每表每页最多 128 行，累计 1 MiB 后结束；单条较大的旧行可独占一页。
  行改写和 rowid 游标原子提交，重启恢复游标，失败回滚当前表的页。
  后台每五秒最多八页、共享两秒预算，页间释放 replica 锁。
  迁移不改计数、保留期、源 epoch、水位或原始签名，不复制整库，只通过有界 incremental vacuum 释放空间。
  systemd、OpenRC、Docker/Compose 使用同一路径，不允许旧构建读取已迁移数据库。
- 仓库默认配额 10 GiB；所在文件系统可用空间低于 256 MiB 时停止历史写入，并报告 degraded。
  root 运维命令 `xp-ops xp history-repository-quota --quota-bytes BYTES` 默认仅预览；
  `--apply --yes` 使用当前节点身份签名后持久化本地物理数据库/WAL 写入准入配额。
  其他节点身份不得修改本节点配额；Web/Bearer 管理员不获得此操作权限。
  容器没有 xp.env 时必须指定 `--data-dir /var/lib/xp/data`。
  systemd、OpenRC、Docker/Compose 重启保留本机写入准入配额，runtime capacity 报告实际保护值。
  现有 Raft Capacity patch 仅同步用量和文件系统可用空间，保留 member.capacity 的配置配额；
  本机配额不同不得触发重复的用量空写入，不得宣称该 patch 已修改集群配置配额。
  下调不删除已保留历史或未 ACK outbox；已用空间达到新配额时停止新增历史写入。
  配额是事务前准入，不能充当文件系统硬上限；外部体积要求须为 WAL、SHM 和事务预留余量。
  例如总文件不得超过十进制 10 GB 时可设为 9,000,000,000 字节，不能把默认 10 GiB 当作 10 GB。
- 仓库保存 3 天分钟级、随后 90 天五分钟级、随后小时级，默认最长两年；原始 signed wire 仅保留 24 小时作为 anti-entropy 修复缓存，不参与长期查询保留。
  普通节点的既有窗口不变。
- 初始源回填优先级只适用于当前配置的仓库成员。普通源节点和已退出仓库的节点不承担
  全部 peer baseline 导入；新节点加入后缺少此类 checkpoint 不得暂停其持久化 outbox 投递。
  systemd、OpenRC、Docker/Compose 发送端一致，不伪造完成 checkpoint 或绕过缺口检查。
- 每条流使用 `(source_node_id, source_epoch, stream, sequence)` 单调游标；
  发现洞或新 epoch 时报告 gap，不跳过连续水位。
- segment 上限为 1000 条、192 KiB canonical uncompressed 或一分钟；
  传输不得拆分 segment。
- 小于 4 KiB 的 payload 使用 identity；其余仅尝试 Zstandard level 1，压缩无收益时使用 identity；
  单次响应 canonical uncompressed 不超过 1 MiB，wire 不超过 256 KiB。
- 每分钟 source 的 `path_health.v1` 以轮转顺序携带最多 16 个 peer 的当前状态和每 peer 最新一分钟
  bucket；不复制本地完整 24 小时 telemetry 序列。字段和延迟样本先受限，再逐 peer 按序列化后的
  payload 纳入，必须保持在 32 KiB source-record 上限内。
- History repository 的 summary、repair、initial-backfill 和 anti-entropy direct 请求只使用目标节点的
  公网 HTTPS `api_base_url`；不会因配置了 Mesh endpoint 而选择、探测或回退到 Mesh/Reverse Mesh。
  source delivery 也只使用该公网 HTTPS 路径；公网传输失败时保留 durable checkpoint、outbox
  和 backlog，等待下一次有界重试，不打开历史 Mesh relay。
- 若 source 页中任一待投递 segment 紧接一个已持久化的永久 `source_retention_expired` gap，投递页的
  首个请求必须携带该既有 gap 作为一次性链锚；页面仍保持 tombstone-first 顺序，接收端先合并证据，
  再在同一有序页处理匹配的后续 anchor。不得凭空创建 gap、删除 gap、改变 source epoch 或放宽后续
  segment 的连续性校验。
- 每个 ready 仓库都保存完整并集；查询选择最完整健康 ready 仓库，响应必须带
  `complete|partial|local_only`、coverage、watermark、gap 和 skew。
- `REQ-QUERY-WINDOW`: 请求的 query window 是唯一受请求上限约束的时间区间。它不得超过两年，
  且 `start <= end`。该上限只拒绝管理员的过大查询，不适用于仓库自己持有的 Coverage、Gap
  或 watermark 等库内事实。库内区间只要求 `start <= end`；一条早期永久 Gap 允许从纪元 0 开始，
  使受影响查询保持 `partial`，不得让任何经管理员确认的 Gap 使查询本身失败。
- `REQ-QUERY-PUSHDOWN`: 记录分页与 Coverage 聚合的 SQL 谓词必须能被 SQLite 下推到索引 seek。
  禁止 `(?N IS NULL OR column ...)` 形式；必须按实际存在的过滤维度选择字面谓词分支。
  时间段过滤必须同时给出 `observed_start` 的下界，使排序键的首列可用于 seek；
  该下界可由 Observation Span 上界安全放宽，但精确的 `observed_end` 条件仍必须保留。
- `REQ-QUERY-PAGE-ORDER`: 记录分页的对外续页顺序固定为
  `(observed_start, source_node_id, source_epoch, stream, sequence)`，不因内部索引选择而改变。
  为保持该顺序又不排序整段历史，必须存在以 `subject_node_id` 前缀开头的分页索引。
- `REQ-QUERY-COVERAGE-SEEK`: 全仓库 Coverage 必须由独立的索引边界 seek 得到，不得对历史表做
  全索引聚合。分仓库（带 `subject_node_id`）的 Coverage 保持单次 subject seek。
- `REQ-QUERY-GAP-SCOPE`: 响应中的 gap 与完整性判定必须使用同一谓词，两者永不背离。
  与 query window 相交的 gap 上报并计入完整性。起点为纪元 0 的前缀 gap 无论是否相交都必须
  上报并计入完整性：它的起点无法证明，end 只是首个保留记录的观测时间，并非缺失记录的边界；
  若按相交将其过滤，窄窗口查询会在记录仍然缺失时被报成 `complete`。
  去掉不相交的非前缀 gap 不改变完整性，因为它本就不参与 `complete`/`partial` 判定。
- `REQ-OBSERVATION-SPAN`: 每条 History Record 的 Observation Span 不得超过
  `MAX_OBSERVED_SPAN_SECONDS`。摄入必须拒绝超限记录，使查询可证明地使用有界放宽下界。
  已存在的超限记录在查询中仍按精确 `observed_end` 条件过滤，不改变返回结果。
- ready peer 的每个 5 秒生命周期同步 tick 最多连续处理 16 个 summary、repair 或 tiered export page，
  并共享 15 秒维护预算；多个 peer 按稳定顺序分配剩余时间片，慢 peer 不得阻塞后续 peer。
  达到页数或时间边界时必须返回 `InProgress`，从持久 checkpoint 在下一 tick 继续，不能重置
  summary cursor、pending repair IDs 或 tiered handoff 状态。
- 初始追赶遇到不可达的 Ready peer 时，必须继续处理同一 tick 中其他可达的 Ready peer，但任何
  不可达或缺少节点元数据的 Ready peer 都会使本轮聚合结果保持未完成；在所有 Ready peer 都被
  覆盖前不得启动本地 ready 稳定窗口。失效成员仍保留在 Raft 并由状态/运维面报告，不能自动
  删除、跳过其历史或伪造 ACK。若本地仍有旧页且已有 Ready peer，必须先完成 Ready peer 的追赶，
  再恢复本地旧页；Ready peer 未完成或不可达时不得导入该旧页或宣称追赶完成。
- 初始 backfill 接收方必须先以不超过 4 倍语义页预算的 JSON wire body 上限读取响应，并在 typed
  record 解码前拒绝超过 128 条记录；随后执行与服务端相同的 128 条 / 192 KiB 页上限。历史源页
  使用 JSON 记录预算，Ready repository tiered 页使用发送方的 canonical segment 字节预算。接收方
  必须分别校验两种 opaque cursor 的长度、格式、单调前进和稳定 snapshot/export 状态；非法、回退
  或循环 cursor 不得写入 durable checkpoint。
- 首个历史仓库基线回填必须使用独立的 backfill 签名流：普通 schema 流使用稳定的
  `<stream>-backfill-<source_node_id>` 流名，tombstone 使用对应的
  `tombstone-backfill-<source_node_id>` 流名，并由 backfill 自己的 stream state 维护。它不得
  复用已经推进的实时 source sequence、实时 pending outbox 或实时 hash-chain head；若 live
  source epoch 尚未建立，首个非空 backfill 页可以在同一 durable 初始化步骤建立该身份 epoch，
  但不得推进 live sequence、outbox 或 hash-chain。
- 升级前已排队在实时 source journal 中的旧页是例外：保留原签名 wire 和原始流坐标，先从已注册节点的
  公网 HTTPS 接口分页取回并严格验证缺失前序，再沿原链接收旧页。恢复进度必须持久化并能在重启后继续；
  前序签名段和记录必须完整保留，不能仅推进水位。旧页接收、页游标和覆盖原 ID 的真实 collector ACK
  必须原子提交。旧页之后的新回填仍使用独立签名流。前序暂不可用时自动重试，不伪造 ACK 或永久 gap。
- 本地 backfill 页必须在导入前持久化完整的签名 wire 集、segment IDs、backfill epoch、每条流的下一个
  sequence/hash、page cursor 和 completed 标志。重启只能重放该精确 wire 集；重放前必须重新检查
  cluster 归属、当前派生 repository identity、签名、source node、backfill epoch、流名、sequence
  连续性和 predecessor hash 链。任何身份、归属、页尾、链或 cursor 不一致都 fail closed，并保留
  未完成 checkpoint。
- backfill wire 接收、已知记录导入、tombstone 处理、receiver watermark/stream state、page cursor
  和完成状态必须作为一次原子持久变更提交；任一记录、签名、容量或 storage 写入失败都回滚整页。
  新格式页只有 durable receive/apply ACK 与 checkpoint 一起成功后才能清除 in-flight wire；旧格式
  source journal 只有真实 collector ACK 覆盖 exact segment ID 后才能删除原始签名段。部分 ACK 不得
  推进 page cursor。旧格式页仍可从 source journal 恢复，但必须沿用同一 exact wire 与 ACK 边界。
- 首次 backfill 保持有界顺序：每页最多 128 条、192 KiB canonical 数据，JSON body 最多为语义页
  预算的 4 倍；cursor 只在页尾验证通过且原子提交成功后前进。内存中只允许保留当前有界页和其
  checkpoint，不得因历史总量、重试次数或恢复次数增长。
- Ready-tiered 排序、续页和接收校验统一使用 SQLite retention-start 五列 keyset。
- 聚合桶起点不得被原始采样时间替代；wire 时间、payload 和 source 身份保持不变。
- 新游标使用 `keyset_version=2`；带 after 的旧游标在查询前拒绝并通过既有有界幂等重启恢复。
- 未开始的旧游标可原地升级；未知版本和降级 fail closed，重启不得重新激活 recovery generation。
- ready 表示仓库已完成完整已知并集的追赶并通过稳定窗口；若所有 ready 仓库一致保有真正永久
  gap，新仓库可进入 ready 以提供同一完整已知并集，但必须保持 `replica_converged=false`，相关
  查询必须为 `partial`。
- tombstone 必须先于受影响记录同步并阻止复活；同一 epoch 同一 sequence 出现两个有效不同 payload
  时隔离旧流并轮换 epoch。
- 节点或用户前缀 tombstone 依据 subject、observer、schema 和 key 前缀覆盖不同 source/epoch；
  exact tombstone 覆盖其目标流和对应 backfill 流。重放拦截与 SQLite 删除范围必须一致，
  同一事务中先插入的受影响记录也必须被删除。
  历史恢复和 repair 接收原签名 wire 时，已知 tombstone 覆盖的记录不得物化；其他记录正常导入，
  签名链、水位、删除保护和真实 ACK 仍须原子持久化。普通实时接收保持严格拦截。
- tombstone 的过期、receiver 状态、记录、检查点及相关 ACK 必须在同一持久事务中提交。
  批次失败或重启前发生存储错误时，过期删除不得提前落盘。
  过期只删除对应 source、epoch、stream 和 sequence 的标记；同键较新标记继续保护受影响记录。
- 仓库控制快照中的 `receiver.streams` 按 `(source_node_id, stream)` 拆分到
  `repository_receiver_streams` 表；变更事务只更新状态变化的流并删除已移除的流，读取时按原顺序
  合并回快照。首次打开旧库时，拆分迁移与快照重写在同一事务内完成。拆分后的
  `history.sqlite3` 一旦含有流状态，旧版本二进制会因缺少 `receiver.streams` 反序列化失败而
  不是以空状态启动。`xp-ops` 只恢复二进制且不备份 `${XP_DATA_DIR}`；升级前必须自行制作包含
  `-wal`/`-shm` 的一致 `history.sqlite3` 副本，降级时先恢复该副本。
- repository summary 分页只投影 SQLite segment 的 `id` 与 tombstone phase metadata，用于生成
  segment IDs 和 continuation cursor；summary 不得读取或反序列化 payload。需要 wire 内容的
  repair/backfill 路径仍按既有完整 payload 查询执行，summary 的外部 JSON、分页顺序和 cursor
  语义保持不变。continuation 先由 opaque segment ID 解析五个持久排序键，再以行值范围继续
  seek；不得以 nullable cursor 或子查询包裹该范围，导致 SQLite 从 phase 起点重扫。
- legacy predecessor recovery 的 summary 请求必须带 `source_node_id`。服务端只按该 source
  的 segment metadata 返回分页 ID，同时保持 tombstone/ordinary phase、opaque cursor、keyset
  continuation 和 metadata-only 投影。source-scoped continuation 使用 `s:t:`/`s:r:` opaque
  cursor；旧的全局 `t:`/`r:` cursor、跨 source cursor、已删除 cursor 或 phase 不匹配的
  cursor 必须丢弃游标并从 source 的 tombstone-first 有界起点重启，依靠幂等导入收敛。未带
  过滤参数的 summary 继续保持原有全仓库语义。每个 source-scoped page 还返回当前
  `source_summary_revision`，恢复 checkpoint 必须在续页请求中回传；revision 变化时服务端
  丢弃 after cursor 并从该 source 的 tombstone-first 边界重启，避免并发新增 tombstone 被普通
  阶段游标越过。revision 连续变化超过有界重试次数时必须失败关闭并保留 checkpoint，由后续
  worker 重试；该 revision 与 summary cursor 一起持久化，重启后仍可重试。
  repair 仍返回完整签名 wire，接收方继续按 source、epoch、stream、签名和 predecessor
  hash-chain 校验；过滤不得放宽任何完整性检查。
- 初始来源回填每轮最多尝试三个来源；
  仅在开始处理该来源时记录尝试，前序导入错误不得把尚未请求的来源视作已尝试。
  每次遍历按持久导入进度排序，所有待处理来源各尝试一次后才能重试此前来源。
  失败不得永久占据名额，也不得推进 checkpoint 或 ACK。调度记录仅在进程内保存，新增来源加入当前遍历，完成或移除来源退出，重启仅重置尝试顺序。
- ready repository 的初始回填可能只保留某条 source stream 的尾部 segment。若没有本地水位，
  非零首段必须携带已签名的 predecessor hash，初始回填专用接收路径才可以把它作为 retained
  anchor 持久化。若本地已有该 stream 的连续水位，且 repair 明确携带
  `history_truncated=true`，则首个 repair page 可以通过 tiered handoff 接受无 predecessor
  hash 的保留尾部首段，先记录被淘汰的前缀，再以该首段建立新的 hash-chain head。两种 retained
  anchor 都将该 stream 标记为 `hash_chain_verified=false`；后续段仍必须按 sequence 和
  predecessor hash 连续到达。普通 source delivery 与 anti-entropy 接收路径不得接受无本地
  predecessor 的非零首段。
- fork 检测必须按 `(source_node_id, stream)` 返回可操作的终端结果，而不是无限重试。
  接收方在首次 fork 时持久化 `next_epoch`、被隔离 epoch 和接收水位；该状态跨重启保留，
  并在 `/api/admin/history-repository` 的 `quarantined_streams` 中可见。重复冲突不得再次
  写入 gap 账本或产生新状态（首次检测只记一条 `stream_fork_reset` 永久 gap）。
  业务错误码固定为 409 `history_stream_quarantined`，
  `details.quarantine` 携带 `source_node_id`、`stream`、`quarantined_epoch`、
  `receiver_watermark`、`next_epoch`。
- 接收方返回 fork 检测结果（业务错误码 409 `history_stream_quarantined`，首次为内部
  `ForkDetected`、重复为 `Quarantined`，`details.quarantine.next_epoch` 携带目标 epoch）
  时，只要 `next_epoch` 大于当前节点 epoch，源端必须先尝试原子采用该 epoch：把节点 epoch
  推进到 `next_epoch`。有效 epoch 不小于 `next_epoch` 的非隔离流（显式 per-stream epoch
  非 0 且 `>= next_epoch`）保持自己的链；其余非隔离流（跟随节点 epoch 或显式 epoch
  `< next_epoch`）重置为序号 0、清空前驱 hash，并清除显式 per-stream epoch 使其跟随新的
  节点 epoch；同时清空 replay window cursor。本次重置包含 tombstone 流时，清空
  tombstone marker 映射（tombstone 按 epoch 生效）。采用在同一个 SQLite 事务中删除所有
  非隔离流中 `source_epoch < next_epoch` 的投递 journal 行（包括保持链的流在旧 epoch 的行；
  隔离流的行保留），并写入新的控制快照；成功后不创建本地隔离，触发流与其他非隔离流继续
  采集和投递。已隔离流不参与重置，保留其证据行，并固定其有效 epoch，使显式 reset 预览仍以
  被隔离 epoch 为起点。采用后的新链必须满足接收方对前跳 epoch 的“序号 0、无前驱 hash”
  要求。
- 只有当 `next_epoch` 非前进（不大于当前节点 epoch）或采用持久化失败时，源端才把该 fork
  按终端隔离处理：只隔离对应的流，停止采集新记录、把该流从投递页与 replay 窗口中排除、
  保留未 ACK 行作为证据；其他非隔离流、tombstone 和真实 ACK 语义不变。已是本地隔离的流
  不参与采用重置并保持原隔离状态。`source_delivery.state` 报告 `stream_quarantined` 并
  列出同样的流标识。源端不得删除、改写或伪 ACK 已隔离流的未确认行；解除隔离只能走显式
  reset，不得自动推进已隔离流的 epoch。
- 旧版本已采用 epoch 但遗留「序号 0 仍带前驱 hash」的持久状态，必须在加载 journal 前修复：
  只处理非隔离流，清空前驱 hash 与 replay window cursor；显式 per-stream epoch 非 0 且
  不小于节点 epoch 的流推进到该显式 epoch + 1，其余流（显式 epoch 低于节点 epoch 或跟随
  节点 epoch）改为跟随节点 epoch；在同一个事务中丢弃该流低于新有效 epoch 的 journal 行
  并写入控制快照；修复包含 tombstone 流时同时清空 marker 映射。隔离流及其证据保持不变；
  修复失败不得继续投递。
- 解除隔离只能通过本机签名命令 `xp-ops xp history-stream-reset`：
  预览返回被放弃 epoch、接收水位、目标 epoch、待删除行统计和指纹；
  提交要求 `--apply --yes --expected-fingerprint`。
  指纹绑定集群、源节点、流、被放弃 epoch、目标 epoch、接收水位与待删除行统计；
  预览之后隔离身份或 outbox 行集合发生变化，提交必须以冲突失败且不删除任何行。
  提交在同一个 SQLite 事务中删除该流旧 epoch 的全部 outbox 行并写入新的控制快照，
  把该流的 epoch 设为 `next_epoch`、序号归零、前驱 hash 清空，同时清除本地隔离标记。
  预览的待删除行统计只覆盖该流被放弃 epoch 的行，就是提交实际删除的数量。
  该操作接受 `runtime`、`traffic`、`path_health`、`connections`、`ip_usage`、
  uptime、resource 与 `tombstone`；重置 `tombstone` 必须同时清空持久 marker 映射，
  使下一次采集在新的 tombstone epoch 重新发出全部删除意图。
  `*-backfill-*` 与未知流名必须使用各自的交接恢复入口。
- 接收方接受隔离流的新 epoch 时必须是序号 0、无前驱 hash 的完整新链，
  同时清除隔离并记录一条 `stream_fork_reset` 永久 gap 覆盖被放弃的旧 epoch 后缀。
  落后一个 epoch 的收集器收到带签名的新链时按同样的“已声明前跳损失”接受，
  不得永久重试；retained-anchor 交接仍保持严格单步。
  已提交的旧 epoch 记录保持可查，不因恢复删除或改写。
  历史继续报告 `partial`；该 gap 表示已声明损失，不是待修复告警。
- 若重放 wire 的 SHA-256 segment ID 已经在接收仓库持久化，且其完整 cursor range 已落在当前
  continuous watermark 内，接收方必须返回幂等 ACK，即使该 stream 的 retained anchor 仍未验证；
  这条路径不重新应用 payload，且在 runtime 重启后仍必须成立。相同序号但不同 segment ID
  仍按 fork 处理，不得借此放宽 fork 防护。
- 若 repair 响应明确携带 `history_truncated=true`，且本地已经有该 source stream 的连续水位，
  初始回填期间每个 source stream 可以允许一次服务端保留尾部首段作为新的 hash-chain head，
  跨过本地水位之后已被保留策略淘汰的序号；该 page 可能因 wire 上限拆为多个 response，
  也可能与其他 stream 分布在后续 summary page。接收方必须按 source、epoch、stream 持久化
  已消费的 stream allowance 和 `source_retention_expired` permanent gap；同一 stream 第二次
  handoff 仍拒绝。allowance marker 只表示历史消费记录，不代表 receiver watermark 或 permanent
  gap 已经落盘；完成的 handoff 还会持久化其范围，即使有界 gap ledger 后续轮转也不能再次跨越。
  若旧 marker 已存在但 active tiered handoff、watermark 推进、gap 证据和完成范围均缺失，
  恢复 worker 必须重建该 handoff，并继续使用同一 response identity 做幂等重试。旧
  response-complete 位是整个 repair response 的历史状态，不是按 stream 的完成证据；恢复
  不得用它阻塞另一个尚未完成的 stream。普通 source delivery 和普通 anti-entropy 仍必须
  严格连续，不能用该标记伪造缺失 payload。
- repair 响应可携带由实际返回 segments、unavailable IDs、gaps 和 truncation 标记计算的
  `response_id`。接收方对旧服务端缺失该字段的响应自行计算同一摘要；wire-bounded response
  发生中断时，相同摘要可继续使用未消费的 stream allowance。若服务端明确拒绝旧摘要，或旧
  服务端直接返回了不同摘要，接收方只清除持久化的 response identity，并用同一 pending
  segment 集合重新请求；cursor、gap、tombstone 和 handoff 状态保持不变。响应自身的摘要
  与其内容不一致、含未知段或无法验证时仍 fail closed；明确的无进展响应保留 pending 集合并
  进入下一次有界重试，不得伪造成功或移除未确认的 ID。已完整处理的 response 清除其摘要，
  但不会关闭其他尚未消费的 stream allowance。
- repair 响应在请求段已按保留策略淘汰时，以 `unavailable_segment_ids` 明确列出该请求中的
  不可恢复 ID；catch-up 只移除服务端明确报告的 ID，未知或重复 ID 必须 fail closed。该
  状态不伪造 segment payload、不推进 source ACK，也不删除本地未确认历史。
- 延迟的 consumed-generation repair 若源端保留窗口已在首次失败的 anchor 尝试后前移，
  可在 `history_truncated=true` 响应中附带有界 `retained_stream_boundaries`。每个条目由源端
  现有 segment 行计算，声明对应 `(source_node_id, source_epoch, stream)` 的最小保留
  `first_sequence`；接收方只有在首个返回 segment 与声明值精确相等、同一 consumed handoff
  且独立 content digest 匹配时，才可原地封存该精确区间。旧 peer 继续使用未改变的 v1
  `response_id`，缺失或变化的 boundary 仍 fail closed，不得凭 `history_truncated` 单独推断。
- 每次 summary repair attempt 必须在现有控制快照中记录 `last_attempt_at`、`attempt_count`、
  `pending_count`、`summary_cursor`、`pending_next_cursor`、`last_progress_at`、`last_result`、
  `last_error_code` 和可选 `retry_after`。`last_result` 至少区分 `progress`、
  `explicit_unavailable`、`response_changed`、`no_progress`、`transport_error`、`storage_error`
  和 `in_progress`；诊断字段 additive/defaulted，旧快照和旧 peer 缺失时按默认值读取。每次
  response、gap、watermark 和 checkpoint 的成功提交仍必须保持原子；诊断写入失败必须报告
  `storage_error` 并保留原 pending checkpoint，不能把 repair 误报为完成。
  纯 attempt/result 诊断随控制快照的合并持久化边界落盘，崩溃可丢失最近一次未刷新的诊断；
  携带 backfill checkpoint、gap 或 history_truncated 的 transition 与诊断同事务立即提交，
  不得丢失 pending checkpoint 或原子提交的数据；transition 内联刷新失败仍须报告
  `storage_error` 并保留原 pending checkpoint，合并边界刷新失败记录告警并由下一次 attempt
  重试，不能把 repair 误报为完成。
- deep verification 的 retained partition summary 使用控制快照中的持久缓存，并由后台按
  SQLite keyset 有界重建；重建每页最多 2048 行，五秒复制 worker 在本地两秒片内最多推进
  16 页，查询与追赶路径每次一页；缓存快照只在既有合并持久化边界写入。存在 retention backlog
  时暂停重建；backlog 由持久 `retention_compaction_cursor` 在启动时重新建立，不能因进程内状态
  丢失而让分区重建与 retention 并发。专用五秒 worker 每本地两秒片最多处理 8 个 retention 页，
  每页同时受 1024 行与 decoded payload 8 MiB 限制，且不被 historical ingest 或 source backfill
  门禁。cursor 清空后才从空缓存一次重建分区摘要，避免变更页反复清空进度。缓存未完成时 summary
  保持 segment/gap 可用并返回
  `partitions_included=false`，不得读取或反序列化 payload 来响应 summary，也不得因此把
  peer 判定为 deep-verification 成功。缓存完成后才恢复原有 partition JSON；有序新记录可增量
  更新，迟到记录、tombstone 或 retention 改写会使缓存失效并从磁盘重新建立，不删除或改写历史行。
  单行 payload 损坏只会延后该缓存重建，不能阻塞 segment/gap 同步或使历史服务停止。
- SQLite-backed repository additionally maintains sequence-block Merkle metadata in the existing
  `history.sqlite3`. Each block covers 4096 source-stream sequence positions. Rebuild is resumable
  and bounded; inserts, late rows, tombstones, retention deletes, and restart invalidate only
  affected blocks without rewinding the migration cursor. A five-second blocking worker seeds at
  most 4096 keys or rebuilds at most 16 blocks per tick, independently of network replication.
  Dirty metadata distinguishes an append-only tail (`dirty=1`, `append_only=1`) from a full
  rebuild (`dirty=1`, `append_only=0`). An append rebuild resumes the committed digest and hashes
  only records after `last_sequence`; any update, delete, tombstone, late insert, missing v3
  digest, predecessor row without `append_only`, or restart ambiguity forces a full block rebuild.
  Startup recreates the trigger bodies; predecessor rows default `append_only=0` and therefore
  cannot be mistaken for an append. Dirty blocks are served oldest-first by first-dirty time;
  second-resolution ties fall back to source/stream/block order. A rebuilt tail that is written
  again returns to the back of the queue, so an active source cannot starve the rest of the
  repository.
  The v3 digest excludes replica-local arrival time and is published only after its metadata
  transaction commits. Canonical payload normalization parses only the top-level wrapper keys and
  keeps nested values as raw JSON; its output is byte-identical to the predecessor `Value` path,
  so the digest revision does not change. Existing v2 metadata is rebuilt in place using an
  additive format marker.
  Requests explicitly opt into `summary_version=3`; absent/older/unknown requests receive v1
  partition summaries, and v2 digests are never compared with v3. Sequence blocks are included
  only for explicit deep-verification requests. New clients request the larger page with
  `sequence_blocks=all`; without it, a page above 1024 blocks preserves the predecessor v1
  fallback. The page is bounded at 4096 blocks, and the sender enforces the 2 MiB direct-response
  budget by dropping the block page and retrying the summary as v1; a summary that still exceeds
  the budget is rejected instead of sent oversized. Retained-data deep verification may complete
  with permanent gaps, but `history_truncated`, query `partial`, and
  `replica_converged=false` remain unchanged. Unknown remote formats cannot complete verification.
- An armed, unconsumed recovery whose requested anchor expires may refresh a bounded repair page.
  Still-retained pending IDs are preserved before adding current missing IDs (at most 64 total).
  The same summary cursor is re-read after draining; omitted current IDs are never skipped.
  Gap merge, response-identity reset and checkpoint replacement commit atomically. Generation,
  source binding and receiver watermark remain unchanged; stale checkpoint refresh fails closed.
  Each repair or refreshed-summary gap page retains its existing 64-gap wire limit.

  Both valid pages merge with the checkpoint atomically without increasing that limit.
- An initial-peer retained-anchor handoff is one-time per source/epoch/stream and recovery
  generation. A historical handoff marker does not authorize a second retention crossing. The
  signed local `xp-ops xp history-repository-recover` command provides a zero-write dry-run
  fingerprint; apply requires `--yes` and the expected fingerprint and arms the generation in the
  existing control snapshot before replay. Recovery is in-place and never creates a second history
  database, copies the database, changes quota, deletes source outbox rows, or runs full `VACUUM`.
- When a consumed generation retry has already recorded the exact sequence gap for its bound stream,
  a later repair response with `history_truncated=true` may seal that same observed range as the
  permanent `source_retention_expired` gap and accept the retained anchor in the same transaction.
  A delayed retry with no pre-existing transient gap may use the same continuation only when a
  newer serving peer declares the durable minimum retained `first_sequence` for the stream and the
  first returned segment and separate content digest match that declaration. This continuation does
  not arm a generation or schedule a second handoff; missing or changed boundary evidence remains
  fail-closed and pending.
- A bounded mixed-stream repair page selects the first eligible handoff, skipping gaps outside an
  armed recovery binding. Completing an independent source/epoch/stream handoff preserves the
  generation's original binding; it cannot grant that bound stream a second crossing.
- Handoff completion commits the receiver watermark, permanent gap, completed handoff and
  generation consumption in one history transaction. A failed commit restores all in-memory
  state; restart observes the same watermark as the committed checkpoint.
- A consumed generation with a completed export, its exact completed audit range and the exact
  predecessor watermark may be classified as an uncommitted-watermark handoff. Signed recovery
  dry-run remains read-only and exposes `receiver_watermark_repair` separately from the actual
  watermark. Apply verifies the fingerprint against the entire peer checkpoint and commits only
  that previously declared range while arming a new generation. Incomplete or mismatched audit
  evidence fails closed; the consumed generation is never rearmed.
- The final tiered export page retains its existing 15-minute export lease until natural expiry.
  This bounded handoff grace protects pending repair anchors from retention after export finishes.
  Finalization never creates or extends a lease; ordinary retention resumes when all leases expire.
- Docker/Compose recovery accepts absolute `--data-dir` with existing identity, without `xp.env`.
- History SQLite connections set `journal_size_limit=1048576` in every deployment mode.
- Safe WAL reset releases idle allocation; active transactions and pinned readers may exceed it.
- Physical database-plus-WAL accounting and fail-closed capacity admission remain unchanged.
- No manual checkpoint, file removal, extra database, quota change or full `VACUUM` is permitted.
- Existing and new databases use the same connection setting without a schema migration.
- Missing identity fails closed; omission retains host-managed configuration discovery.
- segment summary 使用 `repository_history_segments_sync_order_v2` 覆盖索引
  `(contains_tombstone, source_node_id, source_epoch, stream, first_sequence, id)`；既有库只
  幂等新增该索引，保留旧索引和所有 signed segment payload。
- 既有 external-history SQLite 在该索引的启动期创建失败时必须保持 SQLite 保护边界并向调用方
  返回错误；不得退回可能陈旧的 JSON snapshot 或推进任何持久 checkpoint。
- Repository runtime status 的 record/segment 计数必须精确且包含 tombstone；每次状态请求不得
  遍历历史表或索引，也不得在 Tokio request worker 上执行同步 SQLite 工作。既有库允许在首次
  启动时一次性回填持久计数；后续 insert/delete 必须在同一事务内更新计数。初始化失败时不得
  降级到可能陈旧的 JSON snapshot，也不得丢弃已有历史行。

### Source delivery journal

- `REQ-JOURNAL-BOUNDED`: delivery journal 的状态、epoch 恢复和投递页读取必须使用持久化统计状态与匹配
  投递顺序的 SQLite 索引；除一次性旧库初始化外，不得扫描或反序列化整个 backlog，每轮最多读取 256 条，
  且 CPU、磁盘读取和进程内存成本不得随 backlog 条数或 payload 字节数增长。
- `REQ-JOURNAL-REPAIR`: 旧库中缺少投递顺序元数据的 segment 必须通过 state row 的持久主键游标分页校正；
  每个 5 秒 source cycle 最多提交十六页，每页最多 256 条且受 1 MiB wire budget 约束，
  失败时游标不前进，重启从最后一次提交的位置继续。
- `REQ-JOURNAL-PAUSE`: 状态查询不得隐式执行校正；校正期间继续持久化新 segment，但暂停发送 journal page，
  并以既有 `source_delivery.state=journal_order_repairing` 表示可恢复 backlog。不得新增 partial index。
- `REQ-JOURNAL-ACK`: ACK 成功时间和实际投递路径必须与 journal 删除在同一持久化边界可观察；ACK 只可删除
  真实确认的 segment，未确认 payload、cursor 与 epoch high-water 不得被前推或改写。
- `REQ-JOURNAL-COLLECTOR`: Collector 暂时不可达是正常输入，只形成可恢复 backlog，不得伪造成功或产生无界
  并发重试；Collector 恢复后必须按固定页继续投递并只删除有效 ACK 所列 segment。
- `REQ-JOURNAL-THROUGHPUT`: source journal 必须在现有 SQLite `history.sqlite3` 中持久化单调
  generated、durable ACK 和 repository apply 的段数/字节累计计数，以及尝试、成功、失败分类、最近尝试
  和进度时间；enqueue、ACK、receiver checkpoint/watermark 必须与各自计数器在同一事务提交，旧 peer
  缺少字段时按零值降级。连续两个只读 status 样本的 5 分钟窗口必须以 `delta(counter) / 300` 计算，
  source→ACK 与 repository→apply 均同时满足段数和字节数至少为生成峰值的 10 倍后，才可宣称吞吐门禁通过。
- `REQ-JOURNAL-GAP-ORDER`: source delivery 发送 pending segment 时，bounded gap page 必须优先包含
  该页首段直接前置的 permanent gap，再以持久化 gap cursor 填充剩余名额；页面仍最多 64 个 gap，
  不得推进 gap cursor、source cursor 或 ACK 边界之外的任何数据。这保证 gap 轮转不会长期阻塞
  已落盘 segment 的连续投递；若一页会需要第 65 条不同 gap 证据，发送方必须在该段之前拆页，
  不得让缺失证据的整页永久重试。
- Repository summary 必须带有可选的 `history_truncated` 标记；发送方在 gap ledger 超过 64 条时
  设置该标记，接收方持久保守状态并保持受影响查询为 `partial`。旧 summary 缺少该字段时按 `false`
  兼容解析，不得据此宣称未知缺口已收敛。
- `REQ-JOURNAL-RESOURCE`: 对至少 20,000 条或 128 MiB durable backlog，运行在 128 MiB/no-swap
  cgroup 内，5 秒 CPU 采样 p95 不超过一个 CPU 核，每个 5 秒周期数据库读取不超过 16 MiB，RSS 增量不超过
  32 MiB，并且 durable drain 必须达到合成生成速率的 10x；Direct/Public 与集群控制面保持可用。

### SHOULD

- rendezvous hashing 选择 source 的 primary collector，保留 standby；primary 连续三个一分钟周期失败
  后切换。
- 若持久化 failover 状态选择本地仓库作为 standby 而 primary 是远端，worker 必须重试已注册的公网
  HTTPS primary；不得把已由远端推进的 source chain 送回本地 receiver 形成 `HashChainMismatch` 循环。
- 每五分钟按 source/epoch/stream/partition 做摘要和范围修复，每日做深校验；
  `replica_converged` 仅在所有保留摘要相同时成立。
- unknown schema 保留并转发签名 raw，不参与查询/聚合；legacy 节点保持原行为并标记
  `sync_unsupported`。

## Behavior

### Core flows

1. 管理员在 Raft 中指定仓库成员；新仓库进入 `syncing`，完成历史追赶、无可恢复积压且稳定五分钟后
   进入 `ready`。已一致确认的永久 gap 不阻止 ready，但阻止 `replica_converged`。
2. source 将新 segment 按 cursor 提供给 primary；primary 写入本地 SQLite 并返回 ack；
   其他 ready 仓库通过 anti-entropy 修复缺口。
3. repository direct path 固定使用目标节点公网 `api_base_url`；不会读取 Mesh/Tunnel 健康状态，也不
   触发 standby probe 或 Reverse Mesh。source delivery、summary、repair 和 anti-entropy 的公网
   传输失败只保留 checkpoint 或 outbox 等待重试，不使用历史 Mesh relay；sync control-plane
   字节单独计量，不计入用户流量配额。
4. 仓库按 UTC observed time 聚合粗粒度数据，保留输入 sequence 范围、hash、算法和 complete 状态，
   再清理已提交的细粒度记录。
5. 查询端点从最完整仓库读取；仓库不可用时切换到下一仓库；全部不可用时只返回本地当前窗口，
   并标记 `local_only`。

### Initial repository backfill and restart

首个仓库的本地历史与从其他节点导入的历史都先建立 backfill 专用的签名 segment 链，再进入
普通 receiver。backfill stream state 与 live source state 分离；实时采集可以继续推进自己的
sequence，不能改变已经排队的历史页。tombstone 使用对应的 backfill stream，仍先于受影响记录，
并在 backfill 自己的页状态中保持顺序。

恢复新格式页时，worker 只能读取 durable checkpoint 中的 exact wire、segment ID、页游标、completed
标志和 stream state，并校验独立 backfill 流。恢复旧 source-journal 页时，保留原流并先逐段恢复可证明
的前序。两种路径都必须验证 cluster、identity、签名、source、epoch、sequence 连续性及 hash-chain；
验证或容量失败不得写入半页，也不得把 cursor 当成已完成。

成功页的 wire 接收、记录/tombstone 导入、ACK、stream state 与 page checkpoint 一起提交。提交失败
恢复到页前状态，未确认 wire 保留以便下一次重放；新格式页只有 durable receive/apply ACK 成功后才
清除 in-flight wire，旧 source-journal 原文只有真实 ACK 覆盖 exact segment ID 后才可删除。重启后的
重复 wire 必须走幂等接收，不得重复记录或分配新的 live sequence。

### Edge cases / errors

- 一条经管理员确认的永久 Gap 可以从纪元 0 开始（例如显式前缀缺失恢复的 1970 起缺口）。
  该 Gap 是持久签名事实，不是传输错误：它不得使 query window 本身失败，只在与其相交时
  作用为 `partial` 原因。若查询层把库内区间当作请求区间校验，完全正常的 24 小时查询会被
  报成 `invalid_request`，仓库切换也随之中断，最终只剩 `local_only`。
- 查询的 URL、状态码和完整性语义不因存储层索引选择而改变。当历史库很大且缓存已释放时，
  可下推的谓词只需读取实际覆盖 query window 的索引页；全表或全索引聚合在任何仓库容量下
  都不可接受，因为管理员面板的超时与仓库物理体积无关。
- 首次为既有库创建分页或 received-time 索引是启动期的一次同步 schema 步骤。构建期间不推进
  repository worker，其耗时不计入节点 readiness 失败；索引缺失时的行为是查询变慢，
  而不是降级到搜索结果或跳过索引。
- source 重建数据库或序号丢失时生成新 epoch；cursor 过期返回 earliest available 和 gap。临时
  传输失败、重试耗尽或有界 outbox 满载只形成可恢复积压；仅当 source 与全部 ready 仓库均无法
  提供已过期的 cursor 范围时，才报告 permanent gap。
- source 在 SQLite delivery journal 中持久化未确认的已签名 segment，并在 collector 确认后增量
  释放空间。若源端文件系统可用空间低于 64 MiB 安全护栏（`SOURCE_DELIVERY_LOW_SPACE_GUARD_BYTES`），
  source 停止新的采集并报告 `source_storage_guard`；仓库侧历史写入仍保留既有 256 MiB 安全护栏
  （`HISTORY_REPOSITORY_LOW_SPACE_GUARD_BYTES`）。不得前推 cursor、伪造确认或改变普通节点的数据保留策略。
- source delivery journal 另有不可配置的 `128 MiB` 或 `20,000` 段 hard cap。达到任一项的
  80% 即持久化 `capacity_suspended` 并报告 `journal_capacity_guard`，停止新的 source capture
  但保留全部未 ACK 行；只有 segment 与 byte 均低于 60% 才清除暂停位。容量预检在追加事务
  写入前完成，拒绝不得推进 source cursor、删除 backlog 或修改 control snapshot。恢复后按
  journal delivery order oldest-first 连续投递；容量暂停只阻断新的 source capture，不阻断既有
  backlog 的重放，source worker 每个周期最多连续处理 16 个有界 replay page，保持每周期读取预算不超过 16 MiB。
  若 durable journal 尾部尚未装入当前 bounded replay window，source capture 仍可继续追加；追加事务
  只把新段放在 SQLite 尾部，并立即重建有界窗口，禁止新段越过未确认的旧序列。该尾部重建状态不等同于
  `capacity_suspended`，也不丢弃新的 minute capture。
  当多个 stream head 共同超过单页 wire 预算时，tombstone head 固定优先，live stream head
  通过 state row 中的 replay stream cursor 轮转，游标只在删除已确认窗口的 ACK 事务中持久化，避免
  字典序选择造成后续 stream 饥饿；未确认的 replay window 在 ACK 前保持稳定。
- 接收端批次仍为原子事务。签名确认的 HTTP 400 序号缺口或哈希链拒绝，不得永久阻塞同一混合批次内
  其他独立流：当该请求不携带 gap evidence 时，发送端按 source、epoch、stream 保留原始顺序拆分，
  每个恢复周期最多重试八个独立批次，共享既有仓库请求的六十秒总预算，并只根据真实 receipt 确认成功流。
  重试间不得重置截止时间；超过十五秒但仍在该总预算内的合法公网 ACK 仍可完成确认。
  tombstone 流优先，其失败立即停止后续数据流；认证、存储、未知响应与传输结果不明也停止恢复。
  携带 gap evidence 的失败批次保持完整待发，不允许由其他流的成功 ACK 间接清除未提交的证据。
  单独的缺口流继续保留原 wire，不重签、不跳过 cursor、不自动创建 permanent gap。
  此行为位于发送端，systemd、OpenRC 与容器均须部署包含修复的 XP；只更新接收仓库不足以修复旧发送端。
- source worker 的容量与生命周期 Raft 维护必须与 source capture 并发且各自受 repository request
  budget 限制。维护写入失败或超时只记录并在下一周期重试，不得阻塞历史投递、推进 source cursor
  或删除未 ACK 的 journal 行。
- delivery journal 状态读取必须通过 SQLite 聚合条数与总字节数，并且只读取排序后的单条最老
  segment；状态/API 查询的进程内存不得随 durable backlog 大小增长。
- delivery journal 的周期性状态、epoch 恢复和固定页读取必须使用持久化统计状态与匹配投递顺序的
  SQLite 索引；除一次性旧库迁移外，不得扫描或反序列化整个 backlog。每轮读取最多 256 条且
  返回 wire 总量最多 1 MiB，其 CPU、磁盘读取和进程内存成本不得随 backlog 条数或 payload
  字节数增长。
- 旧库中缺少投递顺序元数据的 segment 必须通过 `source_delivery_journal_state` 的持久主键游标
  分页校正；每个 5 秒 source cycle 最多提交十六页 256 条，校正失败时游标不前进，
  重启从最后一次提交的位置继续。状态查询不得隐式执行校正；校正期间继续持久化新 segment，
  但暂停发送 journal page，并以既有 `source_delivery.state=journal_order_repairing` 表示可恢复
  backlog。不得为此新增 partial index，因为建立它本身会扫描整个 journal。
- ACK 成功时间和实际投递路径必须与 journal 删除在同一持久化边界可观察；Collector 不可达时保留
  journal，不得伪造成功或产生无界并发重试。Collector 恢复后必须按固定页继续投递并只删除有效 ACK
  所列 segment。
- Ready 本地 standby 可按严格连续性和幂等规则接收有界 backlog；非 Ready 本地备用接收方仍不可用。
- standby 失败后清除 primary 失效计数，下一周期重试公网 HTTPS primary；连续三次成功同样回到 primary。
- failover 不删除未 ACK 行、不轮换 source epoch、不重新 arm recovery generation。
- 序号块每页最多重建 16 块；最后一页提交后在 worker 锁内立即持久化完成位，不等待空闲 tick。
- dirty block 或迁移未完成时不发布完整摘要；后续写入使受影响块失效，重启保留已提交进度。
- 仓库磁盘达到护栏时停止历史写入但不影响 Raft、join、配置、代理或升级。
- Retention 对内容及聚合元信息均未变化的有界页面不得删除并重写历史行、重置分区摘要，
  该页在过期探针为空时不写历史行，只清理过期修复缓存段；该页不触发自身的控制写，
  扫描游标随下一次控制状态提交持久化，
  崩溃后从最后持久化位置重放有界扫描。过期删除及旧行元信息回填仍须执行，实际过期删除必须使
  摘要失效。
  无效聚合元信息不得被误判为未变化；原始行可合法地持久化空聚合范围。
- Retention 只改写超过 minute 保留窗口的记录；窗口内到达的延迟 segment 不得登记迟到代次或
  重置进行中 sweep 的持久游标。只有低于 cutoff 或落后于当前游标的历史 segment 才登记迟到代次，
  触发一次有界后续 sweep 覆盖已压缩桶，避免 backlog 排空时 sweep 被反复重启、无法释放空间。
- 控制快照按持久化紧迫性分级：采集进度、接收水位、tombstone、gap 和回填游标必须与其行
  同事务立即提交；维护游标与投递可观测状态必须按固定五分钟边界合并提交，崩溃只重放幂等
  维护。collector 故障切换计数在真实状态变化时立即提交，稳定态不写；序号块完成位在清空
  最后脏块的页面立即提交，不等合并边界；deep-verification 失效移除同样立即提交，不可重放。
  retention 页的持久 cursor、continuation 和分区缓存失效按同一合并边界提交；页内容与行事务
  先提交，崩溃只会重放幂等 retention。
  ACK 只删除 journal 行并更新持久投递状态，不得按
  页重写控制快照；携带终端流隔离或原始来源身份绑定的 ACK 例外，相应控制变更随同一次事务提交。有界重放窗口由
  hydration 重建。待投递头部状态查询只读取匹配投递顺序索引的游标列，不读取或反序列化
  wire；仅旧格式空游标行允许一次有界 wire 回落。分区摘要重建每页最多 2048 行；五秒复制 worker
  在本地两秒片内最多推进 16 页，查询与追赶路径每次一页；其控制快照同样走合并边界。
- legacy relay payload 仅保留接收边界的 wire 兼容性；repository worker 不构造、不发送
  relay 请求，也不得把公网传输失败误报为数据已持久化。
- 仓库过期超过 tombstone horizon 时不得继续宣称 converged。存在未确认的旧格式本地页时，
  必须保留原始数据；有 Ready peer 时先按原页和当前 peer 身份、地址及成员集合绑定恢复
  generation，原子导入删除标记与进度，再验证并接收原签名链。失败或成员变化时保持可重试。
  没有 Ready peer 时，有界扫描当前注册 source 的删除意图，绑定持久删除版本、source 身份
  和成员集合；删除证据及分页进度原子提交。分页使用稳定删除快照，版本变化时重新扫描；
  source 不提供可验证快照时保持可重试。扫描后新增删除由现有持久投递继续传播。
  没有未确认旧页的过期仓库沿用现有重建合同。
- 同一对象再次删除时，新删除意图必须获得持久且不同的 generation。source tombstone、
  远端清理请求和 ACK 必须绑定对应 generation；旧 ACK 不得清除新意图或确认新 tombstone。
  旧格式未带 generation 的意图保持兼容。持久化失败必须保留先前状态并向调用方报告失败。
  真实 ACK 后先持久清理 source 回执映射，再完成删除意图；重启可重试剩余步骤。
  旧版遗留的无主映射须根据持久删除版本有界收敛，不得删除未确认的 journal 段。
  Source 删除意图按完整对象分批采集，每批最多 128 条标记并受字节预算约束；节点的五种 schema
  必须一起采集，必要时拆成多个有序签名段。真实 ACK 与保留的持久意图驱动下一批，重启后继续重试。
  不完整的采集页不得作为完整删除快照清理无主映射；采集或持久化失败必须回滚内存映射及水位。
  用户删除在 Raft 提交之前必须持久准备删除对象和目标节点集合，但准备状态不得触发历史删除或投递。
  准备后发生错误或重启时继续重试 Raft 删除；仅成功的已提交 Raft 响应可以激活本地删除及所有目标的清理任务，
  不得将写盘失败后内存中的用户缺失当成提交证明。
  节点移除的本地删除与所有目标清理任务也必须原子登记。真实仓库 ACK 不得清除尚未持久登记的目标。
  已提交移除的节点必须同时从已激活和准备中的清理目标移除；准备任务即使不再有远端目标也必须保留。
  远端节点的内存和持久化成员状态均确认移除前不得确认节点历史清理；激活用户清理时重新读取当前成员集合，
  避免并发移除后重新引入旧目标。
  在节点清理事务尚未执行时，只有保存的成员状态已不存在该节点且保存了对应移除操作，激活才能排除准备目标；
  证据不足时保留该目标，存储读取失败时保留准备任务并重试。
  降级到不支持准备状态的版本前，该节点的 `prepared_user_deletions` 必须为空。
- 稳定删除快照分页按完整 JSON 数组大小限制页面，包含括号与分隔符；合法记录跨页后仍能继续恢复。

## Interfaces and Contracts

同步协议和管理查询接口的具体字段见
[`contracts/history-sync.md`](./contracts/history-sync.md)。

### 接口清单（Inventory）

- `history sync cursor/segment`：Protobuf/internal HTTP；internal；
  新增；详见 `./contracts/history-sync.md`；source 与 repository 使用，legacy relay 仅作接收兼容。
- `repository membership/status`：Raft + admin JSON；external/internal；
  新增；详见 `./contracts/history-sync.md`；admin UI、workers 使用。
- `repository history query`：admin JSON；external；新增；详见
  `./contracts/history-sync.md`；NodeDetails、Traffic、IP views 使用。

## Verification

- VER-PREFIX-LOSS covers: REQ-PREFIX-LOSS. 必须验证严格普通投递仍拒绝未授权缺口、源签名清单与 fingerprint 绑定。
  验证事务失败和重启、真实 ACK、重复恢复拒绝、聚合不重复计数，以及证据副本遵循现有删除事务。
  验证重启后逐条聚合来源证明、内容篡改拒绝及选择性删除后剩余证明仍有效；完整删除基线超限拒绝。
  生产验收另要求待发原始段真实 ACK 排空、容量暂停解除且持续采集；历史仍 partial。

- Given 普通节点存在旧 JSON，When 启动迁移成功，Then SQLite 与旧窗口语义一致、无双写且可重启
  幂等。
- Given 迁移、写入或 checkpoint 失败，When worker 继续运行，Then 保持旧 JSON 路径并报告 degraded，
  不影响集群控制面。
- Given 两个 ready 仓库和丢包/分区，When 网络恢复，Then anti-entropy 修复到同一完整并集，
  永久缺口显式标记。
- Given 公网 HTTPS peer 不可用，When replication 周期到达，Then 保留 durable checkpoint 或
  outbox，等待下一次有界重试；不得探测或打开历史 Mesh/Reverse relay。
- Given 首个历史 backfill 页在 wire 接收、记录导入或 checkpoint 提交期间中断，When worker 重启，Then
  只重放同一有界签名 wire 集，重新通过身份/归属/epoch/链校验，并在一次成功提交中恢复记录、ACK
  与页游标；未确认段仍保留，不能把局部记录或单个 cursor 样本判为完成。
- Given 查询仓库部分缺失，When 管理员读取历史，Then 返回 partial 及覆盖/水位/缺口信息，
  不伪装为 complete。
- Given 源端可用空间低于 64 MiB，When 触发源采集，Then 源端停止新采集并报告
  `source_storage_guard`，不推进 cursor 或删除未确认 outbox；Given 仓库磁盘可用空间低于
  256 MiB，When 触发仓库历史写入，Then 写入停止、容量状态 degraded，Raft 和 join 仍可用。
- Given source segment 已在目标 repository 持久化，When tombstone ACK fanout 暂时失败，Then
  目标仍返回签名 receipt，fanout 记录并重试，不把已落盘投递转换成 5xx。
- VER-JOURNAL-BOUNDED covers: REQ-JOURNAL-BOUNDED and REQ-JOURNAL-RESOURCE.
  A 128 MiB backlog has no full wire decode or temporary sort; each cycle reads a fixed page,
  while the isolated journal run does not exercise the Direct/Public or cluster control-plane
  listeners; those availability properties remain release-canary gates.
- VER-JOURNAL-REPAIR covers: REQ-JOURNAL-REPAIR and REQ-JOURNAL-PAUSE.
  One source cycle commits at most sixteen repair pages and pauses delivery while repair is
  incomplete.
  A failed cycle preserves the previous cursor and a restart resumes from that cursor.
- VER-JOURNAL-ACK covers: REQ-JOURNAL-ACK.
  A successful ACK updates acknowledgement time and path only when deletion removes real rows;
  unacknowledged payloads remain unchanged.
- VER-JOURNAL-COLLECTOR covers: REQ-JOURNAL-COLLECTOR.
  An unreachable Collector preserves backlog without unbounded retries; after recovery, valid ACKs
  continue fixed-page drain and expose the actual path and time.
- VER-JOURNAL-GAP-ORDER covers: REQ-JOURNAL-GAP-ORDER.
  Backpressure tests preserve the first pending segment's predecessor gap at the 64-gap limit;
  failed delivery leaves the durable gap cursor unchanged.
- VER-JOURNAL-THROUGHPUT covers: REQ-JOURNAL-THROUGHPUT.
  Two read-only status samples exactly 300 seconds apart calculate source-to-ACK and
  repository-to-apply rates from durable counters in both segments and canonical bytes; both stages
  must meet the 10x generated-rate gate, and pending depth alone cannot establish acceptance.

### Verification commands

- VER-JOURNAL-TESTS covers: REQ-JOURNAL-BOUNDED, REQ-JOURNAL-REPAIR, REQ-JOURNAL-ACK,
  and REQ-JOURNAL-COLLECTOR. Rust tests cover migration, cursor recovery, payload integrity,
  unreachable Collector, and resumed fixed-page drain.
- VER-JOURNAL-TESTBOX covers: REQ-JOURNAL-RESOURCE.
  The shared testbox measures CPU, database reads and RSS for at least 20,000 rows or 128 MiB;
  deterministic Rust tests cover an unreachable Collector and recovery. Direct/Public and
  cluster-control-plane availability are verified separately by the production canary gate.
- The actual-XP resource gate runs the release `xp run` candidate and baseline inside a dedicated
  Linux cgroup with `MemoryMax=128M` and `MemorySwapMax=0`, samples each process through
  `smaps_rollup`, and requires every candidate PSS sample to remain below 64 MiB inside the
  required 128 MiB/no-swap cgroup. This is an
  owner-dispatched GitHub Actions source/release-candidate gate; the workflow binds a clean commit
  and generated Web-shell archive by SHA before building, then uploads a SHA-bound attestation and
  full workload log as `resource-evidence-<run_id>`. The release workflow verifies and consumes that
  artifact directly; ordinary GitHub CI and the release workflow do not synthesize that evidence.
  musl 候选须通过 `candidate_target=x86_64-unknown-linux-musl` 在 Linux 原生 musl
  工具链下构建，并以实际候选运行资源工作负载。流程保留目标 SHA、ABI、版本、二进制
  和 SHA256；部署消费该 run 的已测二进制，不能以 GNU 证据替代另行构建的 musl 产物。
  大型格式化 Node History JSON 的删除版本校验另有五秒耗时上限回归检查，必须保持
  原有版本和摘要冲突的拒绝语义，不能通过跳过删除保护规避延迟。
- The summary-specific resource gate runs `xp_repository_summary_memory_e2e` in the same
  128 MiB/no-swap cgroup with 257 near-limit segments and repeated summary requests; the runner's
  `XP_MESH_RESOURCE_SUMMARY_ONLY=1` mode runs this gate together with the 20,000-row source journal
  resource benchmark, while isolating both from the 50-peer comparison.
  A release readiness check must receive a v2 JSON attestation bound to the exact target SHA, the
  resource-workload log digest, the 300-second window, the 128 MiB/no-swap limits, and all four
  segment/byte
  10x results. Missing, malformed, or mismatched attestation fails closed before image, Web, or
  GitHub Release publication; generic CI and the release workflow cannot synthesize this evidence.
  The dedicated `.github/workflows/resource-evidence.yml` workflow produces the
  `resource-evidence-<run_id>` artifact on `main`, and the owner-triggered release workflow
  verifies and consumes that artifact directly (auto-resolving for `head_sha` or pinning an optional
  `resource_evidence_run_id`). It accepts only `completed`/`success` runs from `main` matching
  `head_sha` (`push` or owner `workflow_dispatch`; because `resource-evidence.yml` pins
  `github.workflow_sha == TARGET_SHA`, `workflow_dispatch` on `main` can regenerate an expired
  artifact only while `head_sha` is still `main` tip, otherwise release from a newer `main` commit),
  checks non-null repository and `workflow_run` binding, verifies the artifact digest when declared
  (failing closed on empty or malformed digests), safely extracts exactly `resource-evidence.json`
  and `resource-workload.log`, and runs `release_readiness.py` to recompute the log digest and
  verify all v2 gates. The release retains both files and `resource-evidence-manifest.txt` as assets
  (see ADR 0059).

## Resource and Quality Constraints

### Testing

- Rust unit/HTTP tests 覆盖迁移、cursor、segment、签名、压缩、legacy relay 接收兼容、
  anti-entropy、聚合和查询。
- shared testbox 验证 50 source/2 repository、128 MiB 无 swap；普通节点新增稳态内存不超过
  2 MiB、idle CPU 近零。
- shared testbox 还必须验证至少 20,000 条或 128 MiB source delivery journal 的索引计划、迁移幂等、
  不可达 Collector 和恢复 drain；运行在 128 MiB/no-swap cgroup 内，每个 5 秒周期数据库读取不超过
  16 MiB，持续报告 CPU p95、RSS/PSS 和基于 durable counters 的 10x 段数及字节证据。
- 故障注入覆盖丢包、分区、恢复、退役、过期 tombstone、fork、unknown schema 和磁盘护栏。

### UI / Storybook (if applicable)

- Web 覆盖 repository 配置、syncing/ready/degraded、capacity、partial、offline 和 history query
  状态；Storybook/Playwright 产出桌面与移动证据。

### Quality checks

- `cargo fmt --check`、`cargo clippy -- -D warnings`、`cargo test`。
- `cd web && bun run lint && bun run typecheck && bun run test`，并运行 Storybook、Playwright 和
  style budget。

## Visual Evidence

页面级状态证据来自当前 Web 应用的 `/ui-demo/system-status` 真实路由，截图中的 History repositories 区域由生产
`SystemStatusSurface` 渲染；Storybook 不作为该页面证据来源。

- `capture_scope=browser-viewport`
- `requested_viewport=1280x900`

![Repository syncing status](./assets/repository-status-syncing.png)

![Repository status on mobile](./assets/repository-status-mobile.png)

![Repository capacity guard on system status](./assets/repository-status-capacity-guard.png)

## Related ADRs

- [ADR 0002](../../adr/0002-history-synchronization-recovery-order.md)
- [ADR 0019](../../adr/0019-history-handoff-completion-and-recovery-preflight.md)
- [ADR 0030](../../adr/0030-recoverable-history-deletion-fanout.md)
- [ADR 0034](../../adr/0034-explicit-source-prefix-loss-recovery.md)
- [ADR 0037](../../adr/0037-separate-query-window-from-stored-metadata.md)
- [ADR 0039](../../adr/0039-quarantined-source-stream-reset.md)
- [ADR 0040](../../adr/0040-single-source-stream-table.md)
- [ADR 0059](../../adr/0059-gha-resource-evidence-release-provenance.md)

## Recovery cluster preflight

恢复 dry-run 与 apply 均通过注册公网 HTTPS 对全部当前 voter 查询签名 preflight。

路由为 `GET /api/admin/_internal/history-repository/recovery-preflight`。

要求版本、term、leader、membership revision 一致且 leader 通过 linearizable quorum 检查。

缺失路由或旧 peer 均 fail closed。

预览返回 `cluster_preflight`，fingerprint 绑定此视图、repository membership 与完整 checkpoint。

提交前复核本地视图及 Ready peer。

只读查询不得持久化 transport 状态。

无关 learner 不参与 voter gate。

## Failure Model and Assumptions

- 风险：历史数据规模与多节点并发可能放大 SQLite 写入和同步队列；必须保持独立低优先级队列与固定预算。
- 风险：legacy 节点不具备签名能力；不得伪造 source proof，需明确标记 sync unsupported 或先升级。
- 假设：节点可通过已注册的公网 `api_base_url` 访问 peer，不增加全网 all-to-all 探测；Mesh
  健康状态不参与 repository direct path 选择。

## 参考（References）

- `docs/specs/node-history-fallback/SPEC.md`
- `docs/specs/node-user-traffic-analytics/SPEC.md`
- `docs/specs/reality-fallback-control-plane-mesh/SPEC.md`
- `docs/agents/issue-tracker.md`
- Issue #248: https://github.com/IvanLi-CN/xp/issues/248

向远端仓库投递源日志时，本机 receiver 的缺失状态不能作为远端缺口的证据，
也不能生成随远端请求发送的永久 receiver repair gap。
此类自动修复证据仅限接收目标确为本机的重放；显式持久化的源缺口仍按原有完整批次语义交付，
不允许独立流 ACK 清除其他流的缺口。

sequence summary 重建与 payload encoding 后台迁移仅适用于当前配置的仓库成员。
普通源节点及已退出仓库角色的节点不得因此周期性改写遗留仓库；旧归档保持可读，源日志交付继续运行。
本约束同样适用于 systemd、OpenRC 与 Docker/Compose，不修改仓库成员或任何回填完成标记。

仓库容量同步必须先检查本机的当前仓库成员身份，再获取 replica 锁或查询 SQLite。
普通源节点与已退出仓库的节点不发布遗留归档的容量；读取容量后仍需复核成员身份，避免向已移除成员写入。

序列汇总维护每次持有 replica 锁最多处理一个 4096 序号块，并在块间释放锁、让出调度。

后台每轮最多处理 16 个切片，达到两秒调度预算后停止安排新切片；已开始的 SQLite 事务正常完成。

查询与反熵准备最多推进一个块，不在同一次持锁期间重建整页摘要。

摘要完成前继续使用既有版本回退，保持原始数据、接收顺序和真实 ACK 规则。

旧身份历史恢复仅允许本机签名的正式运维入口。普通上报认证不放宽，仓库仅导入已离开集群的原始来源身份。

源端使用 `xp-ops xp history-original-source`，仓库使用 `xp-ops xp history-original-import`。

两个命令默认只预览，提交需 `--apply --yes --expected-fingerprint`。指纹绑定原始页与集群事实。

原始 wire 保持签名、严格链与删除语义，整页事务提交后才生成收据。导入保留现有 15 分钟交接租约。

源端通过注册仓库公网 HTTPS 的签名查询确认逐段持久 wire 和接收链，再由现有 ACK 事务清理队列。

新身份必须等旧队列、背压和删除映射清空，再启动独立 epoch 与零序号。最后一页 ACK 原子保存旧身份。

systemd、OpenRC、Docker/Compose 共用实现。无 xp.env 的容器必须指定 `--data-dir /var/lib/xp/data`。

已提交的历史页若原始观测时间早于当前 15 分钟，派生摘要维护让行最多 30 秒。仅成功提交可开启窗口；持续历史提交不能续期。

窗口到期后，下一个维护检查消费该窗口并允许有界维护尝试；后续成功历史提交才可开启新窗口，避免摘要维护饥饿。此进程内状态重启即清除；实时上报不触发窗口，配额、提交后保留期清理与载荷压缩继续执行。

恢复账本存在时，正式升级目标不得低于 3.47.9。

自动回滚须验证实际 XP 备份版本支持账本；验证失败须保留当前程序、备份和诊断，不以回退 xp-ops 绕过保护。

容器升级遵守相同 reader 下限。
