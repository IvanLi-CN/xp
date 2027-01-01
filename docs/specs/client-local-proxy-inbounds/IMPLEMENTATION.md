# 客户端本地混合代理入站端口实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些细节散落到 PR / Git 历史里。

## Current Status

- Implementation: 代码与自动化测试完成；视觉证据待捕获
- Lifecycle: active
- Catalog note: local ports + UI

## Implementation Coverage

- Requirement coverage:
  - `REQ-CLPI-001`：`crates/xp-client/src/local_inbounds.rs` 为每个当前 **Access Point**
    （直接、非链式 endpoint，协议不限）生成独立 Entry，默认关闭；新 Entry 不自动启用。
    目标不可用或被移除时保留端口、启用偏好和 LAN 配置，`runtime.rs` 停止监听；目标恢复后按原
    配置重新监听。
  - `REQ-CLPI-002`：`session.rs` 首次启用时通过 `local_inbounds::allocate_port` 自动分配端口并持久化；
    停用保留端口；重启按配置恢复。已保存端口被占用时由 `bind_listener` 拒绝，运行时记录逐 Entry
    错误，不静默改绑。
  - `REQ-CLPI-003` / `REQ-CLPI-004`：端口编辑和随机操作经 `validate_port` / `allocate_port` 校验；
    非法、冲突或占用输入返回错误并保留旧配置；随机结果写入配置并立即生效，之后仍可编辑。
  - `REQ-CLPI-005`：`allow_lan` 默认关闭。关闭时绑定 `127.0.0.1`；开启时绑定 `0.0.0.0`，并在
    `local_proxy.rs` 接受连接时只放行 loopback、RFC1918、link-local、CGNAT 与 IPv6 ULA/link-local
    对端，公网对端在握手前丢弃；不新增认证，界面显示无认证风险提示。
  - `REQ-CLPI-006`：`dispatch.rs::RoutingSnapshot::decide_pinned` 直接解析 Entry 绑定的
    `PolicyTarget`，绕过全局路由规则和模式；`local_proxy.rs` 为每个 Entry 端口固定该目标，
    保留原始主机名并 fail-closed，不回落 DIRECT 或全局规则。监听器可同时接受多个程序连接。
  - `REQ-CLPI-007`：`runtime.rs` 在 SystemProxy 与 TUN 模式下独立启动/停止每个启用且可用的
    Entry，并暴露 `LocalInboundRuntimeStatus::Listening` / `Error`；`session_view.rs` 生成逐 Entry
    状态与错误；设置页以紧凑两行展示入口、端口操作、启用、状态/错误与 LAN Sharing。客户端
    未运行时监听器随 runtime 关闭，重启按配置恢复；单个 Entry 绑定失败不影响其他 Entry。
  - `REQ-CLPI-008`：未修改 **Access Point** 或订阅投影语义；未新增公网代理、认证、远程
    管理、协议扩展或按程序自动匹配。
- Verification commands:
  - `cargo fmt --all -- --check`
  - `cargo clippy -p xp-client -p xp-client-ui --all-targets -- -D warnings`
  - `cargo test -p xp-client`（338 passed）
  - `cargo test -p xp-client-ui`（6 passed）
  - `bun run check:style-budget`
  - `bunx --no-install dprint check`
  - `spec_contract_check.ts`（`docs/specs/client-local-proxy-inbounds`）
- Visual evidence:
  - `视觉证据=不存在`：当前没有可用于该 Slint 桌面/移动设置页的 `ui_demo` 或 Storybook 证据源，
    `target_app_window` 捕获需要主人逐次确认 `target_program` 与范围；已使用 headless Slint
    模型与回调测试验证设置行、启用、LAN Sharing、随机和编辑状态更新。
- Rollout facts:
  - 配置字段 `ingress.local_inbounds` 默认空列表并在为空时省略序列化；旧配置无需迁移。
  - Entry key 为 `ap:<endpoint_id>`；列表只包含当前 **Access Point**，不包含占位或合成入口。
    **Access Point** 由 `local_inbounds::is_access_point` 单点分类为 `dialer_proxy.is_none()`
    的 endpoint。
  - 本地入站端口与系统代理 `ingress.mixed_listen` 端口独立；两者同时监听，端口分配与校验
    互相避让。
  - `bind_listener` 关闭地址复用检测占用；Unix 下仅在连接探测确认无监听者时允许复用
    `TIME_WAIT` 端口，避免重启恢复失败。
  - LAN Sharing 当前绑定 IPv4 通配地址，由接受阶段的对端地址过滤保证不向公网提供代理服务；
    未新增 IPv6 监听器。
- Remaining Gaps:
  - 视觉证据待捕获；需要主人授权真实应用窗口捕获或提供可复现的 `ui_demo` 来源。
  - LAN Sharing 的 IPv6 监听地址未实现；当前只监听 IPv4 通配地址。

## Coverage / rollout summary

- 代码覆盖全部 `REQ-CLPI-001..008`；自动化测试覆盖 Entry 枚举、默认关闭、首次启用、停用保留、
  端口冲突/占用、随机、LAN 过滤、目标移除/恢复、运行时启停/重启恢复、固定出口 fail-closed 和
  Slint 设置页回调。
- 视觉证据尚未落盘；发布前按 `ui-visual-evidence` 补齐或由主人明确接受该缺口。

## Related Changes

- 2027-01-01：实现客户端本地混合代理入站端口、逐 Entry 运行时状态和设置页交互。
- 2027-01-01：按产品反馈移除误加的 `🛬 *` 占位入口，并将设置行压缩为两行。

## References

- `./SPEC.md`
- `./HISTORY.md`
