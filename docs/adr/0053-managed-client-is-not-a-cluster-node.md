# 0053：托管客户端是订阅消费者，不是集群节点

## 状态

Accepted（2026-12-16）。关闭 `openwrt-client` 里“S5 节点精益模式”这条只有名字没有内容的占位。

## 背景

`openwrt-client` 让路由器上的 `xp-client` 粘一条 Mihomo 订阅 URL 换到端点集合。能跑，但管不住：
端点集合、刷新周期与默认选择留在每台路由器的本地配置里，集群改一个端点要逐台重贴；运维也无法
回答“这台路由器上次成功拉取是什么时候、跑的是哪个版本”。

要补的是“这一端也受集群管辖”。而“受管辖”在这个仓库里有两种现成含义，都不能直接套：

1. **DesiredState Node**。集群的节点目录，每个 Raft Voter 对应一个。路由器不提供入口、不参与
   投票，把它塞进去要新增节点种类，并连带整套成员生命周期（加入、名单、移除、配额、升级）。
2. **Endpoint Owner**。路由器把 LAN 服务注册成 endpoint，订阅里出现它。这是另一个产品问题：
   用家用上行带宽给他人做落地。

同时，按用户的认证其实已经存在：`User.subscription_token`（`src/domain/mod.rs:352`）可轮换，
`/api/sub/{subscription_token}` 挂在公开 `api` 路由上（`src/http/mod.rs:1521`），`admin_auth`
只包住 `/admin`。`load_subscription_context` 已经把该用户的 membership、endpoint、node、
egress probe 与 mihomo profile 装配好。所以缺的不是权限模型，而是**一个客户端吃得下的投影**。

## 决定

**托管客户端（Managed Client）是以某个用户的 `subscription_token` 拉取端点集合与策略的客户端
实例，它不是集群对象：不是 DesiredState Node，不是 Raft 成员，不拥有任何 endpoint，不同步任何
集群状态。**

1. 入口是一条新投影 `GET /api/sub/{subscription_token}/xp-client`，与 Mihomo 投影共用同一个
   `SubscriptionContext`：同一份成员关系，两个渲染。
2. 客户端可观测性来自**设备回报**，不是成员关系：客户端自报 `device_id` 与版本，服务端只保留
   有界的“最后成功时间 + 版本”。`device_id` 不是凭据。
3. 策略只包含三件事：刷新周期建议、默认选择、端点顺序与显示名；本地写过就是本地说了算，且粘性。
4. 配额与封禁状态只作为只读展示。客户端不执行封禁，因为 `Quota Ban` 是节点本地事实。
5. 版本推送、升级触发与每设备凭据都不进本决定。

## 后果

- 集群不需要新的节点种类，也不改动 `AGENTS.md` 的“voter / learner / absent”不变量与成员生命周期。
- 运维仍然只做一个动作：粘一条 URL。JSON 投影与 YAML 投影的 token 位置相同，威胁模型不变。
- 两个投影会漂：任何只改一侧的端点过滤都会让同一用户看到两种集合。因此契约写成“同一上下文 +
  共享夹具 + 一致性测试”，而不是靠评审。
- 设备视图是**自报**的，伪造 `device_id` 只会污染一个不存在的设备的视图；因此它只能用于回答
  “这台机器上次什么时候拉成功的”，不能作为授权依据。
- 每设备凭据被明确推迟：现在给了也不会有对应的吊销流程，先加只会得到一张没人用的表。

## 备选

- **登记为 DesiredState Node（新增非入口种类）**：能复用节点配额、版本管理与节点列表，但撞上
  “每个 voter 对应一个 DesiredState Node”这条硬边界，并要为路由器定义加入、心跳、移除与故障语义。
  收益是运维可见性，而这些可见性用一次设备回报就能拿到大半。
- **让路由器成为入口**：把 LAN 服务注册为 endpoint，让别的用户经它落地。这是另一个主题
  （上行带宽、稳定性、滥用面），不是“让这一端受管辖”的必要条件。

## 参考资料

- [ADR 0051](0051-client-config-and-control-protocol.md)：客户端配置模型与控制协议。
- [openwrt-client SPEC](../specs/openwrt-client/SPEC.md)、
  [托管客户端 SPEC](../specs/managed-client/SPEC.md)。
