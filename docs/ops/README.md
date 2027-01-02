# Ops: host-managed and container deployments

This directory contains traditional host-managed service examples and the single-image
Docker deployment guide.

- Host-managed services (systemd/OpenRC): this document
- Single-image Docker runtime: `docs/ops/docker.md`
- Owner-facing Docker deployment walkthrough: `docs/ops/docker-deployment-guide.md`

## Supported deployment matrix

`xp` is expected to remain deployable across these owner-facing environments:

| Deployment shape            | Runtime manager              | Status          | Typical node class                                          | Notes                                                                                                                             |
| --------------------------- | ---------------------------- | --------------- | ----------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| Host-managed service node   | systemd                      | fully supported | host-managed service node with init-managed ingress runtime | `xp`, `xray`, and `xp-proxy` are installed; one selected ingress runtime plus optional `cloudflared` are start-managed by systemd |
| Host-managed service node   | OpenRC                       | fully supported | host-managed service node with init-managed ingress runtime | `xp`, `xray`, and `xp-proxy` are installed; one selected ingress runtime plus optional `cloudflared` are start-managed by OpenRC  |
| Single-image container node | Docker Compose / OCI runtime | fully supported | official single-image container node                        | `xp-ops container run` owns bootstrap/join, child process supervision, and missing endpoint bootstrap                             |

Current support boundaries that operators must know:

- Host-managed automation in `xp-ops` currently recognizes Arch/Debian/Ubuntu/RHEL-family/Alpine distro families. Historical CentOS 7 / RHEL-family host-managed nodes are first-class host-managed targets and should use the host-managed deployment / upgrade paths in this document.
- Resource Monitoring stores bounded minute Rollups, policy, alert state, and capture gaps in
  `${XP_DATA_DIR}/resource_metrics.sqlite3`. Host-managed systemd/OpenRC upgrades must preserve
  this file together with `history.sqlite3` and `uptime.sqlite3`; Docker/Compose operators must
  mount the complete `XP_DATA_DIR` volume across image replacement.
- Resource Monitoring is additive and Linux-only: host-managed nodes report `resource_domain=host`,
  official single-image containers report `resource_domain=cgroup`, and older or unsupported nodes
  remain available with `admin.resource-monitoring=unsupported`. Missing `/proc`, cgroup, PSS, or
  I/O fields report capability reason codes; no root daemon, shell, external `ping`, PID scan, or
  automatic restart is introduced. The existing alert stream additionally reports XP process PSS
  at fixed 28 MiB warning / 32 MiB critical thresholds after one minute; alerts never restart XP.
  Host-managed snapshots report the active ingress role (`xray` or `xp_proxy`) instead of a stopped
  Xray slot; current consumers opt in with `role_set=ingress-runtime-v1`. `xp_proxy` history is
  gated on every Raft member and every ready history repository advertising
  `admin.resource-monitoring.xp-proxy-role-v1`; policy overrides use a voter barrier. A rolling
  upgrade therefore keeps old repositories and voters decodable.
  Once the local `resource_metrics.sqlite3` contains `xp_proxy` history keys, rolling back to a
  build without the role decoder is unsupported; restore a pre-upgrade Resource Store backup.
- Feature delivery must not be container-only. Runtime contracts such as managed-default endpoint reconcile, VLESS HTTPS canary fallback, Mihomo relay URL generation, and upgrade-time auto-adoption must behave the same way once a node is running, regardless of whether the node is host-managed or container-managed.
- Custom VLESS XMUX subscription settings require every Raft member to support
  `admin.endpoint-vless-xmux-settings-v1`.
  Complete a rolling upgrade and use the current leader before changing them.
  The change is rejected while membership work is active.
  Once any custom policy exists, an older XP cannot join or be restored into the cluster.
  A restore target must acknowledge the capability through its signed control-plane endpoint.
  Before downgrading to an unsupported XP, PATCH each configured VLESS endpoint with
  `mihomo_xmux: null` on the leader.
  Confirm every endpoint no longer contains the field on every node.
  Refresh client subscriptions.
  A predecessor cannot preserve this metadata.
- Host-managed `xp-proxy` nodes serve managed-default and custom SS2022 endpoints
  (`2022-blake3-aes-128-gcm`, TCP and UDP) alongside VLESS; the selected runtime decides the
  native owner, so an endpoint kind never implies a runtime. Container nodes stay Xray-only and
  never advertise native capability.
- Managed-default endpoint ports are cluster-owned after creation or auto-adoption.
  `XP_DEFAULT_VLESS_PORT` and `XP_DEFAULT_SS_PORT` only bootstrap a missing endpoint; changing or
  removing those env values does not reconfigure or delete an existing endpoint.
- When a deployment environment needs manual intervention, document the exact branch and operator steps instead of implying the generic path will work.

## Native proxy data plane boundary

The released `xp-proxy` binary is part of the host-managed ingress runtime. `xp-ops deploy` installs
it alongside `xray` and verifies the download against the XP release `checksums.txt`; `xray` comes
from `XTLS/Xray-core` and `cloudflared` from the distro or Cloudflare, so neither uses that file.
A node upgraded by a release that predates the asset keeps its persisted runtime and only logs a
warning; `xp-ops install --only xp-proxy` treats the same absence as a hard error, and the
`xp-proxy` binary is never installed without a matching `checksums.txt` entry. A fresh `deploy`
of such a release fails with `capability_missing` and requires an explicit `--runtime xray`; the
deploy runtime selection is only persisted after the selected runtime binary exists.
Installing the binary or service asset does not change traffic ownership. A new host-managed
node deployed by `xp-ops deploy` selects the `xp-proxy` runtime by default; every existing node
keeps the runtime it already selected. An existing node without a persisted runtime state keeps
its legacy Xray choice, so deploy and upgrade never flip it. Changing an existing node requires
an explicit `xp-ops runtime switch --to <xray|xp-proxy> --yes`: that operation stops XP and both
possible ingress services, verifies the old owner is stopped, starts exactly one selected
runtime, starts XP only after the selected service is ready, and makes boot enablement match the
selected runtime.

The VLESS XHTTP production design is recorded in
[the native proxy SPEC](../specs/native-vless-xhttp-proxy/SPEC.md) and
[ADR 0031](../adr/0031-native-vless-xhttp-data-plane.md). Its release gate requires all of the
following at once:

- an explicit endpoint native owner marker and a verified node capability;
- an independently managed `xp-proxy` service with protected control socket and ready status;
- a durable XP generation, complete snapshot, active listener set and local protocol/fallback
  self-test;
- proof that Xray, the XP admin listener, Tunnel and every other registered owner have released
  the same endpoint port;
- fixed Xray `26.3.27` and Mihomo `v1.19.29` interoperability evidence plus Agent VM service,
  upgrade, rollback, resource and security evidence.

Endpoint ownership follows the node's selected runtime: managed-default VLESS XHTTP and SS2022
endpoints are native on an `xp-proxy` node and remain Xray-owned on an `xray` node. Native and Xray
must never bind the same port. A native process crash, missing socket, stale snapshot, unknown
control response or failed readiness check does not automatically switch the endpoint to Xray; the
endpoint stays stopped/failed until an explicit, audited owner operation completes.

### Native SS2022 data plane

Host-managed 节点选择 `xp-proxy` runtime 时，托管默认与自定义 SS2022 端点
（`2022-blake3-aes-128-gcm`，TCP 与 UDP）由 native 数据面服务。每个端点仍独占自己的端口，VLESS
与 SS listener 不共享监听。Runtime 选择是节点本地事实，订阅渲染与端点元数据不因 native 服务而
改变；容器节点上的 SS2022 端点继续由 Xray 服务。

Native control protocol 为 v3，`xp` 与 `xp-proxy` 是成对二进制：v3 proxy 拒绝 v2 快照，v2 proxy
也拒绝 v3 快照与状态响应。`xp-ops upgrade` 先安装并重启 `xp`，再在托管运行时阶段替换
`xp-proxy`；因此在两者匹配之前，仍在运行的旧 proxy 会继续以旧 generation 和已绑定端口服务，而新
`xp` 读其状态响应得到协议版本不匹配，per-membership 采样随之中断。只替换其中一个二进制不代表
native 入口消失，而是形成“未采样但仍可服务”的入口。升级与回滚不存在跨两个二进制的原子事务；
运维必须把停止 proxy 与替换或恢复两个二进制放在同一步骤内完成，回滚到 v2 版本也一样。

`xp-ops runtime switch --to xp-proxy` 与 `xp-ops deploy --runtime xp-proxy` 在停止任何服务前探测
正在运行的 proxy 控制协议。版本不匹配时命令以 `runtime_protocol_mismatch` 失败，runtime 状态与
已运行服务保持不变；先升级到匹配版本再重试。不存在 `--accept-unsupported-endpoints` 之类的
跳过开关。

SS2022 授权按端点 membership fail-closed：认证成功但不是该端点成员的用户握手被拒，不会退化为
节点级用户列表。会话流量以 `(user_id, endpoint_id)` 计入既有 membership 计数与配额路径。有授权
成员的 SS listener 激活时用授权用户对本机端口做一次 loopback 自检，失败则整次激活失败并保留旧
generation；零成员 bind-only listener 跳过自检并在 `Status.self_test_skipped` 中列出。重放防护
窗口为 60 秒、每个 listener 有界缓存；未认证、畸形或探测性输入不返回任何字节。
`credential_epoch` 轮换以整份快照替换 listener：新握手与新 UDP association 使用新 generation，
但已建立的 SS TCP 会话不中断，会继续转发到客户端或目标端关闭为止。

端点可达性探测仍使用临时 Xray 客户端，native SS2022 不改变探测实现。

### Native Hysteria2 data plane（已交付，边界如下）

> 已交付：QUIC/H3 listener、`userpass`、TCP/UDP relay、Salamander（QUIC 包级）、BBR、Brutal
> 固定速率近似、端口跳跃、masquerade proxy、managed 证书、逐握手证书重载、native client、激活自检、端点探测、固定目标 TCP 出站与 control protocol v4。
> v3↔v4 成对切换的覆盖范围见 [实测记录](../specs/native-hysteria2-proxy/IMPLEMENTATION.md)。每次快照 activation 都停止并重新绑定 listener，现有 QUIC 连接会中断。

Host-managed 节点选择 `xp-proxy` runtime 时，Hysteria2 端点由 native 数据面服务；容器与
Xray runtime 节点不服务。创建要求所有 voter 广告 `admin.endpoint-hysteria2`，且目标节点广告
`ingress.hysteria2-v1`（容器不广告）。配置了 Hysteria2
端点的节点在删除端点前不能 `xp-ops runtime switch --to xray`；解析后目标为 xray 的
`xp-ops deploy` 同样失败，命令以 `hysteria2_endpoints_present` 返回且不改变 runtime。守卫检查
本地持久化的期望端点状态，包括尚未激活的端点；状态不可读时以
`hysteria2_endpoint_state_unreadable` 失败。

Control protocol v4 要求 `xp` 与 `xp-proxy` 成对替换。回退到 v3 前，冻结 Hysteria2 写入，删除集群中所有 Hysteria2 端点，再用仍在运行的 v4 XP 逐节点准备回退。

1. 对仍自动分配 Hysteria2 的用户，保存其当前端点访问列表，保留其他协议的端点。这会重新计算自动分配。
2. 在每个节点执行 `xp-ops xp prepare-hysteria2-downgrade` 预览；非默认本地 API 加 `--api-base-url`。没有 `xp.env` 时指定 `--data-dir /var/lib/xp/data`（或实际数据目录）。
3. 加 `--apply --yes` 生成新的本地 Raft 快照，并仅清理已被快照覆盖的 Hysteria2 日志前缀。每个节点都必须返回 `ready: true`。不要手工修改 WAL。
4. 先运行已安装的 v4 `xp-ops upgrade --version VERSION`。若返回 `hysteria2_downgrade_not_ready`，保留 v4 成对运行。只有收到 `pair_cutover_required` 才运行提示中的校验过的 v3 驱动；不要直接运行旧驱动。保持写入冻结直到成对切换完成。

证书有两种模式：`managed` 复用 VLESS HTTPS Canary 为 `access_host` 签发的证书，`xp` 续期后
复制到 `/var/lib/xp-hysteria2-tls/<endpoint_id>/`（目录 `2750 xp:xp-proxy`，文件
`0640 xp:xp-proxy`）；`self_signed` 由拥有端点的节点用本地密钥为自身 `access_host` 签发，leader
只保存证书与 pin，私钥只保存在目标节点数据目录，不进入端点元数据、Proxy Snapshot 或状态响应。
`xp-ops init` 和由支持 Hysteria2 TLS 布局的驱动执行的宿主升级会准备共享目录。旧驱动升级后若目录
不存在，使用新版 `xp-ops init` 准备目录。`xp-proxy` 在每个握手重新读取证书；托管
证书续期只影响后续握手，不需新 generation。证书不可用时只省略该端点，不阻断其他 native listener。

认证使用 `userpass`：用户名是小写 `user_id`，密码由集群 CA 与 `credential_epoch` 派生。授权按
端点 membership fail-closed，流量按 `(user_id, endpoint_id)` 计入既有配额路径；封禁从快照省略
membership，并关闭该身份的既有 QUIC 连接。

Salamander 在启用 `obfs_password` 时对每个 QUIC UDP 包做混淆，而不是只混淆应用 datagram；
listener 与 native client 使用同一实现。

端口跳跃通过 `xp-proxy` 直接绑定范围内每个 UDP 端口实现，不依赖 `CAP_NET_ADMIN`、`nft` 或
主机防火墙 redirect；单个范围最多 128 个端口，任一绑定失败都会使候选 activation 失败并尝试
恢复旧 generation。跳跃只影响新建 QUIC 连接，已建立连接继续使用原端口，不做 connection migration。
主机防火墙仍必须放行监听端口与范围。

默认拥塞控制为 quinn 的 BBR；配置 `bandwidth` 时使用 Brutal 固定速率窗口近似。quinn 的 pacer
不读取控制器 pacing rate，因此 Brutal 不保证官方实现的精确速率，只应在已确认链路容量后启用。
认证响应的 `Hysteria-CC-RX` 在配置带宽时返回服务端接收速率（bytes/sec），否则为 `auto`。
masquerade 的 `not_found`、`string`、`file` 与 `proxy` 模式均可用；`proxy` 响应体上限 2 MiB。

中继目标默认拒绝 loopback、link-local、multicast、unspecified、CGNAT 与保留地址；私网目标需
节点本地 `XP_HY2_ALLOWED_PRIVATE_CIDRS` 白名单（逗号分隔 CIDR 或裸 IP）。listener 绑定 loopback
时（测试或本地部署）额外允许 loopback 目标。策略状态不进入 Raft。
UDP 吞吐依赖内核缓冲。可由运维按需评估并调整。XP 与 `xp-ops` 不修改全局 sysctl，也不执行启动告警检查。主机防火墙还须放行监听端口及跳跃范围。

`xp-proxy --outbound-config` 支持 `protocol: hysteria2` 的固定目标 TCP 出站：`listen`、`remote`、
`server_name`、`auth`、`destination_host`、`destination_port`，可选 `cert_pin_sha256`、
`obfs_password`、`allow_insecure`；不提供 SOCKS5 或 UDP 出站。端点探测使用 native client，
不再 spawn Xray。

### Native Virtual LAN Hub（已交付，边界如下）

Host-managed 节点选择 `xp-proxy` runtime 时，会广告 `ingress.vlan-hub-v1`，并可被指定为
**Virtual LAN Hub**。Hub 复用既有 `VLESS + REALITY + XHTTP`（命令 `0x04`）与 `Hysteria2`
（双向流 `0x402`）端口，不新增公网 TCP/UDP 端口；容器与 Xray runtime 节点不承载组网且不接收
`virtual_lans` 转发表。

本机仍被任一 **Virtual LAN** 指定为 `hub_node_id` 时，`xp-ops runtime switch --to xray` 与解析
后目标为 `xray` 的 `xp-ops deploy` 会在停止服务前以 `virtual_lan_hub_assigned` 失败（状态不可读
时以 `virtual_lan_state_unreadable` 失败）。须先在管理端迁移或删除本机 Hub 后再切换。

Control protocol v5 要求 `xp` 与 `xp-proxy` 成对替换与回滚。回退到不含 Virtual LAN 的 v4（或更
旧）版本前，先冻结 Virtual LAN 写入并删除集群内全部 Virtual LAN 与 Peer，再在每个 v5 节点执行：

1. `xp-ops xp prepare-virtual-lan-downgrade` 预览；非默认 API 加 `--api-base-url`，无 `xp.env`
   时指定 `--data-dir /var/lib/xp/data`。
2. 加 `--apply --yes` 生成新本地 Raft 快照并仅清理已被覆盖的旧日志前缀，确认返回 `ready: true`；
   不要手工改写 WAL。
3. 运行已安装的 v5 `xp-ops upgrade --version VERSION`。若返回 `virtual_lan_downgrade_not_ready`
   则保持 v5 成对运行；仅在收到 `pair_cutover_required` 后按提示运行校验过的目标驱动完成成对
   切换。

### Native TCP 地址族

XP snapshot 的 `0.0.0.0:PORT` 为自动 wildcard，在支持 IPv6 的 Linux 上接收 IPv4 和 IPv6。

运行时显式设置 `IPV6_V6ONLY=false`，不依赖节点的 `bindv6only` 默认值。内核不支持或禁用 IPv6 时自动使用 IPv4；端口冲突、权限和资源失败不会触发降级。

具体 IPv4/IPv6 地址保持接口范围；显式 `[::]:PORT` 为 IPv6-only wildcard。

验收应分别发起 IPv4/IPv6 请求，并检查服务端实际 peer/local 地址与端口 owner；客户端填写 IPv4 字面量并不能证明服务端收到 IPv4。

此能力不改变节点 DNS、NAT、防火墙、端口或订阅地址，也不替代显式 runtime switch。容器 native capability 仍受下述部署边界约束。

### Host-managed target contract

托管默认 XHTTP 端点启用 HTTPS canary 后，同一接入端口的 `/generate_204` 应返回 204。
本机 canary 监听地址必须与 `reality.dest` 一致。`canary_upstream` 可留空。

升级应同时使用匹配的 XP 与 xp-proxy 资产。旧运行时未声明 TLS fallback 能力时，
XP 会拒绝发布要求此能力的新 snapshot。

The target host-managed contract is one independent `xp-proxy` service on both systemd and OpenRC.
XP coordinates snapshots through the socket but does not spawn, supervise or kill the service.
Xray -> native follows:
`prepare -> remove Xray inbound -> verify port release -> activate native -> verify active`.
Native -> Xray follows:
`drain -> stop -> verify port release -> start Xray -> verify ready`.
A failed handoff never leaves both owners running.

Host upgrades include `xp-proxy` in the same checksummed transaction, readiness window, backup
cleanup and rollback contract as XP/Xray/cloudflared. A restored proxy that cannot prove readiness
leaves the endpoint stopped. Docker/Compose keeps the existing Xray path until it has equivalent
service supervision, snapshot persistence, single-port owner handoff, readiness evidence and
upgrade/rollback behavior.

### Container boundary

Docker/Compose remains a first-class deployment shape for the existing Xray data plane. It must not
advertise native capability until it has equivalent service supervision, snapshot persistence,
single-port owner handoff, readiness evidence and upgrade/rollback behavior. This keeps native
support from becoming a container-only shortcut or an untested host-managed exception.
SS2022 endpoints on a container node therefore remain Xray-owned, and the image never publishes a
native listener for them.

## Web PWA and API compatibility

The embedded Web/PWA keeps its page origin and app-shell cache unchanged, but an authenticated
operator may select one verified same-cluster node as the browser's Primary Backend from the
AppShell header. Browser `/api/*` and SSE requests use that selected origin; peer operations still
use XP's existing server-side forwarding and coordination. Selection is manual and never retries a
mutation on another node. An unresolved mutation blocks selection until it reaches a terminal result
or a 60-second unknown timeout.

Each node's browser CORS policy reads the current Raft/DesiredState node inventory and allows only
the exact HTTPS origins represented by registered `Node.api_base_url` values. It supports the
Authorization preflight used by the Web client, but does not allow wildcard origins, arbitrary
operator-entered URLs, credentials cookies, or cross-cluster profiles. A node removed from the
current inventory stops being an allowed browser origin after the next request. The existing
full-page **Open on node** login handoff remains a compatibility navigation path and is separate
from Primary Backend selection.

The embedded admin Web app is a build-versioned PWA. A release precaches the complete HTML,
JavaScript, CSS, font, icon, and manifest app shell under a build-specific cache name.
The new worker waits for the operator's confirmation before activation. An interrupted install leaves
the active build usable. Do not manually delete `xp-app-shell-*` caches while an older tab may still be
open. Cross-tab ownership is stored in `xp_sw_metadata`, separately from the React Query cache.

The only activation exception repairs an old Workbox controller that cannot render the XP update
prompt. After a complete new app shell is verified, the Worker may wait up to one second for a
declaration from live clients. It activates in the background only when the exact same-scope
`workbox-precache-v2-<scope>` exists and no client has valid XP ownership.
This migration never claims or refreshes an open page; the operator must refresh or reopen it.
`xp_sw_metadata` records the precise legacy cache and pre-existing orphan XP app-shell names.
Those caches are deleted only after every live client declares a valid XP build. Normal XP-to-XP
updates still wait for the operator's confirmation.

The Web client supports the current API minor and the two previous minors in the fixed `3.22`,
`3.21`, and `3.20` window. It probes `GET /api/capabilities`, falls back to the strict current
release tag from `GET /api/version/check`, and finally uses local endpoint fingerprints. A missing
capability disables only the affected UI feature; an endpoint or schema failure for a declared capability
is an API regression and must be investigated as such. PWA build IDs and API release profiles are
independent and must not be manually aligned.

Before authentication, the embedded PWA `/login` page provides a service-node selector containing
the current page origin and only the candidates recorded in the active cluster profile. Each
candidate must pass public health, cluster identity, and compatibility probes before it can be
selected; these probes never send the admin token. The selection is limited to the current tab and
does not update the durable profile. The independent static console does not expose this selector:
its login link keeps the bootstrap/runtime-policy path. A `login_token` link in the embedded PWA
probes the current page origin first, while the static console retains its bootstrap behavior. A
rejected token keeps the login page, selected node, and unverified token available for correction
without saving the token.
After authentication succeeds, the authenticated node inventory is the persistence gate for a new
Primary Backend target. If the selector is unavailable, operators should use the current page
origin or an already recorded active-profile candidate rather than entering an arbitrary URL.
If an authenticated public probe detects that the restored target belongs to another cluster, XP
clears the token, resets transport to the page/bootstrap recovery origin, and returns to Login
without sending the token to that cluster. Logout also clears the static runtime-policy transport;
the next login must establish it again from the bootstrap path.

### Independent static Web console

The independent console is published at `https://xp.ivanli.cc` from the exact `web/dist` artifact
produced for an XP release. The EdgeOne Makers project is `xp-web`; the repository's
`edgeone.json` owns SPA fallback, security headers, bootstrap-only initial CSP, and cache rules.
The owner must bind and verify the custom domain, CNAME/ICP prerequisites, the
`EDGEONE_MAKERS_PROJECT=xp-web` repository variable, and the `EDGEONE_API_TOKEN` secret before
enabling release automation. The workflow uses the pinned `edgeone@1.6.33` CLI and never creates a
Makers project or changes DNS.

`https://101-xp.ivanli.cc` is the only origin in the initial document CSP. After administrator
authentication, a Static Console-Compatible node serves `GET /api/admin/console/runtime-policy`.
The response is Bearer-protected, expires after ten minutes, and contains only the policy identity,
cluster identity, timestamps, and canonical HTTPS `api_origins` for nodes that passed the signed
`web.static-console-v1` capability probe. The static Web client does not call `/api/admin/nodes` to
discover candidates. It sends the policy to the Service Worker for that client only; the worker
rewrites `connect-src` on the next cached-document navigation and never proxies API requests.

The release path is deliberately ordered `build -> static EdgeOne deploy -> public static smoke -> image -> GitHub Release`. The five-minute smoke check uses only public static GETs and verifies the
target build ID, bootstrap-only CSP, SPA deep-route fallback, immutable hashed assets, and no-store
`sw.js`; it never calls an XP API. A failed deploy or smoke check prevents image and release assets
from publishing. The same workflow artifact is reused on retry, and the successful release retains
the Web archive, checksum, and manifest. `static-web-rollback.yml` is a protected manual workflow:
it accepts only a checksum-valid archive whose manifest remains in the `3.22/3.21/3.20` API window,
deploys it to `xp-web`, and repeats the same public gate. It does not create tags, publish images, or
modify Nodes. Docker/Compose continues to use host-side image replacement and is not a Web automatic
upgrade target.

The release and rollback workflows use `.github/scripts/deploy-edgeone.sh` for the pinned
`edgeone@1.6.33` CLI call. The helper never rebuilds the Web archive and emits only a non-secret
`EDGEONE_FAILURE_CLASS` when deployment fails:

- `credential_rejected` requires visible 401/403 or an explicit authentication error.
- `project_or_permission` requires visible project or permission evidence.
- `endpoint_unavailable` is limited to deployment-before-side-effect transport failures.
- `deployment_ambiguous` means upload, remote acceptance, or deployment state may have started.
- `auth_or_endpoint_ambiguous` preserves a generic CLI error whose cause is not proven.

Only complete preflight transport failures receive at most three bounded attempts. Once deployment
may have started, or evidence is ambiguous, the helper stops without retrying. A recovery must reuse
the same `head_sha`, expected version, resource-evidence run (if pinned), and verified Web
archive; it must not compute a successor version or replace an exact existing tag. The manifest
artifact name must
also equal `xp-web-<web_build_id>-<target_sha>.tar.gz`; release and rollback jobs load their
deployment helper from the immutable workflow commit. The owner should verify that the
secret is an EdgeOne Makers API Token from the same Global/China site and workspace as `xp-web`,
then update `EDGEONE_API_TOKEN` in GitHub without exposing its value and rerun the existing release
identity or protected rollback workflow.

## Minimal runtime assumptions

Host-managed mode assumptions:

- `xp` runs as a local HTTP admin/API server and binds loopback by default (`127.0.0.1:62416`).
- Exactly one ingress runtime is active. On an `xray` node it exposes its gRPC API on loopback by
  default (`127.0.0.1:10085`), and `xp` talks to it via gRPC at `XP_XRAY_API_ADDR`. On an
  `xp-proxy` node Xray is stopped, so that gRPC endpoint is intentionally unavailable.
- `xp` uses managed VLESS/REALITY and the peer `api_base_url` public origin as the control-plane
  paths for health, Raft, Admin fan-out and SSE. Vision/TCP and XHTTP managed-default endpoints
  both support Direct Mesh; XHTTP uses its Reality fallback for signed HTTP/2 control-plane
  traffic and does not share a user session. Native Reverse is retained only as
  `disabled_pending_rework` diagnostic state and is not selected, probed, reconciled, or
  dynamically installed.
  Public signed health probes use a 30-second deadline, including public-only probes when Mesh
  is disabled and periodic public standby probes. This matches the production Raft RPC TTL;
  Direct Mesh probes retain five seconds. A successful verified signed response can close an
  expired public circuit. A timeout or invalid acknowledgement leaves it retryable under the
  existing backoff. This behavior is shared by systemd, OpenRC and Docker/Compose nodes and
  introduces no environment override or alternate route.
  Repository synchronization is separate from that control-plane fallback: direct requests use the
  peer's public HTTPS `api_base_url` only; they do not select or probe Mesh or Reverse Mesh. Source
  delivery uses the same public HTTPS path. A
  public transport failure leaves the durable checkpoint or outbox for the next bounded retry and
  never opens a history Mesh relay.
- A configured history repository persists its replica state in `${XP_DATA_DIR}/history.sqlite3`.
  Membership, lifecycle and capacity are Raft-backed; `GET /api/admin/history-repositories`
  reports configured, partial and unreachable states with per-member capacity and sync quality.
  `PUT /api/admin/history-repositories` replaces the validated membership through Raft. There is
  no static Mesh proxy environment, listener or compatibility path.
- Raft WAL persistence borrows retained entries while holding the existing log lock and transfers
  its JSON buffer to the blocking writer. systemd, OpenRC and Docker/Compose keep the same WAL
  format, atomic replacement and error propagation without cloning the full retained log or buffer.
- Service Monitoring uses the same History Repository delivery path. Each XP node keeps a
  WAL-backed `${XP_DATA_DIR}/uptime.sqlite3` capture journal; configured repository nodes retain
  the signed observations and rollups in `${XP_DATA_DIR}/history.sqlite3`. Preserve both files on
  host-managed upgrades and mount the complete `XP_DATA_DIR` volume for Docker/Compose.
  Scheduled checks begin only when a repository is ready and capture is not suspended. XP reports
  `capture_suspended` and does not start new checks when the local `uptime.sqlite3` pending
  observation backlog reaches 80% of 64 MiB or 100,000 observations, when compressed capture gaps
  reach 80% of 100,000 rows, when source delivery pauses (`source_storage_guard` below 64 MiB free
  or `journal_capacity_guard`), or when `service_monitor_observation-v1` is quarantined; local
  backlog suspension clears only below 60%.
- HTTP/HTTPS/TCPING monitoring requires no init-system permissions or sidecar. PING uses a Linux
  ICMP datagram socket and may use a raw ICMP socket only as the same-semantic fallback. A
  systemd/OpenRC service or container that lacks both capabilities advertises no ICMP monitoring
  capability and records PING as `unsupported`; it never calls an external `ping` command or
  substitutes TCP connect. The deployed `xp` runtime must retain its normal network namespace
  and outbound access to the public target.
- Fresh joins and retries do not request or persist `reverse_mesh_bootstrap` while Native Reverse is
  `disabled_pending_rework`; they remain on Direct/Public and leave existing assignment state
  unchanged. A future re-enable requires a new release and an explicitly authorized maintenance
  window.
- Native Reverse tombstone cleanup is not part of normal reconciliation. The controlled host-managed
  and container upgrade path removes XP-owned `xp-reverse-*` and bootstrap artifacts before its
  maintenance Xray restart. Production rollout and socket-zero verification remain separately
  operator-authorized; ordinary diagnosis never removes retained topology state.
- Nodes exposes the same repository status and a membership editor. The editor selects existing
  cluster nodes; `PUT /api/admin/history-repositories` accepts only `node_ids` and derives pinned
  repository identities server-side. Lifecycle, convergence and capacity remain worker-owned. A
  new member remains `syncing` while it reads bounded repair batches from existing `ready` members;
  only a successful catch-up followed by five stable minutes transitions it to `ready`.
  Repository query views accept a bounded `subject_node_id` filter and display observed/received
  coverage, watermarks, gaps, skew, completeness, and a next-page control.
- During `xp-ops init` or upgrade, XP may remove an already-stored legacy `mesh-proxy` Xray
  inbound and its routing rules. This is removal-only migration cleanup: it has no configuration
  input, client, metric, route, fallback or compatibility behavior, and the removed artifacts are
  not recreated.
- `xp` probes the selected ingress runtime and exposes it through `GET /api/health`
  (`ingress_runtime`) and the runtime API. On an `xp-proxy` node the unselected Xray component is
  `disabled`, never `down`, and does not affect the node summary; an `xray` node does not report
  an `xp-proxy` component at all. On Xray `down -> up`, `xp` requests a full reconcile; `xp-proxy`
  health is read from its control socket and its lifecycle remains owned by the init system.
- The selected ingress runtime is supervised by the init system (systemd/OpenRC). `xp` does not
  spawn either ingress process; on Xray nodes it can request a restart through the init system
  (requires a minimal permission policy installed by `xp-ops`). No equivalent XP restart authority
  exists for `xp-proxy`.
- `xp` also tracks `cloudflared` when `XP_CLOUDFLARED_MONITOR_MODE!=none`. `XP_CLOUDFLARED_RESTART_MODE` separately controls whether `xp` may actively request a Tunnel restart; host-managed OpenRC defaults should monitor cloudflared but leave active restarts disabled.
- `xp` records enabled-component and selected-ingress status to
  `${XP_DATA_DIR}/service_runtime.json` for the Web runtime pages. Disabled components remain
  visible as `disabled` with cleared failure telemetry and never count as failures; the selected
  ingress is reported through `ingress_runtime`.
- When `XP_CLOUDFLARE_DDNS_ENABLED=true`, `xp` also reconciles `XP_ACCESS_HOST` against Cloudflare DNS (`A` / `AAAA`) and stores local DDNS state in `${XP_DATA_DIR}/ddns_state.json`.
- `xp` can also run a loopback-only VLESS HTTPS canary (`XP_VLESS_CANARY_BIND`, default `127.0.0.1:39043`). xp-managed VLESS/REALITY endpoints send unauthenticated HTTPS fallback traffic to this canary and expose its runtime / certificate state through `GET /api/health` and `GET /api/admin/config`.

## Low-memory host defaults

Host-managed deployments are expected to run on small VPS/LXC machines, including `256MB` RAM without swap. The default recovery contract is:

- `XP_XRAY_HEALTH_INTERVAL_SECS=5`
- `XP_XRAY_HEALTH_FAILS_BEFORE_DOWN=4`
- `XP_XRAY_RESTART_COOLDOWN_SECS=30`
- `XP_XRAY_RESTART_TIMEOUT_SECS=20`
- `XP_CLOUDFLARED_MONITOR_MODE=<init-system>`
- `XP_CLOUDFLARED_RESTART_MODE=none`

This keeps the first xray restart within roughly `30-60s` from an actual failure while avoiding repeated restarts when the host is under memory or I/O pressure. If a component remains down after restart attempts, `xp` increases the next restart delay exponentially up to 300 seconds and resets that delay after the probe recovers.

## Host-managed Xray ingress guard

The optional ingress guard is a root-operated host feature for XP-generated
systemd/OpenRC Xray services. It limits new non-loopback TCP SYNs by the
current Xray service cgroup before TLS/REALITY work begins. It is not available
for Docker/Compose nodes, custom Xray service assets, or kernels without cgroup
v2 and nft socket-cgroup support.

```text
sudo xp-ops ingress-guard enable --profile small-vps --yes
sudo xp-ops ingress-guard status --json
sudo xp-ops ingress-guard set-limits --global-rate 8 --global-burst 20 \
  --source-rate 3 --source-burst 8 --yes
sudo xp-ops ingress-guard disable --yes
```

`small-vps` defaults to a shared `8/s` burst `20` budget and a per-source
`3/s` burst `8` budget. Excess initial SYNs are silently dropped; established
connections and loopback listeners are unaffected. `observe` is an explicit
diagnostic mode that records would-drop counters while preserving direct Xray
startup. Mutating commands require root and `--yes`, and all support
`--dry-run`.

The guard owns only `table inet xp_ingress_guard`,
`/etc/xp-ops/ingress-guard.toml`, and `/run/xp-ingress-guard/`. `xp`, Web/API,
polkit, sudo, and doas receive no firewall privilege. The service start hook
is part of the same `xp-ops` binary: enforced mode refreshes and verifies the
table before Xray starts, while a missing permit exits `77` and cannot enter an
automatic restart loop. OpenRC fails `start_pre` before `supervise-daemon`.
An enforced failure leaves Xray stopped; the only unguarded recovery path is
an explicit root `disable` operation. `init` and host-managed upgrades snapshot
and restore the enabled configuration and guarded assets, and never fall back
to an unguarded start during rollback.

## Endpoint probe (ingress reachability)

`xp` runs a cluster-wide probe to measure **reachability** and **latency** for every endpoint (last 24 hours, per-hour buckets).

For probe semantics and troubleshooting notes (including what is and is not allowed to "work around"), see:

- `docs/ops/endpoint-probe.md`

## Optional: public access via Cloudflare Tunnel

If you want to reach `xp` from the public Internet without opening inbound ports, see:

- `docs/ops/cloudflare-tunnel.md`

Notes:

- `xp-ops deploy` supports passing the Cloudflare API token via `--cloudflare-token` (riskier) or `--cloudflare-token-stdin` (preferred over the flag).
- Token resolution priority for deploy is: `flag/stdin` → `CLOUDFLARE_API_TOKEN` → `/etc/xp-ops/cloudflare_tunnel/api_token`.
- `xp-ops deploy --ddns` reuses that token source, then writes an `xp`-readable runtime copy to `/etc/xp/cloudflare_ddns_api_token`.
- `xp-ops deploy --runtime auto` is the default. It preserves a persisted local runtime, keeps
  legacy Xray on an existing deployment without runtime state, and selects `xp-proxy` for a fresh
  node. `--runtime xray` / `--runtime xp-proxy` are accepted on a fresh node; on an existing node
  a conflicting choice fails and requires `xp-ops runtime switch --to <target> --yes`.
  A node that only has the deploy selection (no `/etc/xp/runtime.json`) was never activated:
  `xp-ops runtime status` reports `not_activated` and `xp-ops upgrade` refuses until the node is
  activated by a deploy or an explicit `xp-ops runtime switch`.
- With `--enable-services`, deploy enables the selected ingress runtime and `xp` at boot,
  disables the other ingress runtime, starts the selected runtime, starts `xp`, and waits
  for an active `xp-proxy` generation before reporting success. Managed HTTPS fallback
  availability is reported as a degraded capability, not treated as activation readiness.
  The runtime state is `switching` during that window and only becomes `active` after
  readiness. A failed activation stops `xp` and both ingress runtimes, disables both
  ingress boot entries, records a failed runtime state and exits non-zero; deploy never
  falls back to the other runtime.
- A deploy that selects or starts `xp-proxy` probes the control protocol of an already running
  proxy before any service stops. `runtime_protocol_mismatch` aborts the deploy with runtime
  state untouched, so the node keeps serving its current generation until `xp` and `xp-proxy`
  are a matching pair again.
- For a host-managed join, deploy provisions Tunnel/DNS without starting `cloudflared`, runs
  `xp join`, writes `/etc/xp/xp.env`, then enables, starts or restarts, and confirms the selected
  ingress runtime (`xray` or `xp-proxy`), `xp`, and optional `cloudflared` in that order. With
  `--enable-services`, final `https://<api-base-url>/health`
  must return HTTP `200`. A `post_join_health_failed` result retains the joined member and its
  metadata; rerun deploy after repairing the service or public routing without issuing a new join
  token.

## Optional: managed VLESS HTTPS canary

If you want Mihomo relay `url-test` to probe the actual managed VLESS ingress instead of the admin API origin, configure the loopback TLS canary:

- `XP_VLESS_CANARY_BIND=127.0.0.1:39043` by default.
- `XP_VLESS_CANARY_ACME_DIRECTORY_URL` defaults to Let's Encrypt production.
- `XP_VLESS_CANARY_ACME_CONTACT_EMAIL` is optional but recommended.
- `XP_VLESS_CANARY_CLOUDFLARE_TOKEN_FILE` defaults to `/etc/xp/cloudflare_ddns_api_token` so host-managed nodes can reuse the same xp-readable Cloudflare runtime token as DDNS.
- `XP_VLESS_CANARY_CLOUDFLARE_ZONE_ID` is optional; when empty, `xp` first reuses `XP_CLOUDFLARE_DDNS_ZONE_ID` when present, and only falls back to deriving the Cloudflare zone from `XP_ACCESS_HOST` when the DDNS zone is also unset.
- `XP_VLESS_CANARY_DNS_PROPAGATION_TIMEOUT_SECS` defaults to `180`; `xp` waits until the DNS-01 TXT is visible through both Cloudflare and Google DNS-over-HTTPS resolvers before asking the ACME server to validate it. The propagation check does not require direct UDP/TCP 53 access to authoritative nameservers.

Contract:

- `xp` terminates TLS for `GET/HEAD /generate_204` on the loopback canary and returns `204`.
- xp-managed/default VLESS/REALITY endpoints set `reality.dest` to that loopback canary, and set `server_names` to `[XP_ACCESS_HOST]` without a port. `XP_DEFAULT_VLESS_SERVER_NAMES` is deprecated compatibility input; it is validated only when `XP_DEFAULT_VLESS_PORT` activates bootstrap, and it does not choose managed VLESS SNI.
- The canary routes non-probe HTTPS traffic by HTTP authority, not by TLS SNI. `Host` / HTTP/2 `:authority` always accepts the canonical `XP_ACCESS_HOST[:endpoint_port]`; `:443` may be omitted. Managed VLESS endpoints may also carry an extra `accepted_authorities` set of normalized `host[:port]` aliases; omitting the port means HTTPS default `443`. Exactly one managed VLESS endpoint on the node must match the canonical authority or one of those aliases.
- Each managed VLESS endpoint may store its own `canary_upstream` origin URL and `accepted_authorities` alias set. `accepted_authorities` only affects ordinary HTTPS Host matching; it does not change REALITY `server_names`, `reality.dest`, or the canonical `/generate_204` probe URL. When `canary_upstream` is unset, non-probe requests now return a plain text `404 Not Found`. When set, xp forwards method, path, query, non-hop-by-hop headers, status, response headers, and streaming bodies to that endpoint upstream. The outbound `Host` is normalized to the `canary_upstream` origin so localhost and name-based upstream services work predictably. Upstream mode is `auto`, `http1`, or explicit `h2c`; `auto` supports HTTP/1.1 and HTTPS ALPN HTTP/2.
- Admin UI 的默认 `New endpoint` VLESS 创建路径已收敛到同一托管合同：页面只提交 `port` 与可选 `canary_upstream` / `accepted_authorities`，服务端按节点 `access_host` 自动派生 `reality.dest=XP_VLESS_CANARY_BIND`、`server_names=[node.access_host]` 并写入 `managed_default=true`。legacy 非托管 VLESS 创建仅保留给显式 API 客户端兼容，不再是 UI 主路径。
- The reverse proxy is TLS-terminating HTTP reverse proxy behavior, not TCP passthrough and not a forward proxy. It supports streaming request/response bodies, SSE, large uploads/downloads, and WebSocket upgrade over an HTTP/1.1 upstream connection; explicit `h2c` is for non-upgrade HTTP traffic, and `CONNECT` is not part of the v1 contract.
- Ordinary HTTPS clients probing `https://<access_host[:vless_port]>/generate_204` receive the canary `204` through the VLESS ingress itself and never touch upstream.
- The endpoint detail page exposes a managed VLESS **Canary /generate_204** test for that ordinary HTTPS path. It fans out to every xp node, reports per-node status/latency/error, and is an immediate diagnostic for public ingress, TLS, REALITY fallback, and xp canary behavior; it is separate from the hourly cluster-wide proxy path probe and is not stored in endpoint probe history.
- Host-managed and container-managed nodes use the same managed-default endpoint contract. On host-managed nodes, `xp` startup and `xp-ops xp sync-node-meta` both reconcile the local default endpoint set; on container-managed nodes, `xp-ops container run` does the same after the local control plane is ready.
- Existing managed-default VLESS and SS2022 ports come from Raft state. Reconcile refreshes
  system-managed metadata but preserves the endpoint port when the local bootstrap env differs or
  is absent.
- Historical host-managed nodes with exactly one legacy VLESS endpoint on the node are auto-adopted
  into the managed-default contract during upgrade when that endpoint still predates the
  `managed_default` metadata flag; auto-adoption preserves the legacy endpoint port. The runtime
  only rewrites that ingress to the loopback canary semantics after the canary itself is ready. If
  canary preparation fails, the old ingress stays untouched while
  `vless_https_canary_status.last_error` explains the blocker.
- When the canary is unavailable on a managed-default node, the native snapshot reports
  `managed_tls_fallback_ready=false` with a bounded `managed_tls_fallback_reason`. This degrades
  the managed HTTPS fallback and the control-plane Mesh ingress, but deploy, runtime switch,
  upgrade and rollback all gate on the active generation, so the node remains upgradeable and
  recoverable. Upgrade and rollback print a `managed_tls_fallback_degraded` warning before
  replacing binaries and again after activation; a node whose previous proxy predates the field
  reports no reason until the new generation is active. Provide the token file through
  `XP_VLESS_CANARY_CLOUDFLARE_TOKEN_FILE`, or restore a valid cached certificate, to clear the
  degraded state on the next XP start.
- This does not move the admin UI / cluster API onto the VLESS port.
- Mihomo relay groups prefer `https://<access_host[:managed_vless_port]>/generate_204`, then fall back to `api_base_url + /api/health`, then `https://www.gstatic.com/generate_204`.
- Legacy `XP_RELAY_PROBE_*` variables are removed; startup/sync now fails fast if they are still present.

## Metrics publication (Prometheus scrape)

XP publishes each node's current Resource Sample plus the cluster target directory for external
collectors. It is a read-only surface: no Rollup, no history range and no retention leave the node,
and both endpoints accept only the cluster scrape credential.

1. Create the credential once. `metrics-token set` stores only the hash, so keep the plaintext in
   your secret manager: it is what the collector sends.
   Generate a new secret rather than reusing the admin token: the scrape credential must stay
   read-only, so a hash identical to `XP_ADMIN_TOKEN_HASH` is refused and the node keeps
   publishing nothing. Piping the admin token itself through `--token-stdin` is refused too, even
   though it hashes to a different string: `set` checks the plaintext against the stored admin
   hash.

   The guard runs both ways: `admin-token set` refuses a scrape secret, because promoting it would
   give the collector's credential the management API.

   ```bash
   TOKEN="$(openssl rand -base64 48)"
   printf '%s' "$TOKEN" | sudo xp-ops metrics-token set --token-stdin
   sudo xp-ops metrics-token show            # the hash for the other nodes
   sudo xp-ops xp restart
   ```

2. Copy that same hash to every other host-managed node, then restart it:

   ```bash
   sudo xp-ops metrics-token set --hash '<hash from step 1>'
   sudo xp-ops xp restart
   ```

   `--hash` refuses a hash this build cannot verify (profile bounds outside `m<=4096, t<=3, p=1`, a
   salt or digest too short, or an unsupported Argon2 version), so a hash that would silently leave
   publication off cannot be installed.

   Docker/Compose nodes never read `/etc/xp/xp.env`. Put the PHC in the host-owned Compose
   environment file, like `XP_ADMIN_TOKEN_HASH`, and recreate the service. Quote it with single
   quotes: Compose interpolates `$` in unquoted and double-quoted values, so an unquoted PHC
   arrives truncated and the node warns that it cannot verify the hash.

   ```text
   XP_METRICS_SCRAPE_TOKEN_HASH='$argon2id$v=19$m=4096,t=3,p=1$...'
   ```

   A Docker-only host has no `xp-ops` and the image entrypoint is fixed, so mint the PHC inside the
   running container; `--dry-run` resolves and prints it without writing anything. The duplicate
   guard reads the other credential from `/etc/xp/xp.env` and from the service environment, so this
   in-container command still refuses the admin token; a re-hash of that plaintext under a different
   salt stays undetectable, so rotate the credential if you suspect one.

   ```bash
   printf '%s' "$TOKEN" | docker compose exec -T xp xp-ops metrics-token set --token-stdin --dry-run
   ```

   Copy the printed `--hash '<phc>'` value into the environment file, then recreate the service:

   ```bash
   docker compose up -d --force-recreate
   ```

   Both shipped templates already forward `XP_METRICS_SCRAPE_TOKEN_HASH`; a Compose file forked
   before this release must add `XP_METRICS_SCRAPE_TOKEN_HASH: ${XP_METRICS_SCRAPE_TOKEN_HASH:-}`
   to the service `environment:` block itself, because Compose does not inject unreferenced keys.

3. Store the plaintext on the collector host only, then point Prometheus at any node's directory;
   every node serves the same membership-derived list:

   ```bash
   read -rsp 'scrape token: ' TOKEN; echo
   sudo install -m 0400 -o prometheus -g prometheus /dev/null /etc/prometheus/xp-metrics-token
   printf '%s' "$TOKEN" | sudo tee /etc/prometheus/xp-metrics-token >/dev/null
   ```

   `install` fixes the mode and owner, and `tee` only writes into that file: `umask` does not
   survive `sudo`, so creating it in one step leaves the cluster-wide secret either readable by
   every local account or unreadable by the service. Replace `prometheus:prometheus` with the
   account that runs Prometheus (the official image runs as `nobody`). A file the service cannot
   read fails the directory fetch too, so collection never starts and the target list looks empty.

   ```yaml
   scrape_configs:
     - job_name: xp
       http_sd_configs:
         - url: https://<node-a>/api/metrics/targets
           authorization:
             type: Bearer
             credentials_file: /etc/prometheus/xp-metrics-token
         - url: https://<node-b>/api/metrics/targets
           authorization:
             type: Bearer
             credentials_file: /etc/prometheus/xp-metrics-token
       authorization:
         type: Bearer
         credentials_file: /etc/prometheus/xp-metrics-token
   ```

   The second directory is optional redundancy: both list the same cluster with identical labels,
   so Prometheus collapses them to one target each.

4. Verify both endpoints with the plaintext token, never the hash:

   ```bash
   curl -fsS -H "Authorization: Bearer $TOKEN" https://<node>/api/metrics | head
   curl -fsS -H "Authorization: Bearer $TOKEN" https://<node>/api/metrics/targets
   ```

A node without `XP_METRICS_SCRAPE_TOKEN_HASH` answers 404 and is not advertised as a target.
Rotation restarts nodes first and the collector last. A hash is read at startup, so writing it
changes nothing until the service restarts; Prometheus re-reads `credentials_file` before every
directory fetch and scrape. Rotating the collector first inverts the window: the nodes that have
not restarted yet reject the new plaintext until each of them does. Either order therefore leaves
a window in which `up{job="xp"}` is 0 for some nodes — those already restarted in the first order,
those still on the old hash in the second — and no sample is backfilled afterwards.

The new PHC only comes from `set`, so mint it on one node and copy the printed hash to the rest:

```bash
TOKEN_NEW="$(openssl rand -base64 48)"
printf '%s' "$TOKEN_NEW" | sudo xp-ops metrics-token set --token-stdin   # one node
sudo xp-ops metrics-token show                                          # copy this PHC
```

Disable the surface on one node by deleting the key and restarting:

```bash
sudo sed -i '/^XP_METRICS_SCRAPE_TOKEN_HASH=/d' /etc/xp/xp.env && sudo xp-ops xp restart
```

A node missing from the directory usually has a non-HTTPS or unregistered `api_base_url`, has not
reported `admin.metrics-scrape-v1` yet (it reports at startup and retries on a doubling delay —
20 s, 40 s, 80 s, 160 s, 300 s — until the first report lands, warns, and continues on the
ten-minute heartbeat), or shares its address with another node, which drops both whole.

Common causes after a credential change are an edit that was never followed by a restart or
recreate, and a hash this build cannot verify.

A node that answers 404 to a token you know is right has an empty or unparseable
`XP_METRICS_SCRAPE_TOKEN_HASH`: the unparseable case warns at startup, and on a host-managed node
`sudo xp-ops metrics-token show` rejects it with `token_invalid`. A Docker/Compose node has no
`/etc/xp/xp.env`, so read the value in the host-owned Compose environment and the `xp` startup
warning instead of that command. The same 404 appears when that value is a literal copy of
`XP_ADMIN_TOKEN_HASH`, which startup also warns about, or when it uses an argon2id profile this
build rejects at verification time (`m` above 4096, `t` above 3, `p` other than 1, or a salt or
digest too short to verify); both warn at startup. A hash
derived from the admin plaintext is not caught at runtime (salts differ), only by `set`; if you
suspect one, rotate the credential.
`docs/specs/metrics-publication/assets/` carries the full scrape config and a Grafana dashboard.

## Reality fallback control-plane Mesh

Mesh is enabled for the cluster by default and is controlled by the Raft-persisted
`PersistedState.mesh_enabled` value. Operators can inspect the current value in
`GET /api/admin/mesh/status` (`cluster_mesh_enabled`) and change it with the authenticated
`PUT /api/admin/mesh/config` request body `{ "enabled": true|false }`. When disabled, XP uses
only each member's registered public HTTPS `api_base_url`; it does not replace Mesh with a
private origin or a Reverse Mesh relay. Re-enabling is cluster-wide and takes effect after the
replicated command is applied on every current Raft member, including learners. This all-member
capability barrier is required because older learners also apply the replicated command; retire or
upgrade a stale learner before changing the switch.
Fresh non-bootstrap nodes use public-only control-plane requests until authenticated Raft state is
applied; this prevents a local default from overriding a disabled cluster switch during join.

Enabling Mesh also requires a server-side directed preflight while the gate remains closed. Each
current voter validates every other voter through the target's permitted route: a target with an
eligible managed endpoint uses a Direct-only signed `health-v2` request, while an owner-approved
private Docker target without that endpoint uses its registered `api_base_url` with the same signed
request. `PUT /api/admin/mesh/config` returns `409 mesh_preflight_failed` and does not write Raft
state when any edge fails. A peer whose endpoint fingerprint changes, whose five-minute Direct
validation becomes stale, or which has restarted remains `configured_unverified` and uses Public
until that edge validates again.

When a peer has exactly one managed-default VLESS/REALITY endpoint and a valid access host, XP derives
`https://<access_host>:<vless_port>` as a signed control-plane Mesh route. The API reports
`vision_tcp` or `xhttp_reality_fallback`. The canary keeps
ordinary `/generate_204` and authority-based camouflage traffic separate from Mesh traffic:

- signed `health-v2` requests reach only the bodyless Mesh health endpoint;
- signed `mesh-v2` requests may reach only `/raft/*` and `/api/admin/_internal/*` on the fixed
  local XP loopback origin;
- malformed or unsigned requests carrying reserved `X-XP-*` route headers return `404` and are
  never forwarded to a camouflage upstream.

Each peer has an independent breaker. After three retryable Mesh transport failures it uses the
`30/60/120/240/300s` backoff sequence and sends the remaining request budget to the public
`api_base_url`. A signed acknowledgement is authoritative even for a non-2xx HTTP result, so it
never triggers a second path attempt. The local node keeps 24 hours of one-minute buckets and the
last 200 global transitions in `${XP_DATA_DIR}/mesh/telemetry.json`; inspect them with
`GET /api/admin/mesh/status` or the Web **System status** page. `POST /api/admin/mesh/probes`
accepts only current remote member IDs.
Peers whose newest bucket falls outside the retained 24-hour window are dropped from the
persisted file instead of accumulating historical node identities.
Incremental changes are appended to `mesh/telemetry.journal.jsonl`; the snapshot is rewritten
only when that journal reaches 1 MiB, so steady-state writes stay proportional to the changed
telemetry instead of the full snapshot.

Direct protocol/authentication failures are isolated and never silently downgraded. Public
transport failures and unsigned/invalid acknowledgements use a separate peer-local circuit with
the same backoff sequence; while cooling down, only one bodyless `health-v2` half-open probe may
reach that peer and other Raft calls fail locally with a retry deadline. Status exposes
`direct_validation` and `public_circuit` separately so Public recovery is not reported as Direct
availability.

When a public edge returns `502`, `503`, `504`, `520`, `522`, `523`, or `524` without the XP
signed acknowledgement, Raft-idempotent, read-only, and durable-history requests retry twice with
`200ms` and `500ms` backoff inside their existing request budget. Authentication failures,
protocol errors, and any response carrying a signed acknowledgement are never retried. A
connection/DNS/TLS failure or timeout before response headers uses the same bounded retry only for
those idempotent request classes; after the retry budget is exhausted, the operation remains
outcome-unknown and a History request does not advance its ACK.

An owner-approved private ingress exception may intentionally have no managed-default
VLESS/REALITY endpoint. Its registered `api_base_url` is then a private control-plane origin for
the lifecycle capability barrier only: XP sends the same signed `mesh-v2` request and requires a
valid signed acknowledgement. It does not create a public ingress requirement, and a node that
has a Mesh endpoint never falls back to this origin after a Mesh failure.

Raft, leader forwarding, node history, probes, runtime, alerts, quota, traffic, IP usage, TCP
history, endpoint probes and SSE share one process-wide Mesh client. Its managed route is
HTTP/2-only, retains at most one idle connection per origin for 120 seconds, and does not send H2
PING frames. The normal 60-second probe cadence keeps an active peer connection reusable. Public
direct fallback uses a separate long-lived compatibility client, so the strict H2 contract never
changes public-origin compatibility. H2 transport failures enter the existing
breaker/fallback path; invalid authentication or acknowledgement remains terminal and never
downgrades to public transport.

When the `admin.mesh-transport-reuse` capability is present, each peer status may report protocol,
connection generation, current-generation request count, and 5-minute/1-hour request and connection
start totals. These values contain no host, IP, socket, port or certificate identity. A healthy peer
uses H2 and starts at most two connections in five minutes; more starts or a protocol mismatch is
`churning`, while a peer without evidence is `unknown`. Public fallback retains the last Mesh reuse
evidence for diagnosis.

The node TCP chart remains a historical aggregate of business ingress connections and Mesh, and
its 24-hour peak remains visible until the historical window rolls over. The current
`GET /api/admin/mesh/status` response is the source-specific diagnosis surface: inspect
`peers[].reverse_underlay` for internal logical/physical Reverse counts and
`local.connection_usage.user_inbound` for external, cluster-peer and unknown inbound counts.
After an upgrade, validate reuse with the peer's 5-minute `mesh_connection_starts` and the new
source-specific status fields; do not use an old 24-hour aggregate peak alone to judge the rollout.

### Auth epoch cutover

A multi-node cluster cannot cross to internal-auth v2 through the Web upgrade action. The already
installed v1 `xp-ops` does not recognize the v2 cutover flag, so this boundary requires a
maintenance window and a verified target-release `xp-ops` bootstrap on every host-managed node.
Quiesce the cluster, choose one immutable release tag, and run the following on each node before
allowing any node to resume control-plane traffic:

```bash
export XP_RELEASE=vX.Y.Z
export XP_ARCH="$(uname -m)"
case "$XP_ARCH" in x86_64|amd64) XP_ARCH=x86_64 ;; aarch64|arm64) XP_ARCH=aarch64 ;; *) exit 2 ;; esac
mkdir -p /tmp/xp-internal-auth-v2 && cd /tmp/xp-internal-auth-v2
curl -fLO "https://github.com/IvanLi-CN/xp/releases/download/${XP_RELEASE}/checksums.txt"
curl -fLO "https://github.com/IvanLi-CN/xp/releases/download/${XP_RELEASE}/xp-ops-linux-${XP_ARCH}"
grep " xp-ops-linux-${XP_ARCH}$" checksums.txt | sha256sum -c -
chmod 0755 "xp-ops-linux-${XP_ARCH}"
sudo "./xp-ops-linux-${XP_ARCH}" upgrade --version "$XP_RELEASE" \
  --data-dir /var/lib/xp/data --allow-internal-auth-v2-cutover
```

For the official single-image runtime, pull the target image first, then invoke its marker command
against the same persistent volume before starting that image. Replace the Compose file with the
node's actual bootstrap or join file:

```bash
export XP_IMAGE=ghcr.io/ivanli-cn/xp@sha256:<target-image-digest>
export XP_COMPOSE=deploy/docker/compose.bootstrap.yml
docker compose -f "$XP_COMPOSE" pull xp
docker compose -f "$XP_COMPOSE" run --rm --no-deps --entrypoint xp-ops xp \
  container mark-internal-auth-v2-cutover --data-dir /var/lib/xp/data
docker compose -f "$XP_COMPOSE" up -d xp
```

The marker lives under `${XP_DATA_DIR}/mesh/`. A new binary consumes it into a durable v2 epoch
record; without it startup fails. A host-managed upgrade failure clears a marker it created only
before the new process consumes it. If restart or managed runtime reconcile fails after consumption,
XP stays on v2 while the runtime rollback completes; it never restores the old v1 binary. For a
container failure before the new `xp` process consumes the marker, restore the previous immutable
image and run `container cancel-internal-auth-v2-cutover` through that target image. Once the epoch
record exists, v1 rollback is intentionally unsupported: restore a pre-cutover data backup or
complete the v2 recovery instead. After the durable epoch exists, same-epoch Web upgrades are
available again. Never stagger v1 and v2 nodes outside this maintenance window.

Host-managed upgrade note:

- If no managed-default VLESS endpoint exists, `/etc/xp/xp.env` `XP_DEFAULT_VLESS_PORT` supplies its
  bootstrap port. Once an endpoint exists, its Raft value is authoritative and a stale or changed
  env value does not move it. `XP_DEFAULT_VLESS_SERVER_NAMES` is ignored when the bootstrap port is
  absent; when bootstrap is active, it is validated but does not select SNI.
- If a historical host-managed node has no `XP_DEFAULT_VLESS_*` yet, but the node currently has exactly one legacy VLESS endpoint whose metadata still predates the `managed_default` flag, the new binary auto-adopts that endpoint on startup and rewrites `reality.dest` to the loopback canary only after the canary is healthy; when canary preparation is blocked, startup/sync leave the existing endpoint untouched and surface the error via `vless_https_canary_status`.
- If the node has multiple VLESS endpoints and none are already marked as managed-default, the runtime refuses to guess. In that case the operator must first decide which endpoint should be the managed default before expecting Mihomo relay probing to target that ingress.
- Change an existing managed-default port through the Endpoints Admin UI or
  `PATCH /api/admin/endpoints/{endpoint_id}`. Delete it through the corresponding endpoint delete
  operation. If the bootstrap env remains set after deletion and no same-kind endpoint remains
  available for conservative adoption, the next startup/sync recreates the missing endpoint from
  that value.
- To intentionally rebootstrap at a different port, first change the bootstrap env, explicitly
  delete the endpoint through the Admin UI/API, ensure no other same-kind endpoint can be adopted,
  then restart or run `xp-ops xp sync-node-meta`; ordinary env edits alone never reconfigure an
  existing endpoint.

Deployment note:

- `xp-ops deploy` writes managed-default bootstrap inputs into `/etc/xp/xp.env` when you pass
  `--default-vless-port` + `--default-vless-server-names` and/or `--default-ss-port`; redeploying
  does not override an existing endpoint's Raft-owned port.
- A Cloudflare-enabled host-managed deploy writes `XP_ENABLE_CLOUDFLARE=true` together with the
  validated account ID, zone ID, and hostname into `/etc/xp/xp.env`; a later deploy replaces those
  deployment-owned values from its validated plan.
- `--ip-geo` explicitly writes `XP_IP_GEO_ENABLED=true`. Omitting it preserves an existing value
  and leaves a new node on XP's disabled default; deploy does not backfill existing nodes.
- `--vless-canary-acme-contact-email` is optional but recommended when you want the VLESS canary certificate flow to be fully operator-owned.
- The host-managed deploy path is therefore no longer container-only; the same one-shot flow now covers host-managed service nodes as well as official single-image container nodes.
- During a fresh single-image join, the wrapper keeps the authenticated XP learner running while
  its initial Raft state is replicated. Managed-default reconcile uses the local XP API as the
  readiness gate and forwards writes through local Raft only after local internal authentication
  observes that replicated state. During the activation deadline it retries only the three expected
  pre-replication signals (`internal sender is not a cluster member`, a missing local leader
  membership record, and `raft client_write forward: leader not available`); unrelated
  authentication, network, and configuration failures still fail immediately.
- Before issuing a fresh join token reservation, the leader verifies that every current voter
  exposes `cluster.join.staged-v1`. Finish the XP rolling upgrade first when the API returns a
  staged-join capability conflict. Host-managed startup keeps managed-default reconciliation active
  until it succeeds after learner replication.

Example host-managed bootstrap (systemd / RHEL-family included):

```bash
sudo -E xp-ops deploy \
  --node-name host-node-1 \
  --access-host edge-node-1.example.net \
  --account-id <cloudflare-account-id> \
  --hostname admin-node-1.example.com \
  --ddns \
  --ip-geo \
  --default-vless-port 443 \
  --default-vless-server-names 'cdn-a.example.test,cdn-b.example.test' \
  --default-vless-fingerprint chrome \
  --default-ss-port 53843 \
  --vless-canary-acme-contact-email ops@example.com \
  --enable-services \
  -y
```

Expected result:

- `/etc/xp/xp.env` contains `XP_ENABLE_CLOUDFLARE`, `XP_CLOUDFLARE_ACCOUNT_ID`,
  `XP_CLOUDFLARE_ZONE_ID`, `XP_CLOUDFLARE_HOSTNAME`, `XP_DEFAULT_VLESS_*`,
  `XP_DEFAULT_SS_PORT`, `XP_VLESS_CANARY_*`, and `XP_CLOUDFLARE_DDNS_*`.
- `xp`, `xray`, and `xp-proxy` are installed; exactly one ingress runtime is started under the
  host init system. A fresh deploy selects `xp-proxy` (see `--runtime` above), an existing node
  keeps its persisted choice, and optional `cloudflared` is started when configured.
- Post-bootstrap relay probing uses `https://<access_host[:managed_vless_port]>/generate_204` instead of the admin origin.

Operational audit:

```bash
# 1. Verify loopback canary runtime state after restart
ssh <alias> 'curl -fsS http://127.0.0.1:62416/api/health | jq .vless_https_canary'
ssh <alias> 'curl -fsS http://127.0.0.1:62416/api/admin/config | jq .vless_https_canary_status'
```

Mesh read-only diagnosis:

- Query `GET /api/admin/mesh/status` on each member and record `mesh_capability`,
  `mesh_reason`, breaker state, current path, and the latest sample timestamp. Also record
  `local.connection_usage.user_inbound` and each present `peers[].reverse_underlay`; these are
  separate from `mesh_transport.current_connection_requests`, which is an HTTP request count.
- Treat `reverse_underlay.state=over_limit` as an internal Reverse fan-out defect when its
  `physical_connections` exceeds `limit_per_link`; treat `user_inbound.external` and its source
  list as client traffic. `unknown` means the node cannot classify the source and must not be
  inferred as either cluster or user traffic. `user_inbound.*=null` means local `/proc` socket
  inspection is unavailable and must not be interpreted as zero traffic. `sources_truncated=true`
  means the bounded 128-entry diagnostic list omitted additional addresses; category totals still
  include every sampled socket. Stale or missing egress probes and shared provider/NAT addresses
  remain `unknown`, and Reverse underlay sockets are excluded from user-inbound totals.
  If any current member lacks a fresh valid egress identity, all inbound sources stay `unknown`.
  An aggregate Reverse state is only `over_limit` when every contributing Link has a known
  physical count; `unknown` or `unavailable` takes precedence. During the 120-second generation
  drain, physical status is endpoint-level and is not a per-generation accounting guarantee.
- For every directed peer edge, compare the endpoint inventory with the canary status and Xray
  listener, then verify DNS/port reachability and a signed `health-v2` acknowledgement.
- `missing_endpoint`, `ambiguous_endpoint`, and `invalid_access_host` are configuration capability
  failures in the status API. `endpoint_transport=xhttp_reality_fallback` means the managed
  XHTTP/Reality endpoint is eligible for signed Direct Mesh HTTP/2 and does not reuse a user
  session. `unsupported_transport` is not emitted for a valid managed-default XHTTP endpoint.
  `transport_timeout`, `transport_error`, and `protocol_rejected` mean the Mesh target exists but
  the directed transport or protocol failed. A public success with `fallback_active` is end-to-end
  success, not Mesh availability.
- This audit is read-only: do not edit endpoint metadata, restart Xray/XP, reset breakers, or
  remove cluster members as part of diagnosis.

```bash
# 2. Verify loopback TLS canary locally on the node
curl --resolve <access_host>:39043:127.0.0.1 https://<access_host>:39043/generate_204

# 3. Verify live reachability through the managed VLESS ingress port
curl -Ik https://<access_host[:vless_port]>/generate_204
```

## Single-image Docker runtime

If you prefer one container per cluster node, use:

- `docs/ops/docker.md`
- `deploy/docker/compose.bootstrap.yml`
- `deploy/docker/compose.join.yml`

Container-specific note:

- `xp-ops container run` owns the `xray` / `cloudflared` child processes inside the container.
- It also prepares DDNS runtime files and uses container env to bootstrap missing managed SS/VLESS
  endpoints; existing ports and endpoint existence remain cluster-owned.
- For an existing joined node, set `XP_ADMIN_TOKEN_HASH` in the host-owned Compose environment
  file, then recreate the service to rotate the administrator credential. The entrypoint accepts
  only the low-memory Argon2id profile (`m=4096,t=3,p=1`) and atomically reconciles the persisted
  cluster hash before XP starts. A first join retains the leader-provided hash. Do not edit the
  running container or its data volume by hand.
- `xp` still reports `xray` health through `GET /api/health`.
- `cloudflared` is intentionally started outside `xp`'s built-in runtime supervisor, so the Web runtime pages treat `cloudflared` as disabled in container mode.
- Existing Reverse topology remains diagnostic while the feature is quarantined. Do not restart
  Xray or remove Reverse artifacts during ordinary diagnosis; the controlled upgrade cleanup/restart
  and socket-zero verification require a separately authorized maintenance procedure.

## `xp-ops mihomo redact` (subscription/config sanitization)

### Mihomo 外部资源公开镜像

Mihomo canonical/provider 订阅可用 `external_resources=mirror` 临时启用 XP 外部资源镜像。镜像目录只来自当前 profile 的 GeoX、rule-provider、proxy-provider HTTPS URL 与固定 MetaCubeX GeoX 资产，不接受任意 `url` 参数。XP 采用 DIRECT 上游、逐块流式转发，不缓存内容、不写磁盘，限制为 256 MiB、90 秒、全局 32 条/单资源 4 条；删除最后一个 profile 引用后资源 ID 立即返回 404。

私网访问采用节点本地 CIDR 策略。部署默认只来自 `XP_MIHOMO_ALLOWED_PRIVATE_CIDRS`，例如 `<operator-private-cidrs>`；环境变量、节点详情页 API 和覆盖文件均接受裸私网 IP，服务端统一规范为主机 CIDR（IPv4 `/32`、原生 ULA IPv6 `/128`）。节点详情页可通过 `GET|PUT /api/admin/nodes/{node_id}/mihomo-resource-policy` 覆盖，DELETE 覆盖路径可恢复部署默认。覆盖保存于 `${XP_DATA_DIR}/mihomo-resource-policy.json`，不进入 Raft。未获准的私网、loopback、链路本地、保留和文档地址返回 `403 private_target_blocked`；公网地址仍可直接访问。旧 `/api/admin/mihomo/resource-policy` GET 固定返回 `false`，PUT 在兼容窗口内返回 `410 Gone`。

资源端点错误合同：DNS/连接/TLS 为 502，超时为 504，第六次重定向为 508，上游 4xx/5xx 保留状态码但使用脱敏错误体；并发超额为 429。初始资源必须是无 userinfo 的 HTTPS，镜像不转发自定义 Header。

Use `xp-ops mihomo redact` to sanitize Mihomo subscription/config text before sharing logs or snippets.

Command shape:

```bash
xp-ops mihomo redact [SOURCE] [--level minimal|credentials|credentials-and-address] [--source-format auto|raw|base64|yaml] [--timeout-secs N]
```

Behavior:

- `SOURCE` starts with `http://` or `https://`: fetch from URL and sanitize response text.
- `SOURCE` is provided but not URL: read as local file path and sanitize.
- `SOURCE` is `-`: read from stdin and sanitize.
- `SOURCE` omitted: read from stdin and sanitize.
- If both stdin and `SOURCE` are present, `SOURCE` wins.
- Default level is `credentials`; default source format is `auto`; default timeout is 15 seconds.
- Base64 subscription input is decoded, sanitized, and printed as readable plain text.

Script alias:

```bash
./scripts/mihomo-redact.sh [SOURCE] [args...]
```

Quick examples:

```bash
# Local file
xp-ops mihomo redact ./config.yaml

# Explicit stdin with SOURCE='-'
cat ./config.yaml | xp-ops mihomo redact -

# URL source with custom timeout
xp-ops mihomo redact "https://example.com/sub?token=..." --timeout-secs 30
```

## `xp-ops tui` (deploy wizard)

`xp-ops tui` provides an interactive deploy wizard for `xp-ops deploy`.

Note:

- The TUI assumes `xp` is already installed at `/usr/local/bin/xp` (e.g., via `scripts/install-from-github.sh`).
- The TUI covers the same host-managed managed-default inputs as `xp-ops deploy`, including
  `XP_DEFAULT_VLESS_*`, `XP_DEFAULT_SS_PORT`, `XP_VLESS_CANARY_ACME_CONTACT_EMAIL`, and the
  explicit `ip_geo_enabled` switch.
- Turning on `ip_geo_enabled` writes `XP_IP_GEO_ENABLED=true`; leaving it off preserves any
  existing env value and leaves a new node on XP's default-disabled behavior.

Persistence:

- Deploy settings are stored at `/etc/xp-ops/deploy/settings.json`.
- Cloudflare API token is stored at `/etc/xp-ops/cloudflare_tunnel/api_token`.
  - The TUI never prints the token value; it shows `(saved)` or a mask.
  - Leaving the token input empty keeps the existing token unchanged (does not delete or overwrite it).

Key bindings:

- Focus: `Tab` / `Shift+Tab`, `↑` / `↓`, mouse left click
- Editing: type directly into the focused field (use `Backspace` to delete; paste supported)
- Toggles: `Space` (or `Enter`) on boolean fields
- Commands:
  - `Ctrl+S`: save settings (and token if non-empty)
  - `Ctrl+D`: autosave, then deploy (autosave also runs in `dry_run`)
  - `Ctrl+Q`: quit (asks to save if there are unsaved changes)

Quit confirmation (only when there are unsaved changes):

- `Ctrl+S`: save and exit
- `Ctrl+Q`: exit without saving
- `Esc` / `Enter`: cancel

## Environment variables

These names and defaults are sourced from `src/config.rs`.

Required (or commonly set):

- `XP_DATA_DIR` (default: `./data`)
  - Path to the node data directory. See layout below.
- `XP_ADMIN_TOKEN` (default: empty string)
  - Optional bearer token for admin endpoints. Leaving it empty effectively disables token checks.
  - If you bootstrap via `xp-ops deploy`, the plaintext token is printed once for the operator, while the server stores only `XP_ADMIN_TOKEN_HASH` in `/etc/xp/xp.env`.
    - Show the current configured state on the server: `sudo xp-ops admin-token show` (or `--redacted`).
- `XP_ADMIN_TOKEN_HASH` (optional)
  - Argon2id PHC for the administrator credential. New host-managed writes and joined
    container reconciles require `m=4096,t=3,p=1`.
  - For Docker/Compose, place the PHC only in the host-owned Compose environment file, then
    recreate the service through Compose. Do not place the plaintext token in the Compose file.
- `XP_METRICS_SCRAPE_TOKEN_HASH` (optional)
  - Argon2id PHC (`m=4096,t=3,p=1`, plaintext at least 32 bytes) for the read-only scrape
    credential. Empty disables `/api/metrics` and keeps the node out of target discovery.
  - A hash this build cannot verify counts as unset: the node answers 404, stays out of the
    directory, and warns at startup. That is `m` above 4096, `t` above 3, `p` other than 1, a salt
    or digest too short to verify, or a literal copy of `XP_ADMIN_TOKEN_HASH`; a cheaper in-profile
    hash (`m=1024,t=1,p=1`) is verified with its own parameters, so publication stays on.
  - Host-managed nodes read it from `/etc/xp/xp.env` (`sudo xp-ops metrics-token set`);
    Docker/Compose nodes read it from the host-owned Compose environment file, exactly like
    `XP_ADMIN_TOKEN_HASH`.
  - Only the hash belongs in the environment file; the collector holds the plaintext.
- `XP_XRAY_API_ADDR` (default: `127.0.0.1:10085`)
  - Address of the local `xray` gRPC API.
- `XP_REVERSE_MESH_ENABLED` (legacy compatibility input; runtime remains quarantined)
  - The current release ignores this input for Native Reverse execution. Existing assignments are
    preserved for diagnosis, Direct/Public control-plane paths remain available, and re-enable is
    not exposed through environment, API, or Web controls.
- `XP_XRAY_HEALTH_INTERVAL_SECS` (default: `2`, allowed range `1..=30`)
  - Probe interval for `xray` gRPC availability.
- `XP_XRAY_HEALTH_FAILS_BEFORE_DOWN` (default: `3`, allowed range `1..=10`)
  - Consecutive probe failures before reporting `xray.status=down`.
- `XP_XRAY_RESTART_MODE` (default: `none`)
  - `none|systemd|openrc`. When enabled, `xp` requests an init-system restart after `xray` is marked down.
- `XP_XRAY_RESTART_COOLDOWN_SECS` (default: `30`, allowed range `1..=3600`)
  - Minimum time between restart requests (prevents restart storms).
- `XP_XRAY_RESTART_TIMEOUT_SECS` (default: `5`, allowed range `1..=60`)
  - Timeout for the restart command invocation.
- `XP_CLOUDFLARED_HEALTH_INTERVAL_SECS` (default: `5`, allowed range `1..=60`)
  - Probe interval for cloudflared service status (`systemctl is-active` / `rc-service status`).
- `XP_CLOUDFLARED_HEALTH_FAILS_BEFORE_DOWN` (default: `3`, allowed range `1..=10`)
  - Consecutive failures before reporting `cloudflared=down`.
- `XP_CLOUDFLARED_RESTART_MODE` (default: `none`)
  - `none|systemd|openrc`. `none` means cloudflared is treated as disabled in runtime pages.
- `XP_CLOUDFLARED_RESTART_COOLDOWN_SECS` (default: `30`, allowed range `1..=3600`)
  - Minimum time between cloudflared restart requests.
- `XP_CLOUDFLARED_RESTART_TIMEOUT_SECS` (default: `5`, allowed range `1..=60`)
  - Timeout for cloudflared restart command invocation.
- `XP_CLOUDFLARED_SYSTEMD_UNIT` / `XP_CLOUDFLARED_OPENRC_SERVICE`
  - Init-system target names for cloudflared restart/probe.
- `XP_CLOUDFLARE_DDNS_ENABLED` (default: `false`)
  - Enables runtime DDNS reconciliation for `XP_ACCESS_HOST`.
- `XP_CLOUDFLARE_DDNS_TOKEN_FILE` (default: `/etc/xp/cloudflare_ddns_api_token`)
  - Path to the Cloudflare API token file that `xp` can read at runtime.
- `XP_CLOUDFLARE_DDNS_ZONE_ID` (default: empty)
  - Optional explicit Cloudflare zone id. When empty, `xp` derives the zone from `XP_ACCESS_HOST`.
- `XP_CLOUDFLARE_DDNS_IPV4_URL` / `XP_CLOUDFLARE_DDNS_IPV6_URL`
  - Public IP echo endpoints for IPv4 / IPv6 detection. Defaults to `https://cloudflare.com/cdn-cgi/trace`.
- `XP_CLOUDFLARE_DDNS_INTERVAL_SECS_WITH_MONITOR` (default: `300`, allowed range `30..=3600`)
  - Base DDNS poll interval when cloudflared runtime monitoring is enabled.
- `XP_CLOUDFLARE_DDNS_INTERVAL_SECS_NO_MONITOR` (default: `60`, allowed range `30..=3600`)
  - Base DDNS poll interval when cloudflared runtime monitoring is disabled.
- `XP_CLOUDFLARE_DDNS_FAST_INTERVAL_SECS` (default: `30`, allowed range `10..=600`)
  - Fast-mode DDNS poll interval after cloudflared recovery-style hints.
- `XP_CLOUDFLARE_DDNS_FAST_WINDOW_SECS` (default: `300`, allowed range `30..=3600`)
  - Duration of the fast-mode DDNS polling window.
- `XP_CLOUDFLARE_DDNS_FAMILY_MISSING_GRACE` (default: `3`, allowed range `1..=10`)
  - Consecutive hard-missing observations before deleting an `A` or `AAAA` record.
- `XP_VLESS_CANARY_BIND` (default: `127.0.0.1:39043`)
  - Loopback bind address for the TLS canary used by xp-managed VLESS/REALITY fallback.
- `XP_VLESS_CANARY_ACME_DIRECTORY_URL` (default: `https://acme-v02.api.letsencrypt.org/directory`)
  - ACME directory for DNS-01 certificate issuance.
- `XP_VLESS_CANARY_ACME_CONTACT_EMAIL` (default: empty)
  - Optional ACME contact email.
- `XP_VLESS_CANARY_CLOUDFLARE_TOKEN_FILE` (default: `/etc/xp/cloudflare_ddns_api_token`)
  - Path to the Cloudflare API token file used for DNS-01 challenges. By default it reuses the same xp-readable runtime token file as DDNS.
- `XP_VLESS_CANARY_CLOUDFLARE_ZONE_ID` (default: empty)
  - Optional explicit Cloudflare zone id for DNS-01; when empty, `xp` first reuses `XP_CLOUDFLARE_DDNS_ZONE_ID` when present, and only falls back to deriving the zone from `XP_ACCESS_HOST` when the DDNS zone is also unset.
- `XP_VLESS_CANARY_DNS_PROPAGATION_TIMEOUT_SECS` (default: `180`)
  - Maximum wait budget for the DNS-01 TXT to become visible through both Cloudflare and Google
    DNS-over-HTTPS resolvers before ACME validation starts. Nodes do not need direct authority
    access on UDP/TCP port 53.

DDNS runtime notes:

- `xp` starts one DDNS probe immediately on startup.
- `xp` only updates Cloudflare when the observed public IP actually changes.
- `cloudflared` is only used as a heuristic fast-mode trigger (`down -> up` / `became available`), never as the source of truth for public IPs.
- Probe timeouts or transient upstream errors do not delete records; only repeated hard evidence of a missing address family can remove `A` / `AAAA`.
- Nodes with only IPv4 connectivity are healthy DDNS targets: IPv6 `network unreachable`, `no route`, unsupported address family, or local address assignment failures are treated as missing IPv6 candidates rather than runtime degradation.
- DDNS is `up` when a family is detected and its DNS record is synchronized in the current round.
  Errors for the other family remain visible; this status does not guarantee reachability for every client.
  Probe-target family mismatches and uncertain observations reset the affected missing count.
  They never authorize record deletion.

Optional quota knobs:

- `XP_QUOTA_POLL_INTERVAL_SECS` (default: `10`, allowed range `5..=30`)
- `XP_QUOTA_AUTO_UNBAN` (default: `true`)

Optional Raft election knob:

- `XP_RAFT_ENABLE_ELECT` (default: `true`, CLI `--raft-enable-elect <BOOL>`)
  - Strictly validated boolean input on startup (`true`/`false`, `yes`/`no`, `y`/`n`, `1`/`0`,
    `on`/`off`, case-insensitive; empty, whitespace-padded, or invalid values fail startup).
  - Node-local OpenRaft `enable_elect` setting; the switch itself adds no Raft protocol, schema,
    membership, or WAN timeout changes.
  - Setting `XP_RAFT_ENABLE_ELECT=false` keeps the node a full Raft voter for quorum, log
    replication, and traffic forwarding, while disabling timeout-driven automatic elections.
  - XP runs OpenRaft 0.10.2 with Pre-Vote enabled (`enable_pre_vote = Some(true)`) for
    timeout-driven automatic elections. A voter first asks peers over the signed internal
    `POST /raft/pre-vote` RPC whether they would grant a vote; peers evaluate leader lease,
    quorum-ack lease, and last-log-id without persisting a vote or changing term. A lagging or
    one-way-partitioned voter therefore cannot inflate its term and disrupt a healthy leader.
  - Host-managed `/etc/xp/xp.env` preserves the value across `xp-ops deploy`, `xp-ops upgrade`,
    and token updates; Docker/Compose forwards it from the host environment.
  - Keep at least two stable `XP_RAFT_ENABLE_ELECT=true` voters in a multi-node cluster, and do
    not set `false` on a single-node bootstrap cluster.
  - Emergency manual `xp-ops xp transfer-leader` (`Trigger::elect(false)`, skip Pre-Vote) still
    works when `XP_RAFT_ENABLE_ELECT=false` and campaigns immediately even while the local leader
    lease is valid.
  - `XP_RAFT_ENABLE_ELECT=false` does not force a current leader to step down on restart. OpenRaft
    0.10 has `enable_leader_restore = Some(true)`: a restarted former leader starts a higher-term
    election independent of `enable_elect` (leadership still requires quorum approval). When
    disabling automatic elections on the current leader, hand leadership to a stable
    `XP_RAFT_ENABLE_ELECT=true` voter first so the former leader's persisted vote becomes a
    follower vote at a higher term and restart does not trigger leader restore.
  - Rolling upgrade from a 0.9 node: 0.10 peers send signed `/raft/pre-vote` and
    `/raft/transfer-leader` RPCs. A 0.9 peer without `/raft/pre-vote` answers an unsigned HTTP
    404 from its outer SPA fallback, which XP treats as granting so the mixed cluster stays live;
    signed 404 responses and transport failures are never grants.
    Full Pre-Vote protection and prompt removed-leader transfer require every voter upgraded to
    0.10. Named-field JSON Vote, AppendEntries, and ForwardToLeader messages remain
    cross-version compatible (new fields are optional); serialized error bodies do not. XP keeps
    the chunked v1 snapshot and append wire via `openraft-legacy`, persists local snapshot metadata
    with the derived `snapshot_id` slot, and keeps named-field JSON Vote/Entry/membership/snapshot
    payloads 0.9-readable; binary rollback can read 0.10-written Raft data without a data-dir
    restore.
  - `GET /api/cluster/info` additionally exposes `state`, `last_applied`, `last_log_index`, and
    `leaderless_for_secs` (null only for a leader; non-leaders report time since last accepted
    leader contact or process start, including stale committed leader votes). `xp-infra audit`
    fails `cluster_leader` when a follower's `leaderless_for_secs` reaches 300 seconds even if
    `leader_api_base_url` still names the stale leader (shorter empty-URL startup transients
    report `INFO cluster_leader_startup_transient`; an older server without the additive
    `leaderless_for_secs` field also fails when its follower has an empty
    `leader_api_base_url`), and fails `cluster_applied` when local
    `last_log_index - (last_applied or 0)` exceeds 1000 entries.

Optional inbound IP geo knobs:

- `XP_IP_GEO_ENABLED` (default: `false`)
  - When enabled, `xp` resolves newly-seen inbound public IPs via the free `country.is` hosted API.
  - Note: this sends observed client IPs to a third-party service.
  - On host-managed nodes, set it during deployment with `xp-ops deploy --ip-geo` or the TUI
    switch. Omitting either preserves an existing value and does not add the key to a new node
    env file.
- `XP_IP_GEO_ORIGIN` (default: `https://api.country.is`)
  - Override the hosted API origin (e.g. self-hosting the same interface or special network environments).

An example env file is provided at `docs/ops/env/xp.env.example`.

## Inbound IP usage prerequisites

To expose minute-level inbound IP usage in the admin UI, the node must enable Xray online stats. Geo enrichment can optionally use the free `country.is` hosted API (`XP_IP_GEO_ENABLED=true`) and no longer requires local MMDB files or a dedicated Geo settings page.

1. Required: Xray static config enables `statsUserOnline=true` together with the existing traffic stats and reclaim profile (`handshake=4`, `connIdle=300`, `uplinkOnly=2`, `downlinkOnly=5`).
2. When `XP_IP_GEO_ENABLED=true`, nodes need outbound HTTPS access to `https://api.country.is/` so new public IPs can be resolved on first sight.
3. The node egress probe used by Mihomo region auto-grouping also relies on outbound HTTPS access to the public IP trace endpoint (default `https://cloudflare.com/cdn-cgi/trace`) and to `https://api.country.is/`.
4. `xp` caches resolved IP geo/operator fields inside `inbound_ip_usage.json`; API lookup failures only leave the affected fields empty and do not interrupt quota collection (the admin UI will show an `ip_geo_lookup_failed` warning after failed lookups).

Operational notes:

- No local Geo DB download/update job runs anymore, so `${XP_DATA_DIR}/geoip` is not used by the default IP usage pipeline.
- Upgrades from releases that used managed DB-IP geo enrichment must opt in again via `XP_IP_GEO_ENABLED=true`; otherwise `geo_source=missing` and geo fields stay empty.
- `statsUserOnline` is required for the online IP snapshot itself. If it is missing, `xp` keeps quota collection running and returns an `online_stats_unavailable` warning to the admin UI.
- `xp-ops init` now writes `/etc/xray/config.json` with the level-0 reclaim profile and `statsUserOnline=true` by default; nodes provisioned before this change should verify their static config before rollout.

Quick checks on a node:

```
jq '.policy.levels["0"]' /etc/xray/config.json
ls -l "${XP_DATA_DIR}/inbound_ip_usage.json" || true
jq '.online_stats_unavailable' "${XP_DATA_DIR}/inbound_ip_usage.json" 2>/dev/null || true
```

## Node TCP connection history prerequisites

To expose minute-level TCP connection history in the admin UI, the node must run on Linux and allow `xp` to read the local `/proc/net/tcp` and `/proc/net/tcp6` socket tables.

1. Required: the node OS is Linux. Non-Linux platforms return an `unsupported_platform` warning instead of a zero-value chart.
2. Required: business endpoints are configured in xp state with their actual listen `port`, because TCP history maps counts by node-local endpoint port.
3. Scope: full-site sampling records `inbound`, `control_plane`, `outbound_runtime`, and
   `outbound_other`. Node Details shows the full-site total plus class stack, and keeps the
   legacy inbound chart below it for endpoint-level inspection.
4. Retained for compatibility: the legacy inbound chart still covers only business endpoint
   listen ports. The full-site chart above it already includes the XP admin port, Xray API,
   `cloudflared`, and outbound sockets.
5. Storage: xp persists the most recent 7 days of inbound-compatible samples in
   `${XP_DATA_DIR}/tcp_connection_usage.json` and full-site raw minutes in
   `${XP_DATA_DIR}/tcp_connections.sqlite3`.

Operational notes:

- The legacy inbound chart aggregates selected endpoints by direct per-minute summation; there is
  no cross-endpoint deduplication.
- The full-site chart separates `control_plane`, `outbound_runtime`, and `outbound_other`, so it is
  the panel to read when Xray, `xp-proxy`, or another local process is the suspected source.
- TCP history is independent from Xray `statsUserOnline`; missing online IP stats do not block TCP connection sampling.
- Socket read failures surface as warnings in the admin UI and do not interrupt the quota worker main flow.
- Preserve `tcp_connections.sqlite3` with the other data files on upgrade; the legacy JSON mirror
  remains inbound-only.
- Set `XP_SQLITE_WRITE_DIAGNOSTICS=1` to log one `sqlite write diagnostics` line per 30 seconds per
  WAL database and publish `${XP_DATA_DIR}/sqlite-write-diagnostics.json` with appended and
  checkpoint-backfilled byte counts per SQLite store, plus rewrite counts for
  `service_runtime.json` and `raft/wal/log.json`. The probe only reads the `-shm` WAL-index header
  and file metadata; unset it after attribution.

Quick checks on a node:

```
uname -s
ls -l "${XP_DATA_DIR}/tcp_connection_usage.json" || true
ls -l "${XP_DATA_DIR}/tcp_connections.sqlite3" || true
ss -tn state established '( sport = :443 or sport = :8443 )' || true
head -n 5 /proc/net/tcp
```

## VLESS transport migration (XHTTP/XMUX)

New VLESS Reality endpoints use XHTTP/XMUX to let Mihomo reuse one HTTP/2 TCP transport after the
pool is warm. Existing endpoints deliberately remain on Vision/TCP until an administrator changes
that endpoint's **Advanced: VLESS transport** setting; an XP upgrade alone does not change the
wire transport of existing subscribers.

Before changing an endpoint, upgrade the node to a release that bundles Xray `v26.3.27` or newer
and confirm every affected client runs Mihomo `v1.19.29` or newer. Change one endpoint at a time:

1. Select **XHTTP / XMUX** and save. XP removes and rebuilds that endpoint's Xray inbound, so
   active connections on that endpoint are interrupted briefly.
2. Re-render and refresh the affected YAML subscriptions. The new profile carries `network: xhttp`
   and the endpoint's configured XMUX policy (one connection by default).
   An old Vision/TCP profile cannot connect to the rebuilt inbound.
3. Observe new connection samples after the historical chart window has rolled forward. The TCP
   chart still combines business traffic and Mesh traffic, so use the endpoint's new steady-state
   samples rather than an old 24-hour peak as the migration verdict.

To roll back, select **Vision TCP**, save, and refresh the same clients again. Do not switch every
endpoint simultaneously: verify one subscriber path first, then proceed endpoint by endpoint.

## Data directory layout (`XP_DATA_DIR`)

The runtime persists its identity, raft state, and snapshots under `XP_DATA_DIR`. This layout matches the code in:

- `src/cluster_metadata.rs`
- `src/raft/node.rs`
- `src/state.rs`

```
${XP_DATA_DIR}/
  cluster/
    metadata.json
    cluster_ca.pem
    cluster_ca_key.pem
    node_cert.pem
    node_key.pem
    node_csr.pem
  raft/
    wal/
    snapshots/
  state.json
  usage.json
  history.sqlite3
  uptime.sqlite3
  tcp_connections.sqlite3
  node_history_cache.json
  inbound_ip_usage.json
  service_runtime.json
  ddns_state.json
  resource_metrics.sqlite3
  resource-runtime-identities.json
  history.sqlite3.diagnostics.json
```

Notes:

- `cluster/` holds long-lived identity and TLS assets. Treat `cluster_ca_key.pem` as sensitive (private key).
- `raft/` holds the raft write-ahead log and snapshots.
- `state.json` and `usage.json` are raft-backed JSON snapshots; on schema mismatches, startup fails instead of silently migrating.
- `history.sqlite3` is the local repository replica database. SQLite uses WAL and bounded
  checkpoints with incremental page release; XP never runs an unbounded `VACUUM` in the service
  path. Persistent low disk space or a repository quota stops new history writes while Raft and
  normal control-plane operations remain available. History control state is committed by urgency:
  capture/receive/tombstone/gap/backfill progress commits with its rows, while maintenance cursors
  and delivery observability coalesce to a five-minute boundary; an unchanged retention page whose
  expiry probe is empty writes no history rows and still prunes expired repair-cache segments
  (the page does not trigger its own write; the next control-state commit persists it), and
  delivery ACKs do not rewrite the control snapshot per page. A terminal stream quarantine or
  original-source identity binding rides the ACK transaction.
  Pending-head status reads indexed cursor columns; a legacy head with an empty cursor may read
  its signed wire once. Source-side capture stops with `source_storage_guard` below 64 MiB free,
  while repository-side history writes retain the 256 MiB low-space guard. The source-delivery
  outbox is additionally bounded at 128 MiB or 20,000 segments; at 80% either limit source capture
  pauses with durable `journal_capacity_guard`, retaining every unacknowledged row and resuming
  oldest-first once both limits are below 60%. Each replay page is capped at 256 segments and 1 MiB
  of wire data. Operators
  can inspect member capacity,
  coverage, watermarks, gaps, clock skew and `complete` / `partial` / `local_only` query quality
  through the admin repository endpoints; requests have a bounded range, page size and cursor, so
  the endpoints are not an arbitrary SQL or bulk-export interface.
- The three node-local SQLite stores (`uptime.sqlite3`, `resource_metrics.sqlite3`, and
  `tcp_connections.sqlite3`) use the same baseline WAL and incremental-vacuum defaults as
  `history.sqlite3` on new databases (`auto_vacuum = INCREMENTAL`, `wal_autocheckpoint = 256`,
  `journal_size_limit = 1 MiB`, and bounded incremental vacuum), and add a one-time space-guarded
  `VACUUM` conversion for legacy `auto_vacuum = NONE` copies when `live_bytes <= 64 MiB` and free
  space on both `XP_DATA_DIR` and SQLite's resolved writable temporary directory (`SQLITE_TMPDIR`,
  `TMPDIR`, `/var/tmp`, `/usr/tmp`, `/tmp`, `.`) is at least `3 * live_bytes + 32 MiB`:
  - `uptime.sqlite3`: runs a background worker (5s initial delay, 5s drain / 60s idle; 64 pages
    idle or 512 pages while draining rows or freelist) pruning already-enqueued (`enqueued = 1`)
    observations and capture gaps older than 6 hours, ad-hoc `uptime_runs` older than 6 hours,
    expired `uptime_draft_tests` (any state past expiry plus a 15-minute tombstone window, sharing
    the 1,000-row table budget with >10,000 `interrupted` tombstone overflow), and expired
    `uptime_draft_test_idempotency` rows in batches of 1,000 rows per table. Legacy `VACUUM`
    conversion runs only when the batch deletes fewer than 1,000 rows per table. Source delivery
    journal pause (`source_storage_guard` or `journal_capacity_guard`) or quarantine of
    `service_monitor_observation-v1` propagates to `capture_suspended`, pausing new scheduled
    probes (recording coalesced gaps) and returning `409 capture_suspended` from
    `POST /api/admin/monitors/:id/run` without probing the target or writing `uptime_runs`.
  - `resource_metrics.sqlite3`: uses 64-page bounded post-commit incremental vacuum only; periodic
    rollup/gap/alert writes may run the guarded legacy `VACUUM`, enqueue acknowledgements skip
    empty batches and never trigger `VACUUM`, and startup `open` never runs blocking `VACUUM`.
  - `tcp_connections.sqlite3`: uses 64-page bounded post-commit vacuum on regular writes (with
    guarded legacy `VACUUM`), and runs one recovery pass (512 incremental pages on `INCREMENTAL`
    databases, or the space-guarded legacy `VACUUM` on `NONE` databases) before its 80%
    (`76.8 MiB`) budget guard rejects a new minute.
- 缺口报告必须先分类：仍有原始 wire、source journal 或 Ready 副本可验证的为
  `recoverable_gap`，应继续 recovery；经过正式来源、签名和保留边界证据确认无法恢复的为
  `permanent_gap`，属于设计允许的历史不完整性，必须保留并让受影响查询维持 `partial` 与
  `replica_converged=false`；证据不足的为 `unclassified_gap`，必须继续调查。只有
  `recoverable_gap` 与 `unclassified_gap` 均为零，且没有待处理 repair/outbox 或未解释的
  `history_truncated`，才能报告没有未解决的同步异常。`ready`、无新错误或空间下降本身不能
  证明历史已经完整收敛。
- Only configured repository members defer their live journal replay for a missing initial-source
  baseline. Ordinary source nodes and former repositories do not import every peer baseline; a
  newly joined node must not suspend their durable outbox replay. This applies to systemd, OpenRC
  and Docker/Compose senders and does not mark any checkpoint complete.
- 历史源向远端仓库交付时，不得根据源节点本机 receiver 缺少水位或记录而推断远端存在永久缺口。
  本机 receiver repair gap 仅能用于本机接收重放；远端仍使用已持久化的源缺口证据和严格原始签名链。
  曾担任仓库的普通源节点同样适用，不能通过重新赋予仓库角色绕过这一边界。
- sequence summary 与 payload encoding 后台维护只在当前仓库成员运行。
  普通源和已退出仓库角色的节点继续交付持久化队列，保留旧归档供恢复读取，避免反复迁移争用资源。
- Source batch receive remains atomic. A signed sequence-gap or hash-chain rejection of a
  mixed batch without gap evidence triggers bounded retries by independent stream: at most
  eight requests within one shared 60-second repository request budget, retaining each original
  wire and stream order. A legitimate WAN ACK taking longer than fifteen seconds remains eligible;
  the deadline never resets between retries.
  Tombstones run first; their failure, transport ambiguity, authentication failure or storage
  failure stops recovery. Successful streams receive real ACKs while missing-prefix streams
  stay queued. This does not repair an expired prefix or authorize permanent-gap markers.
  The sending XP must include this fix in systemd, OpenRC and container deployments; upgrading
  only the repository receiver cannot change an older sender's batch failure handling.
- Linux/glibc XP sets a two-arena allocator limit before creating Tokio workers, preserving
  an explicit `MALLOC_ARENA_MAX` override. musl and other allocators keep native behavior.
  `TOKIO_WORKER_THREADS` remains the runtime override for nodes whose visible CPU count exceeds
  their intended control-plane concurrency.
- Normal history connections use a 1 MiB retained-journal limit in every deployment mode.
- Repository signed wire segments use a 24-hour anti-entropy cache; canonical rollup rows retain the
  separate 3-day minute, 90-day five-minute and two-year hourly history contract.
- Repository record and signed-segment BLOBs use a checksummed Zstandard level-1 envelope when
  smaller.
  Reads restore exact bytes before queries, export and hashing. Signed wires and keys are unchanged.
  Existing JSON BLOBs migrate through transactional rowid pages with durable cursors.
  The worker wakes every five seconds and processes at most eight pages within two seconds.
  It releases the replica lock between pages.
  Logs report `history repository payload encoding page committed` and saved bytes.
  Read metadata keys `repository_payload_records_cursor_v1` and
  `repository_payload_segments_cursor_v1`;
  A value of `-1` means the table scan is complete. Incremental vacuum releases free pages.
  XP drains the pragma result to completion within its SQLite page budget: 64 pages after
  ordinary commits and 512 after a migration page. Zero performs no work. Free pages count
  toward the physical database size until bounded maintenance releases them.
  There is no full VACUUM, second database, retention reduction or manual checkpoint.
  systemd, OpenRC and Docker/Compose preserve the database and use this same path.
  Builds without the decoder cannot read migrated payloads and must not be deployed over them.
- A safe WAL reset releases idle allocation; active transactions and readers may exceed the limit.
- Capacity still counts the physical database plus WAL and stops history writes when insufficient.
- Operators may preview a persistent local admission quota with
  `sudo xp-ops xp history-repository-quota --quota-bytes 9000000000 --dry-run`, then apply the
  reviewed value with the same command and `--apply --yes` instead of `--dry-run`.
  Containers without xp.env use
  `docker exec xp-101 xp-ops xp history-repository-quota` with
  `--data-dir /var/lib/xp/data --quota-bytes 9000000000 --dry-run`
  (replace `xp-101` with the selected container); apply still requires `--apply --yes`.
  Only the local node's signed identity may set its quota; a remote member or administrator
  Bearer token cannot do so. The command does not edit SQLite directly or evict retained history
  or unacknowledged outbox rows. A quota below current usage stops new history writes.
  systemd, OpenRC and Docker/Compose preserve this local admission setting across restart.
  Runtime capacity reports the enforced local quota. The existing Raft runtime patch publishes
  usage and free space only; `member.capacity.quota_bytes` retains its configured value. A local
  quota difference alone must not trigger repeated usage-only writes. Default 10 GiB is
  10,737,418,240 bytes,
  exceeding decimal 10 GB. Reserve headroom for WAL/SHM and an admitted transaction when choosing
  a value below an external size limit; this is an admission guard, not an OS hard quota.
- Do not delete WAL, manually checkpoint, run full `VACUUM`, or raise quota to bypass the guard.
- `history.sqlite3.diagnostics.json` is a private, bounded operational record for investigating
  slow local repository reads and maintenance. It is atomically replaced by a bounded, coalescing
  writer outside SQLite/backend locks with mode `0600`, capped at 16 KiB, and contains only stable
  operation identifiers, caller classes, SQL templates with placeholders, wall-clock start/finish
  times, monotonic elapsed time, and bounded result counts. It retains both the latest slow event
  and the latest slow leaf SQL event so an outer composite scope cannot hide the blocking query.
  It never contains SQL bind values, history payloads, credentials, or request bodies. See
  `docs/ops/history-storage-diagnostics.md` for the field contract and incident collection steps.
- Repository bootstrap is bounded and resumable: one worker tick handles at most one local page
  and one initial summary page per peer, capped at 128 records and 192 KiB. Before any member is
  `ready`, syncing
  repositories import each peer's node-local history, including another configured syncing
  repository. This establishes the full cluster baseline without recursive repository repair. The
  existing opaque page cursor fixes the first page's snapshot horizon, so new samples cannot keep
  this historical scan open. `syncing` remains visible while pages are in progress, and only a
  fully completed catch-up starts the five-minute readiness window.
  The receiver caps each JSON response body at four times the semantic page budget, rejects
  record-count overflow before typed decoding, then enforces the same 128-record / 192 KiB page
  bound. It validates historical-source and Ready-tiered opaque cursors for length, format,
  forward progress, page-tail binding and stable snapshot/export state; tiered pages use the
  sender's canonical segment-byte budget.
  Tiered keyset recovery follows `contracts/history-sync.md`; never reapply a consumed generation.
  Malformed or regressing pages remain retryable failures and are never checkpointed.
  A local page persists its pending wire set before delivery and commits every acknowledgement
  with the page cursor; a restart replays the original wires and does not allocate new sequences.
- The first local history baseline uses a separate signed backfill stream family: schema records use
  `<stream>-backfill-<source_node_id>` and tombstones use
  `tombstone-backfill-<source_node_id>` with separate backfill state. This page never consumes or
  advances the live source sequence, outbox or hash chain. If the live source epoch is unset, the
  first backfill page durably initializes that identity epoch before creating its independent
  sequence chain. A persisted page resumes only after XP rechecks the cluster binding and derived
  repository identity. It also checks segment ownership, signature, source/epoch/stream, sequence
  continuity and predecessor hash. Wire receive, record/tombstone import, ACK and page cursor commit
  atomically; a failure leaves the exact unacknowledged wires for retry.
  New-format in-flight wires clear only at the durable receive/apply ACK boundary; an old
  source-journal row is deleted only after a real ACK removes that exact segment.
  Repeated deletions receive distinct durable generations. Old source or remote cleanup ACKs cannot
  clear a later deletion; persistence failure retains the prior intent and reports failure.
  User deletion first persists a prepared operation with every known cleanup destination before
  submitting the Raft deletion. The prepared operation does not remove history; a five-second
  recovery worker retries the Raft operation when needed and atomically activates all destination
  cleanups only after a successful committed Raft response. A failed activation remains prepared
  for retry after restart; an in-memory absence after a failed save never activates cleanup.
  An error after preparation does not cancel the requested deletion; it can complete when Raft and
  storage become available again.
  Pending preparations remain in the `node_history` snapshot in `history.sqlite3`; inspect XP logs
  for `prepared user deletion is waiting for Raft` or `recover prepared user history deletion`
  when progress stops. Restore Raft quorum or storage health and let the worker retry.
  Before downgrading to an XP version that does not support prepared deletion recovery, confirm
  that `prepared_user_deletions` is empty on the node; older versions do not preserve that field.
  If a node has not observed the requested user and cannot confirm a quorum-backed leader view,
  deletion returns a retryable `user_deletion_state_unavailable` response instead of guessing that
  the user is absent. After preparation, `user_deletion_pending` means recovery will retry.
  A remove-node operation atomically records its local and remote history cleanup after membership
  removal; the Raft membership operation remains incomplete until that write succeeds.
  Removed nodes are pruned from active and prepared user-cleanup destinations, while empty prepared
  operations remain recoverable. A remote cleanup returns retryable `node_removal_pending` until
  its local in-memory and saved membership both reflect the removal; restore Raft replication or
  storage health and allow the existing cleanup retry to continue.
  Before node-history cleanup runs, user-deletion activation excludes a prepared destination only
  when the saved node set and matching saved removal operation both prove its removal. Missing
  proof retains the destination; a storage error retains the prepared operation for retry.
  Receipt mappings clear before acknowledged intent; interrupted completion retries safely.
  A bounded version-checked scan reclaims legacy orphan mappings without deleting journal rows.
  Source deletion capture takes bounded batches of complete deletion intents, retaining all five
  schemas for a node together. Large node intents can use multiple signed segments. The durable
  intent and real ACK determine the next batch after restart; a partial batch is never treated as
  a complete snapshot for orphan cleanup. A capture or storage failure rolls back staged mappings.
  Stable deletion pages include JSON brackets and separators in the page byte limit.
  For ready peers, one 5-second source cycle drains up to sixteen consecutive summary, repair, or
  tiered export pages per peer within a shared 15-second maintenance budget. The remaining budget is
  split among peers in stable order so a slow peer cannot starve later peers. The summary cursor and
  pending repair IDs are persisted in the peer checkpoint so a restart cannot trigger an unbounded
  bootstrap scan or starve capacity and lifecycle ticks. When the page or time bound is reached,
  the worker returns `InProgress` and resumes from that durable checkpoint on the next replication
  tick.
  Summary pages enumerate repository segment IDs from SQLite metadata only (`id` and tombstone
  phase); they do not read or decode segment payloads. If a peer remains `syncing` after a summary
  timeout, roll out the serving repository first, then observe the next lifecycle retry so its
  durable checkpoint can resume. The history worker uses the peer's public HTTPS `api_base_url`
  for all summary, repair and source-delivery requests and does not select or probe Mesh. Do not
  restart the source, run `VACUUM`,
  clear the
  database, or delete unacknowledged backlog as a workaround.
  During legacy predecessor recovery, the worker sends `source_node_id` with every summary request.
  The serving node filters only the segment-ID inventory for that source through the existing
  phase/keyset index; the opaque cursor and full signed-wire repair validation remain unchanged.
  This prevents a first recovery page from spending its bounded retry budget enumerating unrelated
  repository sources. A missing filter is retained only for ordinary unscoped anti-entropy.
  During initial catch-up, an unavailable or stale Ready member does not block other Ready members
  from receiving their public pages, but it keeps the aggregate catch-up incomplete. The node does
  not start its readiness window until every Ready member has been covered. Keep stale membership
  for explicit operator cleanup; never remove it by editing the checkpoint.
  If a source delivery backlog is unchanged while the serving peer reports a sequence gap, inspect
  the oldest pending segment and its permanent predecessor gap. The serving release must be active
  before retrying; its bounded gap page prioritizes that predecessor before rotating the remainder.
  and the normal retry then resumes contiguous ACKs. Do not edit the checkpoint, clear the journal,
  or delete unacknowledged rows.
  A repair request can cross the seven-day minute-tier cache boundary. The serving response then
  lists the explicitly expired request IDs as `unavailable_segment_ids`; the syncing peer skips
  only those IDs and resumes the saved summary cursor. An unchanged pending set after a release
  indicates the serving node is pre-fix and must be upgraded; never clear the checkpoint or source
  outbox manually.
  初始来源回填每轮最多尝试三个来源；
  每次遍历按持久导入进度排序，所有待处理来源都获得一次尝试后才重试此前来源。
  开始处理某个来源时才记录尝试，前序导入报错不把尚未请求的来源算作已尝试。
  失败只消耗内存中的调度机会，不推进 checkpoint 或 ACK；
  新增来源加入当前遍历，完成或移除的来源退出，重启仅重置调度顺序。
  A retained segment may be the first locally available frame for a source stream and therefore
  have a nonzero sequence plus a predecessor hash that is no longer retained. The ready-peer
  initial backfill path accepts this signed anchor and keeps the stream unverified while requiring
  every following frame to be contiguous. If the receiver already has a continuous watermark and
  the repair response explicitly carries `history_truncated=true`, its first repair page may also
  cross that watermark once for each affected source stream through a tiered handoff; the retained
  anchor may omit its predecessor hash because the local watermark supplies the predecessor
  boundary. XP records that expired prefix as a `source_retention_expired` permanent gap, even when
  wire bounds split the page into multiple responses or an earlier segment is already contiguous.
  The persisted retained-anchor stream marker is historical response state, not per-stream
  completion evidence. The legacy `retained_anchor_repair_response_seen` bit is scoped to the whole
  repair response and must not block another stream from recovering its own handoff. If an older
  release left the marker while the tiered handoff, receiver watermark advance, and permanent gap
  are absent, the next public retry recreates the handoff and reuses the response identity; do not
  edit the checkpoint or clear the backlog manually. If the gap and watermark are already durable
  but the active handoff marker remains after a restart, XP completes it idempotently and clears
  the marker without advancing the watermark a second time.
  Completion commits the receiver watermark, permanent gap, completed handoff and generation
  consumption together. A storage failure restores the previous receiver and checkpoint for retry.
  Final tiered export pages retain their existing 15-minute export lease until natural expiry so
  retention cannot remove the pending repair anchor during the handoff. No lease is extended by
  finalization; normal retention resumes after all bounded leases expire.
  Live source delivery, ordinary anti-entropy, and later repair pages still reject unobserved
  sequence gaps. A `history_truncated=true` response may prove the exact non-permanent gap already
  recorded by a consumed recovery checkpoint. If no transient gap was recorded before a delayed
  retry, continuation is allowed only when the authenticated response carries a matching
  `retained_stream_boundaries` content digest and its first segment equals the source-declared
  minimum retained sequence. Missing or changed boundary evidence remains blocked. Do not bypass
  either boundary by editing the checkpoint.
  A stale retained-anchor marker is recovered in place through the signed local command during the
  approved maintenance window:

  ```text
  xp-ops xp history-repository-recover --peer-node-id <ready-peer> --dry-run
  xp-ops xp history-repository-recover --peer-node-id <ready-peer> --apply --yes \
    --expected-recovery-fingerprint <fingerprint>
  ```

  Official Docker/Compose containers omit `xp.env`. Add the existing data directory in both modes:

  ```text
  docker exec <container> xp-ops xp history-repository-recover \
    --data-dir /var/lib/xp/data --peer-node-id <ready-peer> --dry-run
  ```

  The directory must already contain the local cluster identity. Missing identity fails closed.
  A predecessor partial commit may show `receiver_watermark_repair` in signed dry-run output.
  Inspect its exact completed audit range and the actual `receiver_watermark`: apply finishes only
  that already-declared range and arms a new generation atomically. Missing or mismatched evidence,
  changed checkpoint, fingerprint or capacity remains a rejection; never edit the database or
  rearm a consumed generation manually. Use matching released `xp` and `xp-ops` binaries after
  completing the rolling voter upgrade before applying this recovery.

  Host-managed nodes may omit `--data-dir` to use their configured `xp.env` directory.

  恢复前逐节点完成滚动升级并维持 quorum。

  signed dry-run 的 `cluster_preflight` 包含版本、term、leader 和 membership revision。

  全部 voter 必须返回一致签名视图且 leader 通过 quorum 检查。

  旧节点缺少 preflight 路由时不可 apply。

  状态、容量、版本或 quorum 变化须重新 dry-run，不绕过 fingerprint。

  The fingerprint binds the receiver watermark, prior handoff range, recovery generation, capacity
  budget, and local state. Apply fails closed if any value changes. It never creates a second
  history database, runs full `VACUUM`, changes quota, or deletes source outbox rows. Permanent gaps
  remain visible and keep queries `partial` and `replica_converged=false`.
  Recovery refresh validates each gap page at the unchanged 64-gap limit.

  Both pages merge atomically with the checkpoint without rearming the generation.
  XP binds an interrupted repair response to a digest of the actual returned batch. An older peer
  that omits the digest remains compatible because XP calculates it locally. If the serving batch
  changes while the same pending IDs are durable, XP clears only the stale response identity and
  retries that page; cursors, gaps, tombstones, and handoff state are not edited. A malformed,
  non-advancing, or otherwise unrequested response still fails closed.
  A retained repair segment may belong to a node that has since been retired from cluster
  membership. Replay validates that identity against the deterministic cluster material and
  accepts the signed historical row; live source delivery remains limited to current pinned
  members. Do not remove the retained row or recreate the retired node to unblock catch-up.
  Deep verification partition data is rebuilt separately from the durable SQLite rows in bounded
  keyset pages of up to 2048 rows. The five-second replication worker drains up to 16 pages
  inside a local two-second slice, while query and catch-up paths advance one page. Rebuild
  progress is written on the coalesced five-minute control-state boundary, so an abrupt restart
  replays only bounded cache work. During that rebuild, `partitions_included=false` is expected: segment IDs, gaps, and
  ordinary catch-up still proceed, but the worker must not close the daily deep-verification window.
  Wait for the serving repository's normal maintenance/retry cycles until the cache reports the
  partitions again; an omitted partition list is not an empty history and must not trigger a reset.
  A malformed retained row may defer the partition cache; ordinary segment/gap catch-up continues
  and operators must repair the serving repository's durable row through the normal recovery path.
  The serving release creates the additive `repository_history_segments_sync_order_v2` keyset
  index on startup for existing databases. It preserves the legacy index and every segment payload;
  let normal XP startup finish this one-time creation, then verify health before observing the next
  retry. If index creation fails, XP preserves the external-history SQLite rows and marks its
  history storage unavailable rather than falling back to JSON; repair the local storage condition
  before retrying.
  Do not manually rebuild indexes as a substitute for the release, because summary
  continuation also requires the release's direct five-column keyset seek.
  History summary maintenance uses canonical v3 metadata in the existing database.

  - V3 peers explicitly request `summary_version=3`; predecessors keep v1 fallback.
  - Signed membership capabilities never wait for the history replica lock.
    A busy replica withholds only its optional ready-summary capability.
  - Live capture and replay release duplicate wire windows before receiver rollback checkpoints.
    SQLite retains unacknowledged wires until real ACK; JSON fallback retains its only copy.
    Local replay proofs decode one wire at a time and retain only chain metadata. All wires,
    including future entries, must decode before the proof is accepted.
  - The five-second worker rebuilds bounded pages without copying history or resetting progress.
  - The last dirty-block page publishes completion without requiring an idle tick.
  - Ready local standbys stay eligible; failed standbys retry the HTTPS primary next cycle.
  - Accept retained deep checks only with `partitions_included=true` and `summary_version=3`.
  - Permanent gaps still require `partial` and `replica_converged=false`.
  - Predecessor rollback cannot read v3-prefixed metadata; its deep checks must fail closed.
  - Redeploy the newer binary for in-place metadata rebuilding.

  The release source/release-candidate validation path is the owner-dispatched
  `resource-evidence` GitHub Actions workflow. It runs the signed summary endpoint against 257
  near-limit segments and the 20,000-row source journal benchmark in 128 MiB/no-swap cgroups;
  it records the candidate XP `smaps_rollup` PSS peak during request execution before any rollout
  decision. The workflow checks out the exact target SHA, builds the generated Web shell from that
  SHA, and uploads the raw workload log plus a v2 attestation as `resource-evidence-<run_id>`.
  The release workflow directly verifies and consumes that artifact from `main` (see ADR 0059).
  musl 节点的修复候选使用 `candidate_target=x86_64-unknown-linux-musl` 和已授权的
  `build_version` 运行同一门禁。流程以 Linux 原生 musl 工具链构建候选、验证大型格式化
  Node History JSON 的删除版本读取耗时，并用该候选执行资源工作负载；下载
  `measured-candidate-<run-id>` 中的二进制，核验 source/target、版本和 SHA256 后部署。
  GNU 测量结果不能替代另行本地交叉构建的 musl 候选；这条路径不发布 release，
  部署仍须满足正式升级或已明确授权的候选例外。

  门禁耗时由三部分组成，且只有第一项是测量本身：`cargo build --release` 构建被测候选约
  6 分钟，测试 harness 的两轮编译约 11 分钟，128 MiB/no-swap 工作负载约 5.2 分钟；单 job
  串行执行，因此墙钟时间与步骤累计基本相等。当前总时长约 24 分钟，缓存命中不会显著改变它，
  因为剩余开销几乎全在候选与 harness 的 release 级编译上。
  以下四条路径已实测否决，不要重复尝试：
  - 独立 profile 共享依赖编译行不通：`-C lto` 参与 codegen 指纹，独立 profile 必然重编全部
    依赖。曾令 `resource-gate` 偏离 `[profile.release]` 的 `panic`，结果 1205 个编译单元中
    的依赖被完整编译两遍，总编译从 1388s 升到 1405s。
  - 用环境变量覆盖 `CARGO_PROFILE_RELEASE_LTO` 共享同一 target 目录行不通：覆盖后再次
    `cargo build` 会重编候选二进制，被测对象不再确定。
  - 把两个带筛选的 `cargo test --lib` 与 `--test --no-run` 合并成一次调用行不通：合并后
    该步骤从 6m31s 升到 8m44s，总编译从 1080s 升到 1229s。
  - 把 e2e harness 也改用 `release` 以复用候选的编译单元行不通：`--test` 引入 `--lib`
    不含的 dev-dependencies，依赖解析图不同，该阶段仍重编 365 个单元，并且额外支付 fat LTO
    链接，从 6m31s 升到 7m56s，总编译从 1077s 升到 1275s。

  三次编译的构成固定如下，任一阶段互相都不共享单元：候选 403 个单元、`--lib` harness
  442 个、e2e harness 360 个。
  保留当前拆分：候选保有完整 release profile，harness 使用 `resource-gate`（仅 `lto` 与
  `codegen-units` 与 release 不同）。任何进一步压缩都会改变被测二进制或已证明更慢。

  Retained partition mismatches after segment repair drains trigger the same single-authority
  tiered import followed by a fresh deep summary pass; the member cannot enter `ready` while that
  verification remains unresolved.

  Mesh resource runner inputs are caller-owned: every remote run must provide an explicit `TESTBOX`
  SSH target and `XP_TESTBOX_REMOTE_ROOT`; no host alias or remote root is defaulted by the project.
  Cargo caching is documented in `docs/ops/cargo-cache.md`. The shared Cargo Home contains
  dependency downloads only; candidate and baseline build targets remain inside the owning
  shared-testbox Agent Directory. The disposable run directory is cleaned after evidence capture
  and is never a cache. The formal comparison remains 900 seconds per side.
  Tombstones accepted during `syncing` are persisted locally but their acknowledgement fanout is
  deferred until the member is Raft-`ready`, after which the existing durable acknowledgement page
  retries delivery to all cluster nodes.

### US4 field acceptance: initial history backfill

Use read-only, authenticated samples from the exact candidate release. Record the candidate SHA,
node ID, configured `XP_DATA_DIR`, and collection time. Capture
`GET /api/admin/history-repositories`
on every configured repository node at the start and again after at least one five-minute interval;
if a node is still `syncing`, continue at the normal lifecycle interval until it reaches a terminal
observation. Preserve the response bodies as evidence rather than relying on a UI screenshot.

For each `items[]` entry, verify that `runtime` is present, `storage_mode` is healthy SQLite,
`source_delivery.pending_segments` is zero, every `summary_repairs[*].pending_count` is zero, and
`history_truncated` is false before claiming a complete baseline. Cross-check a bounded history
query
for the same known subject/window: it must be `complete`, not `partial` or `local_only`, and the
top-level response must have no unreachable repository member. A non-zero `gap_count` is an explicit
gap finding; it may be an accepted `ready` state only when the gap is documented as permanent, while
the corresponding history remains `partial` and `replica_converged=false`.

The status response does not expose the local backfill page cursor or completion marker. Therefore
these samples establish repository/API health and live-source drain only; they cannot by themselves
prove that the backfill reached its terminal page. Pair them with exact-current-SHA backfill test
evidence or a separately authorized local checkpoint diagnostic. Without that evidence, the field
acceptance remains incomplete.

Do not call the work complete from `ready` alone, one status sample, a zero pending count observed
only once, a stable record count without page-cursor evidence, or a successful process restart
without proving exact-wire replay. Missing runtime, `partial`, `local_only`, `history_truncated`,
pending repair/backlog, degraded or unavailable storage, changed candidate SHA, or an unexplained
permanent
gap all fail the complete-history claim and must remain in the acceptance report.

- Upgrades repair the legacy zero-time tombstone ledger in place on startup when its mutable
  metadata matches the fixed horizon. This changes only the control snapshot's ledger expiry; it
  does not rewrite signed history, cursors or hashes. Do not remove `history.sqlite3`, replace
  repository members or alter ordinary-node retention configuration for this repair.
- `inbound_ip_usage.json` is a local-only high-frequency store for inbound IP presence (7-day retention, 1-minute bitmap window, Geo cache). It is **not** replicated via raft.
- `node_history_cache.json` stores local node history and Traffic analytics. Traffic sampling runs on
  UTC five-minute boundaries and writes one counter delta to node and real-user rollups. The counter
  source follows the node's ingress runtime: an `xray` node reads Xray per-user stats, an
  `xp-proxy` node reads per-membership counters from the proxy's control socket. A node runs exactly
  one ingress runtime, so a single series never mixes both chains; switching runtime resets the
  baselines once and is reported as `traffic source changed`. It retains at most 588 five-minute
  buckets (49 hours) and 90 UTC daily buckets; hourly rollups are not stored. Endpoint probe traffic
  is included in node totals but is never exposed as a normal user. Each record also stores the last
  sampling state (`active` / `unavailable` / `unsupported`) so the API can explain an empty window
  instead of rendering it as zero traffic.
- Missing samples, first tracking, and counter resets remain partial and are surfaced as warnings; operators must not treat gaps as zero traffic. Deleting a user clears its stored history, deleting a node clears its node and user-node history, and removed memberships expire naturally with the retention windows. These node-data retention semantics are unchanged by the repository storage-medium migration.
- `service_runtime.json` stores local runtime status/event history used by `/api/admin/nodes/*/runtime` views (7-day window, local node only).
- `ddns_state.json` stores local Cloudflare DDNS reconcile state (last synced IPs, record ids, error state, fast-mode window). It is **not** replicated via raft.
- `resource_metrics.sqlite3` stores bounded Resource Monitoring minute rollups, policy cache, alerts,
  and capture gaps. It uses WAL, retains no 15-second raw samples, and survives systemd, OpenRC,
  and Compose upgrades.
- `resource-runtime-identities.json` is a private, container-only entrypoint file containing the
  current Xray and optional cloudflared PID/start-time identities. XP validates it before reading
  `/proc`; operators must not create or edit it manually.
- Geo enrichment uses a hosted API (`https://api.country.is/`); there are no local Geo DB files under `XP_DATA_DIR`.

## Service examples

### systemd

See:

- `docs/ops/systemd/xp.service`
- `docs/ops/systemd/xray.service`
- (optional) `docs/ops/systemd/cloudflared.service`

Recommended workflow:

1. Copy the unit files to `/etc/systemd/system/`.
2. Copy `docs/ops/env/xp.env.example` to `/etc/xp/xp.env` and edit as needed.
3. Ensure `XP_DATA_DIR` exists and is writable by the service user; this includes the local
   `history.sqlite3` repository database when the node is configured as a repository.
4. Enable and start services:

```
sudo systemctl daemon-reload
sudo systemctl enable --now xray.service
sudo systemctl enable --now xp.service
```

### OpenRC (Alpine-like)

See:

- `docs/ops/openrc/xp`
- `docs/ops/openrc/xray`
- (optional) `docs/ops/openrc/cloudflared`

Suggested workflow:

1. Copy scripts to `/etc/init.d/` and make executable.
2. (Optional) Configure environment variables via OpenRC's `/etc/conf.d/<service>` mechanism.
   Keep `XP_DATA_DIR` writable by the `xp` service user so the repository SQLite database survives
   restart. The generated `xp` service uses `supervise-daemon` with a two-second respawn delay and
   unlimited respawns, so an XP crash is recovered by OpenRC without changing systemd or container
   behavior.
3. Add to default runlevel and start:

```
sudo rc-update add xray default
sudo rc-update add xp default
sudo rc-service xray start
sudo rc-service xp start
```

Managed Xray services default to `GOMEMLIMIT=48MiB` and `GOGC=100` on systemd, OpenRC, and Docker/Compose. Use a separate systemd drop-in, an OpenRC `/etc/conf.d/xray` value, or the container `XP_XRAY_GOMEMLIMIT` / `XP_XRAY_GOGC` variables for an explicit operator override; host upgrades and generated service assets preserve those overrides. XP-generated legacy Xray `32MiB/100` and `16MiB/50` defaults are migrated during managed-runtime backfill.

### Cloudflare Tunnel transport

Managed cloudflared services default to `--protocol http2`. This avoids
startup stalls on networks that block outbound QUIC/7844. Override only when
the local network has verified QUIC support:

- systemd: add `Environment=XP_CLOUDFLARED_PROTOCOL=quic` in a separate
  `cloudflared.service.d/` drop-in.
- OpenRC: set `XP_CLOUDFLARED_PROTOCOL=quic` in `/etc/conf.d/cloudflared`.
- containers: pass `XP_CLOUDFLARED_PROTOCOL=quic` to `xp-ops container run`.

Managed cloudflared also defaults to `GOMEMLIMIT=12MiB`, `GOGC=50`, and
`TUNNEL_MANAGEMENT_DIAGNOSTICS=false`. Existing XP-generated `8MiB` defaults
in complete managed templates are upgraded to `12MiB`; explicit operator
overrides remain unchanged. Upgrade inspection includes systemd drop-ins under
`/usr/lib`, `/usr/local/lib`, `/run`, and `/etc`, including same-name masking by
higher-priority directories. If a lower-priority directory already owns the
managed filename, XP leaves it active instead of masking it. `EnvironmentFile`
paths are normalized without escaping the managed root. Legacy custom/provider OpenRC scripts have no
durable ownership marker, so an existing `8MiB` value in those scripts is
preserved and must be changed explicitly after operator review. The exact
known provider wrapper is migrated only when it is a regular file; symbolic
links and other custom filesystem objects remain untouched.

## Upgrade and rollback strategy

### Recommended: upgrade via `xp-ops` (GitHub Releases)

`xp-ops` can upgrade both `xp` and `xp-ops` from GitHub Releases (Linux musl assets).

Upgrade both `xp` and `xp-ops`:

```
sudo xp-ops upgrade --version latest
```

Current rollout semantics:

- `xp-ops upgrade` first locks the target release.
- It upgrades `xp`, installs the checksummed release-managed Xray and cloudflared pair when
  present, then quiesces `xp` for the managed-runtime activation window. It rewrites
  `/etc/xray/config.json`, restarts Xray and cloudflared, and starts `xp` again only after both
  runtime services are ready, before replacing `xp-ops` itself. On OpenRC, each managed restart
  is `stop -> stopped -> start -> started`; `stopping` and every unrecognized status are
  nonterminal. This prevents XP's runtime recovery loop from racing an OpenRC service transition.
- A release contains a checksummed `xp-proxy` asset and matching service assets. Runtime selection
  is node-local, never Raft state. `xp-ops deploy --runtime auto` (the default) preserves a
  persisted runtime, keeps legacy Xray on a node that has XP env or cluster identity but no
  persisted runtime, and selects `xp-proxy` only for a genuinely fresh node. The fresh choice is
  persisted in `/etc/xp-ops/deploy/runtime-selection.json` before any join/`xp.env` mutation, so a
  retried deploy cannot be misclassified as legacy. An explicit `--runtime` that differs from a
  persisted choice fails and points at `xp-ops runtime switch --to <target> --yes`.
  `xp-ops runtime status` reads the persisted state; `xp-ops runtime switch` performs the
  stop, port-release, start, readiness and XP restart sequence and reconciles boot enablement
  (selected runtime enabled, other runtime disabled). A failed switch stops both ingress services,
  disables both ingress boot entries and records a failed state; it never silently changes owner.
  `xp-ops upgrade` preserves the persisted runtime and only reconciles boot enablement.
- Native control protocol v3 binds `xp` and `xp-proxy` into one same-version pair. `xp-ops upgrade`
  installs and restarts `xp` first and replaces the managed runtime afterwards, so a running old
  proxy keeps serving its old generation and listeners while the new `xp` rejects its status
  response and per-membership sampling stops. A partial replacement is an unsampled ingress, not a
  stopped one: stopping the proxy and replacing or restoring both binaries belong to the same step,
  including a rollback to a v2 release.
- `xp-ops upgrade` now downloads and verifies the target release's `xp-ops` before any service
  stop or binary replacement and reads its `status --json` control protocol. If the target speaks
  a different control protocol, the command fails with `pair_cutover_required` and prints the
  verified target driver path. Run that driver's `upgrade --version VERSION` to perform the pair
  cutover; the installed driver must never attempt the protocol-changing transaction itself.
- Deferring the `xp-ops` replacement prevents a self-update from ending the locked release phase before the service binaries and managed runtimes are updated.
- A service restart is accepted only after systemd reports the unit active or OpenRC reports the
  service started on two successive checks. OpenRC stop is likewise accepted only after two exact
  `status: stopped` observations. This prevents an asynchronous OpenRC transition from being
  reported as a completed upgrade.
- During static config rewrite, `xp-ops upgrade` preserves the authoritative `XP_XRAY_API_ADDR` binding for the `api` inbound and removes the retired legacy control-plane proxy inbound when present.
- If runtime installation, configuration reconciliation, or either service restart fails, `xp-ops upgrade` restores the previous runtime pair and `xp`; Xray config and a self-upgraded `xp-ops` are also restored when applicable. XP starts again only after the restored runtime pair is confirmed ready. If that confirmation fails, XP remains stopped and the upgrade reports `rollback_failed` for explicit operator recovery.
  Snapshot activation is a separate condition: when the restored runtime pair is ready but the
  native snapshot never becomes active, both services stay running and the upgrade reports
  `rollback_failed` with the last observed control status.

Useful flags:

- `--dry-run` prints the resolved release + actions without downloading/writing/restarting.
- `--prerelease` (only with `--version latest`) selects the newest prerelease instead of stable.
- `--repo <owner/repo>` (or `XP_OPS_GITHUB_REPO=<owner/repo>`) overrides the default source repo.

On a history repository, `xp-ops upgrade` replaces binaries and never copies `${XP_DATA_DIR}`.
Before crossing a release that splits receiver stream state into `repository_receiver_streams`,
take a consistent `history.sqlite3` copy including `-wal`/`-shm` (SQLite backup or a stopped-node
copy). An automatic rollback restores the old binary only, which fails closed on a split database;
restore that copy before downgrading.

UI notes:

- The Web UI header shows the current `xp` version (clickable) and can check whether a newer stable GitHub Release exists. Automatic focus checks may use the node's short-lived latest-release cache; the popover's manual Check bypasses that cache.
- On host-managed systemd/OpenRC nodes, the Web UI can start a local in-place upgrade for the
  current node after admin confirmation. The actual upgrade is still performed by `xp-ops upgrade`
  through a restricted one-shot root runner.
- Docker / Compose nodes do not support in-container Web automatic upgrade. Upgrade them from the
  host by changing the image tag or digest and restarting the container.
- If you override the upgrade source repo via `XP_OPS_GITHUB_REPO`, the version check uses the same repo.
  The Web start API also uses this server-side repo setting and ignores browser-supplied repo
  overrides.

Web-triggered local upgrade contract:

- `xp` exposes admin-only `GET /api/admin/upgrade/status` and `POST /api/admin/upgrade/start`.
- The start request must include the confirmed release tag, for example `v0.3.0`; `latest` is
  intentionally not accepted by the Web start API.
- `xp` writes the restricted request to `${XP_DATA_DIR}/upgrade/request.json` and records durable
  status at `${XP_DATA_DIR}/upgrade/status.json`.
- Only one active job is allowed. A second start request while a job is `running` or `restarting`
  returns `409 upgrade_already_running`. The short start critical section is protected by an
  advisory lock on `${XP_DATA_DIR}/upgrade/start.lock`; the file may persist, but only a live lock
  holder blocks a request. The lock is released before the host trigger runs.
- The Web UI starts a same-tab observation before it sends start and polls status every 2.5 seconds.
  If the restart boundary returns an unstructured 5xx or drops the connection, that response is
  treated as unknown rather than failed; the client keeps observing the durable status for up to 60
  seconds and restores the remaining window after a same-tab refresh.
- During observation the popover stays visible, Upgrade remains disabled, and the header keeps a
  spinner. The operator may close the popover with outside click or Esc without cancelling the
  observation. A terminal status (`succeeded`, `failed`, or `unsupported`) ends it; a 60-second
  timeout stops automatic polling and keeps Upgrade locked until a manual Status query finds an
  active job (new window) or an idle/terminal state (unlock).
- After `409 upgrade_already_running`, the Web client refreshes status immediately. A current
  `running` / `restarting` job continues through the normal observation window. If the node reports
  only an older terminal status or idle, the client shows a stale-conflict error and unlocks
  Upgrade immediately.
- If a host one-shot runner fails before it can write a terminal status, the status endpoint
  reconciles the stale active status to `failed` instead of reporting `running` forever. On systemd
  nodes this reconciliation uses `xp-upgrade.service` failure state as the durable local fact; on
  OpenRC nodes it uses the `xp-upgrade` crashed state.

Host-managed root delegation:

- systemd nodes use `xp-upgrade.service` as a root one-shot service. `xp-ops init` writes a
  root-owned fixed helper at `/usr/local/libexec/xp-upgrade-trigger` plus
  `/etc/sudoers.d/91-xp-upgrade`, allowing the `xp` user to run only that helper and its no-op
  `--check` probe. The helper starts only `xp-upgrade.service`.
- The systemd one-shot unit must call `/usr/local/bin/xp-ops _upgrade-runner` directly.
  `XP_DATA_DIR` is supplied by `Environment=XP_DATA_DIR=...` plus `/etc/xp/xp.env`, so the unit must
  not wrap the command in `/bin/sh -c` just to pass `--data-dir "${XP_DATA_DIR:-...}"`. systemd can
  consume that shell expression before the runner sees it.
- `xp-ops init` also writes a narrow systemd polkit rule for hosts whose polkit exposes `unit` and
  `verb` action details. CentOS 7-class polkit does not expose those details reliably, so Web
  upgrade support must not depend on the polkit rule alone.
- OpenRC nodes use `xp-upgrade` as a root one-shot service. `xp-ops init` writes the root-owned
  fixed `/usr/local/libexec/xp-openrc-upgrade-trigger` helper and appends two narrow doas rules:
  `xp` may run only the helper's `--check` and `start` actions. The helper verifies the executable
  runner and exact rules as root; `start` zaps only a crashed fixed service before starting it.
  The service backgrounds the runner, records its PID, and zaps its OpenRC state after every exit.
  This lets the service verify a root-owned `0600` `/etc/doas.conf` without granting it read access
  and prevents completed one-shots from remaining started or crashed.
  On an existing node that predates this helper, run `sudo xp-ops init` once after the ordinary
  `sudo xp-ops upgrade --version latest` has completed. The old running `xp-ops` cannot execute
  release code that it has not installed yet, so this root-approved reinitialization is required;
  readiness checks must not start the one-shot service as an implicit migration.
- When recovering a node created by the older direct-`rc-service` contract, first prove the durable
  status is terminal and no `_upgrade-runner` or transaction lock is live. Then remove only the
  exact stale `start.lock`, run `rc-service xp-upgrade zap`, perform one normal Web upgrade as a
  canary, and run the upgraded `xp-ops init` to backfill the helper and doas policy. Require the full
  node audit to pass before applying the recovery to any additional node.
- Reference samples live at:
  - `docs/ops/systemd/xp-upgrade.service`
  - `docs/ops/systemd/xp-upgrade-trigger`
  - `docs/ops/systemd/sudoers-xp-upgrade`
  - `docs/ops/systemd/xp-upgrade.polkit.rules`
  - `docs/ops/openrc/xp-upgrade`
  - `docs/ops/openrc/xp-upgrade-trigger`
  - `docs/ops/openrc/doas-xp-upgrade.conf`

Rollback notes:

- `xp-ops upgrade` 的 release 元数据请求总上限为 60 秒，每个下载总上限为 15 分钟；两者共享
  10 秒连接和 30 秒读取空闲上限。超时沿既有失败路径退出，清理本次未完成下载并保留原目标文件。

- Before every host-managed upgrade, `xp-ops` removes only its own old regular-file artifacts:
  `.bak.*`, `.failed.*`, and staged files for `xp`, `xp-ops`, Xray, and cloudflared, plus the exact
  `/tmp/xp-ops` work directory. It never follows symlinks and never cleans `/var/backups/xp`,
  configuration, credentials, certificates, or Raft data.
- 服务激活和就绪检查完成后，备份删除是提交后的清理阶段；第一个 unlink 前先同步有界诊断守卫。
  清理校验原文件身份，不把二进制内容读入 RAM。此后的删除失败返回
  `cleanup_incomplete: committed_upgrade`，保留就绪的新程序、未删除的备份和诊断，不尝试通过
  已删除的备份回滚。下一次升级拒绝开始，直到 root 核验正式程序、服务就绪并精确清理剩余备份。
  提交前的安装、激活和就绪失败仍按既有契约回滚；完整清理成功才报告成功。
  详见 [ADR 0033](../adr/0033-committed-upgrade-backup-cleanup.md)。
- All host-managed nodes use the same retention contract, regardless of disk size. A backup exists
  only for the active replacement transaction. After a successful upgrade or a successful rollback,
  no `.bak.*` or `.failed.*` binary remains. There is no persistent local binary fallback.
- If the filesystem prevents restoring a transaction backup, `xp-ops` returns `rollback_failed` and
  preserves that affected `.bak.*` file for manual recovery. It never deletes the only known old
  binary merely to reach the normal zero-artifact terminal state. A later upgrade is rejected while
  that preserved backup remains; recover it first, then rerun the upgrade.
- Upgrades require at least `128 MiB` available on both the installation and download-workspace
  filesystems after that managed cleanup. The Web status endpoint reports the current available and
  reclaimable bytes; the root runner performs the authoritative check before downloading anything.
- A failed upgrade records only the latest `${XP_DATA_DIR}/upgrade/diagnostics.json` (release tag,
  asset SHA-256 values, phase, exit code, and a bounded error summary). A later successful upgrade
  deletes that diagnostic file.
- On `xp` restart failures, `xp-ops upgrade` automatically rolls back to the previous `xp` binary.
- OpenRaft 0.10 local snapshot metadata keeps the derived `snapshot_id` slot and named-field JSON
  Vote/Entry/membership/snapshot payloads remain 0.9-readable, so automatic binary rollback can
  read 0.10-written Raft data without restoring the data directory.
- On managed-runtime or restart failures, `xp-ops upgrade` restores the previous Xray/cloudflared binaries, Xray config, and `xp` before returning failure.
- If that failure happened after a self-upgrade re-exec, `xp-ops upgrade` also restores the previous `xp-ops` binary instead of leaving the node on the newer operator binary.

### Deployment-specific upgrade paths

Use the path that matches the node shape instead of mixing procedures:

- Host-managed systemd/OpenRC nodes:
  - Upgrade binaries with `xp-ops upgrade` when the distro family is officially supported by `xp-ops`.
  - At the internal-auth v2 boundary, use the verified bootstrap procedure above instead of an
    ordinary `xp-ops upgrade` invocation from the old installed binary.
  - Alternatively, after `xp-ops init` has installed the one-shot runner and narrow privilege rule,
    start the same current-node upgrade from the Web UI.
  - Arch/Debian/Ubuntu/RHEL-family nodes are covered by the supported automation path.
  - If a host-managed node falls outside those distro families, upgrade the `xp` and `xp-ops` binaries manually, then restart `xp` and verify the post-upgrade checks below.
- Docker / Compose nodes:
  - Update the image tag or digest, then restart the container.
  - At the internal-auth v2 boundary, use the image marker procedure above; the fixed entrypoint
    cannot receive a new `container run` flag from Compose.
  - Let `xp-ops container run` perform runtime reconcile on startup.
  - The Web UI reports this shape as unsupported for automatic upgrade and does not replace binaries
    inside the container.

Post-upgrade validation for nodes expected to expose a managed-default VLESS ingress:

1. `curl -fsS http://127.0.0.1:62416/api/admin/config | jq .vless_https_canary_status`
2. `curl -Ik https://<access_host[:vless_port]>/generate_204`
3. Re-render a Mihomo provider subscription and confirm the relay group for that `access_host` now uses `https://<access_host[:port]>/generate_204`

### Release intent and corrective backfill

Normal release intent is the merged pull request's type and channel labels as reconstructed from
GitHub Issue events through the unique merge event. The current labels on an already merged PR are
not authoritative, and historical PR labels must not be edited to trigger a release. A release is
published only after the target SHA has successful `ci`, `fixture-policy`, and `xp-proxy-perf` push
runs on `main`.

For a corrective release, an owner ensures a successful `resource-evidence` run exists on `main`
for the exact merged SHA (either its `push` run or an owner `workflow_dispatch` run on `main`
whose `head_sha` matches `head_sha`; because `resource-evidence.yml` pins
`github.workflow_sha == TARGET_SHA`, `workflow_dispatch` on `main` can regenerate an expired
artifact only while `head_sha` is still `main` tip, otherwise release from a newer `main` commit),
then dispatches the `release` workflow with the exact merged `head_sha`, `release_type`, `channel`,
`expected_version`, `reason`, and an optional `resource_evidence_run_id` to pin a specific run.
The workflow pins `.github/workflows/resource-evidence.yml` by exact path, requires `completed` /
`success` on `main` matching `head_sha` (plus owner actor/triggering actor for
`workflow_dispatch`), verifies non-null repository and `workflow_run` binding, paginates run and
artifact listings fail-closed, downloads the unexpired `resource-evidence-<run_id>` artifact,
rejects empty/malformed digests and verifies declared `sha256` digests (recording digest source in
`manifest.txt`), safely extracts exactly `resource-evidence.json` and `resource-workload.log` in
memory, and runs `release_readiness.py` against the v2 attestation contract. Evidence remains
source-level: the measured candidate is built with `--features resource-fixture`, the published
musl binaries are not, so their digests cannot match and the release neither compares them nor
claims that the shipped bytes were measured.
The workflow requires the dispatch actor and re-run actor to be the repository owner, recomputes
the log digest, publishes `resource-evidence.json`, `resource-workload.log`, and
`resource-evidence-manifest.txt` as release assets, then fails before tag creation if the target is
not on `main`, the expected version does not match, evidence is missing, expired, malformed, or
mismatched, or any required workflow is missing or unsuccessful. This is an owner-dispatched
Manual Backfill; there is no automatic release path without verified resource evidence. Stable
releases publish `latest`; prereleases do not. If the target commit changes a workflow file, the
Actions `GITHUB_TOKEN` cannot create its tag; an owner must first push the exact annotated tag with a
credential that has workflow scope, after which the workflow's idempotent tag step reuses it.

### CI and release performance acceptance

Performance acceptance is explicit and SHA-bound; ordinary main runs are not accumulated into an
informal moving average. Dispatch `ci-performance` from the exact commit under test and pass the
same full 40-character SHA as `target_sha`. It runs three isolated cold/warm pairs. Each pair has a
unique cache namespace containing the workflow run and attempt, so a rerun cannot reuse the previous
attempt's cold cache. It requires cold misses and warm hits, and fails when the declared workload
steps exceed 540 seconds cold or 300 seconds warm. Checkout, toolchain/cache restore, and artifact
upload and runner cleanup remain in required wall-clock and runner-total metrics, but are not
silently treated as test/build workload. The cold budget covers a real Cargo rebuild on a hosted
runner; warm
remains
the tighter regression signal after cache population.

The SS2022 test helper reserves its loopback port pair with retry, so a reservation collision no
longer fails a cold sample; the listener's own bind is unchanged.

The three cache-heavy workflows — `ci-performance`, `release-performance`, and
`resource-evidence` — share one concurrency group per ref, so runs against the same ref queue instead
of running together. Together they write far more than the 10 GiB repository cache pool, and an
overlapping measurement evicts the cached build another one needs, which is the difference between a
312-second workload and a 30-minute cold compile. The group must be keyed by ref and not shared
globally: `ci-performance` and `release-performance` cancel superseded pull-request runs, and a
global group let a pull-request sync cancel the main-branch resource gate mid-measurement.
`resource-evidence` never cancels, because its evidence is bound to one SHA. The Web and Storybook
jobs share their Bun/Playwright dependency cache key while retaining separate jobs and cache
receipts.

Dispatch `release-performance` the same way to exercise the reusable release build graph without
creating a tag, package version, GitHub Release, or deployment. It uses a synthetic
`0.0.0-perf.<run-id>` version, assembles but does not push the image, and enforces 120 seconds for
Web, 780 seconds per musl architecture, 180 seconds per managed-runtime architecture, 300 seconds
for image assembly, and 960 seconds for the composed critical path.

Both workflows publish machine-readable JSON. The report includes required wall-clock time, workflow
critical path, total runner seconds, run/job counts, artifact count and bytes, artifact retention,
and cache bytes plus typed cache-retention availability. Required wall-clock time spans the earliest
required job start through the latest required job completion; queue delay remains a separate field,
and critical path follows the declared workflow dependency graph. Durations use GitHub Job
`started_at` and `completed_at`; missing jobs, failed jobs, incomplete timestamps, SHA mismatches,
and malformed cache receipts fail closed.
Within a single-attempt sample, cache receipts are compared before the wall-clock ceilings, so a
phase that restored nothing reports the receipt conflict instead of the longer duration it
produced. A sample whose jobs started on both sides of the current attempt is rejected first with
the attempt conflict: the attempt-scoped cache namespace cannot be half-restored, so re-run the
entire workflow — not its failed jobs — when a performance run is red.
Release cache presence is reported, not enforced: `release_cache` records which run-scoped prefixes
the provider still retains and why any are missing, and only an entirely empty scope fails closed.
Run-scoped entries can be evicted by an unrelated measurement before this job reads them, so
treating their absence as a performance failure would test cache retention rather than release
duration. `release-performance` uses the stable `release-perf` scope, and the musl shards key on
`Cargo.lock` rather than the commit, so a measurement can reuse a previous shard instead of paying a
guaranteed cold build. The real release keeps its own `release` scope.

Component budgets are sized from observed variance, not from a single lucky run. Across 24
measurements `musl-x86_64` averaged 535s with 76s standard deviation and a 682s maximum, so the
previous 660s budget failed on ordinary runner variance; the budget is 780s. The composed release
critical path averaged 756s with 69s standard deviation and an 863s maximum, so its ceiling is 960s
instead of 900s. Both keep roughly three standard deviations of headroom, which still fails a real
regression.

```text
sha="$(git rev-parse HEAD)"
ref="$(git branch --show-current)"
gh workflow run ci-performance.yml --ref "$ref" -f target_sha="$sha"
gh workflow run release-performance.yml --ref "$ref" -f target_sha="$sha"
```

For failures, download the `ci-performance-*` or `release-performance-*` JSON artifact. CI cache
diagnostics are retained as `cache-receipt-*` artifacts in the same run.

A pull request that changes a performance workflow or its shared build/assertion inputs runs the
same acceptance automatically against GitHub's exact PR head SHA. This self-test makes a new
workflow verifiable before it first reaches the default branch; ordinary product PRs do not trigger
the expensive performance matrix.

### Release-ready checklist: host-managed systemd node with Tunnel/DDNS

Ideal post-release path:

1. Install/upgrade `xp-ops` and `xp` on the node with the standard host-managed path.
2. Run `xp-ops deploy` with:
   - `--node-name`
   - `--access-host`
   - `--account-id`
   - `--hostname` when Tunnel is enabled
   - `--ddns` when `XP_ACCESS_HOST` should be maintained by Cloudflare
   - optional `--ip-geo` when inbound client IPs may be sent to `https://api.country.is`
   - `--default-vless-port`
   - `--default-vless-server-names`
   - optional `--default-vless-fingerprint`
   - optional `--default-ss-port`
   - recommended `--vless-canary-acme-contact-email`
   - `--enable-services -y`
3. Confirm `/etc/xp/xp.env` contains the intended bootstrap endpoint keys and the canary/DDNS keys.
   Existing endpoint ports may intentionally differ from stale bootstrap values.
4. Restart validation:
   - `curl -fsS https://<api-base-url>/health` returns HTTP `200` for a joined node with public
     access
   - `curl -fsS http://127.0.0.1:62416/api/admin/config | jq .vless_https_canary_status`
   - `curl -Ik https://<access_host[:vless_port]>/generate_204`
   - render a Mihomo provider subscription and confirm the relay URL points at the managed VLESS ingress
5. If the node was an older single-VLESS deployment without `XP_DEFAULT_VLESS_*`, verify that startup auto-adopted the lone endpoint only when its metadata still predates the `managed_default` flag.
6. If the node has multiple legacy VLESS endpoints and no managed-default marker, stop and choose the owner-facing default explicitly before expecting Mihomo relay probing to switch over.

### Release-ready checklist: official single-image container node

Ideal post-release path:

1. Update the image tag/digest for the official single-image runtime.
2. Ensure the container env includes:
   - `XP_NODE_NAME`
   - `XP_ACCESS_HOST` when the node has public ingress
   - `XP_CLOUDFLARE_DDNS_ENABLED=true` when DDNS should manage `XP_ACCESS_HOST`
   - `XP_DEFAULT_VLESS_PORT` when a missing VLESS endpoint should be bootstrapped
   - `XP_DEFAULT_VLESS_SERVER_NAMES`
   - optional `XP_DEFAULT_VLESS_FINGERPRINT`
   - optional `XP_DEFAULT_SS_PORT` when a missing SS2022 endpoint should be bootstrapped
   - optional `XP_VLESS_CANARY_ACME_CONTACT_EMAIL`
3. Restart the container so `xp-ops container run` replays bootstrap/join, runtime reconcile, and
   missing endpoint bootstrap without changing existing cluster-owned ports.
4. Validate:
   - container logs show successful `xp-ops container run`
   - `GET /api/admin/config` returns healthy `vless_https_canary_status`
   - `curl -Ik https://<access_host[:vless_port]>/generate_204` succeeds from outside the node path you actually use
   - Mihomo provider render uses `https://<access_host[:managed_vless_port]>/generate_204`
5. To change a managed-default port or remove an endpoint, use the Admin UI/API. Editing or removing
   bootstrap env alone has no effect on an existing endpoint. Retaining the env after an API
   deletion recreates the missing endpoint on next reconcile when no same-kind endpoint remains
   available for conservative adoption.

## Disaster recovery: quorum lost (single-node leader recovery)

Raft has three role outcomes: `voter`, transient `learner`, and `absent`. Long-lived learners,
observer nodes, `can_vote` flags, or `voter=false` configuration are not supported. Every voter
must map to a DesiredState Node. A 2-voter topology is not an acceptable production shape because
losing either voter removes writable quorum; use at least 3 stable voters for production clusters.

Before fresh join, restore, or delete, upgrade every voter to a build that exposes
`cluster.membership-lifecycle-v1`. Upgrade one voter at a time and preserve serving quorum. During
the mixed-version interval lifecycle writes return `coordinated_upgrade_required`; do not work
around that freeze by calling internal membership APIs or editing Raft files. Orphan-voter repair
first proves the exact target, then applies this capability barrier only to retained
DesiredState-mapped voters.

After the voter capability barrier passes, a fresh join has its own admission check. It requires a
quorum-backed linearizable leader, a stable non-joint membership view, a target identity absent from
both Raft and DesiredState, no active membership operation, and valid voter/DesiredState mappings.
An unrelated learner is reported as an incident but does not block the new learner registration;
its lag, health, and availability are irrelevant to this join. Only the learner recorded by the new
Join operation is checked for catch-up before promotion. This does not permit joining a duplicate
identity or bypassing the voter capability barrier.

### Orphan voter incident

An orphan voter is a current voter without a DesiredState Node mapping. It is not a learner and it
must never be converted or removed by a periodic scan. Confirm the target is the only orphan and
that the local node is leader, then run the local signed-CLI dry-run:

```bash
sudo xp-ops xp repair-orphan-voter --api-base-url http://127.0.0.1:62416 --raft-node-id <id>
```

The dry-run proves the exact target before capability verification excludes it. Its advertised
public API URL is not a repair prerequisite: every retained DesiredState-mapped voter first
verifies `cluster.membership-lifecycle-v1` through signed Mesh transport. Only a predecessor's
unacknowledged `404` for that signed route uses the legacy public `/api/capabilities`; other
missing or invalid acknowledgements remain terminal. Both responses share one probe budget, and
each body is limited to 64 KiB. If a retained voter cannot verify, stop and complete the rolling
upgrade; do not bypass the barrier with raw Raft edits or internal API calls.

Copy the returned `expected_membership` exactly into the explicit apply command:

```bash
sudo xp-ops xp repair-orphan-voter --api-base-url http://127.0.0.1:62416 --raft-node-id <id> \
  --apply --expected-membership <fingerprint>
```

The repair removes only that non-leader voter with `RemoveVoters(..., false)`. It does not touch
DesiredState Nodes, endpoints, users, traffic configuration, or raw Raft files. If the fingerprint,
leader, joint-consensus, mapping, session, or operation precondition changes, stop and investigate;
do not retry with `recover-single-node` or a bulk repair. After the target is absent, verify the
membership invariant and perform a normal fresh join when the node should return.

### Unreachable mapped voter incident

Use this only when the owner has decided to remove one exact non-leader voter that is still mapped
in DesiredState but cannot complete its signed capability probe. It is not a substitute for fixing
an intermittent node, and it is unavailable through the Admin Web. Run the signed local CLI on the
current leader for a zero-write preview:

```bash
sudo xp-ops xp evict-unreachable-voter --api-base-url http://127.0.0.1:62416 --node-id <node-id>
```

The preview returns the opaque `expected_membership` fingerprint and every endpoint ID that will be
deleted. Verify both, then apply with explicit endpoint cleanup confirmation:

```bash
sudo xp-ops xp evict-unreachable-voter --api-base-url http://127.0.0.1:62416 --node-id <node-id> \
  --apply --expected-membership <fingerprint> --delete-endpoints \
  --expected-endpoint-ids <id,id>
```

When the preview contains no endpoints, omit `--expected-endpoint-ids` but keep
`--delete-endpoints`. The command accepts only a clean, linearizable leader membership view with no
joint configuration, active operation, or target pending join session. It proves the exact mapped
voter before excluding only that target from capability verification; every retained mapped voter
must still pass the signed lifecycle-capability probe. It records the normal durable RemoveNode
operation, so `RemoveVoters(..., false)`, absent verification, node/endpoint deletion, and cleanup
remain recoverable. Do not replace a failed precondition with raw Raft edits, an internal API call,
or `recover-single-node`. If leadership moves to the target before removal, the durable operation
becomes Blocked and changes no membership; investigate and start a new approved preview only after
the target is again a non-leader.

When more than one voter is permanently gone, name the additional ones so they stop blocking each
other. The leader probes each named voter itself and admits only a voter that answers with no
verified signed response at all:

```bash
sudo xp-ops xp evict-unreachable-voter --api-base-url http://127.0.0.1:62416 --node-id <node-id> \
  --confirmed-unreachable <raft-node-id>[,<raft-node-id>]
```

The preview reports every retained voter's classification: `Supported` (verified signed response,
or persisted signed evidence no older than 24 hours), `Unsupported` (verified response without the
capability, or an unsigned predecessor `404`), or `Unreachable` (no verified signed response).
An additional confirmed voter is excluded from the capability check only when it classifies as
`Unreachable`; an `Unsupported` classification rejects the whole request. Each operation still
removes exactly one voter, and the cluster must keep at least three voters afterwards.

Do not name a voter in `--confirmed-unreachable` because it is merely inconvenient. Persisted
capability evidence exists so a transiently unreachable voter does not block lifecycle work; it is
not a way to remove a live but downgraded node, which remains a coordinated-upgrade blocker.

### Stale learner retirement

Use this only when one exact DesiredState-mapped learner belongs to a server that has been
permanently decommissioned. It is separate from stale-learner recovery: it never waits for
catch-up and never promotes the learner. Run the signed local CLI on the current leader for a
zero-write preview:

```bash
sudo xp-ops xp retire-stale-learner --api-base-url http://127.0.0.1:62416 --node-id <node-id>
```

The preview must show the intended learner, its exact endpoint IDs, and the opaque
`expected_membership` fingerprint. Upgrade every current voter until it exposes
`cluster.stale-learner-retirement-v1`, then apply only with the unchanged values and explicit
endpoint confirmation:

```bash
sudo xp-ops xp retire-stale-learner --api-base-url http://127.0.0.1:62416 --node-id <node-id> \
  --apply --expected-membership <fingerprint> --delete-endpoints \
  --expected-endpoint-ids <id,id>
```

When the preview contains no endpoints, omit `--expected-endpoint-ids` but keep
`--delete-endpoints`. The command accepts only a linearizable leader, a stable non-joint view, one
unique unexpected learner, an exact Raft/DesiredState mapping, no pending JoinSession, no active
operation, and no other membership anomaly. Apply records a durable learner-retirement RemoveNode
operation, removes the learner with `RemoveNodes(..., false)`, verifies `absent`, then deletes its
confirmed DesiredState Node/endpoints and queues the existing runtime/history cleanup. A changed
fingerprint, endpoint set, role, or leader blocks the operation; do not edit Raft files or use
`restore-stale-learner` for a server that is already gone.

### Leader election handoff

To hand leadership to a chosen voter, upgrade that target to a build with the signed
`/_internal/raft/elect` route, then run the local signed CLI **on the target**:

```bash
sudo xp-ops xp transfer-leader --api-base-url http://127.0.0.1:62416
```

The command uses the target's local cluster CA identity; it does not require an administrator
Bearer token. It accepts only a current voter with no joint consensus, no active membership
operation, and no unapplied local log. It triggers one local election and waits up to 30 seconds
on the node's local Raft metrics for the leader state. A timeout or an older target without the
route fails closed; do not stop the current leader, force a different election, or edit Raft files
to manufacture success. The command changes no membership, endpoint, user, or snapshot data.

`xp-ops xp transfer-leader` is a one-shot handoff and does not prevent another voter from winning
a later election. To keep a specific voter from campaigning automatically on timeouts without
giving up its voting quorum or traffic forwarding, set `XP_RAFT_ENABLE_ELECT=false` in that node's
`/etc/xp/xp.env` (or container environment) and restart `xp`. See the `XP_RAFT_ENABLE_ELECT`
reference under Optional Raft election knob above for Pre-Vote, leader-restore, and
two-stable-voter requirements; do not rely on restart alone to step down the current leader.
Emergency manual `xp-ops xp transfer-leader` remains usable on a node with
`XP_RAFT_ENABLE_ELECT=false`.

If quorum is permanently lost, the surviving healthy node cannot elect a leader by itself. In this
case you can force a single-node Raft membership on the chosen surviving node to restore write
availability. Failed or offline nodes are not kept as learners during this recovery; repair them
separately and join them again after the recovered leader is writable.

Warning:

- This is an unsafe recovery procedure. Any committed state that existed only on the wiped node is
  lost permanently.
- This rewrites local Raft persistence on disk. Stop `xp` before running it.

Procedure (surviving node):

1. Choose the surviving node with the most recent healthy data. Do not run recovery on multiple
   nodes.
2. Stop `xp` on the chosen node (systemd/OpenRC).
3. Run a dry-run first:

```
sudo xp-ops xp recover-single-node --dry-run
```

4. Run the recovery command:

```
sudo xp-ops xp recover-single-node -y
```

Notes:

- By default, `xp-ops` creates a backup copy at `${XP_DATA_DIR}/raft.bak-<timestamp>`. You can skip
  it with `--no-backup` (not recommended).
- The backup covers `raft/`, so a wrong membership rewrite can be restored from it.
- The rewrite preserves the derived snapshot `snapshot_id` slot, so a later 0.9 binary rollback can
  still validate the existing snapshot payload.
- After restart, leader election may take up to ~6-12 seconds (WAN-tuned defaults).
- Do not manually edit Raft membership files and do not try to preserve offline nodes as learners.

Recovery never deletes DesiredState. Shrinking Raft leaves every retired node as a
`missing_desired_members` entry, which correctly tells you those nodes still need a decision. A node
that is still running keeps serving traffic throughout recovery, because the data plane reads its
snapshot locally instead of from Raft.

The dry-run lists the DesiredState Nodes that sit outside the new membership. For each one, decide:

- **Still running** — rejoin it under its existing identity and endpoints:
  `sudo xp-ops xp rejoin-node --node-id <id>` on the leader, then `xp join` on that node with the
  printed token. The Node, Endpoint and port are preserved, so user traffic keeps serving.
  `xp join` clears that host's stale local Raft state (`raft/wal`, vote, committed, state machine
  and snapshot meta) before the authenticated runtime starts: a node that survived the incident
  still holds the old WAL and vote, and replaying them would let it campaign or log against a
  cluster that moved on. `xp-ops xp rejoin-node` prints the exact token to use.
- **Permanently gone** — remove it with the eviction path and an explicit absence declaration.
  Run the preview first and pass the values it prints:
  ```
  sudo xp-ops xp evict-unreachable-voter --node-id <id> --confirmed-absent
  sudo xp-ops xp evict-unreachable-voter --node-id <id> --confirmed-absent \
    --apply --expected-membership <fingerprint> \
    --expected-endpoint-ids <id[,id]> --delete-endpoints
  ```
  The target must hold no Raft identity. Its capability probe covers current voters only, so an
  absent target never blocks its own removal.

After recovery:

- Start `xp` on the recovered node and wait until `/api/cluster/info` reports `"role": "leader"`.
- Work through every `missing_desired_members` entry until the audit is clean. Only then does endpoint
  creation succeed through the admin UI/API. Never edit these records by hand; use rejoin or evict.
- Re-join each repaired node using a join token issued by the recovered leader
  (`/api/admin/cluster/join-tokens`), then run `xp join` on the repaired node and restart its
  service.
- `xp join` success means the node's authenticated bootstrap material is durable and the learner
  can start. The leader promotes it only after Raft catch-up; do not consider deployment complete
  until membership reports the node as a voter and its public health endpoint returns `200`.
- Re-running `xp join` after a lost response reuses the pending node key/CSR and the same reserved
  token. Retries do not extend the fixed 10-minute activation deadline. If the learner never starts,
  the leader removes the incomplete membership/node and expires the reservation when that session is
  owned by a recorded Join operation. A legacy `Reserved` session that is already expired while its
  non-voter learner remains is only marked `Expired`; its learner and DesiredState Node stay in
  place for explicit stale-learner recovery. If the leader crashes after that cleanup has already
  removed the learner, DesiredState node, and endpoints but before the Join operation transition is
  committed, the membership guard terminalizes the exact recorded operation after restart. A
  remaining learner is blocked for explicit stale-learner recovery and is never removed by this
  recovery path.
- Run `xp-ops xp sync-node-meta` on each node after updating `/etc/xp/xp.env` to ensure membership
  `NodeMeta` (leader discovery/forwarding) matches config. This command preserves existing
  managed-default endpoint ports from Raft even when the local bootstrap env differs.
- After all intended nodes are rejoined, confirm `/api/cluster/info` has a leader and endpoint
  creation succeeds through the admin UI/API. Any unexpected learner or voter without a DesiredState
  mapping is an incident. The periodic worker reports it but never repairs it. An unexpected learner
  does not by itself block an unrelated fresh join; use the explicit stale-learner runbook only when
  its exact-target preconditions hold, and use the bounded orphan-voter runbook above only for an
  orphan voter.

### Backup before upgrade

Before upgrading the binary, stop the service and back up the entire `XP_DATA_DIR`. The most critical parts are:

- `cluster/` (identity + CA material)
- `raft/` (wal + snapshots)

Example:

```
sudo systemctl stop xp.service
sudo tar -C "$(dirname "$XP_DATA_DIR")" -czf "xp-data-$(date +%Y%m%d%H%M%S).tgz" "$(basename "$XP_DATA_DIR")"
```

### Upgrade steps

1. Stop `xp`.
2. Back up `XP_DATA_DIR`.
3. Deploy the new `xp` binary (and restart).

If `xp` starts cleanly, the upgrade is complete.

### What to do on startup failures / schema mismatches

`xp` validates on-disk schema versions and fails fast on mismatches for:

- `cluster/metadata.json` schema version (`src/cluster_metadata.rs`)
- `state.json` schema version (`src/state.rs`)
- `usage.json` schema version (`src/state.rs`)

If you see startup failures mentioning schema/version mismatch, do not edit these files manually. The safe recovery path is:

1. Stop `xp`.
2. Roll back to the previous `xp` binary (the last known-good version).
3. Restore the `XP_DATA_DIR` backup you took before the upgrade.
4. Start `xp` again.

### `xp init` compatibility check (high-level)

`xp init` initializes `cluster/metadata.json` and then loads/initializes `state.json` using the new node identity.
If `state.json` already exists but does not contain exactly one node matching the new `metadata.json` node ID,
`xp init` fails with a compatibility error.

Practical guidance:

- Do not re-run `xp init` against an existing data dir unless you are intentionally bootstrapping a new cluster.
- For an existing node, upgrade by swapping the binary and keeping the existing `XP_DATA_DIR` (with a backup).

序列汇总维护每次持有 replica 锁最多处理一个 4096 序号块，并在块间释放锁、让出调度。

后台每轮最多处理 16 个切片，达到两秒调度预算后停止安排新切片；已开始的 SQLite 事务正常完成。

查询与反熵准备最多推进一个块，不在同一次持锁期间重建整页摘要。

摘要完成前继续使用既有版本回退，保持原始数据、接收顺序和真实 ACK 规则。

旧身份历史恢复仅允许本机签名的正式运维入口。普通上报认证不放宽，仓库仅导入已离开集群的原始来源身份。

源端使用 `xp-ops xp history-original-source`，仓库使用 `xp-ops xp history-original-import`。

两个命令默认只预览，提交需 `--apply --yes --expected-fingerprint`。指纹绑定原始页与集群事实。

原始 wire 保持签名、严格链与删除语义，整页事务提交后才生成收据。导入保留现有 15 分钟交接租约。

源端通过注册仓库公网 HTTPS 的签名查询确认逐段持久 wire 和接收链，再由现有 ACK 事务清理队列。

新身份必须等旧队列、背压和删除映射清空，再启动独立 epoch 与零序号。最后一页 ACK 原子保存旧身份。

systemd、OpenRC、Docker/Compose 共用实现。无 xp.env 的容器必须指定 `--data-dir /var/lib/xp/data`。

已提交的历史页若原始观测时间早于当前 15 分钟，派生摘要维护让行最多 30 秒。仅成功提交可开启窗口；持续历史提交不能续期。

窗口到期后，下一个维护检查消费该窗口并允许有界维护尝试；后续成功历史提交才可开启新窗口，避免摘要维护饥饿。此进程内状态重启即清除；实时上报不触发窗口，配额、提交后保留期清理与载荷压缩继续执行。

## 普通源原始前缀不可恢复时的显式恢复

操作人确认原始签名前缀无法找回并接受历史缺失后，才可使用以下正式运维入口。

`xp-ops xp history-prefix-recovery` 不会把源加入仓库，也不会清空未 ACK 的队列。

源节点通过 `--source-plan FILE` 读取计划 JSON，输出带 `bundle` 的签名清单。

- 顶层包含 `collector_node_id` 和 `plans`。
- 每项计划包含 `stream`、`source_epoch`、`receiver_watermark` 和 `head_segment_id`。
- `head_segment_id` 必须指向该流首个原始待发段。
- 只支持 runtime、traffic、path_health。
- 清单绑定源端持久删除版本及完整删除基线。

在目标 Ready 仓库使用 `--bundle-file FILE` 预览。

服务通过注册公网 HTTPS 再次读取同一清单，验证全部 voter 版本、leader quorum、成员与地址。

预览也绑定接收水位和删除保护；事实变化必须重新预览。

提交增加 `--apply --yes --expected-fingerprint FINGERPRINT`。

不带文件参数时检查持久恢复证据。源聚合与已有聚合可能重叠，因此证据不进入普通统计。

删除事务也清除证据副本；数据库及持久数据目录仍须按正常升级合同保留。

源端继续用普通上报取得真实 ACK，随后才能删除原始 outbox 行。

验收须看到队列排空、容量暂停解除和后续 ACK 持续前进。

历史仍标记 partial，不能宣称原始历史完整。

保留聚合另有逐条域隔离的源签名，绑定原清单摘要与完整记录内容。

重启后只凭持久证据即可验签；删除只移除对应记录和证明，剩余记录仍可独立核验。

完整删除基线在遍历阶段限制记录数及内存预算；超限失败，不把部分基线标记为完整。

恢复账本要求 XP 3.47.9 或更新版本。`xp-ops upgrade` 在下载或替换前拒绝不兼容目标。

自动回滚在恢复 XP 备份前实际检查备份版本，失败时保留现有程序、事务备份与诊断，不把 xp-ops 退回缺少保护的版本。

容器镜像替换同样不得覆盖为不支持此账本的版本。

## 普通源历史流被仓库隔离后的恢复

仓库在 `source_node_id` + `stream` 上检测到 fork 时，会返回一次 `history_stream_quarantined`
并持久化该流的终端隔离状态。源节点随之停止采集和投递该流，保留未 ACK 行作为证据，
`source_delivery.state` 变为 `stream_quarantined`，并列出 `quarantined_streams`。

症状与判定：

- 节点日志只出现一次 `history source stream quarantined`，不再每 5 秒重试同一条流。
- 其余流与 tombstone 正常排空；只有被隔离的流停止推进。
- 仓库侧查询对该流报告 `partial`，并在 `quarantined_streams` 中给出被放弃的 epoch 与接收水位。
- 这不是传输失败。重复等待或重启 XP 都不会改变该状态。

先在**源节点**预览：

```bash
sudo xp-ops xp history-stream-reset --stream runtime
```

预览返回 `abandoned_epoch`、`receiver_watermark`、`next_epoch`、
`journal_pending_segments`、`journal_pending_bytes` 与 `fingerprint`。
这两项统计只覆盖该流被放弃 epoch 的行，就是本次提交实际会删除的数量。
支持普通历史流与 `tombstone`;重置 `tombstone` 会同时清空持久 marker 映射，让下一次采集
在新的 tombstone epoch 重新发出全部删除意图。`*-backfill-*` 与未知流名必须走各自的交接恢复入口。

确认放弃该流旧 epoch 的未 ACK 行后提交：

```bash
sudo xp-ops xp history-stream-reset --stream runtime \
  --apply --yes --expected-fingerprint FINGERPRINT
```

提交在同一个 SQLite 事务中删除该流全部旧 epoch 的 outbox 行、写入新的控制快照，
并把该流的 epoch 提升为 `next_epoch`、序号归零、前驱 hash 清空。

随后该流以新的 epoch 从序号 0 重新采集；仓库接受这条新链，记录一条
`stream_fork_reset` 永久 gap，并清除隔离状态。旧 epoch 已提交的记录仍保留在仓库中可查，
不删除、不改写。

注意：

- 该命令只影响本机 outbox 中的一条流，不改变源身份、epoch 分配器、删除意图或仓库成员。
- 指纹绑定集群、源节点、流、被放弃 epoch、接收水位、目标 epoch 与待删除行统计；
  预览之后若隔离身份或待删行集合发生变化，提交会以冲突失败且不删除任何行，
  因此状态变化后必须重新预览。
- 一个流被隔离期间不影响其他流排空；若全部流都被隔离，源端状态为
  `stream_quarantined`，不会退化成永久重试。
- 多仓库部署中若某个收集器落后一个 epoch，它会对新链返回 `EpochGap`；
  接收方接受带签名的全新链作为已声明的前跳损失，不会永久重试同一批段。
- 历史仍会因 `stream_fork_reset` gap 报告 `partial`；这是已声明的损失，不是待修复告警。
- systemd、OpenRC、Docker/Compose 共用实现。无 `xp.env` 的容器必须指定
  `--data-dir /var/lib/xp/data`。
- 若源节点同时是仓库，隔离状态也会出现在其 `/api/admin/history-repository` 的
  `quarantined_streams` 中。

### 项目内 XP 运维 Skill

`skills/xp-infra/` 是运维 Skill 的唯一维护来源，与 XP 使用相同版本和源码 SHA。
GitHub Release 提供 `xp-infra-skill-vVERSION.tar.gz` 及独立 SHA256 校验文件。
包内清单绑定版本、完整源码 SHA、依赖和文件摘要；解压后使用本机 Bun 直接运行。
安装、保留旧版本及切换发现路径见 [操作手册](../../skills/xp-infra/references/runbook.md)。
私人配置继续保留在 `~/.config/xp-infra/`，不得纳入仓库或发布资产。

审计与端口预检支持节点声明的 active `xray` 或 `xp-proxy` runtime。
两者统一校验服务、进程身份与入口归属，并验证真实 HTTP/1.1 和 HTTP/2 HTTPS 回落。
未知、切换中、失败或观测缺失不允许跳过检查；旧 toolkit 副本不再作为本项目维护来源。
