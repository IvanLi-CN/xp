# 节点服务可观测升级

## Related ADRs

None

## Context and Scope

本主题也定义 Node details 的 tab URL 与节点间导航行为。节点详情 tab 是当前页面状态，
通过合法 `tab` 查询参数恢复；左侧节点列表在节点详情之间切换时沿用该状态。
未从节点详情切换、缺失参数或非法参数继续使用 Service runtime 默认页。

## Requirements

- REQ-NODE-TAB-URL: Node details 必须将当前合法 tab 写入 URL，并在刷新或直接打开时
  恢复；缺失或非法 tab 必须回退到 Service runtime。
- REQ-NODE-TAB-CONTINUITY: 从一个 Node details 页面通过左侧节点列表切换到另一节点时，
  目标链接必须携带当前合法 tab；其他资源导航不得携带该参数。
- REQ-NODE-TAB-ORDER: Node details 的 tab 顺序必须固定为 Service runtime、Resources、
  Node metadata、Traffic、IP usage、TCP connections、Node settings，桌面和移动端一致。
- REQ-INGRESS-ENABLEMENT: 运行态必须按节点实际启用的组件判定异常。节点选择的
  ingress runtime 之外的另一实现不得报告 `down` 或计入节点摘要；xp-proxy 节点上的
  Xray 组件必须以 `disabled` 出现，xray 节点不为未选中的 xp-proxy 创建组件记录。
  当前 ingress runtime 的状态必须独立上报，包含最近的探测时间和错误。
- REQ-INGRESS-COMPAT: `ingress_runtime` 是 additive 字段；旧 Web 只读取既有
  `components` 时必须继续得到合法响应，不得因新增 ingress 字段或 xp-proxy 状态解析失败。

## 背景 / 问题陈述

- 当前 Web 仅能看到节点静态元数据，缺少 `xp/xray/cloudflared` 运行态与近期趋势。
- 已有 `xray` 探活与自动重启机制，但关键事件仅在日志中，无法在管理界面集中查看。
- 运维需要在节点列表快速识别异常，并在详情页查看组件状态与关键事件时间线。
- 节点详情的 metadata 页此前只展示静态字段，无法确认节点当前出口 IP、Geo 归类与订阅地区映射，也没有手动刷新探测入口。

## 目标 / 非目标

### Goals

- 在节点列表展示每个节点的服务状态摘要与 7 天状态指示器（30 分钟粒度）。
- 在节点详情展示实际启用的 ingress runtime、`xp/cloudflared/ddns` 组件状态、最近关键事件，并支持 SSE 实时更新。
- 在后端新增节点运行态聚合 API（含跨节点拉取、`partial/unreachable_nodes` 语义）。
- 为 cloudflared 增加监控与可选自动重启能力，并接入事件记录。
- 将运行态历史与事件持久化到本地 `${XP_DATA_DIR}/service_runtime.json`（不进 Raft）。
- 在节点详情 metadata 页展示主动探测得到的出口 IP / Geo / `subscription_region` / stale 状态，并提供单节点手动刷新入口。

### Non-goals

- 不在 XP 内建、托管或代为部署外部监控系统，也不向其导出本主题的运行态历史；唯一例外是
  `metrics-publication` 主题定义的有界只读 Resource Sample 抓取出口，它发布有界的资源测量、
  可读性、固定本地历史缓冲指标（2 个 counter、5 个 gauge）与目标目录，不发布本主题的运行态可用性。
- 不把运行态历史写入 Raft。
- 不改动 Endpoint/User/Grant 业务模型。

## 范围（Scope）

### In scope

- Backend: 运行态采集、持久化、聚合 API、SSE 转发、internal local API。
- Web: `NodesPage` 摘要列与趋势条、`NodeDetailsPage` 组件卡片 + 事件流、metadata 页 egress probe 摘要/刷新。
- Ops: `xp-ops` 写入 cloudflared 重启最小权限（polkit/doas）与 env 模板。
- Docs: API/ops/workflows/env 文档同步。

### Out of scope

- UI 移动端专门改版。
- 外部告警渠道（邮件/Webhook/IM）联动。

## 需求（Requirements）

### MUST

- 新增 `GET /api/admin/nodes/runtime` 返回节点运行态摘要列表。
- 新增 `GET /api/admin/nodes/{node_id}/runtime` 返回节点详情运行态（含最近事件）。
- 新增 `GET /api/admin/nodes/{node_id}/runtime/events` SSE，事件至少包含 `hello/snapshot/event/node_error/lagged`。
- 新增 internal API：
  - `GET /api/admin/_internal/nodes/runtime/local`
  - `GET /api/admin/_internal/nodes/runtime/local/events`
- `GET /api/admin/nodes` 与 `GET /api/admin/nodes/{node_id}` 必须返回可选 `egress_probe` 摘要，包含 `public_ip / geo / subscription_region / checked_at / last_success_at / stale / error_summary`。
- 新增刷新接口：
  - `POST /api/admin/nodes/{node_id}/egress-probe/refresh`
  - `GET /api/admin/_internal/nodes/egress-probe/local`
  - `POST /api/admin/_internal/nodes/egress-probe/local/refresh`
- 组件状态必须支持枚举：`disabled/up/down/unknown`；节点摘要支持：`up/degraded/down/unknown`。
- DDNS 组件必须区分“地址族缺失”和“探测异常”：IPv4 可用但 IPv6 出口不可用的节点应维护 `A` 记录、删除或不创建 `AAAA`，且不得仅因 IPv6 地址族缺失把 DDNS 标记为 `degraded`。
- DDNS 本轮只要有一个地址族探测成功且对应 DNS 记录同步成功，状态为 `up`；另一地址族的探测或 DNS 异常仍须可见。
  `up` 不证明所有客户端可达，历史同步地址不能证明本轮成功。
  A 和 AAAA 独立协调，一方失败不得阻断另一方。
- 仅连续硬缺失达到配置阈值后可删除对应记录。
  探测目标缺少该地址族、超时、拒绝连接或查询失败均不证明节点缺失该地址族，须保留记录并中断该族连续缺失计数。
- 历史窗口固定 `7d/30min`（336 slots），事件保留 7 天，重启后可恢复。
- cloudflared 未启用时必须显示 `disabled`，且不触发重启请求。
- cloudflared 启用后，连续失败达到阈值时触发重启并记录事件。

### SHOULD

- 事件应包含状态变更与重启请求结果（成功/失败）。
- 远端节点不可达时列表应返回 `partial=true` 且填充 `unreachable_nodes`。

### COULD

- None

## 功能与行为规格（Functional/Behavior Spec）

### Core flows

- 管理员进入节点列表：前端并行拉取静态节点信息 + 运行态摘要，渲染摘要与趋势条。
- 管理员进入节点详情：拉取运行态详情并建立 SSE 流，实时更新组件状态与事件列表。
- 管理员切到节点详情 metadata 页：读取节点静态字段与最新 `egress_probe` 摘要；需要时点击刷新按钮触发单节点立即重探。
- 管理员在节点详情切换任一 tab 时，当前 tab 标识必须写入该节点详情 URL；刷新或直接打开
  相同 URL 时恢复该 tab，缺失或非法 tab 回退到 Service runtime。通过节点详情左侧列表切换
  到另一节点时，若当前 URL 带有合法 tab，目标节点必须保留该 tab；从其他页面进入节点详情且
  未携带 tab 时仍使用 Service runtime 默认页。标签顺序固定为 Service runtime、Resources、
  Node metadata、Traffic、IP usage、TCP connections、Node settings。
- leader 节点调用 runtime 聚合接口时，使用 internal signature 并发请求其他节点 local runtime。

### Edge cases / errors

- 远端节点超时/证书错误：汇总结果降级为 `partial`，本地与可达节点仍返回。
- SSE 远端断流：发送 `node_error`；前端展示连接错误并保留最后快照。
- cloudflared 配置为 `none`：组件状态固定 `disabled`。
- DDNS IPv6 探测遇到本机无 IPv6 route、地址族不支持、无法绑定本地地址等硬缺失证据时，按该地址族缺失处理；timeout、HTTP 错误、连接拒绝等瞬时或上游异常仍按探测异常处理，避免误删 DNS 记录。

## 接口契约（Interfaces & Contracts）

### 接口清单（Inventory）

| 接口（Name）               | 类型（Kind） | 范围（Scope） | 变更（Change） | 契约文档（Contract Doc）    | 负责人（Owner） | 使用方（Consumers） | 备注（Notes）                          |
| -------------------------- | ------------ | ------------- | -------------- | --------------------------- | --------------- | ------------------- | -------------------------------------- |
| Node runtime admin APIs    | HTTP API     | internal      | New            | ./contracts/http-apis.md    | backend         | web                 | 列表/详情/SSE                          |
| Node runtime internal APIs | HTTP API     | internal      | New            | ./contracts/http-apis.md    | backend         | backend             | local 汇总转发                         |
| Node egress probe APIs     | HTTP API     | internal      | Changed        | ./contracts/http-apis.md    | backend         | web/backend         | metadata 摘要 + 手动刷新               |
| Cloudflare DDNS runtime    | Runtime      | internal      | Changed        | ./contracts/file-formats.md | backend         | web/backend         | `A` / `AAAA` 地址族探测与组件健康状态  |
| cloudflared runtime config | CLI          | internal      | Modify         | ./contracts/cli.md          | ops             | xp/xp-ops           | 新增 `XP_CLOUDFLARED_*`                |
| service_runtime.json       | File format  | internal      | New            | ./contracts/file-formats.md | backend         | backend             | 本地持久化                             |
| runtime SSE events         | Events       | internal      | New            | ./contracts/events.md       | backend         | web                 | hello/snapshot/event/node_error/lagged |

### 契约文档（按 Kind 拆分）

- [contracts/README.md](./contracts/README.md)
- [contracts/http-apis.md](./contracts/http-apis.md)
- [contracts/events.md](./contracts/events.md)
- [contracts/cli.md](./contracts/cli.md)
- [contracts/file-formats.md](./contracts/file-formats.md)

## 验收标准（Acceptance Criteria）

- Given 集群包含本地+远端节点，When 打开节点列表，Then 每个节点都显示 `summary` 与 7 天状态指示器。
- Given 打开节点详情，When 组件状态变化，Then 页面通过 SSE 自动更新组件卡片和事件列表。
- Given 打开节点详情 metadata 页，When 节点存在最近一次主动探测结果，Then 页面显示出口 IP、Geo、订阅地区与 stale 状态，并允许手动刷新。
- Given 当前节点详情 URL 带有合法 tab 参数，When 刷新或直接打开该 URL，Then 页面恢复对应 tab；缺失或非法 tab 时默认显示 Service runtime。
- Given 当前位于带有合法 tab 参数的节点详情，When 通过左侧节点列表切换到另一节点，
  Then 目标节点 URL 保留该 tab 且页面显示同一 tab；从非节点详情页面进入无 tab 的节点链接时，
  默认显示 Service runtime。
- Given cloudflared 未启用，When 打开详情，Then cloudflared 状态为 `disabled` 且无重启事件。
- Given cloudflared 已启用并故障，When 连续失败达到阈值，Then 记录重启请求与结果事件。
- Given 节点只有 IPv4 公网出口且无 IPv6 route，When DDNS IPv6 探测失败但 IPv4 探测成功，Then DDNS 不记录 `ddns ipv6 probe` 异常，DNS 仅保持 `A` 记录且节点运行态不因此降级。
- Given 本轮 A 同步成功且 IPv6 探测超时或 AAAA 查询失败，When 协调完成，Then 状态为 `up`、异常可见，既存 AAAA 不被删除且缺失计数清零。
- Given IPv6 连续硬缺失尚未达到 grace，When 中间出现未知结果，Then 后续硬缺失重新计数，不得累计跨越未知结果删除 AAAA。
- Given 两个地址族本轮均未完成同步，When 只有历史同步 IP，Then 状态不得为 `up`；重启后的历史状态也不能证明本轮成功。
- Given `xp` 进程重启，When 重新打开详情，Then 可看到重启前 7 天窗口内历史槽位与事件。
- Given 任一远端节点不可达，When 请求 `/api/admin/nodes/runtime`，Then 返回 `partial=true` 且 `unreachable_nodes` 包含该节点。

## Verification

covers: REQ-NODE-TAB-URL, REQ-NODE-TAB-CONTINUITY, REQ-NODE-TAB-ORDER

- VER-NODE-TAB-URL (REQ-NODE-TAB-URL): NodeDetailsPage 路由测试验证合法 tab 的刷新恢复，
  以及缺失和非法 tab 的 Service runtime 回退。
- VER-NODE-TAB-CONTINUITY (REQ-NODE-TAB-CONTINUITY): AppResourceNavigation 测试验证节点详情
  之间保留合法 tab，并验证非法 tab 与其他资源链接不会被携带。
- VER-NODE-TAB-ORDER (REQ-NODE-TAB-ORDER): NodeDetailsPage 测试验证默认选中的 Service runtime、
  固定 tab 顺序及桌面标签与移动选择器共享同一选项顺序。

## 实现前置条件（Definition of Ready / Preconditions）

- API 字段与状态枚举已冻结。
- 7 天历史窗口与事件保留策略已冻结。
- cloudflared “未启用=disabled” 语义已确认。

## 非功能性验收 / 质量门槛（Quality Gates）

### Testing

- Unit tests: runtime 状态机、持久化裁剪、事件生成、DDNS public IP probe 错误分类（含 Linux 与 BSD/macOS 地址不可绑定文案）。
- Integration tests: runtime 列表聚合、remote unreachable、SSE 代理。
- E2E tests: 节点列表与详情页基础交互回归。

### UI / Storybook (if applicable)

- Stories to add/update: `NodesPage`、`NodeDetailsPage` 相关故事与 mock。

### Quality checks

- Backend: `cargo fmt` / `cargo clippy -- -D warnings` / `cargo test`
- Web: `bun run lint` / `bun run typecheck` / `bun run test`

## 文档更新（Docs to Update）

- `docs/desgin/api.md`: runtime API 契约。
- `docs/desgin/workflows.md`: 节点服务状态观测流程。
- `docs/ops/README.md`: cloudflared 监控/自动重启配置说明。
- `docs/ops/env/xp.env.example`: `XP_CLOUDFLARED_*` 参数说明。

## Visual Evidence

- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Pages/NodeDetailsPage/MetadataEgressProbe`
  - evidence_note: `NodeDetailsPage` 的 metadata 页会展示节点主动探测得到的出口 IP、Geo 与订阅地区，并提供手动刷新按钮。
    ![Node details egress probe summary](./assets/node-details-egress-probe-story.png)

- source_type=storybook_canvas · target_program=mock-only · capture_scope=element
  - state: `Pages/NodeDetailsPage/ServiceRuntimeKeyEvents`
  - evidence_note: `Key events` 使用主题滚动区域承载多条有意义的运行时事件，
    滚动条与页面深色 UI 保持一致。
    ![runtime events scrollbar](./assets/node-details-runtime-events-scrollbar.png)
    ![scrolled](./assets/node-details-runtime-events-scrollbar-scrolled.png)

## 计划资产（Plan assets）

- Directory: `docs/specs/node-service-observability/assets/`
- In-plan references: None

## 资产晋升（Asset promotion）

None

## 方案概述（Approach, high-level）

- 在 `xp` 运行时新增节点运行态聚合模块，融合 `xray` 与 `cloudflared` 健康快照。
- 运行态以本地文件持久化，按固定时间窗裁剪，避免写入 Raft。
- 通过 internal signature 跨节点拉取 local runtime，实现 leader 视角聚合。

## 风险 / 开放问题 / 假设（Risks, Open Questions, Assumptions）

- 风险：跨发行版服务状态命令差异导致误判，需在测试机回归。
- 需要决策的问题：None
- 假设：`XP_CLOUDFLARED_RESTART_MODE=none` 代表 cloudflared 未启用。

## 参考（References）

- `docs/specs/openrc-low-memory-runtime-recovery/SPEC.md`
