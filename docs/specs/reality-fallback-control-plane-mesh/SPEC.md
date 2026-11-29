# Reality fallback 控制面 Mesh 与系统状态页

> 本文是当前有效规范。
> 实现状态见 `./IMPLEMENTATION.md`，设计缘由见 `./HISTORY.md`。

## Related ADRs

- [0014-xhttp-endpoint-direct-mesh](../../adr/0014-xhttp-endpoint-direct-mesh.md)
- [ADR 0015](../../adr/0015-directed-mesh-admission-and-peer-isolation.md)
- [ADR 0017](../../adr/0017-bounded-raft-snapshot-admission.md)
- [ADR 0036](../../adr/0036-direct-only-mesh-observation.md)

## Context and Scope

- 控制面此前只访问 peer 的公网 `api_base_url`。
- 内部 HMAC 没有覆盖 body、时间或身份。
- 失败后的跨路径重试可能让 mutation 重复执行。
- 管理界面缺少当前节点视角的 peer 链路诊断。
- 运维需要一个由 Raft 统一复制的集群级 Mesh 开关，以便在公网 HTTPS 仍可用时止损。

## 目标

- 从唯一 managed-default VLESS-REALITY endpoint 派生 HTTPS Mesh 路径。
- 功能请求先尝试 Mesh；路径不可用时再访问 peer 的公网地址。
- 声称测量 Direct Connectivity 的 probe 只走 Direct Mesh，不得回退到公网路径。
- 没有合格 Direct Mesh 的 peer 不参与周期直连 probe；Raft heartbeat 只要求 leader→followers，
  非 leader 的 peer 连接按需释放。
- Mesh 请求在共享读准入边界内并发执行；集群 gate 切换取得独占写屏障，等待已准入请求完成后才改变状态，避免关闭后的新请求越过公网-only 边界。
- 普通 state-machine apply 在 gate 已具备权威状态后只走原子 fast path；只有首次认证初始化和显式 Mesh 开关切换取得写屏障，不得让每条普通日志排队写锁。
- 用 internal-auth v2、稳定 request ID 和 durable dedupe 保护内部调用。
- 提供本地持久遥测、管理 API 与 `/system-status`。
- Direct Mesh 启用前必须通过 current voter 的全有向 `health-v2` 预检：有合格 managed
  endpoint 的目标必须走 Direct-only；无 endpoint 的 owner-approved private Docker voter
  必须走其注册的 `api_base_url`。预检失败不得写入 `mesh_enabled=true`。
- Direct validation、Public circuit、active route 和 endpoint 资格必须作为独立事实显示；
  5 分钟没有有效 Direct ACK、成员或 endpoint fingerprint 变化、或进程重启后，受影响 peer
  进入 `configured_unverified` 并暂走 Public。
- Direct health preflight 只有在签名响应 body 完整到达 EOF 后才能提交 `verified`；body error、
  cancellation、deadline 或 stream lease 到期必须把该 preflight 的验证状态写为
  `transport_failed`，不能保留更早的 `verified` 回执。失败更新绑定捕获的 membership revision 和
  operation ID，迟到的旧响应不得覆盖更新的验证结果。
- `PersistedState.mesh_enabled` 是集群级开关，默认开启；关闭时控制面只访问 peer 注册的
  公网 `api_base_url`，不改用私网或 Reverse Mesh。能力探测也使用同一签名的公网请求并保留
  predecessor 404 兼容；专用 Reverse health/link probe 在当前发布中固定停用，即使集群
  Mesh 开关开启也不会重新启用 Native Reverse。
- 已准入的 Mesh 响应必须把读 guard 绑定到完整 response body 生命周期；准入期间的成功遥测
  必须复用该 guard，不得再次获取同一写优先读写锁而阻塞 gate transition。body guard 受调用方
  绝对 deadline 约束，并在 EOF、body error、取消或 deadline 时释放；deadline timer 必须独立于
  下一次 body poll，调用方保留未消费的 response 也不能无限持有 guard。普通内部读的请求预算
  只约束 Mesh admission 与首字节，签名响应头验证完成后由固定 60 秒 body lease 接管；1 MiB 级
  admin 载荷在公网回落上需要 4–7 秒，若复用同一 deadline 会在 body 中途到期并被解码成
  `error decoding response body`。runtime-events 的长驻 SSE 继续用 3 秒 admission/首字节加
  固定 15 分钟 stream lease；lease 到期关闭当前 SSE，客户端按既有 SSE 重连语义重新建立请求。
  两个 lease 都不暴露为配置，不改变公开 API、wire protocol 或持久化格式。guard 释放后的遥测只做
  原子 epoch/gate 校验，不重新等待该锁，并在对应请求或 stream lease 预算内完成或取消。
  zero-length body 也必须等待实际 EOF；若底层 body 已确认 end-of-stream，则立即完成并释放
  guard，无需额外 poll。Content-Length 或 response headers 不能代替该确认；未知长度和非空
  body 同样覆盖完整 body 生命周期。
- 已认证 Raft snapshot 必须在调用 OpenRaft 前取得有界的 exclusive Mesh admission。准入先排空
  当前 gate/epoch reader，再建立独立 reservation；reservation 持续到真实 snapshot 安装任务终态，
  期间新 Mesh 请求和 Mesh-disabled 状态下的 re-enable preflight 均不得 dispatch；延迟 body completion
  及 telemetry callback 也不得取得新的 epoch reader。3 秒内无法排空时返回带 internal-auth
  acknowledgement 的 HTTP 503，使发送方得到可重试的 unreachable，而不是把 admission contention
  作为 state-machine storage error 交给 OpenRaft。客户端取消不能提前释放已准入 snapshot 的
  reservation；真实存储错误与 snapshot fail-closed marker 语义保持不变。
- 所有功能性 Mesh 调用复用进程级 HTTP/2 传输；每个有资格 Direct Mesh 的 peer 在活跃时最多一条
  稳态外部连接。没有 Direct Mesh 资格时，不得为了 public/direct probe 维持每 peer 常驻连接；
  leader Raft heartbeat 仍按协议保持到 follower 的连接。
- 在不持久化地址或端口的前提下，提供连接复用和异常 churn 的可观测证据。
- 对 auth epoch 跨界升级实施维护窗口 hard cut。

## 非目标

- 不实现 VLESS protocol overlay、L3 VPN、mTLS 或每节点身份体系。
- 不改变 join、bootstrap、浏览器管理入口或用户代理流量。
- 不提供以 Public Fallback 成功冒充 Direct Connectivity 的节点间指标。
- 不为没有 Direct Mesh 资格的 peer 维持周期全 peer probe。
- 不为响应 body 或 SSE event 单独增加 MAC。
- 不实现 nonce replay cache、强制选路、breaker reset 或自动修复。
- 不保证 50 个以上 peer 的性能。
- 不修改 Xray inbound、`connIdle`、Reality 端口或用户代理流量。
- 不为 Mesh pool、idle timeout、flow-control window 或 keepalive 暴露 operator 配置。
- 不提供节点本地环境变量覆盖集群 Mesh 开关。

## 范围

### In scope

- Raft RPC、leader forwarding、内部 fan-out、runtime events、alerts 与 probes。
- Reality fallback canary mux、request/ack HMAC、idempotency、breaker 与 telemetry。
- System Status 表格、SVG uptime strip、Storybook、mock-only `ui_demo` 与离线快照。
- systemd、OpenRC、single-image Docker 的 cutover guard 与回滚路径。

### Out of scope

- 对 operator supplied URL 发起探测。
- UI 强制选路、重置 breaker 或主动修复。
- 混合 auth v1/v2 的零停机滚动升级。

## Requirements

- **REQ-AUTH**: Mesh 必须验证签名与完整请求身份，保留 request ID 幂等合同；认证或协议错误
  不得触发跨路径重试。详细约束见本节与传输和幂等规则。
- **REQ-GATE**: authoritative gate 下普通 Raft apply 必须保持可推进；首次认证与显式开关
  切换保留 write barrier，准入与状态初始化必须受内部 deadline 约束。
- **REQ-BODY**: response guard 必须覆盖实际 body 生命周期；普通内部读使用十秒
  admission/首字节及独立六十秒 body lease，runtime-events SSE 使用三秒 admission/首字节及
  独立十五分钟 lease，终态必须释放 guard。
- **REQ-RESOURCE**: 共享传输、遥测与完成处理必须遵守本文既定的连接、内存和 CPU 上限。
- **REQ-OPS**: host-managed 与容器的升级必须遵守既有 auth epoch 维护与回滚合同。

### 必须满足

- Mesh URL 只能由唯一 managed-default VLESS/Reality endpoint 与有效 `access_host` 推导；
  Vision/TCP 标记为 `vision_tcp`，XHTTP 标记为 `xhttp_reality_fallback`。XHTTP Direct Mesh
  发送既有签名 HTTP/2 控制面流量，不复用用户 XHTTP session。
- 无端点、多个 endpoint、不可用的 `access_host` 或不支持控制面 Mesh 的 transport 时，功能请求
  使用 `Node.api_base_url`；Direct Connectivity Probe 对这类 peer 设置
  `direct_connectivity=not_applicable`，不得回退 public。已选择 Mesh 路径后，health ack 的认证
  或协议无效必须拒绝，不能降级到公网。
- owner-approved private Docker voter 可以合法无 endpoint；它仍参与完整 voter 预检，但只通过
  注册的 `api_base_url` 验证和承载控制面请求。该例外不允许跳过 voter，也不改变其他已有
  managed endpoint 的 Direct-only 认证和协议失败边界。
- `health-v2` 与 `mesh-v2` 使用同一个 v2 认证协议。
- canonical 覆盖版本、route、method、原始 URI、content metadata、body hash、
  cluster、sender、target、request ID 和 issued-at。
- 认证窗口为 `+/-120s`；不得引入 nonce header 或 nonce cache。
- request 与 acknowledgement key 经 HKDF-SHA256 做用途分离。
- key material 来自 parsed CA private-key DER 与 CA certificate fingerprint。
- 内部派生子密钥缓存最多保留八个成功结果，仅保存 exact private-key PEM、certificate PEM
  与 HKDF info 的 length-delimited SHA-256 identity 及 32-byte subkey，不保留原始 PEM 或失败。
  miss 的既有 DER/HKDF 计算在短锁外完成；任一输入变化必须 miss，锁失败使用原有 uncached
  计算。缓存不得跳过逐请求签名、身份、时间窗口、request ID 或 acknowledgement 校验。
- canary 顺序固定为 `/generate_204`、health、mesh、ordinary camouflage。
- Canary 转发只把认证后的原始 path/query 组合到固定 XP loopback origin；HTTP/2
  absolute-form URI 的 origin 不得进入 loopback URL，URL client 会规范化 path/query 时必须拒绝。
- 无效 reserved route 返回普通 `404`，不得把 body 交给 camouflage upstream。
- Mesh 只允许 `/raft/*` 与 `/api/admin/_internal/*`。
- 普通 `/api/admin/*` 始终要求管理员 Bearer token。
- 普通内部 body 上限为 1 MiB；Raft/snapshot 上限为 8 MiB。

### 直连观测与回退边界

- **REQ-DIRECT-PROBE**: 宣称测量 Direct Connectivity 的 probe MUST 只通过 Direct Mesh 发送，
  MUST NOT 使用 Public Fallback。无合格 Direct Mesh 资格（无 endpoint、歧义、不可用
  `access_host`、transport 不支持或 Mesh gate 关闭）时，`direct_connectivity` MUST 为
  `not_applicable`；有资格但 Direct 认证、协议或 transport 失败时为 `unavailable`；尚无样本时为
  `unknown`。这些值是独立于 peer quality enum 的 Direct probe outcome，不得记为 Mesh 成功，
  也不得更新 active path 或 `direct_validation`。`direct_validation` 属于显式
  enablement/admission validation；`direct_connectivity` 是当前 Direct health 的权威信号。
  手动 probe 的 `not_applicable_node_ids` MUST 列出未 dispatch 的 target；
  它们不得出现在 `accepted_node_ids`。
  Direct Mesh enablement 的显式有向预检不属于此 probe；它仍可按既有例外对无 endpoint 的
  owner-approved private Docker voter 使用其注册 `api_base_url`。
- **REQ-PUBLIC-PROBE**: Public Fallback probe MUST 独立于 Direct probe，只使用注册的 public
  `api_base_url`，固定 5 分钟一次，结果只记录 `public_fallback_health`
  （`available|unavailable|unknown`）；MUST NOT 写入 functional `fallback_success`、Direct
  Connectivity、Direct validation 或 active path。
- **REQ-PROBE-TOPO**: 没有合格 Direct Mesh 的 peer MUST NOT 参与 60 秒 Direct probe。
  非 leader 且目标没有合格 Direct Mesh 的 outbound peer 连接 MUST 在没有 functional 请求时按
  既有 idle timeout 释放；leader→followers 的 Raft heartbeat 保留；选举与 follower forwarding
  按需建连。
- **REQ-END-TO-END**: “Mesh 失败但 public 成功 = end-to-end 成功” MUST 只适用于 functional
  signed control-plane request；MUST NOT 用于任何 Direct Connectivity probe、direct availability
  bucket 或 `current_path`。
- **REQ-STATUS-SPLIT**: API 与 System Status MUST 分别呈现 Direct Connectivity 和 Public
  Fallback health，使用独立的 `direct_connectivity`
  （`verified|unavailable|not_applicable|unknown`）与 `public_fallback_health`
  （`available|unavailable|unknown`）字段；`direct_connectivity` 是当前 Direct health 的权威信号，
  `direct_validation` 仅为 admission 诊断且 MUST NOT 覆盖它；public fallback probe 成功 MUST NOT
  使 Direct 路径显示为 healthy，也 MUST NOT 覆盖 active path。
- **REQ-CONNECTION-BUDGET**: 无 Direct Mesh 资格时，稳态控制面连接 MUST 只包含 leader Raft
  outbound 和必要的 history source→repository；不得为 public probe 维持每 peer 常驻连接。

## 传输与幂等

- 进程启动时只构造一份 Mesh transport bundle，并注入 Raft、leader forwarding、node
  history、定时与手动 probes、runtime、alerts、quota、traffic、IP usage、TCP history、
  endpoint probes 和 SSE fan-out；请求 handler 不得读取证书或创建短生命周期 client。
- Mesh client 固定使用 HTTP/2 prior knowledge 与自适应 H2 flow-control window；后者仅在活动大流量时
  扩张，避免为每个 peer 常驻预留大快照缓冲。每个 origin 最多保留一条 idle connection，pool idle timeout
  固定为 120 秒，不发送 HTTP/2 PING。60 秒 Direct probe 只对合格 Direct Mesh peer 运行；
  没有 Direct Mesh 资格时不发送周期 peer probe，连接按既有 idle timeout 释放。
- 公网 direct 使用独立、长期共享的兼容 client；每 origin 最多保留一条 idle connection，
  idle timeout 为 90 秒，并保留 ALPN 到 HTTP/1.1 的自动回退。严格 HTTP/2 prior-knowledge
  policy 不得污染公网 direct。Mesh H2 协商或 transport 失败按既有 breaker/fallback 规则处理；Native Reverse
  不属于通用请求回退路径。
- Public signed health probes use a fixed 30-second request budget aligned with the production
  Raft RPC TTL, including Mesh-disabled and public fallback probes. Direct Mesh probes retain
  five seconds. Expired public circuits admit only the existing health probe and close only on
  a verified signed response; timeout, missing ACK or invalid identity preserves the existing
  failure/backoff rules. All deployment modes share these bounds without a local override.
- 同一 target 的顺序请求、并发 fan-out、Raft burst、8 MiB snapshot 与长驻 SSE 必须复用同一
  HTTP/2 connection。主动断链或 idle timeout 后允许新建一条；重连交叠瞬间最多两条，随后回到一条。
- 每个 peer 连续三次可重试 Mesh transport 失败后打开 breaker。
- breaker 退避为 `30/60/120/240/300s`。
- half-open 只允许一次探测性 Mesh 请求。
- auth 或 protocol failure 会释放 half-open 探测槽，但不触发公网降级或改变 breaker 失败计数。
- Mesh 预算为 `min(5s, max(500ms, total/3))`；公网取得剩余预算。
- Mesh gate admission 消耗同一请求的 Mesh slice；admission deadline 到期表示请求尚未 dispatch，
  只读、Raft 幂等和 durable history 请求仍可用剩余预算走 Public fallback。已签名响应头之后的
  body deadline 属于权威响应的终止，不得改走 Public 或其他路径重试。普通内部读在首字节后由
  固定 60 秒 body lease 接管，足以覆盖 1 MiB 级 admin 载荷在公网回落上的传输；runtime-events
  SSE 的 3 秒 slice 在首字节后由固定 15 分钟内部 stream lease 接管；EOF、body error、客户端
  取消和 lease 到期都会释放 guard，客户端重新发起下一次 SSE 请求。
- 请求 deadline 后的 Public 成功/失败状态清理与其他 deferred completion 共用最多 32 个
  active work 的通道，不得逐请求新增无界等待任务。内部清理的绝对 30 秒期限从调度时起算，
  包含排队和锁等待；持锁后仍需校验到期及探测 token，过期任务不得写状态或清除较新的探测槽。
  Public 响应体完成和清理的溢出合并保留较新的 operation，迟到的旧结果不得挤掉新结果。
- authoritative gate 的 reconcile 若目标值与当前值及 state generation 均未变化，必须只做原子
  校验而不排队写 barrier；显式 Mesh 开关切换和首次认证初始化仍必须取得 write barrier。
- 有效 ack 的任何 HTTP status 都是权威结果，禁止降级。
- 公网边缘返回无签名 `502`、`503`、`504`、`520`、`522`、`523` 或 `524` 时，
  只读、Raft 幂等和 durable history 请求可在原请求预算内按 `200ms`、`500ms` 退避重试两次；
  请求在响应头之前遇到连接、DNS、TLS 或超时错误时，对同一组幂等请求使用相同的有界重试；
  认证错误、协议错误和带签名响应不得重试。
- auth、protocol error 与 headers 后的流中断不得触发公网降级。
- Direct protocol/auth failure 必须隔离 Direct；Public transport failure 或无签名 ACK 不得
  无限触发 Raft 网络请求。Public circuit 在一次有界请求预算耗尽后进入 `30/60/120/240/300s`
  冷却，半开只允许一个 bodyless `health-v2`。
- 只读、Raft RPC 与 durable idempotency mutation 才可模糊超时后 fallback；这里的 public
  transport 指注册的公网 `api_base_url`，不等同于 Bearer 管理 API。
- 其他 mutation 必须返回 `outcome_unknown`。
- 跨 Mesh/public 的 mutation 重用同一个 `request_id`。
- 本地 ledger 保留 10 分钟，最多 16,384 条，满载拒绝新请求。

## 遥测与 API

- 遥测原子保存在 `XP_DATA_DIR/mesh/telemetry.json`，不经过 Raft。
- 常规 `record_sample` 与终态失败只更新内存，首次样本立即原子写入，之后每个节点最多每 5 秒
  写入一次最新 revision；崩溃最多丢失该窗口内的普通诊断样本。路由原因、breaker 和显式事件
  继续同步持久化；持久化失败保留 dirty 状态，并由后续样本重试。
- 启动时优先读取 `mesh/telemetry.json`；文件缺失时只读提取 3.32 SQLite
  `history_snapshots.mesh_telemetry` BLOB，验证 schema 后原子创建 JSON。迁移不删除或修改旧 BLOB，
  无效 legacy 数据必须使启动失败而不是重置遥测；通用 history storage 不得清理该 JSON 文件。
- 每个 peer 保存 24 小时的 1 分钟 buckets；本机另外保存最近 200 个全局事件。
- Direct Connectivity probe 每 60 秒，只对合格 Direct Mesh peer 运行；public fallback probe 独立，
  每 5 分钟一次。两者不得共用成功或可用性样本。
- public fallback probe 记录独立的 public 可用性样本，但不得覆盖 peer 的当前 active path、
  Direct validation 或最近切换时间。
- probe 有 jitter，最多并发四个 peer；三分钟无样本标记 stale。
- `GET /api/admin/mesh/status` 对完整状态表示计算 ETag。
- `POST /api/admin/mesh/probes` 只接受当前成员 node ID。
- 手动 probe 只 dispatch 有合格 Direct Mesh 的 target；`accepted_node_ids` 只包含实际 dispatch
  的 target，`not_applicable_node_ids` 列出未 dispatch 的成员。
- `PUT /api/admin/mesh/config` 通过 Raft 写入 `{ "enabled": boolean }`；状态响应的
  `cluster_mesh_enabled` 表示当前集群值。关闭后既有公网请求继续工作，开启后新请求恢复
  Mesh 尝试。写入前必须确认当前 Raft membership 的 voter 与 learner 都支持该命令；旧
  learner 不能被跳过，必须先升级或退休。
- 新加入且尚未应用认证 Raft state/snapshot 的非 bootstrap 节点必须保持本地 Mesh gate 关闭，
  只走已注册公网路径；首次 state apply 后才采用持久化集群值。
  Snapshot payload 持久化明确的 `mesh_state_applied` 证据与 snapshot identity；安装期间先持久化
  fail-closed marker，再写数据与 metadata，最后清除 pending marker。读取时拒绝 identity 不匹配的
  文件对；显式 `false` 或缺失 marker 不得被升级为 `true`。旧 metadata 缺失该字段时，仅在
  snapshot metadata 与已应用日志一致且 payload marker 为 `true` 时恢复 gate，否则保持关闭。
  现代 metadata 的 `true` 在没有本地 snapshot 文件时可直接作为已认证日志证据；若存在 snapshot
  文件，则只要求 data/meta 彼此一致且 payload marker 为 `true`，允许快照水位落后于后续已应用日志。
  bootstrap 在 Raft 已初始化但本节点尚未出现在 state machine 时，且本节点仍是当前 voter，重启必须
  再次补写本节点，不得因 `is_initialized` 而跳过恢复；learner 或已退役身份不得触发补写。
  snapshot existence/read 错误保持 fail-closed。
- status SSE 保持现有 `hello`、`snapshot`、`snapshot_error` schema 和 5 秒节奏。进程级快照 hub
  仅在存在订阅者时运行一个 producer，执行一次远端 runtime fan-out、序列化和去重后广播给所有
  订阅者；后加入订阅者在 `hello` 后重放当前 producer 的最后一条 `snapshot` 或 `snapshot_error`。
  `snapshot_error` 后的下一条成功快照不得被去重抑制；发生 broadcast lag 的订阅者重建 receiver 并
  重放当前更新，避免持续陈旧。最后一个订阅者离开后停止并要求下一次订阅重新采样。鉴权、路径和
  Mesh 状态 API 保持不变。
- 质量枚举固定为 good、slow、unstable、down 与 unknown；`direct_connectivity` 与
  `public_fallback_health` 是独立 additive 字段，不得作为 quality enum 的成员。
- 功能请求的 Mesh 失败但公网成功代表端到端成功，并单独记录 fallback；该结果不得作为 Direct
  Connectivity probe、Direct availability bucket 或 active path 的依据。
- 成功 Mesh response 的 HTTP version 与 socket tuple 只用于进程内识别连接；原始地址、源 IP、
  本地端口、远端端口和证书信息不得进入 telemetry、API、日志或 UI。
- 每分钟 bucket 追加 `mesh_h2_requests` 与 `mesh_connection_starts`；peer 保存连接 generation、
  当前 generation 请求数和最后建连时间。旧 telemetry 缺字段时按零值读取，schema version 不变，
  且不得因此增加常规采样的五秒持久化上界。
- status peer 可选返回 `mesh_transport`：`protocol`、`health`、`connection_generation`、
  `current_connection_requests`、5m/1h 请求数与建连数、`last_connection_started_at`。
- `health` 固定为：无传输样本时 unknown；HTTP/2 且最近 5 分钟建连不超过两次时 healthy；
  协议异常或最近 5 分钟建连超过两次时 churning。public fallback 保留最近一次 Mesh 复用证据。
- status peer additive 返回 `direct_validation`、`public_circuit`、`direct_connectivity`、
  `public_fallback_health`。`direct_validation` 的值为 `configured_unverified`、`verified`、
  `transport_failed` 或 `protocol_rejected`；`direct_connectivity` 为
  `verified`、`unavailable`、`not_applicable` 或 `unknown`；`public_fallback_health` 为
  `available`、`unavailable` 或 `unknown`。旧客户端缺失这些字段时按 unknown/closed 兼容解析。
- `PUT /api/admin/mesh/config` 的 `enabled=true` 在 Raft 写入前执行有向预检。失败返回
  `409 mesh_preflight_failed`，仅返回 sender、target 和 `invalid_target|transport|protocol`，
  不返回 socket、IP、证书或 endpoint URL 细节。整个预检由服务端 30 秒截止时间约束，
  节点方向检查按有界串行顺序执行；截止或取消时不得写入 Raft。

## Web

### Cluster Mesh setting

**REQ-MESH-WEB-CONTROL**: Service config 的 Cluster settings 是 Cluster Mesh Setting 的唯一
Web 配置入口；System Status 提供前往该入口的链接，并保留 peer 诊断。Service config 页面
说明须区分可编辑的集群设置与只读的 node runtime 配置。

- 单个 `Enable Reality Direct Mesh` switch 表示 `cluster_mesh_enabled`；点击只打开确认对话框，
  switch 保持最后确认的值直到刷新确认，不得乐观切换。Public Path 是不可单独配置的路径；
  Native Reverse 显示为不可用的只读状态，Vision/TCP 与 XHTTP Reality fallback 由 endpoint
  配置决定，不提供多个能力勾选项。
- 显示 `Enabled`、`Disabled` 或 `Unknown` 及 snapshot 时间。缺失字段、无有效数据或状态不可确认时
  显示 `Unknown`，不能将未知解释为关闭。只读展示 Public Path 是支持的回退路径，不能保证网络可达；
  Native Reverse 为 `disabled_pending_rework`。
- 配置状态与实际路径分开显示：以当前所选 backend 节点为观察者，对该节点的远端 peer 按 `current_path`
  显示 Mesh、Public 和未知数量及采样时间。空 peer 集合、未采样或 stale 数据须明确标示，不得把本地
  视角称为全网有向边覆盖率、预检结果或 Direct 健康证明；详细 peer 的 Direct validation、路径、
  breaker 与 probe 结果留在 System Status。
- 仅当管理员已认证、在线、非 read-only、Mesh 配置能力已确认且集群设置有新鲜的有效状态时允许变更。
  打开确认框时重新读取当前 backend 的状态；提交时读取结果须不超过 30 秒且 backend 和集群身份未改变，
  否则重新读取并要求基于新状态确认。无 token、认证失败、能力缺失或未知、网络不可用、缓存过期、状态
  刷新失败与 read-only 必须给出原因并禁用操作。缓存快照可带时间戳展示，不排队或自动重放 mutation；
  配置能力不得仅凭状态路由存在或 `admin.mesh` 读取能力推断，需依现有兼容清单和可确认的接口支持判断。

**REQ-MESH-WEB-MUTATION**: 启用与停用都必须在确认后通过现有管理员 Bearer
`PUT /api/admin/mesh/config` 发出单次 `{ "enabled": boolean }` 请求。不得自动重试、切换
backend 重放请求或新增预检 job、轮询或 SSE 协议。

- 启用确认说明变更作用于整个集群；全部当前 voter 和 learner 必须满足能力门槛，所有当前 voter-to-voter
  有向边执行签名预检。合格 managed endpoint 使用 Direct-only，owner-approved 且没有该 endpoint 的
  private Docker voter 使用注册的 API 路径。预检在关闭的 Mesh gate 下进行，不把 Public 可用性或 TCP
  连通当作 Direct 成功。
- 停用确认说明控制面将使用注册的 Public Path，已有 Public 路径仍可使用，但不保证可达；停用不执行
  启用路径预检。两种变更均须经过所有当前 voter 与 learner 的能力门槛。
- 请求期间显示不确定进度：启用为 `Validating directed cluster paths…`，停用为
  `Applying cluster setting…`；不得伪造逐边进度或完成比例。禁用重复提交、关闭按钮、Escape 和
  遮罩关闭；确认前可取消。预检有服务端 30 秒截止，该期限不代表整个请求一定在 30 秒内结束。
- 成功响应后重新读取状态；仅在该节点观察到目标值时显示观察到的设置，不能把本地 apply 宣称为全部
  节点已生效。刷新失败则展示已收到成功响应但状态尚未确认，并禁用进一步变更直至成功刷新；读到相反
  值时展示当前观察值和可能存在并发变更或复制延迟，不能宣称本次写入未发生。
- 收到结构化 `409 mesh_preflight_failed` 时，说明该次请求未写入 Raft，显示有界
  `sender_node_id → target_node_id` 与 `invalid_target`、`transport` 或 `protocol` 分类；名称可从
  可靠的节点映射解析，否则显示 ID。不得展示 socket、IP、端口、证书、endpoint URL 或签名。刷新当前
  状态后提供手动重试入口，重试仍需重新确认；其他管理员可能同时变更状态，因此不得仅凭该失败断言
  当前集群仍关闭。
- 恢复提示指向 System Status 的观察节点和失败方向、检查 endpoint 与 canary、按需运行现有 probe，以及
  经人工判断后重试。probe 是当前节点对选定 peer 的诊断，不是全有向预检；Public 成功、TCP 成功或旧的
  验证记录均不证明失败方向已经恢复。禁止自动更改配置、重启服务、移除成员或启用 Native Reverse。

**REQ-MESH-WEB-UNKNOWN**: 网络中断、客户端取消、无结构 5xx 或无法解析的 mutation 响应属于结果未知。
在发出 mutation 前持久化与集群身份绑定的本地锁和目标，以覆盖刷新或进程中断；没有终态时恢复为结果未知
并禁止重复启用或停用。刷新、路由切换或重新打开页面不能清除锁。只保存必要的目标和锁状态，不保存凭据；
无法持久化锁时不得发送。其他浏览器、管理员或 API 客户端不受这个客户端锁约束，UI 不得暗示它是服务端
互斥锁。

- 手动或自动刷新只能报告某节点当时观察到的值和时间；无论值是否等于目标，均不能证明该次请求的终态、
  归因或所有节点收敛，不能自动解锁。该 API 不提供操作 ID、终态或线性一致的确认合同；预检时限、等待
  时间、页面刷新或 backend 切换都不能作为终态证明。
- 指导管理员通过独立运维核查确认原请求已终止且集群状态已收敛，再明确确认解除本地锁；该确认只解除 UI
  锁，不写集群状态。若不能核实则继续锁定并保留检查入口。已确认的失败和已确认成功后的状态刷新走
  各自正常路径，不使用未知结果的自动重试。
- 待处理 mutation 遵守现有 Primary Backend 切换屏障及 60 秒未知超时；切换不得重放请求，也不得清除该集群的 Mesh 本地锁。页面中断后必须恢复未知结果提示和锁定。

**VER-MESH-WEB-CONTROL** covers: REQ-MESH-WEB-CONTROL, REQ-MESH-WEB-MUTATION,
REQ-MESH-WEB-UNKNOWN. 界面验收须覆盖桌面和移动布局、键盘与可访问名称、开启/关闭确认、所有
capability 与离线状态、源节点路径统计及 stale/unknown、私有 voter 例外、有向预检失败分类、成功后
状态刷新失败、响应丢失和延迟提交、刷新与 backend 切换后的锁保留、人工解锁，以及并发管理员变更。
测试必须证明旧状态读和目标状态读均不会自动解除未知结果锁，且无自动重试、mutation 重放或敏感网络
细节泄漏。

- `/system-status` 在桌面显示无分页的全部 peer 表格。
- 每行包含当前路径、24h uptime、1h/24h availability、Mesh availability、
  p50/p95、breaker、最近切换和操作。
- 压缩 SVG strip 用填充色表示质量，用 2px 顶边表示公网 fallback。
- 移动布局按 peer 堆叠，不能隐藏 uptime strip。
- 页首显示本机、leader、term、XP、Xray、cloudflared、DDNS 与 canary 摘要。
- 离线时只展示带时间戳的持久快照，并禁用 probe。
- capability `admin.mesh-transport-reuse` 声明后，peer 当前路径区域行内显示
  `H2 · N req / M starts · gen G`；无传输样本显示 `Reuse data unavailable`。
  旧 API 或未声明 capability 时隐藏该信息，不新增页面、卡片或表格列。

## 升级

- 多节点跨 auth epoch 的 Web upgrade 返回 `coordinated_upgrade_required`。
- host 由已校验的目标版 `xp-ops upgrade --allow-internal-auth-v2-cutover` 执行一次性 bootstrap；
  容器由目标 image 的 `container mark-internal-auth-v2-cutover` 写入 marker。
- marker 未消费时可由容器的 `container cancel-internal-auth-v2-cutover` 取消。
- 新 binary 在多节点且没有 marker 时拒绝启动，交给现有升级路径回滚。
- marker 消费后持久化 epoch；此后拒绝 v1 回滚，同 epoch 的 Web upgrade 再次可用。
- Web upgrade 的 start guard 使用进程死亡时自动释放的 advisory lock，并在调用 host trigger
  前释放；磁盘上的 `start.lock` 文件本身不表示存在活动任务。
- OpenRC 只能通过 root-owned 固定 helper 的 `--check` / `start` 入口触发。runner 后台执行并
  在退出后 zap one-shot 状态；crashed runner 会把遗留 active status 收敛为 `failed`。
- Web 收到 `upgrade_already_running` 后必须立即刷新状态：真实 active job 继续观察，只有旧
  terminal/idle 状态时立即显示 stale conflict 并解锁，不等待一分钟超时。
- 若 marker 已被新进程消费，随后重启或 runtime reconcile 失败都只保留 v2 XP；绝不恢复旧 v1
  XP binary。

## 契约

- [internal-auth v2](./contracts/internal-auth-v2.md)
- [Mesh status API](./contracts/mesh-status-api.md)

## Verification

- **VER-AUTH** covers: REQ-AUTH. 签名拒绝、幂等、fallback 分类和协议隔离回归验证安全边界。
- **VER-GATE** covers: REQ-GATE. state-machine、snapshot 前置 admission、reservation 和排队 writer
  准入回归验证推进、可重试拒绝与超时。
- **VER-BODY** covers: REQ-BODY. EOF/error/drop/unpolled/deadline/lease 回归验证 guard 生命周期。
- **VER-RESOURCE** covers: REQ-RESOURCE. 真实 TLS 连接复用、完成处理容量与正式 50-peer 资源
  workload 验证既定门限。
- **VER-OPS** covers: REQ-OPS. auth epoch 升级回归与隔离 host-managed fresh-join workload
  验证维护边界和服务身份保持。

- **VER-DIRECT-PROBE** covers: REQ-DIRECT-PROBE. 新 eligible peer 无样本得到
  `direct_connectivity=unknown`；成功得到 `verified`；Direct 失败、public 成功的 fixture 必须证明
  没有 public probe 请求并得到 `unavailable`；无资格得到 `not_applicable`；`accepted_node_ids`
  不含未 dispatch 的 target，且 active path 与 `direct_validation` 不变。
- **VER-PUBLIC-PROBE** covers: REQ-PUBLIC-PROBE. public-only probe 必须只写入
  `public_fallback_health`，functional `fallback_success`、Direct validation、active path 与
  Direct connectivity 不变。
- **VER-PROBE-TOPO** covers: REQ-PROBE-TOPO, REQ-CONNECTION-BUDGET. 无 Direct path 时不得启动
  60 秒全 peer probe；非 leader 且目标没有合格 Direct Mesh 的 peer outbound 连接在 idle timeout
  后消失，leader Raft heartbeat 保持，选举按需建连。
- **VER-END-TO-END** covers: REQ-END-TO-END. 功能请求的 Mesh 失败 + public 成功仍为端到端成功；
  同一 fixture 下的 Direct probe 不得成功。
- **VER-STATUS-SPLIT** covers: REQ-STATUS-SPLIT. API/UI 同时呈现 `direct_connectivity=unavailable`
  与 `public_fallback_health=available` 时，必须分别为不同状态，且不得把 public 结果写成
  Direct `verified`；旧的 `direct_validation=verified` 不得覆盖当前的 `direct_connectivity`。

### 验收

- body、method、URI、member、target、时间窗、v1 与未认证 Raft 均被拒绝。
- 已执行但响应丢失的 mutation 复用 request ID，只返回第一次结果。
- breaker、预算、ack、降级规则、header 清洗、SSRF/self-loop 与 body limit 有测试。
- 真实功能流量、Direct probe 与 public fallback probe 均更新本地 telemetry，但必须写入各自独立的
  路径/可用性字段；public 结果不得提升 Direct 样本。
- 真实 TLS counting proxy 下，32 次顺序请求和 16 次并发 signed Mesh 请求仅产生一次 TCP
  accept，且所有 response 为 HTTP/2；主动断链后下一请求成功并将总 accept 增至两次。
- 缩短的测试 policy 证明 idle timeout 会丢弃旧连接；H2 不可用只触发 transport fallback，
  invalid ack/auth 仍不得降级。
- 长驻 SSE、Raft burst、8 MiB snapshot 与普通 fan-out 在同一 H2 connection 上并行。
- 持有 Mesh body read guard 时，签名 snapshot 必须在 OpenRaft dispatch 前有界地返回签名 503；目标
  Raft 保持运行、`last_applied` 不变，释放 guard 后重试相同 snapshot 必须应用并推进目标状态。
- snapshot handler 被取消时，已准入安装继续持有 reservation，直至 OpenRaft 安装任务真正终止；reservation
  期间的新 Mesh admission 不得进入响应 body。
- reservation 期间完成 signed body callback 且 telemetry 锁被占用时，callback 不得持有 epoch reader，
  snapshot state-machine barrier 仍须可取得；Mesh-disabled re-enable preflight 返回
  `PreDispatchTimeout` 且不产生网络请求，reservation 释放后恢复 dispatch。
- Direct cleanup 在 active/queued completion 饱和时按 peer 与 cleanup kind 保留最高 operation ID；
  较迟到的旧 cleanup 不得替换较新的 protocol rejection。
- authoritative gate 持有 in-flight read guard 时，普通 state-machine apply 仍推进 `last_applied`，
  且不排队 gate writer；持有 read guard 且已有 gate transition writer 时，Mesh admission 在请求
  deadline 内取消并保留未 dispatch 分类，Public fallback 使用剩余预算。
- finite、erroring、dropped 与 stalled signed response body 均覆盖 guard 的完整生命周期：EOF、
  error、取消、未继续 poll 和 deadline/stream lease 必须释放 guard；普通内部读与 runtime-events
  SSE 的 admission/首字节预算都不得截断首字节之后的 body，signed-header body timeout 不得触发
  Public fallback。
  未 dispatch 的 half-open probe 必须释放其占位，限时 telemetry 不得跨过请求或 stream lease
  deadline，或把旧 epoch 状态写入新 epoch。
- 50-peer 15 分钟 workload 中 XP peak anonymous PSS 不超过 18,432 KiB，XP total PSS 与
  候选完整栈均不高于各自基线 1,024 KiB，XP CPU-seconds 不高于基线 5%。当基线的
  TLS/TCP 建连数高于每个 peer 一条持久连接的 floor 时，候选至少减少 90%；基线已经处于
  该 floor 时，候选不得超过该 floor。file-backed PSS 仍计入 total PSS；该相对门禁不代表
  完整托管栈已经满足 64 MiB 总预算。
- 隔离 shared-testbox 的 host-managed fresh-join workload 必须验证官方 `xp-ops` deploy、
  systemd/OpenRC follower 加入、服务重启后的身份保持、OpenRC XP 强杀恢复和三节点成员列表。
  该 workload 若未暴露 committed、`last_applied` 或选举超时计数，不得把这些未测量指标写成
  运行证据；它们由 state-machine、admission 和 response-body 的确定性回归覆盖，直到有专门
  的多节点指标采集器为止。
- Web 覆盖 Direct `verified`、Direct `unavailable`、Direct `not_applicable`、public fallback
  `available`/`unavailable`、slow、down、stale、empty、partial 与 50 peers，并断言两类路径
  不互相覆盖。
- 后端通过 fmt、clippy 和 test；前端通过 lint、typecheck、Vitest、
  Storybook、Playwright 与 style budget。

## Visual Evidence

Reality Direct Mesh cluster setting:

- Source: Storybook canvas `Components/MeshClusterSetting/Enabled` and `UnknownOffline`.
- Bound implementation: current candidate branch `th/reality-direct-mesh-settings`.
- Capture metadata: `source_type=storybook_canvas`, `target_program=mock-only`,
  `capture_scope=element`, `viewport_strategy=storybook-viewport`,
  `margin_policy=require_margin`, `evidence_surface=component`,
  `sensitive_exclusion=N/A`, `submission_gate=pending-owner-approval`.
- Desktop capture shows one cluster-wide switch, read-only Public Path and Native Reverse,
  and the separate observer path summary.

![Reality Direct Mesh enabled](./assets/reality-direct-mesh-enabled.png)

- Mobile capture uses the source-bound `393x852` viewport and shows the stacked layout,
  explicit Unknown state, offline read-only reason, and observer summary.

![Reality Direct Mesh mobile unknown state](./assets/reality-direct-mesh-mobile-unknown.png)

Web upgrade stale-conflict state:

- Source: Storybook canvas `Components/VersionIndicator/StaleUpgradeConflict`.
- Bound implementation commit: `fa1c0db7e91e6d52694476f481785187887d41d1`.
- Capture metadata: `source_type=storybook_canvas`, `target_program=mock-only`,
  `capture_scope=element`, `requested_viewport=none`,
  `viewport_strategy=storybook-viewport`, `margin_policy=require_margin`,
  `evidence_surface=component`, `sensitive_exclusion=N/A`,
  `submission_gate=approved`.
- The immediate conflict message is visible and the Upgrade action is enabled.
- Whitespace normalization: already satisfied the required 16 px outer margin.

![Version indicator stale upgrade conflict](./assets/version-indicator-stale-upgrade-conflict.png)

- Source: mock-only, login-free `/ui-demo/system-status`.
- Bound implementation commit: `721c0a6a1d4e1cd2c6f4ff20e6a067802766058a`.
- Capture metadata: `source_type=ui_demo`, `target_program=mock-only`,
  `capture_scope=browser-viewport`, `requested_viewports=1280x720,393x852`,
  `rendered_assets=1265x712,393x852`, `sensitive_exclusion=N/A`,
  `submission_gate=approved`.

![Desktop system status controls at 1280x720](./assets/system-status-desktop.png)

![Mobile system status controls at 393x852](./assets/system-status-mobile.png)

- Whitespace normalization: no meaningful surrounding whitespace was present.

Latest capability/reason diagnostics and unified row actions:

- Source: mock-only, login-free `/ui-demo/system-status`.
- Evidence implementation commit: `b1f932e2b31035f8852ea03d3147c887616775b4`.
- Capture metadata: `source_type=ui_demo`, `target_program=mock-only`,
  `capture_scope=browser-viewport`, `requested_viewports=1280x900,393x852`,
  `rendered_assets=1280x900,393x852`, `sensitive_exclusion=N/A`,
  `submission_gate=approved`.
- The desktop peer rows show equal `32x32` Probe and details controls; the mobile
  capture keeps the existing text actions and shows short Mesh reasons.

![Desktop system status diagnostics](./assets/system-status-desktop-new.png)

![Mobile system status diagnostics](./assets/system-status-mobile-new.png)

Peer action containment at the production-width content column:

- Source: mock-only, login-free `/ui-demo/system-status`.
- The demo is a presentation-only surface and does not prove production AppShell geometry.
- Real route geometry is covered by `web/tests/e2e/system-status-layout.spec.ts`, which renders
  `/system-status` with the authenticated AppShell and API fixture at `1605x806` CSS pixels and
  asserts both the peer row and detail action remain inside `main.xp-panel` content bounds.
- Capture metadata: `source_type=ui_demo`, `target_program=mock-only`,
  `capture_scope=browser-viewport`, `requested_viewports=1536x900,393x852`,
  `rendered_assets=1536x900,378x852`, `sensitive_exclusion=N/A`.
- Desktop peer rows use a constrained seven-column grid. Both action targets render at
  `32x32`, and the details target's right edge is contained by the peer row's right edge.
- Below the desktop table breakpoint, peers use full-width stacked rows and retain the
  existing 44px-high text actions without horizontal overflow.

![Contained desktop peer actions](./assets/system-status-layout-fixed-desktop.png)

![Mobile status summary at 393x852](./assets/system-status-layout-fixed-mobile.png)

![Mobile peer actions at 393x852](./assets/system-status-layout-fixed-mobile-peer.png)

Latest real AppShell route evidence:

- Source: Playwright `/system-status` with the production `AppShell`, test token, and deterministic
  mock API fixture; this is not the login-free `ui_demo` route.
- Bound implementation commit: `5ad40c4a`.
- Capture metadata: `source_type=playwright_mock_api`, `target_program=local_xp_web_preview`,
  `capture_scope=browser-viewport`, `requested_viewports=1605x806,393x852`,
  `rendered_assets=1332x806,393x852`, `capture_transform=desktop_trim_whitespace_to_content_bounds`,
  `sensitive_exclusion=mock_data_only`, `submission_gate=approved`.
- The desktop PNG is a presentation crop of the 1605x806 browser capture; the geometry assertions
  and acceptance measurements run against the uncropped browser viewport.
- Desktop geometry asserts each peer row and details action remain inside the real `main.xp-panel`
  content boundary. Mobile capture shows the stacked peer actions without horizontal overflow.

![Real AppShell System Status desktop geometry](./assets/system-status-appshell-route-desktop.png)

![Real AppShell System Status mobile peer actions](./assets/system-status-appshell-route-mobile.png)

Current candidate browser viewport evidence:

- Source: local login-free `/ui-demo/system-status` served by the candidate Web shell.
- Bound implementation commit: `f6353357`.
- Capture metadata: `source_type=ui_demo`, `target_program=Playwright Chromium`,
  `capture_scope=browser-viewport`, `requested_viewport=1280x900`,
  `rendered_assets=1280x900`, `viewport_strategy=explicit-fixed-viewport`,
  `margin_policy=visible-browser-viewport`, `evidence_surface=full-page`,
  `sensitive_exclusion=N/A`, `submission_gate=approved`.
- The viewport shows the actual System Status page, including separate Native Reverse internal
  diagnostics, external user inbound accounting, and per-peer Direct/Public transport state.

![Current candidate System Status browser viewport](./assets/system-status-current-1280x900.png)

## 参考

- `docs/specs/xray-control-plane-relay/SPEC.md`
- `docs/solutions/ops/reality-dest-sni-separation.md`
- `docs/solutions/web/pwa-offline-admin-shell.md`
- `docs/solutions/ops/reality-fallback-control-plane-mesh.md`
