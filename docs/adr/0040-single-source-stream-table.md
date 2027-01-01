# 源流表与可重置流白名单的唯一来源

- Status: accepted

注：`history_repository` 源流表已随 ADR 0062 移除；本记录仅保留历史决定。

## 背景

`schema → stream` 的映射与「哪些流可以被显式重置」原本各有多份副本：

- `replica/runtime/receive.rs`、`replica/runtime/source.rs`、`worker/backfill.rs`
  各有一份 schema 映射表。
- `http/history_repository/stream_reset.rs` 有一份可重置流白名单，
  `replica/runtime/source_reset.rs` 另有一份重新推导同一集合的谓词。

副本已经真实漂移：`worker/backfill.rs` 的表漏了 uptime 的 schema，
使一条被隔离的 uptime 流「可重置但不可 backfill」。文档也与其中一份副本矛盾
（ops README 与 IMPLEMENTATION 曾写 `tombstone` 不支持，代码却接受）。

## 决定

- `replica/runtime/receive.rs::source_stream_for_schema` 是唯一的 `schema → stream` 定义。
  其他模块通过 `pub(crate) use` 复用它，不再各自维护表。
- `replica/source_streams.rs::is_resettable_source_stream` 是唯一的可重置流定义。
  它从 `KNOWN_SCHEMAS` 推导，并额外接受 `tombstone`（墓碑不是 schema，沿用被删除记录的
  schema id），拒绝空名与任何 `*-backfill-*`。接收方隔离写入与
  `/_internal/history-repository/stream-reset` 端点都调用它。
- `KNOWN_SCHEMAS` 提升到 `pub(crate)`，作为上述推导的输入。
- 测试 `resettable_source_streams_are_exactly_the_known_schema_streams_plus_tombstone`
  遍历 `KNOWN_SCHEMAS`，要求每个 schema 都映射到一条可重置流；新增 schema 时漏改会让它失败。

## 代价与兼容性

- peer backfill 现在也能识别 uptime 与 `tombstone.v1`。其输入页由
  `historical_source_backfill_records` 产出，目前只包含 `runtime.v1`、`traffic.v1`、
  `path_health.v1`、`connections.v1`、`ip_usage.v1`，因此现有行为不变。
  这是有意接受的收益：将来这些流进入老页面时会正确映射，而不是报
  `peer history has an unsupported source schema`。
- 代价是 backfill 不再有「更保守的独立表」。若需要限制其输入集合，应在采集器
  （`historical_source_backfill_records`）而不是映射表上限制，使边界只有一处。
