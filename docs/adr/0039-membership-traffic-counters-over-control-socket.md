# ADR 0039：按 membership 从 control socket 采集 native 数据面流量

- Status: proposed

## 背景

Traffic analytics 原本只读取 Xray 的 gRPC `StatsService`，命名是
`user>>>m:{user}::{endpoint}>>>traffic>>>uplink|downlink`。`xp-proxy` 没有等价接口，只有进程级
`TrafficCounter`，因此 runtime 为 `xp-proxy` 的节点采样恒失败。`xp-proxy` 是新部署的默认
runtime，这意味着默认配置下 Node/User Traffic 面板不可用。

同一缺口也打断 quota：`xp` 的 quota tick 连 Xray 失败即跳过用量采样，而封禁集合只用于过滤
Xray desired state。两件事共用"按 membership 读累计值"这一个能力，但本 ADR 只锁定采集与
观测，不改 quota 行为。

## 决定

`xp-proxy` 通过既有 Unix control socket 暴露按 membership 的累计上下行字节：

- `xp-proxy` 内部维护 membership → 一对 relaxed 原子计数，连接在授权成功时绑定一个 scope；
  fallback、未授权、canary 与 self-test 流量不进入任何 membership 计数。
- membership 由监听器所属 endpoint 与授权 user 共同确定，因为 VLESS uuid 只由 user 与
  credential epoch 派生，同一 user 在不同 endpoint 上是同一 uuid。
- proxy 只返回 `(user_id, endpoint_id, uplink_total, downlink_total)`，不复制 Xray 的 email
  命名；`email` 字符串只存在于 Xray 路径。
- 读取走新增的 `ControlOperation::TrafficStats`，不仿真 Xray `StatsService`，也不引入
  tonic/prost 服务端。control socket 已是 `xp` 与 `xp-proxy` 之间唯一的发布通道，权限与
  就绪探测都已存在。
- 协议保持 v2：新增 enum variant 与带 `serde(default)` 的响应字段都是 additive。新 XP 对旧
  proxy 得到未知 operation 错误，记为 `unsupported`；旧 XP 忽略新字段。因此 `xp` 与
  `xp-proxy` 不需要绑定同一版本升级。
- XP 侧按节点 `Ingress Runtime` 选择 traffic source，读取失败不跨源回退，避免把两条计数器
  链拼成一条序列。
- 采样状态是三态 `active` / `unavailable` / `unsupported`，随样本持久化并出现在 traffic
  report 中。`unsupported` 不伪造零序列，保留既有真实历史桶并显式标注。
- baseline 记录来源；来源变化只重置该 membership 的 baseline 并产生一条 warning，不按
  "counter reset" 逐个 membership 报错。
- generation 激活时按新 snapshot 裁剪计数器键集合，保证内存有界。

## 考虑过的备选

- **在 `xp-proxy` 内起 loopback gRPC 并模仿 Xray stats 命名。** 拒绝：需要 tonic/prost、
  protoc 生成与一个新的 listener，换取 XP 侧"零抽象"，但 XP 侧本来就要按 runtime 分支；
  同时把 Xray 的 email 命名固化成第二份实现。发布矩阵只有 musl，且 musl 构建有 600 秒上限。
- **`xp-proxy` 把计数写入共享文件，XP 轮询。** 拒绝：需要跨进程原子写、权限、清理与损坏
  检测，比一个已有 socket 更弱。
- **同进程直读 `TrafficCounter`。** 不可行：ADR 0031/0035 要求 `xp` 与 `xp-proxy` 是两个
  OS 进程；且进程级计数器没有 per-membership 归属。
- **把 traffic stats 纳入 usable ingress 判定。** 拒绝：统计是观测能力，缺失不应改变入口
  owner、readiness 或回滚。

## 后果

- 观测能力与数据面版本解耦，允许 XP 与 proxy 独立滚动升级。
- 未升级的 `xp-proxy` 在 traffic report 中显式 `unsupported`，不再伪装成"没有流量"。
- quota 用量采样与封禁过滤由后续 [ADR 0040](0040-quota-enforcement-follows-the-ingress-runtime.md)
  接手（#531）：两种 runtime 共用同一个 Traffic Source，native 封禁经 Effective Membership 下发。
- `xp-proxy` runtime 不服务 SS2022 端点（#527），因此这类端点在 native 节点上没有可归属流量。
  “proxy 未上报即真零”的旧假设已由 ADR 0040（Traffic Scope 由计数器集合声明）与 ADR 0041
  （scope 缺口使用 lower bound）取代（#532）；本 ADR 其余决定继续有效。
