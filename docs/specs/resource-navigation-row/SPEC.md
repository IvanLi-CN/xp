# 资源导航父行交互

> 本文是当前有效的主题合同；实现覆盖与当前状态见 [IMPLEMENTATION.md](./IMPLEMENTATION.md)，
> 主题生命周期与兼容性记录见 [HISTORY.md](./HISTORY.md)。

## Related ADRs

None

## Context and Scope

主侧栏 `ResourceNavigation` 的父行由“标签链接 + 展开/折叠按钮”组成。当前只有按钮承担
展开/折叠，标签点击永远导航，且展开状态在每次路径变化时按 `pathname.startsWith(href + "/")`
重置：停在 section 索引页（如 `/endpoints`）时该 section 反而是收起的，父行其余部分没有任何
点击语义。

本主题固定父行与按钮各自的职责，并把“当前页面所在的 section 默认展开”写成稳定契约，
使三个资源分类（Nodes、Endpoints、Users）行为一致。

- In scope：父行点击语义、展开/折叠按钮语义、当前路径所属 section 的默认展开与手动收起的存续、
  三个资源分类的一致性。
- Out of scope：子项列表的可视行数与滚动模型（`docs/specs/scroll-containers`）；子项的图标、
  标签与状态样式；资源数据的获取、缓存与错误展示；不带子项的非资源条目（Dashboard、Monitors 等）
  的既有导航行为；端点 Panel 内的 tab（`docs/specs/endpoint-detail-tabs`）。

## Terms and Interfaces

- **Resource Section**：主侧栏中带子项的条目，当前为 Nodes、Endpoints、Users。
- **Parent Row**：Resource Section 的标签及其所在行区域。
- **Disclosure Button**：父行内负责展开/折叠的按钮；对非当前 section 的点击会导航并展开该 section；
  已有 `aria-expanded` 与 `aria-controls`。
- Interface：`web/src/components/ResourceNavigation.tsx` 渲染父行与按钮；
  `web/src/components/AppResourceNavigation.tsx` 提供分组、子项与子链接。

## Goals and Non-goals

### Goals

- 父行只负责进入 section 并展开；按钮对当前 section 只切换展开，对其他 section 与父行同结果。
- 当前页面所在的 section 始终可见其子项，除非管理员明确收起。
- 三个资源分类语义一致，不产生“有的分类点一下会展开、有的只导航”的差异。

### Non-goals

- 不改变子项列表的十行视口、ScrollArea 使用方式与活动项定位。
- 不改变资源数据的请求时机（按展开或按路径激活）。
- 不为非资源条目引入展开语义或子项。

## Requirements

### REQ-NAV-ROW-CLICK

- 点击 Resource Section 的父行 MUST 导航到该 section 的索引页，并使该 section 展开。
- 该点击 MUST NOT 使该 section 收起：显式收起只能由 Disclosure Button 触发；
  路径变化后的重算见 REQ-NAV-ROW-ACTIVE-SECTION。
- Inputs：父行范围内的指针点击（标签、按钮之外的同行区域）。
- Outputs：目标 section 的索引页路由、该 section 展开。

### REQ-NAV-ROW-TOGGLE

- 点击**当前页所属** Resource Section 的 Disclosure Button MUST 只切换该 section 的展开状态：
  MUST NOT 导航。
- 点击**其他** Resource Section 的 Disclosure Button MUST 导航到该 section 的索引页并展开它，
  结果与父行点击一致；MUST NOT 只切换展开项而让侧栏与当前页面错位。
- 同一时刻 MUST 最多只有一个 Resource Section 展开。
- Inputs：按钮上的指针点击或键盘激活。
- Outputs：当前 section 的展开或收起，或目标 section 的索引页路由加展开，
  以及按钮的 `aria-expanded` 同步。

### REQ-NAV-ROW-ACTIVE-SECTION

- 当前路径属于某 Resource Section（等于其索引页，或以其索引页为前缀的子路径）时，
  该 section MUST 视为默认展开。
- 子链接可携带查询串（如 endpoint 的 `tab`）；比较 MUST 只使用路径部分，查询串 MUST NOT 影响
  默认展开与当前子项判定。
- 默认展开 MUST 同时按既有 `onResourceRequested` 机制请求该 section 的子项；
  直接进入索引路由时 MUST 获取子项数据，而不是渲染空的子项列表。
- 管理员手动收起后，在没有父行点击或按钮展开的情况下，该状态 MUST 保持到下一次路径变化。
- Inputs：当前 `pathname`、用户手动的展开状态。
- Outputs：默认展开、手动收起的存续与重置时机。

### REQ-NAV-ROW-SCOPE

- 以上语义 MUST 对 Nodes、Endpoints、Users 一致生效。
- 不带子项的条目 MUST 只导航，MUST NOT 渲染 Disclosure Button 或引入展开状态。

## Verification

covers: REQ-NAV-ROW-CLICK, REQ-NAV-ROW-TOGGLE, REQ-NAV-ROW-ACTIVE-SECTION, REQ-NAV-ROW-SCOPE

- VER-NAV-ROW-CLICK (REQ-NAV-ROW-CLICK)：`web/src/components/ResourceNavigation.test.tsx`
  验证在子路径点击父行后既导航到索引页、又保持该 section 展开。
- VER-NAV-ROW-TOGGLE (REQ-NAV-ROW-TOGGLE)：`web/src/components/ResourceNavigation.test.tsx`
  验证当前 section 的按钮只切换展开、不调用导航回调、互斥展开与 `aria-expanded` 同步；
  非当前 section 的按钮调用导航并在目标 section 展开。
- VER-NAV-ROW-ACTIVE-SECTION (REQ-NAV-ROW-ACTIVE-SECTION)：
  `web/src/components/ResourceNavigation.test.tsx` 验证索引页与子路径默认展开、
  带查询串的子链接仍被判定为当前项、默认展开触发子项请求、手动收起在同路径下保持、
  路径变化后重置。
- VER-NAV-ROW-SCOPE (REQ-NAV-ROW-SCOPE)：`web/src/components/ResourceNavigation.test.tsx`
  与 `web/src/components/AppResourceNavigation.test.tsx` 验证三个资源分类行为一致，
  且非资源条目只导航。

## 验收标准（Acceptance Criteria）

- Given 管理员位于 `/endpoints/{id}`，When 点击父行 `Endpoints`，
  Then 导航到 `/endpoints` 且 Endpoints section 展开。
- Given 管理员位于 `/endpoints` 且 Endpoints 已展开，When 点击 Disclosure Button，
  Then Endpoints 收起且不发生导航；再次点击后展开。
- Given 管理员位于 `/nodes`，When 点击 `Endpoints` 的展开图标，
  Then 导航到 `/endpoints` 且 `Endpoints` 展开、`Nodes` 收起。
- Given 管理员位于 `/endpoints` 并手动收起 Endpoints，When 不做其他展开操作，Then 该 section 保持收起。
- Given 管理员位于 `/nodes`，When 侧栏渲染完成，Then Nodes 展开、Endpoints 与 Users 收起。
- Given 管理员位于 `/endpoints` 且聚焦 `Endpoints` 的 Disclosure Button，
  When 按 Enter 或空格，Then 只切换展开状态，页面不发生导航。

## 非功能性验收 / 质量门槛（Quality Gates）

### Testing

- Unit tests: 父行点击、按钮切换、互斥展开、默认展开与手动收起存续、非资源条目行为。
- Storybook: `ResourceNavigation.stories.tsx` 与 `AppResourceNavigation` 相关故事确认展开态
  与活动态在 light/dark 下可辨识。
- E2E: 侧栏在索引路由请求并列出当前 section 的子项
  （`web/tests/e2e/sidebar-navigation.spec.ts`）；列表页直达回归（`web/tests/e2e/navigation.spec.ts`）。

### Quality checks

- `cd web && bun run lint`
- `cd web && bun run typecheck`
- `cd web && bun run test`
- `bunx --no-install dprint check docs/specs/resource-navigation-row docs/specs/README.md`

## Visual Evidence

<!-- Optional: normative owner-facing assets only. -->

- None

## 风险 / 开放问题 / 假设（Risks, Open Questions, Assumptions）

- 风险：父行点击不再收起 section，习惯“点标签收拢侧栏”的管理员需要改用按钮；
  按钮必须保持足够的可点与可聚焦尺寸。
- 风险：默认展开规则改变后，索引页首次渲染即展开子列表并触发子项数据请求，
  需要确认请求时机与既有按需加载策略一致。
- 假设：父行只承载“进入 section”与“展开”两个结果，不引入双击、长按或右键等第二语义。

## 参考（References）

- `web/src/components/ResourceNavigation.tsx`
- `web/src/components/AppResourceNavigation.tsx`
- `docs/specs/scroll-containers/SPEC.md`（子项列表的滚动模型）
- `./IMPLEMENTATION.md`
- `./HISTORY.md`
