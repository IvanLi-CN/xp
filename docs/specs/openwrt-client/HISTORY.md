# OpenWrt 客户端与网页管理面历史

## 2027-01-01：Mihomo DNS、域名还原与嗅探合同对齐（ADR 0062）

- 新增 [ADR 0062](../../adr/0062-client-mihomo-dns-and-sniffing.md)，取代 ADR 0049 第 3/4 条、第 6 条引导解析路径、第
  7 条与 ADR 0054 第 6 条及第 2 条中的 `Reject` 时序约束；同步 `openwrt-client` 与 `desktop-mobile-client` 的
  SPEC/IMPLEMENTATION/HISTORY 及 `GLOSSARY.md`。
- `REQ-DNS` 更新为 Mihomo 对齐契约：上游 DNS 默认直连并受 `SocketProtector` 保护、`nameserver`/`fallback`/
  `fallback-filter`/`nameserver-policy` 分流、`respect-rules` 与 `#RULES`/`#<proxy>`（代理上游强制
  DNS-over-TCP）、**Default Resolver** / **Direct Resolver** / **Proxy Server Resolver** 三角色、
  `enhanced-mode`（`fake-ip`/`redir-host`/`normal`）、映射与 fake-ip 池不随 TTL 过期、规则匹配前 TCP TLS/HTTP 嗅探与
  **Rule Host**/GEOIP 解析语义、DNS/嗅探热重载。
- 配置合同新增 Mihomo `dns`/`sniffer` 字段、`subscription.import_profile_network` 显式导入开关与
  `diagnostics.flow_decisions`；旧 `dns.upstream`/`dns.bootstrap_upstream`/`dns.cache_entries` 仅作为迁移输入
  （`bootstrap_upstream` 同时映射到 `nameserver`、`proxy-server-nameserver` 与 `direct-nameserver`），
  新文档只写新字段；旧 core 降级前需在 `dns` 中恢复 `upstream` 与 `cache_entries`（可选 `bootstrap_upstream`）。
- `REQ-PROFILE` 更新为 `dns.cache-max-size`、Redir-Host Mapping（4096/1024）、Fake-IP 池（1000/512）与嗅探失败缓存
  （128）上限；`PUT /api/config` 的 `restart_required` 不再包含 `dns`/`sniffer`。
- 实现已交付：DNS/嗅探对齐、解析器角色、热重载与诊断日志已落地，验证与差距记录见 IMPLEMENTATION.md。

## 2026-12-26：PR #587 六次评审整改

- 路由 API：`PUT /api/routing` 的 `selected` 与 `group_selections.GLOBAL` 双向同步，冲突请求拒绝；
  `GLOBAL` 指向策略组/内置目标时保留 `selected`。
- 健康探测：测试 URL 限制 `http`/`https` 并拒绝回环、私网、链路本地、CGNAT 与保留地址；
  下一轮 interval 从探测完成时间起算，避免长探测立即重跑。
- 规则解析：严格模式拒绝 `AND`/`OR`/`NOT` 顶层与嵌套子规则的尾部参数；宽松模式
  `DOMAIN-REGEX` 缺目标且尾 token 含正则元字符时进入诊断而非截断正则。
- 策略组：`__xp_direct__` 探测哨兵 ID 作为保留名拒绝；禁用模式单选框显示禁用态；
  routing e2e 要求 REJECT 以 curl 52/56 快速关闭，拒绝超时。
- 文档：补齐 `GET /api/routing` 字段、DNS 缓存清空条件、GLOBAL/selected 同步与探测 URL 合同。

## 2026-12-24：PR #587 五次评审整改

- 安全与解析：YAML alias 扫描覆盖 `---` 文档标记、flow `?` key 与块标量头注释；JSON
  projection 先识别再跳过 YAML 扫描；空 `DOMAIN-REGEX` 在逻辑子规则与 provider 行拒绝；
  嵌套逻辑规则正确跟踪各层 regex 转义/字符类；`RULE-SET,...,src` 中 `SRC-*` 匹配读取源地址/端口。
- 策略组与健康：动态组缺省测试 URL 为 `http://www.gstatic.com/generate_204`；按
  `(endpoint, url)` 去重并聚合最短 interval/最长 timeout；只探测已建池端点与 `DIRECT`，
  `DIRECT` 使用真实直接拨号健康记录；修复 tolerance 测试未真正建立 current 的缺口。
- 端点重映射：保留与新策略组同名的旧端点名引用；`REJECT`/`REJECT-DROP` 选择等价保留；
  本地逻辑规则切分跟踪转义与字符类，避免 regex 括号破坏目标重映射。
- 管理面：`/api/status.routing` 与 `/api/routing` 增加 `revision`；`PUT /api/routing`
  支持缺省字段、`group_selections` 合并与 `selected` 同步；策略、规则、选择分别提交，取消规则编辑
  重新拉取；动态组不把配置成员标为 current；异步刷新不抢回已移走焦点；登出后的旧 status 响应丢弃。
- 文档与门禁：修正 CI 门禁数量/列表与 `privilege-gate` 遗漏；同步 TTL 0、默认测试 URL、
  `DIRECT` 探测与 routing API 合同。

## 2026-12-23：PR #587 四次评审整改

- 刷新：配置锁不再跨 provider/GeoIP 网络解析持有；解析后重新检查订阅 URL；切换 feed 时按
  过滤后的可用端点判断 stale selection。
- 路由与 DNS：Global 模式不再强制构建未使用的 legacy selected endpoint；`GLOBAL` 解析为
  `REJECT` 或无可用成员时 DNS 返回 `SERVFAIL`；TTL 0 答案仍写入最小有界 Domain Association；
  修复 `RULE-SET,...,src` 误用目的域名匹配。
- 端点与规则：重映射保留同名换地址引用和稳定 endpoint ID，重复显示名统一 first-wins；本地
  规则引用的空组保留为 `REJECT` fail-closed；`PUT /api/routing` 回滚停止新启动的 core；修复
  lenient `DOMAIN-REGEX` 含空白/元字符目标与严格模式多余目标。
- 策略组与资源边界：`url-test` 无运行时 current 时直接选最低延迟成员，tolerance 仅作用于
  已建立 current；健康探测按组 interval 调度并保留每组 timeout；订阅 YAML 拒绝 anchor/alias，
  端点合计上限 4096，provider/GeoIP 总超时 120 秒，GeoIP 扫描上限 2000000 网络/30 秒。
- 管理页：模式/组/规则写入不再使初始加载失效；PUT 成功后的页面刷新失败不再误报未保存；规则
  编辑取消/保存后焦点回到编辑按钮；load-balance 当前标签按 strategy 展示。
- 文档与门禁：ADR 0054 定义 `REJECT-DROP`、DNS fail-closed 与 url-test tolerance 语义；
  SPEC/IMPLEMENTATION 更新 TTL 0、provider 边界与 DNS 端点清理；打包 README 修正 profile
  诊断描述；routing e2e 预清理遗留 rule/route。

## 2026-12-22：PR #587 评审整改

- 快照构建：动态策略组按任一成员可能被选中来建池，`select` 也按任一成员可能被回退选择建池；动态组
  中不可解析的成员跳过建池并由健康探测标为不健康，只有确定会拨号的端点解析失败才拒绝快照。DNS
  路径跟随实际 DNS 端点（`global` 用 `GLOBAL` 选中成员），`endpoint_key` 只绑定 DNS 端点；
  `Activate` 继承上一代 `HealthRegistry` 并唤醒健康任务。
- 策略组与健康：健康记录按 `(endpoint, url)` 隔离，DNS 解析与建连同享组 `timeout`，按批
  并发探测；拒绝首尾空格的组名；`load-balance` 仅接受 `round-robin`，其他策略编译报错。
- 规则与 provider：修正 `IP-SUFFIX` 为未掩码地址的低位前缀位匹配并支持 IPv6；实现 domain
  provider（精确、`.suffix` 仅子域、`+.suffix` 精确加子域、通配符）；`RULE-SET` 支持 `src`
  交换；provider 单行错误/超长行进入诊断而不中止导入；逻辑嵌套上限 16；`DOMAIN-REGEX` 保留
  逗号/括号/转义；GeoIP 合并相邻范围后按 524,288 个范围计数，原始上限 2,000,000。
- 订阅与缓存：`disable-udp` 按 Mihomo 字段名解析；纯文本 provider 按行读取；DNS 与 Domain
  Association 写入前清理过期项，避免短 TTL 的 MRU 项挤掉有效 LRU 项；被拒绝的流关闭后丢弃
  未读入站数据，避免占用连接槽直到 300 秒 idle timeout。
- 管理页：规则编辑器只在加载成功后进入，保存前强制加载；加载失败自动重试；模式保存期间禁用
  radio 并在结束时恢复已保存模式；模式/策略组/规则写入串行化，避免并发覆盖。
- 端点刷新重映射删除已消失端点引用（selection、member、default_selected），保留组名与保留
  目标；ADR 0054、SPEC、IMPLEMENTATION、GLOSSARY 与打包 README 同步修正。
- 二次评审：跳过解析失败的可选端点且不再被动态组选中；重映射 `selected` 与端点名称，空投影
  清理悬空组引用；嵌套组健康继承外层测试 URL，健康评估不推进轮询计数；拒绝保留目标与
  端点/策略组重名；修复逻辑嵌套限制与 `DOMAIN-REGEX` 括号切分；`IP-CIDR` 同时接受 IPv4/IPv6；
  GeoIP 增量合并并解码标准对象记录；provider 抓取增加数量/字节/条目上限；profile 来源 URL
  拒绝内网地址；健康探测双栈并发、支持取消；DNS 缓存仅在满时清理过期项；管理页保持端点 ID、
  外部变更后刷新详情、修复保存后按钮禁用与 legacy `PROXY` 展示。
- 三次评审：策略组无可用成员时 fail-closed 为 `REJECT`；`url-test` `tolerance` 使用运行时
  当前成员；`select` 组自身 `url` 不参与健康判定；half-close 不再丢弃 LAN 上传；导入 provider
  在配置锁外解析并保留 `selected` 重映射；刷新仅替换实际携带的策略字段并清理失效组选择；
  Mihomo 缺省 `proxy-groups` 视为空集合，share-link/投影同样校验保留名与空白名，非字符串
  filter 进入诊断；允许重复端点显示名；DNS 校验固定解析结果并受总超时约束；健康探测每批
  清理 resolver 缓存并在取消时补清；provider 并发抓取预留字节预算；GeoIP 重复规范化键报错；
  hard profile 规则上限错误包含字段/档位/上限；管理页修复并发加载、保存期间编辑、会话重置
  与焦点保持，补齐 active tab/selected tile 焦点环。

## 2026-12-22：规则提供器、GeoIP 与策略组健康探测

- `subscription.rs` 导入并持久化 Mihomo `rule-providers`（`classical` / `ipcidr` / `domain`）、
  `geoip` 表与 `sub-rules`；`routing.rs` 支持 `RULE-SET`、`GEOIP` / `SRC-GEOIP` 与
  `PROCESS-NAME`。订阅与 provider 规则宽松接受 `IP-CIDR` 中的 IPv6 以及无前缀的裸 IP
  （按 `/32` 或 `/128` 处理），本地规则仍保持严格语法校验。
- `policy_groups.rs` 增加共享 `HealthRegistry` 与组 `timeout` 字段；core 新增 `health.rs`
  后台任务，按策略组的 `url` / `interval` / `timeout` 经成员隧道探测测试 URL 主机的 TCP
  端口。`fallback` 选择首个健康成员，`url-test` 选择健康且延迟最低成员并尊重 `tolerance`，
  `load-balance` 在健康成员间轮询；无健康数据或全部不健康时回退到成员顺序。
- Mihomo profile 顶层 `mode` 导入到 `routing.mode`；线上订阅的 `mode: rule` 应用后直接进入
  规则模式，不再停留在默认 `global`。
- 线上 `?format=mihomo` 订阅解析验证：14 个端点、51 个策略组、52 条规则、38 个 rule-provider、
  3 个 sub-rule、`geoip.cn` 6383 条；规则编译 0 条诊断。
- 已知边界：`GEOSITE`、`IP-ASN`、`UID`、`DSCP`、`SUB-RULE`、`relay` 链式策略组未实现；
  `load-balance` 未实现 `consistent-hashing` / `sticky-sessions`；健康探测只做 TCP 建连，
  `max-failed-times` 未生效。

## 2026-12-21：Mihomo 策略组与规则扩展

- 新增 `policy_groups.rs` 与 `routing.proxy_groups` / `routing.group_selections`：实现
  `select`、`url-test`、`fallback`、`load-balance` 策略组与内置 `GLOBAL`，校验重名、保留名、
  未知成员、选择越界与环；规则目标解析为策略组名、端点名或 `DIRECT`/`PROXY`/`REJECT`。
  `global` 模式交给 `GLOBAL` 选中成员；快照为被引用端点建立独立传输池，`ResolvedTarget`
  在连接时解析具体端点。端点刷新按名称+地址重映射组选择。
- `routing.rs` 扩展 `DOMAIN-WILDCARD`、`DOMAIN-REGEX`、`IP-SUFFIX`、`SRC-IP-CIDR`、
  `SRC-IP-CIDR6`、`SRC-IP-SUFFIX`、`SRC-PORT`、`NETWORK`、`IN-TYPE` 与 `AND`/`OR`/`NOT`，
  支持 `no-resolve`/`src` 参数与端口范围；`FlowContext` 携带源地址/端口。
- `GET /api/routing` 返回 `proxy_groups` 与 `group_selections`；`PUT /api/routing` 接受并热应用
  策略组；管理页参考 Zashboard 提供“策略”/“规则”视图、模式分段选择、策略组筛选、全部收起/
  展开与策略组卡片（组名、类型、当前成员及元信息、成员网格），`select` 组成员点击即切换并
  立即持久化，非 `select` 组只读展示自动选择，不提供策略组定义编辑器。
- 本地规则默认以只读文本展示，点击“编辑本地规则”单独进入编辑模式后以 Mihomo 原文文本保存；
  不提供图形化逐条规则配置器。
- `subscription.rs` 支持 Mihomo HTTP `proxy-providers` 拉取与 `proxy-groups` 的 `use` /
  `filter` / `exclude-filter` / `empty-fallback` 展开；切换订阅 URL 时旧 `selected` 不在新集合
  中则清空。线上 `?format=mihomo` 订阅实测应用成功（14 个端点、51 个策略组）；
  `RULE-SET` / `GEOIP` 仍按既有契约进入订阅规则诊断。
- 验证：Linux VM `cargo test -p xp-client --all-targets` 92 passed、`clippy -D warnings` 通过；
  musl release 构建通过；`scripts/xp-client-routing-e2e.sh` 新增策略组 select 切换阶段后 PASS；
  Linux daemon 实测 `GET/PUT /api/routing` 返回并持久化 `proxy_groups` / `group_selections`；
  host `tsc --noEmit`、`build-client-page --check`、style budget 与 dprint 通过。
  浏览器实测策略组卡片筛选、全部收起/展开、Select 成员切换与模式切换均立即生效，规则视图
  默认只读且编辑模式可进入/取消。

## 2026-12-21：路由评审修复

- 管理页路由区改为模式方案卡片（全局代理/规则分流/全部直连）选择路由策略，本地规则仍以
  Mihomo 原文文本编辑；不提供图形化逐条规则配置器。
- 规则编译把本地与订阅列表视为同一条有序链：本地 `MATCH` 之后的订阅规则跳过并进入诊断，
  `requires_proxy` 只统计可到达规则。
- `GET /api/status` 不再返回完整规则原文，改为缓存编译摘要并只返回计数与诊断；新增
  `GET /api/routing` 按需返回本地规则，管理页首次加载时读取。
- 单条 URI 导入不再清空现有订阅规则；`PUT /api/routing` 先原子保存再热应用，保存失败
  不改变运行中的策略。
- 修正 hard 档 128–255 MiB 边界、SPEC 的 Domain Association 档位上限与文档措辞；恢复
  `xp-client-s1-bench.sh` 的 shebang。

## 2026-12-21：软硬路由资源档位与 LRU 缓存

- 新增 ADR 0055 与 SPEC `REQ-PROFILE`：`--profile auto|soft|hard`（缺省 auto）在启动时
  解析；`auto` 按 `/proc/meminfo` 的 `MemTotal`（<256 MiB → hard）判定，daemon 解析后以同一
  档位启动 core；OpenWrt UCI 新增 `option profile 'auto'` 并由 procd 传入。
- 档位是配置与内部表上限，拒绝而不静默裁剪：soft 沿用 10000 连接 / 1024 KiB 缓冲 / 65536
  DNS 缓存 / 4096 规则；hard 为 256 / 16 KiB / 512 / 1024，另有 Domain Association 1024、
  DNS 在途 16、管理 API 并发 16、每进程 1 个 tokio worker。`/api/status` 返回解析后的
  `profile`；启动、API 写入、订阅安装与 core `Prepare` 均按档位校验。
- DNS 应答缓存与 Domain Association 改为 LRU（`lru` 0.18），命中提升为最近使用，替代
  原先的 `HashMap` 任意淘汰；新增 LRU 淘汰测试。
- 文档：ADR 0055、SPEC `REQ-PROFILE`、`GLOSSARY.md` 的 Resource Profile / Soft Router /
  Hard Router、`packaging/openwrt/README.md` 的档位与运营偏好表。
- 验证（Linux musl VM）：当时 84 个 xp-client 单测通过；`--profile hard` 下 daemon 门禁（状态
  `profile=hard`、升级/回滚）与 `routing-e2e` 通过；`dns.cache_entries=1024` 在 hard 档启动被
  拒并提示档位上限；同一 VM 不传 `--profile` 时 auto 解析为 `soft`，daemon 门禁通过；
  `lan-e2e`、`s1-e2e`、`refresh-e2e`、`privilege-gate` 回归通过。
- 对比数据（2 vCPU / 4 GiB VM，默认配置，各 5 次）：soft 单流吞吐均值 144.7 Mbps、中位
  153.7，hard 均值 140.8、中位 126.5；256 连接 RSS soft 均值 8424.8 KiB、hard 8354.4 KiB；
  两种档位全部通过门禁。`s1-bench.sh` 支持 `PROFILE=soft|hard` 环境变量。

## 2026-12-19：客户端三模式路由与 Mihomo 风格规则

- 新增 ADR 0054 与 SPEC `REQ-ROUTING`。`config.json` 增加可选 `routing` 块
  （`mode`、`rules`、`subscription_rules`），缺省 `global` 兼容旧文档；模式与规则走
  `Prepare`/`Activate` 热切换，
  已建立连接保留旧快照，仅端点变化清空 DNS 缓存。
- `routing.rs` 支持 `DOMAIN` / `DOMAIN-SUFFIX` / `DOMAIN-KEYWORD` / `IP-CIDR` / `IP-CIDR6` /
  `DST-PORT` / `MATCH`，目标 `DIRECT` / `PROXY` / `REJECT`；本地规则严格校验，订阅规则
  宽松跳过并产生诊断，代理组名归一为 `PROXY`。`GEOIP`/`GEOSITE`/`RULE-SET`/`PROCESS-*` 等
  明确列为不支持。
- `dispatch.rs` 改为 `RoutingSnapshot` 策略路由：`direct` 由 core 直接经 WAN TCP 拨号并可无
  端点启动，`reject` 在读取首包前关闭。DNS 解析器维护有界 `IP → 域名` TTL 关联供域名规则；
  上游路径按模式选择隧道或 WAN 直连，DNS 请求不参与规则。
- Mihomo `rules:` 导入为订阅规则，刷新失败保留旧规则；集群投影不携带规则。管理面新增
  `PUT /api/routing`、状态诊断、模式三态与原始规则文本框。
- 验证：Linux `cargo test -p xp-client` 78 passed、clippy `-D warnings` 通过；
  `scripts/xp-client-routing-e2e.sh` 通过（global/rule 首条/direct 无端点/REJECT/切回 PROXY，
  全程 core pid 不变），`s1`/`lan`/`protocol`/`refresh`/`daemon` 回归门禁均通过。

## 2026-12-17：第三轮评审整改

- **空投影不再拖死守护进程**：无端点文档是集群撤掉出口时的合法结果，但 `run` 起来仍无条件
  启动 core，core 立刻 `no server configured` 退出，监督循环随即 `exit(1)`，procd 重试耗尽
  后设备上连刷新定时器都没了。现在启动前先看文档有没有可拨端点，`core_expected` 只在真的
  起过 core 时才为真，监督循环不会为此退出。
- **升级备份先成形再命名**：`.prev` 改成 `copy → fsync → rename`，并在安装路径可能变化之前
  写 `.upgrade` 标记；`upgrade::recover` 只在标记存在且备份完整时才还原，成功或回滚都会删掉
  标记，因此“只是崩了一次”不会再被当成未完成升级。备份在成形时就设为 `0755`：改名保留源
  模式，而 `File::create` 给的 `0644` 会让回滚装上一个无法执行的 core（首轮跑 daemon 门禁时
  就是这样暴露的，日志里表现为 `core did not become active: Connection refused`）。
- **升级与刷新互斥**：升级窗口内置 `upgrading`，定时拉取在窗口内跳过并把结果记进状态，不再
  可能把订阅装进候选内核没验过的文档。
- **周期改动立即生效**：`Refresher` 增加 `Notify`，`replan` 唤醒睡在旧截止时间上的循环；
  `next_due_at` 不再报一个已经过去的时刻；订阅在拉取途中被清空时不再复活。
- **DNS 两个边界**：TCP 路径按 16 位框架上限应答（`STREAM_LIMIT`），不再沿用 UDP 的 1232；
  不带 EDNS0 的查询按 RFC 1035 的 512 封顶；缓存命中在取 permit 之前应答。
- **打包侧三处**：`dnsmasq` 的 drop-in 增删改为 restart（SIGHUP 只重读 hosts，运行中的
  dnsmasq 不会重新读 `conf-dir`）；iface 热插拔按设备名匹配 `$DEVICE` 而不是逻辑接口名；
  卸载删掉 `device-id`，让目录能真正消失。
- **共享夹具补齐**：服务端断言从“三种 transport 的键集合”扩到顶层字段、`policy`、`quota`、
  `quota.limits[]` 与四类 transport（含 `unsupported`），并新增第四个 vision_tcp 端点；
  `managed-client` 的 SPEC 同时写明 v1 的 `policy` 取值是固定的。断言第一次跑就抓到
  `quota_reset.tz_offset_minutes`：它一直在线上文档里，夹具没写——正是这条门禁要防的漂移。
- **CI 补门禁**：`xp-client-gates` 增加包树与卸载残留两步（另建一次 musl 产物），真机门禁仍
  手工执行；该作业的注释与行文同步为六道。

## 2026-12-17：管理页改为独立前端工程

- `crates/xp-client/src/ui.html`（1425 行，样式与脚本内联）拆成 `client-web/`：`index.html`
  只留结构，`src/lib/*` 承载 API、DOM、格式化与错误分类，`src/views/*` 按状态、端点、订阅、
  导入、升级分模块，`src/styles/page.css` 只留别名与组件 recipe。
- `scripts/build-client-page.mjs` 先从 `web/src/styles.css` 的 `:root` / `.dark` 生成
  `tokens.css`，再 `vite build` 并把 CSS 与模块脚本内联成
  `crates/xp-client/src/ui.generated.html`，由 `include_str!` 编进二进制；`--check` 在 CI
  判定提交的文档是否过期。交付仍是单文档 + 逐响应 nonce 的 CSP，没有引入第二个运行时。
- 开发循环改为 `cd client-web && bun run dev`：Vite HMR、`/api/*` 转发真 daemon、
  `XP_CLIENT_TOKEN` 注入会话；上一轮新增的 `scripts/xp-client-ui-dev.py` 随之删除。
- token 手抄消失：页面颜色不再是 30 个复制值，而是生成文件；`DESIGN.md` 的对应条目改为
  「生成自控制台」。

## 2026-12-17：管理页开发改用热重载开发服务器

- 内嵌页（`include_str!("ui.html")`）让每次页面改动都要重编客户端（agent VM 上 1 分 06 秒），
  与仓库既有的 `cd web && bun run dev` 开发循环不一致。新增 `scripts/xp-client-ui-dev.py`：
  页面读盘、`/api/*` 转发给真 daemon 并注入 bearer 令牌、保存后浏览器自动重载。
- 热重载判据是 `ui.html` 的 `mtime` 加长度（同秒内改长度也能触发），由页面内注入的 500 ms
  轮询驱动；注入脚本不进生产构建，`--no-reload` 可关。
- 实证：在真实浏览器里装探针变量，闲置 2 秒不重载，`touch` 后探针消失且
  `navigation.type === "reload"`；把 `<title>` 改掉后同一 URL 立刻返回新标题，全程没有重建二进制。
- 约束写进 `AGENTS.md` 的开发命令与 `IMPLEMENTATION.md` 的「开发循环」：页面迭代走开发服务器，
  不再用二进制重建当预览手段。

## 2026-12-17：状态带的说明行间距收回 1rem

- `用量计数…` 与 `上次更新…` 之间实测 60px：两行都是 `<p>`，浏览器默认 `1em` 上下外边距（14px）
  叠在 `.band` 的 1rem `gap` 上，中间那条空 `<p class="alert">` 虽然高度为 0，仍占一个行槽。
- 修法放在样式层而非逐个元素：`p { margin: 0 }` 统一清零段落的 UA 外边距，`p:empty { display: none }`
  让没有文字的提示行不占位；`.stack > * { margin: 0 }` 因此成为死规则并删除。此后所有说明行
  与上一行的距离都等于容器 `gap`（16px），错误提示出现时也是 16px。
- 该约束写进 `DESIGN.md` 的 `## Surfaces`，两个表面共用同一套纵向节奏。

## 2026-12-17：对比度改在 token 层修复

- 浅色 `--primary` 由 `oklch(63% 0.22 205)` 收深到 `oklch(48% 0.08 205)`：同一个值既是按钮填充、
  也是链接和焦点环，白字对填充 5.97、hover 覆写后 4.83、文字对页面 6.06。
- `--info` 收到 `oklch(50% 0.10 230)`；`--destructive` 收到 `oklch(50% 0.20 25)`（深色 68%），
  `bg-destructive/14` 上的文字由 3.70 升到 5.15；`--input` 由 86% 降到 64%（深色 32%→52%），
  对卡片 3.36/3.15，满足 1.4.11；焦点环由 3px/20% 改为 3px 实色（1.4:1 → 6.31/7.47）。
- 语义色按填充与文字分两个角色：新增 `--success-text` / `--warning-text`，浅色背景下
  `text-success` / `text-warning` 的 34 处引用改走 `text-success-text` / `text-warning-text`
  （原先对卡片只有 2.59:1 与 2.02:1，现在 6.24:1 与 6.05:1）。
- 控制台与客户端取同一组值；客户端 `--destructive-fg` 等既有别名不变，只改数值。

## 2026-12-17：管理页按设计 critique 整改

- 样式层按控制台的设计语言重做，而不是只换颜色：token 全量复制 `web/src/styles.css`
  （含 `secondary`/`info`/`success`/`warning`/`ring`/`overlay`），组件按 `xp-card`、
  `xp-table-wrap`、`xp-badge`、`xp-alert`、`ui/button.tsx`、`xp-input` 的 recipe 组装。
  上一版自造的“状态带无卡片、1.5rem 状态字、满强度焦点环、深墨主色按钮、1.25rem 圆角徽标”
  全部撤销。`DESIGN.md` 的 `## Surfaces` 改写为逐项对应表，并登记三处属于控制台 token 的
  对比度缺口。
- 升级报告新增 `stage`（preflight / install / activation / complete）。预检失败不再被描述成
  “核心可能已停止”，只有激活阶段失败才允许出现最坏结论；daemon gate 用真实 9.9.9 候选复核。
- 管理页结构按控制台层级重排：页面标题 `display` 1.5rem + 说明行，核心状态用语义徽标，
  计数器按 连接 / 流量 / 入站 三组展示，补齐 API 已返回的上下行字节、包数与 DNS 查询/丢弃。
- 风险排序纠正：升级、导入、拉取都改为页内对话框并逐条列出后果，导入/拉取前可先导出当前端点；
  Chrome 抑制原生 `confirm` 导致的“无确认替换”随之消失。
- 失败统一按 输入 / 网络 / 认证 / 内核 分类，给中文结论并把后端原文收进“技术细节”；
  401 先说明“会话令牌无效”再清会话，不再静默删令牌。
- 端点切换：选中行底色 + `aria-current` + 前置标记，切换后经 live region 播报并可撤销；
  当前行按钮改用 `aria-disabled` 保持可聚焦，键盘焦点不再掉回页首。
- 订阅卡补空状态，无订阅时禁用间隔控件（旧实现在无订阅分支每轮轮询清空输入框）；
  间隔保存改走 `PUT /api/subscription` 并做内联校验。
- 表单：常显标签取代占位符标签、单位常驻、sha256 内联校验、地址等宽并可复制、
  令牌可显示、新增退出登录。
- `DESIGN.md` 的 `## Surfaces` 记录完整双主题 token、`rounded` 尺度（含 `full`）与五级字号。

## 2026-12-16：管理页可访问性、轮询与设计守则整改

- 设计守则新增硬约束：非触屏表面不做触屏适配。`xp-client` 管理页在 DESIGN.md 里被记为
  与控制台并列的第二表面，窄视口与触控不再作为它的验收条件。
- 修掉审计的四条 AA 违规：主按钮文字改用 `--accent-ink`（浅色 5.47:1、深色 9.09:1）、
  七个控件补程序化标签、错误改 `role="alert"`、结果补 `aria-live="polite"`、
  统计与端点行按 key 复用节点从而保留键盘焦点。
- DOM 写入统一走 `textContent`（`escapeHtml` 随之删除），且只在值变化时写；
  轮询加单飞与 `visibilitychange` 暂停。
- 表格补 `scope` 与操作列表头、内联样式移入样式表、字号改用 `rem`、
  `.narrow` 取代被 `flex` 覆盖的死宽度。

## 2026-12-15：客户端门禁进 CI

- `ci.yml` 新增 `xp-client-gates`：每次 PR 跑数据面、LAN、三种上游、订阅刷新与升级回滚五道门禁，
  以 `sudo env BIN=…` 运行，构建宿主平台产物。
- 升级门禁的版本覆盖二进制改在 `target-999` 里 release 编译（`option_env!` 不进指纹），
  该目录一并缓存；debug 产物 128 MiB 会被 64 MiB 的候选上限直接拒绝。
- 仍留在 agent VM 与真机的只有 `uninstall-gate.sh`（外部 rootfs 下载）与 `s1-bench.sh`（吞吐不可重复）。

## 2026-12-15：三种上游出口端到端

- 新增 `scripts/xp-client-protocol-e2e.sh`：同一客户端分别经 REALITY / SS2022 / Hysteria2
  从 `xp0` 取回 HTTP 正文，路由与 core 计数一并断言；VM 内 `protocol-e2e: PASS`。
- 修复 `hysteria2://user:pass@host` 导入丢密码：auth 现在总是 `user:password`，两种
  userinfo 写法由新增单测固定。
- 门禁的两处环境前提：协议监听绑 `0.0.0.0`（回环自检）、`XP_HY2_ALLOWED_PRIVATE_CIDRS`
  （中继目标策略拒绝私网）。

## 2026-12-15：core 降权

- 收敛为 ADR 0052：daemon 保留 root，core 降到包创建的 `xp-client` 账户；TUN 与配置都以继承
  描述符交付，不用文件 capability，也不加常驻 root helper。
- 主机门禁新增两条断言（运行中 core 的 uid 为 65533、卸载后账户消失），四道门禁全绿。
- 真机：daemon uid 0、core uid 65533；只换 core 的升级在 100 ms × 60 次采样里 `xp0` 无一消失；
  LAN 主机 1 MB 下载仍经隧道（`xp0` rx 0→910 包）。

## 2026-12-15：新构建真机复验

- 覆盖安装包树并保留 `config.json`：`cmp` 逐字节相同，`xp0` 重新拉起，转发复验通过
  （LAN 主机 1 MB 下载，`xp0` rx 0→906 包）。
- 计数起算：只替换 core（同构建 `POST /api/upgrade`）时 `reset_at` 与 `since` 同值、pid 变化、
  daemon 存活；`kill -9` core 让 procd 重建整对进程时 `reset_at` 为 null，只是 `since` 前移。
  没有观察到 pid 变化就不声称清零。
- EDNS0 在真机成立：纯查询 `arcount=0`，带 `OPT` 的查询 `arcount=1`，空应答也回带 `OPT`。
- 订阅周期下限在真机上拒绝（`outside 60..2592000`）且不动端点集合；整轮自动拉取仍由 VM 门禁覆盖。

## 2026-12-15：真机 LAN 二层端到端

- `kmod-veth`/`kmod-macvlan` 在这台 25.12.6 x86/64 上不存在：`apk add --simulate` 报
  `no such package`，`modules.builtin` 也没有，之前记的「vermagic 不一致」应更正为「包不存在」。
  因此机内 netns 客户端的路线彻底不可行，不再指望它。
- 改用同二层的一台普通主机（`192.168.31.15`）加一条临时 `/32` 指向路由器，用 `curl -4 --resolve`
  钉死地址后做 A/B：不设路由时 `xp0` 计数一字节不变，设路由后同一 1 MB 传输让 `xp0` rx 增加
  1,038,838 B。差异只能来自是否经过隧道，这就是 `iif br-lan` 转发路径的真实证据。
- 同一主机向 `192.168.31.203:53` 查询 `example.com` 得到 `rcode=0 ancount=2`，LAN 主机的
  DNS 经 dnsmasq → VIP → 隧道成立。临时路由测完即删除。

## 2026-12-15：EDNS0、引导解析并行与计数起算上报

- DNS：查询带 `OPT` 时应答回带自己的 `OPT`（公布 1232），有效上限取 `min(客户端公布值, 1232)`、
  不低于 512；纯 DNS 查询不添加 `OPT`。TC 与错误应答同样回带，否则 EDNS0 客户端会把它们当成
  非 EDNS 回答。
- 引导解析：A 与 AAAA 并行发出，各用独立 socket。同一 socket 上的两个并发 recv 会互抢数据报，
  只能靠 16 位 ID 过滤后各自等到超时，所以并行必须成对开 socket。两条都有地址时优先 A。
- 计数：`/api/status` 增加 `counters.since` 与 `counters.reset_at`。`since` 由 core uptime 反推，
  `reset_at` 只在同一 daemon 观察到 core 的 pid 变化时出现；页面显示「计数自…起累计」，核心重启
  后追加「核心在…重启后已清零」。取上报而不是持久化，避免路由器的闪存写放大。
- 门禁：daemon 门禁升级前断言 `reset_at` 为 null、升级后断言有值；DNS 新增 3 个单元用例
  （OPT 回带、按客户端缓冲截断、纯查询不带 OPT）。

## 2026-12-15：刷新周期落到页面与真机安装/卸载

- 管理面新增刷新周期控件：`PUT /api/subscription {"interval_secs":N}` 走与加载同一入口的
  `validate`，越界（<60 或 >2_592_000）在写盘前被拒；缺省 `86400` 由文档缺省值表达，不另存。
- 改周期后立刻重排：旧截止时间来自旧周期，不重排的话新值要等上一轮跑完才生效。
  `/api/status` 增加 `next_due_at`，页面直接显示下次刷新时刻而不是只显示周期。
- 新增真机门禁 `scripts/xp-client-device-gate.sh`（本机驱动）与
  `scripts/xp-client-device-gate.remote`（路由器侧）：安装包树 -> `procd` 启动 -> 页面与周期
  API -> 卸载 -> 持久化文件集合比对。OpenWrt 25.12.5 x86_64 上 PASS，3610 项快照在卸载后
  逐字节复原。
- 门禁必须显式拆掉转向粘合：转向规则匹配 `iif br-lan`，与操作方 SSH 会话同口，留着会切断
  验证卸载的那条连接；转向对象本身仍由 `xp-client-uninstall-gate.sh` 在隔离 netns 覆盖。
- 该镜像没有 `diff(1)`，文件集比较改为 `cmp` 并自行打印 surviving / lost 行；重启窗口内的
  轮询改用 `curl -s ... 2>/dev/null`，避免连接拒绝在日志里伪装成失败。
- 回归：agent VM 内 `xp-client-refresh-e2e.sh`（含周期读写四段断言）与
  `xp-client-uninstall-gate.sh` 均 PASS。

## 2026-12-15：卸载残留

- `opkg remove` 只删包清单里的文件，包此前没有卸载入口，firewall 的 `xp` zone 与两条 forwarding、
  `/etc/rc.d` 启用链接、dnsmasq drop-in、`/var/run/xp-client` 与 `/etc/xp-client` 凭据都会留在设备上。
  新增 `/usr/libexec/xp-client-uninstall`：先拆转向，再按锚定模式停止 daemon 与 core，最后清理
  firewall、启用链接、dnsmasq drop-in、运行目录、凭据，以及中断升级留下的 `.new`/`.prev`。
- 只删能证明自己写过的对象：`firewall.xp_client` 仅在仍描述 `xp` zone 时删除，dnsmasq drop-in 仍
  靠首行标记判定所有权。`--keep-config` 保留凭据供重装；`--stop-only` 供服务停止复用同一段进程
  清理逻辑，且不触碰防火墙、启用链接与凭据。
- `procd` 单元的 `stop_service` 改为调用 `--stop-only`，停止与卸载的进程清理不再各写一份。
- 新增 `scripts/xp-client-uninstall-gate.sh`：官方 OpenWrt 24.10.4 x86/64 rootfs 的 chroot 内做
  安装 → 启动 → 转向 → 卸载，断言持久化文件集合回到未安装状态、运行期对象全部消失，并覆盖幂等、
  `--keep-config`、操作方自建 `xp` zone 与同名手写 drop-in 的存活，以及两次变异（置空 firewall
  删除、置空启用链接删除都必须让门禁失败）。

## 2026-12-15：订阅自动刷新

- daemon 按 `subscription.interval_secs`（60..2_592_000，缺省 86_400）自动刷新订阅；
  `updated_at` 过期、不可解析或晚于本机时钟时立即尝试，避免读不出的时间戳把刷新冻结一个周期。
- 失败只更新 `last_attempt_at` / `last_error`：端点集合、`selected` 与 `updated_at` 都不动，
  因为写盘仍只发生在 core 接受新池之后。失败后按 `min(interval, 300)` 秒重试。
- 在途拉取不会复活操作方已清空或改指的订阅：文档中的 `url` 与请求不一致时放弃该次结果。
- `/api/status` 增加 `interval_secs`、`last_attempt_at` 与 `last_error`；管理页展示刷新周期与
  最近一次失败原因，并说明仍在使用上一次成功的端点。
- 手动拉取把 HTTP 请求移出配置锁：原先持锁跨越最长 20 秒的拉取，期间所有管理写请求排队。
- 修复管理页两个失效按钮：`$("#subBtn")` / `$("#upBtn")` 用 `getElementById` 查 `#id` 必为
  null，脚本在该行抛错，拉取订阅与升级的处理器都没有绑定。
- 刷新逻辑落在 `crates/xp-client/src/refresh.rs`，daemon 只保留状态接线；新增
  `scripts/xp-client-refresh-e2e.sh` 门禁。

## 2026-12-15：第三轮评审整改

- DNS 应答必须与所问问题一致（name、qtype、qclass），16 位 ID 单独不再足以写入缓存；命中时只公布
  实际剩余 TTL，夹在 1..3600 秒，不再把将过期的记录续到 30 秒。
- 解析器并发以 64 个数据报为上限，超限即丢弃并计入 `dns_dropped`。
- 升级候选改为流式复制并同时计算 SHA-256，不再把最多 64 MiB 读入内存；原子替换失败时同时清掉暂存文件。
- 升级与回滚都以“已激活的代际”为准，core 只回 ok 不算重启成功。
- `MetricsSnapshot.dns_dropped` 带 `serde(default)`：回滚会把尚未含该计数的旧 core 放回新 daemon 之下。
- 新增暂存摘要与 DNS 问答匹配的单元测试；根包 `cargo test` 不覆盖同级 crate 的说明在 CI 与测试脚本中改正。

## 2026-12-15：第二轮评审整改

- 控制面激活不再消费更新的快照，`rollback` 不再写 generation；请求与回复各有 1 MiB / 10 秒上限，
  端点只收窄自己创建的目录。
- DNS 的 inflight 条目由 guard 退休，leader 被取消或 panic 也会唤醒等待者；等待者持锁核对
  notifier 身份，UDP 上限改为按回复传输传入，TCP 路径不再受 1232 字节约束。
- netstack 先服务 flow 再 `poll`，`Closed` 立即回收；hysteria2 流持有共享 client 的 `Arc`，
  `TcpRejected` 只算目标失败；ss2022 校验 16 字节 PSK 并加拨号超时。
- 打包的 LuCI 页面改为链接，uci-defaults 启用服务，`apply` 纠正防火墙 zone 设备名，目录权限收敛到
  0700；构建脚本强制 `luac` 与 `python3` 并解析 JSON 资产。
- 门禁用就绪轮询替代固定 `sleep`，daemon 脚本只清理自己的进程并断言 `selected` 切换。

## 2026-12-14：控制面、持久化与升级事务整改

- 控制面 `prepare` 返回单调 generation，`activate` 必须精确匹配；后到的 `prepare` 让旧值失效，避免把调用方未确认的快照激活到错误代际。
- 控制面的 `drain` 与 `rollback` 在 v1 明确返回 not implemented，不再让调用方误以为会话已结束或版本已回滚。
- 配置保存加进程级锁与每进程 staging 文件，配合 `sync_all`、原子 `rename` 和目录 `fsync`，并发写入不再可能发布半份文档。
- 升级事务固定为暂存校验、`.prev` 备份、停 core、原子替换、启动并等待 active；失败恢复后必须等到 active 才报 `rolled_back: true`。
- 升级锁被持有时 core 监控不退出 daemon，坏的首启因此能走到回滚，而不是先把监督者杀掉。

## 2026-12-14：网页与 API 加固

- 管理页改为每 2 秒轮询 `/api/status`，因为 `EventSource` 无法携带 `Authorization` 头，查询串令牌会泄漏进日志。
- 页面改为逐响应 CSP nonce，策略包含 `default-src 'none'` 与 `connect-src 'self'`；订阅来源的字符串统一转义。
- 管理 API 默认监听 `127.0.0.1:6170`；拒绝带 `***` 脱敏占位符的配置，并在 `restart_required` 中列出需要重启 core 的字段。
- 未认证连接限 64 条并发、10 秒内交付请求；页面明示 v1 只代理 TCP，UDP 与 QUIC 不经过隧道。

## 2026-12-14：配置校验与引导解析

- 配置加载与每次 API 写入走同一校验入口：`tun.name`、`tun.mtu`、`limits`、`dns.upstream`、`selected` 等越界值直接拒绝。
- 服务器域名的引导解析改为绑定 `wan_iface` 的明文 UDP 直查 `dns.upstream`，先 A 后 AAAA、两次尝试、5 秒超时，不使用系统解析器。
- 引导解析选中的地址写入日志 `xp-client: bootstrap <host> -> <ip> via <upstream>`，便于现场定位。
- hysteria2 与 `wan_iface` 互斥：校验拒绝整份文档，导入跳过该端点；包内默认 `wan_iface: "wan"`，使用 hysteria2 前需操作方清空。

## 2026-12-14：DNS 语义补齐

- TTL 0 不再缓存；缓存命中按剩余 TTL 应答并夹在 30..3600 秒，避免在客户端侧续命过期记录。
- 超过 1232 字节的 UDP 应答截断并置 TC，让客户端改走 TCP；非 IN 查询类返回 NOTIMP；缓存键折叠为小写。
- 每次 `activate` 成功后清空缓存，避免用上一节点看到的结果回答新节点下的查询。
- 同名并发查询继续合并为一次上游请求；leader 失败时等待者重新选举，不再永久等待。

## 2026-12-14：订阅解码修正

- 分享链接按出现次序生成稳定 id，同名同地址的两条订阅不再互相覆盖。
- 百分号解码改为逐字节处理，保留 base64 PSK 中的 `+`、`/`、`=`，不再被 `form_urlencoded` 改写。
- hysteria2 缺失 SNI 时回退到主机名；非法 UUID 条目只跳过自身，不再拖垮整次导入。

## 2026-12-14：netstack 监听回收与半关闭

- SYN 后握手超时的 listener 会被回收，不再永久占用 socket 与双向缓冲。
- 上下行两半都跑到完成：客户端半关闭请求后仍能读完响应；连接销毁通过 `close_wake` 唤醒等待方。

## 2026-12-14：门禁断言与 CI 覆盖

- `xp-client-s1-bench.sh` 对吞吐、RSS 与丢包阈值做断言，未达标以非零退出；256 连接负载器必须确认全部建立。
- `xp-client-daemon-test.sh` 断言热切换前后 core pid 不变、升级后的版本以及回滚结果。
- Rust 测试脚本与 `xp-proxy` job 显式加入 `xp-client`、`xp-transport`，避免非默认成员从未被编译或运行。

## 2026-12-14：订阅 URL 与 LAN 转向打包

- 新增 `POST /api/subscription`：daemon 服务端拉取（http/https、4 次重定向、20 s、2 MiB
  上限），正文按 Mihomo profile 或分享链接列表解析；先解析成功才写配置，失败保留上一次
  成功的端点集合与订阅记录。
- 真机验证：本机 profile 导入并热切换；404、3 MB 超限、DNS 故障三类失败都保留旧集合；
  本机 DNS 可用时 HTTPS 拉取成功（TLS 校验通过）；接口错误改为完整 error chain。
- 包内新增 `usr/libexec/xp-client-routing`、`etc/uci-defaults/90-xp-client-firewall` 与
  net/iface hotplug：安装后自动建 `xp` zone 与 `iif <lan>` 转向规则，`throw` 保留局域网
  互访，路由器自身出站不进隧道。
- 二进制 +368 KiB（reqwest + rustls/webpki-roots），musl release 4,105,056 B。
- 真实 LAN 主机端到端未验证：路由器内核缺 `veth`/`macvlan` 模块，无法在机内建 netns
  客户端；等价形态仍由 VM 内的 `scripts/xp-client-lan-e2e.sh` 覆盖。

## 2026-12-14：端点切换出口验证

- 两台主机各跑一次性 `xp-proxy --snapshot` REALITY 监听，在第二台放回显对端地址的 echo
  服务；客户端在同一真机内只切 `/api/select`，请求同一个 URL。
- 目的端看到的对端随节点变化（node A `192.168.31.203`、node B `192.168.31.6`），core pid
  不变，`generation` 2→3，`connections_total` 2→4。
- 公网 IP 是节点所在网络的属性：两节点共用同一 WAN，隧道内 Cloudflare trace 在 A/B 下都是
  同一直连的 IPv6；验证公网 IP 变化需要跨网络节点，本次未具备。
- 收尾恢复单节点 profile（`generation=7`），隧道内 DNS 与 `https://example.com/` 200
  复验通过。

## 2026-12-14：服务模式真实出网

- 用 daemon 的 `/api/import` 导入 Mihomo profile 端点（`Prepare`/`Activate` 热切换，
  core pid 不变），`config.json` 落盘；`service xp-client restart` 后新 core 仍能出网。
- 服务模式实测：DNS VIP 解析 example.com；`https://1.1.1.1/` 301、`https://example.com/`
  200（TLS 校验通过）；100 MiB 下载 90.3 MB/s（722 Mbps），完整 104857600 字节，core RSS
  3.8 MiB。
- 端点是一次性同机 `xp-proxy --snapshot` 测试服务（手工启动），重启即失效；订阅 URL
  拉取仍未实现。

## 2026-12-14：真机门禁与截尾缺陷修复

- 在 OpenWrt 25.12.6（x86_64，PVE VM）复跑 S1 门禁：100 MiB 单流在 8 KiB 缓冲下 353 Mbps、
  64 KiB 缓冲下 547–800 Mbps 且响应完整；256 条空闲连接全部建立，RSS 增量 6.0 MiB（8 KiB）
  与 10.6 MiB（64 KiB）；DNS VIP 与连接释放通过。
- 修复大响应截尾：`app_closed` 时先清 `from_tunnel` 环形缓冲再 `close()` 会丢掉尾部
  字节（实测缺 2852–4940 B）。改为环形缓冲排空后才发 FIN。
- 明确门禁口径：256 连接 RSS 按相对空载基线的增量计。
- 默认缓冲仍为 8 KiB；64 KiB 记为高 RTT 调优档，实测数据进 IMPLEMENTATION。
- 验证 procd 托管：启动、停止（约 1 s）、daemon 被 `KILL` 后 core 随 `PDEATHSIG` 退出、
  procd 5 s 重建整对进程；`stop_service` 最多等 4 s 后强杀残留 core。
- 修正 `stop_service` 的进程匹配：未锚定的 `xp-client` 会命中命令行含该串的 shell，
  包括调用者，需锚定 `^/usr/bin/xp-client`。

## 2026-12-14：透明代理门禁与 DNS 修正

- 新增 `scripts/xp-client-lan-e2e.sh`：独立 `xp-lan` 命名空间经策略路由接入 `xp0`，
  验证 LAN 客户端按 IP 与按域名（路由器 DNS）访问、DNS over TCP、回程路径与 WAN 绑定。
- 修正两处会阻断透明代理的实现：TUN 不再配置内核地址（否则内核截走发往 DNS VIP 的查询），
  以及 TCP 53 由 core 本地应答。
- 门禁在 agent VM 内通过；VM 镜像的 Docker `FORWARD DROP` 策略在脚本内显式放行。
- 已知差距：OpenWrt 包尚未安装策略路由、DNS VIP 路由与 firewall 放行规则。

## 2026-12-14：出站握手改为惰性解析

- `Pool::connect` 不再在返回前等待 XHTTP 响应与 VLESS 响应头：Xray 在收到首个载荷前不写响应体，
  原先的串行握手让两端互等，对端只观察到 0 字节 EOF。
- 读半部改成状态机（响应 → 两字节头校验 → 载荷），新增四个用例覆盖「先上传后应答」、跨帧拆分、
  截断与非法头；`cargo test -p xp-transport` 16 passed。
- 复验：`xp-proxy-perf` 的 interop（18 例）与 address-family（8 例）在同一版本、同一 Xray
  26.3.27 夹具下均通过；此前两者分别以 `incomplete_at_slot_deadline` 与
  `truncated payload: 0/131104` 失败。

## 2026-12-13：S1 取包入口选型收敛

- 定下 `PacketIo` 接口 + Linux `/dev/net/tun`，不用 TUN crate，不实现 macOS `utun`，见
  [ADR 0046](../../adr/0046-tun-entry-as-packet-seam.md)。
- 设备配置与流量引流的责任边界固定：客户端只管自己的接口，不接管路由与防火墙。
- 发现并记录 S1 前置：客户端承载模块仍在 bin-only 的 `xp-proxy` crate，且现有中继入口固定目标，
  复用前必须先提取为库并支持按流目标。

## 2026-12-13：client / core 拆分

- 推翻单进程形态：管理面与数据面拆为两个角色，同一二进制以 `--role core|daemon` 选定，
  见 [ADR 0047](../../adr/0047-client-core-plane-split.md)。
- 拆分动机是网页触发内核升级：升级的发起者与观察者必须与被替换者分离。
- 明确边界：控制 socket 只承载期望状态与状态回报，数据包不跨 socket。
- 同时记录一个不变的事实：拆分不提供零丢包，core 重启仍断流，因为 TCP 终结在用户态。
- 代码落点改为 `xp-transport`（lib）与 `xp-client`（lib + bin），`xp-clientd` 不再单独成 crate。
- 早期计划里的 `xp-client-core` 已取消：它没有第二个消费者，改为 `xp-client` 的 lib target；
  `xp-transport` 因有三个消费者保留。

## 2026-12-13：netstack 选型收敛

- 用户态 TCP/IP 栈定为 `smoltcp` 0.13.1 + 自建 `Device`/waker 桥接，见 ADR 0048。
- 实测：双栈 TCP 握手在 musl 下通过；代码增量 71,400 B；每连接（8 KiB 双向）约 11 KiB RSS，
  512 连接 5.5 MiB。
- 否决第三方 wrapper、内核 TPROXY、gVisor/lwIP、自写栈；TPROXY 保留为吞吐门禁失败时的逃生口。
- S1 出口门禁新增吞吐、内存与丢包注入三项，未达标不得进 S2。

## 2026-12-13：UDP 与 DNS 策略收敛

- 定为 ADR 0049：v1 只有 TCP 出口；DNS 在 core 本地应答，上游走隧道内 DNS-over-TCP；
  其余 UDP 回 ICMP port unreachable。
- 客户端自身出站绑定 WAN 接口绕开 TUN，服务器域名的引导解析走同一路径，避免启动死锁。
- 否决按端点分级 UDP、VLESS UDP、DoH/DoT、明文透传与静默丢包。
- SPEC 新增 REQ-UDP-POLICY、REQ-DNS、REQ-SELF-EGRESS；S1 前置增加 DNS 子系统与接口绑定。

## 2026-12-13：传输 API 与配置协议收敛

- ADR 0050：`xp-transport` 暴露 `Pool::connect(&Target) -> Flow`，`relay` 退化为封装；
  `DialOptions.bind_iface` 承载客户端自身出站的接口绑定。
- ADR 0051：配置为单份 `config.json`（`schema_version`、原子写、`0600`），v1 不引入 uci；
  控制 socket 复用服务端的长度分帧与 `GenerationState` 语义，快照只含 core 需要的字段。
- 至此 S1 的三个设计缺口全部关闭，仅剩 daemon 降权未定（不阻塞 S1）。

## 2026-12-13：按流目标 API 落地

- `crates/xp-transport` 新增 `outbound`：`Pool::connect(&Target) -> Flow`、`relay` 退化为
  `connect` + `copy_bidirectional`，三种上游（REALITY、SS2022、Hysteria2）都按目标拨号。
- `xp-proxy` 删除 bin 内的 `outbound.rs`；`run_outbound` 与 `run_hysteria2` 共用
  `serve_fixed_target`，固定目标语义不变，重复的 `Hysteria2Peer` 监听实现被删除。
- 发现并记录一个真实缺口：`bind_iface` 无法作用于 QUIC，HY2 与接口绑定同时设置时直接失败，
  不静默忽略；补齐需给 `hysteria2::ClientConfig` 增加绑定选项（ADR 0050 后果）。
- 验证：本机 `cargo test -p xp-transport` 12 passed、`cargo test -p xp-proxy --bin xp-proxy`
  59 passed；两数之和 71，相对抽取前 69 基线新增两个用例（目标地址分类、同池双目标）。
  同一组测试在 `x86_64-unknown-linux-musl` 下复跑通过。

## 2026-12-12：S0 可行性研究完成

- 以 agent VM 为主机环境，验证 `xp-proxy` musl 构建的体积、RSS 与三种出站客户端可用性。
- 复用了 `xp-proxy-core` 的 REALITY、SS2022、Hysteria2 客户端实现，未新增协议代码。
- 确认仓库内没有 TUN 或透明拦截实现，客户端引擎需要从零实现。
- 记录一次被撤销的结论：曾依据 `session_id_offset` 的错误解读认为客户端与本项目监听的 REALITY
  不兼容；复核后确认是测试装置误用，服务端布局自洽。
