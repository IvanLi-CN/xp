# Activation readiness 只由激活自身建立的事实决定

- Status: accepted

## 背景

托管 TLS 回落的 readiness（`managed_tls_fallback_ready`）曾被 deploy、runtime switch、
upgrade 和 rollback 当作激活门的一部分。该值在 XP 启动时由 canary 是否成功建立一次性
派生：缺少 Cloudflare API token、ACME 瞬时失败或 access host 未配置都会使它为 false，
且进程生命周期内不再变化。结果是无 token 节点升级的 45 秒轮询永远失败，回滚又因同一
条件失败，最后两个服务都被停止；升级门（`Some(true)`）与回滚门（`!= Some(false)`）
对同一响应判定也不一致。

## 决定

1. Activation readiness 只由本次激活自身建立的事实决定：control 协议的 active
   generation（listener 已绑定并激活）。deploy、runtime switch、upgrade 和 rollback
   使用同一个谓词。
2. `managed_tls_fallback_ready` 降级为能力上报；未就绪时附带 ≤512 字节的
   `managed_tls_fallback_reason`（控制字符替换，截断带省略号），只用于诊断。该值不得单独
   使激活操作失败或触发回滚。字段为 additive 可选：旧 proxy 忽略它，新 XP 读取旧 snapshot
   时缺失视为未知，因此不 bump `CONTROL_PROTOCOL_VERSION`。
3. 恢复后的 runtime pair 服务已 ready、但 native snapshot 未 active 时，保持 `xp` 与
   `xp-proxy` 运行，报告 `rollback_failed` 与最后一次 control Status；不得仅因该条件
   使节点停留在全部服务 inactive。

## 取舍

把外部派生能力留在门里能在升级时捕获 canary 回归，但会把 ACME/token 的瞬时状态变成
升级失败源，且该门在单次进程内不可收敛。选择可用性：降级状态通过 Status、警告日志和
既有 canary 状态上报，而不是阻断升级。deploy/switch 的 fail-closed 停止语义保持不变。

## 备选方案

- 升级前抓 fallback 基线，仅在 `Some(true) → 非 Some(true)` 时失败：能捕获回归，但升级
  仍可能因与二进制无关的瞬时 ACME 失败回滚；放弃。
- 统一门为 `!= Some(false)`：只是把不对称反向，`Some(false)` 仍失败，问题不变。
