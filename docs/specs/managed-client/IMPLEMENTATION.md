# 托管客户端与端点集合投影实施

## 当前状态

服务端投影、设备回报与客户端消费都已落地，并有单元测试与运行门禁证据。管理页新增 `Devices`
标签页，读取同一个设备视图接口，因此「运维能按用户看到设备」已经到页面层。

## 代码落点

- `src/http/subscription_routes.rs`：公开 `/sub/{token}` 路由（含 `/xp-client` 投影）与两个
  投影共用的上下文装载。
- `src/http/client_devices.rs`：有界设备登记与 `GET /api/admin/users/{user_id}/devices`。
- `web/src/api/adminClientDevices.ts`：设备视图的读取与响应校验。
- `web/src/views/UserDetailsPage.tsx`：用户详情页的 `Devices` 标签页（空列表是成功状态）。
- `src/http/client_projection_tests.rs`：投影形状、成员集合一致性、空集合、404、设备视图、
  共享夹具。
- `crates/xp-client/src/subscription.rs`：投影文档解析与 `unsupported` 报告。
- `crates/xp-client/src/config.rs`：`projection` 策略缓存、选择与周期的本地优先解析。
- `crates/xp-client/src/refresh.rs`：权威集合的安装、策略持久化、设备头。
- `crates/xp-client/src/daemon.rs`：`apply_endpoints` 的权威语义、core 停止与重启、状态回报。
- `crates/xp-client/src/fetch.rs`：带请求头的拉取。
- `docs/specs/managed-client/fixtures/projection-v1.json`：两侧共用的投影夹具。

一次结构性移动需要记录：`src/http/mod.rs` 已在 `source_lines` 预算上限（8838 行），新增路由
必须留在预算内，所以订阅处理器整块移到 `subscription_routes.rs`（纯代码移动，行为不变）。

## 已实现的行为

- `GET /api/sub/{subscription_token}/xp-client`：五字段文档、`Cache-Control: no-store`、
  未知 token 404、空集合 200。
- `generation` 是内容摘要（sha256，64 个十六进制字符），不是 Raft 修订号。
- `transport` 四种 kind：`reality` / `ss2022` / `hysteria2` / `unsupported`。`vision_tcp` 的
  REALITY 与缺 pin 的自签 hysteria2 报 `unsupported` 并带原因，条目仍留在文档里。
- 客户端解析：显示名覆盖、REALITY 私钥本地填充、`unsupported` 进入 `skipped`。
- 选择顺序：操作方 `selected` → 集群 `preferred_selected` → 集合首项；投影更换集合导致操作方
  的选择消失时清空选择并回到策略顺序，而不是让整次拉取失败。
- 周期：操作方 `subscription.interval_secs` → 集群 `projection.interval_secs` → 默认值。
- 空集合：落盘后停 core，状态报成功（无 `last_error`、`imported: 0`）；集合恢复时先落盘再起
  core。
- 设备：每用户 32 条、全局 4096 条、30 天过期，只在进程内；缺失头部只让该次拉取不进视图。

## 证据

### 服务端单元测试（macOS host）

`cargo test --lib client_projection` → 6 passed：成员集合与 Mihomo 投影逐项一致、generation 稳定
且随集合变化、未知 token 404、空集合 200、设备登记与设备视图（未知用户 404）、共享夹具的顶层
字段与 `policy{}` / `quota{}` / `quota.limits[]` / 四类 `transport` 键集合。

### 客户端单元测试（agent VM）

`cargo test -p xp-client --lib` → 63 passed，含新增的投影解析、空集合、更新 schema 拒绝、
策略与本地优先回退、共享夹具解析。

### 运行门禁（agent VM，x86_64 gnu 构建）

全部 EXIT=0：

- `xp-client-s1-e2e.sh`：`connections_total=1`、`bytes_to_lan=196`。
- `xp-client-lan-e2e.sh`：`lan-e2e: PASS`。
- `xp-client-protocol-e2e.sh`：`protocol-e2e: PASS`。
- `xp-client-daemon-test.sh`：`DAEMON_GATE_OK`。
- `xp-client-refresh-e2e.sh`：`refresh-e2e: PASS`，新增投影阶段覆盖四件事——投影替换 feed 的
  集合、`generation` 上报、操作方周期仍胜出、空集合停 core 且集合恢复后 core 回到 active。

### 静态检查

- `cargo clippy -- -D warnings`（与 CI 一致）：0。
- `cargo clippy -p xp-client --all-targets -- -D warnings`（agent VM）：0。
- `python3 scripts/check-style-budget.py`：通过；`UserDetailsPage.tsx` 与
  `UserDetailsPage.test.tsx` 的基线分别由 1864 / 1188 上调到 1933 / 1220（新增 `Devices`
  标签页），`crates/xp-proxy/src/main.rs` 的条目随文件删除。

### 管理页（macOS host）

- `bunx vitest run src/views/UserDetailsPage.test.tsx`：28 passed，含 `Devices` 标签页两条
  用例——列出拉取过的设备、空列表报空而不是报失败。
- `bun run test-storybook`（storybook 8.6.14 + chromium）：364 passed，1 skipped；新增的
  `DevicesTab` 故事在 mock 路由下渲染出设备卡片。

## 与 SPEC 的已知差距

- 设备视图只在管理页的用户详情页里：`GET /api/admin/users/{user_id}/devices` 已接
  `Devices` 标签页，但没有跨用户的设备总览页，也不进集群快照。
- 共享夹具是形状契约：凭据由集群 CA 派生，无法静态化，所以夹具固定键集合与解析结果，不固定
  每条字段的取值语义。
- 未对运行中的 XP 拉过投影：一致性与端到端证据来自 fake store 的单元测试与本地夹具；在真实
  集群上对拉一次仍待执行，按 SPEC 只做一次性人工验证，不进 CI。
- 设备登记不持久化：本节点重启即清空，与 REQ-MC-DEVICE 一致，不作为缺陷。
