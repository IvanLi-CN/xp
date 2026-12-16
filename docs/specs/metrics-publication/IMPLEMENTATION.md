# Implementation

## Current State

- `GET /api/metrics` 渲染本节点当前 Resource Sample 的 Prometheus text 0.0.4，实现在
  `src/metrics_publication.rs`；只读进程内快照，不触发 SQLite、Rollup、History 或 Mesh。
- `GET /api/metrics/targets` 由 DesiredState Node、已注册 `api_base_url` 与
  `admin.metrics-scrape-v1` 能力上报推导 HTTP SD 目录，不做活体探测；同一地址多节点整批丢弃。
- scrape 凭据存放在 `XP_METRICS_SCRAPE_TOKEN_HASH`，由 `xp-ops metrics-token show|set`
  维护。未配置时两个端点返回 404，`/api/capabilities` 与内部能力文档都不列出
  `admin.metrics-scrape-v1`，该节点也不会出现在任何目标目录里。
- `/api/metrics*` 跳过浏览器 CORS 中间件，凭据校验以 `SHA-256(token)` 摘要缓存 60 秒、
  容量 4 条；繁忙时 503 `metrics_auth_busy`，从不降级放行。
- `build_router_with_mesh_telemetry` 返回 `(Router, ResourceMonitorHandle)`，使路由测试能用
  同一实例先发布已知样本再断言响应体；`build_router` 与其他生产调用点只取第一项。
- 现有 Resource Monitoring 的采样、Rollup、`/api/admin` 快照与 History 投递不受影响。
- 现有 Resource Monitoring 的采样、Rollup、`/api/admin` 快照与 History 投递不受影响。

## Recorded Delivery State

- Status: in progress
- Created: 2026-12-15
- Last: 2026-12-15

## 实现里程碑（Milestones / Delivery checklist）

- [x] M1: `/api/metrics` 渲染器与指标族单元测试（缺测省略、capability 映射、转义、族顺序、
      序列上限与随 mount 路径增长的 body 规模）
- [x] M2: scrape 凭据校验、摘要缓存与 404/401/503 错误语义（含 admin token 一律 401 的路由测试）
- [x] M3: `/api/metrics/targets` 目标目录、能力上报与地址去重
- [ ] M4: 三种部署形态的端点可达性与 128 MiB/no-swap `resource-evidence` 门禁尚未执行。
      `xp-ops metrics-token`、接入文档与 `assets/` 的 `prometheus.yml`、dashboard 已就位。
