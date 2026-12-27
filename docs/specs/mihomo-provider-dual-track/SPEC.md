# Mihomo provider-only 动态链式订阅

## Related ADRs

- [ADR 0001](../../adr/0001-mihomo-landing-and-relay-group-contract.md)

## Context and Scope

### 背景 / 问题陈述

- 当前 `format=mihomo` 已支持系统动态节点 + 用户 mixin，但系统节点仍直接写入最终 `proxies`，一旦项目自己的入口地址、端口或节点集合变化，就需要整体刷新主配置。
- 这对真实客户端并不友好：用户导入的是完整配置而不是独立 provider，入口池变化无法通过 Mihomo 自身的 `proxy-provider` 拉取机制独立更新。
- 现网已切到 provider 默认方案；继续保留 legacy Mihomo 会增加双轨测试和 UI 心智成本，且不能满足链式节点随 provider 动态更新的目标。

## 目标 / 非目标

### Goals

- 移除 legacy Mihomo 输出与全局 delivery mode，`GET /api/sub/{token}?format=mihomo` 固定返回 provider 主配置。
- 保留显式 provider 回归路径：
  - `GET /api/sub/{token}/mihomo/provider`
  - `GET /api/sub/{token}/mihomo/provider/system`
- provider 方案采用单一系统 provider `xp-system-generated`，将系统直连节点与链式节点都移入 provider payload。
- 链式节点命名为 `{base}-ss-chain` / `{base}-reality-chain`，`dialer-proxy` 指向
  `Node.access_host` 聚合的 `🛣️ {relay-base}`；该组必须含其他已订阅节点的 Reality。
- provider 主配置中的地区组、`💎 高质量`、`🚀 节点选择` 与 `🤯 All` 改为基于节点主动探测得到的订阅地区自动生成，并固定暴露 `Japan/HongKong/Taiwan/Korea/Singapore/US/Other`。
- 管理端只展示 provider-only 状态；用户详情页复制/预览 canonical Mihomo URL。
- 冻结部署无关的 relay 健康检查合同：只要节点以“托管默认 VLESS endpoint”身份存在，host-managed 与 container-managed 都必须用同一合同决定 `reality.dest` 改写与 Mihomo relay `url-test` URL 选择。
- 冻结托管默认 endpoint 的所有权边界：`XP_DEFAULT_VLESS_PORT` /
  `XP_DEFAULT_SS_PORT` 只提供首次 bootstrap 输入；endpoint 一旦存在，其端口由集群状态与
  Admin UI/API 持有。

### Non-goals

- 不改 `raw` / `base64` / `clash` 输出。
- 不做按用户维度的 Mihomo delivery mode。
- 不承诺 provider 主配置继续兼容手写系统节点名；系统节点应通过 provider `use + filter` 消费。
- 不按 endpoint probe 健康状态过滤节点；有 access host 与用户 endpoint membership 即视为可输出。

## 范围（Scope）

### In scope

- 后端 provider-only Mihomo HTTP 路由与 provider payload 渲染。
- provider 主配置渲染、provider payload 渲染、请求 origin 解析。
- Web `Settings / Service config` provider-only 状态展示与 `User Details` canonical Mihomo URL。
- Web `Settings / Service config` 必须将集群级策略与当前节点运行配置分成独立的 `Cluster settings` / `Node settings` 区域；Mihomo 私网目标策略只归属集群区域。
- Storybook / 前后端回归 / 真实 Mihomo provider 装载验证。
- 设计文档与契约文档同步。

### Out of scope

- 不扩展更多 provider 名称或多套系统 provider。
- 不替换当前 `UserMihomoProfile` 结构。
- 不改 `raw` / `base64` / `clash` 输出。
- 不把 host-managed 限缩成“仅兼容运行、不给升级语义”；部署/升级合同必须覆盖既有 host-managed 节点与单镜像容器节点两条 owner-facing 路径。

## Requirements

### MUST

- **REQ-MIHOMO-PROVIDER-001**: `🤯 All` 必须先列出所有实际生成的 `🛬 {base}`，再按既有顺序列出
  隐藏 `🌟 {Region}` 组；候选名称必须稳定去重，且不得生成 `🤯 {Region}`。
- **REQ-MIHOMO-PROVIDER-002**: 每个系统 `🛣️ {relay-base}` 必须只使用其他已订阅节点实际生成的
  `*-reality` 代理作为系统候选；排除组内目标节点、`*-chain`、SS、`DIRECT` 与未生成代理，
  无合格候选时必须使用 `[REJECT]` 与 `empty-fallback: REJECT`，外部 provider 不得绕过该闭锁。
- `GET /api/sub/{token}?format=mihomo` 必须输出 provider 主配置。
- `GET /api/sub/{token}/mihomo/legacy` 不再是可用订阅路径。
- `GET /api/sub/{token}/mihomo/provider` 必须输出 provider 主配置。
- `GET /api/sub/{token}/mihomo/provider/system` 必须返回合法 `text/yaml`，根为 `proxies:`。
- provider 主配置里的系统 provider 名称固定为 `xp-system-generated`；若用户 `extra_proxy_providers_yaml` 里占用了同名 provider，服务端返回清晰错误。
- provider 主配置里的 provider `url` 必须基于请求对外 origin 生成，而不是直接复用内网 `api_base_url`。
- provider 方案中：
  - 顶层 `proxy-providers` = `xp-system-generated` + `extra_proxy_providers_yaml`
  - 顶层 `proxies` = `extra_proxies_yaml`，不枚举系统生成节点
  - `xp-system-generated` payload = 系统 `{base}-ss` / `{base}-reality` / `{base}-ss-chain` / `{base}-reality-chain`
  - per-base relay 组 `🛣️ {relay-base}`、hidden source 组 `🌟 {Japan|HongKong|Taiwan|Korea|Singapore|US|Other}`、owner-facing `🔒 {Region}`、`💎 高质量`、`🚀 节点选择`、`🤯 All`、`🛬 {base}`、`🔒 落地` 保持可用
- provider 方案必须按 `Node.access_host` 聚合生成 per-base relay 组；同一 `access_host` 下的多个落地节点共享同一个 `🛣️ {relay-base}`，不同 `access_host` 不得合并到同一个 relay 组。`relay-base` 必须保留 access host 分隔符差异，避免 `a.b.example.com` / `a-b.example.com` 这类 host 退化成同一 slug 后按当前集合计数重命名；不得直接占用 `Japan/HongKong/Taiwan/Korea/Singapore/US/Other` 等历史地区 alias 名称，命中保留名时必须加内部前缀做消歧。
- provider 方案下 `🛬 {base}` 在存在 `{base}-reality` 或至少一个链式候选时生成，并通过
  `use: [xp-system-generated]` 与精确 filter 消费 `{base}-reality`、`{base}-ss-chain` /
  `{base}-reality-chain`；候选顺序固定为 reality 直连、ss-chain、reality-chain。
- `🚀 节点选择` 在全部 `🛬 {base}` 后通过同一 system provider 的精确 Reality filter，按稳定
  base 顺序直接列出 `{base}-reality`，而不暴露 `{base}-ss`。
- provider 方案下 `🔒 高质量` 与 `🔒 {Region}` 必须能通过 `xp-system-generated` 动态消费 `{base}-reality` 直连接入点；`{base}-ss` 仍只作为 provider payload 原料，不作为本次接入点目标。
- `🤯 All` 必须含当前输出的 `🛬 {base}`，并先于所有隐藏 `🌟 {Region}`。
  Landing Group 按稳定 base 顺序去重，随后保持既有 canonical region order。
- `💎 高质量` 作为 owner-facing 高质量入口必须保留兜底层：无论用户 mixin 是否显式声明，它都必须至少包含 `🔒 高质量`，并且在最终输出中还必须提供一个非地区直连接入面的兜底聚合入口；当前命名族中该兜底入口为 `🤯 All`。若未来重命名或替换聚合组，仍必须保留“高质量入口之上存在全局兜底层”的语义，不能让 `💎 高质量` 退化成仅剩单一路径且无兜底的壳组。
- 任何成员完全由 `use` + `filter` 派生的系统组（`🛬 {base}`、`🤯 落地`、`🔒 {Region}`）必须显式声明
  `empty-fallback: REJECT`；不得依赖 Mihomo 默认的 `COMPATIBLE` 占位符，也不得让空组回落直连。
- `💎 高质量` 与 `💎 节点选择` 的成员链末位必须是 `DIRECT` 逃逸成员：只有当全部系统候选不可用时才允许
  落到 `DIRECT`，正常状态下不得选中它。该逃逸成员是“不得彻底断网”的唯一授权直连路径。
- 最终 Mihomo 配置图的强约束由 [contracts/final-mihomo-config.md](./contracts/final-mihomo-config.md) 定义：
  - `🔒 {Region}` 是 visible `select` 叶子组，只承载直连 reality 候选
  - `🌟 {Region}` 是 hidden `fallback`，且只能包装 `🔒 {Region}`
  - 不生成地区级 `🤯 {Region}`；`🤯 All` 直接引用隐藏 `🌟 {Region}`
  - `🔒 高质量` 是 visible `select`
  - `💎 高质量` 是 hidden `fallback`
  - `🤯 All` 是 hidden `url-test`
  - `💎 节点选择` 是 hidden `fallback`
- `mixin_yaml` 可选顶层 `x-xp` 渲染指令（当前仅支持布尔键 `region-groups`，默认 `true`），
  严格校验并在最终 YAML 输出前剥离；启用 opt-out（`false`）时的完整语义见
  [contracts/final-mihomo-config.md](./contracts/final-mihomo-config.md) 与
  [contracts/http-apis.md](./contracts/http-apis.md)。
- 每个系统 `🛣️ {relay-base}` 必须包含当前用户其他节点的 `*-reality`。
  排除目标、`*-chain`、`DIRECT` 和未订阅节点；provider 可追加但不能独占。
  无候选用 `[REJECT]` 与 `empty-fallback: REJECT`；不得直连或暴露 `COMPATIBLE`。
  健康检查 URL 选择顺序必须是：
  - 同一 `access_host` 下存在至少一个托管 VLESS endpoint 时，使用最小 VLESS 端口对应的 `https://<access_host[:port]>/generate_204`
  - 否则当同一 `access_host` 下只有一个公开 `api_base_url` 时，使用该 API health URL
  - 否则回退到 `https://www.gstatic.com/generate_204`
- 输出不得再生成共享 `🛣️ JP/HK/SG` 主路径，也不得生成 `🛣️ {Japan|HongKong|Taiwan|Korea|Singapore|US|Other}` 兼容地区别名；旧共享外层与旧地区 relay alias 引用只允许被清理或移除，不得重新展开为共享中转语义。
- `PUT /api/admin/users/{user_id}/subscription-mihomo-profile` 必须先做最终 provider 主配置 + `/mihomo/provider/system` payload 的联合预渲染校验；任何未定义的 `proxies`、`use`、`dialer-proxy` 或 `rules` 引用都必须返回 `400 invalid_request`，不得静默 remap、裁剪或回退。
- 服务端不得自动抽取、重写或规范化用户输入中的 `mixin_yaml.proxies` / `mixin_yaml.proxy-providers`，也不得把 legacy relay alias、旧 landing 引用或保留名冲突转换成“兼容修复”。
- provider 主配置里的 hidden per-base relay 组必须统一移动到系统托管组尾部，不能插在 `💎 高质量` 与地区组之间。
- provider 主配置里的系统 owner-facing 地区组 `🔒 {Region}` 与 hidden source 组 `🌟 {Region}` 必须以节点主动探测归类为主；但对尚未产生首次成功探测结果的历史节点，渲染阶段会先沿用 legacy slug fallback（仅覆盖 JP/HK/TW/KR）以避免升级瞬间清空原有地区组。首次成功探测落盘后，仅在 probe 未 stale 时继续把 `subscription_region` 视为权威；probe stale 后渲染回退到 legacy slug fallback / `Other`。
- `GET /api/health` 与 `GET /api/admin/config` 必须增量暴露 `vless_https_canary` 运行态，包括 enabled/bind、证书到期时间与最近一次续期错误；管理面视图保持只读，不提供手工修改接入面 probe URL 的入口。
- `XP_DEFAULT_VLESS_PORT` 与 `XP_DEFAULT_SS_PORT` 只能在当前节点尚无对应
  managed-default endpoint 时用于首次创建；普通 `xp` 启动、
  `xp-ops xp sync-node-meta` 与 `xp-ops container run` 不得用 env 值覆盖已存在 endpoint
  的集群端口，也不得因 env 被移除而删除已存在 endpoint。
- `XP_DEFAULT_VLESS_PORT` 是 VLESS bootstrap 的唯一激活输入；该端口不存在时，遗留的
  `XP_DEFAULT_VLESS_SERVER_NAMES` / `XP_DEFAULT_VLESS_FINGERPRINT` 不得阻断启动或激活
  endpoint 管理。端口存在时，辅助输入按既有 bootstrap 校验规则处理。
- 单条 legacy endpoint 被自动接管为 managed-default 时必须保留它原有的集群端口；env
  中的 bootstrap 端口不得在接管过程中静默移动现网入口。
- 已存在 managed-default endpoint 的有意端口重配置必须通过 Admin UI/API 的 endpoint
  port update 完成；有意删除必须通过 endpoint delete 完成。若删除后仍保留对应
  bootstrap env，且没有可接管的同类 endpoint，下一次 reconcile 会按该 env 重新创建
  endpoint。
- 端口是 operator-owned 字段，但托管 VLESS 的 `reality.dest`、`server_names` 与 canary
  就绪门禁仍由系统派生并受保护；端口所有权变化不得放宽这些限制。
- 托管 VLESS HTTPS canary 的 ACME 证书只使用 Cloudflare DNS-01。
  TXT 传播预检必须同时通过 Cloudflare 与 Google 的 DNS-over-HTTPS 解析器，
  且不得要求节点直连权威 DNS 的 UDP/TCP 53 端口。单个 DoH upstream 的负缓存响应
  必须可重试，不得直接终止 TXT 可见性等待。
- legacy Mihomo 路径已移除；raw/base64/clash 路径不得回归。

### SHOULD

- `PATCH /api/admin/config` 应只接受可写字段，保留其它配置只读。
- provider payload 与主配置应共享同一套系统节点命名与分组逻辑，避免悬挂引用。
- 前端订阅 URL 选择应只暴露 canonical `mihomo(provider)`。

## 功能与行为规格（Functional/Behavior Spec）

### Core flows

- 管理员在 `Settings / Service config` 查看 Mihomo provider-only 状态。
- 普通 Mihomo 客户端继续使用 canonical URL；其实际返回 provider 主配置。
- 回归/测试场景通过 canonical/provider URL 与 provider system payload 验证。
- provider 主配置加载后，Mihomo 自动拉取 `/mihomo/provider/system` 获取系统直连与链式节点；链式代理经按 `access_host` 聚合的 `🛣️ {relay-base}` 做外层中转。

### Edge cases / errors

- 用户未配置 Mihomo profile 时，canonical `?format=mihomo` 与显式 provider 路径回退 clash；`/mihomo/provider/system` 始终返回系统 provider payload，不依赖用户 mixin。
- 用户未配置 Mihomo profile 时请求 `external_resources=mirror` 必须返回 `422 invalid_request`，不得静默忽略镜像选项。
- 当 `extra_proxy_providers_yaml` 已包含 `xp-system-generated` 时，保存 profile 成功但渲染 provider 路径返回 `400 invalid_request`，提示保留名冲突。
- 当请求头无法推导外部 origin 时，provider 主配置回退到 `Config.api_base_url` 的规范化 origin。
- 管理端共享 Raft 写入必须返回稳定、脱敏的错误分类：仅在能证明请求完全没有派发时使用 `raft_write_not_dispatched`；派发后未取得可验证响应、旧后端笼统 `5xx`、浏览器连接中断，或成功状态但响应正文/Schema 无法验证时均使用 `raft_write_outcome_unknown`。错误详情包含稳定的 `failure_layer`、安全 `cause`、`confidence`、`attempted_path`、`dispatch_state`、`retryable` 和 `support_id`，并可带目标节点标识与远端状态；不得包含配置正文、凭据、内部 URL 或原始异常。
- Mihomo 编辑器在保存结果未知时必须保留三份草稿，并自动执行一次只读回读；三份内容完全一致时只报告“读回与草稿一致”，不得声称原写入已确认。读回不一致或失败时仍保持结果未知，支持手动再次核对；手动重试前必须警示可能覆盖期间的其他修改，且不得自动重试写入。
- 保存结果、核对结果、预检失败和手动重试警示必须通过页面浮层呈现，不得作为静态文档流中的编辑器兄弟节点插入或推动配置内容；浮层仍保留可访问的实时区域和手动核对操作。
- 保存前的只读基线读取失败只能报告预检失败；它不能证明 PUT 已派发，不得进入结果未知的自动核对流程。
- 结果未知读回不一致或失败后的手动重试必须经过显式覆盖确认；未确认时仍执行原始基线冲突检查，确认后才允许在最新只读结果上覆盖写入。
- 草稿持久化写入浏览器存储失败时必须显示安全警告；草稿可暂留内存，但不得静默声称可在重载后恢复。
- 结果未知的三份草稿与脱敏反馈必须按用户保存在浏览器本地存储中，以便页面重载、认证会话变更和同一用户的多标签页恢复；每个标签页使用独立存储记录，清理一个标签页不得删除另一个标签页的草稿。收到其它标签页的草稿时，只能在本页没有未保存编辑、写入或核对进行中时采用，不得覆盖本页已有草稿。

## 接口契约（Interfaces & Contracts）

### 接口清单（Inventory）

| 接口（Name）                                                 | 类型（Kind） | 范围（Scope） | 变更（Change） | 契约文档（Contract Doc） | 使用方（Consumers） |
| ------------------------------------------------------------ | ------------ | ------------- | -------------- | ------------------------ | ------------------- |
| `GET /api/sub/{token}?format=mihomo`                         | HTTP API     | external      | Changed        | ./contracts/http-apis.md | Mihomo clients      |
| `GET /api/sub/{token}/mihomo/provider`                       | HTTP API     | external      | Existing       | ./contracts/http-apis.md | Mihomo clients      |
| `GET /api/sub/{token}/mihomo/provider/system`                | HTTP API     | external      | New            | ./contracts/http-apis.md | Mihomo clients      |
| `GET /api/admin/config`                                      | HTTP API     | internal      | Changed        | ./contracts/http-apis.md | Web admin           |
| `PUT /api/admin/users/{user_id}/subscription-mihomo-profile` | HTTP API     | internal      | Changed        | ./contracts/http-apis.md | Web admin           |

### 契约文档（按 Kind 拆分）

- [contracts/http-apis.md](./contracts/http-apis.md)

## Verification

- **VER-MIHOMO-PROVIDER-001** (covers: `REQ-MIHOMO-PROVIDER-001`): Given the rendered system groups,
  When inspecting `🤯 All`, Then every generated `🛬 {base}` appears first without duplicates, followed
  by the canonical regional groups in their existing order.
- **VER-MIHOMO-PROVIDER-002** (covers: `REQ-MIHOMO-PROVIDER-002`): Given subscribed nodes and a system
  relay group, When rendering the provider and system payload, Then only other subscribed nodes' generated
  `*-reality` proxies are candidates, and an empty candidate set emits only `REJECT` with no provider
  `use`/`filter` escape path.

- Given 请求 `GET /api/sub/{token}?format=mihomo`，Then 返回 provider 主配置，且 `proxy-providers.xp-system-generated.url` 指向同一外部 origin 下的 `/api/sub/{token}/mihomo/provider/system`。
- Given 请求 `GET /api/sub/{token}/mihomo/legacy`，Then 不再返回 legacy Mihomo 主配置。
- Given 请求 `/mihomo/provider/system`，When 返回 provider payload，Then 返回 `proxies:` YAML，且包含系统直连与链式节点（`-ss` / `-reality` / `-ss-chain` / `-reality-chain`）。
- Given provider 方案同时存在 `base-reality` 与链式节点，When 检查 `🛬 {base}`，Then 该组只通过
  provider filter 暴露 `{base}-reality`、`{base}-ss-chain` / `{base}-reality-chain`，并在 Mihomo
  运行时按 reality、ss-chain、reality-chain 顺序展示。
- Given provider 或非 provider 方案存在 `base-reality`，When 检查 `🚀 节点选择`，Then 该选择器在
  系统 `🛬 {base}` 列表之后包含每个 Reality 直连候选，且不包含 `{base}-ss`。非 provider 路径直接
  引用 `{base}-reality`，provider 路径通过 `use: [xp-system-generated]` 与精确 filter 直接暴露
  `{base}-reality`。
- Given 某个 base 只有 `{base}-reality`、不存在任何链式节点，When 渲染 Mihomo 配置，Then
  `🚀 节点选择` 保留该 Reality 直连候选，并生成 `🛬 {base}`。
- Given provider 方案同时存在 `base-reality` 与 `base-ss`，When 检查 `🔒 高质量`，Then 该组能动态包含 `{base}-reality` 接入点，且不会把 `{base}-ss` 作为系统直连接入候选。
- Given provider 方案同时存在 `base-reality` 与 `base-ss`，When 检查 `🔒 {Region}`，Then 对应地区组能动态包含 `{base}-reality` 接入点。
- Given 用户订阅 A、B，When 检查 A 的 `🛣️`，Then 含 B 的 `*-reality`，不含 A、
  `*-chain` 或 `DIRECT`。
- Given 单节点，When 检查其 `🛣️`，Then 候选为 `REJECT`，provider 也不得绕过。
- Given 节点 C 没有用户 membership，When 渲染输出，Then C 不生成于系统 provider，
  也不能成为任何 `🛣️` 的中转候选。
- Given `🤯 All` 有 Landing Group，When 检查顺序，Then `🛬 {base}` 先于七个
  隐藏 `🌟 {Region}` 组。
- Given 两节点共享 host，When 请求 provider，Then relay 只生成一个且两条 chain
  指向它；共用 host 属于部署缺陷，不新增兼容语义。
- Given 两个落地节点使用不同 `Node.access_host`，When 请求 provider 主配置与 system payload，Then 生成不同 per-base relay 组，且链式节点不会合并到共享 `🛣️ JP/HK/SG`。
- Given 同一 `access_host` 下存在托管 VLESS endpoint，When 请求 provider 主配置，Then 对应 relay 组 `url` 必须使用最小托管 VLESS 端口对应的 `https://<access_host[:port]>/generate_204`。
- Given host-managed node upgrades from a legacy single-endpoint VLESS deployment, When the new `xp` version starts or `xp-ops xp sync-node-meta` runs, Then that lone VLESS endpoint is auto-adopted into the managed-default contract only when its metadata still predates the `managed_default` flag, but `reality.dest` is only rewritten after the loopback canary is ready; if canary preparation fails, the existing endpoint stays untouched and the blocker is exposed through `vless_https_canary_status.last_error`.
- Given 托管 VLESS canary 需要首次签发或续期证书，When Cloudflare DNS-01 TXT
  已在 Cloudflare 和 Google DoH 解析器中可见，Then canary 继续 ACME 验证；
  节点到权威 DNS 的 UDP/TCP 53 不可达不得阻断签发或续期。
- Given 同一 `access_host` 下不存在托管 VLESS endpoint，When 请求 provider 主配置，Then relay 组必须回退到“唯一公开 `api_base_url` 的 `/api/health`”，若仍不能唯一确定，则回退到 `https://www.gstatic.com/generate_204`。
- Given 落地节点基名恰好是 `Japan` / `HongKong` / `Singapore` 等历史地区名，When 请求 provider 主配置与 system payload，Then per-base relay 组必须消歧为内部 relay 名，不得重新输出 `🛣️ {Region}`。
- Given relay 有 provider，When 渲染，Then 保留其他 Reality，可追加 provider。
  不含目标、`DIRECT` 或 `COMPATIBLE`。
- Given relay 无 Reality，When 渲染，Then 只用 `[REJECT]` 与 `empty-fallback: REJECT`；
  chain 不可用，`{base}-reality` 直连仍可用。
- Given 系统组成员完全由 provider filter 派生，When provider 为空或 filter 未命中，Then
  `🛬 {base}`、`🤯 落地`、`🔒 {Region}` 必须解析为 `[REJECT]`，不得出现 `COMPATIBLE`。
- Given 全部系统候选不可用，When 解析 `💎 高质量` 或 `💎 节点选择`，Then 末位 `DIRECT` 生效并保持可联网；
  When 任一系统候选可用，Then 不得选中 `DIRECT`。
- Given 任一组 `use` 非空且没有静态 `proxies`，When 检查最终 provider 主配置，Then 该组必须带
  `empty-fallback: REJECT`。
- Given provider 主配置，When 检查顶层 `proxies`，Then 不包含系统生成的 `{base}-ss` / `{base}-reality` / `{base}-ss-chain` / `{base}-reality-chain`。
- Given provider 主配置，When 检查 `proxy-groups` 与用户组引用，Then 不再出现 `🛣️ {Region}` 兼容地区别名，也不再出现共享 `🛣️ JP/HK/SG` 主路径。
- Given 任何 Mihomo profile，When 最终 provider 主配置或 system payload 中存在未定义引用，Then `PUT` 必须返回 `400 invalid_request`，并指出未定义引用所在字段/组名。
- Given 用户在 `mixin_yaml` 内写入 `proxies` 或 `proxy-providers`，When 保存 profile，Then 服务端保留原始输入，不做自动抽取；坏数据只在最终渲染校验阶段失败。
- Given provider 主配置，When 检查 `proxy-groups` 顺序，Then hidden `🛣️ {relay-base}` 必须排在 `🚀 节点选择` 之后。
- Given provider 主配置，When 检查系统托管 `proxy-groups` 顺序，Then 必须稳定满足：
  `🔒 高质量`
  `-> 💎 高质量`
  `-> 🔒 {Japan..Other}`
  `-> 🌟 {Japan..Other}`
  `-> 🛬 {base}`
  `-> 🔒 落地`
  `-> 🤯 All`
  `-> 🚀 节点选择`
  `-> 💎 节点选择`
  `-> 🛣️ {relay-base}`，
  且 canonical region order 固定为 `Japan/HongKong/Taiwan/Korea/Singapore/US/Other`。
- Given 新增节点完成主动探测并被归类到 `Taiwan`，When 请求 provider 主配置，Then `🌟 Taiwan`、
  `💎 高质量` 与 `🚀 节点选择` 会自动包含对应 `🛬 {base}` 和 Reality 直连入口，无需更新用户模板。
- Given provider 主配置，When 检查 `💎 高质量` 相关聚合语义，Then 最终输出必须保留“高质量入口 + 全局兜底入口”两层结构；若 `💎 高质量` 本身不直接引用 `🤯 All`，则必须存在另一个 owner-facing 包装组稳定同时暴露 `💎 高质量` 与 `🤯 All`，不能让最终可见入口缺失全局兜底。
- Given 任一最终 Mihomo 配置，When 检查地区组关系，Then 必须满足 `🌟 {Region} -> 🔒 {Region} -> leaf proxies`，且不得存在地区级 `🤯 {Region}`。
- Given 托管 VLESS endpoint 已启用，When 请求 `https://<access_host[:port]>/generate_204`，Then 现有 VLESS/REALITY 接入点会把未认证 HTTPS 流量转到 xp 进程内 loopback TLS canary 并返回 `204`，且不新增公网 probe listener。
- Given 托管 VLESS endpoint 被创建或 reconcile，When 检查 Xray inbound Reality 配置，Then `dest` 必须等于 `XP_VLESS_CANARY_BIND`，`server_names` 必须等于 `[node.access_host]`，且 SNI 不包含端口。
- Given Admin UI/API 新建托管 VLESS endpoint，When 请求只提供 `node_id`、`port` 与可选的 `canary_upstream` / `accepted_authorities`，Then 后端必须按节点 `access_host` 自动派生 `reality.dest=XP_VLESS_CANARY_BIND`、`server_names=[node.access_host]`、`managed_default=true`，且不能要求调用方自行提交托管 Reality 字段。
- Given Admin UI/API 修改托管 VLESS endpoint，When payload 包含 `reality.dest`、`server_names` 或 `server_names_source`，Then 系统必须拒绝或忽略该修改，不能让隐藏 UI 字段绕过托管协议事实。
- Given managed-default VLESS endpoint 的集群端口为 `30445` 且本地
  `XP_DEFAULT_VLESS_PORT` 为另一端口，When `xp` 启动或 `xp-ops xp sync-node-meta`
  执行，Then endpoint 必须继续监听 `30445`，而 env 只保留为未来缺失 endpoint 的
  bootstrap 输入。
- Given 管理员通过 Admin UI/API 修改 managed-default VLESS 或 SS2022 endpoint 端口，
  When 节点随后重启、升级或执行 sync，Then 集群中的新端口必须保持不变。
- Given 当前节点尚无对应 managed-default endpoint，When 设置 bootstrap port 并执行
  reconcile，Then 系统按该端口创建 endpoint；若只存在一条可自动接管的 legacy
  endpoint，则保留 legacy endpoint 自身端口。
- Given 已存在 managed-default endpoint，When bootstrap port env 被修改或移除，Then
  普通 reconcile 不修改也不删除该 endpoint；管理员必须通过 endpoint update/delete
  显式表达重配置意图。
- Given `XP_DEFAULT_VLESS_PORT` 为空但 deprecated server-names 或 fingerprint env 仍存在，
  When host 或 container 启动，Then 辅助字段被视为未激活的 bootstrap 配置，启动继续且
  已存在 endpoint 仍由集群状态维护。
- Given 非 `/generate_204` 请求进入 canary，When `Host` / HTTP/2 `:authority` 归一化为 canonical `access_host[:endpoint_port]` 或 endpoint 配置的 `accepted_authorities` 别名之一，Then 必须匹配同 node 上唯一托管 VLESS endpoint；0 个匹配、多个匹配或匹配但未设置 `canary_upstream` 时，对外统一返回普通纯文本 `404 Not Found`，内部诊断通过日志与 Admin 面可见。
- Given endpoint 设置了 origin-only `canary_upstream`，When canary 代理非探测请求，Then 请求 method/path/query/body、非 hop-by-hop header、响应 status/header/body 应尽量透明流式转发；发往 upstream 的 `Host` 按 `canary_upstream` origin 归一化；HTTP/1.1、HTTPS ALPN HTTP/2、显式 h2c、SSE、大上传/下载属于支持范围，WebSocket upgrade 使用 HTTP/1.1 upstream 连接，显式 h2c 仅用于非 upgrade HTTP 流量，`CONNECT` 不属于 v1 反代能力。
- Given deployment mode is host-managed or container-managed, When the node declares or auto-adopts a managed default VLESS endpoint, Then the same managed-default marker / reconcile contract determines both `reality.dest` rewriting and Mihomo relay URL selection; delivery semantics must not differ by deployment mode.
- Given Web 管理端打开 `Settings / Service config`，Then 显示 Mihomo provider-only 状态，且 `User Details` 可复制/预览 canonical Mihomo URL。
- Given Web 管理端打开 `Settings / Service config`，Then `Cluster settings` 与 `Node settings` 必须有独立标题和说明，集群策略不得与节点运行字段混排。
- Given 真实 Mihomo 加载显式 provider URL，When 执行 `mihomo -t` 或运行时 delay 检查，Then provider 内链式节点可引用主配置中的 per-base relay 组 `🛣️ {relay-base}`。

## 实现前置条件（Definition of Ready / Preconditions）

- Provider-only URL 语义与 provider 保留名已冻结。
- provider 路径只保证系统组与链式逻辑兼容的口径已冻结。
- 旧全局默认开关不再影响 canonical Mihomo 输出。

## 非功能性验收 / 质量门槛（Quality Gates）

### Testing

- Rust unit/integration tests：覆盖 provider-only 订阅路径、provider payload、origin 解析、保留名冲突与 legacy 路由移除。
- Web tests：覆盖 provider-only service config 状态与 user details canonical Mihomo URL。
- Storybook：为 `ServiceConfigPage` / `UserDetailsPage` 增加 provider-only 状态与交互覆盖。
- Mihomo smoke：至少一次真实 Mihomo provider 装载与 provider 内链式 `dialer-proxy` 验证，
  并确认 per-base relay 候选不包含 `DIRECT`。

### Quality checks

- `cargo test`
- `cargo fmt`
- `cargo clippy -- -D warnings`
- `cd web && bun run lint`
- `cd web && bun run typecheck`
- `cd web && bun run test`
- `cd web && bun run test-storybook`

## 文档更新（Docs to Update）

- `docs/desgin/subscription.md`
- `docs/desgin/api.md`
- `docs/ops/README.md`
- `docs/ops/docker.md`
- `docs/specs/README.md`
- `docs/specs/mihomo-provider-dual-track/contracts/http-apis.md`

## 计划资产（Plan assets）

- Directory: `docs/specs/mihomo-provider-dual-track/assets/`

## Visual Evidence

- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Components/SubscriptionResourceMirrorToggle/Checked`
  - submission_gate: approved
  - evidence_note: Mihomo 订阅的临时镜像选项在 checked 状态下显示明确的 XP mirror 选择，不改变 Raw/Clash 控件可见性。
    PR: include
    ![Mihomo external resource mirror toggle](./assets/mihomo-resource-mirror-toggle.png)
- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Pages/ServiceConfigPage/ProviderOnly`
  - evidence_note: 管理端 `Settings / Service config` 展示 Mihomo 已收敛为 provider-only，移除 legacy/default route 切换。
    ![Service config provider-only Mihomo delivery](./assets/service-config-provider-only.png)
- source_type=storybook_canvas · target_program=mock-only · capture_scope=page
  - state: Pages/ServiceConfigPage/PrivateMirrorTargetsBlocked
  - submission_gate: approved
  - evidence_note: 页面将集群策略与节点运行配置分成独立区域；集群级 Mihomo 外部资源镜像策略开启后显示警告并保留显式复选框状态，半透明语义告警背景使用统一的前景色令牌，确保深色主题下文本可读。
    PR: include
    ![Mihomo private mirror target policy](./assets/mihomo-private-target-policy.png)
- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Pages/UserDetailsPage/MihomoProviderPreview`
  - submission_gate: approved
  - evidence_note: 用户详情页的 Mihomo provider 预览展示由 XP 生成的 `proxy-providers` 内容，验证订阅工具栏与预览工作流属于同一功能路径。
    PR: include
    ![Mihomo provider subscription preview](./assets/user-details-mihomo-provider-preview.png)
- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Pages/EndpointDetailsPage/ManagedDefaultAliasDefaultsTo443`
  - submission_gate: `approved`
  - evidence_note: 托管 VLESS endpoint 详情页展示 `accepted_authorities`
    别名集合，并明确说明它只影响普通 HTTPS Host 匹配；录入格式为
    `host[:port]`，省略端口时按 HTTPS 默认 `443` 解释，不影响 REALITY
    `server_names` 或 canonical `/generate_204`。
    ![Endpoint details accepted host aliases](./assets/endpoint-details-accepted-authorities.png)
- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Pages/EndpointNewPage/ManagedDefaultFieldsVisible`
  - evidence_note: 管理端 `New endpoint` 在 VLESS 创建路径只展示托管合同字段
    `port`、`canaryUpstreamUrl`、`mode`、`accepted host[:port]`，不再暴露旧的
    `dest` / `serverNames` 手工 REALITY 输入。
    ![Endpoint new managed VLESS form](./assets/endpoint-new-managed-vless-create.png)
- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Pages/EndpointNewPage/ManagedDefaultAutocompleteSuggestions`
  - submission_gate: `approved`
  - evidence_note: 托管 VLESS 新建页恢复与业务语义一致的地址自动补全入口；
    `canaryUpstreamUrl` 默认展开 XP HTTPS listener origin 候选：优先使用同 node
    托管 VLESS 的 `reality.dest` 派生 `https://<authority>`，无同 node 历史时回退到
    当前 xp 的 `vless_https_canary_bind`；`accepted host[:port]` 展开节点
    `access_host[:endpoint_port]`（`443` 仍可省略端口），不再回退到旧
    `dest` / `serverNames` 形状。
    ![Endpoint new managed VLESS autocomplete](./assets/endpoint-new-managed-vless-autocomplete.png)
- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Pages/EndpointDetailsPage/ManagedDefaultAutocompleteSuggestions`
  - submission_gate: `approved`
  - evidence_note: 托管 VLESS 更新区块恢复与新建页一致的自动补全合同；
    `canaryUpstreamUrl` 默认使用当前托管 endpoint 的 `reality.dest` 派生
    `https://<authority>` 作为 XP HTTPS listener origin 候选；`accepted host[:port]`
    使用所属节点 `access_host[:endpoint_port]` 候选，
    更新页不再缺少对应建议面板。
    ![Endpoint details autocomplete](./assets/endpoint-details-managed-vless-autocomplete.png)
- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Pages/EndpointNewPage/ManagedDefaultNodeAliasSuggestionsWithoutUpstreamHistory`
  - evidence_note: 当托管 VLESS 节点还没有可信 `canary_upstream` 历史时，
    新建页不会
    丢失默认的 XP HTTPS listener 候选；此时 `canaryUpstreamUrl` 回退到当前 xp 的
    `vless_https_canary_bind` 派生 `https://<authority>`，并继续保留
    `accepted host[:port]` 的 `access_host[:endpoint_port]` 候选。
    ![Endpoint new no-history](./assets/endpoint-new-no-history.png)
- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Pages/EndpointDetailsPage/ManagedDefaultNodeAliasSuggestionsWithoutUpstreamHistory`
  - evidence_note: 托管 VLESS 更新区块与新建页保持同一合同；没有可信 upstream
    历史时仍展示当前 endpoint `reality.dest` 派生的 XP HTTPS listener 候选，
    同时保留 `accepted host[:port]` 的 `access_host[:endpoint_port]` 建议入口。
    ![Endpoint details no-history](./assets/endpoint-details-no-history.png)
- Real Mihomo validation
  - environment: local `mihomo v1.19.24`
  - result: provider-hosted `*-ss-chain` can reference a main-config
    `dialer-proxy`; missing main-config dialer fails immediately, proving
    provider payload chains depend on main-config relay groups.

## 风险 / 开放问题 / 假设（Risks, Open Questions, Assumptions）

- 风险：provider 主配置不能静态引用 system provider payload 中的原始节点；`🚀 节点选择` 必须通过
  精确 `use + filter` 直接暴露 Reality 直连入口，并用测试锁死其顺序和 `{base}-ss` 排除规则。
- 风险：请求头组合在反向代理下可能非常杂，需要优先以 live 请求头为准，并保留 `api_base_url` 回退。
- 假设：项目自己的系统 provider 名称 `xp-system-generated` 当前未被现有用户配置占用；若占用，返回显式错误即可。
- 部署支持矩阵：
  - host-managed `systemd` 节点：正式支持，包含历史单 VLESS endpoint 的升级自动接管语义
  - host-managed `OpenRC` 节点：正式支持，合同与 `systemd` 节点一致
  - single-image Docker / Compose 节点：正式支持，由 `xp-ops container run` 提供同等 managed-default 合同
- 当前受限环境说明必须继续显式保留在 ops 文档：
  - `xp-ops deploy/init/install` 的宿主机发行版自动化识别目前覆盖 Arch/Debian/Ubuntu/RHEL-family/Alpine
  - 历史 CentOS 7 / RHEL-family host-managed 节点属于支持的运行/升级/部署目标，文档应明确其与 Arch/Debian/Ubuntu host-managed 节点一样走标准 `xp-ops deploy` / `xp-ops upgrade` 路径
