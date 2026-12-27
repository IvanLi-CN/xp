# 0054：可观测性历史由 Prometheus 承担

## 状态

Accepted（2026-12-22）。本决定取代 ADR 0046 中“历史继续由 History Repository 承担”的边界；ADR 0046
的只读凭据、目标发现和固定指标族约束继续有效，并扩展为覆盖可观测性历史导出。

## 背景

XP 的长期可观测性历史——Resource、Service Monitor、TCP 连接、Traffic、Runtime 状态、Endpoint
Probe、Inbound IP 和 Resource Alert——目前由 History Repository、Source Delivery Journal、本地
SQLite 历史库和若干本地 JSON
文件共同承担。为了在节点失联、升级和存储故障下保证完整性与可恢复性，这套系统需要维护签名
segment、ACK、反熵、回填、tombstone、恢复、仓库成员与容量，以及多份本地历史库的迁移和保留。

这些数据都是可观测性历史，不是控制面真值。集群已经通过 Metrics Publication 向 Prometheus
暴露只读指标，运维侧也已有 Prometheus 采集与留存；继续在 XP
内复制一套长期历史存储，复杂度和磁盘/内存成本远高于它保护的观测数据本身。

主要故障风险来自 XP 集群成员掉线、重启或网络分区，而不是 Prometheus
自身。节点仍在运行但暂时抓不到时，本地产生的观测不应丢失；节点真正宕机时没有采样，缺口是真实状态。方
案必须同时覆盖这两种情况，而不是把节点故障当成 Prometheus 故障处理。

## 决定

1. **Prometheus 是唯一的长期可观测性历史存储。** XP 删除 History Repository、Source Delivery
   Journal、本地历史库（`resource_metrics.sqlite3`、`uptime.sqlite3`、
   `tcp_connections.sqlite3`、`node_history_cache.json`、`inbound_ip_usage.json`、
   `service_runtime.json` 等）、仓库成员/容量/生命周期、仓库查询与恢复接口、旧 history 能力
   （如 `admin.history-repositories`、`admin.repository-history`）
   和 `xp-ops` 历史相关命令。XP 不部署、不管理、不自动发现 Prometheus，也不假设其部署位置；
   查询入口和凭据是节点本地配置。

2. **XP 保留控制面真值和强制状态。**
   Raft、DesiredState、节点/端点/用户/成员关系、配额与封禁（`usage.json`）、当前周期用量、当前内存快照
   与 SSE、本地告警评估、scrape 凭据和目标目录继续留在 XP。`history.sqlite3` 中承载
   `state.json`、`usage.json` 等控制状态的存储保留（可改名或缩小）；Prometheus
   永远不参与配额、封禁或数据面判定。

3. **保留与放弃的历史视图。** 保留：Resource 历史、Runtime
   状态时间线（不保留历史错误文本）、Traffic 节点总量/每日、TCP total 与四类、Service Monitor
   可用率、Endpoint Probe 历史（`endpoint_id` 维度）、节点级 unique IP 趋势、Resource Alert
   状态历史。放弃：per-IP 时间线/IP 列表/Geo 缓存、per-user
   流量历史（当前周期配额用量继续由本地提供）、TCP per-subject 明细。

4. **导出契约。** XP
   为保留的每条流发布固定指标族，样本带观测时间戳（最新状态 gauge 使用抓取/闭合桶时间，事件值保留发生时间）；
   同时发布质量指标：capability/source
   state、sample timestamp、expected/captured 计数、capture suspended。标签限定为固定枚举值及
   SPEC REQ-PROMHIST-003 允许的有界 `mount`、`source` 标签；只有
   Endpoint Probe 与 Service Monitor 历史允许 `endpoint_id` / `monitor_id`，不得导出 user、membership
   或 IP 标签。Endpoint/monitor 删除后由 BFF 按当前 registry 过滤，Prometheus 中的 series 物理保留到
   retention；不调用 `delete_series`。

5. **BFF 查询层。** XP 服务端通过可配置的 Prometheus 查询入口和凭据，以固定 PromQL
   模板、时间范围/步长/超时/缓存上限查询历史，并还原为保留功能的现有 admin API 路径和响应形状，附带
   `partial`/质量原因。Prometheus 不可达时返回结构化
   `prometheus_unavailable`，不影响实时视图、数据面、配额/封禁。XP 提供 5m/15m/1h/daily
   recording rules 模板，不生成采集器配置；Phase 1 BFF 使用有界原始序列范围查询，模板只供运维
   dashboard 或后续 BFF 使用，不延长 retention，也不降低 Phase 1 BFF 查询成本。首版按每目标一个
   active scraper 设计；单 active scraper 的节点故障回放依赖
   `out_of_order_time_window` 至少 2 小时；HA 多副本抓取同一目标时还需要幂等重放或 active/passive。

6. **节点故障回放缓冲。** 每节点在 `${XP_DATA_DIR}/metrics-replay.json` 保留水位与 resource
   最近 61 个闭合分钟 rollup；Phase 1 的 traffic（12 个 5 分钟桶）和 inbound IP（60 分钟）回放
   从现有本地历史库派生，Phase 2 删除这些库前必须将两类缓冲纳入持久化或明确放弃回放。
   Runtime、Endpoint Probe、Service Monitor、Resource Alert 和 TCP 最新闭合分钟是最新观测流，
   每次抓取重发当前样本；Runtime status gauge 与 Resource Alert status 使用抓取/闭合桶时间，
   事件类数值保留原始发生时间。TCP 最新闭合分钟在 Phase 1 从 `tcp_connections.sqlite3` 读取，
   Phase 2 删除该库前必须改由内存 collector 提供。主机宕机期间没有采样，缺口不可追回，且时间戳
   缺口不得产生 `xp_metrics_replay_overflow`；只有实际缓冲溢出丢弃最旧桶时才产生
   `xp_metrics_replay_overflow` 并据此标记受影响的 `partial`，主机宕机、未采样、capture gap 或
   scrape gap 仍按 Observation Gap 标记 `partial`。缓冲不是历史存储，
   不提供查询、复制或长期保留。Service Monitor capture-gap expected slots 只重发最近 90 分钟，
   更早的缺口以 `xp_service_monitor_capture_gap_truncated` 标记，避免历史时间戳超出 OOO 窗口。

7. **切换方式。** 两阶段切换，不迁移旧历史。Phase 1 扩展 exporter 和 BFF，Web 保持现状，旧
   History Repository 继续运行；Phase 1 配置 `XP_PROMETHEUS_QUERY_URL` 即显式切换保留的后端
   历史视图到 Prometheus，未配置时保留旧路径，切换后旧时间范围在 Prometheus 数据覆盖前不可查。
   节点级 unique IP 与 Resource Alert 的 admin 视图在 Phase 1 仍走本地路径，直到 Phase 2 才切换。
   Phase 2 切换并清理 Web、删除仓库代码、outbox、本地历史库、Raft
   历史字段和 ops 命令。旧历史文件停止读写但不自动删除，留给运维确认后清理。Phase 2 引入
   `history.prometheus-v1` 能力和 schema 升级；旧时间范围在切换后不可查。Phase 2 启动前必须备份
   一致的 `history.sqlite3`（含 `-wal`/`-shm`）和剩余本地历史文件，并确认 Prometheus 查询入口与
   retention；`history.sqlite3` 同时承载控制状态，备份必须停止全部 XP 写入或使用 SQLite 在线备份，
   恢复该备份会连同控制状态回到备份时间，因此回滚必须限定在停写窗口内或单独保留并恢复控制状态。
   回滚必须同时恢复这些备份和旧版 XP 二进制，旧二进制不能读取升级后的 schema。

## 备选

- **保留 History
  Repository**：完整性、签名复制和回填能力最强，但需要维护整套仓库、outbox、恢复和本地历史库，复杂度与
  资源成本不匹配可观测性历史的价值。
- **以 `remote_write` 为主路径**：需要 protobuf/snappy 和无界重试缓冲，不适合 128 MiB/no-swap
  节点，也会隐藏目标存活状态；ADR 0046 已拒绝。
- **纯 Prometheus pull、不设回放缓冲**：节点网络分区、XP 重启或 Prometheus
  短时不可达期间的数据直接丢失；与“主要风险是 XP 成员掉线”的判断不符。
- **把旧历史迁移到 Prometheus**：需要回填工具和旧 SQLite
  解析，切换复杂度高，收益只是保留旧时间范围。
- **为 per-IP/per-user/TCP subject
  明细保留本地历史**：会重新引入数据仓库和高基数/隐私问题，与简化目标冲突。

## 后果

- XP 删除最大的历史子系统之一，节点磁盘、内存、升级门禁和运维面显著缩小；历史视图的一等依赖转为
  Prometheus、retention 和查询可用性。
- 节点真正宕机的时间段永久缺失并标记 `partial`；节点仍在运行但抓取不可达时最多追回 60
  分钟。长窗口可查范围由 Prometheus retention 与 XP 的
  `XP_PROMETHEUS_QUERY_MAX_WINDOW_DAYS` 共同限制（默认 90 天，上限 730 天），XP 不再承诺两年留存。
- Endpoint Probe 和 Service Monitor 历史在删除 endpoint/monitor 后仍物理存在于 TSDB 直到
  retention，BFF 过滤只保证查询视图；不导出 user/IP 标签避免隐私残留。
- 告警评估、配额和封禁不依赖 Prometheus；Prometheus 故障只影响历史视图。
- 切换不可逆：Phase 2 后旧历史不可查，旧二进制不能读取新 schema；升级前必须先部署可用的
  Prometheus。recording rules 模板可选，仅用于 dashboard 或后续 BFF 使用；它们与原始数据共享
  同一 retention，不延长留存，也不降低 Phase 1 BFF 查询成本。

## 参考资料

- [ADR 0046](0046-bounded-metrics-publication.md)：有界指标发布、只读凭据与目标发现。
- [ADR 0009](0009-bounded-resource-monitoring-history.md)：有界资源监控历史。
- [metrics-publication SPEC](../specs/metrics-publication/SPEC.md)。
- [cluster-history-repositories SPEC](../specs/cluster-history-repositories/SPEC.md)。
- [resource-monitoring SPEC](../specs/resource-monitoring/SPEC.md)。
