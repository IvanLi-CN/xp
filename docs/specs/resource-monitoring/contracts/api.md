# Resource Monitoring API and stream contract

所有 external Resource Monitoring API 都在 admin token 保护的 `/api/admin` 管理面下。写请求沿用 Leader/follower
转发与 revision conflict 语义；internal local API 只接受现有内部签名。

## Common values

- 时间使用 UTC RFC 3339；history bucket 使用 `bucket_start_unix_seconds`。
- bytes、计数、毫秒与采样数量是非负整数；百分比为 `0` 到 `100` 的数值，表示相对于该 Resource Domain 可用 CPU 容量的利用率。
- `capability` 为 `supported`、`partial` 或 `unsupported`。`unsupported` 不带 `value`，并带稳定
  `reason_code`；`partial` 表示至少一个相关 measurement 缺失，但已返回可读值。
- `capture_state` 为 `active` 或 `suspended`。它描述长期历史，不表示节点健康或资源为零。
- `resource_domain` 为 `host` 或 `cgroup`。`host` 仅用于 host-managed 节点；官方单镜像容器节点只能返回 `cgroup`。

## Current snapshot

`ResourceSnapshot` 包含：

```json
{
  "node_id": "node-a",
  "observed_at": "2026-09-01T00:00:00Z",
  "resource_domain": "host",
  "capture_state": "active",
  "capability": "partial",
  "domain": {
    "cpu_busy_percent": { "capability": "supported", "value": 23.4 },
    "cpu_iowait_percent": { "capability": "supported", "value": 1.2 },
    "memory_available_bytes": { "capability": "supported", "value": 1610612736 },
    "root_filesystem": {
      "capability": "supported",
      "available_bytes": 34359738368,
      "used_percent": 42.0,
      "available_inodes": 1200000
    }
  },
  "runtimes": [
    {
      "role": "xray",
      "state": "managed",
      "capability": "partial",
      "metrics": {
        "cpu_percent": { "capability": "supported", "value": 8.3 },
        "rss_bytes": { "capability": "supported", "value": 12582912 },
        "pss_bytes": {
          "capability": "unsupported",
          "reason_code": "proc_permission_denied"
        }
      }
    }
  ]
}
```

- `domain` 固定包含 CPU、load、memory、Swap、root/`XP_DATA_DIR` filesystem 与可归属 I/O 的 measurement；同一
  filesystem 只出现一次。
- `runtimes[].role` 仅为 `xp`、`xray`、`xp_proxy`、`cloudflared` 或 `canary`，其中 `xray` 与 `xp_proxy` 是互斥的
  ingress role；同一 snapshot 不得同时出现。`state` 为 `managed` 或 `not_managed`；后者不同于 capability
  `unsupported`。官方单镜像容器节点始终只上报 `xray`。
- 每个 runtime 的固定 measurement 是 CPU、RSS、PSS、read rate、write rate、FD count 与 thread count。不得出现
  PID、command line、任意 process name 或动态 label。

## Admin routes

- `GET /api/admin/nodes/resources`
  - 返回 `{ items, partial, unreachable_nodes }`。
  - `items` 是每个可达节点的 `ResourceSnapshot` 摘要，不包含近期 raw series。
  - query：可选 `role_set=ingress-runtime-v1`。未携带时返回 legacy 四角色形状；携带时 xp-proxy 节点返回
    `xp_proxy` ingress role。资源监控不支持的节点仍返回 legacy 角色集合，因为没有可采样的 ingress role。
    旧 Web 不携带该参数。
- `GET /api/admin/nodes/:node_id/resources`
  - 返回一个完整 current `ResourceSnapshot`。
  - query：同上，`role_set=ingress-runtime-v1` 是显式 opt-in。
- `GET /api/admin/nodes/:node_id/resources/recent`
  - query：`metric=<name>`、可选 `role=<role?>` 与可选 `role_set=ingress-runtime-v1`。
  - `role_set` 只影响 runtime series；未携带时保持 legacy 角色集合，携带时 xp-proxy 节点可查询
    `xp_proxy` series。
  - 返回一个指定 measurement 的最多 240 个 15 秒点。`role` 只用于 runtime measurement；每次请求只能返回一个 series，以保持响应有界。
- `GET /api/admin/nodes/:node_id/resources/history`
  - query：`metric=<name>`、可选 `role=<role?>`、`from=<unix>`、`to=<unix>`。
  - query：`resolution=auto|1m|15m|1h` 与 `limit=<1..1500>`。
  - 从最完整健康的 ready History Repository 返回一个语义 Rollup series，并携带 `quality`、coverage、watermark、gaps、
    freshness 与 `truncated`。
  - 没有 ready Repository 时可返回本地 24 小时 minute 数据并标记 `local_only`；超出本地窗口不得伪造 history。
- `GET /api/admin/resource-monitoring/policy`
  - 返回 revisioned cluster default 及显式 node/role overrides。
- `PUT /api/admin/resource-monitoring/policy`
  - 接受完整 policy 与 `expected_revision`，成功时创建下一个 revision。
  - policy 可选 `node_overrides`（按 node id）和 `role_overrides`（固定 `xp`、`xray`、`xp_proxy`、
    `cloudflared`、`canary`）；override 只覆盖提供的字段，缺省字段继承 cluster default。
  - 含 `xp_proxy` override 的写入要求所有 voter 暴露 `admin.resource-monitoring.xp-proxy-role-v1`；否则返回
    `coordinated_upgrade_required`。
  - 阈值必须有合法范围和非零持续时间；无效输入返回 `invalid_request`。

## Internal routes

- `GET /api/admin/_internal/nodes/resources/local`
  - 返回本节点 current `ResourceSnapshot`。query 接受与 external current 相同的 `role_set`；默认 legacy 形状。
- `GET /api/admin/_internal/nodes/resources/local/recent`
  - query：`metric=<name>`、可选 `role=<role?>` 与可选 `role_set=ingress-runtime-v1`。
  - 返回本节点的一个 bounded recent series；`role_set` 语义与 external recent 相同。

外部聚合只能调用这两个 internal route；它不能读取另一个节点的 Resource Store 文件。

## History stream

- schema ID 为 `resource_metrics.v1`，stream 为 `resource_metrics-v1`。
- identity 是 `(source_node_id, source_epoch, stream, sequence)`；subject 是资源所属 node。
- payload 的 `kind` 为 `rollup` 或 `capture_gap`。`rollup` 包含固定 Resource Domain、固定 role、bucket、
  expected/captured sample count、数值 aggregates 与 field capability。 `capture_gap` 只含连续的已知 minute
  范围和原因。
- 紧凑 payload 的 role 前缀包含 `xp_proxy`（`pc`/`pr`/`pp`/`pi`/`po`/`pf`/`pt`）。仅当所有 Raft member 与所有
  Ready History Repository 都报告 `admin.resource-monitoring.xp-proxy-role-v1` 时，source 才把该 role 写入
  history；否则投递前剥离这些 key。
  旧 Repository 必须继续只接收 legacy role key。
- payload 超过当前 resolution 的 2 KiB、1 KiB 或 768 B 上限时，source 必须拒绝入队并报告
  `resource_payload_budget_exceeded`；不得截断字段或添加动态压缩后例外。
- Repository 按资源流专用 reducer 生成 15-minute 和 hour Rollup，保留数值、counter、capability 与 capture
  completeness；不能退化为通用 hash-only aggregate。

## Alerts and events

`GET /api/admin/alerts` 的现有 response 新增 additive item：

```json
{
  "type": "resource_threshold",
  "node_id": "node-a",
  "scope": "domain",
  "metric": "cpu_busy_percent",
  "severity": "warning",
  "opened_at": "2026-09-01T00:00:00Z",
  "latest_bucket_start_unix_seconds": 1788220800
}
```

- `type` 还可为 `resource_capture_suspended`。已有 alert type 与 consumers 保持兼容。
- `resource_threshold` 的 `scope= xp`、`metric=pss_bytes` 是固定 safety alert：XP rollup
  最大 PSS 达到 28 MiB/32 MiB 持续一分钟分别产生 warning/critical；它不代表可写入
  Resource Policy 的阈值，也不触发自动重启。
- 现有 admin status SSE 增加 `resource_alert_opened`、`resource_alert_escalated` 与
  `resource_alert_recovered`。事件只表达状态转换，不能携带 15 秒原始 series。
- alert 只在管理面可见，不包含 webhook、email、IM 或自动修复命令。

## Stable errors

- `resource_monitoring_unsupported`
- `resource_history_capacity_rejected`
- `resource_history_unavailable`
- `resource_payload_budget_exceeded`
- `revision_conflict`
- `invalid_request`

## Node Details resource failure contract

The current, recent, and history routes preserve the existing capability compatibility
behavior while adding a structured error body for a failed peer read. The body remains the
standard API envelope:

```json
{
  "error": {
    "code": "peer_circuit_open",
    "message": "resource request is cooling down",
    "details": {
      "failure_layer": "circuit_breaker",
      "cause": "circuit_open",
      "confidence": "confirmed",
      "target_node_id": "node-a",
      "attempted_path": "direct",
      "dispatch_state": "not_dispatched",
      "retryable": true,
      "retry_after_seconds": 12,
      "support_id": "01JRESOURCEFAILURE"
    }
  }
}
```

The `details` keys are bounded and diagnostic-only:

- `failure_layer` is one of `frontend_request`, `xp_api`, `peer_transport`, `peer_protocol`,
  `circuit_breaker`, `remote_node`, or `unknown`.
- `cause`, `confidence`, `attempted_path`, and `dispatch_state` are stable server-defined
  enumerations. `target_node_id` identifies the requested node; `support_id` is a bounded opaque
  correlation ID. These fields never contain a URL, IP, credential, header, signature, stack, or
  unbounded third-party text.
- `retryable` is a boolean. `retry_after_seconds`, when present, is an integer from 1 through
  300 and is authoritative; the browser must not infer a cooldown. The same value is emitted as
  the HTTP `Retry-After` header for circuit-open responses.
- `target_status`, when present, is the verified status returned by the target node. It is not a
  substitute for the API response status.

The status mapping is fixed:

- Circuit open before dispatch: `503 / peer_circuit_open`, dispatch state
  `not_dispatched`; include bounded `Retry-After` and send no request.
- Dispatched request times out without a verified response:
  - API: `504 / peer_transport_timeout`.
  - Dispatch state: `dispatched_no_verified_response`.
- A local deadline expires before transport evidence can confirm dispatch:
  - API: `502 / peer_transport_error` with `cause=outcome_unknown`.
  - Dispatch state: `unknown`; the client must not present this as a confirmed timeout.
- A non-timeout transport failure without a verified response:
  - API: `502 / peer_transport_error`.
  - Dispatch state: `dispatched_no_verified_response`.
- Signed acknowledgement or peer authentication is invalid:
  - API: `502 / peer_protocol_rejected`; ignore the body.
  - Dispatch state: `dispatched_no_verified_response`.
- A signed peer response whose resource body cannot be decoded or fails the resource schema:
  - API: `502 / peer_protocol_rejected`; discard the body and expose only bounded diagnostic fields.
  - Dispatch state: `dispatched_no_verified_response`.
- Verified target application error: preserve the target status with
  `remote_node_error` and `failure_layer=remote_node`, dispatch state
  `verified_remote_response`.
- Verified capability route returns 404: keep the old-node compatibility result as an
  unsupported snapshot (or `501 / resource_monitoring_unsupported`).
  The 501 response uses `failure_layer=unknown`, `cause=capability_unsupported`,
  `confidence=confirmed`, `dispatch_state=verified_remote_response`, and `retryable=false`;
  the Web client must present it as unsupported capability rather than a retryable failure.

Other transport failures use the `peer_transport` layer and a safe 502/504 status appropriate to
whether dispatch and outcome are known. Existing generic mesh callers retain their previous
gateway-timeout mapping; this structured contract is scoped to resource reads.

The Web client keeps a successful current snapshot only for the current page session. A failed
refresh does not erase it and does not create offline persistence. The UI displays the snapshot's
`observed_at`, the query's last successful fetch time, and stale age separately. Current and
each history query stop automatic polling after an error and resume only after that query succeeds.
An error without a retained snapshot is not represented as empty resource data. Legacy or
unstructured errors are shown as `unknown` without their raw message, and no resource error can
trigger a restart, configuration mutation, endpoint change, or diagnostic probe.

- A circuit-open response is 503 `peer_circuit_open` only when the circuit rejected the
  request before any path was dispatched. If Mesh or Reverse was attempted and a later Public
  circuit is open, the result is 502 `peer_transport_error` with `cause=outcome_unknown` and
  `dispatch_state=unknown`; the browser must not treat it as a fresh cooldown.
