# ADR 0051：客户端配置模型与控制协议

## 状态

Accepted（2026-12-13）。约束 S1 的 `--role core` 与 S3 的 daemon。DNS 字段、校验与
`dns` 变更需要重启的条款由 [ADR 0062](0062-client-mihomo-dns-and-sniffing.md) 部分取代；
其余配置模型与控制协议继续有效。

## 背景

`xp-proxy-core/src/control.rs` 的 `ProxySnapshot` 是入站语义：监听器、证书、成员、TLS 回落。
客户端需要的是「服务器规格 + 凭据 + 本地参数」，形状不同。同时 `core` 不写配置文件，启动时
读取一次 daemon 落盘的文档，因此配置文档与控制消息必须一起定义。

仓库已有的可复用形状：`ControlRequest { protocol_version, request_id, generation, operation }`、
十一态 `GenerationState`，以及 u32 大端长度前缀 + JSON 的分帧。

## 决定

1. **配置是单份 JSON 文档**，路径 `/etc/xp-client/config.json`，`schema_version: 1`。daemon 是
   唯一写入者，core 启动时读一次。保存走一个进程级锁、同目录的每进程暂存文件
   `.config.json.<pid>.tmp`（`0600`）、`sync_all`、一次原子 `rename`，随后对目录 `fsync`；
   失败的保存删除自己的暂存文件。
2. **v1 不让 uci 成为配置真源**。`/etc/config/xp-client` 只放进程与打包侧旋钮（`enabled`、
   `listen`、配置与控制 socket 路径、策略路由与 DNS VIP），init 脚本传
   `--role`、`--config`、`--control-socket`、`--listen`；端点与 DNS 的唯一真源是 JSON 文档。
   没有 `--config-dir` 参数。
3. **控制 socket 为 `/run/xp-client/core.sock`**（unix stream）：目录以 `0700` 创建，
   socket 为 `0600`；帧是 4 字节大端长度前缀（上限 1 MiB）后接 JSON。目录权限与属主由
   ADR 0052 决定 6 取代：`/run/xp-client` 归 `xp-client` 账户所有（`0750`），socket 由 core 绑定。
4. **线上形状**：请求为
   `{"protocol_version": u32, "request_id": u64, "operation": {"kind": "<name>", ...}}`，
   `operation` 以 `tag = "kind"` 区分，取 `status`、`prepare {snapshot}`、
   `activate {generation}`、`drain`、`stop`、`rollback {generation}`。应答为
   `{protocol_version, version, pid, request_id, generation, state, ok, error?, metrics?}`。
   v1 的 `drain` 与 `rollback` 直接拒绝（`drain is not implemented` /
   `rollback is not implemented`），不假装成功。
5. **`prepare` 暂存快照并返回代次**：`snapshot` 是完整的配置文档（与 `config.json` 同构），
   core 反序列化为 `ClientConfig`，取 `active_server()`、解析服务器地址、构造新 `Pool`；应答
   里的 `generation` 是这次暂存的代次（每次 `prepare` 递增的单调计数）。`activate` 必须携带
   完全相同的值，更新的一次 `prepare` 会让旧的失效，报
   `generation N is stale: snapshot M is pending`。订阅记录随文档一起到达，core 不解释它。
6. **状态机有七个状态**：`idle` / `prepared` / `active` / `draining` / `stopped` / `rejected` /
   `failed`，命名对齐服务端的 `GenerationState`。`prepare` 校验并构造后进 `prepared`，
   `activate` 切换后进 `active`，`stop` 进 `stopped`，非法快照进 `rejected`；v1 不产生
   `idle`、`draining`、`failed`。
7. **凭据只进不出**：`status` 响应与日志都不得回显密码、PSK、UUID；配置文件 `0600`；快照
   只在内存中。
8. **版本不匹配即拒绝**：协议版本是 `u32`（当前 1）；core 对不匹配的版本返回
   `protocol_version N unsupported`，不静默降级（对齐 REQ-PLANE-SPLIT）。

## 实施修正（S2–S5 落地）

- **配置模型扩展**：在 `server` 之外增加 `endpoints[]` 与 `selected`；`server` 保留为单端点
  兼容形态。`endpoints[]` 由订阅/URI 导入产生，`selected` 为空时取第一个端点。客户端 X25519
  私钥存 `reality_private_key`，首次导入时生成；导入的端点把它复制进自己的
  `transport.private_key`。每个端点的 `transport` 自带凭据，文档没有顶层 `user` 对象，也没有
  `public_key` 字段（服务端公钥是 `server_public_key`）。
- **daemon 监督 core**：procd 只启动 daemon；daemon 以 `current_exe()` 的启动时规范路径拉起
  `--role core` 子进程。升级会替换该路径上的文件，因此安装路径在启动时固定，不能每次读
  `/proc/self/exe`（rename 后它指向旧 inode）。core 在 Linux 上设置
  `prctl(PR_SET_PDEATHSIG, SIGTERM)`，daemon 退出时 core 随之退出，由 procd 重建整对进程。
- **配置变更热生效**：daemon 把完整配置作为 `prepare` 快照发给 core；core 校验、解析服务器
  地址、构造新 `Pool` 后进入 `prepared`；`activate` 用 `arc-swap` 原子替换。既有流保持旧池，
  新流使用新池，core pid 不变。文件落盘在 `activate` 成功之后。
- **升级编排**：daemon 校验 SHA-256，把候选写成同目录 `.new` 并设为 `0755`，复制安装路径到
  `.prev`，停止 core，用一次原子 `rename` 覆盖安装路径（路径不会缺席），启动 core 并轮询
  `status` 直到核心应答。失败时恢复 `.prev` 并重启；恢复后的核心重新应答才报告
  `rolled_back: true`。
  校验和不匹配不触碰任何文件。升级锁被持有时 core 监视器不退出 daemon，坏的首启走到回滚。
- **管理面**：内嵌单页（token 登录、状态、端点切换、订阅导入、升级），HTTP API 为
  `/api/login|status|config|import|subscription|select|upgrade`，令牌首次启动生成并 `0600`
  保存。页面每 2 s 轮询 `/api/status`，不用 SSE；默认监听 `127.0.0.1:6170`。管理连接最多
  64 条并发，每条须在 10 s 内交完请求（未认证的连接同样受限）。响应带逐响应 nonce 的 CSP
  （`default-src 'none'`、`connect-src 'self'`），订阅来源的字符串进入 DOM 前一律转义。
  页面明示 v1 只代理 TCP。
- **`PUT /api/config` 的诚实回报**：先校验文档，拒绝仍带 `***` 脱敏标记的请求
  （`<path> still holds the *** placeholder`）；`tun`、`limits`、`wan_iface` 变更时
  返回 `restart_required` 列出这些字段；`dns` 与 `sniffer` 按 ADR 0062 随
  `Prepare`/`Activate` 热切换。
- **已知偏差**：core 启动时仍读一次 `config.json` 建立初始池，启动后的变更才完全走控制协议；
  `tun`、`limits`、`wan_iface` 的变更需要重启进程才对 core 生效。

## 校验边界

加载与 `PUT /api/config` 都执行这组校验；越界直接报错，不落盘。

| 字段                     | 规则                                                                |
| ------------------------ | ------------------------------------------------------------------- |
| `schema_version`         | 必须等于 1                                                          |
| `tun.name`、`wan_iface`  | 非空、短于 16 字节、不含 `/`、空格、制表符或 NUL，且不是 `.` / `..` |
| `tun.mtu`                | 576..=9000                                                          |
| `limits.max_connections` | 1..=10000                                                           |
| `limits.tcp_buffer_kib`  | 4..=1024                                                            |
| `dns`、`sniffer`         | 字段、校验与热重载语义见 ADR 0062                                   |
| `selected`               | 非空时必须解析到某个端点，不得静默回退                              |

## 形状

`/etc/xp-client/config.json`：

```json
{
  "schema_version": 1,
  "wan_iface": "wan",
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
  "dns": {
    "enhanced-mode": "redir-host",
    "nameserver": ["223.5.5.5:53"],
    "fallback": ["1.1.1.1:53"],
    "cache-max-size": 512
  },
  "endpoints": [
    {
      "id": "edge",
      "name": "edge",
      "server": {
        "address": "edge.example.com:443",
        "transport": {
          "kind": "reality",
          "server_name": "example.com",
          "server_public_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
          "private_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
          "short_id": "0123456789abcdef",
          "path": "/xp-xhttp",
          "uuid": "00000000-0000-0000-0000-000000000000"
        }
      }
    }
  ],
  "selected": "edge",
  "reality_private_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
}
```

`prepare` 的 `snapshot` 就是上面的完整文档，应答里的 `generation` 是这次暂存的代次。
`activate` 必须把那个值带回来：

```json
{"protocol_version": 1, "request_id": 7, "operation": {"kind": "activate", "generation": 2}}
```

成功应答：

```json
{
  "protocol_version": 1,
  "version": "0.1.0",
  "pid": 1234,
  "request_id": 7,
  "generation": 2,
  "state": "active",
  "ok": true
}
```

```rust
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Deserialize)]
struct ClientRequest {
    protocol_version: u32,
    request_id: u64,
    operation: Operation,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Operation {
    Status,
    Prepare { snapshot: serde_json::Value },
    Activate { generation: u64 },
    Drain,
    Stop,
    Rollback { generation: u64 },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationState {
    Idle,
    Prepared,
    Active,
    Draining,
    Stopped,
    Rejected,
    Failed,
}

pub struct StatusReply {
    pub protocol_version: u32,
    pub version: String,
    pub pid: u32,
    pub request_id: u64,
    pub generation: u64,
    pub state: GenerationState,
    pub ok: bool,
    pub error: Option<String>,
    pub metrics: Option<MetricsSnapshot>,
}
```

`metrics` 只在 `status` 应答里出现，字段为 `uptime_seconds`、`connections_active`、
`connections_total`、`bytes_from_lan`、`bytes_to_lan`、`bytes_from_flow`、`dns_queries`、
`dns_dropped`、`packets_from_lan`、`packets_to_lan`、`syns_seen`。

## 否决的备选

- **uci 作为权威配置**：与 JSON 形成两份真源，订阅缓存、schema 迁移都无法只靠 uci 表达。
- **复用 `ProxySnapshot`**：入站语义（监听器、证书、成员）与客户端无关，强行复用会让两边字段
  互相污染。
- **gRPC / protobuf**：仓库已有 JSON 长度分帧，引入 codegen 与运行时没有对应收益。
- **配置只存在控制 socket 上**：core 重启需要一份磁盘上的初始文档，否则 procd 重建时没有池可建。
- **配置与状态分两条 socket**：状态读取需要与配置切换同一把锁，拆开只会增加竞态面。

## 后果

- schema 升级需要迁移路径，照 `cluster_metadata` 的做法：读旧版本、迁移、写回新版本。
- daemon 必须先校验再下发；core 对非法快照回 `rejected`，旧代继续服务。
- core 重启后从 `config.json` 重建初始池；daemon 之后的写入经 `prepare`/`activate` 下发，
  配置不随进程消失。
- `metrics` 只在 `status` 返回，`bytes_*` 跨重启的语义与 ADR 0047 的升级条款一致：
  要么持久化，要么显式清零并上报。

## 验证

- 版本不匹配时 core 拒绝请求并返回可读错误（`protocol_version N unsupported`）。
- 非法快照（缺字段、端口越界）返回 `rejected`，旧代仍在转发。
- `status` 响应与日志中不出现任何凭据字段（用 grep 断言）。
- 保存失败时暂存文件被删除，正式文件保持旧内容，不出现半份文档。
- daemon 退出（含被 `KILL`）时 core 随之退出，不留下孤儿；procd 重建整对进程。
- `PUT /api/config` 收到带 `***` 的文档时返回 400 且不落盘；`tun`、`limits`、`wan_iface` 变化时
  返回 `restart_required`；`dns`/`sniffer` 变化随控制协议热切换。
