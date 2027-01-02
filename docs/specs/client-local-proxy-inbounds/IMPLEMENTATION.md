# 客户端本地混合代理入站端口实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些细节散落到 PR / Git 历史里。

## Current Status

- Implementation: 代码、单元测试与端到端网络验证完成；light/dark headless Slint 设置页渲染快照已随规范落盘，真实应用窗口视觉证据待捕获
- Lifecycle: active
- Catalog note: ports + UI

## Implementation Coverage

- Requirement coverage:
  - `REQ-CLPI-001`：`crates/xp-client/src/local_inbounds.rs` 为每个当前 `🛬 {base}` 落地组
    与每个当前 **Access Point**（直接、非链式 endpoint，协议不限）生成独立 Entry，默认关闭；
    新 Entry 不自动启用。`🛬 *` 表示全部当前落地组，不生成字面占位入口。目标不可用或被移除时
    保留端口与启用偏好，`runtime.rs` 停止监听；目标恢复后按原配置与当前全局 LAN Sharing 设置
    重新监听。`daemon_util.rs::remap_endpoint_references` 在订阅刷新导致 endpoint id 变化时
    映射 Access Point 入口并保留启用偏好与端口。`snapshot_build.rs` 将已启用 Entry 的目标纳入
    传输池构建，未选中的 Access Point 与落地组也能经固定入口转发；单个 Entry 目标解析失败只
    标记该 Entry 不可用，不阻塞其他 Entry 或系统代理快照。
  - `REQ-CLPI-002`：`session.rs` 首次启用时通过 `local_inbounds::allocate_port` 自动分配端口并持久化；
    停用保留端口；重启按配置恢复。已保存端口被占用时由 `bind_listener` 拒绝，运行时记录逐 Entry
    错误，不静默改绑；Unix 下先以关闭地址复用方式绑定以原子拒绝占用，成功后监听前开启复用，仅对
    旧版本遗留的无复用 `TIME_WAIT` 端口在连接探测确认无监听者时回退到带复用绑定。
  - `REQ-CLPI-003` / `REQ-CLPI-004`：端口编辑和随机操作经 `validate_port` / `allocate_port` 校验；
    非法、冲突或占用输入返回错误并保留旧配置；保存为当前端口时直接返回，不重写配置或重载
    runtime；随机结果写入配置并立即生效，之后仍可编辑。
  - `REQ-CLPI-005`：全局配置字段 `ingress.allow_lan` 默认关闭，统一控制系统代理与全部本地入站。
    关闭时系统代理保留配置的回环 IP（默认 `127.0.0.1`，允许 IPv6 `[::1]`），本地入站绑定回环
    地址；开启时全部绑定 IPv4 通配地址，并在 `local_proxy.rs` 接受连接时只放行 loopback、
    RFC1918、link-local、CGNAT 与 IPv6 ULA/link-local 对端，公网对端在握手前丢弃。切换开关会
    重绑系统代理与全部已启用 Entry；不新增认证，界面在本地入站配置区域顶部显示唯一全局开关与
    无认证提示。当前仅监听 IPv4 通配地址；开启 LAN Sharing 时配置中的 IPv6 回环 `[::1]` 归一化
    为 `127.0.0.1:<port>` 并持久化，关闭后不自动恢复原 IPv6 地址。Android `VpnService` HTTP 代理
    按配置的 `mixed_listen` 端口与 `mixed_bind_addr()` 绑定（`[::1]` 回环归一化为 IPv4 回环）；
    绑定失败时终止本次 VPN 启动并显示错误，不静默启动无代理隧道。
  - `REQ-CLPI-006`：`dispatch.rs::RoutingSnapshot::decide_pinned` 直接解析 Entry 绑定的
    `PolicyTarget`，绕过全局路由规则和模式；`local_proxy.rs` 为每个 Entry 端口固定该目标，
    保留原始主机名并 fail-closed，不回落 DIRECT 或全局规则。监听器可同时接受多个程序连接，
    端到端测试覆盖同一 Entry 端口的并发请求。
  - `REQ-CLPI-007`：`runtime.rs` 在 SystemProxy 与 TUN 模式下独立启动/停止每个启用且可用的
    Entry，并暴露 `LocalInboundRuntimeStatus::Listening` / `Error`；目标缺少有效传输池时记录
    `target unavailable` 并停止该 Entry，不影响其他 Entry。`reload` 与 `notify_network_changed`
    在激活新快照后重新 reconcile，目标池消失时把运行中 Entry 降级为 `Failed`，目标恢复时重试。
    `session_view.rs` 生成逐 Entry 状态、
    错误以及全局 LAN Sharing 状态；设置页以紧凑两行展示入口、端口操作、启用与状态/错误，每个
    Entry 只有一个启用开关。客户端未运行时监听器随 runtime 关闭，重启按配置恢复。
  - `REQ-CLPI-008`：未修改 `🛬 {base}` 落地组、**Access Point** 或订阅投影语义；未新增公网代理、认证、远程
    管理、协议扩展或按程序自动匹配。
  - `REQ-CLPI-009` / `REQ-CLPI-010`：系统代理入站端口使用 `ingress.mixed_listen`，由
    `session_system_proxy.rs` 提供端口编辑与随机；`local_inbounds.rs` 校验与本地入站端口冲突并
    分配可用端口；`local_proxy.rs` 支持回环或 IPv4 通配监听并沿用局域网对端过滤。连接中修改会
    先校验：未变更或非法输入直接返回且不断开；桌面端断开并按新配置重连，失败时回滚旧端口并恢复
    连接；Android 通过 host reload 保留 `VpnService`。系统代理与本地入站端口编辑均使用编辑会话
    代次，迟到的保存成功回调不会关闭重新打开的编辑器；`PortEditor` 打开时自动聚焦输入框。
    Android host reload 为异步投递，实际 `VpnService` 重载失败由 host 错误状态呈现，不自动回滚
    已保存配置；同步 reload 派发失败时按运行时实际监听端口校验并回滚配置，仅在回滚成功后
    重发 reload。
    系统代理配置仍写入回环地址；设置页系统代理卡片只含端口编辑/随机与状态，局域网共享仅由
    本地入站配置区域顶部的全局卡片控制。
- Verification commands:
  - `cargo fmt --all -- --check`
  - `cargo clippy -p xp-client -p xp-client-ui -p xp-client-macos -p xp-test-ports`
    `--all-targets -- -D warnings`
  - `cargo clippy -p xp-client-android --all-targets -- -D warnings`
  - `cargo test -p xp-client`（357 passed）
  - 端到端：`cargo test -p xp-client`
    `global_lan_sharing_e2e_controls_system_proxy_and_local_inbounds -- --nocapture`
  - LAN E2E 默认要求本机存在活跃的非回环私有/CGNAT IPv4 接口，缺失时失败；可用
    `XP_E2E_LAN_IP` 指定本机接口地址，或仅在本机无 LAN 环境设置 `XP_E2E_ALLOW_NO_LAN=1` 跳过
  - Linux Agent VM（Rust 1.96 + `pkg-config libfontconfig1-dev`）：LAN E2E（LAN peer
    `10.20.0.100`）与 `cargo test --locked -p xp-client-ui`（11 passed）通过
  - `cargo test -p xp-client-ui`（11 passed）
  - `cargo test -p xp-client-android`（14 passed）
  - 稳定性：LAN E2E 与 connected UI 用例各连续重复运行 10 次通过
  - CI 独立 `client-ui` job 安装 `pkg-config libfontconfig1-dev`，执行 `xp-client-ui` /
    `xp-client-android` 测试并重复上述两个时序用例 10 次；该 job 不写 target cache，且在
    performance matrix 的 `performance_subset` 下跳过，保持基准 cache 体量
  - `bun run check:style-budget`
  - `bunx --no-install dprint check`
- Visual evidence:
  - [light 快照](./assets/settings-light.png) / [dark 快照](./assets/settings-dark.png) 由
    `cargo run -p xp-client-ui --example render_settings_snapshot -- <output.png> light|dark`
    生成；这是 396x668 的组件级 headless Slint 渲染，不是 WindowServer 真实窗口证据。真实应用窗口
    捕获仍需主人逐次确认 `target_program` 与范围。
- Rollout facts:
  - 配置字段 `ingress.local_inbounds` 默认空列表并在为空时省略序列化；`ingress.allow_lan` 默认
    `false` 并在为 `false` 时省略序列化。
  - Entry key 为 `ap:<endpoint_id>` 或 `landing:<group_name>`；列表枚举当前可见的
    `🛬 {base}` 落地组与当前 **Access Point**，不包含字面 `🛬 *` 占位或 `🔒 落地` /
    `🤯 落地` 聚合组。**Access Point** 由 `local_inbounds::is_access_point` 单点分类为
    `dialer_proxy.is_none()` 的 endpoint。
  - 本地入站端口与系统代理 `ingress.mixed_listen` 端口独立；两者同时监听，端口分配与校验
    互相避让。
  - `bind_listener` 先以关闭地址复用方式绑定以原子拒绝占用；Unix 下成功后在监听前开启复用，
    使后续重启可复用 `TIME_WAIT` 端口；首绑失败时连接探测排除活跃监听者后回退到带复用绑定，
    探测不确定时仍由带复用绑定失败兜底。桌面 TUN 模式下的兼容本地代理同样使用 `bind_listener`，
    并在挂载 packet I/O 前完成绑定。
  - 全局 LAN Sharing 开启时系统代理与全部本地入站绑定 IPv4 通配地址，由接受阶段的对端地址
    过滤保证不向公网提供代理服务；系统代理设置与终端代理命令使用配置的回环地址（默认
    `127.0.0.1`，允许 IPv6 `[::1]`）；桌面 TUN 模式下的兼容本地代理监听同样遵循该开关；Android
    `VpnService` HTTP 代理使用配置的 `mixed_listen` 端口与 `mixed_bind_addr()` 绑定；未新增 IPv6
    监听器。
- Remaining Gaps:
  - 真实应用窗口视觉证据待捕获；需要主人授权捕获目标程序与范围。
  - LAN Sharing 的 IPv6 监听地址未实现；当前只监听 IPv4 通配地址。

## Coverage / rollout summary

- 代码覆盖全部 `REQ-CLPI-001..010`；自动化测试覆盖 Entry 枚举、默认关闭、首次启用、停用保留、
  端口冲突/占用、随机、全局 LAN 过滤与全部监听器重绑、系统代理端口编辑/随机/局域网共享与
  通配监听、目标移除/恢复/订阅刷新重映射、运行时启停/重启恢复、固定出口 fail-closed 和 Slint
  设置页回调。
- `e2e_lan_sharing_tests.rs` 使用真实 `ClientSession`、真实系统代理与本地入站监听器、两组独立
  SS2022 上游与 HTTP 源站，对系统代理 + 两个 Access Point + 一个落地组入口验证：每个端口使用
  各自绑定出口，全局开关关闭时全部仅回环监听且局域网地址连接被拒；开启后全部切换为
  `0.0.0.0`、持久化 `ingress.allow_lan`、局域网地址与回环地址均可完成真实代理请求，并验证同一
  Entry 端口可被多个客户端并发共用；再次关闭后全部恢复回环监听。

## Related Changes

- 2027-01-01：实现客户端本地混合代理入站端口、逐 Entry 运行时状态和设置页交互。
- 2027-01-01：按产品反馈为全部当前 `🛬 {base}` 落地组与 Access Point 提供端口，移除字面
  `🛬 *` 占位行，并将设置行压缩为两行、补充图标化控件与状态圆点。
- 2027-01-01：按产品反馈将局域网共享改为本地入站配置区域顶部唯一全局开关，每个 Entry 仅保留一个启用开关。
- 2027-01-01：按产品反馈补充系统代理入站端口的编辑/随机；局域网共享统一为本地入站配置区域顶部唯一全局开关，
  同时控制系统代理与全部本地入站。
- 2027-01-01：新增全局 LAN Sharing 端到端网络验证；修复未选中 Access Point/落地组入口因缺少
  传输池而返回 403 的问题。
- 2027-01-02：按评审修复 Android 连接态配置切换、未变更/非法端口断开、设置行焦点保持、IPv6
  回环绑定、传输池覆盖、TUN 绑定错误传播与测试/文档一致性问题。
- 2027-01-02：按评审修复订阅刷新后的 Access Point 入口重映射、逐 Entry 目标错误隔离、LAN
  开关竞态、Android 重载 connecting 状态、系统代理编辑会话代次、PortEditor 自动聚焦、LAN 端到端
  逐出口验证与并发覆盖、测试端口共享辅助及 TUN/LAN 文档一致性。

## References

- `./SPEC.md`
- `./HISTORY.md`
