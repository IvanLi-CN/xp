# 兼容性基线

本矩阵是 native proxy 的发布门禁。只有锁定具体版本、fixture identity 和运行
环境后，才能宣称兼容；协议单测或单向 smoke 不能替代四条路径的
互操作证据。

## 固定版本

- Xray：`26.3.27`，证据来源是
  `scripts/e2e/docker-compose.xray.yml` 的默认 image tag。
- Mihomo：`v1.19.29`，证据来源是
  `scripts/e2e/install-mihomo-v1.19.29.sh`。
- Native VLESS protocol：TCP VLESS + REALITY + XHTTP `stream-one`，证据来源是主题
  SPEC 与 golden snapshot。

未明确写入版本、平台、镜像 digest/asset checksum 和测试产物 identity 的运行，
不能成为 release compatibility evidence。

## 控制协议版本

native control protocol 为 v3。`ListenerSnapshot` 是带协议标签的联合体：`vless_xhttp` 分支
保留 REALITY、path、fallbacks 与 XMUX 字段，`ss2022` 分支只表达 bind、endpoint_id、method
与 server PSK。v2 与 v3 互不接受对方的快照或状态响应，`xp` 与 `xp-proxy` 必须成对部署。

上述 Compatibility Baseline 不因协议升版改变。SS2022 的方法、EIH、TCP/UDP 线格式与参考实现
互操作证据由 [native SS2022 主题](../native-ss2022-proxy/SPEC.md) 定义，并与本矩阵使用同一
锁定基线和候选 SHA；本文件不预先声明尚未运行的 SS2022 互操作结果。

## Hysteria2（计划，未交付）

Hysteria2 主题计划把 control protocol 升到 v4，并增加 `hysteria2` listener 分支。v3 与 v4
互不接受对方快照或状态响应；回滚到 v4 之前必须先删除所有 Hysteria2 端点。
协议与验收合同见 [native Hysteria2 主题](../native-hysteria2-proxy/SPEC.md)。

固定基线：官方 `app/v2.14.0`、sing-box `v1.14.8`、Mihomo `v1.19.29`（沿用本文件既有基线）、
`shoes 0.3.8`、`rsteria2 0.1.1`。六向矩阵：官方 client→native listener、native outbound→官方 server、
sing-box client→native listener、Mihomo 订阅→native listener、shoes client→native listener、
rsteria2 client→native listener。覆盖按方向与对端能力收敛：TCP 全向；UDP 只要求 server 入站方向，
因为 native outbound 只转发 TCP；Salamander 在官方、sing-box、Mihomo、shoes client 与 rsteria2
方向；Brutal 只在配置带宽且对端支持时；端口跳跃只在配置范围且对端支持时。`shoes` server 不覆盖 Brutal 与
Salamander，`rsteria2` 只覆盖 client。

本文件不预先声明尚未运行的 Hysteria2 结果；在六向证据与 v3↔v4 成对升级/回滚证据产生前，
Hysteria2 不得进入 release compatibility 结论。

## 互操作矩阵

- **Rust inbound <- Xray outbound：** Xray `26.3.27` VLESS/REALITY/XHTTP client。
  必须证明正确握手、认证、大小 payload、并发 stream、idle reuse，
  以及主动断线后 reconnect。
- **Rust inbound <- Mihomo client：** Mihomo `v1.19.29` YAML 与 URI。
  必须证明 `network: xhttp`、`alpn: [h2]`、固定 path/mode、六项 XMUX、
  连接上限和重连。
- **Rust outbound -> Xray inbound：** Xray `26.3.27` inbound。
  必须证明 Rust client REALITY key schedule、SNI/ALPN/fingerprint、VLESS framing 和
  TCP payload。
- **Rust outbound -> Mihomo-compatible server：** 固定 Mihomo-compatible H2/REALITY
  fixture。必须证明 server compatibility、stream cancellation、错误凭据和远端关闭。

每一方向都必须记录：

- 小包、大包和至少 64 个并发 stream；
- 预热后 idle reuse、主动断开、半关闭和 reconnect；
- UUID、REALITY key、SNI、short ID、ALPN、fingerprint 错误与畸形握手；
- stream cancellation、flow control、上游断开、FD/连接/内存上界；
- 外层 TCP 建连数、H2 transport 数、native session 数和结果分类。

## Fallback 矩阵

fallback 是 endpoint snapshot 的固定配置，不接受客户端任意 target、Host、SNI、URL
或 authority。必须分别验证：

- `http`：协议级 request relay、固定 authority、请求/响应 hop-by-hop header 清理。
- `https`：只向固定 authority 建立 TLS tunnel；错误 SNI/authority 不得扩大目标。
- `h2`：HTTP/2 over TLS 的固定目标、stream 生命周期和 header 过滤。
- `h2c`：cleartext HTTP/2 prior-knowledge 的固定目标、stream 生命周期和 header 过滤。

主人尚未确认四种 scheme 是否都要求协议级语义。
若最终合同只需 raw TCP compatibility，必须显式缩小 scheme 枚举并同步 SPEC；
实现不得静默把四种 scheme 都当作 raw relay。

另需覆盖：目标拒绝、空 authority、authority alias、错误 scheme、redirect。
还需覆盖上游超时、上游断开、malformed request、重复 header 和任意目标注入。

## Deployment evidence

Compatibility Baseline 之外还必须有 Agent VM evidence：

- systemd 独立 `xp-proxy` service 的安装、权限、ready、stop/drain、升级和回滚；
- OpenRC 独立 service 的 `stop -> stopped twice -> start -> ready twice`，以及 crashed
  state、respawn、upgrade 和 rollback；
- Xray/native 同端口冲突、两端口并行、双 owner fail-closed 和 owner handoff；
- proxy crash、XP crash、control socket 消失、陈旧 snapshot、generation conflict 和
  unknown outcome；
- release asset checksum、transaction backup、`rollback_failed`、
  `cleanup_incomplete: committed_upgrade` 和 secret/symlink 安全检查。

## Evidence policy

只有四条互操作路径、fallback、部署、资源和安全 evidence 全部绑定到同一
候选 SHA，并且 `active_ingress` 条件全部成立时，才能把 native proxy
标记为可用。
Xray/Mihomo 的单元测试、现有 XHTTP spike 或“xp-proxy 进程已启动”都不能单独
解锁 production capability。

## IPv6 TCP 验证入口

`address_family.py` 是协议正确性 fixture，不用于测量性能。两侧代理和目标站分别使用明确地址族。

```sh
python3 scripts/perf/xp-proxy/address_family.py --peer xray \
  --xp /path/to/xp-proxy --xray /path/to/xray --output /tmp/address-xray
python3 scripts/perf/xp-proxy/address_family.py --peer mihomo \
  --xp /path/to/xp-proxy --xray /path/to/xray --mihomo /path/to/mihomo \
  --xray-evidence /tmp/address-xray/result.json --output /tmp/address-mihomo
```

Mihomo 入口要求同一代理二进制已有成功的 Xray receipt；版本和发布资产校验和沿用锁定基线。

每个方向验证四种地址组合、1/8 并发、复用与新连接，以及上传/下载 SHA256；保留实时服务端 socket 和目标的 peer/local 证据。

Linux 故障使用 `scripts/testbox/native-ip-faults.py`，只在临时 mount/network namespace 内设置 sysctl 和 hosts。

服务生命周期使用 `scripts/testbox/native-ip-services.py`，要求隔离环境中已通过官方 `xp-ops init/bootstrap` 安装服务。

该 fixture 手工重放测试 snapshot，验证 systemd/OpenRC 的双栈流量、重启 idle 和 Xray/native 同端口 handoff。

`scripts/testbox/native-ip-container.py` 仅验证候选二进制在官方镜像中的双栈流量和重启，不解锁容器 native capability 或替代容器部署合同。

以上 fixture 均不得在生产节点运行。候选 SHA、构建产物哈希和原始结果应保留在对应 Actions artifact 或任务验收证据中。

## 托管 REALITY TLS fallback

使用 XP 生成的托管端点快照，让 Xray 26.3.27 与 xp-proxy 使用同一个 HTTPS canary。
`canary_upstream` 留空。普通 HTTPS 在 HTTP/1.1 和 HTTP/2 下均须返回 canary 的证书；
`/generate_204` 须返回 204，签名 Mesh 须通过，未授权请求须拒绝。
记录 canary 不可达、错误 SNI 和畸形 TLS 的表现。无需复制 Xray 认证前拨号行为。
跨 control 协议版本（v2/v3）须覆盖双方拒绝发布和拒绝激活；能力缺失时仍须拒绝发布要求
该能力的新 snapshot。

在隔离环境中运行以下探针，使用同一候选构建的两个 Rust 程序及锁定的 Xray 资产。探针生成临时证书和集群身份，并使用 XP 自己发布的快照。

```sh
python3 scripts/testbox/native-reality-canary.py /path/to/xp /path/to/xp-proxy /path/to/xray
```
