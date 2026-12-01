# History

- 2026-11-25: 新增全命名空间连接历史合同。采样从入站监听端口扩大到所有 `ESTABLISHED` TCP
  socket，并按 `inbound`、`control_plane`、`outbound_runtime`、`outbound_other` 分类；
  total 是同一采样过程四类之和，`truncated` 或类别未观测时为下界。节点本地保留 1m/5m 7 天，
  Repository 只保留 90 天 daily，并使用专用 History Stream。
- 扩展并取代 `node-tcp-connection-count` 的端点求和展示语义；入站采样口径仍被引用。
- 保留旧 admin 响应字段与 `connections.v1` payload；混合版本按 target/repository capability
  降级。endpoint 删除用 Raft-backed registry 过滤 subject，历史 total/classes 不可变。
- 2026-11-26: 不引入 endpoint 级仓库 tombstone；record 前缀删除无法表达 subject 级语义，
  subject 可见性完全由 `deleted_endpoints` registry 在查询期决定。
- 2026-11-26: M1 implemented: full-site classifier with runtime UID/control listeners, SQLite
  1m raw, and one-shot legacy import. 5m/daily rollups, history delivery, API, and UI remain.

## 24h/7d peer 读的 body 预算

`GET /api/admin/nodes/{node_id}/tcp-connections` 的 24h/7d 路径由目标节点返回，响应可达 1 MiB
以上（`total` 1439 点、四个类别、`per_endpoint_series` 与 `subjects` 合计约 1.0 MiB）。

此前该 peer 读只给 3 秒总预算，而 Mesh 关闭时签名公网回落传输 1 MiB 需要 4–7 秒，body 在
3 秒处被截断，`response.json()` 报 `error decoding response body`，节点详情 `TCP connections`
标签页在非本机节点上始终为空。同形状的 `ip-usage`（约 71 KB）只需 0.6–0.7 秒，因此只有大响应
失败。

现在普通内部读的预算只约束 admission 与首字节（10 秒），签名响应头验证后由独立 60 秒 body
lease 接管。验收时在受管节点上确认非本机节点的 `TCP connections` 标签页返回完整历史；
具体节点标识与桶数只保留在仓库外的私人运维记录中。

## 响应体积与列式编码（#546）

24h/1m 响应实测（生产节点）2.10 MB / 9–21 秒，7d/5m 1.57 MB / 12.6 秒；`subjects` 占 48%，面板
只读 `point.max`。新增 `series=compact` 列式投影与 `admin.node-tcp-connections-compact-v1`
capability：桶网格只发一次，每条 series 用稀疏 `at[]` 索引加平行值列，1m 只发 `max`；默认
旧形状逐字节不变（含 `per_endpoint_series` 的逐分钟补零）。compact 形状下
`per_endpoint_series` 按分辨率归并取桶内 `max`，7d 每端点由 10,080 个分钟点降为约 2,016 个
5m 桶。24h/7d fan-out 同时补上 `resolution`/`class`/`endpoint_id`/`subjects_limit`/`series`
的转发，此前远端视图会静默忽略过滤。该测量来自 64 KiB subject 页限尚未强制的构建。

实现已落地：`series=compact` 由与 legacy 相同的 `HistorySnapshot` 生成，`series` 只接受
`compact`，其他值返回 `400`；24h/7d fan-out 转发全部查询参数并把目标 payload 原样透传。
同一夹具（13 条稠密 series，比生产节点更重）实测：24h 从 2,317,362 B 降到 106,358 B，
7d/5m 从 3,243,869 B 降到 349,326 B；生产节点的 legacy 体积见本节首段。

压缩与 peer 预算重标定不在本变更内：`tower-http` 仍未启用响应压缩，#543 提高的是所有 peer
读共享的预算（首字节 90 秒、body lease 180 秒），需在 compact 落地后按实测重新标定。
上一节所述的首字节 10 秒 / body lease 60 秒与 1.0 MiB 体积已被 #543 与本次测量取代。
