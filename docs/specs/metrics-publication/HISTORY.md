# History

- 本主题把 Resource Monitoring 的只读出口从“仅管理面 JSON”扩展为“管理面 JSON + 只读抓取”。
- 主题边界与 ADR 0046 同步建立。

## 变更记录（Change log）

- 2026-12-15: 创建主题，冻结两个端点、指标命名、有界标签、凭据与错误码语义。
- 2026-12-15: 修订 `resource-monitoring`、`node-service-observability`、`node-history-fallback`
  三处 Non-goals，各自保留原有黑名单并只为本主题的有界只读抓取出口加例外；三处继续禁止外部
  TSDB、Loki、云监控与采集器托管，抓取出口只发布当前 Resource Sample。
- 2026-12-15: 落地 M1-M3 与 `xp-ops metrics-token`；三处部署形态验证与资源门禁仍未执行。
  渲染只读进程内快照，凭据摘要缓存 60 秒，未配置时端点 404 且节点不上报能力。
