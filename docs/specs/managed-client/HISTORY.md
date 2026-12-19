# 托管客户端与端点集合投影历史

## 2026-12-16：设备视图接到管理页

- 用户详情页新增 `Devices` 标签页，读取 `GET /api/admin/users/{user_id}/devices`。
- 空列表按成功状态展示，并说明登记只在本节点内存里；节点重启后设备在下一次拉取时回来。
- 设备列表与其他只读列表一样进离线快照，所以页面上“在线打开一次即可离线查看”的说法成立。
- Storybook 的 API mock 增加同一路由与合成设备，故事 `DevicesTab` 断言渲染结果。

## 2026-12-16：第三轮收敛与实现

- 三条未决全部收敛：`generation` 取内容摘要（不为它新增集群状态）、设备登记有界且只在进程内
  （集群快照是 Raft 状态）、验收门禁分四层。
- 新增 `REQ-MC-EMPTY`：投影是集合的权威答案，空集合是成功状态；成员关系消失时选择按策略顺序
  回退，不再让整次拉取失败。
- 服务端：`/api/sub/{token}/xp-client` 投影、设备登记与 `/api/admin/users/{id}/devices`；
  订阅处理器整块从 `src/http/mod.rs` 移到 `src/http/subscription_routes.rs`（原文件已到
  `source_lines` 预算上限）。
- 客户端：`config.json` 新增 `projection` 策略块、投影解析、空集合停 core 与恢复后重启 core、
  拉取带设备头。
- 夹具：`fixtures/projection-v1.json` 由服务端键集合断言与客户端解析断言共用。
- 更正第一轮的两处判断：`JsonSnapshotStore` 属于 Raft 状态，设备记录不能“随它落盘”；按节点的
  quota 写接口已废弃（`410 gone`），因此 `quota{}` 改报节点周期预算，不报每用户配额。

## 2026-12-16：主题建立

- 起因：`openwrt-client` 的阶段表里有一行“S5 节点精益模式”，但全仓库只有三处提到它，且都写着
  “不在本主题内”——名字进了仓库，内容没进。
- 三轮设计收敛：范围与三条互斥读法（托管消费端 / 集群节点记录 / 自己当入口）、控制面交付什么、
  Web 可见性、与 Mihomo 订阅的关系、凭据归属、文档落点；第二轮定入口形态、响应契约、策略范围、
  设备身份、失败语义、规范名与版本通道边界。
- 结论：[ADR 0053](../../adr/0053-managed-client-is-not-a-cluster-node.md) 把托管客户端定义为订阅
  消费者而非集群节点；术语进 `GLOSSARY.md`（`Managed Client`、`Managed Client Device`、
  `Endpoint Projection`）。
- 顺带修正 `openwrt-client/SPEC.md` 的一处事实错误：那里写着“现有订阅凭据是全局管理员级 token”，
  实际是按用户的 `subscription_token`，只读、可轮换，且 `admin_auth` 只包住 `/admin`。
