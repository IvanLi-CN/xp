# ADR 0054：客户端路由模式与 Mihomo 风格规则引擎

## 状态

Accepted（2026-12-19）。约束 `xp-client` 的三模式路由、规则解析、DNS 域名关联与订阅规则导入。

## 背景

`xp-client` 原本只有一条固定路径：LAN 流量进 TUN、经 smoltcp 后全部送往当前选中的端点。实际
的 Mihomo 类路由器客户端需要 `global`、`rule`、`direct` 三种模式，并允许用域名、IP 与端口规则
决定每个新连接走代理、直连还是拒绝。

实现必须保持既有边界：OpenWrt 打包侧独占 `ip rule`、`table 100`、防火墙与 dnsmasq；core 不碰
路由表；单端点选择与 `xp-transport` 的池保持原样；控制协议只传配置快照与状态。

## 决定

1. **模式语义与交互**：配置新增可选 `routing` 块，`mode` 取 `global` / `rule` / `direct`，
   缺省 `global` 以兼容旧文档。三模式都在 core 内由 `PolicyRouter` 决定每个新流；模式/规则
   变化通过控制协议 `Prepare` / `Activate` 热生效，不重启 core、不重建 TUN，已建立流继续使用
   原快照。`direct` 与没有 `PROXY` 目标的规则集允许不配置可用端点。
2. **直接拨号与拒绝**：`Direct` 由 core 直接建立 TCP 连接到目标地址（有 `wan_iface` 时
   `SO_BINDTODEVICE`），从主路由表经 WAN 出站，不经过 `xp-transport` 池，也不回流 TUN；
   `Reject` 在读取首包前关闭会话，不建立出站。打包侧的路由规则无需调整。
3. **规则语言范围**：首版支持 `DOMAIN`、`DOMAIN-SUFFIX`、`DOMAIN-KEYWORD`、`IP-CIDR`、
   `IP-CIDR6`、`DST-PORT`、`MATCH`，接受 `no-resolve` 后缀；`MATCH` 只能位于同一列表最后，
   无 `MATCH` 命中时规则模式兜底为 `DIRECT`。`DOMAIN-REGEX`、`GEOIP`、`GEOSITE`、`RULE-SET`、
   `PROCESS-NAME/PATH`、`AND/OR/NOT` 等暂不支持并给出诊断。规则数量上限 4096、单行 512 字节、
   诊断上限 64。
4. **规则目标**：支持 `DIRECT`、`PROXY`（当前选中端点）与 `REJECT` / `REJECT-DROP`。Mihomo
   订阅中的代理组或代理节点名归一为 `PROXY`，原标签写入诊断；首版不支持规则按名字选择其他
   端点，也不实现 proxy-groups、负载均衡或健康检查。
5. **规则来源与失败语义**：本地规则 `routing.rules` 严格校验、错误拒绝保存；Mihomo profile 的
   `rules:` 导入为 `routing.subscription_rules`，不支持/非法行跳过并进入诊断，不使订阅失败。
   生效顺序为本地规则、订阅规则、隐式 `DIRECT`。订阅刷新成功才替换订阅规则，失败保留旧集合
   与旧规则；集群投影不携带路由规则（遵守 managed-client 契约）。
6. **域名关联与 DNS 路径**：域名规则只使用本地 DNS 解析器从上游答案建立的 `IP → 域名` 关联，
   带 TTL 与容量上限，不实现 SNI/HTTP Host 嗅探；直接 IP、DoH/DoT 或未经过本客户端的域名没有
   关联，只能匹配 IP/端口规则。DNS 请求本身不参与规则：`global` 与有端点的 `rule` 经隧道 TCP
   访问 `dns.upstream`，`direct`（及无池的规则集）经 WAN TCP 直连同一上游；端点替换时清空 DNS
   缓存与映射，仅切换模式/规则不清空。
7. **配置兼容与降级**：保持 `schema_version: 1`，新增可选 `routing` 字段；旧 core 会忽略该
   字段，因此非 `global` 模式降级回不识别路由的构建前必须恢复默认配置。管理 API 增加
   `GET /api/status.routing` 与 `PUT /api/routing`，页面使用模式三态控件与原始规则文本框，
   不做逐条结构化规则构建器。

## 后果

- 规则引擎与路由决策都在 core 进程内，无新增权限、无外部数据库或 provider 下载；配置仍由
  daemon 持有，core 只读继承快照。
- 规则模式不提供完整 Mihomo 能力集，特别是 `GEOIP`/`GEOSITE`/`RULE-SET` 和 proxy-groups；
  用户需要在这些能力前使用本主题之外的实现，或等待后续扩展。
- 配置降级不是无代价的：在非 `global` 模式下换回不支持 `routing` 的 core 会静默退回全局代理，
  运维文档必须明确先恢复 `global` 或兼容配置。
