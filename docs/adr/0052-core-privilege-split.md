# ADR 0052：core 降权为独立账户，daemon 保留 root

## 状态

Accepted（2026-12-15）。关闭 0047 留下的“daemon 降权”未决项。

## 背景

ADR 0047 把客户端拆成 daemon 与 core，两者都以 root 运行，并把降权留作后续决定；SPEC 的
未决项与实现文档也一直挂着这一条。拆分已经拿到故障与升级隔离，但没有拿到权限隔离：终止
TCP、解析报文的是 core，而它同样握着 root。

路由器上真正需要特权的只有三件事：创建 TUN（`CAP_NET_ADMIN`）、替换 root 所有的安装
二进制、以及改路由与防火墙。前两件都在 daemon 侧：升级事务是 daemon 的职责，转向由包内的
root 脚本执行。core 只需要一个已经打开的设备描述符。

## 决定

1. **daemon 保留 root**。它由 procd 以 root 启动，负责创建 TUN、替换二进制、编排升级。这不是
   遗留，而是它的职责。
2. **core 以专用账户 `xp-client` 运行**，不保留 supplementary groups。它唯一的 capability 是
   `CAP_NET_RAW`，且只在配置要求它把自身出站绑定到 WAN 接口（ADR 0049 决定 6）时才保留：
   `SO_BINDTODEVICE` 单独由这个 capability 把关，否则 core 的每次拨号都会得到 `EPERM`。daemon 在
   `exec` 前用 `PR_SET_KEEPCAPS`、`capset` 与 ambient raise 交付这一个位，不依赖文件 capability，
   因此升级替换二进制后无需重新 `setcap`；core 的 `CapEff` 里应当只剩第 13 位。
3. **特权对象以继承描述符交付**。daemon 用 `packet_io::linux::create` 建好设备，每次启动 core
   时 `dup` 一份、清掉 `FD_CLOEXEC`，把 fd 号经环境变量交给子进程；子进程用 `TunDevice::from_fd`
   接管。daemon 启动的 core 从不 `open("/dev/net/tun")`；只有不经 daemon、以 root 直接运行的
   主机门禁才在环境变量缺失时回落到自行打开。
4. **daemon 常驻持有 master fd**。所以“只换 core”的升级不会让 `xp0` 消失，引用它的路由与
   `ip rule` 也不需要在升级窗口里重建。
5. **配置文件同样以只读 fd 继承**。凭据文档保持 `0600 root`，core 读不到文件也不需要读：
   它拿到的是一个只读描述符，读完即关闭。
6. **运行时目录归 core**。`/var/run/xp-client`（OpenWrt 的 `/tmp/run`）由 init 脚本
   `chown xp-client`（0750），控制 socket 由 core 绑定。socket 的权威从“root 进程”变成
   “core 进程”，而 core 本身已无特权，可窃取的东西随之下移。
7. **账户由包管理**。安装期 uci-defaults 创建，卸载期 `xp-client-uninstall` 删除，
   `/etc/passwd`、`/etc/shadow`、`/etc/group` 三行一并移除，使卸载后的 rootfs 与安装前逐字节一致。
8. **账户缺失时以 root 运行**，并在日志里说明。开发机与主机门禁没有这个账户，这条降级让它们
   继续可用；真机门禁才是降权的证据。

## 否决的备选

- **全体保持 root**：现状。core 解析每一个报文却与 daemon 同权限，拆分只剩故障隔离。
- **文件 capability（`setcap cap_net_admin`）**：需要 `libcap-bin` 与带 xattr 的 rootfs，每次升级
  替换二进制后都要重新 `setcap`；漏掉时表现为“设备打不开”，而不是可读的权限错误。
- **常驻 root helper 传 fd（`SCM_RIGHTS`）**：多一个常驻 root 进程、一套对端 credential 校验与
  它自己的生命周期，收益与“daemon 本来就是 root”重叠。
- **procd 先建接口、core 再 attach**：对已存在的 tun 设备做 `TUNSETIFF` 仍然需要
  `CAP_NET_ADMIN`，这条路走不通。
- **用 `nobody`/`nogroup`**：不必新增账户，但与机器上其它非特权服务共享 uid；同 uid 的进程可以
  ptrace 读走 core 内存里的端点凭据。专用账户才是隔离。

## 后果

- **core 被攻破时没有特权**，但内存里仍有端点凭据：这是降权能给的边界，不是机密性承诺。
- **daemon 仍是 root，并且仍然提供管理面**。它只监听回环、要求 Bearer token，这条门没有变宽。
- **升级仍在 root 侧**：core 只被替换，不被让权；一次失败的替换仍由 daemon 回滚。
- **卸载多一步**：不删账户就破坏“卸载后与安装前一致”的断言，门禁会失败。
- **两种运行形态并存**：有账户时降权、无账户时 root。真机门禁与主机门禁覆盖的正是这两种形态。
- 控制 socket 目录的所有者从 root 变成 core 账户；任何同 uid 进程都能向 core 下发快照，但那个
  进程与 core 同级，拿不到更多东西。

## 验证

- 真机上 `--role core` 的进程 uid 为 `xp-client`，`--role daemon` 仍为 root。
- 只替换 core 的升级后 `xp0` 不消失、`ip rule 5215` 与表 100 的默认路由不变。
- 卸载后 `/etc/passwd`、`/etc/group`、`/etc/shadow` 里没有 `xp-client` 行，卸载门禁断言通过。
- 没有该账户的主机上 core 仍以 root 启动，四道主机门禁照旧通过。
