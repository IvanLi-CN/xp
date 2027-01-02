# Service Monitor API and stream contract

所有 HTTP API 都在 admin token 保护的 `/api/admin` 管理面。本文描述当前
wire contract；所有时间字段均为 UTC Unix seconds，延迟为整数毫秒。

## Common rules

- Monitor 与 ad-hoc run ID 使用 ULID。
- `PATCH` body 和 `DELETE` query 都必须提供 `expected_revision`。
- Monitor 写入沿用现有 Leader/follower 转发语义。Draft Cluster Test 的
  browser-facing create/status 请求始终保持同源：follower 在认证后通过签名内部
  请求转发给协调 Leader，不能对浏览器返回跨 origin redirect。冲突响应使用稳定
  `revision_conflict` code。
- 错误 shape 为 `{"error":{"code":string,"message":string,"details":object}}`；
  客户端只能根据 `code` 分支。
- HTTP 执行固定使用 5 秒连接超时、10 秒总超时；这些不是 API 可配置字段。

## Monitor definition

`target` 是带 `kind` 的 internally-tagged object，不是按方法名嵌套的对象：

```json
{
  "monitor_id": "01J...",
  "name": "api.example.com",
  "target": {
    "kind": "https",
    "url": "https://api.example.com/health",
    "method": "get",
    "accepted_statuses": [{ "start": 200, "end": 399 }],
    "body_contains": "ok"
  },
  "interval_seconds": 60,
  "observer_policy": { "mode": "exclude", "node_ids": [] },
  "lifecycle": "active",
  "revision": 3,
  "revision_effective_at_unix_seconds": 1785278460
}
```

- `kind` 为 `http`、`https`、`ping` 或 `tcping`。
- HTTP/HTTPS 允许 `method` 为 `get` 或 `head`；`body_contains` 仅在 GET
  时有意义，最多 256 bytes。
- PING target 为 `{ "kind": "ping", "host": "example.com" }`。
- TCPING target 为
  `{ "kind": "tcping", "host": "example.com", "port": 443 }`。
- `observer_policy.mode=exclude` 且 `node_ids=[]` 表示全部当前 Observer Node；
  非空 exclude 排除指定 ID，`include` 是显式非空白名单。旧服务端的
  `observer_node_ids` 只作为兼容读取形状，不再由新客户端发送。

## REST routes

- `GET /api/admin/monitors?lifecycle=<state>&kind=<kind>`：返回
  `{ "items": [ServiceMonitorSummary] }`。每个摘要包含定义、`status`、
  `stale`、history `quality` 以及 `recent_6h`。`status`、`stale` 与 `quality`
  与 `GET /api/admin/monitors/:id/status` 使用同一份合并观测；`status` 与
  `quality` 还共享最新完整 Slot 判定，`stale` 只由合并后的最新观测时间计算，
  不得用本节点局部探测结果代替集群状态。多观察者状态经签名 mesh internal endpoint
  拉取 observer 本地观测；任一 observer 不可达时 `quality` 为 `partial`，并在详情
  响应返回 `partial=true` 与 `unreachable_node_ids`。`quality` 在仅本节点观测时为
  `local_only`；多 observer 且最新 Slot 不完整时降为 `partial`；全部 observer 可达且
  Slot 完整时为 `complete`。`recent_6h` 含
  availability、coverage、expected/executed、latest observation metadata 和
  72 个五分钟状态槽；它只汇总本节点最近六小时的 scheduled Observation，
  必须按局部观测解释。
- `POST /api/admin/monitors`：接受 name、target、可选 `interval_seconds`
  和 `observer_policy`；创建 revision 1 并返回完整定义。
- `GET /api/admin/monitors/:id`：返回完整定义。
- `PATCH /api/admin/monitors/:id`：接受 `expected_revision` 及需替换字段，
  创建下一个 revision；仅 lifecycle 的变更也在下一个 UTC Slot 生效。
- `DELETE /api/admin/monitors/:id?expected_revision=<revision>`：写入
  `deleted` lifecycle，不执行 history purge，成功为 `204`。
- `POST /api/admin/monitors/:id/run`：创建 ad-hoc run，返回
  `202 { "run_id": "01J...", "state": "queued" }`。
- `GET /api/admin/monitor-runs/:run_id`：返回 queued、running、succeeded、
  failed 或 rejected；完成后含 Observation 或拒绝原因。
- `GET /api/admin/monitors/:id/status`：返回聚合状态、freshness、quality、`partial`、
  `unreachable_node_ids` 与 Observer 状态。`partial` 与 `unreachable_node_ids` 只表示 observer
  不可达；仅最新 Slot 不完整时只将 `quality` 降为 `partial`。兼容旧 Web 的 `capture` 字段
  固定返回 `{suspended:false,pending_observations:0,pending_bytes:0}`，rollup 的 `suspended`
  固定为 0。`icmp_supported` 只在本机已自检时出现；
  远端未知时省略，客户端必须显示 `unknown` 而非 `unsupported`。
- `GET /api/admin/monitors/:id/history`：返回本地观测聚合后的历史窗口与 `quality`，不触发
  observer fan-out。`quality` 初始为 `local_only`，在 `truncated`、缺少 expected 快照、
  存在 `gaps` 或活跃 monitor 的本地计划覆盖不足（包括缓冲淘汰最旧观测）时降为 `partial`，
  不因 `from` 早于 24 小时降级。支持 `from`、`to`、`resolution`、`limit`；
  `observer_id` 仅接受本节点 ID，其他值返回 `invalid_request`；resolution 为
  `auto`、`1m`、`5m` 或 `1h`，limit 被限制为 1 至 1,500。
- `POST /api/admin/monitor-draft-tests`：接受 target 与 observer_policy，返回
  `202` 的 Draft Cluster Test。请求可带 `Idempotency-Key`；同一管理员、同一表单
  快照的重试返回同一个 run。创建即冻结 observer set，不创建 Monitor 或 Observation。
  follower 无法联系 Leader 时返回 `503 leader_unavailable`，不创建 run。
- `GET /api/admin/monitor-draft-tests/:run_id`：返回临时 run 及逐 Observer 状态；
  run 超过 15 分钟、协调节点已变化或无法恢复时返回 `200` 的 `interrupted` run，
  而不是伪造失败 Observation。浏览器始终从其当前 origin 读取；follower 必须在服务端
  转发到 coordinator，不能要求浏览器发现或访问 leader origin。

Draft Test status has two JSON shapes. A live result includes `target`, the frozen
`observer_policy`, `observer_node_ids`, `coordinator_node_id`, timestamps and the
per-observer `observers` array. An unavailable or expired result is deliberately
minimal and includes only `run_id`, `coordinator_node_id`, `state: "interrupted"`,
`interrupted_at_unix_seconds` and `reason`; it never fabricates target or observer data.
The forwarding-only routes `POST /api/admin/_internal/monitor-draft-tests` and
`GET /api/admin/_internal/monitor-draft-tests/:run_id` accept only signed Mesh-v2
member requests. Their create body contains the request, caller token fingerprint,
the SHA-256 idempotency-key hash (when supplied), and the canonical snapshot hash;
the bearer token and raw idempotency key are never forwarded. Ingress and coordinator
logs include only request ID, node IDs, run ID and a bounded forward outcome; they do
not include credentials, raw keys, target bodies or response bodies.

history response 包含 `quality`（`complete`、`partial`、`local_only`）、
`coverage_percent`、`watermark_unix_seconds`、`gaps`、`skew_seconds`、
`freshness_seconds` 与 `truncated`。scheduled rollup 排除 `ad_hoc: true`
的 Observation。

## Structured errors

- `observation_budget_exceeded`
- `revision_conflict`
- `monitor_deleted`
- `run_rate_limited`
- `draft_test_rate_limited`
- `idempotency_conflict`
- `leader_unavailable`
- `not_found`
- `invalid_request`
- `internal_error`

执行失败是 Observation 的 `error` 枚举而非 route error，包含 `dns`、
`target_blocked`、`connect_timeout`、`total_timeout`、`tls`、`http_status`、
`body_mismatch`、`redirect_blocked`、`icmp_unsupported`、`icmp_timeout` 和
`tcp_connect`。

## Signed local observation fan-out

- `GET /api/admin/_internal/monitors/:monitor_id/observations/local?start=&end=`
  只接受签名 Mesh-v2 成员请求，返回该节点 `uptime.sqlite3` 中指定 monitor 与时间窗口的
  Observation；不返回响应 body、headers 或 credential。
- 协调节点按 Monitor 的 observer policy 向可达 observer 节点拉取当前状态窗口；不可达节点
  不阻塞其他 observer，响应以 `partial=true` 与 `unreachable_node_ids` 报告。
- 本地观测缓冲为 24 小时、100,000 条或 64 MiB；满时删除最旧观测并继续采集，丢弃不是
  capture gap，查询按 coverage 标 `partial`。

## Capability

- `admin.service-monitors` 表示管理 API 可用。
- `admin.service-monitor-http-v1` 与 `admin.service-monitor-tcp-v1` 表示
  HTTP/HTTPS 与 TCPING runtime 可用。
- `admin.service-monitor-icmp-v1` 仅在本机 Linux ICMP datagram/raw
  capability self-test 成功时出现。
- `admin.service-monitor-observer-policy-v1` 表示服务端理解 observer_policy；
  `admin.service-monitor-draft-tests-v1` 表示异步 Draft Cluster Test 可用。旧服务端
  仅允许新客户端发送空 exclude（映射 legacy null）或 include ID 数组。
- `admin.service-monitor-draft-tests-same-origin-v1` 表示 follower 可以为
  Draft Cluster Test 提供同源的 create/status forwarding。新 Web 只有在此 capability
  存在时启用 Draft Cluster Test；Monitor 创建不受影响。
