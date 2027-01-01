# ADR 0055：客户端软硬路由资源档位

## 状态

Accepted（2026-12-21）。约束 `xp-client` 的启动参数、配置上限、内部表规模与节点运营偏好。

## 背景

同一个客户端需要覆盖两类差异很大的设备：

- **软路由**：x86_64/ARM，内存与磁盘相对充裕，可能运行数千连接、更大的 TCP 缓冲、更大的
  DNS 缓存和更多规则。
- **硬路由**：128–255 MiB 内存，CPU 较弱、flash 较小；默认客户端配置已接近它的安全预算。

如果所有设备共用软路由的上限，一份过大的 `max_connections` / `tcp_buffer_kib` /
`dns.cache-max-size` / 规则订阅就可能在硬路由上耗尽内存。反过来，把默认值压到硬路由级别又限制
软路由的能力。需要一种**启动时确定、两类设备都显式可见**的资源档位，而不是在运行时按负载猜测。

## 决定

1. **启动参数**：`xp-client --profile auto|soft|hard`，缺省 `auto`。`daemon` 与 `core` 都接受；
   `daemon` 在启动时解析一次 `auto`，并把解析后的 `soft` / `hard` 通过 `--profile` 传给它启动的
   `core`，避免两个进程在阈值边界上得出不同结果。OpenWrt 通过
   `/etc/config/xp-client` 的 `option profile 'auto'` 暴露同一开关，由 procd 传入。
2. **auto 判定**：读取 `/proc/meminfo` 的 `MemTotal`（KiB）。小于 256 MiB 选择 `hard`，否则
   `soft`；读取或解析失败按 `hard` 处理（保守）。cgroup/容器内存限制不参与自动判定；需要精确
   控制时显式指定档位。
3. **档位是上限与内部预算，不是隐式改写**：`config.json` 中操作方填写的值保持原样；超过档位上限
   时在启动、控制面 `Prepare`、API 写入和订阅安装入口**拒绝**并报告字段、档位与上限，不做静默
   clamp。显式 `soft` / `hard` 覆盖 `auto`。档位在进程启动时固定，切换需要重启服务；运行中的
   模式/规则热切换不受影响。
4. **档位表**（配置字段的原有合法范围继续生效）：

   | 项                            | soft（软路由） | hard（硬路由） |
   | ----------------------------- | -------------- | -------------- |
   | `limits.max_connections` 上限 | 10000          | 256            |
   | `limits.tcp_buffer_kib` 上限  | 1024           | 16             |
   | `dns.cache-max-size` 上限     | 65536          | 512            |
   | 编译规则上限                  | 4096           | 1024           |
   | Redir-Host Mapping 上限       | 4096           | 1024           |
   | Fake-IP 池上限（每方向）      | 1000           | 512            |
   | 嗅探失败缓存                  | 128            | 128            |
   | 嗅探缓冲（每连接）            | 64 KiB         | 16 KiB         |
   | DNS 在途请求                  | 64             | 16             |
   | 管理 API 并发连接             | 64             | 16             |
   | tokio worker 线程（每进程）   | 默认（CPU 数） | 1              |

5. **生效位置**：daemon 的 `/api/status` 返回解析后的 `profile`；core 的 `Prepare` 用同一档位校验
   快照；DNS 应答缓存容量来自配置（受档位上限约束），Redir-Host Mapping、Fake-IP 池、嗅探失败缓存与缓冲、
   DNS 在途请求、管理 API 并发连接与编译规则上限由档位决定；`hard` 档每个进程一个 tokio worker。本地规则超过档位上限
   报错；订阅规则超过上限时沿用宽松语义，在达到上限后停止编译并产生诊断。
6. **偏好规范**：
   - **硬路由**（128–255 MiB，auto 会选 hard）：保持随包 `config.json` 的 256 连接 / 8 KiB 缓冲 /
     512 DNS 缓存，不要调高；规则保持 ≤1024，避免导入超大规则订阅；管理面只绑定回环；不要为了
     “更快”强行使用 `--profile soft`。升级前保留配置与可用空间。
   - **软路由**（内存充裕，auto 会选 soft）：随包默认仍可直接使用；按实际链路与并发需要提高
     `max_connections`、`tcp_buffer_kib`（高 RTT 链路可从 64 KiB 起评估）、`dns.cache-max-size`
     （4096–16384 量级）和规则数（上限 4096）。磁盘不用于 DNS 缓存落盘，只用于升级暂存/备份等
     事务文件。
   - **两类都保持**：`profile` 是节点本地启动参数，不写入 `config.json`，不进入集群投影或 Raft；
     跨设备复制配置前确认目标档位上限；升级/回滚保持 `profile` 参数不变。
7. **失败示例**：硬路由上配置 `dns.cache-max-size=4096` 会在启动/保存时被拒绝，错误提示包含
   `hard profile ceiling of 512` 与 `lower it or use a profile with a higher ceiling`，而不是悄悄降到 512。这与
   仓库 fail-closed 的配置原则一致。

## 后果

- 同一二进制可覆盖两类设备，硬路由不会因为一份软路由配置而 OOM；代价是跨档位迁移需要改配置或
  显式切换 `profile`。
- `hard` 档只有 1 个 tokio worker，吞吐和并发会低于多核 `soft`；这是内存与 CPU 预算的取舍。
- `auto` 依赖 `/proc/meminfo`，容器或虚拟化环境可能报告宿主机内存；需要确定性时必须显式
  `--profile`。
- 档位不改变升级事务的磁盘占用；硬路由升级仍需预留暂存与备份空间。
