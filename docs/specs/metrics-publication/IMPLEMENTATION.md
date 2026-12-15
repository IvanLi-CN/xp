# Implementation

## Current State

- 本主题尚未开始实现：两个端点、scrape 凭据、能力上报与 `xp-ops` 命令都未落地。
- 现有 Resource Monitoring 的采样、Rollup、`/api/admin` 快照与 History 投递不受影响。

## Recorded Delivery State

- Status: 未开始
- Created: 2026-12-15
- Last: 2026-12-15

## 实现里程碑（Milestones / Delivery checklist）

- [ ] M1: `/api/metrics` 渲染器 + 指标族单元测试（含缺测省略与 capability 映射）
- [ ] M2: scrape 凭据校验、摘要缓存与 404/401/503 错误语义
- [ ] M3: `/api/metrics/targets` 目标目录、能力上报与地址去重
- [ ] M4: `xp-ops` 凭据设置/轮换、三种部署形态验证、接入文档与 dashboard 资产
