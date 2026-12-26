# Nexo 穿透与配置验收

当前产品只覆盖 TCP、UDP、TCP+UDP、HTTP、HTTPS 内网穿透。验收以服务页、Agent 控制连接、公网域名和证书状态为中心，不依赖额外客户端或虚拟网卡。

## 场景

1. 使用空数据目录启动 Server，确认生成 server.toml，并使用首次日志的随机密码登录管理员。
2. 保存页面提供的 Agent TOML，使用空间共享接入密钥注册并建立控制连接；Server 将 Agent 状态显示为在线。
3. 创建 TCP 服务，确认公网端口分配、启停、改绑和删除都能同步到 Agent。
4. 创建 HTTP/HTTPS 服务，确认最终地址、域名绑定、DNS 凭据配置、一次性主域名及泛域名 A 预览和证书运行日志可见。
5. 重启 Server 或 Agent，确认心跳恢复，Tunnel Desired State 重新下发，旧连接在删除后终止。
6. 在桌面深色、移动浅色和移动横屏检查焦点返回、键盘操作、长地址换行、无横向溢出，以及减少动态/透明度设置。

## 数据目录与全新安装

下一版本仅支持全新安装，直接创建当前数据库结构。不读取代际标记、不探测旧字段、不转换旧数据；当前数据重启直接读取，失败报错并保留文件。

## 端口

管理入口 `8280`、Agent 控制 `9890`、Tunnel 数据 `9891`，TCP 公网端口默认使用 `20000-29999`。控制与数据通道原生使用 mTLS，前置代理必须 TCP 透传；管理入口可使用 HTTPS 反向代理，并限制来源。完整真实流量验收命令见下文。域名的“配置解析”经预览确认后一次性写入主域名和泛域名 A，不自动同步；AAAA 独立配置，传播与公网访问单独验收。

Rustls 使用 AWS-LC。双方支持时，TLS 1.3 优先协商 X25519MLKEM768 混合密钥交换。旧端可协商双方支持的传统密钥交换组，升级时可复用原有 CA、设备证书和节点身份。访客侧 HTTPS 由 Caddy 独立协商。

同一设备到同一入口的 TCP、HTTP 和 HTTPS 穿透默认建立一条 Yamux 数据连接。新 Agent 和新入口通过 mTLS 的 ALPN 协商后，按活跃流数量扩展到最多 4 条，旧端沿用单连接。每条业务流只选一次通道，优先使用较空闲的连接，不拆分单个文件流。入口每分钟检查额外通道，整组空闲时回收；设备身份或控制会话撤销时关闭整组。每组共用 64 个业务名额，每条 Yamux 连接的协议上限仍为 128。并发满时每个监听器最多等待 10 秒。

计量转发每个方向从 64 KiB 开始申请，以控制器往返时间和实际写入速率调整，单次最多 1 MiB，至多提前申请一份。仅按成功写入的字节结算，空闲 250 ms 后归还未用部分。控制器无法确认结算的预留仍会占用额度。

### 弱网与并发下载

在支持非特权用户及网络命名空间的 Linux 上，安装 `iproute2`（含 `tc`、`netem`）和 `util-linux` 后，从仓库根目录运行：

```sh
cargo build --release --locked -p nexo-server -p nexo-agent
unshare -Urn python3 docker/tunnel-netem.py --server-bin target/release/nexo-server --agent-bin target/release/nexo-agent --rtt 60 --loss 0.5
```

脚本把 Server、Agent 和访问端放在三个无默认路由的命名空间中，仅对 Agent 链路的两个方向设置各一半延迟、指定百分比的丢包和 100 Mbps 限速。预热后并发下载 4 个 8 MiB 响应，逐块校验内容，并穿插新建连接的单字节请求。输出有效吞吐、探测样本数、空闲中位延迟及负载下 P50/P95（毫秒）。对照时使用相同环境和参数交替运行多次；网络模拟结果不代表公网保证。

### 可靠流与故障切换

`agent.toml` 中的 `stream_transport` 可选 `auto`（默认）、`tcp`、`quic`。新端通过 TCP mTLS 协商 `nexo-stream-pool-quic-v1`，再经独立 ALPN `nexo-reliable/1` 建立附加连接。两条路径必须属于同一设备和连接组；旧端使用原先协商的 TCP 路径。设备和服务鉴权、流量额度、撤权及 64 个并发名额共用。独立节点使用数据端口的 UDP，内置节点复用 `udp_addr`，与 `nexo-udp/1` 数据报分流。该通道与访客侧 HTTP/3 无关。

- `auto` 在设备有启用的 HTTP、HTTPS 或 TCP 服务时尝试建立可靠流路径。入口在组内占用名额达到 4 且 QUIC RTT 至少 25 ms 时优先用 QUIC，保留 TCP 并发能力。只有 TCP+UDP 组合服务时，需选 `quic` 才主动建立附加路径。
- `tcp` 禁用附加路径；`quic` 允许首流直接选用已就绪的 QUIC。旧 Agent 不要写入该新字段。
- 每次收到探活响应后等待 2 秒再探测，距上次响应超过 4 秒暂停开新流，单次探测等待 6 秒仍未响应则关闭该路径。连接未登记、窗口已满或失效时用 TCP 开新流。探测存在时间差，故障瞬间和已经发出的请求可能失败。传输层不会重放，恢复后只对新连接重新选路。

弱网脚本可追加 `--transport tcp`、`--transport auto`，或 `--transport quic --failover`。最后一种需要 `iptables`，只在新建的 Agent 命名空间阻断本次测试的 UDP，验证阻断期间 TCP 回声及恢复后重新使用 QUIC。`quic_used` 表示入口至少成功开过一条 QUIC 业务流，不是 QUIC 流量占比。混跑旧端时省略参数。

本次本机 WSL Release 对照使用上面的 60 ms RTT、双向各 0.5% 丢包、100 Mbps 和 4 × 8 MiB 负载，交替运行 3 轮。基线为已经启用多路 Yamux 的前两阶段工作区。各列分别取三轮中位数：

| 传输策略 | 有效吞吐 Mbps | 交互 P50 ms | 交互 P95 ms |
| --- | ---: | ---: | ---: |
| 前两阶段 | 17.86 | 61.28 | 166.16 |
| 新版 auto | 27.88 | 64.38 | 87.51 |

新版三轮均有 QUIC 开流记录。另一次优先 QUIC 故障测试的正常下载阶段测得 9.62 Mbps，阻断 UDP 9 秒后 TCP 回声成功，放行后重新登记并使用 QUIC。此单轮只用于验证切换，不作为稳定吞吐基线。新旧端双向混跑及 `tcp` 对照均完成内容校验。独立节点另在 60 ms、无注入丢包下优先 QUIC，三次单流 8 MiB 下载中位数 43.53 Mbps；用户和节点两本账各累计上行 3 字节、下行 25,165,824 字节，未结算均为零。

### 视频、静态资源和压缩

HTTP/HTTPS 穿透入口优先将 GET/HEAD 的 `Range: bytes=...` 送往单独的连接池（上限 16，最多空闲 2 条，15 秒），保留 `If-Range`，不启用动态编码与静态重试。Caddy 关闭回源连接时同步取消另一方向的复制，避免拖动后继续传输旧片段；原始 TCP 仍支持半关闭。`docker/tunnel-smoke.py` 通过真实 Caddy 检查 206、416、取消、连接复用和内容一致性。

隧道冒烟可追加 `--transport quic`，要求在大文件校验前完成可靠流握手，并检查入口确实打开了业务流。`--transport tcp` 可用于同机对照。

追加 `--verify-transport` 可在同一 Agent 进程中依次下发仅 TCP、优先 QUIC，保持回声连接直至采样确认服务 ID、协议和压缩协商，再恢复跟随本机配置。远程设置与采样要求双方协商 `stream_transport_v1`。采样只保存在当前控制会话中，超过 20 秒不再显示；最多返回 128 个入口、512 条流，超限时明确标记截断。展示前重新核对工作空间、设备、服务修订和节点绑定，诊断数据不参与授权或结算。

脚本、样式、SVG 和 webmanifest 的 GET/HEAD 请求共用每服务最多 32 条连接，最多空闲 4 条、20 秒。返回响应头前断开时最多重试两次。仅对匹配类型且标为 `public` 的完整 200 响应协商 Zstandard 或 gzip。普通回源最多空闲 4 条、30 秒。连接复用不缓存响应内容。Agent HTTPS 回源按目标、服务修订、SNI、验证方式和 CA 等完整配置复用 TLS 会话，最多 32 份，每份有效 60 秒。

服务开启隧道压缩时，每条流的两个方向独立判断收益。连续 3 个大块节省不足 5% 后逐渐跳过试压，最多跳过 16 块后重新采样。原始块和压缩块继续使用相同帧格式，按明文计量。

### 节点选择与直连

“回源延迟优先”仅在健康、获授权且节点额度可用的候选中比较。评分越低越好：平滑 RTT 加上抖动（上限 100 ms）、每 16 个连接加 1 分（上限 20）和最近连续公网探测失败每次加 15 分（上限 30）。不把连接数当带宽。样本间隔达到 45 秒重新积累；至少 3 个样本才参与比较。两边都有样本时需驻留 60 秒、改善至少 10 分且至少 20%，并连续 3 个不同采样确认。当前节点不健康时跳过优化等待。主备与 DNS 分流仍按各自策略选择。

IPv6 直连按设备批量读取同一快照，探测完成后重新核对设备、版本、地址和证书。可选的 DNS 回退见 [IPv6 直连配置](https-ipv6-direct.md)。

### P2P 可行性结论

普通浏览器、媒体播放器和任意 TCP 客户端不能统一参与点对点协商。可直接访问的双栈 HTTPS 服务优先使用已有 IPv6 直连；其余入口保留中继。QUIC 在这里优化 Agent 到节点这一段，不会自动绕过中继。若未来支持专用访问端，需另行验证双方身份及短期服务授权、网络可达性、地址隐私、双端撤权、直连计量归属和中继后备。当前没有额外访问端或 P2P 协商服务。

## 本机集成验证

以下命令在仓库根目录执行；需要先安装 Rust、Node.js 和相应测试依赖。真实流量脚本需要可运行的 Server、Agent 与 Caddy 二进制。

### 恢复流程验收

Node 22+ 可直接运行真实 Server/Agent 验收，测试只使用独立目录和本机随机端口：

```sh
node docker/recovery-smoke.mjs --server-bin target/debug/nexo-server --agent-bin target/debug/nexo-agent --report .edge-screenshot/recovery-runtime/report.json
```

Windows 将二进制路径加上 `.exe`。验证账号恢复与旧会话撤销、恢复命令中断重试、设备身份替换和旧连接关闭、私钥丢失后恢复、服务绑定与真实 TCP 转发保留、HTTPS 代理识别、CSRF 和登录限流。测试日志与身份保留在 `.edge-screenshot/recovery-runtime/run-*` 中，只用于本地诊断，不可用作生产身份或公开发布。

### Caddy 与 Tunnel 验收

设置 `NEXO_TEST_CADDY_BIN` 指向 Caddy 二进制后运行：

```bash
cargo test -p nexo-server real_caddy_reuses_wildcards_and_keeps_last_good_config -- --ignored --test-threads=1 --nocapture
```

该测试使用随机回环端口和 `.localhost` 域名，验证真实配置加载、Caddy 内部 CA 签发、有效期读取、HTTPS 握手与失败配置保留；同时验证逐主机证书切换到泛域名、同级及多级服务共用证书、新增同级服务不增加证书。测试不会安装系统根证书，也不会向公网 CA 申请证书；公网 ACME 与 Cloudflare DNS-01 还需使用自己的真实域名和受限凭据验证。

完整转发验收使用 Python 3.10+ 标准库，在独立临时目录运行真实 Server、Agent 和 Caddy：

```bash
cargo build -p nexo-server -p nexo-agent
python3 docker/tunnel-smoke.py \
  --server-bin target/debug/nexo-server \
  --agent-bin target/debug/nexo-agent \
  --caddy-bin /usr/local/bin/caddy
```

Windows 将二进制路径改为 `.exe`。脚本验证 TCP 大文件、并发与半关闭、HTTP/HTTPS、WebSocket、mTLS 拒绝无效身份、目标修改、启停删除、独立数据重连及进程重启恢复。同时验证 TCP 双向字节精确计数、HTTP/HTTPS 分隧道统计、长连接实时更新、内网直连不计入以及重启保留已落库历史。为验证每分钟落库，脚本可能等待一个保存周期。Linux 同时覆盖实际 Unix socket 路径。临时目录保留日志与测试身份用于诊断，不可用于生产；可用 `--report 路径.json` 保存验收结果。

内部证书验收额外需要 Python `cryptography`，使用同样的三个二进制参数运行 `docker/identity-renewal-smoke.py`。它只修改独立临时目录中的测试证书，模拟进入续签时间、磁盘写入失败与恢复，并验证自动重试、证书热更新、身份和长连接保留；不修改系统时间，也不连接公网 CA。

## 多用户与热重载验收

管理页通过“用户管理”分享单次注册链接；账号隔离与启停说明见 [使用指南](usage.md#多用户分享)。本次 Server、Agent 使用全新目录；新版实例的正常重启和备份恢复保留现有身份。

用户管理采用单管理员模式。管理员可修改自己和普通用户的用户名；改名后目标账号的旧会话与恢复码失效，资源身份不变。管理员不可停用、删除或修改角色，邀请只创建普通用户。删除普通用户需输入当前用户名，将删除其整个工作空间并关闭转发；不会卸载远端 Agent 或删除实际应用文件。若提示公网配置和凭据清理正在重试，账号及转发已经撤销，Server 会在 Caddy 恢复后自动回收不再被运行配置及 Applied 文件引用的域名凭据，重启后仍会继续处理。

```sh
python docker/multiuser-smoke.py \
  --server-bin target/debug/nexo-server \
  --agent-bin target/debug/nexo-agent \
  --caddy-bin /usr/local/bin/caddy \
  --report /tmp/nexo-multiuser-report.json
```

该测试启动独立 Server、两个 Agent 和多个浏览器会话，覆盖跨空间拒绝、单次邀请、用户停用后的 TCP/WebSocket 断流与恢复、密码恢复隔离，以及 Caddy 重载时保留既有 WebSocket。测试仅在独立临时数据库中设置 `.localhost` 归属，不提供生产绕过验证的开关。安装 `aioquic` 后还会用内部 CA 校验证书，通过 UDP 实际请求 HTTP/3；未安装时明确跳过该项。此结果不能证明公网 UDP 443 可达。

```sh
NEXO_TEST_CADDY_BIN=/usr/local/bin/caddy cargo test -p nexo-server real_caddy -- --ignored --test-threads=1 --nocapture
```

包含相同 JSON 强制重载文件凭据、两种新版 Token 装配、无效候选配置保留旧 Applied 文件测试，不使用真实 Token、不访问 Cloudflare 或公网 CA。公网 DNS-01 仍需在隔离测试域名和 ACME staging 环境中单独验收；HTTP-01 已移除。

一次性解析使用 `GET /api/v1/public-domains/{id}/dns-records` 预览，`POST` 同路径提交 `{ preview, confirm_takeover }`。预览包含目标 IPv4、服务商、非秘密的凭据版本和两个主机名的记录及拟执行改动；服务端重新核对归属、CSRF、凭据版本、地址和记录，变化返回 409 要求重新预览。原记录及实际操作结果落库，不保存凭据内容；部分成功保留成功项，恢复失败项前比较当前值，避免覆盖外部修改。后台不会重试解析写入。

使用本机服务商模拟测试覆盖三种适配器及重复执行、接管、过期预览、部分失败、恢复和其他记录不受影响；Playwright 覆盖保存凭据、取消、接管确认、冲突与重试，并检查桌面、手机竖屏与横屏。真实写入只使用隔离测试域名，不能把本机通过当作公网传播完成。

## UDP 真实进程验收

```sh
python docker/udp-smoke.py --server-bin target/debug/nexo-server --agent-bin target/debug/nexo-agent --report udp-report.json
```

Windows 二进制加 `.exe`。脚本使用独立临时数据目录和回环端口，不依赖 Caddy；验证 TCP+UDP 同端口、零长度/大数据报、多客户端隔离、1–1024 会话资源用量、UDP 阻断时 TCP 保留、自动恢复和重启。追加 `--idle` 可执行 1/5/15 分钟的真实空闲与恢复验收。真实 RDP 协商与公网丢包体验需在实际环境单独验证。

## 下一版本配置与复制验收

各进程脚本在独立临时目录写入 TOML，通过 `--data-dir` 启动。`NEXO_TEST_CADDY_BIN` 仅为测试指定 Caddy，不是产品启动配置。

```sh
python docker/config-smoke.py --server-bin target/debug/nexo-server --agent-bin target/debug/nexo-agent
python docker/admin-init-smoke.py --server-bin target/debug/nexo-server
node docker/recovery-smoke.mjs --server-bin target/debug/nexo-server --agent-bin target/debug/nexo-agent
cd web
npx playwright test tests/clipboard.spec.ts tests/invitation-copy.spec.ts tests/agent-enrollment.spec.ts --workers=1
```

Clipboard 用例覆盖普通非安全 HTTP、回环安全上下文及本机 HTTPS（固定测试证书，不安装系统信任），从安全读回页面核对完整邀请、密码恢复链接、Agent TOML、Compose、命令和密钥。权限拒绝与手动选择另在移动 WebKit 覆盖；模拟移动浏览器不等同于实机系统剪贴板。

Linux 运行时验收为 `runtime_dir` 提供独占、可写的普通目录即可，检查 Socket 权限、停用/删除/退出清理及清空运行目录后的恢复；tmpfs 不作为验收前提。公网 ACME、DNS-01、真实外网吞吐和手机实机应单独记录，不能以本机通过代替。

本地镜像的默认布局可单独验证；此脚本只创建并删除自己的测试容器，持久化测试目录用于诊断，需运行用户能读取容器生成的 0600 文件：

```sh
docker build -f docker/Dockerfile.server -t nexo-next-local:validation .
docker build -f docker/Dockerfile.agent -t nexo-agent-next-local:validation .
python3 docker/image-config-smoke.py --server-image nexo-next-local:validation --agent-image nexo-agent-next-local:validation
```

检查未额外挂载运行目录时的默认 TOML、网页资源、8280 登录、Caddy、Server 重启以及 Agent 缺少配置时的明确退出。测试仅在回环发布管理端口；正式模板仍保留 host 网络和端口清单。
