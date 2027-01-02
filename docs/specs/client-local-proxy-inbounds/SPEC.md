# 客户端本地混合代理入站端口

> 本文是当前有效的主题合同。实现覆盖与交付状态见 [IMPLEMENTATION.md](./IMPLEMENTATION.md)，
> 主题生命周期与决策记录见 [HISTORY.md](./HISTORY.md)。

## Related ADRs

- [ADR 0057：客户端流量入口分层与跨平台出站套接字保护](../../adr/0057-client-ingress-modes-and-socket-protection.md)

## Context and Scope

用户有时需要让不同程序使用不同入口作为网络出口。本主题定义客户端为每个当前
`🛬 {base}` 落地组与每个当前 **Access Point** 提供本地混合代理入站端口的能力，并为整个
客户端入站提供一个统一的局域网共享开关；同时定义 **System Proxy Inbound Port** 的端口编辑
与随机分配。规范中的 `🛬 *` 表示全部当前 `🛬 {base}` 落地组，不是字面分组名或额外占位入口。

- In scope：本地入站端口列表、逐入口启用状态、端口自动分配/编辑/随机、全局局域网共享、
  系统代理入站端口编辑/随机、状态与错误反馈、配置持久化，以及入口目标不可用时的保留与恢复。
- Out of scope：改变 `🛬 {base}` 落地组或 **Access Point** 的定义、选择与生成；修改订阅、集群或节点状态；
  自动识别或接管程序流量；认证体系、公网代理暴露与远程管理；扩展混合代理之外的协议能力。

## Terms and Interfaces

- **Local Inbound Port**：绑定到一个可选入口的本地混合代理入站端口；程序通过它使用该入口的
  出口。
- **LAN Sharing**：唯一的全局开关，决定全部 **Local Inbound Port** 与
  **System Proxy Inbound Port** 是否接受局域网内其他设备的连接。
- **System Proxy Inbound Port**：系统代理模式使用的本地混合代理入站端口（默认
  `127.0.0.1:7890`），供系统代理设置与终端代理命令使用；它独立于 **Local Inbound Port**
  列表，并有自己的端口设置与随机分配；局域网共享由唯一的全局 **LAN Sharing** 开关控制。
- **Entry**：一个当前 `🛬 {base}` 落地组或一个当前 **Access Point**。本主题只把 Entry
  作为端口绑定的选择对象，不定义或改变 Entry 自身的语义。
- Interface：用户可见的本地入站配置列表，以及每个 Entry 对应的本地混合代理监听地址；具体
  配置接口与展示形态由实现定义；在常规设置页宽度下，每个 Entry 的配置行必须紧凑显示，
  在两行内完成入口、端口操作、启用状态与状态/错误；**LAN Sharing** 以本地入站配置区域顶部唯一卡片行
  呈现，同时控制系统代理与全部本地入站，不得在卡片或 Entry 行内重复出现。每个 Entry 只保留
  一个启用开关；**System Proxy Inbound Port** 卡片只包含端口编辑、随机操作与状态；所有开关
  必须与各卡片右侧内容边缘对齐。

## Requirements

### REQ-CLPI-001：入口与默认状态

- 客户端必须为每个当前 `🛬 {base}` 落地组与每个当前 **Access Point** 提供可配置的本地入站端口 Entry。
- 每个 Entry 必须有独立的启用开关，默认关闭。
- 新出现的落地组或 **Access Point** 默认关闭，不得自动启用。
- Entry 目标暂时不可用或被移除时，必须保留其端口与启用偏好，标记为不可用并停止提供服务；
  目标恢复后，原本启用的 Entry 必须使用已保存配置和当前全局 **LAN Sharing** 设置恢复，原本
  关闭的 Entry 保持关闭。
- 订阅刷新导致 Access Point 的 endpoint id 变化时，已保存的 Access Point 入口必须映射到
  新 id 并保留启用偏好与端口。
- 本主题不改变 `🛬 {base}` 落地组或 **Access Point** 本身的定义、选择与生成。

### REQ-CLPI-002：首次启用与自动分配

- Entry 首次启用时，客户端必须自动分配一个可用端口并持久化。
- 停用 Entry 必须保留已分配端口；再次启用时必须沿用已保存端口。
- 启动时若已保存端口被占用，必须将该 Entry 标记为不可用并给出明确错误，不得静默改绑其他端口。
- 端口配置必须跨重启保留。

### REQ-CLPI-003：端口编辑与校验

- 用户必须能够编辑每个 Entry 的端口。
- 端口合法且可用时，修改必须生效并持久化。
- 端口非法或与其他端口冲突时，必须给出明确错误并保留修改前的端口，不得静默改绑。
- 单个 Entry 的端口错误不得改变其他 Entry 的配置。

### REQ-CLPI-004：一键随机

- 每个 Entry 的端口旁必须提供一键随机操作。
- 随机操作必须生成一个可用端口、填入该 Entry 并立即生效。
- 随机结果必须仍可继续手动编辑。
- 随机结果不可用或冲突时，必须保留修改前的端口并给出明确提示。

### REQ-CLPI-005：局域网共享

- 全部客户端入站（**System Proxy Inbound Port** 与全部 **Local Inbound Port**）必须共用唯一的
  **LAN Sharing** 开关，默认关闭；不得在系统代理卡片、本地入站卡片或 Entry 行内重复提供开关。
- 关闭时，系统代理与全部本地入站端口仅本机可访问。
- 开启时，系统代理与全部本地入站端口绑定 IPv4 通配地址，但只接受回环、私有、链路本地或
  CGNAT 等局域网对端；公网对端在握手前丢弃，不获得代理服务；界面必须显示无认证风险提示；
  切换开关必须同时重绑系统代理与全部已启用 Entry 的监听地址，无需逐项操作。
- 开启 **LAN Sharing** 不新增认证机制。
- 当前 LAN Sharing 仅绑定 IPv4 通配地址；若 `ingress.mixed_listen` 配置为 IPv6 回环 `[::1]`，
  开启 LAN Sharing 时归一化为 `127.0.0.1:<port>` 并持久化，关闭后不自动恢复原 IPv6 地址。
- 每个 Entry 的启用开关只控制该 Entry 自身，不改变全局 **LAN Sharing** 设置。

### REQ-CLPI-006：使用方式与出口绑定

- 每个 Entry 的端口必须作为本地混合代理入站端口供程序配置使用。
- 通过某 Entry 端口进入的连接必须使用该 Entry 对应的出口；其他 Entry 的配置与状态不得改变
  该端口绑定的 Entry。
- 同一 Entry 的端口必须允许被多个程序共同使用。
- 客户端不得自动识别、接管或改写程序的代理配置。

### REQ-CLPI-007：状态、错误与运行生命周期

- 界面必须显示每个 Entry 的端口、启用状态与当前可用性，并在本地入站配置区域顶部显示全局 **LAN Sharing**
  状态与无认证风险提示。
- 端口冲突、目标不可用等异常必须按 Entry 显示可读原因。
- 客户端未运行时，本地入站端口不得提供服务；重新运行后必须按已保存配置恢复。
- 一个 Entry 的异常不得影响其他 Entry 的独立配置。

### REQ-CLPI-008：边界约束

- 本主题不得改变 `🛬 {base}` 落地组或 **Access Point** 的语义、选择规则或订阅输出。
- 本主题不得引入公网代理服务、认证体系或远程管理能力。
- 本主题不得扩展混合代理协议能力。
- 本主题不得实现按程序自动匹配或自动配置。

### REQ-CLPI-009：系统代理入站端口设置与随机

- 系统代理入站端口默认使用 `127.0.0.1:7890`，必须支持手动编辑与一键随机分配。
- 合法且可用的端口修改必须立即生效并持久化；非法、冲突或已占用端口必须报错并保留原端口。
- 系统代理端口必须与全部 **Local Inbound Port** 端口互不冲突。
- 连接状态下修改端口必须重新绑定系统代理监听并更新系统代理配置；系统代理与复制命令仍使用
  回环地址访问该端口，不得因为局域网共享而写入通配地址。

### REQ-CLPI-010：系统代理入站端口局域网共享

- 系统代理入站端口的局域网共享由唯一的全局 **LAN Sharing** 开关控制，不得有独立开关。
- 全局开关关闭时系统代理仅绑定回环地址；开启时绑定 IPv4 通配地址并只接受局域网对端，公网
  对端在握手前丢弃；界面必须显示无认证风险提示。
- 开启 **LAN Sharing** 不新增认证机制；切换全局开关必须同时重新绑定系统代理与本地入站监听。
- 系统代理设置与终端代理命令始终使用回环地址；每个 Entry 的启用开关与全局局域网共享互不影响。

## Verification

### VER-CLPI-001

- Method：产品验收与配置状态检查，覆盖多个 `🛬 {base}` 落地组、多个 **Access Point**、新增入口与目标暂时
  不可用/移除场景。
- covers: `REQ-CLPI-001`
- Pass condition：列表包含全部 Entry；默认关闭；新 Entry 不自动启用；不可用/移除 Entry 保留
  配置并停止服务；目标恢复后按原启用偏好与原端口恢复。

### VER-CLPI-002

- Method：启用、停用、重启与端口占用场景的配置状态检查。
- covers: `REQ-CLPI-002`
- Pass condition：首次启用自动分配并保存端口；停用保留端口；再次启用沿用原端口；重启后配置
  保持；已保存端口被占用时显示错误且不静默改绑。

### VER-CLPI-003

- Method：端口编辑与一键随机交互检查，覆盖合法、非法、占用与冲突输入。
- covers: `REQ-CLPI-003`, `REQ-CLPI-004`
- Pass condition：合法编辑生效并持久化；非法或冲突输入保留原端口并报错；随机操作立即生成并
  生效，结果可继续编辑；随机冲突时保留原端口并提示。

### VER-CLPI-004

- Method：全局 **LAN Sharing** 开关与访问边界检查。
- covers: `REQ-CLPI-005`
- Pass condition：界面只有一个全局 LAN Sharing 开关；默认关闭且系统代理与全部本地端口仅本机
  可访问；开启后系统代理与全部已启用端口只接受局域网对端并显示无认证风险提示，公网对端
  在握手前丢弃；每个 Entry 只有一个启用开关，没有卡片内或逐项 LAN 开关。

### VER-CLPI-005

- Method：程序经本地端口接入的端到端验收，覆盖多程序共用与 Entry 配置变更。
- covers: `REQ-CLPI-006`
- Pass condition：经某 Entry 端口进入的连接使用该 Entry 的出口；其他 Entry 的配置与状态不改变
  该端口绑定；多个程序可并发共用同一端口；客户端不自动接管或改写程序配置。

### VER-CLPI-006

- Method：状态展示、错误隔离、停止运行与重新启动检查。
- covers: `REQ-CLPI-007`
- Pass condition：每个 Entry 显示端口、启用状态与可用性；本地入站配置区域顶部显示全局 **LAN Sharing**
  状态与风险提示；异常显示可读原因；客户端未运行时端口不提供服务；重启后按保存配置恢复；
  单个 Entry 异常不影响其他 Entry。

### VER-CLPI-007

- Method：范围边界检查与文档审阅。
- covers: `REQ-CLPI-008`
- Pass condition：未改变 `🛬 {base}` 落地组或 **Access Point** 的语义、选择或订阅输出；未引入公网代理服务、
  认证或远程管理；未扩展混合代理协议；未实现按程序自动匹配或自动配置。

### VER-CLPI-008

- Method：系统代理入站端口的编辑、随机、冲突与持久化检查，覆盖连接与断开状态。
- covers: `REQ-CLPI-009`
- Pass condition：默认端口为 `127.0.0.1:7890`；合法编辑或随机立即生效并持久化；非法、占用或
  与本地入站冲突时保留原端口并报错；连接时修改会重新绑定并保持系统代理指向回环地址。

### VER-CLPI-009

- Method：全局 **LAN Sharing** 开关对系统代理入站端口的作用检查。
- covers: `REQ-CLPI-010`
- Pass condition：系统代理没有独立 LAN 开关；全局开关默认关闭且仅本机可访问；开启后仅局域网
  设备可访问并显示无认证风险提示；公网对端在握手前丢弃；切换会同时重新绑定系统代理与本地
  入站监听；系统代理设置与终端命令仍指向回环地址。

## Visual Evidence

- Light: [assets/settings-light.png](./assets/settings-light.png)
- Dark: [assets/settings-dark.png](./assets/settings-dark.png)
- 生成命令：`cargo run -p xp-client-ui --example render_settings_snapshot -- <output.png> light|dark`
- 说明：396x668 的组件级 headless Slint 渲染快照，不是 WindowServer 真实窗口截图；真实窗口捕获需主人逐次确认 `target_program` 与范围。

## References

- `./IMPLEMENTATION.md`
- `./HISTORY.md`
- `../../../GLOSSARY.md`
