# 节点与用户 Traffic 统计演进历史（#r26nc）

> 这里记录影响长期理解的关键演进；规范正文仍以 `./SPEC.md` 为准。

## Decision Trace

- 2026-07-28: 将 Node 与 User Traffic 统一为 UTC 时间轴；保留 49 小时五分钟
  rollup 与 90 天 daily rollup，取消 hourly rollup。
- 2026-07-28: 使用共享 Xray counter delta 同时更新节点和用户-节点统计；周期总览
  使用恒定空间的当前周期累加器。
- 2026-07-29: 采样缺口不再跨桶差分；用户 fan-out 按 UTC 桶时间对齐并在任一节点
  缺失时保持 null，删除用户时向集群节点清理本地历史。
- 2026-07-30: 将 Traffic 与 TCP 的 SVG tooltip palette、虚线 axis pointer 和静态
  line emphasis guard 收敛为共享底座；保留 IP usage 的跨视图联动语义，不将其降级为
  静态 hover。
- 2026-07-30: palette 在恢复持久化主题后于绘制前重算，避免首屏沿用根节点切换前的
  CSS token 颜色。
- 2026-07-30: 视觉证据从带有截图装饰风险的 standalone 组件画布切换为 Node details
  完整页面 Storybook fallback；使用真实 hover 和原生移动端 section select，避免人为色框。
- 2026-07-30: tooltip formatter 移除硬编码最小宽度，改为受容器约束的首选宽度；Traffic
  与 TCP 都通过 320px 真实 pointer-hover 验证，避免 ECharts 外层 confine 无法约束内部内容。
- 2026-07-30: TCP tooltip 与 Traffic 对齐启用 ECharts `confine`；响应式内容宽度不替代
  tooltip 的定位约束。
- 2026-11-29: 采样来源不再写死 Xray（issue #518）。节点按 Ingress Runtime 选择 Traffic
  Source：`xp-proxy` 经 control socket 上报按 membership 累计值。采样状态（active /
  unavailable / unsupported）随记录持久化并在 API 暴露，采不到时不再产出零值桶。
  baseline 记录来源，切换 runtime 只重置一次并报一条 `traffic source changed`。
  见 ADR 0039。
- 2026-11-29: Traffic Sample 的范围改由数据面声明的 Traffic Scope 决定（issue #532）。
  `xp-proxy` 未覆盖的 SS2022 membership 不再产生 `complete=true` 的零桶；scope 缺口以已计数
  下界、`partial=true` 和按 endpoint 聚合的 warning 呈现，Sampling State 保持 `active`。
  历史桶不回填。见 ADR 0040 / 0041。

## Key Reasons / Replacements

- 本 spec 扩展既有 `node-history-fallback` 节点历史 fallback 的 daily 数据来源，但不改变 runtime fallback 的职责。
- ECharts tooltip 默认样式与 CSS token 字符串不能作为 SVG 主题契约；新静态图表
  必须使用共享 palette、tooltip surface 和 emphasis guard，并通过真实 pointer hover
  证明路径仍可见。

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
- `../node-history-fallback/HISTORY.md`
- `../../solutions/web/echarts-svg-tooltip-theming-hover-stability.md`
