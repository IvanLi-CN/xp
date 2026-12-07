# 资源导航父行交互主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整 ADR 取舍保留在 `docs/adr/`。

## Lifecycle / Compatibility

- 主题于 2026-12-06 新建，首次把主侧栏父行的点击语义写成独立契约。
- 与 `docs/specs/scroll-containers` 分工：本主题只定义父行的点击与展开语义，
  子项列表的滚动模型仍归滚动容器规范。
- 兼容性：不改变任何后端接口与 URL 结构；只改变父行点击后的展开结果，因此没有接口兼容窗口。

## Replacements / Background

- 背景：父行只有按钮能展开/折叠，且停在 section 索引页时该 section 是收起的；
  管理员点击标签后侧栏收拢，与其“进入该分类”的意图冲突。
- 未新增 ADR：这是可逆的交互口径调整，且与端点 Panel 合并同一批交付，
  理由已记录在本主题与 `docs/specs/endpoint-detail-tabs`。

## Related Changes

- 2026-12-07：新建主题 Spec、IMPLEMENTATION 与 HISTORY；`ResourceNavigation` 的默认展开改为
  索引页或子路径，父行点击改为“展开 + 导航”，展开/折叠按钮只切换且不导航。
- 2026-12-07：细化展开/折叠按钮语义——对当前页所属 section 只切换展开，
  对其他 section 则导航到其索引页并展开，使侧栏展开项始终与当前页面一致。

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
