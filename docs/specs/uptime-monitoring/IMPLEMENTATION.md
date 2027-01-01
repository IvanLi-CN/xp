# 服务监控（Service Monitoring）实现合同

> 规范正文见 `./SPEC.md`；HTTP wire shape 见 `./contracts/api.md`。

## Control plane

- `src/uptime_monitor.rs` 定义 Monitor、不可变 revision、状态、Observation、
  固定 32 桶延迟直方图和质量计算。
- `src/state.rs` 把 Monitor 写入 DesiredState/Raft；schema migration 保持旧
  state 可启动。创建和编辑在下一个 UTC Slot 生效，pause/resume/delete 都通过
  revision-safe lifecycle command 收敛。
- `ObserverPolicy` 以兼容反序列化读取旧 `observer_node_ids`：null 迁移为空
  exclude，非空数组迁移为 include；新快照只写 policy，离开集群 ID 不被清理。
- `src/http/service_monitors.rs` 在 Leader 写路径执行 300
  `monitor x observer` slots/min admission；超额返回
  `observation_budget_exceeded`，不减少 Observer Set。

## Execution and safety

- scheduler 使用 UTC 对齐 Slot、每节点 32 个计划并发和 skip missed tick；不补跑
  重启前的 Slot，也不自动重试。每个到期的 Monitor 在独立 task 中等待并发许可，
  tick 循环不被等待阻塞；初始 deadline 以 tick 采样的 `Instant` 为锚点，墙钟回拨后
  的重试 deadline 由当前墙钟与 `Instant::now()` 重新计算，许可只等到该 UTC Slot
  边界，边界或之后取得的许可不会被使用。执行后的 Observation 若 `observed_at` 已
  跨入下一 Slot，也不记录旧 Slot 的观测，而是记 capture gap。执行前或执行后墙钟
  早于 Slot 开始（时钟回拨）时，丢弃该次执行并按墙钟等待进入 Slot 后再获取许可并
  重新执行；这是同一已调度 Slot 在时钟回拨后的重执行，不是补跑或隐式重试。墙钟
  越过 Slot 结束仍未执行时记 capture gap；重试预算封顶在初始 deadline 后一个 Slot
  长度，重试 deadline 也夹在该预算内。预算耗尽时若墙钟已在 Slot 内或已越过 Slot
  结束，任务放弃执行并记 capture gap；只有墙钟仍早于 Slot 开始才不伪造 gap 地放弃
  （墙钟之后到达该边界时 tick 循环会重新调度）。tick 循环先取得进程内 in-flight
  守卫，再在 task 内跳过本地 Observer 已有观测或 gap 的 Slot，防止时钟回拨重复跨越
  同一秒时再起一个 task；存储层也拒绝为已有 scheduled 观测的 Slot 写 capture gap，
  因此墙钟正常推进时，已调度的 Slot 最终要么有观测要么有 gap，不会两者并存。历史
  rollup 仍按
  `observed_at` 归桶，
  `interval_seconds` 大于五分钟且并发饱和时，实际执行可能落入后续五分钟桶，
  这是已知的饱和限制。
- HTTP/HTTPS 使用无代理 client，最多 3 跳 redirect；每一跳都重新解析并拒绝
  非公网地址，并把全部解析地址固定到 client，使连接器逐地址尝试（同族连接超时
  在地址间均分，整族仍受 5 秒约束）。HTTPS 不允许协议降级。
- HTTP 连接超时为 5 秒，总超时为 10 秒；literal body matcher 最多读取 64 KiB，
  配置值最多 256 bytes。
- TCPING 只运行一次 Tokio TCP connect 并立即关闭。
- PING 在 Linux 先使用 ICMP datagram socket，必要时只退回同语义 raw socket；
  不调用外部 `ping` binary，也不以 TCPING 代替 ICMP。无能力时 result 为
  `unsupported`。
- ad-hoc run 受每 token 每分钟 10 次、每 Observer 4 个并发限制；它独立于
  scheduled idempotency，且不进入 availability/coverage 分母。
- Draft Cluster Test 使用 `uptime_draft_tests` 独立表和 JSON runtime payload，
  复用 token/concurrency limiter，以 0--750ms 确定性偏移并行调用各 Observer；
  结果只保留 15 分钟，永不进入 observation capture 或 repository stream。
- Draft Cluster Test 的浏览器 create/status 永远由访问页面的同源节点响应。follower
  在本地完成 admin token 验证后，经签名内部 route 将 target、policy、调用者
  fingerprint 与 idempotency key 发送到 Coordinator；不得对 browser POST 返回 307，
  也不得转发 bearer token。无法开始时返回 `leader_unavailable`，无法恢复已创建 run
  时返回 `interrupted`。

## Persistence and query

- 每个 node 使用 `${XP_DATA_DIR}/uptime.sqlite3` 的 WAL-backed pending store。
  计划检查只在 Repository 已 ready 且 capture store 可接受记录时开始；否则每个已知计划 Slot
  写入可合并的连续 gap range，并通过相同签名 stream 投递，历史因此呈现 coverage gap。
  gap 合并同时检查前、后相邻 pending Slot；已被当前投递批次领取（claimed）的 gap range
  保持冻结，延迟到达的边界 gap 另起 pending 行，不会留下重叠或重复投递的范围。
- pending observation backlog 在 80%（64 MiB 或 100,000 条的任一限制）进入
  `capture_suspended`，低于 60% 才恢复；压缩 gap range backlog 也按 100,000 条、同一
  80%/60% 水位进入和恢复。同时，源端 delivery journal 暂停（`< 64 MiB` 低空间护栏或
  `journal_capacity_guard`）或 `service_monitor_observation-v1` 流被隔离也会通过非阻塞
  `try_lock_owned()` + `spawn_blocking` 与持锁更新的 `AtomicBool` 缓存传播到 `capture_suspended`
  （锁忙时保持缓存值，节点启动 replica worker 时先 fail-closed 为 `true`，再由异步任务首次持锁评估，读取出错时 fail-closed），
  暂停新的计划检查（写入连续 gap）并在 `POST /api/admin/monitors/:id/run` 入口直接返回
  `409 capture_suspended`（不发起目标请求、不写 `uptime_runs`），`record_with_id` 保留 ad-hoc
  拒写兜底，不丢弃已入飞行计划检查结果或静默吞掉缺口。
- 后台维护任务与 `create_draft_test_idempotent` 均在 `spawn_blocking` 中运行（维护任务初始延迟
  5 秒、排空 5 秒、空闲 60 秒），按每表每批 1,000 条清理已入队（`enqueued = 1`）且超过 6 小时的
  observation/gap、超过 6 小时的 `uptime_runs`（走 `uptime_runs_created_at` 索引）、过期超过
  15 分钟墓碑窗口的 `uptime_draft_tests`（不限状态，与超 `10,000` 条 `interrupted` 溢出共享预算，
  溢出清理走 `uptime_draft_tests_interrupted` 部分索引并通过 `uptime_draft_test_idempotency_run_id`
  跳过仍被未过期幂等键引用的行，维护 `VER-MONITOR-DRAFT`）与过期 idempotency 记录（复用过期 key
  时通过 `INSERT OR REPLACE` 覆盖）。同时启用 `auto_vacuum = INCREMENTAL`、`wal_autocheckpoint = 256`、
  `journal_size_limit = 1 MiB`、空闲 64 页 / 排空（待删行或剩余空闲页）512 页有界增量 vacuum，以及满足
  `live_bytes <= 64 MiB` 与双目录空间守卫的一次性 `NONE -> INCREMENTAL` 切换。`history` 查询通过 `latest_scheduled`（仅
  `ad_hoc = 0`，按 `observer_id` 过滤）与 Repository 最新观测时间取 `max(local, repo)` 作为
  watermark 与 freshness。
- worker 将 `service_monitor_observation.v1` 作为
  `service_monitor_observation-v1` signed Source Delivery stream 投递；本地 observation
  仅在 segment 成功入队后才标记已入队。pending gap range 在生成 segment 前于同一事务内
  领取（claimed），未入队或进程重启时回到 pending。
- History Repository 沿用现有 SQLite row store、签名 cursor/ack 和 fork isolation。
  retention 将 uptime payload 合并为 minute、five-minute、hour bucket，并保留
  expected/executed/outcome、错误统计和可合并 latency histogram。
- history API 根据查询窗口在 `1m`、`5m`、`1h` 之间选择粒度，最多返回 1,500
  点，且明确返回 `complete`、`partial` 或 `local_only`、coverage、watermark、gap、
  skew 和 freshness。
- History query 的 `subject_node_id` 只保留该节点自己的 stream（含其 uptime
  observer stream 的 watermark 与 gap）；显式 `service_monitor_observation.v1`
  schema 查询按 monitor subject 过滤，不因 `subject_node_id` 丢弃其他 observer 的
  uptime stream。

## API and Web

- 后端提供 monitor list/create/get/patch/delete、status、history、run 和 run status
  routes，以及 `monitor-draft-tests` create/status routes；定义、fixture 和 Web Zod
  schema 共同使用 internally-tagged `target.kind`
  wire shape。每个持久化 Observation 都带有 UTC Slot 的 Observer Set 快照；Repository
  status 读取按 observer 保留的最新 Observation 供矩阵展示，但总状态仅聚合最新、同 revision
  且完整的 Observer Set Slot；缺失、不同 Slot 或不同快照时总状态为 `unknown`，
  可读的 Repository 历史同时把 `quality` 降为 `partial`。历史分母
  不随当前 allowlist 改写。monitor list 摘要的 `status`、`stale` 与 `quality`
  复用同一份合并观测，其中 `status` 与 `quality` 共享完整 Slot 判定；`quality` 在
  Repository 未配置或只返回本地观测时保持 `local_only`。monitor list 只做一次
  本地 Repository 批量状态读取（一次 query gate 与 replica 锁）；本地未覆盖的窗口
  并发向 ready peer 查询。状态窗口单独读取本地 Observation，`recent_6h` 另读本节点
  最近六小时的 scheduled Observation，因此六小时数据量不会截断状态窗口。
- Web 注册一级“Service monitoring”导航以及 overview、new、edit、detail routes。
  overview 在在线时每 30 秒刷新，并以状态、6h uptime、五分钟连续性格带和最近检查
  组成 uptime roster；列表里的 6h 检查计数标注为 `local checks`，不随 history
  `quality` 改变。
  detail status 每 15 秒、history 每 30 秒刷新。
- 详情页展示 capture/quality 横幅、状态、availability/coverage/latency 图、
  Observer 矩阵和 ad-hoc 操作。远端 ICMP capability 未知时显示 `Unknown`，不会把
  本机自检结果投射到远端节点。
- 正式编辑器仅在容器宽度至少 68rem 且配置栏至少 26rem 时启用 B 双栏；中等桌面
  和移动端使用独立单栏页面。Observer Policy 使用 Exclude nodes / Include only
  分段控件，结果表固定表头并内部滚动；创建按钮不受测试状态影响。
- 具有 `admin.service-monitor-draft-tests-same-origin-v1` capability 的服务端才启用
  Draft Cluster Test。测试 run、coordinator、配置指纹保存在 route search；刷新时从同源
  status endpoint 恢复 15 分钟内的 queued/running/terminal run，表单 target 或 policy
  改变时把旧证据标记为 stale，但不影响创建。

## Verification

- Draft Test 的幂等和同源转发测试使用 fixture catalog 提供的稳定身份，兼容
  fixture-policy 对测试节点和 run 的确定性重写，不依赖硬编码的运行 ID。

## Deployment and migration

- systemd、OpenRC 与 single-image Docker/Compose 都运行相同 binary，不需要额外
  monitor sidecar、listener 或外部 ping command。
- Linux PING 需要内核允许 ICMP datagram socket，或运行身份拥有同一 ICMP 语义的
  raw socket capability；无法满足时只隐藏 ICMP capability 并记录 unsupported，
  HTTP/HTTPS/TCPING 不受影响。
- host-managed upgrade 与 Docker volume 都必须保留 `${XP_DATA_DIR}/uptime.sqlite3`
  和 Repository 节点的 `${XP_DATA_DIR}/history.sqlite3`。旧 uptime SQLite 的 broad
  `(monitor, revision, observer, slot, ad_hoc)` unique key 会自动迁移为仅对 scheduled
  slot 幂等，以保留同一秒的多个 ad-hoc run。

## References

- `./SPEC.md`
- `./HISTORY.md`
- `./contracts/api.md`

## 实现里程碑（Milestones）

1. 状态、SQLite schema、journal stream、签名与 rollup 数据结构。
2. 四类 executor、公网地址保护、ICMP capability 与 scheduler。
3. Repository receiver、quality、rollup、retention 和 API。
4. Web 工作台、Storybook、E2E、部署矩阵和视觉证据。
