# Endpoint Panel 与 Panel Tab

> 本文是当前有效的主题合同；实现覆盖与当前状态见 [IMPLEMENTATION.md](./IMPLEMENTATION.md)，
> 主题生命周期与兼容性记录见 [HISTORY.md](./HISTORY.md)。

## Related ADRs

None

## Context and Scope

同一个 endpoint 此前被拆成两个独立路由：`/endpoints/$endpointId`（配置与运维动作）与
`/endpoints/$endpointId/probe`（小时级探针证据）。管理员查看配置与查看探针证据必须跨页跳转，
两个页面各自渲染一份标题与动作，侧栏资源列表也无法在两者之间保留视图状态。

本主题把二者合并为一个 **Endpoint Panel**，用 **Panel Tab** 表达“同一对象的两个视图”，
并让选中的 tab 成为可寻址、可延续的页面状态。URL 形态与 tab 延续语义与节点详情的同族契约
（`docs/specs/node-service-observability` 的 `REQ-NODE-TAB-*`）保持一致。

- In scope：Endpoint Panel 的唯一路径与 `tab` 查询参数、tab 取值/顺序/默认值、页头归一、
  按 tab 懒加载、探针触发动作与探针历史的归属、侧栏与列表页进入时的 tab 延续、
  旧路径删除后的未匹配路径兜底。
- Out of scope：探针采集/留存/参与节点分母语义（`docs/specs/endpoint-probe-online-participants`、
  `docs/specs/endpoint-probe-skip-self-test`）；探针运行详情页 `/endpoints/probe/runs/$runId`
  的自身内容；Endpoint details 卡片内既有字段与更新/删除流程；资源导航父行的展开语义
  （`docs/specs/resource-navigation-row`）。

## Terms and Interfaces

- **Panel**：Web Admin 中恰好一个资源（一个 endpoint、一个 node 或一个 user）的视图。
  见 `GLOSSARY.md`。
- **Endpoint Panel**：endpoint 的 Panel，唯一路径为 `/endpoints/{endpoint_id}`。
- **Panel Tab**：Panel 内的可选视图；选中状态是 Panel 的可寻址状态，不是独立页面。
- **Endpoint Probe / Endpoint Probe History / Endpoint Canary Probe**：见 `GLOSSARY.md`。
  裸词 “Probe” 不是规范术语。
- Interface：`tab` 查询参数取值为 `details`、`settings`；共享 tab 组件
  `web/src/components/ModuleTabsLayout.tsx`；资源列表子链接由
  `web/src/components/AppResourceNavigation.tsx` 生成。

## Goals and Non-goals

### Goals

- 端点配置与其探针证据在同一 Panel 内以两个 Panel Tab 呈现，切换成本为一次点击。
- 选中的 tab 可寻址：刷新、直达链接、侧栏同类对象之间切换都保持同一视图。
- 消除“同一对象两个页面”的重复页头、重复加载状态与重复返回入口。

### Non-goals

- 不改变探针采集、留存窗口、参与节点分母或 canary 语义。
- 不为 `Details` tab 中的探针证据引入离线缓存，也不改变 `Details` tab 现有的离线快照行为。
- 不把探针运行详情页并入 Panel，也不新增第三个 tab。

## Requirements

### REQ-ENDPOINT-TAB-URL

- Endpoint Panel MUST 只由 `/endpoints/{endpoint_id}` 提供；当前合法 tab MUST 写入 `tab`
  查询参数，取值为 `details` 或 `settings`。
- 缺失或非法 `tab` MUST 回退到 `details`，且 MUST NOT 报错或渲染空视图。
- `/endpoints/{endpoint_id}/probe` MUST NOT 继续作为路由存在，MUST NOT 通过重定向复活。
- Inputs：路由参数 `endpoint_id`，查询参数 `tab`。
- Outputs：URL 中的合法 tab、刷新或直达后恢复同一 tab、非法值的 `details` 回退。

### REQ-ENDPOINT-TAB-CONTINUITY

- 从端点列表页或任何不带 `tab` 的链接进入时 MUST 打开默认的 `details`。
- 探针运行详情页返回 Endpoint Panel 时 MUST 回到 `details`。
- 在端点之间切换时 MUST 携带当前合法的 `tab`；非法值 MUST 丢弃。
- 其他资源导航（nodes、users、非资源条目）MUST NOT 携带 endpoint 的 `tab` 参数。
- 同一 endpoint 内切换 Panel Tab MUST NOT 触发离开对象的未保存修改确认；
  面板选中态与 URL MUST 保持一致。

### REQ-ENDPOINT-TAB-ORDER

- Panel Tab 顺序 MUST 固定为 `Details`、`Settings`，且默认选中 `Details`。
- 桌面 `TabsList` 与移动选择器 MUST 共享同一顺序、同一标签文案与同一 tab 取值。

### REQ-ENDPOINT-TAB-CONTENT

- `Details` MUST 呈现只读基础信息（Overview、Configuration）与探针证据（集群探针触发与
  小时级 Endpoint Probe History）。
- `Settings` MUST 呈现可编辑与危险操作：Update endpoint 表单、Endpoint Canary Probe、
  Rotate shortId、Danger zone。
- 一个 tab MUST NOT 渲染另一个 tab 专属的区块。

### REQ-ENDPOINT-TAB-HEADER

- Panel 内 MUST 只有一个身份页头，展示 endpoint tag 与 endpoint id，并承载 Back 与 Refresh。
- Refresh MUST 只刷新当前选中 tab 所需的数据。
- 各 tab 内容 MUST NOT 再渲染自己的页面标题或返回入口。

### REQ-ENDPOINT-TAB-LAZY

- 探针历史查询 MUST 只在 `Details` tab 选中时发起；`Settings` tab MUST NOT 发起。
- Panel MUST 保留 endpoint 详情现有的离线快照横幅与只读态处理。
- 探针证据 MUST NOT 新增离线缓存语义；离线下 MUST 呈现明确的不可用状态而不是零值。

### REQ-ENDPOINT-TAB-PROBE-ACTION

- 集群级 Endpoint Probe 的触发入口 MUST 位于 `Details` tab，与其历史结果同处。
- 即时诊断的 Endpoint Canary Probe MUST 位于 `Settings` tab，并以 canary 语义命名该卡片。
- `Details` MUST NOT 出现裸词 “Probe” 标题的同级区块。

### REQ-ENDPOINT-TAB-REMOVAL

- 删除旧路径 MUST NOT 留下死路：未匹配的 Web 路径 MUST 渲染带返回端点列表入口的 not-found 视图。
- 该兜底 MUST 只提示并返回，MUST NOT 重写历史或伪造旧路由语义。

## Verification

covers: REQ-ENDPOINT-TAB-URL, REQ-ENDPOINT-TAB-CONTINUITY, REQ-ENDPOINT-TAB-ORDER,
REQ-ENDPOINT-TAB-CONTENT, REQ-ENDPOINT-TAB-HEADER, REQ-ENDPOINT-TAB-LAZY,
REQ-ENDPOINT-TAB-PROBE-ACTION,
REQ-ENDPOINT-TAB-REMOVAL

- VER-ENDPOINT-TAB-URL (REQ-ENDPOINT-TAB-URL)：`web/src/views/EndpointDetailsPage.test.tsx`
  验证合法 tab 的恢复、缺失与非法 `tab` 的 `details` 回退，以及 `tab` 切换写回 URL。
- VER-ENDPOINT-TAB-CONTINUITY (REQ-ENDPOINT-TAB-CONTINUITY)：
  `web/src/components/AppResourceNavigation.test.tsx` 验证 endpoint 子链接携带合法 tab、
  其他资源链接不携带，以及无 tab 入口落到默认 tab；`web/src/views/EndpointDetailsPage.test.tsx`
  验证 tab 切换写 URL 时不受未保存修改拦截器影响。
- VER-ENDPOINT-TAB-ORDER (REQ-ENDPOINT-TAB-ORDER)：`web/src/views/EndpointDetailsPage.test.tsx`

  验证默认选中、固定顺序，以及桌面标签与移动选择器共享同一选项集合。
- VER-ENDPOINT-TAB-CONTENT (REQ-ENDPOINT-TAB-CONTENT)：
  `web/src/views/EndpointDetailsPage.test.tsx` 验证 `?tab=details` 渲染基础信息与探针证据
  且不出现 Update endpoint，`?tab=settings` 只渲染表单/危险操作且不发起探针历史请求。
- VER-ENDPOINT-TAB-HEADER (REQ-ENDPOINT-TAB-HEADER)：`web/src/views/EndpointDetailsPage.test.tsx`
  验证 Panel 内只有一个页头标题，且 Refresh 只触发当前 tab 的查询。
- VER-ENDPOINT-TAB-LAZY (REQ-ENDPOINT-TAB-LAZY)：`web/src/views/EndpointDetailsPage.test.tsx`
  断言 Settings tab 下不发起探针历史请求，Details tab 下发起，
  且离线无缓存数据时呈现不可用状态而不是零值。
- VER-ENDPOINT-TAB-PROBE-ACTION (REQ-ENDPOINT-TAB-PROBE-ACTION)：
  `web/src/views/EndpointDetailsPage.test.tsx` 验证触发入口只出现在 Details tab，
  canary 卡片只出现在 Settings tab 并按 canary 命名。
- VER-ENDPOINT-TAB-REMOVAL (REQ-ENDPOINT-TAB-REMOVAL)：路由集合断言与 not-found 视图测试
  验证旧路径不在路由表中，且未匹配路径渲染返回入口。

## 验收标准（Acceptance Criteria）

- Given 管理员直接打开 `/endpoints/{id}`，When 页面加载完成，Then 显示 Details tab。
- Given 管理员打开 `/endpoints/{id}?tab=unknown`，When 页面加载完成，Then 显示 Details tab。
- Given 管理员位于 `/endpoints/{id}?tab=settings`，When 通过侧栏切换到另一个 endpoint，
  Then 目标 URL 携带 `tab=settings` 且页面显示 Settings tab。
- Given 管理员位于任一 tab，When 查看 Panel，Then 只存在一个身份页头，Back 回到端点列表、
  Refresh 只刷新当前 tab 数据。
- Given 管理员打开 `?tab=details`，When 页面加载完成，Then 看到 Overview、Configuration
  与探针证据，且没有 Update endpoint 表单。
- Given 管理员打开 `?tab=settings`，When 页面加载完成，Then 只看到 Update endpoint、canary、
  Rotate shortId 与 Danger zone。
- Given 管理员停留在 Settings tab，When 观察网络请求，Then 不发起探针历史请求。
- Given 管理员打开已删除的 `/endpoints/{id}/probe`，When 页面渲染，
  Then 出现带返回端点列表入口的 not-found 视图，且不发生重定向。

## 非功能性验收 / 质量门槛（Quality Gates）

### Testing

- Unit tests: tab URL 恢复与回退、tab 延续、懒加载门控、页头唯一性、canary 与探针动作归属。
- Storybook: `EndpointProbePages.stories.tsx`、`EndpointDetailsPage.stories.tsx` 覆盖两个 tab
  的初始入口与 play 断言。
- E2E: 端点列表进入 Panel 后的 tab 切换回归（`web/tests/e2e/`）。

### Quality checks

- `cd web && bun run lint`
- `cd web && bun run typecheck`
- `cd web && bun run test`
- `bunx --no-install dprint check docs/specs/endpoint-detail-tabs docs/specs/README.md`

## Visual Evidence

<!-- Optional: normative owner-facing assets only. -->

- ![Endpoint basics before: two near-empty cards](assets/endpoint-basics-before.png)
- ![Endpoint basics after: one aligned spec sheet (desktop)](assets/endpoint-basics-desktop.png)
- ![Endpoint basics after: one aligned spec sheet (mobile)](assets/endpoint-basics-mobile.png)

## 风险 / 开放问题 / 假设（Risks, Open Questions, Assumptions）

- 风险：旧书签与旧 PWA 会话直达 `/endpoints/{id}/probe` 会落到 not-found；
  本主题以明确的 not-found 入口兜底，而不复活旧路由。
- 风险：集群探针触发入口位于 `Details` tab 并与历史同处，会改变既有管理动作的位置，
  需要同步 ops 文档叙述。
- 假设：`ModuleTabsLayout` 继续作为 Panel Tab 的唯一实现，移动端降级为选择器。

## 参考（References）

- `docs/specs/node-service-observability/SPEC.md`（节点详情 tab 的同族契约）
- `docs/specs/resource-navigation-row/SPEC.md`（资源导航父行交互）
- `GLOSSARY.md`（Panel、Endpoint Panel、Panel Tab、Endpoint Probe、Endpoint Canary Probe）
- `./IMPLEMENTATION.md`
- `./HISTORY.md`
