# 指标发布（Metrics Publication）

> 本主题把每个节点已有的 Resource Sample 以 Prometheus 文本格式发布，并让集群自身充当 scrape
> 目标发现。实现覆盖见 `./IMPLEMENTATION.md`，主题演进见 `./HISTORY.md`。

## 背景 / 问题陈述

XP 已经有有界的 Resource Sample 和语义 Rollup，但只能通过 `/api/admin` 管理面以 JSON 快照
形式被 Web 读取。外部采集器没有任何机器可用的入口：管理面凭据是集群 root 级别且没有只读
scope，而 Prometheus 需要的是一份可授权、可撤销、可发现目标的只读出口。

集群同时是动态的：节点加入、重入、被驱逐。任何写在采集器一侧的目标清单都会与 Raft 成员
事实漂移，因此目标发现必须由集群自己发布，而不是由运维维护。

## 目标 / 非目标

### Goals

- 以 Prometheus text exposition 0.0.4 发布本节点当前 Resource Sample 的固定指标族。
- 在 `/api/metrics`、`/api/metrics/endpoints` 和 `/api/metrics/monitors` 发布保留的可观测性历史
  观测指标族；指标族、标签与质量语义由 `docs/specs/prometheus-history/SPEC.md` 定义。
- 由集群的 DesiredState 节点记录与能力上报发布 scrape 目标目录，供 `http_sd_configs` 消费。
- 提供独立于 admin token 的只读、可撤销、集群绑定的 scrape 凭据。
- 让 systemd、OpenRC 与官方单镜像容器三种形态暴露相同端点、错误码与同名同义的指标族；实际
  出现的族取决于该节点的 measurement 可读性，族集合因此可以不同。

### Non-goals

- 不成为 TSDB：不向采集器提供历史区间查询、回填或长期留存；历史查询由 XP 的 Prometheus BFF
  访问外部 Prometheus 完成。
- 不接受任意 label、任意进程选择、任意 PromQL 式查询或脚本执行。
- 不新增常驻进程、不新增 XP 控制的 root 采集器、不以 `remote_write` 为主路径。
- 不暴露用户、membership 或 IP 级 live 序列；历史 Endpoint Probe / Service Monitor 的有界
  `endpoint_id` / `monitor_id` 标签按 prometheus-history SPEC。
- 不改变 Resource Monitoring 的采样、Rollup、告警与 Phase 1 History Repository 本地实现。

## 范围（Scope）

### In scope

- `GET /api/metrics`：本节点当前 Resource Sample 与节点级历史/状态指标渲染。
- `GET /api/metrics/endpoints`：Endpoint Probe 最新观测渲染。
- `GET /api/metrics/monitors`：Service Monitor 最新观测与 capture gap expected slots 渲染。
- `GET /api/metrics/targets`：集群 scrape 目标目录（HTTP SD）。
- 只读 scrape 凭据的校验、摘要缓存与撤销。
- `admin.metrics-scrape-v1` 与 `admin.metrics-scrape-history-v1` 能力上报与 SD 过滤。
- 文档资产：接入说明、可复制的 `prometheus.yml` 片段、一个 dashboard JSON。

### Out of scope

- 配额周期用量、封禁与数据面强制状态（不进入本主题指标）。
- 多集群共用一个采集器的聚合入口。
- Grafana datasource 模板、provisioning 自动化、告警规则仓库化。
- 容器节点缺少已注册 `api_base_url` 时的兜底采集入口。
- 旧 History Repository 历史迁移到 Prometheus；迁移、Phase 2 删除与旧历史边界由 ADR 0054 与
  prometheus-history SPEC 负责。
- 用户、membership、IP 级 live 序列的导出。

## Related ADRs

- [ADR 0046](../../adr/0046-bounded-metrics-publication.md)
- [ADR 0009](../../adr/0009-bounded-resource-monitoring-history.md)

## 需求（Requirements）

### MUST

- REQ-MET-RENDER: `GET /api/metrics` 必须以 `text/plain; version=0.0.4` 返回本节点当前
  Resource Sample 的固定指标族以及节点级历史/状态指标族。基础 Resource Sample 渲染只读取
  进程内快照；Phase 1 历史指标可读取进程内有界 replay state 与仍保留的本地历史只读缓存。
  渲染不得触发新的采样、Rollup 写入、History 投递、History Repository/Mesh 请求或长期历史写入。
- REQ-MET-TARGETS: `GET /api/metrics/targets` 必须以 HTTP SD 文档返回集群 scrape 目标。每个
  可抓节点按其能力输出一个或多个对象：基础对象指向 `/api/metrics`；报告
  `admin.metrics-scrape-history-v1` 的节点另输出 `/api/metrics/endpoints` 与
  `/api/metrics/monitors`。每个对象标签携带该节点身份、`__scheme__`、`__metrics_path__` 与
  保留的 `metrics_path`。
- REQ-MET-AUTH: 所有 scrape 端点只接受 scrape 凭据。admin token、登录 JWT 与内部签名一律不接受。
  未配置 scrape 凭据哈希时所有 scrape 端点都返回 404，不回退到 admin 认证。
  只有本 build 能校验的 argon2id PHC 才算已配置：算法为 argon2id，`m<=4096`、`t<=3`、`p=1`，
  `v=19` 或缺省（`v=16` 也接受），salt 与 digest 长度满足校验。其它取值按未配置处理：启动时
  warn，所有 scrape 端点 404，节点撤回 `admin.metrics-scrape-v1` 并从 scrape 目标目录消失。
  与 `XP_ADMIN_TOKEN_HASH` 逐字相同的哈希不算已配置：节点启动时 warn 并按未配置发布（404）。
  无论提交的是该哈希还是 admin 明文，`xp-ops metrics-token set` 都拒绝写入：argon2id 每次
  加盐，重新哈希同一明文得到的字符串不同，所以只有比对明文才能拦住这条路径。采集器因此不会
  拿到同时能开管理 API 的凭据。
- REQ-MET-AUTH-COST: 凭据校验成功后以 `SHA-256(token)` 摘要缓存，TTL 固定 60 秒、容量固定
  4 条；校验繁忙时返回 503 `metrics_auth_busy`，不得降级为放行。
  该缓存只存在于进程内，用于避免重复 Argon2 开销；凭据哈希在启动时读取，因此轮换需要重启节点，
  重启后旧凭据立即失效。
- REQ-MET-ADVERTISE: 只有同时具备 DesiredState Node 记录、合法注册 `api_base_url` 与
  `admin.metrics-scrape-v1` 能力的节点可以被广告基础 `/api/metrics` 目标；报告
  `admin.metrics-scrape-history-v1` 的节点额外广告 `/api/metrics/endpoints` 与
  `/api/metrics/monitors`。目标目录不做活体探测。
- REQ-MET-ADDRESS: 目标地址由 `api_base_url` 的 origin 推导：host 与 port 原样保留，origin 省略
  端口时使用 443。协议与路径以
  `__scheme__`、`__metrics_path__` 标签表达，并附加保留的 `metrics_path` 标签区分同一地址的
  多条抓取路径。同一节点 origin 被多个节点声明时整批丢弃这些节点的目标，不做静默合并；
  同一节点的多个路径不视为重复地址。
- REQ-MET-LABELS: 序列标签限定为有界集合：基础族使用 `version`、`role`、`mount`、`state`、
  `metric`；历史/状态族按 prometheus-history SPEC 使用 `metric`、`stat`、`capability`、
  `mount`、`component`、`status`、`kind`、`scope`、`severity`、`source`、`mode`、
  `resolution`、`class`、`stream`、`result`，以及仅在对应路径上的 `endpoint_id` /
  `monitor_id`。`cluster`、`node`、`node_name` 与 `metrics_path` 只作为 scrape target 标签附加，
  不进入序列。
  用户、membership、IP 标识既不得成为序列标签，也不得成为 target 标签。
- REQ-MET-ABSENCE: 不可读的 measurement 不得发布为 0；必须省略该序列，并由对应 capability
  序列表达其可读性。
- REQ-MET-QUALITY: 基础 Resource Sample 必须发布采样时间戳与 capture suspension 状态，使采集器
  能区分“值为 0”与“没有样本”。有快照时必须发布采样时间戳；尚无快照时省略该序列而不是合成
  时间戳，capture suspension 状态始终发布。历史流质量指标（capability/source state、
  expected/captured、capture gap 与 replay overflow）按 prometheus-history SPEC 发布。
- REQ-MET-NO-HISTORY: 不得提供历史查询、回放、回填或 TSDB 接口；本主题只发布 Prometheus pull
  指标，历史观测指标族按 prometheus-history SPEC 定义。
- REQ-MET-STATE: 本主题不写入 Raft。凭据哈希、校验缓存与目标目录都是节点本地运行态。
- REQ-MET-DEPLOY: systemd、OpenRC 与官方单镜像容器节点必须暴露相同端点、错误码和同名同义的
  指标族；实际出现的族取决于该节点的 measurement 可读性，族集合因此可以不同。
- REQ-MET-CORS: 所有 scrape 端点不得返回浏览器 CORS 头，也不得进入 PWA 静态资源或 Service Worker
  缓存。

### SHOULD

- REQ-MET-DETERMINISTIC: 渲染输出按固定指标族顺序与固定标签顺序产生，便于 diff 与测试。
- REQ-MET-NO-STORE: 目标目录响应必须带 `Cache-Control: no-store`，避免中间层缓存集群拓扑。

### COULD

- None

## 功能与行为规格（Functional/Behavior Spec）

### Core flows

- 采集器每 60 秒拉取任一节点的目标目录，得到当前全部可抓节点及其标签，然后按标签逐个抓取
  各自 `__metrics_path__`。
- 节点加入或重入后，其目标在下一次目标目录拉取后出现；节点被驱逐后，其目标消失，采集器按
  自身规则判定序列 stale。
- 采集器读取当前与有界历史观测 gauge；趋势、`rate`、聚合与留存全部由采集器/Prometheus 完成，
  XP 不提供历史查询。
- 运维轮换凭据时逐节点替换哈希并重启，最后更新采集器凭据；先改采集器会反向留出同样的窗口，
  即尚未重启的节点拒绝新明文。摘要缓存不跨进程，重启后旧凭据立即失效；未重启的节点继续接受
  旧凭据。

### Edge cases / errors

- 未配置凭据哈希：所有 scrape 端点 404，目标目录不出现该节点。
- 凭据错误或缺失：401；与未配置区分，便于定位配置漂移。
- 校验缓存繁忙：503 `metrics_auth_busy`，采集器本轮抓取失败，不影响 XP 其他功能。
- 快照尚未产生（节点刚启动）：只发布 `xp_metrics_info` 与 `xp_metrics_capture_suspended`，
  不发布零值序列。
- 两个节点注册了同一 `api_base_url` origin：该 origin 的整批目标被丢弃，并在节点日志记录原因。
- 节点能力串未上报（滚动升级中）：该节点不进目标目录，不产生 `up=0` 噪音。
- `resource_domain` 为 `cgroup` 的容器节点：族名与语义相同，measurement 覆盖不同，不可读的
  族整条省略而不是以 0 出现。

## 接口契约（Interfaces & Contracts）

### 接口清单（Inventory）

| 接口（Name）            | 类型（Kind）  | 变更（Change） | 契约文档（Contract Doc） |
| ----------------------- | ------------- | -------------- | ------------------------ |
| Metrics scrape endpoint | HTTP API      | New            | ./contracts/api.md       |
| Scrape target directory | HTTP API      | New            | ./contracts/api.md       |
| Scrape credential       | Configuration | New            | ./contracts/api.md       |
| Publication capability  | Capability    | New            | ./contracts/api.md       |

所有条目 scope 为 internal，owner 为 backend。消费方分别是 `prometheus`（前两项）与
`xp`/`xp-ops`（后两项）；能力串为 `admin.metrics-scrape-v1`。

### 契约文档（按 Kind 拆分）

- [contracts/api.md](./contracts/api.md)

## 验收标准（Acceptance Criteria）

- Given 节点已配置 scrape 凭据哈希，When 用该凭据请求 `/api/metrics`，Then 返回 200 与至少
  `xp_metrics_info`、`xp_metrics_capture_suspended`，且响应中没有任何用户或 IP 标签。
- Given 某 role 或 mount 的 measurement 不可读，When 请求 `/api/metrics`，Then 该 role 或
  mount 没有值样本行；`# TYPE` 行只在同族所有序列都不可读时缺席，其名称只作为 capability
  序列的 `metric` 标签取值以 0 出现。
- Given 某 measurement 可读且值为 0，When 请求 `/api/metrics`，Then 该序列以 0 出现，与
  不可读情形可区分。
- Given 集群包含两台可抓节点，When 请求 `/api/metrics/targets`，Then 返回两个对象，地址为
  `<host>:<port>`（origin 省略端口时为 443）且带 `__scheme__=https`、
  `__metrics_path__=/api/metrics`、`metrics_path=/api/metrics`。
- Given 某节点报告 `admin.metrics-scrape-history-v1`，When 请求 `/api/metrics/targets`，Then
  该节点额外返回 `/api/metrics/endpoints` 与 `/api/metrics/monitors` 两个对象，各带对应
  `metrics_path`。
- Given 某节点注册的 `api_base_url` 带非 443 端口，When 请求 `/api/metrics/targets`，Then 该
  节点地址沿用注册端口。
- Given 某节点未上报 `admin.metrics-scrape-v1`，When 请求 `/api/metrics/targets`，Then 该
  节点不出现在结果中。
- Given 未配置 scrape 凭据哈希，When 请求任一端点，Then 返回 404。
- Given 使用 admin token 请求任一 scrape 端点，When 令牌有效，Then 仍返回 401。
- Given 两个节点注册了相同 `api_base_url` origin，When 请求目标目录，Then 该 origin 不出现在结果中。
- Given 官方单镜像容器节点、systemd 节点或 OpenRC 节点，When 采集器抓取其指标，Then 端点可达，
  共同族的 HELP/TYPE 文本与标签形状一致，且响应体不超过冻结上界；不比较族数量。

## Verification

covers: REQ-MET-RENDER, REQ-MET-TARGETS, REQ-MET-AUTH, REQ-MET-AUTH-COST, REQ-MET-ADVERTISE,
REQ-MET-ADDRESS, REQ-MET-LABELS, REQ-MET-ABSENCE, REQ-MET-QUALITY, REQ-MET-DEPLOY,
REQ-MET-NO-HISTORY, REQ-MET-STATE, REQ-MET-CORS, REQ-MET-DETERMINISTIC, REQ-MET-NO-STORE

- VER-MET-RENDER (REQ-MET-RENDER): 单元测试以固定快照渲染，逐项断言契约冻结的族顺序、
  `# TYPE` 唯一、序列数上限，以及人为超长 mount 输入下（当前采集器只产生 `root` / `data`
  token，不会触发）截断后的 body 规模上限。
- VER-MET-ABSENCE (REQ-MET-ABSENCE, REQ-MET-QUALITY): 单元测试覆盖 unsupported measurement、
  partial capability 与无快照三种输入，断言省略而非零值，并断言时间戳序列。
- VER-MET-AUTH (REQ-MET-AUTH, REQ-MET-AUTH-COST): 路由测试覆盖未配置 404、错误凭据 401、
  admin token 401、凭据配置后 200 与能力撤回；ops 测试断言 `metrics-token set` 拒绝与
  `XP_ADMIN_TOKEN_HASH` 逐字相同的哈希、用 `--token` 提交的 admin 明文都不写入文件；单元测试
  固定摘要缓存命中直接放行，以及验证门占满时返回 `Busy` 而不放行。
- VER-MET-TARGETS (REQ-MET-TARGETS, REQ-MET-ADVERTISE, REQ-MET-ADDRESS): 目标目录测试覆盖
  能力过滤、地址推导（含 IPv6 方括号与省略端口时的 443）、非 HTTPS 与空 origin 不被广告、
  重复 origin 整批丢弃，以及 `admin.metrics-scrape-history-v1` 节点的三条路径与 `metrics_path`
  标签。
- VER-MET-DEPLOY (REQ-MET-DEPLOY): CI 常驻门禁。容器形态在 `docker-smoke` 应用里用官方镜像
  启动后断言；systemd 形态在 `rust` 作业里以 transient 服务单元与
  `EnvironmentFile=-/etc/xp/xp.env` 启动同一二进制；OpenRC 形态在 `debian:trixie` 容器里
  以 `supervise-daemon` 启动 `docs/ops/openrc/xp-wrapper`。三者共跑
  `.github/scripts/metrics_endpoint_gate.sh`：带 scrape 凭据 200 且含 `xp_metrics_info`、
  `xp_metrics_capture_suspended`、资源族；admin token 与匿名请求 401；无浏览器 CORS；
  `Cache-Control: no-store`；响应体 ≤ 46592 字节；目标目录为 JSON 数组。
  128 MiB/no-swap `resource-evidence` 门禁以该 commit 的 SHA 运行并要求通过。
- VER-MET-EXPOSITION (REQ-MET-DETERMINISTIC, REQ-MET-NO-STORE, REQ-MET-CORS,
  REQ-MET-LABELS): 单元测试断言基础族固定顺序、`# TYPE` 唯一，以及每条序列的标签名都落在有界
  集合内；历史族标签由 prometheus-history 导出器测试覆盖。路由测试断言所有 scrape 端点无
  CORS 头，并断言 `Cache-Control: no-store`。
- VER-MET-BOUNDARY (REQ-MET-NO-HISTORY, REQ-MET-STATE): `families_are_ordered_and_declared_once`
  以相等而非子集比较基础渲染器声明序列，任何新增或重排都会失败；历史族由 prometheus-history
  测试覆盖。`scrape_targets` 只接收 `&[Node]`、能力闭包与 cluster id，没有 Store、Raft 或历史
  句柄参数，因此目标目录是纯函数式的节点本地派生结果。

## 实现前置条件（Definition of Ready / Preconditions）

- 指标名称、类型与标签集合已按 `./contracts/api.md` 冻结。
- 能力串 `admin.metrics-scrape-v1` 已冻结。
- 集群级 scrape secret 的分发与轮换流程已确认。
- `xp-ops` 设置/轮换命令的形态已确认。

## 非功能性验收 / 质量门槛（Quality Gates）

### Testing

- Unit tests: 渲染顺序与转义、缺测省略、capability 映射、SD 过滤与地址推导、凭据缓存状态机。
- Integration tests: 三种部署形态的端点可达性与错误码由上述 CI 门禁执行，见 M4。
- Resource: 渲染缓冲以 4 KiB 初始容量构建，只随响应体增长，响应体受契约冻结的 13.5 KiB
  （13824 字节，追加状态卡片指标后总响应为 46592 字节）上界约束，该上界由形态门禁在真实响应上断言。每次抓取 clone 当前快照一次，
  其规模受 runtimes 与 filesystems 的结构性上界约束，不随历史或留存增长。128 MiB/no-swap
  门禁运行的是包含本模块的同一二进制，但抓取负载尚未纳入其工作负载集。

### UI / Storybook

- None：本主题不改变任何 UI 表面。

### Quality checks

- Backend: `cargo fmt` / `cargo clippy -- -D warnings` / `cargo test`
- Docs: `bunx --no-install dprint fmt` / `bun run check:style-budget`

## 文档更新（Docs to Update）

- `docs/ops/README.md`: 采集器接入与凭据轮换流程。
- `docs/ops/env/xp.env.example`: `XP_METRICS_SCRAPE_TOKEN_HASH`。
- `docs/desgin/api.md`: scrape 端点与目标目录的契约摘要。
- `GLOSSARY.md`: Metrics Publication 术语。
- `docs/specs/README.md`: 主题目录条目。

## Visual Evidence

- source_type: ui_demo
  story_id_or_title: Grafana / XP · Node resources
  state: 1500x1100, single node behind TLS, dark theme
  evidence_note: Confirms the bundled dashboard renders all eight panels from the published
  Resource Sample, that both template variables populate from delivered `cluster` / `node`
  scrape labels, and that an imported dashboard reports no missing data source. The capture
  predates the ninth panel, `Unreadable measurements`, which queries the capability families.
  image:
  ![Grafana XP node resources dashboard](./assets/grafana-dashboard-demo.png)

## 风险 / 开放问题 / 假设（Risks, Open Questions, Assumptions）

- 风险：单一集群级 secret 使任一节点的环境泄露即可读全集群指标；已由 ADR 0046 记录，缓解是
  只读、有界、且不含用户或 IP 数据。
- 风险：凭据轮换需要逐节点重启；未重启的节点继续接受旧凭据，且目标目录同样需要该节点重启后
  才反映新的哈希。
- 风险：两个节点注册相同 `api_base_url` 时该地址整批不可抓；需要运维修正注册信息。
- 假设：节点已注册公网 HTTPS `api_base_url`；没有公网入口的节点本主题不提供兜底路径。
- 需要决策的问题：None

## 参考（References）

- `docs/specs/resource-monitoring/SPEC.md`
- `docs/specs/node-service-observability/SPEC.md`
- `docs/adr/0046-bounded-metrics-publication.md`
