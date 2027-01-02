# xp · HTTP(S) API 设计（MVP）

> 说明：这里定义接口形状与约定，便于后续实现与前端/CLI 对接。\
> 所有写请求在 follower 上会被转发到 leader（或返回 leader 地址供客户端重试）。

## 1. 通用约定

- Base URL：`<node.api_base_url>`（必须是 `https://...` 的完整 origin）
- 路径前缀：所有接口均以 `/api` 开头
- 编码：UTF-8
- 时间：RFC3339（带时区）
- ID：ULID 字符串

### 1.1 认证

- 管理员 API（`/api/admin/*`）：`Authorization: Bearer <token>`
  - `admin_token`：长效管理员 token（`XP_ADMIN_TOKEN`）
  - `login_token`：短期登录 token（JWT HS256；TTL 1 小时；用于 “xp login-link” 登录链接）
- 订阅 API（`/api/sub/*`）：基于 `subscription_token`（见 `subscription.md`）

### 1.2 错误格式

```json
{
  "error": {
    "code": "string",
    "message": "string",
    "details": {}
  }
}
```

### 1.3 健康检查

`GET /api/health`

返回：

```json
{
  "status": "ok",
  "xray": {
    "status": "disabled|unknown|up|down",
    "last_ok_at": "RFC3339|null",
    "last_fail_at": "RFC3339|null",
    "down_since": "RFC3339|null",
    "consecutive_failures": 0,
    "recoveries_observed": 0,
    "restart_attempts": 0,
    "last_restart_at": "RFC3339|null",
    "last_restart_fail_at": "RFC3339|null",
    "next_restart_at": "RFC3339|null",
    "restart_backoff_secs": 0,
    "restart_backoff_attempts": 0,
    "automatic_restart_enabled": false
  },
  "ingress_runtime": {
    "runtime": "xray|xp-proxy",
    "status": "disabled|up|degraded|down|unknown",
    "last_ok_at": "RFC3339|null",
    "last_fail_at": "RFC3339|null",
    "down_since": "RFC3339|null",
    "consecutive_failures": 0,
    "generation": 0|null,
    "generation_state": "string|null",
    "last_error": "string|null"
  },
  "cloudflared": {
    "status": "disabled|unknown|up|down",
    "last_ok_at": "RFC3339|null",
    "last_fail_at": "RFC3339|null",
    "down_since": "RFC3339|null",
    "consecutive_failures": 0,
    "recoveries_observed": 0,
    "restart_attempts": 0,
    "last_restart_at": "RFC3339|null",
    "last_restart_fail_at": "RFC3339|null",
    "next_restart_at": "RFC3339|null",
    "restart_backoff_secs": 0,
    "restart_backoff_attempts": 0,
    "automatic_restart_enabled": false
  },
  "vless_https_canary": {
    "enabled": true,
    "bind": "127.0.0.1:39043",
    "acme_directory_url": "https://acme-v02.api.letsencrypt.org/directory",
    "cert_not_after": "RFC3339|null",
    "last_renewed_at": "RFC3339|null",
    "last_error": "string|null"
  }
}
```

`restart_*` 字段描述 `xp` 通过 init system 请求恢复的状态；字段缺失不应用于判断存活，监控应优先看 `status` / `consecutive_failures` / `next_restart_at`。

`ingress_runtime` 是增量字段，描述当前选中的入口实现。xp-proxy 节点上的 `xray`
组件必须为 `disabled` 且不得计入摘要；xray 节点不报告 `xp-proxy` 组件，只通过
`ingress_runtime.runtime=xray` 说明当前入口。节点摘要只计入已启用组件。

`vless_https_canary` 是增量字段：用于 VLESS/REALITY HTTPS canary（`GET /generate_204`）的运行态可观测信息。它描述的是 xp 进程内 loopback TLS canary，而不是额外公网监听器。即使证书获取失败，`/api/health` 仍保持服务存活语义。

### 1.3.1 资源监控（增量能力）

当节点声明 `admin.resource-monitoring` capability 时，管理员可读取固定 Resource
Domain（host 或 cgroup）、CPU、内存、Swap、root/data 文件系统与四个固定运行角色的
资源快照：

- `GET /api/admin/nodes/resources`：集群 current 聚合，返回 `partial` 与
  `unreachable_nodes`。
- `GET /api/admin/nodes/{node_id}/resources`：单节点 current 快照。
- `GET /api/admin/nodes/{node_id}/resources/recent?metric=...`：最多 240 个 15 秒点。
- `GET /api/admin/nodes/{node_id}/resources/history?metric=...&resolution=auto|1m|15m|1h`：
  有界历史与 `quality`、`coverage`、`watermark`、`gaps`、`freshness`。
- `GET/PUT /api/admin/resource-monitoring/policy`：revisioned 阈值策略；过期 revision
  返回 `revision_conflict`，不支持或不可读的字段省略 value 并返回 capability reason。
- `GET /api/admin/history-buffers`（`admin.history-buffers` capability）：返回本节点及经签名
  mesh fan-out 可达节点的 uptime/resource/TCP 本地缓冲状态；不可达节点列入
  `unreachable_node_ids` 且 `partial=true`。

资源历史只使用 `${XP_DATA_DIR}/resource_metrics.sqlite3` 的分钟 Rollup 和 capture gap，
不保存 15 秒原始样本；旧节点按 additive capability 显示 `unsupported`。

### 1.3.2 指标抓取（Metrics Publication）

供外部采集器使用的只读出口，只接受集群 scrape 凭据；admin token、登录 JWT 与内部签名一律
不接受，响应也不带浏览器 CORS 头。未配置 `XP_METRICS_SCRAPE_TOKEN_HASH` 时两个端点都返回
404 `metrics_publication_disabled`。

- `GET /api/metrics`：当前 Resource Sample、`xp_public_*` 状态卡片与固定本地缓冲指标的
  Prometheus text 0.0.4；资源 measurement 不可读时整条省略，由对应
  `xp_metrics_capability`/`xp_runtime_capability` 记为 0，不发布零值；尚无快照时省略资源
  capability/measurement 行，但仍发布 `xp_metrics_info`、`xp_metrics_capture_suspended`、
  `xp_public_*` 与可读 store 的本地缓冲指标。
  本地缓冲指标为 2 个 counter（`xp_history_buffer_dropped_oldest_total`、
  `xp_history_buffer_dropped_oldest_bytes_total`）与 5 个 gauge，`store` 取
  `uptime`/`resource`/`tcp`；不可读的 store 序列从本次抓取省略。
- `GET /api/metrics/targets`：HTTP SD 目录，节点需同时具备 DesiredState 记录、已注册的
  HTTPS `api_base_url` 与 `admin.metrics-scrape-v1`（非 HTTPS origin 不进目录，也不被
  改写成 `__scheme__=https`）；地址取 `api_base_url` 的 host 与 port（origin 省略端口时
  用 443），以 `__scheme__`/`__metrics_path__` 标签表达抓取参数。

本出口不提供历史区间查询：Rollup 聚合与业务历史不经过它，仅暴露固定瞬时值、状态卡片与
本地缓冲累计计数。完整指标族与错误码见
`docs/specs/metrics-publication/contracts/api.md`。

### 1.3.3 状态卡片指标（Status Card Metrics）

`/api/metrics` 在原有资源与运行态指标后追加本节点的 `xp_public_*` 指标，供 Prometheus
抓取和博客 Console 中转。它们不改变 scrape 鉴权与无浏览器 CORS 约束，也不暴露节点 ID、
`api_base_url`、用户或凭据；Prometheus 目标的 `node`/`node_name`/`instance` 标签由 HTTP SD
抓取目标维护，指标样本自身不再重复携带节点显示名。

- `xp_public_window_end_seconds`：本节点 24 小时卡片的共享窗口终点（5 分钟对齐的 Unix 秒）。
- `xp_public_node_order`：配置节点的显示顺序，从 1 开始。
- `xp_public_node_uptime_hour{hour_offset}`：24 个小时（0 最旧、23 最新小时窗口）的节点摘要状态码；
  状态码为 `0 unknown`、`1 up`、`2 degraded`、`3 down`。每桶从与小时窗口重叠时长最大的相邻
  30 分钟运行态槽中取两个（重叠相同时取较早的一对），以适配 5 分钟对齐的滚动窗口。
- `xp_public_node_component_hour{component,hour_offset}`：启用组件的同口径状态码；
  组件按 `xp`、当前 ingress（`xray` / `xp_proxy`）、`cloudflared`、`ddns` 输出，
  禁用组件不输出，旧槽无组件明细时不反推。
- `xp_public_traffic_hour_bytes{hour_offset}`：本节点该小时已知 uplink + downlink 字节数；无已知值时省略样本。
- `xp_public_traffic_hour_complete{hour_offset}`：本节点该小时流量是否完整，1 或 0。

运行态槽的 `components` 为增量字段，旧数据与旧对端缺失时按无组件明细处理；启用组件
列表与节点摘要计入规则一致。

### 1.4 服务配置只读视图

`GET /api/admin/config`

返回：

```json
{
  "bind": "127.0.0.1:62416",
  "xray_api_addr": "127.0.0.1:10085",
  "data_dir": "/var/lib/xp/data",
  "node_name": "node-1",
  "access_host": "edge.example.com",
  "api_base_url": "https://node-1.example.com",
  "vless_https_canary_bind": "127.0.0.1:39043",
  "vless_https_canary_acme_directory_url": "https://acme-v02.api.letsencrypt.org/directory",
  "vless_https_canary_status": {
    "enabled": true,
    "bind": "127.0.0.1:39043",
    "acme_directory_url": "https://acme-v02.api.letsencrypt.org/directory",
    "cert_not_after": "RFC3339|null",
    "last_renewed_at": "RFC3339|null",
    "last_error": "string|null"
  },
  "quota_poll_interval_secs": 10,
  "quota_auto_unban": true,
  "ip_geo_enabled": false,
  "ip_geo_origin": "https://api.country.is",
  "admin_token_present": true,
  "admin_token_masked": "********"
}
```

说明：

- `vless_https_canary_status` 为运行态快照；管理接口不提供直接写入接入面 probe URL 或证书状态的入口。

## 2. 集群与节点

### 2.1 获取集群状态

`GET /api/cluster/info`

返回：

```json
{
  "cluster_id": "01J...",
  "node_id": "01J...",
  "role": "leader|follower",
  "leader_api_base_url": "https://...",
  "term": 1
}
```

### 2.2 生成 Join Token（leader 写）

`POST /api/admin/cluster/join-tokens`

请求：

```json
{ "ttl_seconds": 900 }
```

返回：

```json
{ "join_token": "base64url(...)" }
```

> join token 内包含 `cluster_ca_pem`、`leader_api_base_url` 与一次性密钥（具体编码后续实现再定）。

### 2.3 节点加入（新节点调用）

`POST /api/cluster/join`

请求：

```json
{
  "join_token": "base64url(...)",
  "node_name": "node-1",
  "access_host": "example.com",
  "api_base_url": "https://node-1.internal:8443",
  "csr_pem": "-----BEGIN CERTIFICATE REQUEST-----\n...\n-----END CERTIFICATE REQUEST-----\n"
}
```

返回：

```json
{
  "node_id": "01J...",
  "signed_cert_pem": "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----\n",
  "cluster_ca_pem": "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----\n",
  "cluster_ca_key_pem": "-----BEGIN PRIVATE KEY-----\n...\n-----END PRIVATE KEY-----\n"
}
```

> `cluster_ca_key_pem` 为敏感私钥，仅在 leader 节点本地确实持有时才会返回；新节点收到后应以 0600（Unix）权限落盘保存。

### 2.4 查询节点列表（管理员）

`GET /api/admin/nodes`

返回：

```json
{
  "items": [
    {
      "node_id": "01J...",
      "node_name": "node-1",
      "access_host": "example.com",
      "api_base_url": "https://node-1.internal:8443",
      "egress_probe": {
        "public_ipv4": "203.0.113.8",
        "public_ipv6": "2001:db8::8",
        "selected_public_ip": "203.0.113.8",
        "country_code": "TW",
        "geo_region": "Taiwan",
        "geo_city": "Taipei",
        "geo_operator": "ExampleNet",
        "subscription_region": "taiwan",
        "checked_at": "RFC3339",
        "last_success_at": "RFC3339|null",
        "stale": false,
        "error_summary": null
      }
    }
  ]
}
```

说明：

- `egress_probe` 可为空，表示当前节点还没有任何保存的主动探测结果。
- `subscription_region` 固定为 `japan|hong_kong|taiwan|korea|singapore|us|other`。

### 2.5 查询单个节点（管理员）

`GET /api/admin/nodes/{node_id}`

返回：单个 Node 对象（字段同上，包含可选 `egress_probe`）。

### 2.5.1 刷新节点出口探测（管理员）

`POST /api/admin/nodes/{node_id}/egress-probe/refresh`

返回：

```json
{
  "node_id": "01J...",
  "accepted": true,
  "egress_probe": {
    "selected_public_ip": "203.0.113.8",
    "subscription_region": "taiwan",
    "stale": false
  }
}
```

### 2.6 查询节点运行态摘要列表（管理员）

`GET /api/admin/nodes/runtime`

返回：

```json
{
  "partial": false,
  "unreachable_nodes": [],
  "items": [
    {
      "node_id": "01J...",
      "node_name": "node-1",
      "access_host": "example.com",
      "api_base_url": "https://node-1.internal:8443",
      "summary": {
        "status": "up|degraded|down|unknown",
        "updated_at": "RFC3339"
      },
      "components": [
        {
          "component": "xp|xray|cloudflared|ddns",
          "status": "disabled|up|degraded|down|unknown",
          "last_ok_at": "RFC3339|null",
          "last_fail_at": "RFC3339|null",
          "down_since": "RFC3339|null",
          "consecutive_failures": 0,
          "recoveries_observed": 0,
          "restart_attempts": 0,
          "last_restart_at": "RFC3339|null",
          "last_restart_fail_at": "RFC3339|null"
        }
      ],
      "ingress_runtime": {
        "runtime": "xray|xp-proxy",
        "status": "up|degraded|down|unknown",
        "last_ok_at": "RFC3339|null",
        "last_fail_at": "RFC3339|null",
        "down_since": "RFC3339|null",
        "consecutive_failures": 0,
        "generation": 0|null,
        "generation_state": "string|null",
        "last_error": "string|null"
      },
      "recent_slots": [
        {
          "slot_start": "RFC3339",
          "status": "up|degraded|down|unknown",
          "components": [
            {
              "component": "xp|xray|xp_proxy|cloudflared|ddns",
              "status": "up|degraded|down|unknown"
            }
          ]
        }
      ]
    }
  ]
}
```

> `partial=true` 表示跨节点聚合时有不可达节点，`unreachable_nodes` 给出对应 `node_id` 列表。
> `ingress_runtime` 在不可达节点或尚未升级的 peer 上为 `null`；同版本可达节点返回对象。

### 2.7 查询单节点运行态详情（管理员）

`GET /api/admin/nodes/{node_id}/runtime?events_limit=200`

返回：

```json
{
  "node": {
    "node_id": "01J...",
    "node_name": "node-1",
    "access_host": "example.com",
    "api_base_url": "https://node-1.internal:8443"
  },
  "summary": { "status": "up|degraded|down|unknown", "updated_at": "RFC3339" },
  "components": [],
  "ingress_runtime": {
    "runtime": "xray|xp-proxy",
    "status": "up|degraded|down|unknown",
    "last_ok_at": "RFC3339|null",
    "last_fail_at": "RFC3339|null",
    "down_since": "RFC3339|null",
    "consecutive_failures": 0,
    "generation": 0|null,
    "generation_state": "string|null",
    "last_error": "string|null"
  },
  "recent_slots": [],
  "events": [
    {
      "event_id": "01J...",
      "occurred_at": "RFC3339",
      "component": "xp|xray|cloudflared",
      "kind": "status_changed|restart_requested|restart_succeeded|restart_failed",
      "message": "string",
      "from_status": "disabled|up|down|unknown|null",
      "to_status": "disabled|up|down|unknown|null"
    }
  ]
}
```

### 2.8 查询单节点运行态事件流（管理员，SSE）

`GET /api/admin/nodes/{node_id}/runtime/events`

SSE 事件类型：

- `hello`：连接元信息
- `snapshot`：当前运行态快照
- `event`：关键事件（状态变更/重启请求结果）
- `node_error`：跨节点代理错误
- `lagged`：客户端消费落后

### 2.9 查询单节点历史镜像（管理员）

`GET /api/admin/nodes/{node_id}/history`

返回：

```json
{
  "node": {
    "node_id": "01J...",
    "node_name": "node-1",
    "access_host": "example.com",
    "api_base_url": "https://node-1.internal:8443"
  },
  "history": {
    "node_id": "01J...",
    "last_synced_at": "RFC3339|null",
    "last_sync_error": "string|null",
    "daily_traffic": [
      {
        "date": "2026-05-20",
        "uplink_bytes": 123,
        "downlink_bytes": 456,
        "updated_at": "RFC3339"
      }
    ],
    "daily_component_status": [
      {
        "date": "2026-05-20",
        "components": [
          {
            "component": "xp|xray|cloudflared|ddns",
            "status": "disabled|up|degraded|down|unknown",
            "observed_at": "RFC3339"
          }
        ]
      }
    ],
    "component_status_events": [
      {
        "event_id": "01J...",
        "occurred_at": "RFC3339",
        "component": "xp|xray|cloudflared|ddns",
        "message": "xray status changed: up -> down",
        "from_status": "disabled|up|degraded|down|unknown|null",
        "to_status": "disabled|up|degraded|down|unknown|null"
      }
    ]
  }
}
```

> `history=null` 表示当前面板节点尚未同步到该节点的历史镜像。历史镜像保留 90 天日级流量与每日组件状态；组件状态变化日志保留最近 7 天且每节点最多 50 条。

### 2.10 节点运行态内部接口（internal signature）

- `GET /api/admin/_internal/nodes/runtime/local?events_limit=200`
- `GET /api/admin/_internal/nodes/runtime/local/events`（SSE）
- `GET /api/admin/_internal/nodes/history/local`
- `GET /api/admin/_internal/nodes/egress-probe/local`
- `POST /api/admin/_internal/nodes/egress-probe/local/refresh`

仅接受 internal signature 鉴权，用于 leader/follower 之间跨节点聚合与事件转发。

### 2.11 节点与用户 Traffic（管理员）

节点：`GET /api/admin/nodes/{node_id}/traffic?window=24h|31d`

用户：`GET /api/admin/users/{user_id}/traffic?window=24h|31d&node_id=<optional>`。
用户省略 `node_id` 时按用户实际 membership 聚合所有节点；`nodes` 返回可筛选的节点选项。

响应核心结构：

```json
{
  "window": "24h|31d",
  "window_start_at": "RFC3339 UTC",
  "window_end_at": "RFC3339 UTC",
  "timezone": "UTC",
  "summary": {
    "mode": "cycle|rolling_30d",
    "cycle_start_at": "RFC3339|null",
    "cycle_end_at": "RFC3339|null",
    "uplink_bytes": 123,
    "downlink_bytes": 456,
    "total_bytes": 579,
    "complete": false,
    "tracking_since": "RFC3339|null"
  },
  "current": [
    {
      "start_at": "RFC3339 UTC",
      "end_at": "RFC3339 UTC",
      "uplink_bytes": 123,
      "downlink_bytes": 456,
      "total_bytes": 579,
      "complete": true,
      "is_current_day": false
    }
  ],
  "reference": [],
  "partial": true,
  "last_sample_at": "RFC3339|null",
  "warnings": ["sampling gap in current window"]
}
```

`current` 与 `reference` 的缺失点省略 bytes 字段并保持断线；不得填零、插值或以前值延续。节点聚合包含 endpoint probe，用户接口只包含真实用户流量。`31d` 为 30 个完整 UTC 日加当前 UTC 日，当前日由 `is_current_day` 标记。

节点镜像与用户 fan-out 使用以下 internal-signature 接口：

- `GET /api/admin/_internal/nodes/traffic/local?window=24h|31d`
- `GET /api/admin/_internal/users/{user_id}/traffic/local?window=24h|31d`

Traffic storage 由节点本地 `${XP_DATA_DIR}/local_state.sqlite3`（key `node_history`，
旧 `node_history_cache.json` 仅作迁移/回退备份）提供，最多保留 588 个五分钟桶（49 小时）
和 90 个 UTC daily 桶；不保存 hourly rollup。

### 2.12 更新节点（管理员）

> 说明：该接口只更新 Node 的“展示/路由相关元数据”（例如 `access_host`），**不涉及** Raft membership 变更与节点移除。

`PATCH /api/admin/nodes/{node_id}`

请求：

```json
{
  "node_name": "node-1",
  "access_host": "example.com",
  "api_base_url": "https://node-1.internal:8443"
}
```

返回：Node（字段同创建/查询返回，包含可选 `egress_probe`）。

## 3. Endpoints（端点）

### 3.1 创建端点

`POST /api/admin/endpoints`

请求（VLESS/Reality）：

```json
{
  "node_id": "01J...",
  "kind": "vless_reality_vision_tcp",
  "port": 443,
  "reality": {
    "dest": "example.com:443",
    "server_names": ["example.com"],
    "fingerprint": "chrome"
  }
}
```

请求（SS2022）：

```json
{
  "node_id": "01J...",
  "kind": "ss2022_2022_blake3_aes_128_gcm",
  "port": 8388
}
```

返回（通用）：

```json
{
  "endpoint_id": "01J...",
  "node_id": "01J...",
  "tag": "vless-vision-01J...",
  "kind": "vless_reality_vision_tcp",
  "port": 443,
  "meta": {}
}
```

### 3.2 查询端点列表（管理员）

`GET /api/admin/endpoints`

返回：

```json
{
  "items": [
    {
      "endpoint_id": "01J...",
      "node_id": "01J...",
      "tag": "vless-vision-01J...",
      "kind": "vless_reality_vision_tcp",
      "port": 443,
      "meta": {}
    }
  ]
}
```

### 3.3 查询单个端点（管理员）

`GET /api/admin/endpoints/{endpoint_id}`

返回：Endpoint（略，字段同创建返回）。

### 3.4 更新端点（管理员）

> 约束：`kind/node_id/tag` 不可变；如需迁移到其它节点，请通过“新建 endpoint → 迁移 grants → 删除旧 endpoint”完成。

`PATCH /api/admin/endpoints/{endpoint_id}`

请求（VLESS/Reality）：

```json
{
  "port": 443,
  "reality": {
    "dest": "example.com:443",
    "server_names": ["example.com"],
    "fingerprint": "chrome"
  }
}
```

请求（SS2022）：

```json
{ "port": 8388 }
```

返回：Endpoint（略，字段同创建返回）。

并发保护：服务端仅在接入点仍与本次 PATCH 读取时的快照一致时写入。若另一项修改已先
生效，返回 `409 conflict`；客户端应重新读取端点后再提交，避免旧页面覆盖较新的设置。若
请求转发到未声明 `admin.endpoint-conditional-update` 的滚动升级 leader，返回
`409 coordinated_upgrade_required`，不会退化为无条件覆盖。

### 3.5 删除端点（管理员）

`DELETE /api/admin/endpoints/{endpoint_id}`

返回：`204 No Content`。

### 3.6 旋转 shortId

`POST /api/admin/endpoints/{endpoint_id}/rotate-shortid`

返回：

```json
{
  "endpoint_id": "01J...",
  "active_short_id": "0123456789abcdef",
  "short_ids": ["0123...", "..."]
}
```

## 4. Users（用户）

### 4.1 创建用户

`POST /api/admin/users`

请求：

```json
{
  "display_name": "alice",
  "cycle_policy_default": "by_user",
  "cycle_day_of_month_default": 1
}
```

返回：

```json
{
  "user_id": "01J...",
  "display_name": "alice",
  "subscription_token": "sub_...",
  "cycle_policy_default": "by_user",
  "cycle_day_of_month_default": 1
}
```

### 4.2 查询用户列表（管理员）

`GET /api/admin/users`

返回：

```json
{
  "items": [
    {
      "user_id": "01J...",
      "display_name": "alice",
      "subscription_token": "sub_...",
      "cycle_policy_default": "by_user",
      "cycle_day_of_month_default": 1
    }
  ]
}
```

### 4.3 查询单个用户（管理员）

`GET /api/admin/users/{user_id}`

返回：User（略，字段同创建返回）。

### 4.4 更新用户（管理员）

`PATCH /api/admin/users/{user_id}`

请求：

```json
{
  "display_name": "alice",
  "cycle_policy_default": "by_user",
  "cycle_day_of_month_default": 1
}
```

返回：User（略，字段同创建返回）。

### 4.5 删除用户（管理员）

`DELETE /api/admin/users/{user_id}`

返回：`204 No Content`。

### 4.6 重置订阅 token

`POST /api/admin/users/{user_id}/reset-token`

返回：

```json
{ "subscription_token": "sub_..." }
```

## 5. Grants（授权）

### 5.1 创建授权（分配端点给用户）

`POST /api/admin/grants`

请求：

```json
{
  "user_id": "01J...",
  "endpoint_id": "01J...",
  "quota_limit_bytes": 10737418240,
  "cycle_policy": "inherit_user",
  "cycle_day_of_month": null,
  "note": "alice@node-1"
}
```

返回：

```json
{
  "grant_id": "01J...",
  "user_id": "01J...",
  "endpoint_id": "01J...",
  "enabled": true,
  "quota_limit_bytes": 10737418240,
  "cycle_policy": "inherit_user",
  "cycle_day_of_month": null,
  "note": "alice@node-1",
  "credentials": {
    "vless": { "uuid": "xxxxxxxx-xxxx-....", "email": "grant:01J..." }
  }
}
```

### 5.2 更新授权（启用/禁用/改配额）

`PATCH /api/admin/grants/{grant_id}`

请求：

```json
{
  "enabled": false,
  "note": "alice@node-1",
  "quota_limit_bytes": 0,
  "cycle_policy": "by_user",
  "cycle_day_of_month": 1
}
```

返回：Grant 当前状态（略）。

### 5.3 查询授权列表（管理员）

`GET /api/admin/grants`

返回：

```json
{
  "items": [
    {
      "grant_id": "01J...",
      "user_id": "01J...",
      "endpoint_id": "01J...",
      "enabled": true,
      "quota_limit_bytes": 10737418240,
      "cycle_policy": "inherit_user",
      "cycle_day_of_month": null,
      "note": "alice@node-1",
      "credentials": { "vless": { "uuid": "xxxxxxxx-xxxx-....", "email": "grant:01J..." } }
    }
  ]
}
```

### 5.4 查询单个授权（管理员）

`GET /api/admin/grants/{grant_id}`

返回：Grant（略，字段同列表项）。

### 5.5 删除授权（管理员）

`DELETE /api/admin/grants/{grant_id}`

返回：`204 No Content`。

### 5.6 查询用量（可代理到目标节点）

`GET /api/admin/grants/{grant_id}/usage`

> Milestone 1 无 Stats 数据源时，推荐返回 `501 Not Implemented`（error.code=`not_implemented`），由前端展示 “N/A”；用量将在 Milestone 4 接入。

返回：

```json
{
  "grant_id": "01J...",
  "cycle_start_at": "2025-12-01T00:00:00+08:00",
  "cycle_end_at": "2026-01-01T00:00:00+08:00",
  "used_bytes": 123456789,
  "owner_node_id": "01J...",
  "desired_enabled": true,
  "quota_banned": false,
  "quota_banned_at": null,
  "effective_enabled": true,
  "warning": null
}
```

### 5.7 查询异常提示（管理员）

`GET /api/admin/alerts`

返回：

```json
{
  "partial": false,
  "unreachable_nodes": [],
  "items": [
    {
      "type": "quota_enforced_but_desired_enabled",
      "grant_id": "01J...",
      "endpoint_id": "01J...",
      "owner_node_id": "01J...",
      "desired_enabled": true,
      "quota_banned": true,
      "quota_banned_at": "2025-12-01T00:00:00Z",
      "effective_enabled": false,
      "message": "quota enforced on owner node but desired state is still enabled",
      "action_hint": "check raft leader/quorum and retry status"
    }
  ]
}
```

## 6. Inbound IP usage（分钟级在线 IP 明细）

### 6.1 节点视角：查询节点入站 IP 使用详情（管理员）

`GET /api/admin/nodes/{node_id}/ip-usage?window=24h|7d`

返回：

```json
{
  "node": {
    "node_id": "01J...",
    "node_name": "node-1",
    "access_host": "example.com",
    "api_base_url": "https://node-1.internal:8443"
  },
  "window": "24h",
  "geo_source": "country_is",
  "window_start": "2026-03-07T12:00:00Z",
  "window_end": "2026-03-08T11:59:00Z",
  "warnings": [],
  "unique_ip_series": [
    {
      "minute": "2026-03-08T11:57:00Z",
      "count": 2
    }
  ],
  "timeline": [
    {
      "lane_key": "ss22-01J...|203.0.113.7",
      "endpoint_id": "01J...",
      "endpoint_tag": "ss22-01J...",
      "ip": "203.0.113.7",
      "minutes": 18,
      "segments": [
        {
          "start_minute": "2026-03-08T11:40:00Z",
          "end_minute": "2026-03-08T11:57:00Z"
        }
      ]
    }
  ],
  "ips": [
    {
      "ip": "203.0.113.7",
      "minutes": 18,
      "endpoint_tags": ["ss22-01J..."],
      "region": "US California",
      "operator": "ExampleNet",
      "last_seen_at": "2026-03-08T11:57:00Z"
    }
  ]
}
```

说明：

- `unique_ip_series` 为节点内所有 membership 按分钟去重后的不同 source IP 数量。
- `timeline` 以 `endpoint_tag / IP` 为行维度，连续分钟已合并成时间段；默认仅返回占用分钟数最高的前 20 行。
- `ips` 以 IP 聚合，`minutes` 表示当前窗口内该 IP 的去重分钟数。
- `geo_source`：当节点启用 IP Geo（`XP_IP_GEO_ENABLED=true`）时为 `country_is`，否则为 `missing`；用于前端展示 attribution 与可用性提示。
- `warnings` 可能包含：
  - `online_stats_unavailable`：Xray 未开启 `statsUserOnline`，collector 不会把它误当成“当前无 IP”。
  - `ip_geo_lookup_failed`：启用 IP Geo 后，上游查询出错；Geo 字段可能为空。
- 如果目标节点不可达，接口返回错误而不是静默空数据。

### 6.2 用户视角：查询用户入站 IP 使用详情（管理员）

`GET /api/admin/users/{user_id}/ip-usage?window=24h|7d`

返回：

```json
{
  "user": {
    "user_id": "01J...",
    "display_name": "alice"
  },
  "window": "7d",
  "partial": true,
  "unreachable_nodes": ["01JREMOTE..."],
  "warnings": [
    {
      "code": "online_stats_unavailable",
      "message": "Xray online IP stats are unavailable; enable statsUserOnline to collect inbound IP usage."
    }
  ],
  "groups": [
    {
      "node": {
        "node_id": "01J...",
        "node_name": "node-1",
        "access_host": "example.com",
        "api_base_url": "https://node-1.internal:8443"
      },
      "window_start": "2026-03-01T12:00:00Z",
      "window_end": "2026-03-08T11:59:00Z",
      "geo_source": "country_is",
      "warnings": [],
      "unique_ip_series": [],
      "timeline": [],
      "ips": []
    }
  ]
}
```

说明：

- `groups` 按节点分组，每组字段语义与节点视角一致。
- `partial=true` 表示至少一个远端节点不可达；`unreachable_nodes` 给出对应 `node_id`。
- 顶层 `warnings` 为各节点 warning 的去重并集，便于用户详情页统一提示。

### 6.3 Internal local fan-out 接口

仅供节点间 fan-out 聚合使用，要求 internal signature：

- `GET /api/admin/_internal/nodes/ip-usage/local?window=24h|7d`
- `GET /api/admin/_internal/users/{user_id}/ip-usage/local?window=24h|7d`

## 7. Node TCP connection usage（分钟级 TCP 连接数）

### 7.1 节点视角：查询节点 TCP 连接数详情（管理员）

`GET /api/admin/nodes/{node_id}/tcp-connections?window=24h|7d|30d|90d`

可选参数：`resolution=auto|1m|5m|daily`、可重复 `class`、可重复 `endpoint_id`、
`subjects_limit`、`series=compact`。24h/7d 走目标节点本地；30d/90d 同样读取目标节点本地
daily rollup，远端经既有签名 mesh internal 路径读取，不可达返回 `partial` 与
`target_node_unreachable`。24h/7d/30d/90d 的 `window` 与上述全部参数必须原样
转发给目标节点的 local 路由，否则跨节点视图的过滤会静默失效。

下方 JSON 仅为 24h/7d 旧兼容子集。响应同时保留 `warnings`、`endpoints`、
`per_endpoint_series` 与完整 `node`，并新增 `total`、`classes`、`subjects`、`quality`、
`reasons`、`watermark`、`gaps`、`truncated*`、`partial*`、`deleted_subjects`、`subjects_*`；
30d/90d 的 `per_endpoint_series` 为空数组。

返回：

```json
{
  "node": {
    "node_id": "01J...",
    "node_name": "node-1",
    "access_host": "example.com",
    "api_base_url": "https://node-1.internal:8443"
  },
  "window": "24h",
  "window_start": "2026-03-07T12:00:00Z",
  "window_end": "2026-03-08T11:59:00Z",
  "warnings": [],
  "endpoints": [
    {
      "endpoint_id": "01JEP1...",
      "endpoint_tag": "vless-edge-a",
      "port": 443
    },
    {
      "endpoint_id": "01JEP2...",
      "endpoint_tag": "ss22-edge-b",
      "port": 8443
    }
  ],
  "per_endpoint_series": [
    {
      "endpoint_id": "01JEP1...",
      "endpoint_tag": "vless-edge-a",
      "port": 443,
      "series": [
        {
          "minute": "2026-03-08T11:58:00Z",
          "count": 2
        },
        {
          "minute": "2026-03-08T11:59:00Z",
          "count": 3
        }
      ]
    }
  ]
}
```

说明：

- `per_endpoint_series` 为每个 endpoint 的连接数桶，不做跨 endpoint 去重。不带
  `series=compact` 时保持现有逐分钟形状（未观测分钟补零），逐字节不变。
- `series=compact` 时响应回显 `series_encoding="compact"`，`total` / `classes` / `subjects`
  与 `per_endpoint_series` 改为列式：`series_grid.step_seconds`、每条 series 的 `at[]` 索引与
  平行值数组；1m 只发 `max`，5m/daily 发 `min`/`max`/`avg`/`actual`，`per_endpoint_series`
  发 `start` / `count[]`（桶内取 `max`）；`truncated_buckets` / `partial_buckets` 改用网格索引。
  桶步长取解析后的分辨率：24h 默认 60 秒（显式 `5m`/`daily` 为 300/86,400 秒），7d 默认
  300 秒，`resolution=1m` 在 7d 下按 5m 处理。语义与等价规则见
  [`tcp-connection-history`](../specs/tcp-connection-history/SPEC.md) 的「响应 wire encoding」。
  目标节点是不认识该参数的旧版本时忽略它并返回旧形状，不回显 `series_encoding`；30d/90d 由
  组装响应的节点决定；客户端根据该字段是否存在选择解码器。
- `endpoints` 为 `{endpoint_id, endpoint_tag, port}` 元数据；新 `subjects` 通过 `endpoint_id`
  关联标签与端口。
- `warnings` 保持旧代码 `unsupported_platform` / `socket_read_failed`；新原因写 `reasons`。
- 端点筛选只影响 `inbound` 拆分；total 与其它类别保持节点级口径，不随筛选变化。
- endpoint 删除后，旧 `endpoints` / `per_endpoint_series` 与新 `subjects` 都按 deletion registry
  过滤，不能返回 stale endpoint。
- `quality` 只描述 total / classes；subject 完整性由 `subjects_truncated` / `subjects_omitted` /
  `deleted_subjects` 表达；只有 total / classes 无 gap、truncated、partial bucket，且没有
  target unsupported / target unreachable reason 时才为 `complete`。`subjects` 单页受 `subjects_limit` 与
  64 KiB 负载上限约束。
- 24h/7d/30d/90d 目标节点旧版本返回 `quality=unsupported` + `target_node_unsupported`；目标节点
  不可达返回 `partial` + `target_node_unreachable`。
- 统计口径固定为节点本机 socket 视角；全站四类分类、total 与分层历史见
  [`tcp-connection-history`](../specs/tcp-connection-history/SPEC.md)。
- `warnings` 可能包含：
  - `unsupported_platform`：当前节点不是 Linux，无法读取 `/proc/net/tcp*`。
  - `socket_read_failed`：节点读取本机 socket 视图失败，历史可能不完整。
- 该接口与 `IP usage` 完全独立，不依赖 Xray `statsUserOnline`。

### 7.2 Internal local fan-out 接口

仅供节点间 fan-out 聚合使用，要求 internal signature：

- `GET /api/admin/_internal/nodes/tcp-connections/local`：接受 24h/7d/30d/90d；除 `window` 外还必须
  接受 `resolution`、可重复 `class` / `endpoint_id`、`subjects_limit` 与 `series`，并原样生效。
  fan-out 不得丢弃调用方的任何查询参数。
