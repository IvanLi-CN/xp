# ADR 0040：Traffic Scope 由数据面计数器集合声明

- Status: proposed

## 背景

`xp-proxy` runtime 只服务 native VLESS endpoint，但节点上仍可能存在 SS2022 membership。
旧采样把节点全部 membership 与 proxy 计数器做 join，缺失键按 `(0, 0)` 处理，于是 SS2022
在 `active` 采样下得到 `complete=true` 的零桶（#532）。

需要先确定：一个 Traffic Source 能归属哪些 membership，以什么为准。

## 决定

- **Traffic Scope** 是某个 Traffic Source 能归属字节的 Membership 集合，由数据面自己声明。
- `xp-proxy` 的 `TrafficStats` 计数器集合就是 Traffic Scope：registry 在 generation 激活时为
  每个被服务的 membership 预建计数器，因此从未连接的 membership 也以 0 出现。
- 落在 Traffic Scope 外的当前 membership 是 **Uncounted Membership**；不得为它伪造零值桶。
- XP 不按 `EndpointKind` 或 native 判定复制 scope；判据只来自数据面。
- **Sampling State** 仍表示 source 是否回答，不表示 scope 是否覆盖全部 membership；scope
  缺口时保持 `active`。

## 考虑过的备选

- **XP 侧按 EndpointKind 白名单推导。** 拒绝：native 判据还包含 `ingress_owner` 与 XHTTP
  transport；复制会漂移，并会把 Xray-owned VLESS 误判为可计数。
- **TrafficStats 额外返回显式 membership 列表。** 拒绝：counter 集合已经完整，第二份列表
  需要额外同步；用测试锁住“0 字节成员也出现”即可。
- **新增 capability flag。** 拒绝：只增加版本门，没有新信息。

## 后果

- 未来数据面支持新的 endpoint kind 时，scope 自动扩大，XP 不需要改判据。
- 依赖“被服务 membership 必有计数器（含 0）”这一不变量；由 `xp-proxy-core` 测试锁定。
- scope 缺口走 warning + partial，不改 Sampling State。
