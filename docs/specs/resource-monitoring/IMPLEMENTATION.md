# Resource Monitoring implementation

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout
> 相关事实。

## 当前状态

首版节点级资源监控已接入 XP runtime、admin/internal API 和 Web。采样器以 15 秒 Skip
节拍运行，保留 240 个内存样本，并在 `${XP_DATA_DIR}/resource_metrics.sqlite3` 中以 WAL
保存分钟 Rollup、policy、告警状态和 capture gap。
host-managed 节点读取宿主机 `/proc`/statvfs；容器节点读取 cgroup v2 的 CPU 与 memory
limit/current，不能把宿主机内存总量伪装成容器值。旧节点通过 additive
`admin.resource-monitoring` capability 继续工作并显示 `unsupported`。

## 已冻结的合同

- Resource Domain、指标集合、采样频率、容量护栏、policy、API 和 UI
  均由 `./SPEC.md` 与 `./contracts/api.md` 定义。

## 已覆盖的实现面

- 固定 Resource Domain、四个运行角色（`xp`、当前 ingress role、`cloudflared`、`canary`）、字段级
  capability/reason code、Linux `/proc`/cgroup/statvfs reader。ingress role 由本地
  `/etc/xp/runtime.json` 选择：`xray` 读取 Xray unit，`xp-proxy` 读取 `xp-proxy.service`/`xp-proxy`，两者互斥；
  官方单镜像容器始终只上报 `xray`。旧 consumer 未携带 `role_set=ingress-runtime-v1` 时返回 legacy 四角色形状。
  XP 读取自身；systemd 读取固定 unit cgroup，OpenRC 读取固定 supervisor PID 文件的直接子进程，官方单镜像容器
  读取入口写入并以启动时间校验的私有身份文件。canary 是 XP 进程内任务，启用时显式返回
  `runtime_not_separable`，不复制 XP 指标。
- 15 秒单调 Skip 采样、240 点内存环、分钟 Rollup（min/mean/max/last、expected/captured）
  和 counter reset 饱和处理。
- 独立 WAL Resource Store，分钟留存上限、policy revision、资源告警状态和 bounded capture
  gap。新库启用 `auto_vacuum = INCREMENTAL`，配置 `wal_autocheckpoint = 256`、
  `journal_size_limit = 1 MiB` 与 64 页有界增量 vacuum。`ResourceStore::open` 不执行阻塞式
  `VACUUM`；`ResourceMonitorHandle` 使用 `tokio::sync::Mutex`，`sample_once` 在
  `spawn_blocking` 中落盘并仅在满足空间守卫时执行一次性 `NONE -> INCREMENTAL` 切换。
  周期性维护仅执行 64 页有界增量回收。
- policy 写入通过 `SetResourcePolicy` Raft state-machine command 完成 revision CAS；节点和固定
  role override 先做字段级校验，再由本地 evaluator 合并，SQLite 只保留可用缓存。
- 本地 Resource Store 是 1,440 条/64 MiB 的有界缓冲；满时按 bucket 删除最旧记录并记录
  `history_buffer_stats` 丢弃统计，继续采集；丢弃不是 capture gap。
- XP `pss_bytes` 由本地 evaluator 使用固定 28 MiB warning、32 MiB critical 与 1 分钟
  streak 生成既有 Resource Alert transition；它不写入 Resource Policy，也不负责重启进程。
- admin/internal current、recent、history、policy 与 history-buffers 路由；签名 Mesh fan-out 的
  partial/unreachable 返回；history 查询从本地 24 小时缓冲返回；admin.alerts 资源告警扩展。
- 集群总览和 Node Details Resources Tab，current 15 秒轮询、history 30 秒轮询，以及
  unsupported/partial/缓冲压力状态。Resources Tab 始终显示四个固定 Domain 图；四个角色卡可展开其固定
  五图详情（CPU、RSS/PSS、读/写、FD、线程），一次只查询一个角色；底层仍固定查询七项单指标历史。
- structured Node Details resource failure diagnostics for XP API, peer transport, peer protocol,
  circuit breaker, verified remote-node errors, browser offline state, and unknown fallback.
  Circuit-open replies return bounded `Retry-After`; current and per-series history polling pauses
  after error and resumes only after a successful refetch. A current snapshot is retained only for
  the page session, with observed time, last successful read time, and stale age kept distinct.
- systemd/OpenRC/Docker 共用完整 `XP_DATA_DIR`，升级路径必须保留
  `resource_metrics.sqlite3`。
- `xp_proxy` metric key 保存在本地 Resource Store；含 `xp_proxy` role override 的 policy 写入使用
  `admin.resource-monitoring.xp-proxy-role-v1` voter 能力闸门，旧 voter 未升级前返回
  `coordinated_upgrade_required`。
- History Repository 与 source delivery journal 已按 ADR 0062 移除；不再存在容量预检、投递队列、
  ACK 或 delivery capture suspension；真实采集失败仍保留 `capture_state=suspended` 与
  `resource_capture_suspended` 告警。

## 后续收敛面

1. 增加三种升级 fixture、Playwright 和 shared-testbox 性能基线，并把 Storybook 截图证据
   持久化到本主题的 assets 目录。

## Remaining gaps

- 当固定 systemd/OpenRC/container 身份不可读取、PID 已替换或权限不足时，Xray/cloudflared 的字段保持
  `unsupported`；没有新增 PID 枚举或提权路径。canary 始终不伪装为独立进程，启用时以
  `runtime_not_separable` 降级。
- 本地 history 已实现 24 小时 minute/15-minute/hour 查询、缓冲满丢弃最旧与 gap 质量。
- 首版不拥有读取受限 PSS/I/O 的 root 权限；这些字段必须通过 capability 降级。
