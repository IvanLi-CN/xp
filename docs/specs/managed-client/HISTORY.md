# 托管客户端与端点集合投影历史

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
