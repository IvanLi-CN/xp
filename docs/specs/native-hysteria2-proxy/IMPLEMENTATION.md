# Rust 原生 Hysteria2 数据面 实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些
> 细节散落到 PR / Git 历史里。

## Current Status

- Implementation: 已交付（release gate 未全部完成）
- Lifecycle: active
- Catalog note: listener、native client、探测、固定目标 TCP 出站、端口跳跃、Brutal 近似、
  masquerade proxy 与托管/自签证书。

## Implementation Coverage

- 协议原语：`crates/xp-proxy-core/src/hysteria2/{varint,frame,udp,obfs,auth,client}.rs`。
- 控制协议 v4 与 `ListenerSnapshot::Hysteria2`：`crates/xp-proxy-core/src/control.rs`。
- 数据面 listener：`crates/xp-proxy/src/hysteria2_listener.rs`、`hysteria2_h3.rs`、
  `brutal.rs`。
- 固定目标 TCP 出站：`crates/xp-proxy/src/outbound.rs` 的 `protocol: hysteria2`。
- XP 控制面：`src/domain/mod.rs`、`src/protocol.rs`、`src/state/endpoint_meta.rs`、
  `src/native_proxy_supervisor.rs`、`src/native_proxy_hysteria2.rs`。
- 订阅与探测：`src/subscription.rs`、`src/subscription/clash_proxy.rs`、`src/endpoint_probe.rs`。
- runtime 守卫：`src/ops/runtime.rs` 与 `src/ops/deploy.rs` 阻止带 Hysteria2 端点的节点切到
  Xray；`src/native_proxy_supervisor.rs` 只在 native runtime 下发布 Hysteria2 listener。
- 验收：`crates/xp-proxy/src/hysteria2_tests.rs` 覆盖 native client ↔ native listener 的
  TCP/UDP、Salamander、流量归属；设置 `HYSTERIA_BIN` 后运行官方 `app/v2.14.0` 双向互操作
  （官方 client → native listener、native client → 官方 server），均覆盖 TCP、UDP 与
  Salamander。

## Delivered

- QUIC v1 + TLS 1.3 + HTTP/3 + QUIC datagrams，ALPN `h3`。
- `userpass` 认证；按 `(user_id, endpoint_id)` fail-closed 授权、流量归属与封禁省略。
- TCP `0x401` stream relay 与 UDP datagram relay，含 UDP 分片重组。
- Salamander 在 QUIC UDP 包层生效；native client 与 listener 共用实现。
- 激活自检：有成员的 listener 走真实 QUIC/H3 认证、TCP echo 与 UDP echo；零成员 listener
  只 bind 并在 `Status.self_test_skipped` 报告。
- native client 用于激活自检与端点探测；`--outbound-config` 支持固定目标 TCP 出站。
- `xp-ops runtime switch --to xray` 与 `xp-ops deploy --runtime xray` 在存在 Hysteria2 端点时
  以 `hysteria2_endpoints_present` 失败且不改变 runtime。
- 端点创建要求所有 voter 广告 `admin.endpoint-hysteria2`。
- 端口跳跃：listener 直接绑定范围内每个 UDP 端口，单范围最多 128 个；不需要
  `CAP_NET_ADMIN` 或 nftables。
- 拥塞控制：默认 BBR；配置 `bandwidth` 时使用 Brutal 固定速率窗口近似。
- masquerade：`not_found`、`string`、`file`、`proxy` 均可用，proxy 响应体上限 2 MiB。
- 证书：managed 证书在每次握手重新读取；self-signed 由拥有该端点的节点用本地稳定密钥签发，
  只把证书与 pin 写入端点元数据，私钥留在节点数据目录并复制到
  `/var/lib/xp-hysteria2-tls/<endpoint_id>/` 供 listener 读取。
- `xp-ops init` 准备 `/var/lib/xp-hysteria2-tls`；TLS 文件与私有的 proxy 状态目录分开。

## v3↔v4 成对切换证据

- 环境：隔离的 Ubuntu 24.04.5 LTS x86_64 systemd 单节点。
- 构建：Rust 1.96.0、`cargo build --locked`（dev profile）；fixture 版本号不是发布标签。
- Web：两组二进制嵌入相同构建产物，源树为 `9971e291464672755b95a36e8b94f4c04b96a206`。

| Control protocol | 源提交                                     | `XP_BUILD_VERSION` |
| ---------------- | ------------------------------------------ | ------------------ |
| v3               | `1509cbd23e4f0411335a6351274e445c3bc556a0` | `3.99.3`           |
| v4               | `8c039cacfd45a0b6ac3fae35d97f9d5256843d8e` | `3.99.4`           |

| 产物                   | SHA-256                                                            |
| ---------------------- | ------------------------------------------------------------------ |
| v3 `xp`                | `f7036d0f63ec8133e7cb9bb5d510f2a769ad10f10a99ddd8fda271446312e501` |
| v3 `xp-ops`            | `f7c9b4d7efcc93e098dfe575c5fdfb524b2f7589427ffda4a1a7fd0101dcb7ac` |
| v3 `xp-proxy`          | `3c0d06036774c7a75e614db8199b738bc8603a29cb66fd0da143a02928eec0b7` |
| v4 `xp`                | `86f1fdd8cd5f08750ff4cca80401ebe3c776a141dd7c70fb64fb7ac1112e0d66` |
| v4 `xp-ops`            | `065d9e18b4c4493404390b604b354e8def7cc0ff05d246ddc80bf646f475b660` |
| v4 `xp-proxy`          | `86f140e0d8f61cea6fda8ee4dfe435b498db59728f784a880bf6a8e3c62b5913` |
| Xray（`v3.51.0` 资产） | `ba15b5b3658d3b89008d601e730859d06a5db3691320f0130fd91a37bc63412d` |
| cloudflared（同上）    | `da7861a2d917bfe5df2a622a192240748531ce208439b6f735dc6f366e0f0901` |
| 原证据脚本（历史）     | `aa2939d111352d08cf22be20c44295a1beb1ac7e4a7b3e7a53ca220c10611105` |

- 以下为原 v4 候选（`3.99.4`）的结果：
- **混配双向拒绝**：两个真实 proxy 都关闭外版 `Status` 请求，不返回响应。外层版本匹配但快照
  版本不同时拒绝 `Prepare`，active generation 不变。
- **已安装驱动直接跨版本**：两个方向均返回 `pair_cutover_required`，在跑的进程、PID 与二进制不变。
- **v3 → v4**：目标驱动完成替换，真实 `xp` 和 `xp-proxy` 用 v4 运行，SS2022 generation
  active，Xray 未启动。
- **v4 → v3，未写过 Hysteria2**：目标驱动完成替换；同一个 SS2022 端点 ID 随 v3 generation 恢复。
- **v4 → v3，创建并删除 Hysteria2 后**：**失败**。管理 API 已确认端点不存在；v3 读取 Raft WAL
  时仍遇到 `unknown variant hysteria2`，目标驱动报 `rollback_failed`。

## 回退准备与自签激活验证

同一隔离 systemd 环境使用上述 v3 二进制，以及基于 `8c039cac` 加本修复构建的 v4（`3.99.5`）。

| 修复候选产物 | SHA-256                                                            |
| ------------ | ------------------------------------------------------------------ |
| `xp`         | `25dc05778ac43f94f855df70604b5645dddc34fee61991c49f6ef7980e93b183` |
| `xp-ops`     | `fce97c7ece2630652e1122fca6e94371d725b1cb985e649c4caf3d651e9a45b4` |
| `xp-proxy`   | `0749621803dc5f037903147073b99bd51e49588c4e2df301d4cee44f7416a51b` |
| 证据脚本     | `4f342b2bda7a9e50515c8adee83f38898bd62fa6f3bf7a2d3ae71d2d8f116cac` |

在空白、可丢弃的 guest 中，以 root 运行[证据脚本](../../../scripts/testbox/native-control-pair.py)：

```sh
XP_DISPOSABLE_CI_HOST=1 python3 scripts/testbox/native-control-pair.py \
  /path/to/bin-v3 /path/to/fixed-bin-v4 /path/to/verified-runtime-assets
```

- 自签端点无需 Canary 即可发布。真实 membership 的激活自检用订阅证书 pin 完成 QUIC、TCP 和 UDP。
- 回退分别被有效端点、残留自动分配和保留 WAL 阻止；二进制与 PID 均不变。
- 预览和缺少 `--yes` 的申请不改 WAL；确认申请通过 Raft 快照和 purge 后返回 `ready: true`。
- 校验过的 v3 驱动完成成对回退，原有 SS2022 端点 ID 与测试用户保留。

这组证据不覆盖发布制品、OpenRC、多 voter 集群或失败后的自动恢复。

## Remaining Gaps

- **Brutal 精度**：quinn 的 pacer 不读取控制器 pacing rate，当前是固定速率窗口近似，不是官方
  Brutal 的逐包 pacing；未做吞吐门禁。
- **端口跳跃范围**：单范围上限 128；每个端口一个 QUIC endpoint，范围过大时资源开销线性增长。
- **masquerade proxy**：只转发路径与响应体，不转发客户端请求头；响应体上限 2 MiB。
- **self-signed 私钥**：私钥只保存在拥有节点的数据目录；文件丢失后激活失败，必须重新签发证书
  （PATCH `tls_mode` 或重建端点），不会静默换用新密钥。
- **Generation swap**：当前沿用 stop-all/start-all；每次快照变更会重建 QUIC endpoint 并断开现有
  连接，尚未实现 ADR 中的长连接热更新。
- **互操作矩阵**：官方 `app/v2.14.0` 双向、sing-box `v1.14.8`、Mihomo `v1.19.29`、
  `shoes 0.3.8` 与 `rsteria2 0.1.1` 已产生证据；外部二进制通过 `HYSTERIA_BIN`、
  `SING_BOX_BIN`、`MIHOMO_BIN`、`SHOES_BIN` 启用，`rsteria2` 以 dev-dependency 运行。
- **回退**：删除端点后还需移除自动分配并完成本地 Raft 快照与清理；不要手工改写 WAL。
- **容器**：容器继续 Xray-only，不服务 Hysteria2。
- **Mesh**：Hysteria2 不作为控制面 Mesh 传输。
