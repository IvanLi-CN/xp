# ADR 0041：Traffic Scope 缺口使用 lower bound 而不是 gap

- Status: proposed

## 背景

一旦承认 **Uncounted Membership**，存在两种呈现：把受影响桶置 null（沿用采样失败的 gap
语义），或把已计数 membership 的求和作为下界返回。`xp-proxy` 节点上的 SS2022 membership
会让前者把该节点全部 VLESS 流量也抹成断线，正是本次要修复的“不可见”。

## 决定

- 桶的字节值与完整性正交：`None` 表示未知（采样失败），`Some + complete=false` 表示
  **Traffic Lower Bound**（Traffic Scope 不完整）。
- 存在 Uncounted Membership 时，节点与用户桶返回已计数部分的求和，`complete=false`；
  report `partial=true`，并按 endpoint 产生 warning。
- 用户在该节点的全部 membership 都未计数时，下界为 `Some(0)` + `complete=false`。
- VLESS 等已计数 membership 的无流量仍是真零（`Some(0)` + `complete=true`）。
- 采样失败（`unavailable` / `unsupported`）仍使用 null 点，不用下界。
- 已保留的历史桶不回填；只有升级后的新采样体现 scope 缺口。
- Web 只在 report 级展示 partial 与 warning，不为 lower-bound 点引入独立样式。

## 考虑过的备选

- **null gap。** 拒绝：会让存在 SS2022 membership 的 `xp-proxy` 节点整条节点曲线断线，
  已计数的 VLESS 流量也不可见。
- **历史回填。** 拒绝：当前 scope 不能证明历史时段的 scope，会污染本来真实的桶。
- **点级虚线/空心样式。** 拒绝：阶梯面积图的分段样式与 SVG 主题测试成本高，report 级提示
  已能表达不完整性。

## 后果

- HTTP contract 允许 `bytes + complete=false` 的点；客户端必须展示数值并同时显示 partial。
- summary/cycle 总量在 scope 不完整时是下界，不是精确总量。
- scope 缺口按 bucket 持久化 warning，历史窗口仍能解释当时的 partial。
