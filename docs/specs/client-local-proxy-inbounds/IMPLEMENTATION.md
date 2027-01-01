# 客户端本地混合代理入站端口实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些细节散落到 PR / Git 历史里。

## Current Status

- Implementation: 代码、单元测试与端到端网络验证完成；真实窗口视觉证据待捕获
- Lifecycle: active
- Catalog note: local ports + UI

## Implementation Coverage

- Requirement coverage:
  - `REQ-CLPI-001`：`crates/xp-client/src/local_inbounds.rs` 为每个当前 `🛬 {base}` 落地组
    与每个当前 **Access Point**（直接、非链式 endpoint，协议不限）生成独立 Entry，默认关闭；
    新 Entry 不自动启用。`🛬 *` 表示全部当前落地组，不生成字面占位入口。
    目标不可用或被移除时保留端口与启用偏好，`runtime.rs` 停止监听；目标恢复后按原配置与当前
    全局 LAN Sharing 设置重新监听。`snapshot_build.rs` 将已启用 Entry 的目标纳入传输池构建，
    未选中的 Access Point 与落地组也能经固定入口转发。
  - `REQ-CLPI-002`：`session.rs` 首次启用时通过 `local_inbounds::allocate_port` 自动分配端口并持久化；
    停用保留端口；重启按配置恢复。已保存端口被占用时由 `bind_listener` 拒绝，运行时记录逐 Entry
    错误，不静默改绑。
  - `REQ-CLPI-003` / `REQ-CLPI-004`：端口编辑和随机操作经 `validate_port` / `allocate_port` 校验；
    非法、冲突或占用输入返回错误并保留旧配置；随机结果写入配置并立即生效，之后仍可编辑。
  - `REQ-CLPI-005`：全局配置字段 `ingress.allow_lan` 默认关闭，统一控制系统代理与全部本地入站。
    关闭时全部绑定回环地址；开启时全部绑定 `0.0.0.0`，并在 `local_proxy.rs` 接受连接时只放行
    loopback、RFC1918、link-local、CGNAT 与 IPv6 ULA/link-local 对端，公网对端在握手前丢弃；
    切换开关会重绑系统代理与全部已启用 Entry；不新增认证，界面顶部显示唯一全局开关和无认证提示。
  - `REQ-CLPI-006`：`dispatch.rs::RoutingSnapshot::decide_pinned` 直接解析 Entry 绑定的
    `PolicyTarget`，绕过全局路由规则和模式；`local_proxy.rs` 为每个 Entry 端口固定该目标，
    保留原始主机名并 fail-closed，不回落 DIRECT 或全局规则。监听器可同时接受多个程序连接。
  - `REQ-CLPI-007`：`runtime.rs` 在 SystemProxy 与 TUN 模式下独立启动/停止每个启用且可用的
    Entry，并暴露 `LocalInboundRuntimeStatus::Listening` / `Error`；`session_view.rs` 生成逐 Entry
    状态与错误以及全局 LAN Sharing 状态；设置页以紧凑两行展示入口、端口操作、启用与状态/错误，
    每个 Entry 只有一个启用开关；页面顶部提供唯一的全局局域网共享卡片，开启时显示无认证徽标。
    客户端未运行时监听器随 runtime 关闭，重启按配置恢复；单个 Entry 绑定失败不影响其他 Entry。
  - `REQ-CLPI-008`：未修改 `🛬 {base}` 落地组、**Access Point** 或订阅投影语义；未新增公网代理、认证、远程
    管理、协议扩展或按程序自动匹配。
  - `REQ-CLPI-009` / `REQ-CLPI-010`：系统代理入站端口使用 `ingress.mixed_listen`，由
    `session_system_proxy.rs` 提供端口编辑与随机；`local_inbounds.rs` 校验与本地入站端口冲突并
    分配可用端口；`local_proxy.rs` 支持回环或 IPv4 通配监听并沿用局域网对端过滤；连接中切换会
    断开并按新配置重连，系统代理配置仍写入回环地址；设置页系统代理卡片只含端口编辑/随机与状态，
    局域网共享仅由顶部全局卡片控制。
- Verification commands:
  - `cargo fmt --all -- --check`
  - `cargo clippy -p xp-client -p xp-client-ui --all-targets -- -D warnings`
  - `cargo test -p xp-client`（346 passed）
  - 端到端：`cargo test -p xp-client global_lan_sharing_e2e_controls_system_proxy_and_local_inbounds`
  - `cargo test -p xp-client-ui`（7 passed）
  - `bun run check:style-budget`
  - `bunx --no-install dprint check`
  - `spec_contract_check.ts --path docs/specs/client-local-proxy-inbounds/SPEC.md`
- Visual evidence:
  - 已提供 light/dark 两套 headless Slint 设置页渲染快照（`render_local_inbound_settings_snapshot`）
    供设计审查；该快照是组件级渲染，不是 WindowServer 真实窗口证据。真实应用窗口捕获仍需主人
    逐次确认 `target_program` 与范围。
- Rollout facts:
  - 配置字段 `ingress.local_inbounds` 默认空列表并在为空时省略序列化；`ingress.allow_lan` 默认
    `false` 并在为 `false` 时省略序列化；旧配置中的逐 Entry `allow_lan` 字段不再使用。
  - Entry key 为 `ap:<endpoint_id>` 或 `landing:<group_name>`；列表枚举当前可见的
    `🛬 {base}` 落地组与当前 **Access Point**，不包含字面 `🛬 *` 占位或 `🔒 落地` /
    `🤯 落地` 聚合组。**Access Point** 由 `local_inbounds::is_access_point` 单点分类为
    `dialer_proxy.is_none()` 的 endpoint。
  - 本地入站端口与系统代理 `ingress.mixed_listen` 端口独立；两者同时监听，端口分配与校验
    互相避让。
  - `bind_listener` 关闭地址复用检测占用；Unix 下仅在连接探测确认无监听者时允许复用
    `TIME_WAIT` 端口，避免重启恢复失败。
  - 全局 LAN Sharing 开启时系统代理与全部本地入站绑定 IPv4 通配地址，由接受阶段的对端地址
    过滤保证不向公网提供代理服务；系统代理设置与终端代理命令仍使用 `127.0.0.1`；TUN 模式下
    的兼容本地代理监听同样遵循该开关；未新增 IPv6 监听器。
- Remaining Gaps:
  - 真实应用窗口视觉证据待捕获；需要主人授权捕获目标程序与范围。
  - LAN Sharing 的 IPv6 监听地址未实现；当前只监听 IPv4 通配地址。

## Coverage / rollout summary

- 代码覆盖全部 `REQ-CLPI-001..010`；自动化测试覆盖 Entry 枚举、默认关闭、首次启用、停用保留、
  端口冲突/占用、随机、全局 LAN 过滤与全部监听器重绑、系统代理端口编辑/随机/局域网共享与
  通配监听、目标移除/恢复、运行时启停/重启恢复、固定出口 fail-closed 和 Slint 设置页回调。
- `e2e_lan_sharing_tests.rs` 使用真实 `ClientSession`、真实系统代理与本地入站监听器、真实
  SS2022 上游与 HTTP 源站，对系统代理 + 两个 Access Point + 一个落地组入口验证：全局开关
  关闭时全部仅回环监听且局域网地址连接被拒；开启后全部切换为 `0.0.0.0`、持久化
  `ingress.allow_lan`、局域网地址与回环地址均可完成真实代理请求；再次关闭后全部恢复回环监听。
- light/dark headless Slint 设置页渲染快照已落盘；真实应用窗口视觉证据待主人授权捕获。

## Related Changes

- 2027-01-01：实现客户端本地混合代理入站端口、逐 Entry 运行时状态和设置页交互。
- 2027-01-01：按产品反馈为全部当前 `🛬 {base}` 落地组与 Access Point 提供端口，移除字面
  `🛬 *` 占位行，并将设置行压缩为两行、补充图标化控件与状态圆点。
- 2027-01-01：按产品反馈将局域网共享改为列表顶部唯一全局开关，每个 Entry 仅保留一个启用开关。
- 2027-01-01：按产品反馈补充系统代理入站端口的编辑/随机；局域网共享统一为页面顶部唯一全局开关，
  同时控制系统代理与全部本地入站。
- 2027-01-01：新增全局 LAN Sharing 端到端网络验证；修复未选中 Access Point/落地组入口因缺少
  传输池而返回 403 的问题。

## References

- `./SPEC.md`
- `./HISTORY.md`
