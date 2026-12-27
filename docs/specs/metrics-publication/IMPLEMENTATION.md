# Implementation

## Current State

- `GET /api/metrics` 渲染本节点当前 Resource Sample 与节点级历史/状态指标族的 Prometheus text
  0.0.4，实现在 `src/metrics_publication.rs` 与 `src/metrics_publication/history.rs`；基础
  Resource Sample 只读进程内快照，Phase 1 历史指标可读有界 replay state 与本地历史只读缓存。
- `GET /api/metrics/endpoints` 与 `GET /api/metrics/monitors` 发布 Endpoint Probe 与 Service
  Monitor 的最新观测；`/api/metrics/targets` 向报告 `admin.metrics-scrape-history-v1` 的节点
  额外广告这两条路径，并为每条路径保留 `metrics_path` 标签。
- `GET /api/metrics/targets` 由 DesiredState Node、已注册 `api_base_url` 与
  `admin.metrics-scrape-v1` 能力上报推导 HTTP SD 目录，不做活体探测；同一节点 origin 多节点
  整批丢弃。
- scrape 凭据存放在 `XP_METRICS_SCRAPE_TOKEN_HASH`，由 `xp-ops metrics-token show|set`
  维护。未配置时所有 scrape 端点返回 404，`/api/capabilities` 与内部能力文档都不列出
  `admin.metrics-scrape-v1`，该节点也不会出现在任何目标目录里。
- `/api/metrics*` 跳过浏览器 CORS 中间件，凭据校验以 `SHA-256(token)` 摘要缓存 60 秒、
  容量 4 条；繁忙时 503 `metrics_auth_busy`，从不降级放行。
- `build_router_with_mesh_telemetry` 返回 `(Router, ResourceMonitorHandle)`，使路由测试能用
  同一实例先发布已知样本再断言响应体；`build_router` 与其他生产调用点只取第一项。
- `mount` 标签上限 128 字节原文：更长路径截断并追加路径摘要，转义后渲染值不超过 265
  字节，因此响应体不随配置的 data directory 增长；资源渲染部分冻结上界是 13824 字节；追加 `xp_public_*` 状态卡片指标后总响应上界是 46592 字节。
- 三种部署形态的端点可达性由 CI 常驻门禁覆盖（见 M4），三者共用
  `.github/scripts/metrics_endpoint_gate.sh`。
- 现有 Resource Monitoring 的采样、Rollup、`/api/admin` 快照与 History 投递不受影响。

## Recorded Delivery State

- Status: in progress
- Created: 2026-12-15
- Last: 2026-12-17

## 实现里程碑（Milestones / Delivery checklist）

- [x] M1: `/api/metrics` 渲染器与指标族单元测试（缺测省略、capability 映射、转义、族顺序、
      序列上限与随 mount 路径增长的 body 规模）
- [x] M2: scrape 凭据校验、摘要缓存与 404/401/503 错误语义（含 admin token 一律 401 的路由测试）
- [x] M3: `/api/metrics/targets` 目标目录、能力上报与地址去重
- [x] M4: 三种部署形态的端点可达性与 128 MiB/no-swap `resource-evidence` 门禁已执行。
      形态门禁常驻 CI：容器形态在 `docker-smoke` 启动官方镜像，systemd 形态在 `rust` 作业里用
      transient 服务单元（`EnvironmentFile=-/etc/xp/xp.env`）拉起 `/usr/local/bin/xp`，
      OpenRC 形态在 `debian:trixie` 里以 `supervise-daemon` 拉起挂载的
      `docs/ops/openrc/xp-wrapper`（Ubuntu 归档没有 openrc 包，bookworm 的 glibc 又低于
      runner 构建基线）；
      三者对同一组断言取 200/401、无浏览器 CORS、
      `Cache-Control: no-store`、响应体 ≤ 46592 字节、目标目录为 JSON 数组。
      资源门禁以 `workflow_dispatch` 绑定该 commit 的 SHA 运行。
      已知边界：门禁跑的是包含本模块的同一 XP 二进制，但抓取负载本身尚未纳入 attestation
      的工作负载集，因此它证明的是进程在 128 MiB/no-swap 下可用，不是抓取期间的内存峰值。
