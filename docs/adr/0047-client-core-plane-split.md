# 0047：客户端按 client / core 拆分，控制面与数据面分离

- 状态：已接受（特权划分与 TUN 归属由 [ADR 0052](0052-core-privilege-split.md) 取代）
- 日期：2026-12-13
- 相关：[ADR 0046](0046-tun-entry-as-packet-seam.md)、
  [OpenWrt 客户端 SPEC](../specs/openwrt-client/SPEC.md)

## 背景

最初的设计把管理面、配置与数据面放在同一个 `xp-client` 进程里，进程内用一条"生效传输"箭头
把配置传给传输池。这个形态能跑通，但有两个后果：

1. **网页无法安全地升级内核。** 需求是在管理界面里直接替换数据面二进制。若管理面与数据面同进程，
   "升级内核"等于让服务进程替换自己正在执行的二进制并重启自己，升级进度、失败回滚和状态查询
   都发生在被替换的那一侧，没有可信的观察者。
2. **任何管理面缺陷都会直接打断转发。** 页面渲染、订阅解析、JSON 校验和数据面共享同一个崩溃域。

仓库里已有同构先例：`xp` 是控制面，`xp-proxy` 是数据面，两者以版本化控制协议通信
（`crates/xp-proxy-core/src/control.rs:14` 的 `CONTROL_PROTOCOL_VERSION = 4`），
请求形状是 `ControlRequest { protocol_version, request_id, generation, operation }`，
操作集为 `Prepare / Activate / Drain / Stop / Rollback / Status / TrafficStats`。

## 决定

客户端拆成两个角色，**同一个二进制**通过 `--role core|daemon` 选择：

```text
xp-client --role core      数据面，专用账户，消费继承来的 TUN 与配置描述符
xp-client --role daemon    管理面，root，独占 TUN 创建、配置、订阅与升级编排
```

**边界规则：控制 socket 只承载期望状态与状态回报，任何数据包都不得跨 socket。**
数据面的热路径完全留在 core 进程内，拆分不引入每包开销。

- core 拥有：`PacketIo`、netstack、flow 派发、出站传输池。TUN 与配置文档由 daemon 以只读
  描述符递入，core 从不自己打开（ADR 0052）。
- core 启动时读取一次 `config.json` 建立初始池，此后只经控制协议接收快照；写配置的仍然只有
  daemon。
- daemon 拥有：回环 HTTP 与单页管理界面、配置存储、订阅与 URI 导入、core 生命周期与二进制升级。
- 管理页不使用 SSE：`EventSource` 无法携带 `Authorization` 头，把令牌放进查询串又会漏进日志，
  所以页面每 2 s 轮询 `/api/status`。HTTP API 默认监听 `127.0.0.1:6170`；暴露到局域网是
  运维者的显式改动。
- 控制协议自带版本号；请求形状遵循 ADR 0051（`protocol_version`、`request_id`、`operation`，
  `generation` 只出现在 `Activate`/`Rollback` 的负载里），沿用 `xp-proxy` 的版本化控制面思路。
- core 在 Linux 启动时调用 `prctl(PR_SET_PDEATHSIG, SIGTERM)`：daemon 退出，core 随之退出，
  procd 重建整对进程。TUN 设备只属于一个 fd，第二个 core 无法接管，未受监督的 core 也无法
  升级或排空。

升级编排（网页触发）固定为：

```text
校验和 → 写成同目录 .new 并设为 0755 → 复制安装路径到 .prev → 停止 core
  → 一次原子 rename 覆盖安装路径（路径不会缺席）→ 启动 core → 轮询 status
  → 成功；失败 → 恢复 .prev，确认恢复后的核心重新应答才报告 rolled_back
```

升级锁被持有时，core 监视器不退出 daemon：坏的首启走到回滚，而不是先杀掉监督者。

## 理由

- **升级可观察。** 升级的发起者与观察者（daemon）与被替换者（core）分离，进度、失败与回滚
  都在未受影响的一侧，语义与 `xp-ops upgrade` 一致。
- **管理面缺陷不污染数据面状态。** core 只接受校验过的快照，页面渲染或订阅解析出错不会把半个
  配置装进转发路径；整对进程重启后从磁盘上的 `config.json` 重建。这不等于 daemon 崩溃时
  继续转发，那由 `PR_SET_PDEATHSIG` 明确排除。
- **可测。** core 可以用假控制端点驱动，不需要起 Web 服务器；daemon 可以用假 core 驱动。
- **与仓库既有形态一致。** 控制协议、`Drain`、候选回滚都已有实现可参照，不引入新范式。

## 被否决的备选

| 备选                                    | 否决理由                                             |
| --------------------------------------- | ---------------------------------------------------- |
| 单进程                                  | 无法在网页侧安全替换自身数据面；无崩溃隔离           |
| 三个进程（daemon / core / root helper） | v1 过重；降权需求明确后再引入                        |
| 交给外部 `xp-ops` 升级                  | 客户端要能独立部署，不依赖集群运维工具               |
| 两个独立二进制                          | 闪存占用翻倍；单二进制双角色更省，且协议类型天然共享 |

### 为什么不把客户端做进 `xp-proxy`

承载代码必须共享，但进程不能合并：

- **控制协议是硬边界。** `xp-proxy` 的控制协议 v4 与 `xp` 构成必须成对替换的契约，两者版本
  不匹配时采样停止。路由器升级不该被绑进这条契约。
- **生命周期与权限不同。** 节点上的 `xp-proxy` 由 `xp-ops` 以事务方式替换、以 `xp-proxy`
  用户运行；客户端在路由器上由 opkg 安装、需要 root 持有 `/dev/net/tun`、由网页触发自升级。
- **攻击面不同。** 客户端是「root + 网页可升级」的组合；把入站监听、证书签发与重放缓存
  一并装进去，换来的是没有收益的额外暴露面。

因此共享的部分下沉为 `xp-transport` 库（已有三个潜在消费者：`xp-proxy` 的
`--outbound-config` 自检、`xp` 的端点探测、新客户端），而客户端进程独立存在。

## 后果

- **core 重启仍然断流。** TCP 终结在用户态 netstack，进程退出即失去全部会话。拆分只改善
  「升级粒度」和「谁来观察」，不提供零丢包；零丢包需要推翻 ADR 0046 的取包选型。
- **core 与 daemon 同生共死。** daemon 退出时 `PR_SET_PDEATHSIG` 让 core 收到 `SIGTERM`，
  procd 把两个角色一起重建；拆分不提供「daemon 不可用时 core 继续转发」的形态。一个 TUN
  设备只属于一个 fd，第二个 core 无法接管，未受监督的 core 也无法升级或排空——隔离的是
  管理面与数据面状态机，不是生命周期。
- **控制协议必须从第一天就带版本号。** 不匹配时只能同时重启两个角色；单机部署可接受。
- **多一个常驻进程。** S0 实测控制模式空闲 RSS 为 1.3 MiB，拆分后多一份同等量级。
- **daemon 在 OpenWrt 上默认以 root 运行。** 这不是权限隔离，只是故障与升级隔离；core 的降权
  由 [ADR 0052](0052-core-privilege-split.md) 以专用账户与继承描述符实现，不需要常驻 root helper。
- 升级编排必须复用 `xp-ops` 已验证的语义（校验和绑定、事务备份、就绪检查、回滚、有界诊断），
  不新造一套。

## 验证

- 控制协议版本不匹配时，core 返回 `protocol_version N unsupported` 并拒绝该请求，不静默降级。
- 模拟 core 启动失败：daemon 恢复 `.prev` 并重新启动，网页持续可访问；恢复后的核心没有重新
  应答 `status` 时不得报告 `rolled_back: true`。
- 升级持锁期间 core 重启不得让 daemon 退出；失败的首启必须走到回滚。
- 杀掉 daemon 后不得留下 core 进程（`PR_SET_PDEATHSIG`）；procd 重建整对进程后，新 core
  从 `config.json` 重建初始池并回到 Active。
- 管理页不得使用 SSE：状态更新来自每 2 s 一次的 `/api/status` 轮询，令牌只经
  `Authorization` 头传递，不进入查询串。
