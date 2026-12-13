# ADR 0051：客户端配置模型与控制协议

## 状态

Accepted（2026-12-13）。约束 S1 的 `--role core` 与 S3 的 daemon。

## 背景

`xp-proxy-core/src/control.rs` 的 `ProxySnapshot` 是入站语义：监听器、证书、成员、TLS 回落。
客户端需要的是「服务器规格 + 凭据 + 本地参数」，形状不同。同时 `core` 不读配置文件，只接受
控制协议下发的快照，因此配置文档与控制消息必须一起定义。

仓库已有的可复用形状：`ControlRequest { protocol_version, request_id, generation, operation }`、
`GenerationState` 十一态、以及 `encode_frame` / `decode_frame`（u32 大端长度 + JSON）。

## 决定

1. **配置是单份 JSON 文档**，路径 `/etc/xp-client/config.json`，`schema_version` 为整数，
   只由 daemon 读写；写入用临时文件 + rename 原子替换，权限 `0600`（对齐
   `src/cluster_metadata.rs` 的 `write_atomic` 与 `best_effort_chmod_0600`）。
2. **v1 不引入 uci**。uci 会成为第二份真源；init 脚本只传 `--config-dir`，网页与 LuCI 都走
   daemon 的 HTTP API。
3. **控制 socket 为 `/run/xp-client/core.sock`**（unix stream，`0600`，root），
   分帧复用 u32 大端长度 + JSON。
4. **消息形状照抄服务端**：`ClientRequest { protocol_version, request_id, generation, operation }`，
   操作为 `Prepare` / `Activate` / `Drain` / `Stop` / `Rollback` / `Status`；
   响应携带 `state`、`error` 与可选 `metrics`。
5. **`ClientSnapshot` 只含 core 需要的字段**：服务器规格与凭据、TUN 参数、连接与缓冲上限、
   DNS 上游与缓存容量、WAN 接口名。不含订阅、不含 UI 状态、不含历史。
6. **状态机复用 `GenerationState`**：`Prepare` 校验并构造，`Activate` 切换，`Drain` 停止接新流
   并等待存量流结束或到期，失败进 `Rejected` 或 `Failed`。
7. **凭据只进不出**：`Status` 响应与日志都不得回显密码、PSK、UUID；配置文件 `0600`；
   快照只在内存中。
8. **版本不匹配即拒绝**：两个角色都返回明确错误，不静默降级（对齐 REQ-PLANE-SPLIT）。

## 实施修正（S2–S5 落地）

- **配置模型扩展**：在 `server` 之外增加 `endpoints[]` 与 `selected`；`server` 保留为单端点
  兼容形态。`endpoints[]` 由订阅/URI 导入产生，`selected` 为空时取第一个端点。
  REALITY 客户端私钥单独存 `reality_private_key`，首次导入生成，不进入订阅内容。
- **daemon 监督 core**：procd 只启动 daemon；daemon 以 `current_exe()` 的启动时规范路径
  拉起 `--role core` 子进程。升级会替换该路径上的文件，因此安装路径在启动时固定，
  不能每次读 `/proc/self/exe`（rename 后它指向旧 inode）。
- **配置变更热生效**：daemon 把完整配置作为 `Prepare` 快照发给 core；core 解析、解析服务器
  地址、构造新 `Pool` 后进入 `Prepared`；`Activate` 用 `arc-swap` 原子替换。既有流保持旧池，
  新流使用新池，core pid 不变。文件落盘在 Activate 成功之后。
- **升级编排**：daemon 校验 SHA-256，写同目录 `.new`，停 core，`xp-client` → `.prev`，
  `.new` → `xp-client`，启动并轮询 `Status`。失败时 `.prev` 回滚并重启；报告
  `rolled_back`。校验和错误不触碰任何文件。
- **管理面**：内嵌单页（token 登录、状态、端点切换、导入、升级），HTTP API 为
  `/api/status|config|import|select|upgrade`，令牌首次启动生成并 `0600` 保存。
- **已知偏差**：订阅 URL 拉取未实现（只接受文本）；管理面默认监听配置地址而非仅回环；
  core 启动仍读一次 `config.json`，启动后的变更才完全走控制协议。

## 形状

```jsonc
// /etc/xp-client/config.json
{
  "schema_version": 1,
  "wan_iface": "wan",
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
  "dns": { "upstream": "1.1.1.1:53", "cache_entries": 512 },
  "server": {
    "address": "edge.example.com:443",
    "transport": { "kind": "reality", "server_name": "example.com",
                   "public_key": "…", "short_id": "…", "path": "/" },
    "user": { "uuid": "…" }
  }
}
```

```rust
pub struct ClientRequest {
    pub protocol_version: u16,
    pub request_id: String,
    pub generation: u64,
    pub operation: ClientOperation,
}

#[serde(rename_all = "snake_case", tag = "operation")]
pub enum ClientOperation {
    Prepare { snapshot: ClientSnapshot },
    Activate,
    Drain,
    Stop,
    Rollback { generation: u64 },
    Status,
}

pub struct ClientSnapshot {
    pub protocol_version: u16,
    pub generation: u64,
    pub server: ServerSpec,   // 与 xp-transport::TransportSpec 同构
    pub tun: TunSpec,
    pub limits: Limits,
    pub dns: DnsSpec,
    pub wan_iface: String,
}

pub struct ClientMetrics {
    pub active_flows: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub dns_cache_hits: u64,
    pub dns_upstream_errors: u64,
    pub last_error: Option<String>,
}
```

## 否决的备选

- **uci 作为权威配置**：与 JSON 形成两份真源，订阅缓存、schema 迁移都无法只靠 uci 表达。
- **复用 `ProxySnapshot`**：入站语义（监听器、证书、成员）与客户端无关，强行复用会让两边字段
  互相污染。
- **gRPC / protobuf**：仓库已有 JSON 长度分帧，引入 codegen 与运行时没有对应收益。
- **配置只存在控制 socket 上**：core 不落盘就无法在 daemon 缺席时重启，违反单一所有者。
- **配置与状态分两条 socket**：状态读取需要与配置切换同一把锁，拆开只会增加竞态面。

## 后果

- schema 升级需要迁移路径，照 `cluster_metadata` 的做法：读旧版本、迁移、写回新版本。
- daemon 必须先校验再下发；core 对非法快照回 `Rejected`，旧代继续服务。
- core 重启后由 daemon 重新下发同一份快照，配置不随进程消失。
- `metrics` 只在 `Status` 返回，`bytes_*` 跨重启的语义与 ADR 0047 的升级条款一致：
  要么持久化，要么显式清零并上报。

## 验证

- 版本不匹配时两个角色都拒绝，并给出可读错误。
- 非法快照（缺字段、端口越界）返回 `Rejected`，旧代仍在转发。
- `Status` 响应与日志中不出现任何凭据字段（用 grep 断言）。
- 配置文件写入在模拟崩溃下只留临时文件，正式文件保持旧内容。
- daemon 缺席时 core 继续转发已建立会话。
