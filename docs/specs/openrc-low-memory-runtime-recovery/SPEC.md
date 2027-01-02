# OpenRC low-memory runtime recovery

## Related ADRs

None

## 背景 / 问题陈述

Alpine/OpenRC 节点可能运行在 `256MB` 且无 swap 的小容量服务器上。`xp + xray + cloudflared` 在资源抖动时容易出现短探活误判、重复 `rc-service restart`、`supervise-daemon` 残留多实例，最终导致 `xp` HTTP 端口能接 TCP 但不返回响应。

本规格承接既有 Xray 与 cloudflared 运行时自愈工作，并把小内存节点作为产品默认兼容目标。

## 目标 / 非目标

### Goals

- 在 `256MB` 无 swap OpenRC 节点上，xray 首次确认 down 后仍能在 `30-60s` 内触发自动恢复。
- 连续恢复失败时使用指数退避，避免固定频率 restart storm。
- cloudflared 默认可监控，但默认不由 `xp` 主动 restart，避免 Tunnel 层重复拉起。
- `/api/health` 保持向后兼容，并追加 restart/backoff 与 cloudflared 状态信息。

### Non-goals

- 不改变 `/api/health` 始终返回 HTTP 200 的存活语义。
- 不引入完整 metrics/alerting 系统。
- 不直接修改任何线上节点配置；线上 rollout 由运维步骤单独执行。
- 不让自动恢复永久硬熔断；持续失败只退避。

## 行为规格

- xray 探活默认值调整为 `XP_XRAY_HEALTH_INTERVAL_SECS=5`、`XP_XRAY_HEALTH_FAILS_BEFORE_DOWN=4`，默认 down 判定约 `20s`，首轮 restart 在下一个 supervisor tick 内触发。
- xray restart timeout 默认 `20s`，避免 OpenRC 小机上 `rc-service restart` 在 5 秒内未完整收尾时被过早判失败。
- restart 退避以 `XP_XRAY_RESTART_COOLDOWN_SECS` / `XP_CLOUDFLARED_RESTART_COOLDOWN_SECS` 为初始间隔，连续 down 时按指数增长并封顶 `300s`；探活恢复 up 后重置退避。
- OpenRC restart 前后审计同服务 `supervise-daemon` 与精确可执行路径匹配的 worker 进程；发现重复实例时记录 warning，并只在 pidfile 能确认 active supervisor 时自动清理其他 `supervise-daemon <service>` PID；标准 host-managed 安装通过 `xp-openrc-kill-supervisor` helper 清理 root-owned supervisor 残留，避免授予 `xp` 任意 root kill 权限。
- Host-managed `xp-ops upgrade` 在受管 runtime activation 前必须确认 `xp` 已停止。OpenRC 必须
  连续两次报告精确的 `status: stopped`；`stopping`、`starting`、crashed 和不可识别状态都不是
  终态。受管 OpenRC runtime restart 固定为 `stop -> stopped -> start -> started`，仅在 Xray 与
  cloudflared 都达到 ready 后恢复 `xp`，以防 XP 自愈器与升级器并发操作同一个 OpenRC service。
  回滚遵循同一顺序；若旧 runtime pair 无法重新确认 ready，则仅恢复 XP 二进制并保持 XP 停止，交由
  操作员显式恢复。
  本地状态迁移完成后若旧 `xp` 早于 `min_rollback_version`，local-state rollback gate 跳过 runtime 回滚，
  保留目标二进制与事务备份并停止 `xp`，同样交由操作员显式恢复。
- cloudflared 新增 monitor-only 语义：`XP_CLOUDFLARED_MONITOR_MODE` 控制状态探测，`XP_CLOUDFLARED_RESTART_MODE` 仅控制是否主动 restart；旧部署只设置 restart mode 时继续按该 mode 监控，保持向后兼容；显式 `XP_CLOUDFLARED_MONITOR_MODE=none` 优先表示关闭监控。
- host-managed env backfill 默认写入 cloudflared monitor mode 为当前 init system，restart mode 为 `none`。
- Raft WAL 持久化在原有日志锁内借用 entries，并将序列化缓冲区直接转交阻塞写线程，避免深拷贝完整日志及重复复制 JSON。此行为同样覆盖 systemd 与 Docker/Compose，保持既有 JSON 格式、原子替换和失败传播。

## 验收标准

- `GET /api/health` 继续包含 `status: "ok"` 与既有 `xray.*` 字段。
- `xray` 和 `cloudflared` health 均暴露 restart attempts、last restart、next restart、backoff 和 automatic restart enabled 状态。
- xray 连续失败后首轮 restart 不等待退避间隔；后续 restart 间隔按指数退避。
- OpenRC 进程审计只按当前服务的 `supervise-daemon <service>` 执行自动清理；找不到 active supervisor pidfile 时只告警不清理；worker 进程仅告警，避免误伤使用同一可执行路径的 operator-managed 实例。
- OpenRC 升级测试模拟 XP 仍运行时 runtime restart 被拒绝，
  并验证 `xp restart -> xp stop -> xray/cloudflared restart -> xp start` 的有序交接。
- 旧 `XP_CLOUDFLARED_RESTART_MODE=openrc|systemd` 配置在缺少 `XP_CLOUDFLARED_MONITOR_MODE` 时仍保持 cloudflared 监控。
- 旧 `XP_CLOUDFLARED_RESTART_MODE=none` 配置在缺少 `XP_CLOUDFLARED_MONITOR_MODE` 时保持 opt-out，不由 env backfill 自动打开监控。
- cloudflared monitor-only 模式可报告 down，但不会调用 restarter。
- 单元测试覆盖默认值、退避、monitor-only 与 health contract。

## 文档更新

- `docs/desgin/api.md`
- `docs/ops/README.md`
- `docs/ops/openrc/xp`

## 里程碑

- [x] M1: 低内存默认值与 monitor-only 配置口径
- [x] M2: xray/cloudflared 指数退避 restart 状态机
- [x] M3: `/api/health` 兼容扩展与文档同步
