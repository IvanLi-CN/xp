# OpenWrt 客户端与网页管理面实施

## 当前状态

S0 可行性已完成并有运行证据。S1 数据面（TUN、smoltcp 桥接、DNS、控制端点与 `--role core`）和三项出口门禁已完成；S2 导入与原子落盘、S3 管理面与升级/回滚、S4
打包与真机验证均已落地。订阅自动刷新、真机卸载、真实 LAN 主机的二层端到端与计数/DNS 细节
已在 OpenWrt 25.12.6 x86_64 上确认；受管辖的托管客户端另立
[托管客户端主题](../managed-client/SPEC.md)，不属于本主题。

产品限制：v1 只代理 TCP，UDP 不中继，QUIC / HTTP/3 / WireGuard 等不经过隧道；未被本地处理的 UDP 回 ICMP port unreachable。管理页与包内
README 均已明示。

## 客户端路由模式（已实现）

`config.json` 新增可选 `routing` 块（`mode`、`rules`、`subscription_rules`、`proxy_groups`、
`group_selections`），缺省 `global` 兼容旧文档。`routing.rs` 负责 Mihomo 风格解析与有序匹配，
`policy_groups.rs` 负责策略组解析，`dispatch.rs` 的 `RoutingSnapshot` 负责 `Direct` / `Proxy` /
`Reject` 与端点池选择：

- `global`：非 DNS 流量交给内置 `GLOBAL` 策略组选中的成员；`direct`：core 直接经 WAN TCP 拨号
  （设置 `wan_iface` 时绑定接口），无端点也能启动；`rule`：本地规则优先、订阅规则随后、首条
  命中生效，无 `MATCH` 时兜底直连。
- 匹配器：`DOMAIN`、`DOMAIN-SUFFIX`、`DOMAIN-KEYWORD`、`DOMAIN-WILDCARD`、`DOMAIN-REGEX`、
  `IP-CIDR`、`IP-CIDR6`、`IP-SUFFIX`、`SRC-IP-CIDR`、`SRC-IP-CIDR6`、`SRC-IP-SUFFIX`、
  `DST-PORT`、`SRC-PORT`、`NETWORK`、`IN-TYPE`、`AND`/`OR`/`NOT`、`MATCH`；接受 `no-resolve`/
  `src` 参数。`MATCH` 必须在合并后的规则末尾，本地 `MATCH` 之后的订阅规则跳过并进入诊断。
  目标为策略组名、端点名、`DIRECT`、`PROXY`（当前选中端点）、`REJECT`/`REJECT-DROP`；订阅中的
  未知目标归一为 `PROXY` 并产生诊断。本地规则非法拒绝保存；订阅非法/不支持规则跳过并进入最多
  64 条诊断。规则上限按档位为 soft 4096 / hard 1024、单行 512 字节。
- `Prepare` 构造 `RoutingSnapshot`，`Activate` 原子替换；既有流保留旧快照，新流使用新快照。
  仅改变模式/规则或新增不相关端点池时保留 DNS 缓存与映射，DNS 配置变化清空应答缓存，
  端点切换清空缓存与映射。快照构造继承上一代 `HealthRegistry`，并只对确定选中的端点要求解析
  成功；动态组中暂时不可解析的成员跳过建池并由健康探测标为不健康。
- DNS/嗅探：按 ADR 0062 使用 Mihomo `dns`/`sniffer` 字段；解析器拆分为 Default / Direct / Proxy
  Server 角色，上游默认直连并受 `SocketProtector` 保护，支持 `#DIRECT`/`#RULES`/`#<proxy>`、
  `fallback-filter`、`nameserver-policy`、`enhanced-mode`（`fake-ip`/`redir-host`/`normal`）与
  映射/fake-ip 池；规则匹配前执行 TCP TLS/HTTP/HTTP2 嗅探。`rule-set:` DNS/嗅探匹配器不支持，
  校验期拒绝并进入 profile 诊断；profile `dns`/`sniffer` 仅在 `import_profile_network` 开启时导入。
- 订阅：Mihomo `rules:` 导入到 `routing.subscription_rules`，刷新成功才替换，失败保留旧规则；
  本地 `routing.rules` 永不被订阅覆盖；集群投影不携带规则。Mihomo `mode:` 导入到
  `routing.mode`，使 `mode: rule` 的订阅应用后立即按规则分流。
- 策略组：`policy_groups.rs` 编译 `routing.proxy_groups`（`select` / `url-test` / `fallback` /
  `load-balance`）与内置 `GLOBAL`；校验重名、保留名、未知成员、选择越界与环；成员解析为
  端点、策略组或 `DIRECT`/`REJECT`/`PROXY`。`routing.group_selections` 保存手动选择，端点
  刷新按名称+地址把旧 id 重映射到新 id，并保留新策略组名和 `REJECT`/`REJECT-DROP` 等价选择。规则目标按组名/端点名解析，`GLOBAL` 交给 `global`
  模式；快照为被引用的端点建立独立 `Pool`，`ResolvedTarget` 在连接时解析到具体端点。
  `health.rs` 与 `policy_probe.rs` 在 core 内按官方 Mihomo `HealthCheck` 语义调度每个动态组：
  缺省 `url` 为 `http://www.gstatic.com/generate_204`，缺省 `interval` 为 `300s`，缺省
  `lazy` 为 `true`，缺省 `max-failed-times` 为 `5`；启动首测后仅在组被真实业务流量 `touch`
  时执行周期探测，且仅探测直接成员当前解析出的出口（并发上限 10、同批次去重，不递归拍平子组）；
  经成员隧道发送真实 HTTP/HTTPS `HEAD` 并干净收尾，未探测成员 `alive_for_url` 默认 `true`；
  `dispatch.rs` 经 `RouteDecision` 回报真实拨号成败驱动 `onDialFailed`/`onDialSuccess`
  （`connection refused` 立即触发，`timeout` 窗口内达到 `max-failed-times` 次触发该组重测）；
  `DIRECT` 通过受保护直接拨号探测并写入健康记录；`fallback` 选首个 `alive` 成员，
  `url-test` 选已测通延迟最低成员并尊重 `tolerance`，`load-balance` 在 `alive` 成员间轮询；
  探测 URL 仅接受 `http`/`https`，`DIRECT` 解析结果含回环、私网、链路本地、CGNAT 或保留地址
  时跳过并记为不健康；健康按 `(endpoint, url)` 隔离，上一轮完成时间起算 interval；
  `load-balance` 仅接受 `round-robin`，其他策略在编译期报错。
  上游 DNS 路由或快照切换时调用 `Resolver::clear()` 同时清空应答缓存与映射；DNS 配置变化清空应答缓存，
  映射与 fake-ip 池跨重载保留（切换 `normal`、离开 `fake-ip` 或 `fake-ip-range` 变化清空映射；
  离开 `fake-ip` 清空池，`fake-ip-range` 变化重建池），代理端点切换清缓存与映射。
  已知域名命中 `Direct` 时优先经受保护引导 DNS 解析直连，避免误拨隧道解析返回的海外 GeoDNS 地址。
  `url-test`/`fallback`/`load-balance` 按任一成员可能被选中来建池，`select`/`relay` 也按
  任一成员可能被回退选择来建池；`relay` 链式组不支持；解析失败的可选端点被排除，不会被动态组选中；组无可用成员时
  按 `REJECT` fail-closed，不回落 `DIRECT`；`select` 组自身的 `url` 不参与健康判定。
- 规则扩展：`routing.rs` 新增 `DOMAIN-WILDCARD`、`DOMAIN-REGEX`、`IP-SUFFIX`、`SRC-IP-CIDR`、
  `SRC-IP-CIDR6`、`SRC-IP-SUFFIX`、`SRC-PORT`、`NETWORK`、`IN-TYPE` 与 `AND`/`OR`/`NOT`，
  支持 `no-resolve`/`src` 与端口范围；`FlowContext` 携带源地址/端口与入站类型。
  `IP-SUFFIX` 按地址低位前缀位比较并接受 IPv4/IPv6；`IP-CIDR`/`SRC-IP-CIDR` 也同时接受
  IPv4/IPv6；`DOMAIN-REGEX` 保留逗号/括号/转义，空表达式在顶层、逻辑子规则与 provider 行均拒绝；
  provider 行同样受单行 512 字节与逻辑嵌套 16 层限制。`RULE-SET` 支持 classical / ipcidr /
  domain provider 与 `src` 参数，`src` 规则集内普通与 `SRC-*` 匹配都读取源地址/端口；
  provider 单行错误进入诊断而不是中止导入；`GEOIP` /
  `SRC-GEOIP` 按导入的 GeoIP 表匹配，合并相邻 CIDR 后按 524,288 个范围上限计数，
  最终展开的 CIDR 也限制在 524,288 个以内；
  `PROCESS-NAME` 按 FlowContext 进程字段匹配。`routing.sub_rules` 随订阅
  保存供查看，但尚未作为 `SUB-RULE` 规则执行。
- 管理面：`GET /api/status` 的 `routing` 对象返回 `mode`、`revision`、`rules_count`、
  `subscription_rules_count`、`groups_count` 与 `diagnostics`，不再在 2 秒轮询中携带规则原文，
  并缓存编译摘要；`GET /api/routing` 按需返回 `mode`、`revision`、`global_proxy`、本地
  `rules`、`proxy_groups`、`group_selections`、`rules_count`、`subscription_rules_count`、
  `groups_count` 与 `diagnostics`；`PUT /api/routing` 接受
  `{mode?, rules?, proxy_groups?, group_selections?, selected?}`，
  缺省字段保持不变，`group_selections` 合并更新；`selected` 更新同步
  `group_selections.GLOBAL`，`group_selections.GLOBAL` 指向端点时同步 `selected`，两者冲突时拒绝；
  先校验并持久化，再热应用模式、本地规则与策略组；`client-web` 参考 Zashboard 提供“策略”/
  “规则”视图切换、模式分段选择、策略组筛选、全部收起/展开与策略组卡片（组名、类型、当前
  成员及元信息、成员网格）。`select` 组成员点击即切换并立即调用 `PUT /api/routing` 持久化，
  非 `select` 组只读展示自动选择（不把配置成员标为运行时 current），不在管理页编辑策略组定义；
  模式、规则与选择分别提交，取消规则编辑重新拉取详情，异步刷新不抢回已移走的焦点。本地规则默认只读展示，点击
  “编辑本地规则”单独进入编辑模式后以 Mihomo 原文文本保存；不提供图形化逐条规则配置器。
- 指标：`/api/status` 与 core metric 快照新增 `direct_flows` / `proxy_flows` /
  `rejected_flows` 计数。

已知边界：不实现 `GEOSITE`、`IP-ASN`、`UID`、`DSCP`、`SUB-RULE` 与 `relay` 链式策略组；
`load-balance` 只做健康成员轮询，未实现 `consistent-hashing` / `sticky-sessions`；
`schema_version: 1` 的旧 core 忽略 `routing`，非 `global` 模式降级前必须恢复兼容配置。

## 资源档位（软路由 / 硬路由，ADR 0055）

`--profile auto|soft|hard`（缺省 `auto`）在启动时解析：`auto` 读 `/proc/meminfo`
`MemTotal`，低于 256 MiB 选 `hard`，否则 `soft`，读取失败按 `hard`。`daemon` 解析一次后以
`--profile <soft|hard>` 启动 `core`；OpenWrt 的 `/etc/config/xp-client` 提供
`option profile 'auto'` 并由 procd 传入。profile 不写入 `config.json`，不进入集群投影。

档位是上限而不是静默裁剪：`ClientConfig::validate_with(profile)` 检查
`limits.max_connections`、`limits.tcp_buffer_kib`、`dns.cache-max-size` 与规则编译上限；
daemon 的启动、`PUT /api/config`、`PUT /api/routing`、`PUT /api/subscription`、导入/刷新、
`apply_config` 与 core 的 `Prepare` 都走同一校验。数值上限错误包含字段、档位和上限，并提示
`lower it or use a profile with a higher ceiling`；本地规则超过档位上限时报错包含 `routing.rules` 字段、
档位名称与上限。

| 项                          | soft   | hard   |
| --------------------------- | ------ | ------ |
| `limits.max_connections`    | 10000  | 256    |
| `limits.tcp_buffer_kib`     | 1024   | 16     |
| `dns.cache-max-size`        | 65536  | 512    |
| 编译规则                    | 4096   | 1024   |
| Redir-Host Mapping          | 4096   | 1024   |
| Fake-IP 池（每方向）        | 1000   | 512    |
| 嗅探失败缓存                | 128    | 128    |
| 嗅探缓冲（每连接）          | 64 KiB | 16 KiB |
| DNS 在途请求                | 64     | 16     |
| 管理 API 并发连接           | 64     | 16     |
| tokio worker 线程（每进程） | 默认   | 1      |

实现位置：`profile.rs` 定义档位与自动判定；`main.rs` 解析 `--profile` 并按档位配置 tokio
runtime；`config.rs` 的 `validate_with` 与 `routing.rs` 的 `compile_with_limit` 执行配置上限；
`dns.rs` 的 `Resolver::with_config`/`Sniffer` 设置映射、fake-ip 池、嗅探失败缓存与缓冲容量；
`netstack.rs` 的 `NetstackConfig.dns_inflight` 与 `daemon.rs` 的 permits 使用档位值；`/api/status` 返回解析后的
`profile`。随包默认配置（256 连接 / 8 KiB / 512 缓存）在 `hard` 档合法。

验证：`profile.rs` 单测覆盖 128/240 MiB 选 hard、512 MiB 选 soft、不可读回退 hard 与
`MemTotal` 解析；`config.rs` 单测覆盖 soft 接受而 hard 拒绝超限配置及 1025 条本地规则；
`routing.rs` 单测覆盖档位规则上限对本地报错、对订阅截断并产生诊断。

agent VM 实跑（x86_64 musl）：

- `cargo test -p xp-client --all-targets`：当时 87 passed；`clippy -D warnings` 通过。
- `--profile hard` 启动 daemon：`/api/status` 返回 `"profile":"hard"`，daemon 门禁全部通过
  （热切换、升级 9.9.9、坏 checksum 拒绝、失败脚本回滚 `rolled_back=true`）。
- `--profile hard` 启动 core 跑 `routing-e2e`：`routing-e2e: PASS`。
- 硬路由超限配置 `dns.cache-max-size=1024`：启动被拒，输出
  `hard profile ceiling of 512; lower it or use a profile with a higher ceiling`，退出码 1。
- 同一 4 GiB VM 不传 `--profile`：auto 解析为 `soft`，daemon 门禁通过。
- 回归：`lan-e2e`、`s1-e2e`、`refresh-e2e`、`privilege-gate` 全部通过。

### soft / hard 档对比数据（agent VM，x86_64 musl，2 vCPU / 4 GiB）

同一台 VM、同一份默认配置（256 连接 / 8 KiB 缓冲 / 512 DNS 缓存）与 `xp-client-s1-bench.sh`，
分别用 `PROFILE=soft` 和 `PROFILE=hard` 各跑 5 次（每次含 100 MiB 单流、256 连接 RSS、20 MiB
基线与 1% 丢包阶段，全部通过门禁）：

以下数值为“均值 / 中位（范围）”（RSS 为均值与范围）：

| 指标             | soft                         | hard                         |
| ---------------- | ---------------------------- | ---------------------------- |
| 单流吞吐 Mbps    | 144.7 / 153.7（110.8–162.0） | 140.8 / 126.5（119.7–168.1） |
| 256 连接 RSS KiB | 8424.8（8384–8512）          | 8354.4（8312–8384）          |
| 20 MiB 基线 Mbps | 145.1 / 136.1                | 157.9 / 161.6                |
| 1% 丢包 Mbps     | 62.8 / 49.7                  | 96.6 / 96.5                  |

结论：默认配置下 hard 档 RSS 比 soft 低约 70 KiB（约 0.8%）；吞吐与丢包数据受共享 VM 噪声影响
（单次波动可达 ±20%），**没有观察到 hard 单 worker 带来一致的单流吞吐下降**，两种档位都通过
100 Mbps / 12 MiB / 1% 丢包门禁。hard 档的价值是配置上限与内部表规模（规则 1024、Domain
Association 1024、DNS 在途 16、管理 API 16），而不是在默认配置下省出显著内存。一次 hard 运行
在测试装置建立 veth/路由时因 `Device for nexthop is not up` 中止，未计入；重跑后数据完整。

复现：

```sh
PROFILE=soft BIN=<target>/x86_64-unknown-linux-musl/release sh scripts/xp-client-s1-bench.sh
PROFILE=hard BIN=<target>/x86_64-unknown-linux-musl/release sh scripts/xp-client-s1-bench.sh
```

未在真实 MIPS/ARM 硬路由上测；上表是 x86_64 LXC 数据，真实硬路由预期吞吐更低。

### 三模式路由门禁（agent VM）

`scripts/xp-client-routing-e2e.sh` 用真实 TUN、`xp-lan` 命名空间与同机 `xp-proxy` 覆盖：

- `global`：LAN 请求经 xp-proxy 到达 origin，正文 `peer=10.99.0.1`，`proxy_flows=1`。
- `rule` 首条命中：规则先 `IP-CIDR,10.99.0.0/24,DIRECT` 再同 CIDR `PROXY`，正文
  `peer=10.99.1.1`，`direct_flows=1`。
- `direct` 无端点配置：模式切到 `direct` 且删除 `server`/`endpoints`，正文仍为
  `peer=10.99.1.1`，`direct_flows=2`，core 未重启。
- `rule` + `REJECT`：请求失败、无 origin 连接，`rejected_flows=1`。
- 切回 `rule` + `PROXY`：正文恢复 `peer=10.99.0.1`，`proxy_flows=2`；全程 core pid 不变。

- 回归：`cargo test -p xp-client` 当时 87 passed（Linux）。
- 回归：`cargo clippy -p xp-client --all-targets -- -D warnings` 通过。
- 回归：`s1-e2e`、`lan-e2e`、`protocol-e2e`、`refresh-e2e`、`daemon-test` 全部通过。

## 本轮评审整改

- 控制面：`prepare` 返回单调 generation，`activate` 必须精确匹配；新的 `prepare` 使旧值失效，避免把调用方未确认的快照激活。
- 控制面：`drain` 与 `rollback` 在 v1 明确拒绝，不再让调用方误以为会话已 drain 或已回滚。
- 持久化：进程级保存锁、每进程 staging 文件（`0600`）、`sync_all`、一次原子 `rename` 与目录 `fsync`；失败保存删除 staging 文件。
- 升级事务：暂存并校验 → `.prev` 备份 → 停 core → 原子替换 → 启动并等待 active；恢复后必须等到 active 才报 `rolled_back: true`。
- 升级并发：升级锁被持有时 core 监控不退出 daemon，坏的首启才能走到回滚而不是先杀掉监督者。
- 网页：改为每 2 秒轮询 `/api/status`，因为 `EventSource` 无法携带 `Authorization` 头，查询串令牌会进日志。
- 网页：逐响应 CSP nonce、`default-src 'none'` 与 `connect-src 'self'`；订阅来源的字符串统一转义。
- API：默认监听 `127.0.0.1:6170`；拒绝含 `***` 占位符的配置；`tun`/`limits`/`wan_iface`
  变化进 `restart_required`，`dns`/`sniffer` 热切换；未认证连接限 64 并发、10 秒交付。
- 配置校验：`tun.name`、`tun.mtu`、`limits`、Mihomo `dns`/`sniffer` 字段与 `selected`
  等边界在加载与每次写入时走同一入口；`rule-set:` 匹配器在 DNS/嗅探配置中拒绝。
- 引导解析：按 ADR 0062 解析器角色选择 `default-nameserver`/`proxy-server-nameserver`/
  `direct-nameserver`，受 `SocketProtector` 保护，不使用系统解析器。
- DNS：TTL 0 不缓存、命中按剩余 TTL、1232 字节 TC、非 IN 回 NOTIMP、缓存键小写、同名合并与
  leader 重选；上游响应校验 ID/question 与 rcode 后采用，超时/错误按 fallback 规则处理。
- 订阅：分享链接按出现次序生成稳定 id，百分号解码保留 `+` / `/` / `=`，缺失 SNI 回退主机名，非法 UUID 条目只跳过自身。
- netstack：握手超时的 listener 会被回收；上下行两半都跑到完成，半关闭的请求仍能读完响应。
- 门禁：bench 对吞吐、RSS 与丢包阈值做断言并以非零退出；daemon 脚本断言热切换、升级与回滚结果。
- CI：Rust 测试与 `xp-proxy` job 显式加入 `xp-client`、`xp-transport`，否则非默认成员不会被编译或运行。

## 第二轮评审整改

- 控制面：`activate` 拒绝过期 generation 时不消费更新的快照；`rollback` 不再写 generation，
  避免报告一次不存在的配置回滚；请求帧与回复各有上限（1 MiB / 10 秒）。
- 控制面：只收窄端点自己创建的目录；`/tmp` 这类外部父目录保持原权限。
- DNS：leader 用 guard 退休自己的 inflight 条目，取消或 panic 也会唤醒等待者；等待者在持锁
  武装后核对 notifier 身份，避免丢掉唤醒；UDP 上限作为参数传入，TCP 路径不再受 1232 字节约束。
- netstack：先服务 flow 再 `poll`，回复不必等下一 tick；`Closed` 立即回收，`TimeWait` 仍需排空。
- 传输：hysteria2 流持有共享 client 的 `Arc`，池换代不再重置在途流；`TcpRejected` 只算目标失败，
  不丢弃共享连接；ss2022 校验 16 字节 PSK，并为拨号与握手各加 10 秒上限；IPv6 字面量在 SOCKS5
  authority 与 SS2022 头里去括号。
- 打包：LuCI 页面改为链接（页面发送 `frame-ancestors 'none'`，iframe 必然空白）；
  uci-defaults 启用服务；`apply` 纠正防火墙 zone 的设备名；`/var/run/xp-client` 与 `/etc/xp-client`
  均为 0700；hotplug 响应 `ifupdate` 与自定义 `lan_device`。
- 构建：`luac` 与 `python3` 为硬要求，JSON 资产在交付前解析，`/etc/xp-client` 单独设为 0700。
- 门禁：bench 与 lan-e2e 用就绪轮询替代固定 `sleep`；bench 控制台读取补全短读；daemon 脚本只按
  自身 socket 清理进程，并断言 `selected` 真的切换。
- 升级输入：只接受常规文件且不超过 64 MiB，逐块读取期间持续检查上限；未命中路由返回 404，
  与参数错误 400 区分；令牌比较改为长度无关的常量时间实现。
- 结构：升级事务移到 `upgrade.rs`，`xp-transport` 的单元测试移到 `outbound_tests.rs`，
  两个文件都回到 `source_lines<=1000` 的预算内。

## 代码落点

- 复用面：`crates/xp-proxy-core` 的 `reality.rs`、`vless.rs`、`ss2022/tcp.rs`、
  `hysteria2/client.rs`。
- `crates/xp-transport`（lib）：从 `xp-proxy` 的 bin 模块提取的客户端承载
  `reality_tls`、`reality_stream`、`hysteria2_h3`、`outbound`；`dial`、`xhttp_h2` 属于服务端
  中继路径，留在 `xp-proxy`。
- `crates/xp-client`（lib + bin）：lib 放 `PacketIo`、netstack 桥接、DNS、配置与存储、控制协议
  类型；bin 用 `--role core|daemon` 选角色。
- `packaging/openwrt/`：procd init、UCI 进程参数、包内 `config.json`、LAN 转向脚本与 LuCI
  controller/menu/view。
- `xp-transport` 独立成 crate 的依据是消费者数量：`xp-proxy` 的 `--outbound-config` 自检、
  `xp` 的端点探测、以及新客户端都要拨号。客户端数据面只有一个消费者，因此不另立 `-core`
  crate，用同一 crate 的 lib target 换取可测试性即可。
- 客户端不直接依赖 `xp-proxy-core`；承载库会间接依赖它。监听代码是否被链接器完全剔除尚未做
  符号/体积审计，不预先假设。

## 开发循环（管理页热重载）

管理面是独立前端工程 `client-web/`（Vite + TypeScript，无框架）。产物由
`scripts/build-client-page.mjs` 内联成 `crates/xp-client/src/ui.generated.html`，再由
`include_str!` 编进二进制；daemon 仍只返回一个带逐响应 nonce 的 HTML 文档。

- 开发：`cd client-web && bun run dev`（`127.0.0.1:6173`）。`/api/*` 转发给
  `XP_CLIENT_DAEMON`（默认 `http://127.0.0.1:6170`），`XP_CLIENT_TOKEN` 注入会话，
  `XP_CLIENT_PAGE_PORT` 覆盖端口（默认 6173，宿主已有转发时用），HMR 由 Vite 提供，
  改页面不再需要重建 Rust；已验证改 `page.css` 后计算值即时变化且页面未重载。
- 构建：先由 `web/src/styles.css` 的 `:root` / `.dark` 生成
  `client-web/src/styles/tokens.css`，再 `vite build` 并把 CSS 与模块脚本内联；构建脚本
  断言产物里没有外部 `src`/`href`，且脚本标签带着 nonce 占位符。
- 校验：`cd client-web && bun run typecheck`（`strict`）与
  `bun scripts/build-client-page.mjs --check`；CI 的 `client-web` job 两者都跑，提交的
  生成文档过期即失败。
- 设计 token 只有一处来源：改 `web/src/styles.css`，两个表面同时生效；`page.css` 只保留
  本页的别名映射与组件 recipe。
- 页面需要新 API 时改 Rust 侧并重启 daemon；样式、结构与前端逻辑走 HMR。

## S0 结果（2026-12-12）

| 项目                | 结果                                                          |
| ------------------- | ------------------------------------------------------------- |
| musl release 体积   | 5,547,984 B（5.29 MiB），SHA256 `9875912a…`                   |
| 空闲 RSS            | 1.3 MiB（`/proc/<pid>/status` 的 `VmHWM`）                    |
| aarch64 musl        | 裸 `cargo` 缺 `aarch64-linux-musl-gcc`，走 release 的 `cross` |
| SS2022 客户端       | musl 二进制下 13/13 通过                                      |
| Hysteria2 客户端    | musl 二进制下 4/4 通过，含对官方服务端互通                    |
| REALITY 双端互通    | 进程内 `ipv6_tests` 全覆盖用例通过                            |
| REALITY → 真实 Xray | 26.3.27 上完成握手并进入 VLESS 阶段                           |

复现命令统一带 `--release --target x86_64-unknown-linux-musl`：构建为
`cargo build --locked -p xp-proxy`，协议用例为 `cargo test` 加模块名
（`ss2022_tests`、`hysteria2_tests`、`ipv6_tests`），出站链路由
`xp-proxy --outbound-config` 指向本地 Xray。

S0 出口门禁全部满足，没有保持打开的阻断项。

一次调查中的中间结论需要记录：曾把 `parse_client_hello` 的 `session_id_offset` 误读为
wire 绝对偏移，据此判定了"客户端与服务端 REALITY 不兼容"。该判断错误。
`session_id_offset` 是 `ClientHelloInfo::handshake` 缓冲内的偏移，wire 上的绝对位置是
44（record 头 5 + 握手头 4）。服务端读取与校验在同一布局下自洽，测试装置误用不构成产品缺陷。

## 阶段计划

| 阶段 | 交付                                          | 出口门禁                       |
| ---- | --------------------------------------------- | ------------------------------ |
| S0   | 可行性度量与双端互通验证                      | 已完成                         |
| S1   | core 角色：TUN、DNS、出站、控制端点           | 真实 Xray 可用；三种出站均验证 |
| S2   | 订阅、URI 导入、原子落盘                      | 失败保留旧集合；重启后选择不变 |
| S3   | daemon 角色：默认回环 API、轮询前端、升级编排 | 认证生效；升级失败可回滚       |
| S4   | OpenWrt 打包与真机验证                        | 自启、网页可用、卸载无残留     |
| S5   | 托管客户端（另立主题）                        | 不在本主题内                   |

## 未决项

- daemon 降权：已收敛为“daemon 保留 root、core 降到专用账户 + 继承描述符”，
  见 [ADR 0052](../../adr/0052-core-privilege-split.md)；证据见下方「core 降权」。
- 按用户约束的只读订阅包接口属于后续主题，本主题内依赖本地认证。

## S1 已收敛决定

- 取包入口：`PacketIo` 接口 + Linux `/dev/net/tun`（`IFF_TUN | IFF_NO_PI`），不用 TUN crate，
  不实现 macOS `utun`；依据见 [ADR 0046](../../adr/0046-tun-entry-as-packet-seam.md)。
- 设备配置边界：daemon 角色建好设备、设置 MTU 与 `IFF_UP` 并以继承 fd 交付；TUN 不配置内核地址；路由与防火墙归 S4 打包侧。
- 控制面与数据面按 [ADR 0047](../../adr/0047-client-core-plane-split.md) 拆分：单一二进制双角色，
  控制 socket 只承载期望状态与状态回报，数据包不跨 socket。
- 按流目标 API：`Pool::connect(&Target) -> Flow`，`relay` 退化为封装；`DialOptions.bind_iface`
  供客户端绑定 WAN 接口。见 [ADR 0050](../../adr/0050-xp-transport-per-flow-target.md)。
- 配置与控制协议：`/etc/xp-client/config.json`（`schema_version`、原子写、`0600`）与
  `/var/run/xp-client/core.sock`（u32 长度 + JSON，`Prepare` / `Activate` / `Drain` / `Stop` /
  `Rollback` / `Status`）。见 [ADR 0051](../../adr/0051-client-config-and-control-protocol.md)。
- 控制协议类型沿用 `crates/xp-proxy-core/src/control.rs` 的版本化思路
  （`protocol_version` + `request_id` + `operation`，`generation` 只在 `Activate` /
  `Rollback` 的负载中），但不复用其 `ProxySnapshot` 语义；v1 中只有 `Prepare` / `Activate` /
  `Status` / `Stop` 生效。
- UDP 与 DNS：v1 只做 TCP 出口；DNS 在 core 本地应答，按 ADR 0062 使用 Mihomo 解析器角色与增强模式；
  客户端自身出站绑定 WAN 接口绕开 TUN。见 [ADR 0049](../../adr/0049-client-udp-and-dns-policy.md) 与
  [ADR 0062](../../adr/0062-client-mihomo-dns-and-sniffing.md)。
- 用户态栈：`smoltcp` 0.13.1（`std`、`medium-ip`、IPv4/IPv6、TCP/UDP/ICMP、`async`），
  自实现 `Device` 与 waker 桥接，不引第三方 wrapper；实测与理由见
  [ADR 0048](../../adr/0048-netstack-smoltcp.md)。缓冲按连接预分配，连接数显式封顶。
- `libc` 0.2.186 在 Linux 不导出 `ifreq`，需自建 `#[repr(C)]` 布局；不写尺寸断言（对字面量恒真，
  见 ADR 0046）。

## S1 工作项（已完成）

1. 新建 `crates/xp-transport`：把 `outbound`、`reality_tls`、`reality_stream`、`hysteria2_h3`
   从 bin-only 的 `xp-proxy` 移出，`xp-proxy` 改为依赖它；`dial`、`xhttp_h2`、
   `hysteria2_target` 是服务端中继路径，留在 `xp-proxy`（ADR 0050 决定 1）。
   抽取前后跑通 `outbound_tests`、`ipv6_tests`、`ss2022_tests`、`hysteria2_tests`。
2. 按 [ADR 0050](../../adr/0050-xp-transport-per-flow-target.md) 把 `relay` 改为按流目标，
   `relay` 保留为 `connect` + `copy_bidirectional` 的封装。
3. 新建 `crates/xp-client` 的 lib target：`PacketIo`、Linux opener、内存实现、控制协议类型。
4. 加 `--role core`：接控制端点、建池、起 TUN；`daemon` 角色留到 S3。
5. 写 DNS 子系统：UDP/TCP 53 本地应答、TTL 缓存、查询合并、隧道内 DNS-over-TCP 上游。
6. 给出站拨号加 `SO_BINDTODEVICE` 绑定 WAN 接口，并实现服务器域名的引导解析。

## S1 进度

- `crates/xp-transport` 抽取：完成。`cargo test -p xp-proxy` 59 + `cargo test -p xp-transport` 12 =
  71，相对抽取前的 69 基线新增两个用例（目标地址分类、同池双目标）。
- 按流目标 API：完成。`Pool::connect(&Target) -> Flow`；同池双目标用例通过。
- `crates/xp-client` 取包层：完成。`PacketIo`、Linux opener、内存实现、双角色骨架。
- `SO_BINDTODEVICE` 拨号：完成。REALITY / SS2022 走 TCP 绑定；hysteria2 的 QUIC UDP socket 由
  `SocketProtector` 覆盖，可与 `wan_iface` 共存。
- netstack 桥接：完成（ADR 0048）。smoltcp 0.13.1 + AnyIP；SYN 预扫描建监听、按流目标拨号、
  CUBIC 拥塞控制、连接空闲与握手超时回收。
- DNS 子系统：完成（ADR 0049）。UDP 53 与 TCP 53 本地应答、TTL 缓存与合并、1232 字节 TC、
  非 IN 的 NOTIMP、`activate` 清缓存、隧道内 DNS-over-TCP 上游、失败返回 SERVFAIL。
- 控制端点与 `--role core`：完成（ADR 0051）。unix socket 分帧 JSON，`Status` 返回指标，
  `prepare` / `activate` / `stop` 维护状态机；`activate` 绑定 `prepare` 返回的 generation，
  `drain` / `rollback` 在 v1 返回 not implemented。
- 端到端与出口门禁：通过。`scripts/xp-client-s1-e2e.sh` 在 VM 内跑通
  TUN → smoltcp → REALITY → 真实 `xp-proxy` → HTTP 服务端；`scripts/xp-client-s1-bench.sh`
  给出三项门禁数据并对阈值做断言。

一次实现期缺陷记录：`AsyncFd` 在 `TUNSETIFF` 之前注册 fd，epoll 等待队列挂在未 attach 的
设备上，读取永远不触发。修复为先 attach、再包 `AsyncFd`；`packet_io/linux.rs` 的注释保留该约束。

第二个实现期缺陷：`Pool::connect` 曾在返回前等待 HTTP 响应与两字节 VLESS 响应头。真实 Xray 的
XHTTP 响应体在收到客户端首个载荷之前保持为空，于是两端互等——对端只看到 0 字节后 EOF
（`xp-proxy-perf` 的 interop 与 address-family 两个门禁同时失败）。现在响应与 VLESS 头都推迟到
首次读取时解析，写入方向可以先发；`crates/xp-transport/src/outbound_read_tests.rs` 用「服务端收到
载荷后才作答应」的真实 h2 连接固定该时序。

### S1 门禁实测（agent VM，x86_64 musl，MTU 1420）

| 门禁             | 阈值         | 实测                                | 结论 |
| ---------------- | ------------ | ----------------------------------- | ---- |
| 单流吞吐         | ≥ 100 Mbps   | 388.0 Mbps（100 MiB，musl，8 vCPU） | 通过 |
| 256 并发常驻 RSS | ≤ 12,288 KiB | 8,448 KiB（VmRSS，空闲连接不拨号）  | 通过 |
| 1% 丢包          | ≥ 基线 1/10  | 496.9 → 126.1 Mbps（0.25×）         | 通过 |

复现：`BIN=<target>/x86_64-unknown-linux-musl/release sh scripts/xp-client-s1-bench.sh`。
三项均由该脚本产生并断言：吞吐低于 100 Mbps、RSS 高于 12,288 KiB、丢包吞吐低于无丢包基线的
1/10 都以非零状态退出。RSS 阈值的依据是设计成本：基线约 3.5 MiB，每条空闲连接约 24 KiB
（两个 smoltcp socket 缓冲加两个 ring），256 条约 6.0 MiB，总估计约 9.5 MiB，因此 12 MiB 留出
约 2.5 MiB 余量。
测量口径：吞吐为 100 MiB 下载总耗时；RSS 为 256 条空闲连接建立后 `/proc/<pid>/status` 的
`VmRSS`；丢包用 `tc qdisc netem loss 1%` 作用于 `xp0` 出口（LAN→栈方向）。

### 真机复核（OpenWrt 25.12.6 / x86_64 / PVE VM，2026-12-14）

以 192.168.31.203 的真机复跑同一数据面：本机 `curl --interface 10.99.0.2` 经策略表进
`xp0` → smoltcp → REALITY → 同机 `xp-proxy` → LAN 主机上的 HTTP origin。该机没有
veth/netem/python3/opkg，因此用源地址策略路由代替 netns，丢包门禁沿用上方 VM 结果。

- 100 MiB 单流（8 KiB 缓冲，默认）：44.1 MB/s（353 Mbps），104857600 字节，exit 0。
- 100 MiB 单流（64 KiB 缓冲）：68–100 MB/s（547–800 Mbps），同样 104857600 字节。
- 256 空闲连接（8 KiB）：`connections_active=256`，RSS 3.5 → 9.3 MiB（增量 6.0 MiB）。
- 256 空闲连接（64 KiB）：`connections_active=256`，RSS 3.5 → 13.8 MiB（增量 10.6 MiB）。
- 连接释放：全部关闭后 `connections_active=0`、RSS 回落 3.6 MiB、fd 12，后续下载正常。
- DNS VIP：`nslookup example.com 10.99.0.9` 经隧道内 DNS-over-TCP 上游正常应答。

真机暴露一个只在大响应下出现的缺陷：flow 任务结束时先清 `from_tunnel` 再 `close()`，
会把环里尚未写入套接字的尾部丢掉，实测 100 MiB 响应缺 2852–4940 B（curl exit 18）。
现在只在环形缓冲排空后发 FIN；复测 size 与 Content-Length 一致。

内存口径：以上 RSS 为 `VmRSS` 总量，增量按减去空载基线（该机 3.5 MiB，随运行时线程数
变化）。8 KiB 档每连接约 23 KiB，64 KiB 档约 41 KiB；64 KiB 是高 RTT 链路的调优档，默认
仍为 8 KiB。

### 路由引擎性能（agent VM，x86_64 musl，2 vCPU / 4 GiB）

规则决策是每条新连接一次，位于首包之前，成本与数据面拷贝不在同一量级。

| 规则数 | 编译    | 最坏决策（未命中，线性扫完） | 首条命中 | 额外 RSS |
| ------ | ------- | ---------------------------- | -------- | -------- |
| 16     | 0.09 ms | 98 ns                        | 51 ns    | 60 KiB   |
| 256    | 0.19 ms | 895 ns                       | 48 ns    | 48 KiB   |
| 1024   | 0.52 ms | 3.1 us                       | 53 ns    | 168 KiB  |
| 4096   | 1.79 ms | 13.3 us                      | 73 ns    | 620 KiB  |

同一 VM 的端到端对照（`s1-bench.sh`，100 MiB 单流）：无规则 `global` 132.7 Mbps、256 连接
RSS 8.3 MiB；注入 4096 条 `rule` 规则后 137.9 Mbps、RSS 8.96 MiB、每 100 MiB 消耗 3.82 s
CPU。规则决策没有可测的吞吐影响；瓶颈仍是 smoltcp 单流拷贝。

单核受限（`taskset` 只留一个 CPU）时该 2 vCPU VM 落在 92–99 Mbps，低于 100 Mbps 门禁，说明
吞吐上限主要由单核拷贝决定，而不是规则引擎。此前 8 vCPU VM 的同一门禁为 388 Mbps。

未做真实路由器（MIPS/ARM 小核）实测；上表是 x86_64 LXC 数据。4096 条是配置上限，实际订阅
通常在数百条量级，决策成本在亚微秒级。

### procd 生命周期（同一台真机）

把二进制装到 `/usr/bin/xp-client`，用包内 procd 单元验证托管形态：

- 启动：daemon 与 core 各一个进程，`xp0` 建立，`/api/status` 报 `active`。
- 正常停止：`service xp-client stop` 约 1 s 内两个进程消失、`xp0` 删除。
- daemon 崩溃：`kill -KILL` daemon 后 1 s 内 core 与 `xp0` 一起消失
  （`PR_SET_PDEATHSIG`），procd 5 s 后重建整对进程。
- 卡住兜底：core 4 s 内不退出时 `stop_service` 用 `KILL` 清理，不遗留进程或 `xp0`。

procd 只停 daemon，core 靠 daemon 的 SIGTERM 路径关闭。`stop_service` 的匹配必须锚定
`^/usr/bin/xp-client`：未锚定的 `xp-client` 也会命中命令行里提到该字符串的 shell（包含调用者
自己），`pgrep`/`pkill` 会误杀调用方。

### 服务模式出网（同一台真机）

端点经 daemon 的导入接口写入，而不是手改 `config.json`：`POST /api/import`
（`kind=mihomo`，Mihomo profile 文本）→ `Prepare`/`Activate` 热切换，core pid 不变；
导入后 `config.selected` 指向新端点，`generation=2`。

| 检查                  | 结果                                                                  |
| --------------------- | --------------------------------------------------------------------- |
| 隧道内 DNS            | `nslookup example.com 10.99.0.9` 返回 A/AAAA                          |
| 真实 HTTPS（IP 直连） | `https://1.1.1.1/` 301，`ssl_verify_result=0`                         |
| 真实 HTTPS（域名）    | `https://example.com/` 200，577 字节，`ssl_verify_result=0`           |
| procd 重启后          | 新 core（generation 1）复跑 DNS 与 200，导入结果落盘并被启动路径读取  |
| 服务模式 100 MiB      | 90.3 MB/s（722 Mbps），104857600 字节，curl exit 0，core RSS 3.8 MiB  |
| 指标                  | `bytes_from_flow=104863133`、`connections_total` 增长、`state=active` |

端点是一次性的同机 `xp-proxy --snapshot` 测试服务，手工启动、不归 procd 管理，REALITY
密钥为本次生成；机器重启后该服务消失，端点要换成真实节点。本次导入的是 profile 文本；
订阅 URL 拉取的验证见「订阅 URL」。

### 转发客户端与 LAN 转向（同一台真机，2026-12-14）

真机没有可用的二层客户端：路由器内核不含 veth/macvlan（`kmod-veth` 的 vermagic 与运行内核
不一致），本机 Mac 加临时 /32 路由需要 sudo 口令，agent VM 又在 NAT 后面。因此用一台转发客户端
代替：路由器侧 `socat TUN,tun-name=xpcli0 UDP-LISTEN:9999`，VM 侧同构 TUN 指向它，两端
10.9.0.1/24 与 10.9.0.2/24；把 `xp-client.main.lan_device` 设为 `xpcli0` 后由包内脚本执行
真实的 apply 路径。客户端不是本机进程，抓的是 `iif` 转发与防火墙转发的完整链路。

| 检查                  | 结果                                                                     |
| --------------------- | ------------------------------------------------------------------------ |
| 转向规则              | `5215: from all iif xpcli0 lookup 100`，表 100 `default dev xp0` + throw |
| 转发查找              | `ip route get 1.1.1.1 iif xpcli0 from 10.9.0.2` → `dev xp0 table 100`    |
| 直连 3 MB 下载        | 成功；`xp0` 计数不变（rx 126 / tx 158）                                  |
| 经路由器 3 MB 下载    | 成功；`xp0` 计数 rx 126→2420、tx 158→1014（+2294 / +856 包）             |
| 客户端 DNS（dnsmasq） | 转发客户端向 192.168.31.203:53 查询，rcode 0、1–2 条应答                 |
| 路由器自身 DNS        | `nslookup example.com 127.0.0.1` 正常应答（走 VIP 与隧道）               |

`sync_dnsmasq` 不碰 dnsmasq 的 UCI 状态：不删除运维自建的上游、也不改 `noresolv`。它只写一个
自有 drop-in（首个 VIP 放在 `xp-client.conf` 里、内容为 `server=/#/<vip>`），首行带所有权标记，
重复 apply 得到逐字节相同的文件，`dns_hijack=0` 或 `teardown` 只在标记匹配时删除该文件，
手写的同名文件保留。`teardown` 同时清掉规则、`xp0` 与 VIP 路由，`start` 后由 netdev hotplug
重新 apply。

同一轮里修掉的实机缺陷：旧实现先 `return 0` 再判断是否删除，导致关掉 hijack 后仍留着指向死 VIP
的 `server=` 与 `noresolv=1`，整个 LAN 的 DNS 变成 REFUSED；现在删除路径无条件执行。

当时的空白是真实的 `iif br-lan` 匹配，后来由一台同二层真实主机补上，见下方「真实 LAN 主机二层端到端」。

### 端点切换与出口验证（两台主机）

换节点必须真的换出口，只改配置不算。门禁用两台主机各跑一个一次性
`xp-proxy --snapshot` REALITY 监听（node A 在客户端所在机 `192.168.31.203:20006`，
node B 在 LAN 内另一台 `192.168.31.6:20016`），在第二台上放 echo 服务回显它看到的对端
地址；客户端在同一台真机里用 `curl --interface 10.99.0.2` 请求同一个 URL，只切
`/api/select`。

| 目标                 | 目的端看到的对端 | core pid | generation |
| -------------------- | ---------------- | -------- | ---------- |
| 直连对照（不经隧道） | 192.168.31.203   | -        | -          |
| node A 选中          | 192.168.31.203   | 12033    | 2          |
| node B 选中          | 192.168.31.6     | 12033    | 3          |

对端地址随选中节点变化，core pid 不变，`connections_total` 由 2 增到 4，说明切换是热切换，
且数据确实从选中节点所在主机的网络发出。

公网 IP 是节点所在网络的属性：两节点共用一个 WAN，隧道内 `https://1.1.1.1/cdn-cgi/trace`
在 A 与 B 下都返回同一直连的 IPv6（`2001:470:1f06:6ba:…`，`loc=US`）。换节点在这个环境里
不会改变公网 IP；要看到公网 IP 变化需要有位于其他网络的节点，本次未具备，未验证。

收尾：停掉 node B 与 echo，重导入单节点 profile（`generation=7`），隧道内 DNS 与
`https://example.com/` 200 复验通过。

### 订阅 URL（真机）

`POST /api/subscription {"url": …}` 由 daemon 在服务端拉取：只接受 http/https，最多 4 次
重定向，20 秒超时，正文上限 2 MiB；正文按 Mihomo profile（含 `proxies`）或逐行分享链接解析，
没有可用条目视为失败。**先拉取、解析成功后才写配置**，因此任何失败都保留上一次成功的端点
集合与订阅记录。

Mihomo profile 同时支持 HTTP `proxy-providers`：导入时按 provider 的 `url` 拉取
`proxies:` 并解析为端点，`proxy-groups` 的 `use` / `filter` / `exclude-filter` /
`empty-fallback` 展开为具体成员；provider 拉取失败按导入失败处理。订阅与 provider YAML 拒绝
anchor/alias 展开，扫描覆盖 `---` 文档标记、flow `?` key 与块标量头注释；JSON projection 先识别、
不经过 YAML 扫描；provider 解析端点合计上限 4096 个，provider/GeoIP 解析总超时 120 秒；
GeoIP 扫描网络条目上限 2000000 且不超过 30 秒，最终展开 CIDR 上限 524288。切换订阅 URL 时，若旧
`selected` 不在新集合中则清除并按新集合重新选择，旧订阅的选中项不会阻塞新订阅应用。
`RULE-SET`、`GEOIP` 与 `PROCESS-NAME` 按导入的 provider / GeoIP 表编译；provider 缺失或 GeoIP
未加载时进入订阅规则诊断。

- 本机 profile：`http://127.0.0.1/xp-sub.yaml` → `imported=1`，selected 切到 `sub-box`，
  `updated_at=2026-12-14T09:22:04Z`。
- 404：`subscription returned HTTP 404`，端点与订阅记录不变。
- 超上限：`subscription declares 3072000 bytes, over the 2097152 byte cap`，不变。
- HTTPS：本机 DNS 可用时 `https://example.com/` 拉取成功，错误只到
  `no supported endpoints found`（TLS 校验通过）。
- DNS 故障：错误链完整，含 `dns error: failed to lookup address information`。
- 管理页：`:6170/` 含「订阅 URL」表单与上次成功时间。
- 出网：订阅端点建池后 `curl --interface 10.99.0.2 https://1.1.1.1/cdn-cgi/trace` 有 trace。

体积：musl release 3,728,224 → 4,105,056 B（+368 KiB，reqwest + rustls/webpki-roots），仍在
S0 的 5.29 MiB 基线内。

### 透明代理门禁（独立 LAN 客户端）

`scripts/xp-client-lan-e2e.sh` 在 VM 内建立独立的 `xp-lan` 网络命名空间，经 veth 接到
路由器根命名空间，按源子网做策略路由（`from 10.20.0.0/24 lookup 100`，表 100 默认路由到
`xp0`），验证：

| 检查                                | 结果                               |
| ----------------------------------- | ---------------------------------- |
| LAN 客户端按 IP 访问                | HTTP 200，`s1-e2e-ok`              |
| LAN 客户端经路由器 DNS 解析后再连接 | A 记录 10.99.0.1，HTTP 200         |
| DNS over TCP                        | 本地应答，A 记录 10.99.0.1         |
| 回程路径                            | 由 `xp0` 回到 `lan-root`，无需 NAT |
| WAN 绑定                            | `wan_iface=veth-root` 下拨号成功   |

前置修正：TUN 不再配置内核地址（`10.0.0.1/32` 会让内核把发往 DNS VIP 的查询当成本机
流量），DNS VIP 改为纯路由；TCP 53 由 core 本地应答。VM 镜像自带 Docker 的 `FORWARD DROP`
策略会丢弃转发包，测试脚本显式放行 `lan-root`。

### LAN 转向打包（真机）

包内新增 `usr/libexec/xp-client-routing`、`etc/uci-defaults/90-xp-client-firewall` 与
`etc/hotplug.d/{net,iface}/90-xp-client`；客户端进程仍然不碰路由、mark 与防火墙
（REQ-TUN-ENGINE），这些规则全部由打包侧持有。

转向用 `ip rule pref 5215 iif <lan> lookup 100` + 表 100 的 `default dev xp0`：只有从 LAN
设备**进来**的包查表 100，本机发出的连接不带该输入设备，因此 daemon/core 自身拨号不会回流
进隧道；LAN 前缀在同一张表里 `throw`，局域网互访仍走主表。

-- 包树语法：五个 shell 资产 `sh -n`、LuCI controller `luac -p`、三个 JSON 解析通过。

- firewall zone：uci-defaults 建 `xp`（device `xp0`，lan↔xp forwarding，`masq=0`）。
- 转向规则：`5215: from all iif br-lan lookup 100`；表 100 为 `default dev xp0` 加
  `throw 192.168.31.0/24`。
- 转发查找：`ip route get 1.1.1.1 iif br-lan from 192.168.31.6` → `dev xp0 table 100`。
- 局域网互访：`ip route get 192.168.31.50 iif br-lan from 192.168.31.6` → `dev br-lan`。
- 路由器自身：`ip route get 1.1.1.1 from 192.168.31.203` → `via 192.168.31.1 dev br-lan`，
  不进隧道。
- 防火墙链：`forward_lan` jump `accept_to_xp`（`oifname "xp0" accept`），`forward_xp`
  jump `accept_to_lan`。
- DNS VIP：`10.99.0.9/32 dev xp0 scope link src 10.99.0.2`；
  `nslookup example.com 10.99.0.9` 有应答。
- hotplug：`service xp-client restart` 后由 netdev hook 重新 apply，`logread` 有 steering 记录。

机内建 netns 客户端的路线走不通：内核没有 `veth`/`macvlan`（`RTNETLINK answers: Not supported`），
25.12.6 的 x86/64 源里也没有这两个 kmod（`apk add --simulate kmod-veth` 报 `no such package`，
`modules.builtin` 里同样没有），所以不是 vermagic 不匹配而是包根本不存在。真实 LAN 主机路径改用
同二层的一台普通主机验证，见下一节。

### 真实 LAN 主机二层端到端（同一台真机，2026-12-15）

把同二层的一台普通主机（`192.168.31.15`，PVE 宿主）的一条临时 `/32` 指向路由器，测完立刻删除。
它不是 netns 等价形态：包由独立主机发出，经 `br-lan` 进入路由器转发路径。

- 转向规则：`5215: from all iif br-lan lookup 100`；表 100 为 `default dev xp0` 加
  `throw 192.168.31.0/24`。
- 转发查找：`ip route get 1.1.1.1 iif br-lan from 192.168.31.15` → `dev xp0 table 100`。
- 直连对照：同一被钉住的 IPv4、同 1 MB 下载、不设路由时 `xp0` 计数完全不变
  （rx 843 包 / 1,041,773 B）。
- 经路由器：HTTP 200、1,000,000 B；`xp0` rx 843→1615 包、1,041,773→2,080,611 B
  （+1,038,838 B），tx 621→1113 包。
- LAN 主机 DNS：向 `192.168.31.203:53` 查 `example.com`，`rcode=0`、`ancount=2`，走
  dnsmasq → VIP → 隧道。
- 路由器自身：默认路由仍是 `via 192.168.31.1 dev br-lan`，自身流量不进隧道。

两跳用同一个地址（`curl -4 --resolve` 钉死），所以计数差异只能来自是否经过 `xp0`；`br-lan` 只有
`eth0` 一个成员，`192.168.31.15` 与路由器同网段，包确实以 `iif br-lan` 进入。临时路由已删除。

### 新构建真机复验（同一台真机，2026-12-15）

用 `scripts/build-openwrt-package.sh` 组装的包树覆盖安装（`tar -X` 排除包内 `config.json`），
旧二进制留在 `/tmp/xp-client.prev`。实测：

- 覆盖后 `config.json` 与安装前逐字节相同（`cmp` 通过），`xp0` 由 procd 重新拉起。
- `/api/status` 出现 `counters`：首次看到 core 时 `since=2026-12-15T10:02:53Z`、
  `reset_at=null`，管理页同时显示「用量计数自…起累计」。
- 只替换 core（对同一构建执行 `POST /api/upgrade`）：pid 25374→25491、`upgraded=true`、
  `reset_at=since=2026-12-15T10:03:50Z`，daemon 存活。
- 杀 core（`kill -9`）：daemon 随之退出，procd 重建整对进程，新 daemon 报
  `since=10:03:29Z`、`reset_at=null` —— 没观察到 pid 变化就不声称清零。
- EDNS0：同一台 LAN 主机查 `example.com`，纯 DNS 应答 `arcount=0`（61 B），带 `OPT`
  的查询应答 `arcount=1`（+11 B）；空应答（`microsoftonline.com`）同样回带 `OPT`。
- 订阅周期边界：`PUT /api/subscription {"interval_secs":30}` 返回
  `subscription.interval_secs 30 is outside 60..2592000`，端点集合不变。真机上没有跑整轮
  自动拉取，该路径由 VM 门禁 `scripts/xp-client-refresh-e2e.sh` 覆盖。
- 转发复验：同一台 LAN 主机经路由器下载 1 MB，`xp0` rx 0→906 包 / 1,044,202 B、HTTP 200。
- 包树首次携带 `usr/libexec/xp-client-uninstall`（上一版真机安装缺这个文件）。

## S2–S5 进度

### 代码落点

- `config.rs`：`ClientConfig` 与加载/校验；边界值在加载和每次 API 写入时统一执行。
- `daemon.rs`：daemon 角色。监督 core 子进程、HTTP API、令牌认证、内嵌管理页、
  `Prepare`/`Activate` 热切换、升级编排。
- `subscription.rs`：Mihomo profile 与 `vless://` / `ss://` / `hysteria2://` 导入。
  不支持的条目进入 `skipped`，不静默丢弃。
- `store.rs`：进程级保存锁、每进程 staging 文件、`0600`、`sync_all`、原子 `rename` 与目录
  `fsync`。
- `control.rs`：`Prepare` 接收完整客户端配置并构造 `RoutingSnapshot`（模式、规则与可选出站池）；
  `Activate` 通过 `arc-swap` 原子替换，既有流保持旧快照，新流使用新快照；DNS 配置变化清空应答缓存，
  映射与 fake-ip 池跨重载保留（切换 `normal`、离开 `fake-ip` 或 `fake-ip-range` 变化清空映射；
  离开 `fake-ip` 清空池，`fake-ip-range` 变化重建池），端点切换清空 DNS 缓存与映射；`Drain` /
  `Rollback` 在 v1 返回 not implemented。
- `client-web/`：独立管理页前端工程（Vite + TypeScript）；产物由
  `scripts/build-client-page.mjs` 内联成 `crates/xp-client/src/ui.generated.html`，每 2 秒轮询
  `/api/status`，订阅来源字段统一转义。
- `packaging/openwrt/`：procd init、UCI 进程参数（`enabled`、`listen`、`config`、
  `control_socket` 与转向策略）、包内 `config.json`、LAN 转向脚本、LuCI controller/menu/view。
- 运行目录约定：`--control-socket` 指向的目录必须由 core 账户可写（包内为
  `/var/run/xp-client`，`0750`、属主 `xp-client`）。socket 由降权后的 core 自己 bind，root 只有其父
  目录时 core 立即以 EACCES 退出、daemon 随后退出让 procd 重建，表现为服务抖动；各门禁脚本
  按同一约定建目录，并把二进制拷到该账户可执行的路径，不能直接从 `0700` 的构建树运行。

### 门禁结果（agent VM）

- 交叉构建：`cargo build --locked -p xp-client --target aarch64-unknown-linux-musl` 通过
  （`aarch64-linux-gnu-gcc` + `rust-lld` 自包含链接）。
- 包树：`scripts/build-openwrt-package.sh <aarch64-xp-client>` 组装 procd、UCI 配置、包内
  `config.json`、五个 shell 资产与 LuCI 资产（controller、menu.d、rpcd ACL）；脚本对每个
  shell 资产执行 `sh -n`，对 controller 执行 `luac -p`（缺 `luac` 视为失败），并解析三个
  JSON 资产。
- 导入与跳过：`cargo test -p xp-client` 的 subscription 用例覆盖 Mihomo profile 的三种协议、
  跳过项报告与单条 URI（vless / hysteria2）；真机 `/api/import` 复验见上文。
- 热切换：`sh scripts/xp-client-daemon-test.sh` 断言导入/切换前后 core pid 不变。
- 原子落盘：`cargo test -p xp-client` 的 store 用例覆盖写入后 `0600`、并发保存只发布完整
  文档、失败保存不遗留 staging 文件。
- 升级：`sh scripts/xp-client-daemon-test.sh` 以 SHA-256 校验的 9.9.9 二进制升级，并断言新
  core 版本为 9.9.9。
- 回滚：同一脚本断言坏校验和不触发回滚，首启失败时 `rolled_back=true` 且恢复后的 core 为
  9.9.9。

复现：`BIN=… NEW_BIN=… sh scripts/xp-client-daemon-test.sh`；
包树：`scripts/build-openwrt-package.sh <aarch64-xp-client>`。

### CI 门禁（GitHub Actions）

`ci.yml` 的 `xp-client-gates` 作业在每次 PR 上跑八道纯代码门禁：数据面（`s1-e2e`）、
LAN 转向与 DNS（`lan-e2e`）、三模式路由（`routing-e2e`）、三种上游（`protocol-e2e`）、
订阅自动刷新（`refresh-e2e`）、特权降权（`privilege-gate`）、升级与回滚（`daemon-test`），
以及包树与卸载残留（`build-openwrt-package.sh` + `uninstall-gate`）。前七道跑宿主构建；
最后一道另建一次 `x86_64-unknown-linux-musl` 产物，
因为设备收到的就是这个静态二进制，而它需要 `musl-tools`、`lua5.1` 与 `luac` 别名。
真机门禁（`xp-client-device-gate.sh`）需要一台连得上的路由器，不进入 CI，仍在真机上手工执行。
门禁直接操作 TUN、netns、`ip rule` 与 `sysctl`，
这些就是被测对象本身，所以作业用 `sudo env BIN=… sh` 运行；前七道的构建目标是宿主平台，
因为它们不检查产物，体积与 RSS 仍以 S0 记录为准。

`daemon-test` 需要一个版本号不同的二进制，而 `option_env!` 不进 Cargo 指纹，因此该作业另建
`target-999` 做一次 release 编译，把产物复制成 `newbin/xp-client-9.9.9`；`target-999` 与
`target` 一起进缓存，避免每次 PR 重编依赖。必须是 release：升级路径拒绝任何大于 64 MiB 的
候选，而该 crate 的 debug 产物是 128 MiB。

仍未进 CI 的只有 `s1-bench.sh`（吞吐与 RSS 在共享 runner 上不可重复），继续只在 agent VM 与
真机上执行。

### 测试覆盖

- `cargo test -p xp-client --lib` 覆盖资源档位与上限校验、路由解析/匹配、provider/GeoIP 与策略组健康、订阅规则导入、
  配置校验、store、DNS（含问答匹配、剩余 TTL、LRU 淘汰、Redir-Host Mapping/Fake-IP 与嗅探）、netstack、
  控制面与 daemon 单元，以及升级暂存摘要。
- `cargo test -p xp-transport` 与 `cargo test -p xp-proxy` 覆盖传输与代理回归。

### 与 SPEC 的已知差距

- **Mihomo DNS/嗅探对齐（ADR 0062）**：已对齐（解析器角色、redir-host/fake-ip、
  TUN/本地代理 preHandle 与嗅探、HTTP/2 HPACK Huffman 权威头、profile 显式导入、流级日志
  与日志路径重建、VLAN/控制面拉取策略解析）。新配置只写 Mihomo 字段，旧 core 无法读取
  缺少 `dns.upstream` 的文档，降级前需恢复旧字段；旧 core 忽略新增字段。
- **订阅自动刷新**：已实现，证据见下方「订阅自动刷新（agent VM 门禁）」。
- **计数跨重启**：取 REQ-UPGRADE 的上报路径。`/api/status` 新增 `counters`：`since` 由 core
  uptime 反推，`reset_at` 只在同一 daemon 观察到 core 的 pid 变化时出现；daemon 门禁在升级前
  断言 `since` 有值且 `reset_at` 为 null，升级后断言 `reset_at` 有值。页面显示同一对事实。
  计数本身仍不跨进程持久化，这是选择不做闪存写放大，不是静默归零。
- **DNS**：TTL 缓存（LRU 淘汰，命中提升为最近使用）、剩余 TTL、问答一致性校验（name/qtype/qclass）、按档位 soft 64 / hard 16 的解析并发上限
  与 `dns_dropped`、1232 字节 TC、非 IN 的 NOTIMP、大小写折叠、实际 DNS 端点变化时清缓存与同名合并、
  EDNS0 缓冲协商与 A/AAAA 并行引导解析均已实现；EDNS0 侧应答自带 `OPT`（公布 1232），有效
  上限取 `min(客户端公布值, 1232)` 且不低于 512，客户端未带 `OPT` 时不添加。传输上限与报文
  上限分开：TCP 路径按 16 位长度前缀的框架上限（`STREAM_LIMIT`）应答，不再套用 UDP 的 1232；
  不带 `OPT` 的查询按 RFC 1035 的 512 封顶。缓存命中在取 permit 之前应答，因此上游慢查询
  不会把已缓存的请求挤掉。
- **LAN 端到端**：已用同二层的一台普通主机验证（见下方「真实 LAN 主机二层端到端」）：计数 A/B
  对照证明该主机的流量经 `xp0` 出网，DNS 走路由器 VIP。路由器自身流量仍默认不进隧道。
- **卸载残留**：已在 OpenWrt 24.10.4 rootfs 的 chroot 中验证（见下方「卸载残留门禁」），
  并在 OpenWrt 25.12.5 x86_64 真机上复验（见下方「真机安装与卸载」）。
- **链接审计**：已完成，见下方「入站代码链接审计」。
- **三种上游出口**：验收 2 的 REALITY / SS2022 / Hysteria2 由
  `scripts/xp-client-protocol-e2e.sh` 覆盖，见下方「协议出口门禁」。

### 入站代码链接审计（agent VM，x86_64 musl）

同一 `[profile.release]`（`lto = "fat"`、`opt-level = "z"`、`strip = "symbols"`）下用
`CARGO_PROFILE_RELEASE_STRIP=none` 重建一次取符号表，比较发生在同一份代码与同一 codegen 配置内。

- `xp-client` 没有定义入站入口：`reality_tls::accept`、`ss2022::tcp::accept_tcp`、
  `TcpServerSession`、`vless::authorized_user`、`hysteria2::frame::read_tcp_request`、
  `hysteria2::frame::write_tcp_response`、`hysteria2::udp::Reassembler`、
  `Hysteria2MasqueradeSnapshot`；同一批名字在 `xp-proxy` 里分别有 1 / 2 / 6 / 1 / 1 / 2 / 2 / 14
  个定义。
- 两侧共用的是客户端侧实现：`xp_proxy_core::hysteria2` 41 对 88、`Salamander` 1 对 1。
- 内联风险：符号缺失本身不足以排除“被内联”，但同一配置下这些名字在 `xp-proxy` 里仍是独立
  定义，说明不是命名差异；剩余可能是客户端调用图不同带来更多内联，只能由行为证据排除。
- 体积口径：`.text` 客户端 2,700,862 B、`xp-proxy` 3,684,398 B；strip 只去符号与调试表，
  4,286,112 B 与未 strip 的 8,361,632 B 之间的差不是代码。

复现：

```sh
CARGO_TARGET_DIR=/tmp/symaudit CARGO_PROFILE_RELEASE_STRIP=none \
  cargo build --locked --release --target x86_64-unknown-linux-musl -p xp-client -p xp-proxy
```

再对两个二进制执行 `nm -C --defined-only` 并比对上列名字。

### 协议出口门禁（agent VM，x86_64 musl）

`scripts/xp-client-protocol-e2e.sh` 让同一份 `xp-client`、同一个 `xp0` 与同一套 flow 派发，
分别经 REALITY、SS2022 与 Hysteria2 拨到真实 `xp-proxy`，再从隧道取回 HTTP 正文：

- 每轮断言 `ip route get 10.99.0.1` 走 `xp0`、正文为 `proto-e2e-ok`、core 的
  `connections_total >= 1` 且 `bytes_to_lan > 0`，即字节确实经过栈与出站池。
- 两处必须显式给出，否则会假失败：
  - SS2022 与 Hysteria2 的监听绑 `0.0.0.0` 而不是 veth 地址：激活时的回环自检打
    `127.0.0.1:<port>`，绑单个地址的监听收不到。
  - Hysteria2 的中继目标策略默认拒绝私网，而 `10.99.0.1` 是伪造的公网地址；门禁给
    `xp-proxy` 带上节点本地白名单 `XP_HY2_ALLOWED_PRIVATE_CIDRS=10.99.0.0/16`。
- 本轮顺带修掉一个真实缺陷：`hysteria2://user:pass@host` 导入时只取了 username，落盘的
  auth 少了密码，服务端按认证失败处理。现在两种 userinfo 写法（`user%3Apass` 在 username、
  或 `user:pass` 分居两槽）都产出 `user:password`，由
  `subscription.rs` 的 `hysteria2_auth_is_the_user_password_pair` 固定。
- Hysteria2 用自签证书加 `cert_pin_sha256` 信任，与自签托管端点一致；门禁不使用
  `allow_insecure`，因此证书路径也被覆盖。

复现：`BIN=<target>/x86_64-unknown-linux-musl/release sh scripts/xp-client-protocol-e2e.sh`，
约 50 秒（三轮，每轮重建监听与 core）。

### 订阅自动刷新（agent VM 门禁）

daemon 按 `subscription.interval_secs` 自行刷新；`scripts/xp-client-refresh-e2e.sh` 分三段验证，
全部通过：

- 启动时文档已过期：`updated_at` 从 `2026-01-01T00:00:00Z` 前进，端点仍为 1 条。
- 订阅由 1 个端点变成 2 个：一个 interval 后集合为 `alpha`/`beta`，`selected` 跟随名字未变的
  `alpha`，即选择没有被重排打断。
- 停掉订阅服务：两个 interval 内出现 `last_error`（`Connection refused`），端点集合与
  `updated_at` 都不变，core 仍报 `active`。

实现口径：拉取在配置锁外进行，只有安装持锁；`refresh::install` 仅在 core 接受新池后写盘，
因此失败路径没有第二条写入口。失败重试延迟为 `min(interval, 300)` 秒；`updated_at` 不可解析
或晚于本机时钟时立即尝试。在途拉取若发现文档中的 `url` 已改指，放弃该次结果。

门禁自身第一次失败是断言捕捉点错误（在第二次成功前读了 `updated_at`），修正后复跑通过，
不属于产品缺陷。

复现：`BIN=<target>/x86_64-unknown-linux-musl/release sh scripts/xp-client-refresh-e2e.sh`，
约 2 分钟（两个 `interval_secs=60` 窗口）。

### 卸载残留门禁（agent VM，OpenWrt 24.10.4 rootfs）

`scripts/xp-client-uninstall-gate.sh` 把真实包树装进官方 x86/64 rootfs 的 chroot，用 procd 单元
的同一条命令行拉起 daemon，按 netdev hotplug 的方式执行 `xp-client-routing apply`，然后卸载。
持久化残留与运行期残留分开证明：

- 文件集合：卸载后 `find` 的快照与未安装前的解包逐字节相同（`diff` 为空），所以除包清单文件外
  没有任何持久化残留。`/tmp`（真机是 tmpfs，`/var` 是它的符号链接）不参与该比较。
- 运行期对象：`ip rule 5215`、`table 100` 的默认路由、`lo` 上的 DNS VIP、`firewall` 的
  `xp_client` zone 与两条 forwarding、`/etc/rc.d` 启用链接、dnsmasq drop-in、`/var/run/xp-client`
  与 `/etc/xp-client` 凭据，逐一断言消失；且无 `xp-client` 进程、无 `xp0` 设备遗留。
- 幂等与保留：连续两次卸载都返回 0；`--keep-config` 之后凭据保留、其余全部清除。
- 只删自己的对象：预置一个名为 `xp` 的操作方 zone 与同名无标记 drop-in 后，安装必须复用该
  zone 而不重复创建，卸载后两者都仍在，只有包添加的 forwarding 消失。

断言非空跑：把卸载脚本里删除 `firewall.xp_client` 或启用链接的两行分别置空，门禁分别在
`the firewall zone survived` 与 `the enable link survived` 处失败。

复现：`BIN=<target>/x86_64-unknown-linux-musl/release sh scripts/xp-client-uninstall-gate.sh`，
约 10 秒（rootfs 首次下载除外，缓存在 `/tmp/openwrt-24.10.4-x86-64-rootfs.tar.gz`）。

chroot 本身有三处必须显式补齐，否则会出现看起来像产品缺陷的假失败：设备节点要逐个绑定
（整目录绑定 `/dev` 会让 `/dev/urandom` 变成不可读的影子）；`/var/lock` 要预先建立，因为
`/etc/init.d/boot` 在真机上才通过 procd 创建它；`rc.common` 需要它来取锁，否则服务静默不启用。

### 真机安装与卸载（OpenWrt 25.12.5 x86_64）

`scripts/xp-client-device-gate.sh` 是驱动，`scripts/xp-client-device-gate.remote` 在路由器上执行：
`PKG=<tar.gz> HOST=root@<router> sh scripts/xp-client-device-gate.sh`（不给 `PKG` 时用
`scripts/build-openwrt-package.sh` 现场切包树，需要本机有 `python3` 与 `luac`）。

- 安装：根相对解包 13 个文件，`procd` 拉起 daemon 后 core 建出 `xp0`，`enable` 建立
  `/etc/rc.d/S95xp-client`。
- 管理面：页面带刷新周期控件与下次刷新行；没有订阅时 `/api/status` 报 `"subscription":null`，
  不编造截止时间。
- 周期：缺省 86400 秒；把 `updated_at` 置成过去时间并指向不可达 URL 后，失败只写 `last_error`，
  端点集合不变；`PUT /api/subscription {"interval_secs":1800}` 返回 200 并在状态里回读；
  低于 60 秒下限的请求被拒。
- 卸载：helper 连续两次返回 0，包文件全部消失；`ip rule 5215`、`table 100`、`xp0`、
  firewall 的 `xp` zone、dnsmasq drop-in、`/var/run/xp-client`、`/etc/xp-client` 与启用链接均无
  残留；持久化文件集合与未安装前的 3610 项快照逐字节相同。

两处必须在真机上显式处理，否则会假失败：`xp-client-routing apply` 的规则匹配 `iif br-lan`，
正好是操作方 SSH 会话进入的接口，所以门禁先拆掉转向粘合再启动 daemon（转向对象仍由
`scripts/xp-client-uninstall-gate.sh` 在隔离 netns 覆盖）；该镜像没有 `diff(1)`，文件集比较
用 `cmp` 并自行打印 surviving / lost 行。

### core 降权（ADR 0052）

daemon 保留 root，core 以包创建的 `xp-client` 账户运行；不用文件 capability，也不加常驻 root
helper：

- 设备与配置以继承描述符交付。daemon 用 `packet_io::linux::create` 建好 `xp0`（MTU 与
  `IFF_UP` 一并设置），每次启动 core 时 `dup` 一份、清 `FD_CLOEXEC`，把 fd 号经
  `XP_CLIENT_TUN_FD` 交给子进程；`0600 root` 的凭据文档以只读 fd 经 `XP_CLIENT_CONFIG_FD`
  交付。core 侧对应 `TunDevice::from_fd` 与 `ClientConfig::load_fd`；只有不经 daemon 直接以
  root 运行 core 的主机门禁会在两个变量缺失时回落到自行打开，daemon 启动的 core 不走该路径。
- 降权在 `pre_exec` 完成：配置要求绑定 WAN 时先 `capset` 收窄并用 `PR_SET_KEEPCAPS` 保留，
  再 `setgroups(0)` → `setgid` → `setuid`，最后 ambient raise 交付 `CAP_NET_RAW`；不分配；
  账户不存在时跳过，所以开发机与主机门禁照旧可用。
- daemon 常驻持有 TUN 主描述符；`/var/run/xp-client` 由 init 脚本 `chown xp-client`（0750），
  控制 socket 由 core 绑定为 `0600`。

证据（agent VM，x86_64 musl）：

- `scripts/xp-client-uninstall-gate.sh` 新增两条断言：运行中 core 的 uid 等于包里账户的 uid
  （实测 65533，而不是只确认 `/etc/passwd` 有这一行），以及卸载后该账户从 `/etc/passwd`、
  `/etc/group`、`/etc/shadow` 消失。
- 路径集合仍与 pristine rootfs 完全相同；账户三行的移除由上面的单独断言覆盖。
- 同一轮 `xp-client-s1-e2e.sh`、`xp-client-lan-e2e.sh`、`xp-client-refresh-e2e.sh` 全绿，
  降权没有破坏数据面、DNS 与刷新。

证据（真机 OpenWrt 25.12.6 x86_64）：

- `--role daemon` 的 uid 为 0，`--role core` 的 uid 为 65533；`/var/run/xp-client` 与
  `core.sock` 的属主都是 `xp-client`。
- 只替换 core 的同构建升级：pid 26159→26355、`upgraded=true`、`rolled_back=false`；
  100 ms 采样 60 次得到 `gone_samples=0`，之后 `ip -br link` 仍显示 `xp0`，新 core 的 uid
  仍是 65533。
- 同一台 LAN 主机经路由器下载 1 MB：HTTP 200，`xp0` rx 0→910 包 / 1,044,367 B。

## S1 出口门禁

未达标则回到 [ADR 0048](../../adr/0048-netstack-smoltcp.md) 重新选型，不带着缺口进 S2。

- 参考硬件单流吞吐 ≥ 100 Mbps（MTU 1420，1400 B MSS）。
- 256 并发连接下常驻 RSS ≤ 12 MiB（`VmRSS` 绝对值，8 KiB 会话缓冲；阈值依据见上表）。
- 1% 丢包注入下握手成功率与单流吞吐不出现数量级下降。
- 经真实 `xp-proxy` 监听的 REALITY 出站成功，证明栈与传输层拼装正确。
- **订阅自动刷新**：已实现，证据见上文「订阅自动刷新（agent VM 门禁）」。
