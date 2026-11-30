# 节点配额计量与跨运行时封禁历史

## 2026-11-29：从 Xray-only 计量迁移到 Ingress Runtime 计量

- `#518` / `#535` 引入 **Traffic Source** 与 `TrafficStats`，analytics 已按 runtime 采样；
  quota 仍硬依赖 Xray gRPC。
- `#531` 将 quota 接入同一 **Traffic Source**：
  - quota tick 每轮解析一次源，按源可服务范围过滤 **Membership**；
  - 缺失计数器不按零应用；
  - 采样不可用时仍推进周期、日额度与自动解封；
  - Xray 保留 `alter_inbound` 快速通道，native 通过 **Effective Membership** 省略下发封禁。
- `xp-proxy` 增加 membership admission：snapshot 声明 membership 时校验
  `(user_id, endpoint_id)`；旧 snapshot 保持 uuid-only。协议保持 v2。
- Inbound IP Usage 的不可用分钟不再推进 `latest_minute`，避免把“未采样”显示成“0 IP”。

## 关联决策

- `#527`：SS2022 在 native runtime 的可服务性，仍独立。
- `#532`：analytics 对源结构性不可服务 membership 的假零，仍独立。
- 计数器 reset、runtime 切换与 per-source baseline 的取舍见 ADR 0040。
