# History

- 本主题把 Resource Monitoring 的只读出口从“仅管理面 JSON”扩展为“管理面 JSON + 只读抓取”。
- 主题边界与 ADR 0046 同步建立。

## 变更记录（Change log）

- 2026-12-15: 创建主题，冻结两个端点、指标命名、有界标签、凭据与错误码语义。
- 2026-12-15: 修订 `resource-monitoring`、`node-service-observability`、`node-history-fallback`
  三处 Non-goals，把禁止范围收窄为“无限制指标平台”。
