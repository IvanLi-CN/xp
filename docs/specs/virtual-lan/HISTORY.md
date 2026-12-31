# 虚拟局域网与 macOS 逐网段路由挂载主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整架构取舍保留在 `docs/adr/`。规范正文仍以
> `./SPEC.md` 为准。

## Lifecycle / Compatibility

- 2026-12-27：新增主题 `virtual-lan`（`active`、`not started`），定义 XP 托管多虚拟局域网三层互
  通与 macOS 客户端逐异地网段路由表开关合同。
- 保持 [ADR 0053](../../adr/0053-managed-client-is-not-a-cluster-node.md) 边界：接入虚拟局域网的
  终端与 OpenWrt 网关仍为订阅消费者，不成为 Raft 成员或 **DesiredState Node**。
- 限定扩展 [ADR 0046](../../adr/0046-tun-entry-as-packet-seam.md) 与
  [ADR 0052](../../adr/0052-core-privilege-split.md)：Linux / OpenWrt 物理子网导出由 root
  `daemon` 托管每专网 `xpv*` 接口、经控制 socket `SCM_RIGHTS` 动态交付降权 `core`，配合
  OpenWrt `xp_vlan`（`xpv+`）zone、`pref 5200 lookup 101` 与独占 `table inet xp_client_vlan`
  完成导出转发，`core` 保持零 `CAP_NET_ADMIN`，既有 `xp` zone 与 `table 100` 保持不变。
- 保持 `GET /api/sub/{subscription_token}/xp-client` `schema_version: 1` 向后兼容：未携带合法
  `X-XP-Client-Peer-Key` 请求头时省略顶层 `virtual_lans` 字段，不影响既有路由器客户端；实施时
  需同步更新 `managed-client` 规范与夹具测试。
- 2026-12-29：完成向最新 `origin/main`（`3ff134f8`，PR #594 `desktop-mobile-client`）的基线对
  齐：补入 `ADR 0056` / `0057` 到 `./SPEC.md` `Related ADRs`，完成 `docs/specs/README.md`
  `[68]` / `[69]` 并列索引，并将 macOS 方案精确对齐到已落地的 `tun_helper.rs`（多会话扩展）、
  `UtunPacketIo`、`DARWIN_TUN_IPV4_ROUTES`、`delete_owned_split_route`、
  `detect_foreign_tun_route`、`10.0.0.0/30` 冲突避让、`SCDynamicStore` 临时 DNS、
  `MacosSystemProxyManager` `bypass_domains` 与 `keychain.rs`。

## Replacements / Background

- 关键架构取舍已记录于：
  - [ADR 0060](../../adr/0060-virtual-lan-packet-demux-and-hub-relay.md)：以每活跃专网独立 TUN
    接口规避 XNU 缺乏 `RTA_PREFSRC` 与 Linux 无地址 TUN martian 限制，复用宿主机 `xp-proxy` 既有
    监听端口承载协议 v5 三层中继，明确 Linux 隔离转发边界。
  - [ADR 0061](../../adr/0061-peer-key-enrollment-and-subnet-route-mounts.md)：在单条
    `subscription_token` URL 下通过 Ed25519 公钥上报、多节点候选扇出聚合与即时撤权收敛实现设备
    级强身份，并在 macOS 上解耦逐网段 `utunN` 挂载、区分易失路由与持久 `SCPreferences` 恢复及
    限定零 DNS 最高优先级保护豁免。
- 配套接口契约位于 `./contracts/wire-protocol.md` 与 `./contracts/http-apis.md`。
- 同步在 `GLOSSARY.md` 新增 **Virtual LAN**、**Virtual LAN Hub**（限定宿主机 `xp-proxy`）、
  **Virtual LAN Peer**、**Peer Candidate**、**Exported Subnet** 与 **Subnet Route Mount** 六项
  领域术语。

## Related Changes

- None

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
- `./contracts/wire-protocol.md`
- `./contracts/http-apis.md`
- `../openwrt-client/SPEC.md`
- `../managed-client/SPEC.md`
- `../desktop-mobile-client/SPEC.md`
