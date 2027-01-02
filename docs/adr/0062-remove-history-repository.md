# ADR 0062：移除 History Repository，保留本地历史窗口与 Prometheus 指标

## 状态

Accepted（2027-01-01）。本决定替代
`docs/specs/cluster-history-repositories/SPEC.md` 的长期仓库模型。

## 背景

线上 `srv-101` 的 `history.sqlite3` 已达 9.31 GiB，整个 XP 数据目录 9.62 GiB，超过每节点
1 GiB 的软预算近一个数量级；其他可达节点的 `history.sqlite3` 为 87–128 MiB。History
Repository 以一张通用 `repository_history_records` 表保存全集群签名历史，3 天分钟级、90 天
五分钟级、最长 2 年小时级，并叠加 8 个二级索引；payload 3.3 GB 被放大到 9.31 GiB。其中
`ip_usage.v1` 因 retention identifier 含时间戳而无法合并（2,083,203 行、1.38 GiB
payload），而 `runtime.v1`、`traffic.v1`、`path_health.v1`、`connections.v1`、
`ip_usage.v1` 在 3 天后只剩哈希摘要且没有功能级查询消费者；真正保留分析语义的只有
`resource_metrics.v1`、`service_monitor_observation.v1` 和 `node_tcp_connections.v1`。
当前 `/api/metrics` 只发布资源当前快照，Prometheus 不是事件、删除语义或通用历史仓库。

## 决定

1. **彻底移除 History Repository 全链路**：删除仓库成员/生命周期与 Raft 状态、source
   delivery journal、同步/backfill/repair 协议、`history.sqlite3` 副本、恢复 CLI/API、Web
   仓库状态页及全部 9 个历史 stream；不保留 dormant 代码或旧 API 兼容层。
2. **保留本地历史窗口**：resource 本地保留 24 小时分钟 rollup，UI 默认范围改为 24 小时；
   TCP 本地保留 7 天 1m raw/5m rollup 与 90 天 daily，30 天/90 天对可达节点从本地读取（远端经既有签名
   mesh/internal 路径），离线节点不提供历史；uptime 本地保留 24 小时历史，多观察者当前状态
   通过新增的签名 mesh internal endpoint 向 observer 节点拉取最新观测，不可达时返回
   `partial` 与 `unreachable_node_ids`；traffic、IP usage、runtime 的现有 JSON 窗口不变。
3. **本地历史缓冲区取代投递队列**：uptime/resource/TCP 不再有 history-delivery 队列驱动的
   `enqueued`/`delivered`/ACK 或 delivery capture suspension 语义；uptime 不再有 capture
   suspension，resource 的真实采集失败仍保留 `capture_state=suspended` 与
   `resource_capture_suspended` 告警；改为按时间窗口裁剪的本地历史缓冲区；达到容量上限时
   按 store 删除最旧记录并继续采集。丢弃不生成 capture gap；uptime/TCP 查询按
   实际 coverage 标 `partial`，resource 查询按真实 capture gap 标 `partial`；gap 只表示真实
   采集失败。默认上限为 uptime 100,000 条/64
   MiB、resource 64 MiB、TCP 64 MiB，实现前可按当前窗口实测微调。
4. **保留并扩展可观测性**：Prometheus `/api/metrics` 只增加固定、无高基数标签的本地缓冲
   指标族（entries/bytes/capacity/dropped_oldest/last_drop；`store` 取 `uptime`、
   `resource`、`tcp`），不新增 uptime/TCP/traffic 业务历史指标；新增
   `GET /api/admin/history-buffers` 及内部 fan-out endpoint 返回各可达节点缓冲状态与不可达
   节点；Web 不新增页面，只在 Service Monitor 详情页既有状态区域显示当前缓冲占用压力与
   partial 状态，累计丢弃通过 `/api/admin/history-buffers` 与 `/api/metrics` 暴露。
5. **Prometheus 边界与 1 GiB 软指标**：现有 `/api/metrics` 资源快照指标保持不变；
   Prometheus 作为外部监控，不回接 XP UI。`srv-101` 的预算按 XP 数据目录加同机 Prometheus
   合计，Prometheus `--storage.tsdb.retention.size` 调整到约 600 MiB；其他节点只计算 XP 数据
   目录。1 GiB 仅作为设计与验收软指标，增加只读容量告警；不新增硬配额，也不在各 store 有界
   缓冲驱逐最旧记录之外自动删除历史数据。
6. **单向破坏性升级与清理**：作为 one-way 破坏性大版本处理，要求维护窗口内整集群升级，
   禁止混合版本与降级；旧仓库 API 返回 404，旧 Web/CLI 仓库命令移除。新版本启动时迁移或
   忽略旧仓库 Raft 状态；升级后逐节点执行本地签名 `xp-ops` 清理命令（默认预览，
   `--apply --yes` 执行），校验本地状态迁移已完成且无进行中的迁移后删除 `history.sqlite3*`，
   不保留备份。迁移记录完成版本为 `local_storage_meta_text.min_rollback_version`；迁移完成后
   升级回滚不得恢复早于该版本的 `xp`，并保留事务备份直至人工恢复。

## 备选方案

- **保留最小 History Repository**：即使只留必要 stream，1 GiB/节点下仍需要 16–18 倍缩减，
  且继续维护同步/签名/删除/恢复链路，不采纳。
- **把全部历史迁到 Prometheus**：Prometheus 无法承载事件日志、删除语义、gap/coverage、按
  用户/IP/端点明细和高基数标签，且现有保留策略为 30 天/5 GB，不采纳。
- **建设按域建表的分析型数据仓库**：会引入新的 ETL、schema 迁移、存储和查询系统，超出
  1 GiB/节点与当前范围，不采纳。

## 后果

- `srv-101` 清理后 XP 数据目录约 0.31 GiB，加 Prometheus 约 0.74 GiB；其他可达节点低于
  1 GiB。
- 失去离线节点的历史、resource 24 小时以上历史、uptime 24 小时以上历史以及仓库级
  completeness/backfill/repair 语义；相关 specs、`AGENTS.md`、`docs/ops/README.md` 与
  `GLOSSARY.md` 在实现时同步更新。
