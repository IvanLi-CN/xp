# 节点与用户 Traffic 统计

> 当前有效规范以本文为准；实现覆盖与当前状态见 `./IMPLEMENTATION.md`，关键演进原因见 `./HISTORY.md`。

## Related ADRs

- [0040: Traffic Scope 由数据面计数器集合声明](../../adr/0040-traffic-scope-is-the-source-counter-set.md)
- [0041: Traffic Scope 缺口使用 lower bound 而不是
  gap](../../adr/0041-traffic-scope-gaps-are-lower-bounds.md)

## 背景 / 问题陈述

现有节点历史只保留 90 天 daily traffic，并且 Web 仅在节点 runtime 失联时显示
fallback；用户没有真实流量历史。管理员需要在节点和用户详情中比较近期用量、当前 quota 周期用量，
并在采样不完整时看到明确提示。

## 目标 / 非目标

### Goals

- 同一份 Traffic Source membership counter delta 同时形成节点、用户-节点、daily 与短期细粒度统计。
- Node/User details 提供一致的 Traffic Tab、当前周期总览、24h/31d 趋势和前一等长窗口参考线。
- 数据最多保留 49 小时五分钟 rollup 与 90 天 UTC daily rollup；缺失数据保持可见的不完整语义。

### Non-goals

- 不采集 membership 之外的系统网络流量、协议开销、mesh control-plane 或 canary 流量。
- 不保存 hourly rollup、往期周期快照、外部 TSDB、导出或 endpoint/membership 级 UI。
- 不修改 quota 分配算法、IP usage 或 TCP connections 语义；quota 的采样与封禁合同见
  [node-quota-enforcement](../node-quota-enforcement/SPEC.md)，两者共用同一个 **Traffic Source**。

## 范围（Scope）

### In scope

- `local_state.sqlite3` 中 `node_history`（由旧 `node_history_cache.json` 迁移）的五分钟/daily
  节点与用户-节点 rollup、周期累加器、裁剪及生命周期清理。
- Node/User admin traffic API 与 internal local API，包含 partial、warnings、缺失点及跨节点聚合。
- NodeDetailsPage 与 UserDetailsPage 的 Traffic Tab、共享 ECharts 视图、Storybook 状态和视觉证据。
- API 设计文档、运维数据目录说明及本 spec 的实现状态。

### Out of scope

- 计费规则、配额分配算法、网络层抓包和长期指标平台。

## 需求（Requirements）

### MUST

- 采样按 UTC 五分钟边界运行；只保留最近 49 小时（最多 588 个桶）和 90 个 UTC 日桶。
- 节点聚合包含 endpoint probe；用户 API 只返回真实用户，并按用户自身 quota reset 汇总。
- 24h 返回最近 288 个五分钟桶及此前 288 个参考桶；31d 返回 30 个完整日加当前日及此前 31 日参考桶。
- 采样缺失、首次跟踪、counter reset、周期变化必须设置 partial/tracking/warning 信息；图表缺失点为 null，不填零或插值。
- Traffic Source 的计数器集合定义该节点的 **Traffic Scope**；不在集合内的当前 membership 是
  **Uncounted Membership**，不得按真零计入节点或用户总量。
- 桶的字节值与完整性正交：`null` 表示未知（采样失败），`Some + complete=false` 表示
  **Traffic Lower Bound**（Traffic Scope 不完整）；scope 缺口不得置 null。
- 节点周期按节点实际 reset；用户周期按用户自身 reset；unlimited 使用最近 30 个 UTC 日期槽。
- 节点与用户删除清理对应历史；membership 移除后的历史保留至自然过期。

### SHOULD

- 节点聚合镜像每五分钟同步；用户查询按节点 fan-out，不复制所有用户历史到面板节点。
- 周期总览保存恒定空间的当前 cycle start/end 与上/下行累计，首个未完整周期显示 tracking since。

## 功能与行为规格（Functional/Behavior Spec）

### Core flows

- 本地采样按节点的 **Ingress Runtime** 选择 **Traffic Source**：`xray` 读 Xray stats，
  `xp-proxy` 读 control socket 的按 membership 累计值；两者都给出同一 shape 的
  membership 累计 up/down，随后统一计算非负 delta 并更新节点与用户-节点 rollup。
- 每次采样把 **Sampling State**（`active` / `unavailable` / `unsupported`）与来源一起持久化，
  并通过 traffic API 暴露；旧节点没有该字段时按 `active` 解释。
- Traffic Scope 由数据面的计数器集合声明；`xp-proxy` 为每个被服务的 membership 预建计数器，
  包括从未连接的 0 字节成员。scope 外的 membership 不作为真零参与 delta，按 endpoint 聚合 warning，
  并以 **Traffic Lower Bound** 更新节点与用户桶。
- 桶的字节值与 `complete` 正交：`null` 表示未知；`Some + complete=false` 表示已计数部分的
  下界。`Sampling State` 仍描述 source 能否回答，不描述 scope 是否完整。
- Node Traffic 默认 24h；User Traffic 默认聚合全部节点，可切换单节点；用户和节点范围选择共享并持久化。
- 用户 All nodes 跨节点合并只把“某节点缺少该桶值”的点置 null；`Some + complete=false` 的
  **Traffic Lower Bound** 继续参与求和，合并点保持 `complete=false`、report 保持 `partial=true`。
- 主图是圆角阶梯面积图，当前总量有填充，参考总量固定以虚线展示；tooltip 展示上下行与总量。31d 当前日有不同背景，前方有竖向虚线。
- Traffic hover 使用随 UiPrefs resolved theme 更新的 tooltip surface 与虚线 axis
  pointer；当前与参考静态序列在 hover 前后均保持可见，移动端 tooltip 必须限制在
  视口内并换行。

### Edge cases / errors

- Xray 不可达或某 membership 采样失败时，受影响桶断线并显示 partial/warning；恢复后的跨缺口 delta 不被伪装成某个连续桶。
- Traffic Source 无法读取时**不得**写入零值桶，也不得推进 `last_sample_at`；窗口保持 null 点、
  `partial=true`，并通过 `sampling.state` 区分临时不可读与结构上不支持。
- 存在 **Uncounted Membership**（如 `xp-proxy` 节点上的 SS2022）时，节点与用户桶返回已计数
  部分的求和，`complete=false`、`partial=true`，并按 endpoint 产生 warning；该 membership
  不作为独立的真零 totals 条目，也不把 `sampling.state` 降级。
- 用户在该节点的全部 membership 都未计数时，用户桶为 `Some(0)` + `complete=false`；同时拥有
  已计数与未计数 membership 时，只对已计数部分求下界。
- VLESS membership 在 Traffic Scope 内但没有流量时仍为真零（`Some(0)` + `complete=true`）。
- scope 缺口不回填已保留的历史桶；升级后只有新采样体现该缺口。
- 节点切换 Ingress Runtime 后两条计数器链不可相加：baseline 记录来源，来源变化时重置 baseline
  并只产生一条 `traffic source changed` warning，不产生逐 membership 的 counter-reset 噪声。
- counter 变小只重置 baseline，不产生负流量。
- panel fan-out 有不可达节点时返回可用节点数据、`partial=true`、`unreachable_nodes` 和最近成功采样时间。

## 接口契约（Interfaces & Contracts）

### 接口清单（Inventory）

- External node API: `/api/admin/nodes/{node_id}/traffic?window=24h|31d`。
  Consumer: Web NodeDetails；契约：`./contracts/http-apis.md`。
- External user API: `/api/admin/users/{user_id}/traffic?window=24h|31d&node_id=<optional>`。
  Consumer: Web UserDetails；契约：`./contracts/http-apis.md`。
- Internal node API: `/api/admin/_internal/nodes/traffic/local?window=24h|31d`。
  Consumer: node mirror sync；requires internal signature。
- Internal user API: `/api/admin/_internal/users/{user_id}/traffic/local?window=24h|31d`。
  Consumer: user fan-out；requires internal signature。

### 契约文档（按 Kind 拆分）

- `./contracts/http-apis.md`

## 验收标准（Acceptance Criteria）

- Given 节点有可用的 Traffic Source，When 五分钟采样完成，Then 节点与用户-节点上/下行 rollup 同时更新且总量等于两者之和。
- Given 节点 Ingress Runtime 为 `xp-proxy` 且 `xp-proxy` 上报按 membership 计数，When 采样完成，
  Then 节点与用户-节点 rollup 与 Xray 路径同源同形。
- Given `xp-proxy` 未声明按 membership 计数能力，When 采样发生，Then report 返回
  `sampling.state=unsupported`、窗口为 null 点、`partial=true`，且不出现 `Some(0)` 桶。
- Given 节点 runtime 为 `xp-proxy` 且存在 SS2022 membership，When 采样完成，Then 该
  membership 不产生 `complete=true` 的零桶，report `partial=true` 且 warning 指向未计数 endpoint。
- Given 用户跨多个节点，When 某节点存在未计数 membership，Then 该节点的用户桶是已计数部分的
  Traffic Lower Bound（全部未计数时为 `Some(0)`），`complete=false` 且 `partial=true`。
- Given VLESS membership 在 `xp-proxy` 的 Traffic Scope 内但没有流量，When 采样完成，Then
  仍为真零且 `complete=true`。
- Given 节点同时存在 SS2022 与 VLESS membership，When 采样完成，Then 两类 series 都只从该
  节点唯一的 Traffic Source 取值，不混合来源。
- Given 页面选择 24h 或 31d，When 页面加载或切换窗口，Then 当前与此前等长窗口按 UTC 对齐显示，缺失桶断线。
- Given 用户跨多个节点，When User Traffic 使用 All nodes，Then summary 和图表聚合所有可达节点并报告 partial 节点。
- Given 某节点对用户的桶是 lower bound、另一节点同桶有完整值，When 用户查询 All nodes，
  Then 合并点保留已计数字节求和且 `complete=false`，不因其中一个点不完整而置 null。
- Given 数据超过保留窗口，When 新采样或加载发生，Then 五分钟数据不超过 49 小时、daily 不超过 90 天。
- Given quota reset 周期或 counter reset 变化，When 下一次采样完成，Then 累加器重新建立窗口且不产生负值。
- Given 管理员在 Traffic 图表 hover，When 深色或浅色主题的 tooltip 打开，Then
  tooltip surface 使用当前主题 token，当前线、参考线和面积不会被 SVG emphasis
  改写为不可见。

## 非功能性验收 / 质量门槛（Quality Gates）

### Testing

- Rust unit/HTTP tests 覆盖 delta、裁剪、schema 兼容、周期、fan-out 和清理。
- Rust tests 覆盖 Traffic Scope join（0 值成员、未计数成员）、lower-bound rollup（5m / 31d daily /
  cycle）、同一用户混合 counted 与 uncounted、跨节点合并保留下界、用户全部未计数与历史不回填。
- Web Vitest 覆盖 schema、Tab、范围记忆、节点筛选、partial/error/empty/offline 与 tooltip 内容。
- Storybook `play` 覆盖 24h/31d、参考线、当前日分隔、用户节点筛选和确定性
  tooltip preview；Playwright 覆盖深浅主题的真实 pointer hover、SVG 路径稳定性和
  移动端 tooltip 边界。

### UI / Storybook (if applicable)

- 新增共享 TrafficView 状态 gallery，并更新 Node/User page fallback stories。
- 使用 Storybook mock 数据生成 desktop/mobile 视觉证据。

### Quality checks

- `cargo fmt --check`、`cargo clippy -- -D warnings`、`cargo test`。
- `cd web && bun run lint && bun run typecheck && bun run test && bun run build`。
- Storybook test/build、style budget 和相关 Playwright。

## Visual Evidence

Storybook覆盖=通过

视觉证据目标源=storybook_canvas

视觉证据=存在

空白裁剪=已裁剪

聊天回图=已展示

证据落盘=已落盘

证据绑定sha=4ca4d4306db10fa44a936f8fa718c10e14796b4e

- source_type=storybook_canvas
  target_program=mock-only
  capture_scope=browser-viewport
  requested_viewport=1366x1040
  viewport_strategy=browser-resize-fallback
  （仓库未启用 Storybook viewport addon）
  margin_policy=trim_only
  evidence_surface=page
  sensitive_exclusion=N/A
  submission_gate=approved
  story_id_or_title=Pages/NodeDetailsPage/TrafficTab
  state=dark real pointer hover
  evidence_note=验证深色页面内的 tooltip、虚线十字线、当前阶梯面积与参考虚线在 hover 后同时可见。

![Traffic hover dark](./assets/traffic-hover-dark.png)

- source_type=storybook_canvas
  target_program=mock-only
  capture_scope=browser-viewport
  requested_viewport=1366x1040
  viewport_strategy=browser-resize-fallback
  （仓库未启用 Storybook viewport addon）
  margin_policy=trim_only
  evidence_surface=page
  sensitive_exclusion=N/A
  submission_gate=approved
  story_id_or_title=Pages/NodeDetailsPage/TrafficTab
  state=light real pointer hover
  evidence_note=验证浅色页面内 tooltip 的 surface、文字和轻量阴影随主题 token 切换。

![Traffic hover light](./assets/traffic-hover-light.png)

- source_type=storybook_canvas
  target_program=mock-only
  capture_scope=browser-viewport
  requested_viewport=320x844
  viewport_strategy=browser-resize-fallback
  （仓库未启用 Storybook viewport addon）
  margin_policy=trim_only
  evidence_surface=page
  sensitive_exclusion=N/A
  submission_gate=approved
  story_id_or_title=Components/TrafficView/Last24Hours
  state=dark mobile real pointer hover
  evidence_note=验证 320px 视口的完整五分钟序列中，tooltip 换行且不越过可视边界；
  完整页面的移动端 section select 由 Storybook interaction coverage 验证。

![Traffic hover mobile](./assets/traffic-hover-mobile.png)

- source_type=storybook_canvas
  target_program=mock-only
  capture_scope=browser-viewport
  requested_viewport=1366x1040
  viewport_strategy=browser-resize-fallback
  （仓库未启用 Storybook viewport addon）
  margin_policy=trim_only
  evidence_surface=page
  sensitive_exclusion=N/A
  submission_gate=approved
  story_id_or_title=Pages/NodeDetailsPage/TrafficTab
  state=light desktop tab layout
  evidence_note=验证桌面 TabList 按内容宽度收缩、保留窄屏换行约束，并与 Traffic 面板保持明确分组间距。

![Traffic tab list content width](./assets/traffic-tablist-content-width.png)

- source_type=storybook_canvas
  target_program=mock-only
  capture_scope=browser-viewport
  requested_viewport=1440x1000
  viewport_strategy=browser-resize-fallback
  （仓库未启用 Storybook viewport addon）
  margin_policy=trim_only
  evidence_surface=page
  sensitive_exclusion=N/A
  submission_gate=approved
  story_id_or_title=Pages/UserDetailsPage/TrafficTab
  state=light 31-day user traffic window
  evidence_note=验证用户详情 Traffic 视图在亮色主题下使用当前平顶阶梯曲线、参考序列与对齐后的窗口范围。

![User traffic window transition light](./assets/user-traffic-window-transition-light.png)

- source_type=storybook_canvas
  target_program=mock-only
  capture_scope=element
  requested_viewport=393x1100
  viewport_strategy=browser-resize-fallback
  （仓库未启用 Storybook viewport addon）
  margin_policy=require_margin
  evidence_surface=component
  surface_selector=[data-visual-evidence-surface]
  target_selector=[data-visual-evidence-target]
  sensitive_exclusion=N/A
  submission_gate=approved
  story_id_or_title=Components/TrafficView/ScopeLowerBound
  state=active xp-proxy scope gap with lower-bound values
  evidence_note=验证未计数 endpoint 只让报告变为 partial，不清空已计数部分；banner、endpoint warning 与 lower-bound 曲线同时可见。

![Traffic scope lower bound](./assets/traffic-scope-lower-bound.png)

## Related PRs

- #200 (https://github.com/IvanLi-CN/xp/pull/200)
- #212 (https://github.com/IvanLi-CN/xp/pull/212)

## 风险 / 开放问题 / 假设（Risks, Open Questions, Assumptions）

- 风险：JSON rollup 在高用户数节点上会增加本地写入与 fan-out payload；必须保留窗口上限并验证文件大小。
- 假设：一个节点的业务流量只由一个 Ingress Runtime 提供，因此单节点序列不会混合两个计数器链；
  quota reset 的真实时区不改变 UTC 图表桶口径。
- 风险：存在 Uncounted Membership 的节点会长期 `partial`；这是让计数缺口可见的刻意代价。
- 范围外：quota 用量采样与封禁过滤仍只覆盖 Xray（#531）；SS2022 在 native runtime 上是否
  可服务（#527）是独立 issue。

## 参考（References）

- `../node-history-fallback/SPEC.md`
- `../../desgin/quota.md`
- `../../desgin/api.md`
- `../../solutions/web/echarts-svg-tooltip-theming-hover-stability.md`
