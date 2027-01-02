# ADR 0054：客户端路由模式与 Mihomo 风格规则引擎

## 状态

Accepted（2026-12-19）。约束 `xp-client` 的三模式路由、规则解析、DNS 域名关联与订阅规则导入。第 6 条由
[ADR 0062](0062-client-mihomo-dns-and-sniffing.md) 取代；第 2 条中 `Reject` 在读取首包前关闭的约束由 ADR 0062 收窄
（嗅探实际执行时可先读取嗅探字节；未开启、地址跳过、失败缓存跳过或协议/端口不适用时保持首包前关闭）；其余决定继续有效。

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
   原快照。`direct` 与不解析到需要拨号目标的规则集允许不配置可用端点。
2. **直接拨号与拒绝**：`Direct` 由 core 直接建立 TCP 连接到目标地址（有 `wan_iface` 时
   `SO_BINDTODEVICE`），从主路由表经 WAN 出站，不经过 `xp-transport` 池，也不回流 TUN；
   `Reject` 在读取首包前关闭会话，不建立出站；`REJECT-DROP` 与 `REJECT` 等价，采用同一
   关闭语义。打包侧的路由规则无需调整。
3. **规则语言范围**：支持 `DOMAIN`、`DOMAIN-SUFFIX`、`DOMAIN-KEYWORD`、`DOMAIN-WILDCARD`、
   `DOMAIN-REGEX`、`IP-CIDR`、`IP-CIDR6`、`IP-SUFFIX`、`SRC-IP-CIDR`、`SRC-IP-CIDR6`、
   `SRC-IP-SUFFIX`、`DST-PORT`、`SRC-PORT`、`NETWORK`、`IN-TYPE`、`AND`、`OR`、`NOT` 与
   `MATCH`、`RULE-SET`、`GEOIP`/`SRC-GEOIP` 与 `PROCESS-NAME`，接受 `no-resolve`/`src` 参数；
   `MATCH` 必须位于合并规则末尾（本地 `MATCH` 之后的订阅规则跳过并诊断），无 `MATCH` 命中时
   规则模式兜底为 `DIRECT`。`GEOSITE`、`IP-ASN`、`UID`、`DSCP`、`IN-USER`、`IN-NAME`、
   `REMATCH-NAME`、`SUB-RULE` 等暂不支持并给出诊断。规则数量上限按档位 4096/1024、单行 512 字节、
   provider 单行同限、逻辑嵌套上限 16、诊断上限 64。
4. **策略组与规则目标**：实现 Mihomo 风格的 `proxy_groups`（`select`、`url-test`、`fallback`、
   `load-balance`）与内置 `GLOBAL` 组；成员可引用端点、其他组或 `DIRECT`/`REJECT`/`REJECT-DROP`/`PROXY`，
   禁止环和未知成员。`select` 选择持久化在 `group_selections` 并热生效；规则目标可以是策略组
   名、端点名或 `DIRECT`/`PROXY`/`REJECT`/`REJECT-DROP`。`PROXY` 保留为当前选中端点别名，
   订阅中的未知目标仍归一为 `PROXY` 并写入诊断。core 后台按组的 `url`/`interval`/`timeout`
   经成员隧道探测测试 URL 主机的 TCP 端口，健康记录按 `(endpoint, url)` 隔离；`url-test` 选
   健康且延迟最低的成员并尊重 `tolerance`（首次没有运行时 current 时直接选最低延迟成员，
   `tolerance` 只对已建立的运行时 current 生效），`fallback` 选首个健康成员，`load-balance` 仅支持
   `round-robin` 轮询健康成员；`url-test` 无健康数据或全部不健康时保留可用运行时 current，
   否则取首个可用成员；`fallback`/`load-balance` 回退到成员顺序；组无法解析到可用
   成员时 fail-closed 为 `REJECT`，不回落 `DIRECT`；`relay` 链式组不支持。
5. **规则来源与失败语义**：本地规则 `routing.rules` 严格校验、错误拒绝保存；Mihomo profile 的
   `rules:` 导入为 `routing.subscription_rules`，不支持/非法行跳过并进入诊断，不使订阅失败。
   生效顺序为本地规则、订阅规则、隐式 `DIRECT`。订阅刷新成功才替换订阅规则，失败保留旧集合
   与旧规则；Mihomo profile 顶层 `mode` 导入到 `routing.mode`。`rule-providers`（`classical` /
   `ipcidr` / `domain`）与 `geoip` 表在导入/刷新时拉取并持久化，provider 单行错误进入诊断；
   集群投影不携带路由规则（遵守 managed-client 契约）。
6. **域名关联与 DNS 路径**：域名规则只使用本地 DNS 解析器从上游答案建立的 `IP → 域名` 关联，
   带 TTL 与容量上限，不实现 SNI/HTTP Host 嗅探；直接 IP、DoH/DoT 或未经过本客户端的域名没有
   关联，只能匹配 IP/端口规则。DNS 请求本身不参与规则：`global` 经 `GLOBAL` 选中成员、有
   端点的 `rule` 经当前选中端点，在隧道内 TCP 访问 `dns.upstream`；`direct`（及无池的规则集）
   经 WAN TCP 直连同一上游；`GLOBAL` 解析为 `REJECT` 或无可用成员时 DNS 返回 `SERVFAIL`，
   不得回退 WAN。实际 DNS 端点改变时清空 DNS 缓存与映射，仅切换规则或新增不相关
   端点池时保留。
7. **配置兼容与降级**：保持 `schema_version: 1`，新增可选 `routing` 字段；旧 core 会忽略该
   字段，因此非 `global` 模式降级回不识别路由的构建前必须恢复默认配置。管理 API 增加
   `GET /api/status.routing`、`GET /api/routing` 与 `PUT /api/routing`，页面参考 Zashboard 提供“策略”/“规则”
   视图、模式分段选择、策略组筛选/收起与选择卡片（`select` 组成员点击即切换，非 `select`
   组只读展示）；策略内规则保持 Mihomo 原文编辑，不提供图形化逐条规则配置器。

> 第 6 条由 [ADR 0062](0062-client-mihomo-dns-and-sniffing.md) 取代：域名规则使用 `RuleHost`（嗅探 Host 优先，其次恢复/协议
> Host），DNS 上游默认直连并按 `DefaultResolver`/`DirectHostResolver`/`ProxyServerHostResolver` 分流，TUN 与本地混合代理
> 在规则匹配前执行 `preHandle` 与 TCP TLS/HTTP 嗅探；`fake-ip` 恢复后目的 IP 清空，`redir-host` 映射与 TTL 解耦。第 2 条中
> `Reject` 在读取首包前关闭的约束在嗅探实际执行时由 ADR 0062 收窄为可先读取嗅探字节（包括随后被 `skip-domain` 拒绝替换的情况）。
> 第 6 条中 DNS 配置重载改为清空应答缓存并保留映射/fake-ip 池，仅代理端点切换时清空缓存与映射。

## 后果

- 规则引擎与路由决策都在 core 进程内，无新增权限；provider 与 GeoIP 数据由 daemon 在订阅
  导入/刷新时拉取并写入配置，core 只读继承快照，不自行联网下载。
- 策略组与规则已覆盖 Mihomo 的命名、成员引用、`GLOBAL`、手动选择、`RULE-SET`/`GEOIP`/
  `PROCESS-NAME`、classical/ipcidr/domain provider 与 TCP 健康探测；仍未实现 `GEOSITE`、
  `relay` 链式组、`SUB-RULE` 执行、`consistent-hashing`/`sticky-sessions` 与完整 HTTP 探测。
- 配置降级不是无代价的：在非 `global` 模式下换回不支持 `routing` 的 core 会静默退回全局代理，
  运维文档必须明确先恢复 `global` 或兼容配置。
