# Metrics Publication API contract

两个端点都在 `/api/metrics` 只读层。它们只接受 scrape 凭据；admin token、登录 JWT 与内部
签名一律不接受；响应不带浏览器 CORS 头。

## 凭据

- 环境变量：`XP_METRICS_SCRAPE_TOKEN_HASH`，argon2id PHC 字符串，明文至少 32 字节。
- 只有本 build 能校验的 argon2id PHC 才算已配置：算法为 argon2id，`m<=4096`、`t<=3`、`p=1`，
  `v=19` 或缺省（`v=16` 也接受），salt 与 digest 长度满足校验。更便宜的 in-profile 哈希
  （如 `m=1024,t=1,p=1`）按自身参数校验，发布继续开启。不可解析或超出范围的取值一律按未配置
  处理：启动时 warn，两个端点 404，节点撤回 `admin.metrics-scrape-v1` 并从目标目录消失。
- 认证头：`Authorization: Bearer <明文 token>`。客户端只发送明文，绝不发送哈希。
- 与 `XP_ADMIN_TOKEN_HASH` 逐字相同的值不算已配置：节点启动时 warn，两个端点按未配置返回
  404。`xp-ops metrics-token set` 对逐字相同的哈希、以及用 `--token`/`--token-stdin` 提交的
  admin 明文都返回 `invalid_input`，且不写文件；重新哈希同一明文得到的字符串不同，所以比对
  明文是唯一能拦住它的位置。
- 集群内所有节点使用同一 scrape 凭据；每个节点只配置该凭据的 argon2id 哈希，明文只保留在
  采集器一侧。哈希不进入 Raft、日志、管理 API 响应或 Web 前端。
- 校验：首次成功后以 `SHA-256(token)` 缓存 60 秒，容量固定 4 条。缓存在进程内；哈希在启动时
  读取，轮换后需重启节点，重启即清空缓存。

## 错误码

响应沿用 XP 既有错误封装 `{"error": {"code", "message", "details"}}`，下表给出 `code`。

| 状态 | 条件                                  | error                          |
| ---- | ------------------------------------- | ------------------------------ |
| 404  | 未配置 `XP_METRICS_SCRAPE_TOKEN_HASH` | `metrics_publication_disabled` |
| 401  | 缺少或错误凭据                        | `unauthorized`                 |
| 503  | 校验繁忙                              | `metrics_auth_busy`            |

404 优先于 401：未启用的节点不暴露端点存在。

## GET /api/metrics

`200 text/plain; version=0.0.4; charset=utf-8`，带 `Cache-Control: no-store`。

浮点样本按 0.0.4 文法拼写非有限值：`NaN`、`+Inf`、`-Inf`（不是 Rust 的 `inf` / `-inf`）；
整数用普通十进制；有限浮点在 `0 < |v| < 1e-4` 或 `|v| >= 1e18` 时用指数形式，其余用普通十进制。

```text
# HELP xp_metrics_info Build version of the exporting node.
# TYPE xp_metrics_info gauge
xp_metrics_info{version="3.48.0"} 1
# HELP xp_metrics_sample_timestamp_seconds Unix time of the published Resource Sample.
# TYPE xp_metrics_sample_timestamp_seconds gauge
xp_metrics_sample_timestamp_seconds 1765000000
# HELP xp_metrics_capture_suspended Whether durable Resource Rollup capture is suspended.
# TYPE xp_metrics_capture_suspended gauge
xp_metrics_capture_suspended 0
# HELP xp_runtime_rss_bytes Resident set size of one managed runtime.
# TYPE xp_runtime_rss_bytes gauge
xp_runtime_rss_bytes{role="xp"} 21495808
```

## GET /api/metrics/targets

`200 application/json`, `Cache-Control: no-store`

```json
[
  {
    "targets": ["node-a.example.com:443"],
    "labels": {
      "__metrics_path__": "/api/metrics",
      "__scheme__": "https",
      "cluster": "xp-ivanli",
      "node": "node-a"
    }
  },
  {
    "targets": ["node-b.example.com:443"],
    "labels": {
      "__metrics_path__": "/api/metrics",
      "__scheme__": "https",
      "cluster": "xp-ivanli",
      "node": "node-b"
    }
  }
]
```

- 地址由该节点注册的 `api_base_url` 的 origin 推导：沿用其 host 与 port，origin 省略端口时
  用 `443`。
- 目标只包含同时满足三条的节点：DesiredState Node 记录、合法注册 `api_base_url`、
  `admin.metrics-scrape-v1` 能力。目录不做活体探测。
- 同一地址出现多次时，该地址的全部目标被丢弃，原因写节点日志。

## 指标族

资源渲染器全部为 gauge；本地历史缓冲指标见下节（2 个 counter、5 个 gauge）。缺测时整条序列消失，
不发布零值；可读性由 capability 序列表达。
每行族名后的代码是该 measurement 的 `metric` 标签取值（capability 序列使用）。

### 身份与质量

- `xp_metrics_info{version}` — 恒为 1；节点身份只来自 target 标签，不进入序列
- `xp_metrics_sample_timestamp_seconds` — 快照 `observed_at` 的 Unix 秒；无快照不发布
- `xp_metrics_capture_suspended` — Resource Capture Suspension，0 或 1
- `xp_metrics_capability{metric}` — domain 与全局 measurement 的可读性，0 或 1
- `xp_runtime_capability{role,metric}` — runtime measurement 的可读性，0 或 1
- `xp_runtime_state{role,state}` — `managed` 或 `not_managed`，恒为 1

### Resource Domain

- `xp_resource_cpu_busy_percent` — `cpu_busy_percent`
- `xp_resource_cpu_iowait_percent` — `cpu_iowait_percent`
- `xp_resource_load1` — `load1`
- `xp_resource_memory_bytes` — `memory_bytes`
- `xp_resource_memory_available_bytes` — `memory_available_bytes`
- `xp_resource_swap_bytes` — `swap_bytes`
- `xp_resource_swap_free_bytes` — `swap_free_bytes`
- `xp_resource_filesystem_bytes{mount}` — filesystem 总容量
- `xp_resource_filesystem_available_bytes{mount}` — filesystem 可用容量
- `xp_resource_filesystem_inodes{mount}` — inode 总数
- `xp_resource_filesystem_available_inodes{mount}` — 可用 inode

### Managed Runtime Stack

- `xp_runtime_cpu_percent{role}` — `cpu_percent`
- `xp_runtime_rss_bytes{role}` — `rss_bytes`
- `xp_runtime_pss_bytes{role}` — `pss_bytes`
- `xp_runtime_read_bytes_per_second{role}` — `read_bytes_per_second`
- `xp_runtime_write_bytes_per_second{role}` — `write_bytes_per_second`
- `xp_runtime_fd_count{role}` — `fd_count`
- `xp_runtime_thread_count{role}` — `thread_count`

## 有界标签取值

- `role`：`xp`、`xray`、`xp_proxy`、`cloudflared`、`canary`；`xray` 与 `xp_proxy` 互斥。
  官方单镜像容器节点的 ingress 角色只会是 `xray`（绝不 `xp_proxy`）；`xp`、`canary` 与可选的
  `cloudflared` 仍然出现。
- `mount`：固定两个 token，`root` 指 `/` 所在文件系统，`data` 指 `XP_DATA_DIR` 所在文件系统，
  按文件系统 identity 去重。路径本身不进入标签，查询必须用 `mount="root"` / `mount="data"`。
  filesystem 的可读性也走 `xp_metrics_capability`：`metric` 取 `filesystem_bytes`、
  `filesystem_available_bytes`、`filesystem_inodes`、`filesystem_available_inodes` 之一，
  并附 `mount`。
- `metric`：固定可枚举的 measurement 名称，等于对应族名去掉 `xp_resource_` / `xp_runtime_`
  前缀（如 `memory_bytes`、`swap_free_bytes`、`pss_bytes`）；filesystem 的四个取值另带
  `mount`。同一个 measurement 只对应一个 `metric` 取值。
- `state`：`managed`、`not_managed`。

## 渲染规则

- 固定族顺序，每个 `# TYPE` 只出现一次，顺序冻结为：`xp_metrics_info` →
  `xp_metrics_sample_timestamp_seconds` → `xp_metrics_capture_suspended` → `xp_metrics_capability`
  → 7 个 `xp_resource_*` 单值族（`cpu_busy_percent`、`cpu_iowait_percent`、`load1`、
  `memory_bytes`、`memory_available_bytes`、`swap_bytes`、`swap_free_bytes`）→ 4 个 filesystem
  族（同样按此序）→ `xp_runtime_capability` → `xp_runtime_state` → 7 个 `xp_runtime_*` 值族
  （`cpu_percent`、`rss_bytes`、`pss_bytes`、`read_bytes_per_second`、
  `write_bytes_per_second`、`fd_count`、`thread_count`）。`xp_metrics_capability` 内先按
  measurement 名称输出 domain 行，再按 `mount`、measurement 名称输出 filesystem 行；其余族的
  每条序列都是单值。上文的样本块是节选，不是连续输出。
- `_total` 后缀只用于计数器；资源渲染器没有计数器，因此资源指标都是 gauge。
- 资源渲染器只输出 gauge；`/api/metrics` 追加的本地历史缓冲指标中
  `xp_history_buffer_dropped_oldest_total` 与 `xp_history_buffer_dropped_oldest_bytes_total`
  为 counter，其余 5 个缓冲指标为 gauge。
- 标签值转义 `\\`、`"`、`\n`；measurement 缺失即整条序列缺失。
- 序列数有结构性上限 128：五个运行时角色加两个 filesystem 时 108 条，四个角色加一个
  filesystem 的典型节点 85 条；单个集群的总量是「可抓取节点数 × 128」，随节点数线性增长。
- `mount` 取值固定为 `root` / `data`，所以单次响应的实际字节数只随 measurement 数值的十进制
  位数变化：典型节点约 8.3 KiB。渲染器仍对任意 `mount` 字符串保留 128 字节上限——超过时截断
  到 128 字节并追加 `#` 与该字符串 SHA-256 的前 4 字节（8 个十六进制字符），且截断发生在
  展示层转义之前（转义会把 `"` 或 `\\` 变成两个字节），渲染值最多
  `2 × 128 + 9 = 265` 字节。该上限只是渲染器不变量：当前唯一的采集器已把路径折叠成 token，
  永不触发截断。有限 `f64` 在绝对值 ≥ 1e18 或非零且 < 1e-4 时改用指数形式（exposition 同样
  接受），因此任何一条序列都不会在两端把上界花在数字位上。`mount` 取 265 字节、状态标签取
  `not_managed` 且每个值取最宽形式时实测 13543 字节，低于 13.5 KiB（13824 字节）的资源渲染冻结上界；
  `/api/metrics` 包含状态卡片与本地历史缓冲指标后的总响应上界为 46592 字节，由形态门禁在真实响应上断言。

## 本地历史缓冲指标

History Repository 已按 ADR 0062 移除。`/api/metrics` 仅增加以下固定、低基数指标（2 个 counter、
5 个 gauge），标签固定为
`store`（`uptime`、`resource`、`tcp`），不带 `node`、用户、membership、IP 或 Endpoint 标签：

1. `xp_history_buffer_entries`：当前缓冲条目数。
2. `xp_history_buffer_bytes`：当前缓冲字节数。
3. `xp_history_buffer_capacity_entries`：条目容量。
4. `xp_history_buffer_capacity_bytes`：字节容量。
5. `xp_history_buffer_dropped_oldest_total`：按最旧优先丢弃的累计条目数。
6. `xp_history_buffer_dropped_oldest_bytes_total`：按最旧优先丢弃的累计字节数。
7. `xp_history_buffer_last_drop_timestamp_seconds`：最近一次丢弃发生时的 Unix 秒，无丢弃时为 0。

这些序列是本地缓冲状态，不是业务历史导出；不提供历史区间、回放端点或独立回放凭据。
某个本地缓冲状态不可读时，该 `store` 的序列从本次抓取中省略，其余指标继续正常返回。
管理面可通过 `GET /api/admin/history-buffers` 与签名 internal local endpoint 读取同样的状态。
