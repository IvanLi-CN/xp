# Virtual LAN HTTP 与投影契约

> 本文是 `docs/specs/virtual-lan/SPEC.md` 的配套接口契约，定义订阅拉取请求头、投影 JSON 兼容
> 形状、多节点 **Peer Candidate** 聚合、管理端路由与结构化错误码。

## 1. 客户端投影拉取请求头

沿用既有入口 `GET /api/sub/{subscription_token}/xp-client`：

- `X-XP-Client-Peer-Key`：客户端本机生成的 32 字节原始 Ed25519 公钥，使用无填充 base64url 编码
  （固定 43 个 ASCII 字符）。缺失或畸形不得导致订阅拉取失败，仅跳过候选登记并省略 `virtual_lans`。
- `X-XP-Client-Peer-Name`：可选 UTF-8 设备显示备注，去除首尾空白后最多保留 64 个字符。
- `X-XP-Client-Version`：沿用既有客户端版本头，供候选设备聚合视图记录版本（缺失时记为
  `"unknown"`）。

## 2. 投影 JSON 向后兼容性（`schema_version: 1`）

- **未携带或携带畸形 `X-XP-Client-Peer-Key`**：响应必须**省略**顶层 `virtual_lans` 字段
  （`skip_serializing_if = "Option::is_none"`），保持既有 5 个顶层字段与 `projection-v1.json`
  及旧版路由器客户端完全一致。
- **携带合法 `X-XP-Client-Peer-Key`**：响应必须包含顶层 `virtual_lans` 数组（设备未获准或已被吊
  销时为 `[]`，作为权威撤权结果）。`generation` 的 SHA-256 摘要必须覆盖含 `virtual_lans` 在内的
  完整渲染文档，确保仅变更组网拓扑时也能触发客户端更新。
- 实施阶段保持 `docs/specs/managed-client/fixtures/projection-v1.json` 为无公钥头五键旧夹具，
  并新增带公钥头的 `projection-v1-vlan.json` 夹具（在 `src/http/client_projection_tests.rs` 执
  行双夹具断言），同时同步更新 `docs/specs/managed-client/SPEC.md`。

### `virtual_lans[]` 元素字段

```json
{
  "cluster_id": "cluster-main",
  "user_id": "user-alice",
  "vlan_id": "vlan-home",
  "name": "Home LAN",
  "virtual_ipv4_cidr": "100.64.10.0/24",
  "virtual_ipv6_cidr": "fd7a:115c:a1e0:10::/64",
  "peer_id": "peer-macbook",
  "virtual_ipv4": "100.64.10.2",
  "virtual_ipv6": "fd7a:115c:a1e0:10::2",
  "hub_node_id": "node-hk-1",
  "hub_endpoint_ids": ["ep-xhttp-1", "ep-hy2-1"],
  "exported_subnets": [{ "cidr": "192.168.31.0/24", "snat_mode": "masquerade" }],
  "remote_subnets": [{ "cidr": "10.10.0.0/24", "label": "office", "peer_id": "peer-office" }],
  "payload_mtu": 1380
}
```

- `cluster_id`、`hub_node_id`、`user_id`、`vlan_id` 供客户端按 `wire-protocol.md` 构造
  Ed25519 挑战握手签名 transcript。
- `virtual_ipv4_cidr` / `virtual_ipv6_cidr` 与 `virtual_ipv4` / `virtual_ipv6` 均允许为 `null`，
  但至少一个地址族非空，且本机 `virtual_ip*` 与所属 `virtual_ip*_cidr` 必须同族匹配。
- `hub_endpoint_ids` 仅收录该用户在 `hub_node_id` 上持有 **Membership** 且实际可用的承载端点
  （仅限 `VLESS + REALITY + XHTTP` 与 `Hysteria2`，排除 `vision_tcp`、`SS2022`、实际拨号主机为
  空的条目——与 `src/http/subscription_routes.rs` 一致，`Hysteria2` 取
  `advertise_host.unwrap_or(node.access_host)`，其余取 `node.access_host`——及 `Unsupported` 条
  目），按确定性键 `(protocol_priority: XHTTP=0 < Hysteria2=1, endpoint_id asc)` 排序以保证
  `generation` 稳定。若该数组为空，客户端必须挂起并卸载该专网接口与路由、标记
  `missing_hub_membership` 降级状态，不得空转黑洞。
- 投影 JSON 的自身 `exported_subnets[]` 固定为 `{ cidr, snat_mode }`（控制面可选的 `label` 仅
  投影至其他成员的 `remote_subnets[].label`，缺省回退至导出 Peer 的 `name`），保证
  `projection-v1-vlan.json` 严格键断言无歧义。
- `snat_mode` 仅取 `masquerade`（默认）或 `preserve_source`。

## 3. 多节点 **Peer Candidate** 登记与扇出聚合

- 每个节点进程内维持有界候选注册表：单用户最多 `32` 条、单节点全局最多 `4096` 条、保留 `30` 天
  （超出时按最旧 `last_seen_at` 淘汰）。
- `GET /api/admin/virtual-lans/candidates` 与
  `GET /api/admin/users/{user_id}/vlan-candidates`（未知 `user_id` 返回 `404`）通过签名内部路由
  `GET /api/admin/_internal/virtual-lans/candidates`（经 `mesh-v2` / Public HTTPS，单节点超时
  `5s`、响应上限 `1 MiB`）向全部 **Registered Cluster Node** 扇出查询：
  - 按 `(user_id, public_key)` 去重合并，保留最新的 `last_seen_at`、备注与版本，并汇总
    `observed_node_ids[]`；
  - 若部分节点不可达，返回已收集的候选集合并在 `unreachable_nodes[]` 中显式列出失联节点 ID。

## 4. 管理端 CRUD 接口与约束

- `GET /api/admin/virtual-lans` / `POST /api/admin/virtual-lans`
  - 创建时要求 `vlan_id` 符合 `[a-z0-9][a-z0-9_-]{0,63}`，`virtual_ipv4_cidr` 前缀 `<= /29`
    （保留网络地址与广播地址）和/或 `virtual_ipv6_cidr` 前缀 `<= /120`，`payload_mtu` 位于
    `1280..=1400`（默认 `1380`）。
- `GET /api/admin/virtual-lans/{vlan_id}`
- `PATCH /api/admin/virtual-lans/{vlan_id}`
  - 可改字段：`name`、`payload_mtu`（`1280..=1400`）、`hub_node_id`（实时校验
    `ingress.vlan-hub-v1`，亦作为永久失联 Hub 的迁移退场路径），以及新增此前未启用的第二地址族
    CIDR；缩容或变更已启用地址族的 CIDR 返回 `400`。
  - 新增第二地址族 CIDR 时，控制面按 `peer_id asc` 顺序为全部存量 Peer 原子补配新 CIDR 内最低
    未占用主机地址（主机容量不足时返回 `409`）。
  - 迁移 `hub_node_id` 时仅强制校验新 Hub 实时 `ingress.vlan-hub-v1`（不阻断存量 Peer 用户在
    新 Hub 暂缺兼容 **Membership** 的迁移），响应附加
    `peers_missing_hub_membership: [peer_id, ...]`，受影响 Peer 进入 `missing_hub_membership`
    降级态。
- `DELETE /api/admin/virtual-lans/{vlan_id}`
- `POST /api/admin/virtual-lans/{vlan_id}/peers`
  - 请求体：`{ user_id, public_key, name?, virtual_ipv4?, virtual_ipv6?, exported_subnets? }`，
    每条导出子网为 `{ cidr, label?, snat_mode? }`；支持从候选选择或手动粘贴 `public_key`。
  - 已启用地址族省略 `virtual_ipv4` / `virtual_ipv6` 时自动分配最低未占用主机地址（避开网络与广
    播地址）；`remote_subnets[].label` 优先取导出子网的 `label`，缺失时回退至 Peer 的 `name`。
  - 同一专网内不同 Peer 的 `exported_subnets` 不得相互重叠；所有 `exported_subnets` 禁止包含
    `0.0.0.0/0`、`::/0`、回环、链路本地、组播或未指定前缀。
- `PATCH /api/admin/virtual-lans/{vlan_id}/peers/{peer_id}`：调整成员名称、虚拟 IP 或
  `exported_subnets[]`。
- `DELETE /api/admin/virtual-lans/{vlan_id}/peers/{peer_id}`：仅将该设备移出指定 **Virtual LAN**。
- `POST /api/admin/users/{user_id}/vlan-peers/revoke-key`：按 `public_key` 原子吊销该设备在全部
  **Virtual LAN** 中的准入记录，无需轮换 `User.subscription_token`。
- 节点删除的 Hub 引用校验必须下沉至 `src/state/membership_operation.rs` 的
  `BeginMembershipOperation { kind: RemoveNode }`（在任何 Raft 成员移出前返回
  `virtual_lan_hub_assigned`，统一覆盖 `admin_delete_node`、`unreachable_voter_eviction.rs`、
  `stale_learner_retirement.rs` 与 `membership_restore.rs`），在 `src/state.rs` `DeleteNode` 保
  留纵深校验，并新增 `ensure_virtual_lan_hub_mutation_is_allowed` 拒绝在活跃 `RemoveNode` 期间
  指派目标节点为 Hub（`NodeLifecycleOperationActive`）。

## 5. 结构化错误码

HTTP 接口统一返回 `ApiError::new(code, status, message)` JSON；`xp-ops` CLI 以
`<code>: <detail>` 前缀输出（运行时守卫退出码 `2`，降级预检退出码 `7`）。新增 `DomainError`
变体（`VirtualLanHubAssigned`、`UserMissingHubMembership`、`PeerKeyOwnedByOtherUser`、
`VirtualCidrOverlap` 与 `SubnetFamilyMismatch`）必须同步在 `src/http/mod.rs`
（`impl From<StoreError> for ApiError`）与 `src/raft/app.rs`（`fn map_store_error`）中显式映射
（参照 `ResourcePolicyConflict -> "revision_conflict"`），确保 Leader 直连与 Follower 转发的
Raft 写请求均返回下列精确错误码而非泛型 `"conflict"` / `"invalid_request"`：

- `coordinated_upgrade_required`（HTTP `409`）：当前集群任一在线 Raft Voter 未上报
  `admin.virtual-lan-v1`。
- `staged_join_capability_unavailable`（HTTP `503`）：当前集群存在不可达且无有效 `<= 24h` 能力
  报告的 Raft Voter，无法完成 `admin.virtual-lan-v1` 预检。
- `hub_node_not_eligible`（HTTP `409`）：目标 `hub_node_id` 为容器节点、非 `xp-proxy` 运行时、
  不可达或未实时上报 `ingress.vlan-hub-v1`。
- `virtual_lan_hub_assigned`（HTTP `409` / CLI `2`）：删除仍担任 Hub 的节点或将其切换至
  `xray` 运行时。
- `virtual_lan_state_unreadable`（CLI `2`）：`xp-ops` 运行时切换预检无法读取持久化状态。
- `virtual_lan_downgrade_not_ready`（HTTP `409` / CLI `7`）：降级前 Raft 状态、快照或 WAL 仍含
  专网数据。`POST /api/admin/_internal/raft/prepare-virtual-lan-downgrade` 显式返回
  `ApiError::new("virtual_lan_downgrade_not_ready", StatusCode::CONFLICT, ...)`；
  `xp-ops xp prepare-virtual-lan-downgrade` 显式映射该 `409` 与残留错误为退出码 `7` 与前缀
  `virtual_lan_downgrade_not_ready:`（不走 `internal_json_request` 泛化退出码 `5`）；
  `src/ops/upgrade/control_cutover.rs` 扩展为拦截 `version < 5` 与省略探针 `None`，同样返回
  退出码 `7` 与前缀 `virtual_lan_downgrade_not_ready:`。
- `user_missing_hub_membership`（HTTP `409`）：审批加入时该用户在目标 Hub 无兼容可用端点成员。
- `peer_key_owned_by_other_user`（HTTP `409`）：同一 `public_key` 已被集群中另一 `User` 绑定。
- `virtual_cidr_overlap`（HTTP `409`）：同族 `virtual_ip*_cidr` 或同专网 `exported_subnets` 重
  叠。
- `subnet_family_mismatch`（HTTP `400`）：`exported_subnets` 地址族缺少对应族虚拟地址分配。
