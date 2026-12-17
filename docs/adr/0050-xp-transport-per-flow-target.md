# ADR 0050：`xp-transport` 的按流目标 API

## 状态

Accepted（2026-12-13）。约束 S1 的模块抽取与 `xp-proxy` 改造。

## 背景

出站能力现在困在 bin-only 的 `xp-proxy` 里，且入口绑死单一目标：

- `Pool::relay(&self, local: TcpStream)`（`crates/xp-proxy/src/outbound.rs:319`）用
  `config.destination_host` / `config.destination_port` 编码 VLESS 请求头，调用方无法指定目标。
- `OutboundConfig` 定义在 `crates/xp-proxy/src/main.rs:88`，包含 `server_name`、`public_key`、
  `short_id`、`path`、`uuid`、`xmux` 与固定目标。

TUN 客户端每个流的目标都不同，因此抽取成库时必须把目标变成每次调用的参数。

## 决定

1. 新建 `crates/xp-transport`，把 `outbound`、`reality_tls`、`reality_stream`、`hysteria2_h3`
   从 `xp-proxy` 移入；`xp-proxy` 改为依赖它。`dial`、`xhttp_h2`、`hysteria2_target` 是服务端
   中继路径（监听器到目标），留在 `xp-proxy`；客户端需要自己的拨号器，见 ADR 0049 的接口绑定。
2. 唯一按流入口是 `Pool::connect(&self, target: &Target) -> Result<Flow, TransportError>`；
   `relay` 退化为 `connect` + `copy_bidirectional` 的便捷封装。
3. `Target { host: String, port: u16 }` 的 `host` 允许域名或 IP 字面量。VLESS 与 SS2022 的
   地址字段本来就支持域名类型，客户端 v1 传本地解析得到的 IP，不排除后续传域名。
4. 传输规格用闭集枚举 `TransportSpec::{Reality, Ss2022, Hysteria2}`，不用 trait 对象；
   变体数量固定，枚举让「不支持的能力」在编译期可见。
5. 错误在库边界收敛为 `TransportError`，内部继续用 `anyhow`；客户端按变体决定是否重试。
6. `DialOptions { bind_iface: Option<String> }` 随 `Pool::new` 传入，用于客户端自身出站绑定
   WAN 接口（ADR 0049）；`xp-proxy` 传 `None`，行为不变。
7. 连接复用语义不变：一个端点共享 h2 传输，每流一个请求；传输死亡时标记并按现有逻辑重拨。

## 形状

```rust
pub struct Target { pub host: String, pub port: u16 }

pub enum TransportSpec {
    Reality(Box<RealitySpec>),
    Ss2022(Ss2022Spec),
    Hysteria2(Hysteria2Spec),
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("unresolvable target: {0}")] Unresolvable(String),
    #[error("connect failed: {0}")] Connect(String),
    #[error("authentication rejected")] Auth,
    #[error("protocol error: {0}")] Protocol(String),
    #[error("transport closed")] Closed,
}

pub trait DuplexStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> DuplexStream for T {}
pub type Flow = Box<dyn DuplexStream>;

impl Pool {
    pub fn new(spec: TransportSpec, options: DialOptions) -> Result<Self, TransportError>;
    pub async fn connect(&self, target: &Target) -> Result<Flow, TransportError>;
    pub async fn relay(&self, local: TcpStream, target: &Target) -> Result<()>;
}
```

## 否决的备选

- **保留固定目标、另开一套客户端 API**：两条连接路径会各自演化，协议修复要改两处。
- **`Upstream` trait 对象**：三个变体是闭集，枚举足够；trait 对象还要处理 `async fn` 的
  对象安全问题。
- **把 API 放进 `xp-proxy-core`**：该 crate 是服务端数据面（监听器、快照、成员），出站拨号是
  另一种角色，塞进去会把服务端依赖拖进客户端。
- **每流新建 TCP 连接、不复用 h2**：改变现有性能特征，且服务端已按流解复用，没有收益。

## 后果

- `xp-proxy` 的 `relay` 调用点（`main.rs`、`ipv6_tests.rs`、`main_tests.rs`、
  `outbound_tests.rs`）都传目标；固定目标行为由 `serve_fixed_target` 保持，`run_hysteria2`
  也改为走同一个池，删除原先独立的 `Hysteria2Peer` 监听实现。
- 抽取会移动约六个模块，服务端回归依赖现有测试基线：`outbound_tests`、`ipv6_tests`、
  `ss2022_tests`、`hysteria2_tests` 必须在抽取前后都通过。
- `bind_iface` 需要 root 或 `CAP_NET_RAW`；只有客户端会设置，服务端保持 `None`。
- `bind_iface` 只覆盖 TCP 拨号（REALITY、SS2022）。Hysteria2 走 QUIC，底层
  `xp_proxy_core::hysteria2` 客户端没有 `SO_BINDTODEVICE`，因此两者互斥，而不是运行时才失败：
  `ClientConfig::validate` 拒绝同时带 `wan_iface` 和 hysteria2 端点的文档，报
  `{label}: hysteria2 cannot run with wan_iface set; clear wan_iface to use it`；导入时丢弃
  这类端点并在 `skipped` 里给出 `<name>: hysteria2 needs wan_iface cleared`。运维动作是清空
  `wan_iface`；包内默认配置写的是 `"wan"`，所以默认安装下 hysteria2 端点不可用。补齐需要给
  `xp_proxy_core::hysteria2::ClientConfig` 增加绑定选项。
- 服务端 `reality_tls::accept` 的 CertificateVerify 签名依赖 `rustls/aws_lc_rs`，因此该 crate
  必须开启 aws-lc-rs provider；客户端是否会把这份 C 依赖链进二进制，需在 S1 用体积实测确认。
- 客户端拿到的 `Flow` 是异步读写对象，flow 派发不需要知道底层是 XHTTP 还是 QUIC。
- `RealitySpec` 装箱（`Box<RealitySpec>`）只用于消除变体尺寸差，调用方仍是
  `TransportSpec::Reality(Box::new(spec))`，语义不变。

## 验证

- 抽取后 `cargo test -p xp-proxy` 60 passed，`xp-proxy` 的 `--outbound-config` 行为不变。
- `cargo test -p xp-transport` 17 passed：抽取基线加 `outbound_tests.rs` 的目标分类与租约用例，
  再加 `outbound_read_tests.rs` 的 4 个读半用例（`uploads_before_the_peer_answers`、
  `reassembles_a_split_response_header`、`rejects_a_truncated_response_header`、
  `rejects_an_invalid_response_header`）。读半单独成文件，是因为真实 Xray 在收到上传前不发响应，
  握手不能在一次 `connect` 里完成。
- 同池双目标由 `one_pool_routes_each_flow_to_its_own_target`
  （`crates/xp-proxy/src/outbound_tests.rs`）覆盖：进程内起一个 REALITY 监听和两个本地源站，
  同一个 `Pool` 上的两条流各带自己的 `Target`，分别读到 `alpha` 与 `bravo`，并断言只建立了
  一条传输。它不依赖 Xray，也不依赖 e2e fixture。
- 真实 Xray 互通由 `xp-proxy-perf` 工作流覆盖，不属于单元测试：`interop.py` 18 个用例
  （inbound/outbound × 并发 1/8/64 × latency/upload/download），`address_family.py --peer xray`
  8 个用例（2 个方向 × 2 个传输地址 × 2 个目标地址）。
- 客户端侧：`connect` 返回的 `Flow` 能被 `copy_bidirectional` 直接使用。
