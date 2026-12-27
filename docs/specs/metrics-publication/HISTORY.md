# History

- 本主题把 Resource Monitoring 的只读出口从“仅管理面 JSON”扩展为“管理面 JSON + 只读抓取”。
- 主题边界与 ADR 0046 同步建立。

## 变更记录（Change log）

- 2026-12-15: 创建主题，冻结 scrape 端点、指标命名、有界标签、凭据与错误码语义。
- 2026-12-27: 按 ADR 0054 扩展 `/api/metrics` 的有界历史/状态指标族，并新增
  `/api/metrics/endpoints`、`/api/metrics/monitors` 与 `admin.metrics-scrape-history-v1`
  多路径目标；`metrics_path` 目标标签区分同一节点的抓取路径。
- 2026-12-15: 修订 `resource-monitoring`、`node-service-observability`、`node-history-fallback`
  三处 Non-goals，各自保留原有黑名单并只为本主题的有界只读抓取出口加例外；三处继续禁止外部
  TSDB、Loki、云监控与采集器托管，抓取出口只发布当前 Resource Sample。
- 2026-12-15: 落地 M1-M3 与 `xp-ops metrics-token`；三处部署形态验证与资源门禁仍未执行。
  渲染只读进程内快照，凭据摘要缓存 60 秒，未配置时端点 404 且节点不上报能力。
- 2026-12-17: 执行 M4。三种部署形态的端点可达性成为 CI 常驻门禁：容器形态跑在
  `docker-smoke` 的官方镜像上，systemd 形态用 transient 服务单元与
  `EnvironmentFile=-/etc/xp/xp.env`，OpenRC 形态在 `debian:trixie` 里用 `supervise-daemon`
  拉起 `docs/ops/openrc/xp-wrapper`；三者共用
  `.github/scripts/metrics_endpoint_gate.sh`，
  断言 200/401、无浏览器 CORS、`Cache-Control: no-store`、响应体 ≤ 13824 字节与目标目录
  形状。128 MiB/no-swap `resource-evidence` 门禁以该 commit 的 SHA 运行。
- 2026-12-17: 修正实现记录：`mount` 上限是 128 字节原文（转义后上限 265 字节），单次响应
  冻结上界是 13824 字节，此前记录写成 256 字节。
  抓取负载本身尚未纳入 attestation 的工作负载集，作为已知边界写入实现记录。
- 2026-12-17: 写入端与运行时对齐：`xp-ops metrics-token set --hash` 拒绝本 build 无法校验的
  PHC（短 salt/digest、不支持的 Argon2 版本或超出 profile 上界），同时接受文档承诺的更便宜
  in-profile 哈希；管理凭据继续要求精确的 `m=4096,t=3,p=1`。契约与 SPEC 补记“只有可校验的
  PHC 才算已配置”，`show` 按运行时语义取最后一次赋值。
