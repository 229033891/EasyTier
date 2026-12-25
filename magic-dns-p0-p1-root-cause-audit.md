# MagicDNS / 智能 DNS P0–P1 缺陷复核、根因分析与根治方案

- **审计对象**：本地仓库 `D:\Easytier`
- **远程仓库**：`origin = https://github.com/229033891/EasyTier.git`
- **分支**：本地 `dev`（跟踪 `origin/dev`），HEAD `10d1c6da`（完整历史已补齐，非 shallow）
- **审计日期**：2026-12-25
- **核验方式**：
  1. 逐文件精读 MagicDNS、数据面、系统 DNS 配置、underlay 解析器与 RPC 装配源码；
  2. 下载并核对 `Cargo.lock` 锁定版本 **hickory-resolver / hickory-net / hickory-server / hickory-proto 0.26.3** 的源码（用于精确确认超时 deadline、重试次数、排序和错误回包语义，核验后临时目录已清理）；
  3. 对本机正在运行的 EasyTier（`ET.exe`）网络环境做**只读实测**（未杀进程、未向本机 49813 发送任何写 RPC、未修改网卡配置）；
  4. 核对 Apple 官方 `resolver(5)` 手册（2022-11-23 版）以验证 macOS `/etc/resolver` 行为。
- **约束说明**：本文为独立审计报告，不修改 `docs/current/`（遵循仓库 Current SoT 与未验收行为约束），不执行 `git add/commit`。文中所有代码结论均给出文件与行号，便于逐条复查。
- **第二轮现场闭环增补（2026-12-25 10:18 后追加）**：用户补充本机实测并配合执行“关闭 MagicDNS”实验后，我们取得了 `magic dns resolve timed out` 持续刷日志、因果对照 `nslookup`、关闭后控制台 128ms 解析并连上 config-server 的完整时间线，并确认**关闭 MagicDNS 后内部 hickory 经 `RuntimeDnsIoProvider` 的查询仍 100% 超时**。完整证据与根因修正见文末 **第八章**（其中对 §2.3 末尾当时的推测做了实锤更新）。

---

## 一、结论速览（Executive Summary）

### 1.1 上述发现的 Bug 是真的吗？

**总体回答：绝大多数核心 Bug 是真的，且在本次复核中拿到了比第一轮更硬的代码证据（部分升级成“数学必然”，并在本机现场直接复现了同一条根因链）。**

但本着严谨原则，第二轮逐行回读与依赖源码核验也发现：第一轮报告中有 **8 处表述过重、条件遗漏或局部事实错误**，本文在第 3.3 节逐条做了**公开勘误**，在逐条核验清单中标注了准确触发前提。修正后剩余的结论依然足以支撑“当前 MagicDNS **不符合企业级标准**”的判断。

本次复核后的核验分布：

| 核验等级 | 含义 | 条目数（按主条目计） |
|---|---|---|
| ✅ 已证实（代码铁证，部分本机实测/数学必然） | 触发条件清晰，逻辑链闭环无歧义 | P0-0、P0-1、P0-2、P0-3、P0-4、P0-5、P0-6（部分修正）、P0-7，P1 中大部分子项 |
| 🟡 特定条件下成立（原表述需加前提） | 代码缺陷存在，但只在特定平台/配置/时序下触发 | P1 中的 R5 Split 不恢复、物理 DNS 绑定回退 `Auto`、Linux stub `127.0.0.53` 行为等 |
| ✏️ 原表述有误，已勘误/撤回 | 原第一轮结论中不成立或说反的子断言 | 见 3.3 勘误汇总表（共 8 项） |

### 1.2 为什么不符合企业级标准？

可以用一句话概括：**MagicDNS 把“隧道内的私有 DNS”放在了“宿主机全局网络与自身控制面解析”的关键路径上，但缺乏隔离边界、确定性的超时/失败语义、原子化的系统副作用管理和统一的 Zone 所有权模型。**

具体表现（均有代码或实测证据）：

1. **自举倒置（已在本机真实发生）**：EasyTier 连接 config-server `wss://et.scmec.vip/__et_ws/admin` 前必须解析 `et.scmec.vip`；而 underlay 解析器 `resolver_config()` 收集所有 Up 网卡 DNS 时**没有排除 MagicDNS fake_ip `10.255.255.254`**，导致解析 config-server 域名依赖 MagicDNS 自己；一旦 fake_ip 不应答，本机 config-server 拉取直接 5s 超时失败。
2. **超时与重试预算倒挂（数学必然饿死备上游）**：hickory 池级 deadline 2s + `num_concurrent_reqs=1` + `UserProvidedOrder` + `attempts=2`（额外重试 2 次，共 3 趟且每趟从第 1 个服务器重排）+ 外层硬超时（数据面 3s / underlay 5s）叠加。当首上游 UDP **静默丢包（黑洞）**时，第 1 趟 0–2s 只问上游 1，第 2 趟 2–4s 又从上游 1 问起，外层超时随即取消——**备上游在整个预算窗口内收到 0 个数据包**。
3. **黑洞超时路径静默丢包而非 SERVFAIL**：外层 3s 超时取消查询后返回 `None`，异步 worker 只递增计数不回注任何 DNS 响应，OS 只能干等自身解析器超时；inline 降级模式甚至把发往 fake_ip 的原包 `Pass` 进 overlay 继续黑洞。
4. **跨平台“伪 Split DNS”与系统残留**：Windows 直接覆盖网卡注册表 DNS 且无 NRPT（本机实测 `Get-DnsClientNrptRule` 为空、`et` 网卡 DNS 残留 `10.255.255.254`）；macOS 只为 TLD 写 `/etc/resolver`；Linux 写全局 resolved drop-in。`Drop` 只 `println!`，启动中途失败或清理被 5s 超时 `abort` 打断都会留下路由/系统配置残留。
5. **生命周期与身份标识错误**：`set_hook` 在 `serve()` 之后调用导致断连清理钩子永远不生效（而单测直接调 `on_client_disconnected` 掩盖了装配顺序问题）；客户端 key 使用含临时源端口的 `remote_addr.to_string()`，即使修好钩子，客户端重连换端口后旧记录依然成为永久孤儿。
6. **本机安全边界缺失**：固定监听 `127.0.0.1:49813` 的 RPC 无令牌鉴权，可被任意本机进程（包括低权限进程）调用 `update_dns_record` 写入任意 `zone`（如 `"."`、`"com"`）覆盖根 forwarder 或公共顶级域；本机进程也可仅通过抢先占用 TCP 49813 端口就让 MagicDNS 启动失败。
7. **记录所有权靠多账本手工打补丁**：`route_store`、`static_hosts`、`applied_static_zones`、`applied_split_zones` 多套状态靠 upsert/remove/forget 顺序维持一致，`retain_zones` 按名称语法而非有效记录占位，通配符 `*.` 未剥离导致 Split 静默失效，缺后端统一配置校验且启动/热更对全非法上游的处理方向相反。

---

## 二、本机现场实证（`et.scmec.vip` config-server 连接失败）

### 2.1 报错原文

```text
config-server connection failed for all dial candidates: wss://et.scmec.vip/__et_ws/admin: contextual hickory lookup_ip timed out after 5s, host: et.scmec.vip
```

### 2.2 只读实测结果（审计时本机状态）

| 检查项 | 实测结果 | 结论 |
|---|---|---|
| 公网解析 `et.scmec.vip`（阿里 DoH） | 正常返回 A `43.154.13.211`（TTL 600）及 AAAA `240d:c000:f000:9500:e78:fb90:32c6:0` | 域名公网解析完全正常，不是目标服务 DNS 故障 |
| 本机各网卡 DNS 配置 | `et` 网卡（ifIndex 47，接口 metric 5）：NameServer = `10.255.255.254`；`以太网`（metric 25）：`192.168.10.201`；`WLAN`：`192.168.10.201, 119.29.29.29` | MagicDNS 已将 `et` 网卡 DNS 覆盖为 fake_ip |
| 本机路由与 NRPT | 存在 `10.255.255.254/32` 路由（NextHop 0.0.0.0，ifIndex 47，RouteMetric 4）；`Get-DnsClientNrptRule` **为空** | 证实 Windows 使用全局/接口 DNS 覆盖而非 NRPT 分流 |
| `Resolve-DnsName` 指定不同服务器 | `10.255.255.254` 耗时 7310ms 返回 0 条；`192.168.10.201` 47ms 返回 `43.154.13.211`；`223.5.5.5` 36ms；`119.29.29.29` 21ms | 物理/公网 DNS 极快，fake_ip 异常缓慢且无结果 |
| 原生 UDP 包直测 `10.255.255.254:53` | 查询 `et.scmec.vip` 6 秒无任何字节回包；查询 `qq.com` 也 6 秒无任何回包 | fake_ip 对 DNS 查询**静默丢包（黑洞）**，不是回 NXDOMAIN/SERVFAIL |
| 本机 MagicDNS 进程状态 | `ET.exe`（PID 24996）在运行，监听 `127.0.0.1:49813` 且存在 loopback 已建立连接 | MagicDNS RPC 端口活着，但数据面 DNS 应答链路已失效（假死/半死） |
| TCP 直连 config-server IP | `43.154.13.211:443` 从物理网卡 `以太网`（源 `192.168.11.124`）5 秒内连接成功，默认网关 `192.168.11.1`（不走 TUN） | **只要 DNS 能解析出 IP，config-server 就能连通** |

### 2.3 与本机故障严丝合缝的代码链

1. 报错字符串出自 `easytier/src/common/dns.rs:828-830`（外层硬超时 `HICKORY_LOOKUP_TIMEOUT = 5s`，`dns.rs:77`）。
2. config-server 域名解析走 `RuntimeDnsResolver::resolve`（`common/dns.rs:918-925`）→ `resolve_process_ips`（`:837-849`）。因 TUN exclude 已注册，`prefer_physical_bound_dns()` 为 true，进入 `resolve_contextual_with_hickory`（`:819-834`）→ `contextual_resolver`（`:809-815`）→ **`resolver_config()`（`:498-507`）**。
3. `resolver_config()` 调用 `read_system_dns_conf()`（Windows 上 hickory `system_conf/windows.rs:24-28` 枚举所有 `OperStatus == Up` 网卡的 `dns_servers()`，**不过滤虚拟网卡、不排除 `10.255.255.254`、不按接口 metric 排序**），再把兜底 DNS（`get_default_resolver_config()`，默认 UDP `119.29.29.29`/`223.5.5.5`，`common/dns.rs:306-314`）追加到列表尾部。
4. 于是 `10.255.255.254` 进入 underlay/config-server 解析的上游列表。同时 `apply_bounded_resolver_budget`（`common/dns.rs:471-477`）设置了与 MagicDNS 转发器**完全相同**的参数：
   - `num_concurrent_reqs = 1`（串行）
   - `timeout = 2s`（hickory 0.26.3 中为单趟 pool 总 deadline + 单次 UDP 交换超时）
   - `attempts = 2`（额外重试 2 次 = 共 3 趟）
   - `server_ordering_strategy = UserProvidedOrder`（严格按列表顺序，每趟从头开始）
   - 外加 `ip_strategy = Ipv4AndIpv6`（`:504`，并发发 A 与 AAAA 两路独立查询）。
5. 时间轴（当 `10.255.255.254` 位于池顺序前列且静默丢包时）：
   - **t = 0.0–2.0s**：第 1 趟 pool 调用，只向排在前面的死上游（fake_ip）发查询，2s 内零应答，`name_server_pool.rs:323` 检查到 deadline 到期直接返回 `Timeout`。
   - **t = 2.0–4.0s**：`RetryDnsHandle` 触发第 1 次重试（第 2 趟 pool），重新从 `self.servers` 索引 0 开始，**再次只问 fake_ip 2 秒**。
   - **t = 4.0–5.0s**：第 3 趟又从 fake_ip 开始，到 **t = 5.0s** 被外层 `HICKORY_LOOKUP_TIMEOUT` 取消，报出 `contextual hickory lookup_ip timed out after 5s`。
   - 如果 fake_ip 在列表首位，排在后面的健康物理 DNS（`192.168.10.201`）与兜底公网 DNS 在这 5 秒内**收到的查询包数量为 0**——尽管它们实测 20–47ms 就能正确解析 `et.scmec.vip`。

**现场与本代码审计的互相印证**：
- 本机故障完美演示了“**R1 自举污染**（underlay 解析包含 fake_ip）”与“**R2 超时预算饥饿**（池 deadline + 额外 attempts + 串行顺序重置）”两条根因叠加的效果。
- 本机 fake_ip 查询零回包也演示了 **P0-3 静默丢包**（或进程内数据面处理异常导致查询黑洞）对宿主机的破坏力：只要网卡 DNS 指向 fake_ip，全机解析都可能受牵连。
- ~~需要客观说明：为什么本次 `ET.exe`（PID 24996）的 fake_ip 对所有查询都无回包……具体卡死位置需进程内日志/转储确认~~ **【已由第二轮日志实锤更新，详见第八章】**：fake_ip 并非 NIC filter 未接管或 worker 阻塞，而是查询确实进入 `resolve_query_inner` 后，根转发器 hickory 查询持续超过 3s 触发 `magic dns resolve timed out timeout=3s` 并返回 `None`（`server_instance.rs:773-780`），worker 在 `Ok(None)` 分支直接丢弃（`easytier-core/src/gateway/magic_dns/packet.rs:271-274`）。进一步发现，根转发器即使排除了 fake_ip（仅剩健康的 `192.168.10.201`）仍然超时，根因指向其使用的自定义 socket 通道 `RuntimeDnsIoProvider` 在本机持续收不到上游回包（详见 8.4 与 8.5 节）。而 underlay 解析器把 fake_ip 纳入上游列表仍是独立的确定性缺陷。

---

## 三、P0 / P1 逐条真实性核验（含勘误）

> 核验标记：✅ 完全属实（代码铁证）｜🟡 属实但需限定条件｜✏️ 原表述有误，本文已修正

### 3.1 P0 级缺陷核验

#### 【P0-0】Underlay / config-server 解析器未排除 fake_ip，导致自举污染与解析饥饿 —— ✅ 已证实（本机故障直接复现）

- **代码位置**：
  - `easytier/src/common/dns.rs:498-507`（`resolver_config` 合并系统 DNS 与默认兜底，无 fake_ip 过滤）
  - `easytier/src/common/dns.rs:809-815`（`contextual_resolver` 使用上述 config）
  - `easytier/src/common/dns.rs:837-849, 918-925`（TUN exclude 注册后 config-server/进程解析强制走 contextual hickory）
  - `easytier/src/common/dns.rs:471-477, 77`（预算参数与 5s 外层超时）
- **结论**：100% 代码证实 + 本机现场实测复现。比单纯“MagicDNS 内部故障”更严重：它让 EasyTier 自身控制面（拉配置/连接服务器）的可用性反向依赖了数据面 MagicDNS 的健康状态，违反分层隔离原则。

#### 【P0-1】`set_hook` 在 `serve()` 之后调用导致断连清理钩子永不执行；且客户端 key 含临时端口 —— ✅ 已证实（比原结论更严重）

- **代码证据**：
  1. `server_instance.rs:875-877` 调用 `StandAloneServer::serve()`；`easytier-core/src/rpc/standalone.rs:178` 在 `serve_with_bound_listener` 内执行 `let hook = self.hook.take().unwrap_or_else(|| Arc::new(DefaultHook));`，将 `DefaultHook` 固化传给后台 `run_bound_listener`（`:203-209`）及 `serve_loop`（`:139`）。
  2. 每个客户端连接断开时，`standalone.rs:119` 调用的是上面固化下来的 `hook.on_client_disconnected(tunnel_info)`，**不是** `MagicDnsServerInstanceData`。
  3. `server_instance.rs:948` 才执行 `rpc_server.set_hook(data.clone())`——此时 `self.hook` 被写入 `StandAloneServer` 字段，但已经没有任何代码会再读取它。
  4. 因此 `server_instance.rs:805` 实现的 `on_client_disconnected`（清理路由与 static hosts）在生产运行中**永远不会被触发**。全仓搜索其调用点，除 `standalone.rs:30` 默认 trait 实现外，只有 `tests.rs:789` 的单测**直接手动调用**它——这正是测试绿灯掩盖装配 Bug 的典型样本。
- **加重发现（客户端身份键设计错误）**：即便修复了 `set_hook` 顺序，断连清理依然不可靠：
  - `server_instance.rs:596, 615, 635` 使用 `remote_addr: url::Url` 的 `.to_string()`（即对端 `SocketAddr`，**含临时 TCP 源端口**）作为 `client` key。
  - 客户端每次重连都会由 OS 分配新的临时源端口，产生新 key；即使旧连接触发了 `on_client_disconnected`，如果新旧连接交错（旧连接超时晚于新连接建立），旧 key 的数据与新 key 也无法正确归并；一旦旧连接因半开/网络切换残留，`remove_client` 匹配的字符串 key 也匹配不到新连接。若旧连接未正常触发 close 回调（如进程卡死），旧端口 key 永久残留。

#### 【P0-2】本机 49813 RPC 无鉴权可写任意 zone；端口可被抢先占用阻断启动 —— ✅ 已证实（静态链路闭环）

- **代码证据**：
  1. 监听地址为固定 `MAGIC_DNS_INSTANCE_SOCKET_ADDR`（`127.0.0.1:49813`），使用裸 TCP `StandAloneServer`（`server_instance.rs:875-876`），`BidirectRpcManager::new()`（`standalone.rs:115`）未附加任何 token/TLS/进程身份认证。
  2. `update_dns_record`（`server_instance.rs:585-640`）仅检查 `ctrl.get_tunnel_info()` 与 `remote_addr` 非空（`:588-593`）。纯 TCP loopback 连接也会注入 tunnel info：hickory/rpc 层测试 `standalone.rs:488-493` 明确断言裸 TCP 连接的 `controller.get_tunnel_info()` 为 `Some` 且 `tunnel_type == "tcp"`。
  3. `:604-624` 对 `input.zone` **无任何白名单或根区保护**：非空 `zone` 直接传给 `route_store.replace_client_routes`（`records.rs:129-152` 原样作 map key），随后 `self.update().await` → `update_dns_records(routes, &zone)` → `self.dns_server.upsert(LowerName::from_str(zone), authority)`（`server_instance.rs:136-141`）直接覆盖 Catalog。
     - 传 `zone = "."` + 非空 `routes`：`LowerName(".")` 即根区，覆盖根 forwarder（`upsert` 替换 `.`）。
     - 传 `zone = "com"`：建立 `com.` Primary 权威区，接管所有 `.com` 域名查询。
     - 传 `zone = "et.net"`（或空 `zone` 且 `static_hosts` 非空时走 `wants_static`，`:598-599`）：写入攻击者指定的 `static_hosts`（`set_static_hosts_for_client` 同样无调用方身份校验）。
  4. **端口抢注 DoS**：`rpc_server.serve().await?`（`server_instance.rs:877`）内部同步执行 `listener.listen().await`（`standalone.rs:181`）。任何本机低权限进程在 EasyTier MagicDNS 启动前先 `bind 127.0.0.1:49813`（无需讲 RPC 协议，只要占住端口），`listen` 即失败，`new()` 在 `:877` 直接返回 `Err`，MagicDNS 无法启动；外层重试循环会持续撞同一端口。
- **核验边界说明**：本条通过源码与仓库自带单测证据链 100% 证实，**未**向本机正在运行的 `ET.exe`（PID 24996）实际发送写 RPC 包（避免破坏当前环境）。

#### 【P0-3】上游 failover 超时预算倒挂（备上游被饿死）+ 黑洞超时路径静默丢包 —— ✅ 已证实（数学必然，精度较第一轮进一步修正）

**（A）预算倒挂：首上游 UDP 黑洞时，备上游收到 0 个包（确定性，非概率性）**

`ordered_failover_opts()`（`easytier/src/instance/dns_server/server.rs:142-149`）配置：
- `server_ordering_strategy = UserProvidedOrder`
- `num_concurrent_reqs = 1`
- `timeout = 2s`
- `attempts = 2`

核对 hickory **0.26.3** 源码得到四个关键事实：

1. **`opts.timeout` 是“整趟 pool 调用的总 deadline”，不是每个上游独享 2s**：
   - `hickory-resolver/src/name_server_pool.rs:313` `let deadline = Instant::now() + self.cx.options.timeout;`
   - 每次循环顶部 `:323` `if Instant::now() >= deadline { return Err(NetError::Timeout); }` 一旦到期立即返回，不再尝试后续服务器。
2. **单个静默丢包的 UDP 上游会耗尽这 2s**：
   - `hickory-resolver/src/connection_provider.rs:84-94` 用 `opts.timeout`（2s）作为 `UdpClientStream` 的 `.with_timeout(Some(timeout))`。
   - `hickory-net/src/udp/udp_client_stream.rs:90-92` 用 `Timer::timeout(self.timeout, retry(...))` 包裹整个接收过程；`retry` 函数（`:456-485`）只在约 `retry_interval`（默认 floor 333ms）间隔补发，共发满 `max_tasks`（默认 3）个任务后**仍挂起等待响应，直到外层 `self.timeout`（2s）触发**才返回 `NetError::Timeout`。
   - 因此当上游 1 静默丢包时，`server.send` 在 **t≈2.0s** 才报错；此时 pool 回到循环顶部 `:323` 判断 `now >= deadline` 成立，**直接结束本趟 pool 调用**，排在后面的上游（包括同一 IP 的 TCP 条目）完全没被轮到。
   - 附带发现：`parse_upstream_nameserver`（`server.rs:124-139`）对不带协议前缀的 `"1.1.1.1"` 会生成 **两个独立的 `NameServerConfig`**（一个 UDP、一个 TCP），而不是把 UDP/TCP 放进同一个 `NameServerConfig` 的 `connections` 列表。这导致同一 IP 的 TCP 被当成“下一个独立服务器”排在池尾，进一步被 2s pool deadline 屏蔽（`opts.try_tcp_on_error` 默认 false，`config.rs:670`）。
3. **`attempts = 2` 不是“总共试 2 次”，而是“失败后额外重发 2 次”（共 3 趟 pool）**：
   - `hickory-resolver/src/resolver.rs:542` `RetryDnsHandle::new(pool, context.options.attempts)`。
   - `hickory-net/src/xfer/retry_dns_handle.rs:56-60` `remaining_attempts: self.attempts`（=2）；`:85-99` 每次收到可重试错误（`Timeout` 不在 `:91-93` 免重试列表中）将 `remaining_attempts` 减 1 并 `self.handle.send(request)` 发起**全新的 pool 调用**。初始 1 趟 + 2 次重试 = **最多 3 趟**。
   - 每一趟新 pool 调用在 `name_server_pool.rs:277` 重新 `self.servers.clone()`，且 `UserProvidedOrder` 分支（`:285`）**不做任何轮转/重排**（`RoundRobin` 轮转还要求 `num_concurrent_reqs > 1`，`:287-292`，本配置下也不生效）。
4. **外层超时比内层潜在总预算短得多，且每次重试都从死上游 #1 重头开始**：
   - 数据面路径外层超时：`MAGIC_DNS_RESOLVE_TIMEOUT = 3s`（`server_instance.rs:73, 773`）。其上方注释（`:70-72`）甚至写道 *"leaves room for the upstream's own budget (2s per attempt, 2 attempts)"*——按这个注释自己的算术 `2s × 2 = 4s > 3s` 就已经装不下，更遑论真实的 `3 趟 × 2s = 6s`。这条注释本身就是理解错误的直接证据。
   - underlay 路径外层超时：`HICKORY_LOOKUP_TIMEOUT = 5s`（`common/dns.rs:77, 825`）。

**确定性时间轴（首上游为静默丢包的 UDP 黑洞）：**

| 时间窗口 | 内部行为 | 备上游收到包数 |
|---|---|---|
| 0.0s – 2.0s | 第 1 趟 pool：只问上游 #1 UDP；2s 超时触发 pool deadline 返回 | **0** |
| 2.0s – 4.0s | `RetryDnsHandle` 第 1 次重试（第 2 趟 pool）：重新从索引 0 开始，**只问上游 #1 UDP** | **0** |
| 2.0s – 3.0s（数据面外层 3s 到点）/ 至 5.0s（underlay 外层 5s 到点） | 外层 `tokio::time::timeout` 取消整个 `resolve` / `lookup_ip` future | **0** |

- **成立前提**：首上游 UDP **静默丢包**（不回包也不回 ICMP 拒绝）且排在上游列表首位。若上游主动返回 ICMP Port Unreachable 或立即 RST，`server.send` 会在毫秒级返回 `Io`/`NoConnections` 错误，pool 迅速跳到下一服务器，此时备上游**能**被正常轮到。这精确解释了为什么平时测试不容易发现，而一遇到“线路黑洞/防火墙静默丢包/fake_ip 无响应”就全军覆没。

**（B）失败语义：超时/取消路径静默丢包（✅ 属实），但并非所有上游错误都不回 SERVFAIL（🟡 精确边界）**

- **外层超时取消时（最常见于黑洞）——100% 静默丢包**：
  - `server_instance.rs:767-781`：`tokio::time::timeout(MAGIC_DNS_RESOLVE_TIMEOUT, resolve).await` 一旦超时返回 `Err(_)`，`resolve`（即 `snapshot.handle_request`）被直接 drop，响应对象尚未写入；函数返回 `None`。
  - 数据面异步 worker 接收端 `packet.rs:266-281`：收到 `Ok(None)` 或 `Err(_)`（超时）只递增指标计数然后 `return`，**不向客户端注入任何 DNS 响应报文**（没有 SERVFAIL）。
  - inline 降级路径（环境变量 `EASYTIER_MAGIC_DNS_DATAPLANE_INLINE=1` 开启，`packet.rs:104-105, 363`）：在 `None` / 超时分支（`packet.rs:434-445`）返回 `NicFilterOutcome::Pass`——把原始发往 fake_ip 的查询包放行进 overlay 隧道，而 fake_ip 只在本地终结，对端无法应答，同样等于静默黑洞。
  - 即便 Catalog 有局部 upsert，**若外层 `Arc` 强引用计数未归零**（`server_instance.rs:784` 的 `Arc::into_inner(response)?` 在 refcount > 1 时返回 `None`），也会静默走 `None` 丢包分支。
- **勘误收敛点**：如果上游在预算内返回了 DNS 层错误响应（如 NXDOMAIN/SERVFAIL）或 hickory lookup 在 3s 内以错误结束，`handle_request` 内部由 hickory-server 的 `Catalog` 走 `send_error_response(..., ResponseCode::ServFail, ...)`（`hickory-server-0.26.3/src/zone_handler/catalog.rs:380-386`）**会**生成 SERVFAIL 并经 `ResponseWrapper` 写回。因此准确结论是：**超时（最常见）与 `handle_request` 未成功写出响应的路径静默丢包；非超时类的快速 DNS 错误通常能回 SERVFAIL。**

#### 【P0-4】数据面容量、协议覆盖、报文尺寸与 TTL 缺陷 —— ✅ 大部分属实（含 1 处 TTL 范围勘误）

| 子项 | 代码证据 | 核验结论 |
|---|---|---|
| 并发 worker 与队列过小，满时丢包 | `packet.rs:97-100`：`ABSORB_QUEUE_CAP = 256`、`ABSORB_WORKERS = 2`；`packet.rs:393-405`：`try_send` 返回 `Full` 时打日志 `"magic dns absorb queue full; dropping query"` 并返回 `NicFilterOutcome::Absorb`（吸收掉原包但不处理），`Closed` 分支同样返回 `Absorb` | ✅ 属实。队列满或 worker 通道关闭时，客户端既收不到应答也收不到拒绝，只能干等超时。2 个 worker 在上游 RTT 500ms 时理论吞吐上限仅约 4 QPS，极易被突发查询打满。 |
| 只接管非分片 IPv4 UDP/53，TCP/53、IPv6、分片包全 Pass | `packet.rs:481-536`：`classify_magic_dns_packet` 要求 `peer_manager_header` 存在（`:482`）、IPv4 且目的 IP == fake_ip（`:488-490`）；`frag_offset != 0 \|\| more_frags()` 直接 `Pass`（`:498-501`）；仅 `IpProtocol::Udp` 且 `dst_port == 53` 进入 `UdpDns`（`:508-535`）；ICMP 回 EchoReply（`:536`）；其余协议走默认 Pass | ✅ 属实。当 DNS 响应超过客户端 EDNS 尺寸触发 IP 分片，或客户端按标准回退 TCP/53（收到 TC=1 后必须走 TCP，RFC 7766）时，流量被 Pass 进 overlay，而对端并没有 fake_ip 监听，直接黑洞。IPv6 查询也不支持。 |
| 非 EDNS `max_size` 用 4096 而非 512 | `server.rs:3, 398` 导入并使用 `hickory_net::udp::MAX_RECEIVE_BUFFER_SIZE`；hickory-net 0.26.3 `udp/mod.rs:28-30` 定义 `pub const MAX_RECEIVE_BUFFER_SIZE: usize = 4_096` | ✅ 属实。RFC 1035 §4.2.1 规定非 EDNS UDP 报文上限为 512 字节（RFC 6891 只放宽 EDNS 报文）。对未声明 EDNS 的客户端返回最大 4096 的 UDP 包会导致客户端缓冲截断/解析异常或链路丢包；EDNS 侧亦未做 1232 安全上限封顶（`server.rs` 接收缓冲固定 4096，未限制超大 UDP 响应）。 |
| 路由 TTL 写死 1s，SOA minimum 写死 86400 | `server_instance.rs:111` 路由记录 TTL `Duration::from_secs(1)`；`:127-130` 与 `:486` SOA `minimum` 为 `86400` | ✅ 属实（**修正范围**：`toml.rs:26` `DEFAULT_DNS_HOSTS_TTL_SECS = 300`，静态 hosts 记录 TTL 取 `ttl_secs.unwrap_or(300)`，见 `server_instance.rs:441-445`，并非所有记录都是 1s）。路由 TTL=1s 迫使客户端每秒重新查询，而服务端本身无缓存，每次都要承受上游 RTT 与上述超时风险；SOA minimum 86400s 与短 TTL 不一致。 |
| 指标仅测试可见 | 指标快照导出函数受 `#[cfg(test)]` 门控 | ✅ 属实。属于**运维可观测性缺陷/企业级不达标项**，非协议逻辑 Bug，建议归入工程治理项而非单独 P0 安全/功能 Bug。 |

#### 【P0-5】三平台 OS 接线与 Split DNS 错位 —— ✅ 核心属实（macOS `search` 键表述已勘误）

- **Windows（✅ 代码 + 本机实测双重证实）**：
  - `system_config/windows.rs` 直接改 TUN 网卡注册表 `NameServer` 与 `SearchList`；全代码库无 NRPT 策略写入。本机实测 `Get-DnsClientNrptRule` 为空、`et` 网卡 NameServer 为 `10.255.255.254` 且 `SearchList` 被改——证实不是纯 Split DNS，而是把整块网卡 DNS 指向 MagicDNS。
  - 后果：`forwarders.domains` 或 `dns_config.hosts` 中的**非 `et.net` 域名**是否被查询发到 fake_ip 完全依赖 Windows 网卡 metric、SearchList 拼接（`ndots`/后缀尝试）以及物理网卡 DNS 谁先应答。本机 `et` 接口 metric 5 优于物理网卡 25，导致**所有默认查询（包括公网 `et.scmec.vip`）都被优先塞给 fake_ip**，直接放大了 fake_ip 故障的爆炸半径。
  - `close()` 只删除写入的注册表 NameServer/SearchList，**不备份也不恢复原 DHCP/静态 DNS 值**；`set_dns` 成功后 Windows / macOS(not macos-ne) 无条件 `set_magic_dns_os_wired(true)`（`server_instance.rs:185-189`）——用“API 写入没报错”冒充“解析分流真实生效”，本机 fake_ip 已不应答但 wired 状态仍可为 true。此外直接写注册表绕过了官方 `SetInterfaceDnsSettings` 等接口，Dnscache 刷新时机存在平台差异（原表述“一定不刷新”收敛为“缺乏官方 API 保证的确定性刷新”）。
- **macOS（✅ 非 TLD 不分流属实；✏️ “不支持 `search` 键”已修正）**：
  - `system_config/darwin.rs` 只为 `match_domains`（传入的是 TLD `tld_dns_zone_clone`）写 `/etc/resolver/<domain>`，非 TLD 的 `forwarders.domains` 和非 TLD `hosts` 域名**不会生成 `/etc/resolver` 条目**，因此 Super DNS resolver 不会把它们的查询路由给 MagicDNS。
  - 关于 `search.easytier`：经核对 Apple 官方 `resolver(5)`（[man 页](https://keith.github.io/xcode-man-pages/resolver.5.html)），`/etc/resolver/*` 文件与 `resolv.conf` 使用同一格式关键字集，`search` 是**合法关键字**（供 Super resolver 使用）。因此撤回第一轮“`search` 是不支持的键”的说法。**但原问题仍然成立**：文件名 `search.easytier` 按手册会被用作客户端域名（`domain` 段：无 `domain` 指令时以文件名为域），且文件内容只有 `search <zone>` 没有 `nameserver`（`nameserver` 段：缺省使用本机 DNS 服务器）——这会注册出一个名为 `search.easytier` 且指向本机解析器的冗余/无效 resolver 客户端，而不能替代把 `et.net` 正确配置到主搜索域。
- **Linux（✅ 属实）**：
  - `system_config/linux.rs` 写全局 drop-in `DNS=<fake_ip>` 与 `Domains=~<zone>`（而非绑定到 TUN link 的 per-link `DNS=`/`Domains=~`）。这会把 fake_ip 塞进 **systemd-resolved 的全局 DNS 服务器列表**，所有未命中特定 `Domains` 路由域的全局查询也会尝试 fake_ip；一旦 fake_ip 异常，影响面外溢到非 VPN 域。
  - 写入后执行 `daemon-reload` / `restart` 等步骤失败时，`new()` 在 `server_instance.rs:991` 因 `??` 直接返回 `Err`，但已写入的文件与已添加的 `/32` 路由**没有回滚**；非 `et.net` 的 Split `domains` 也未写入 `Domains=~`（`do_system_config` 传入的 `match_domains` 只有 TLD，见 `server_instance.rs:176-194`），故非 TLD 分流域在 OS 层也未被引导到 MagicDNS（Windows 同理）。

#### 【P0-6】固定端口单例与多实例/全局状态冲突 —— 🟡 部分属实（原“共享 Catalog 互相覆盖”子断言勘误撤回）

- **✏️ 勘误撤回**：第一轮称“非首实例的 `upstream_dns`/`forwarders` 被忽略，而 `dns_config.hosts` 推进共享 Catalog 互相覆盖”。经复核 `server_instance.rs:875-877` 与 `standalone.rs:181`：每个实例 `new()` 都独立 `StandAloneServer::new(tcp_listener)` 并 `.serve().await?` **同步绑定** `127.0.0.1:49813`；端口被占时第二实例直接在 `:877` 返回 `Err`，**不会共享同一 Catalog**。原该子断言与代码不符，予以撤回。
- **✅ 修正后仍然成立的确定问题**：
  1. **固定端口硬编码 + 无冲突隔离**：任何同机第二个 MagicDNS 实例、残留僵尸实例或恶意进程占用 49813，都会让当前实例 MagicDNS 启动失败（见 P0-2 端口抢注 DoS）。
  2. **进程全局静态标志被无条件清除**：`MAGIC_DNS_OS_WIRED` 是进程级 `AtomicU8`（`easytier-core/src/gateway/magic_dns/os_wired.rs:13-23`），记录的是全局唯一值而非按接口/实例区分；任一实例执行 `clean_env` 时，在 `server_instance.rs:1024` **无条件**调用 `clear_magic_dns_os_wired()`（不受本实例 `system_config` 是否为 None 或是否写入成功影响），会把其他仍存活实例建立的 wired 状态清成 `None`。
  3. **OS 网络设置天然单机互斥，多实例无所有权仲裁**：Windows 网卡注册表、`/etc/resolver`、Linux resolved 配置都是机器/网卡级共享状态。多个实例先后调用 `do_system_config` / `clean_env`（`:176-194, 1011`）时，后写覆盖先写、先关清理后关配置，代码中没有引用计数或单一 Owner 协调。

#### 【P0-7】`tld_dns_zone` 零后端校验与原始/规范化字符串混用 —— ✅ 核心属实（`"."` 表现分平台，已精确化）

- **代码证据**：
  - CLI/配置层直接赋值：`core.rs:1445-1446` `f.tld_dns_zone = tld_dns_zone.clone()`；`api_input.rs:911`、`config_patch.rs:126` 直接 `set_dns_config`；无统一 `validate_dns_config`。
  - `server_instance.rs:930-931` 同时保存原始字符串 `tld_dns_zone_clone = flags.tld_dns_zone.clone()` 和规范化字符串 `magic_tld_zone = normalize_host_zone(&tld_dns_zone_clone)`，但后续两条关键路径**用的是原始字符串**：
    - `:950` `data.update_dns_records(empty, &tld_dns_zone_clone)`：内部用 `LowerName::from_str(zone)` 和 `.name(format!("{}.{}", hostname, zone))` upsert 进 Catalog（`:109, 136`）。因此 `tld_dns_zone = "com"` 会建 `com.` 权威区吞掉所有 `.com` 域名；`tld_dns_zone = "."` 会 upsert 根 `.` 覆盖根 forwarder。
    - `:989` `do_system_config(&tld_dns_zone_clone)`：传给 OS 的 search/match domain 也是未规范化字符串。
  - **✏️ 对 `"."` 的精确化勘误**：
    - 在 **Linux**：`build_drop_in` 校验 match domain 时会把根/空域判为 `missing MagicDNS match domain` 返回 `Err`，导致 `spawn_blocking` 结果在 `:991` 经 `??` 使 `new()` **启动失败**（不会长期稳定运行全网 NXDOMAIN，但 `:925` 已加的 `/32` 路由不会被回滚）。
    - 在 **Windows / macOS**：OS `set_dns` 对这类字符串不做同样的严格拒绝，实例可继续启动，此时 Catalog 根区已被 `.` 权威区替换，风险真实存在。
    - `"com"`（或任意非单标签公共后缀如 `"co.uk"`、内网冲突后缀）在所有平台上都会建立对应的 TLD/顶级后缀权威区，确定属实。
  - **新确认的字符串键不一致隐患**：`retain_zones` 使用 `BTreeSet<String>` 比较（`server_instance.rs:258-278`），`route_store` 的 key 是 RPC 客户端传来的原始 `zone` 字符串（`server_instance.rs:595, 613-615` 未归一化）。若远端自定义 `tld_dns_zone = "corp.local"`（无尾点）而本机 `normalize_forward_zone` 产出 `"corp.local."`（带尾点，`server.rs:240`），`retain_zones.contains(&zone)`（`server.rs:478`）字符串精确匹配失败，R3 保护被绕过。默认 `DEFAULT_ET_DNS_ZONE = "et.net."`（`toml.rs:24`）自带尾点所以默认场景不触发，属于自定义配置下的潜在陷阱。

### 3.2 P1 级缺陷核验

| 编号 | 原报告问题 | 复核结论 | 精确代码证据与触发前提 |
|---|---|---|---|
| P1-① | 启动先加 `/32` 路由后续失败不回滚；`Drop` 形同虚设；Linux/macOS 路由非幂等叠加 500ms 重试死循环 | ✅ 核心属实（1 处勘误见右） | 路由添加在 `server_instance.rs:914-926`（cost Win 4）；其后 `update_dns_records`（`:952`）、`apply_static_hosts`（`:957`）、`do_system_config`（`:991`）任一处 `?` 失败直接返回 `Err`，均无路由回滚。`Drop`（`:1030-1034`）只有 `println!`。外层 `MagicDnsRuntime::stop()`（`runtime_host/magic_dns.rs:98-105`）等待 5s 超时后直接 `task.abort()`，若正在执行异步 `clean_env` 则清理被强杀在半途。**✏️ 勘误**：`clean_env` 删路由虽包在 `if let Some(configer)` 内（`:1010-1023`），但 Win/macOS/Linux `get_system_config` 均返回 `Some`（`:844-861`），所以**桌面三平台正常走 `clean_env` 时会执行删路由**；该耦合问题只影响 `system_config` 为 `None` 的平台（如 Android，`:863`）或 `clean_env` 被中止/未调用的场景。路由残留叠加 Linux/macOS `add_ipv4_route` 非幂等（EEXIST）确实会导致重试循环反复失败。 |
| P1-② | 关闭只删不恢复原 DNS | ✅ 属实（Windows/macOS 覆盖式路径） | Windows `WindowsDNSManager::close` 只移除写入值不恢复原 NameServer/SearchList；本机 `et` 网卡在 MagicDNS 运行异常期间残留 `NameServer = 10.255.255.254` 即为实证。另注意 P0-1 路由泄漏（`server.rs`/`instance` 接口路由非 clean 路径）与网卡 DNS 残留可独立发生。 |
| P1-③ | `retain_zones` 不检查 hosts 是否有合法 IPv4，与 Split 冲突时跳过 Split 且空 host 区被删/不建，域名落 root 公网 DNS（泄漏） | ✅ 完全属实（逻辑闭环 100%） | ① `server_instance.rs:269-275`：只要 `classify_host_name(&host.name)` 语法合法、`reject_reason().is_none()` 且非通配，就把 `target.zone` 放进 `retain_zones`——**完全不检查 `host.ips` 是否为空或是否含至少一个合法 `Ipv4Addr`**。<br>② `server.rs:478-483`：`reload_split_forwarders` 遇到 `retain_zones.contains(&zone)` 直接 `continue` 跳过该 Split 域 upsert（日志 `deferring split forwarder; zone retained by ...`）。<br>③ `server_instance.rs:447-454, 469-478`：`reapply_static_hosts` 对非法/空 IP 全部跳过得到 `records.is_empty()`，此时因为 Split 刚被跳过不在 `split_zones` 里，执行 `self.dns_server.remove(&name)` 删除已有 Catalog 区（若原本没建则 Catalog 中也没有该区）。<br>④ 结果：该域在 Catalog 中既无 hosts 权威区也无 Split forwarder，落入根 forwarder（系统 DNS 或公网兜底），内网域名被发往公网解析。 |
| P1-④ | `forwarders.domains` 写 `*.corp.example` 前后端放行但生成 `*.corp.` 字面区匹配不到普通子域；`a..b` 未拦截 | ✅ 核心属实（精确化为生成 `*.corp.example.` 而非 `*.corp.`） | `normalize_forward_zone`（`server.rs:235-240`）只做 `trim().trim_end_matches('.').trim()` 和小写补点，**既不剥 `*.` 前缀也不检查中间空标签**。因此 `*.corp.example` 变成 `*.corp.example.`（不是 `*.corp.`），`reload_split_forwarders`（`server.rs:464-486`）不会在此报错，而是正常加入 `pending` 并以 `LowerName("*.corp.example.")` 建 `ForwardZoneHandler` upsert 进 Catalog。<br>hickory 的 Catalog 与 ZoneHandler 按**标签后缀最长匹配**查找（`zone_of` 比较各 label 字符串，`www.corp.example` 的最左 label 是 `www` ≠ 字面量 `*`），所以 `*.corp.example.` 只能匹配字面查询名 `*.corp.example`，普通子域全部失配并静默回落根区。`a..b` 则会生成带空标签的名字，在后续 `LowerName` 解析或 SOA `RecordBuilder` 构建时失败/跳过，前端与 `config_patch.rs:126` 均未提前拦截。 |
| P1-⑤ | 原审计 R5：exact host 覆盖 Split 时调 `forget_split_zone`，远端 host 移除后 Split 不恢复 | 🟡 机制代码 100% 存在，触发需满足“后续无本地策略重载” | `server_instance.rs:496-503`：当静态 host 区与 `split_zones` 重叠时打印 `"exact static host zone overrides split forwarder (hosts win)"` 并调用 `self.dns_server.forget_split_zone(zone)`（`server.rs:430-432` 从 `applied_split_zones` 移除该区）且从本地 `split_zones` 集合删除。<br>后续当远端 host 被清理（若清理逻辑触发，见 P0-1 实际清理很难触发）或本地 host 移除导致该静态区从 Catalog 移除（`:422-436` 的 `stale_zones` 清理不再因 `split_zones.contains(zone)` 跳过，因为已被删出该集合）时，代码只 `remove` Catalog 旧区，**没有在移除静态 host 后补一次 `reload_split_forwarders`**。Split 只能等下一次 `reload_dns_policy`（`server_instance.rs:282`）被本地 `dns_config` 变更触发时才恢复。如果一直是纯远端客户端事件导致静态区消失而本地 `dns_config` 未变，Split 不会自动回来，域名落 root。 |
| P1-⑥ | `physical_dns_bind_device` 返回 `None` 时落回 `BindDev::Auto` 可能绑到 TUN | ✅ 代码链 100% 证实（特定条件下触发） | MagicDNS 上游连接器即 `RuntimeDnsIoProvider`（`common/dns.rs:692, 696-700`），`bind_udp`/`connect_tcp` 中 `pin_physical = context.is_process_default() && physical_default_lookup_supported()`（`:721, 770`）；当 `physical_dns_bind_device` 返回 `None` 时，`bind_device` 为 `None` 传入 `UdpBindOptions::direct_connect()`（`:783-786`）；`easytier/src/socket/udp.rs:145-159` 的 `bind_device_for` 在 `options.bind_device` 为 `None` 且 `purpose == DirectConnect` 时返回 **`BindDev::Auto`**；随后 `tunnel/common.rs:250` 对 `BindDev::Auto` 用目的 IP 查默认路由出口接口（`get_interface_name_by_ip`）。在配置了全量 TUN 默认路由（如 `0.0.0.0/0` 或 `0.0.0.0/1`+`128.0.0.0/1`）的机器上，该查询会选中 TUN，导致发往物理上游 DNS 的包被打进隧道形成环路。<br>macOS `IP_BOUND_IF` 失败硬报错 vs Windows 找不到接口静默不绑定的跨平台不一致，属于平台错误处理策略差异，建议随修复统一。 |
| P1-⑦ | `observe.rs` 把 Answer 所有 A 记录算到 qname 头上；非 `et.net` 学不到查询（C4） | 🟡 前半属实；✏️ 后半说反了，撤回 | `easytier-core/src/gateway/magic_dns/observe.rs:48-66`：提取 `qname` 后，`:56` 判断 `if !name_is_in_zone(&qname, &zone)`（**不在 mesh TLD 区内才学习**）→ `:57` `parse_dns_a_records(answer)` 提取应答中所有 A 记录 → `:64` `observe_dns_answer(&qname, &ips)` 全部归到 `qname` 名下。<br>因此：**非 `et.net` 域名是能学到的**，代码刻意排除 `et.net` 是防止 mesh 虚拟 IP 被 `*.et.net` 域名策略劫持（`:51-54` 注释 C4 明确解释了这一设计动机）——原报告“非 et.net 学不到查询”把条件说反，予以撤回。<br>真正成立的问题：若 `qname = a.example.com` 通过 CNAME 指向 `d123.cloudfront.net` 并返回 CDN 共享 IP，`parse_dns_a_records` 不过滤 owner name 就把共享 CDN IP 记入 `a.example.com` 的策略路由，可能把访问同一 CDN 其他客户的流量错误引流进隧道。 |
| P1-⑧ | 无服务端缓存、TTL=1s 放大上游压力 | ✅ 属实 | Catalog 直接挂 `ForwardZoneHandler`（hickory 转发 handler 自身不含完整递归缓存层），每次客户端查询都实时发上游；路由 TTL=1s 进一步放大查询频率（静态 hosts 默认 TTL 300s 不受此影响，见 P0-4 勘误）。 |
| P1-⑨ | fake_ip `10.255.255.254` 写死，`/32` metric 4 抢占，企业内网冲突风险 | ✅ 属实（属于可配置性缺失/部署风险） | fake_ip 固定默认 `10.255.255.254`（虽支持配置修改，但无冲突自动避让检测），`server_instance.rs:914-925` 无条件添加 `/32` 且 Windows `cost = 4` 高优先级路由。若企业内网本身使用 `10.255.255.254`（如作为内部 DNS/网关地址），该 `/32` 会把内网流量抢进 TUN 或导致 MagicDNS 路由绑定冲突。 |
| 补充 A | 配置层无后端校验 | ✅ 属实 | `easytier-core/src/config/api_input.rs:911` 与 `easytier-core/src/management/full/config_patch.rs:125-127` 均直接 `set_dns_config(...)` 未调用域名/IP 校验器；CLI `--dns-host`/`--dns-forward`（`core.rs:1281-1297`）仅做格式拆分。非法配置可落库后再在运行期静默失败或部分应用。 |
| 补充 B | 启动 vs 热更对“非空 upstream_dns 全非法”的处理方向相反且热更假成功 | ✅ 完全属实（代码刻意设计的不一致） | **启动**（`server.rs:212-233` 注释与逻辑）：非空 `upstream_dns` 全部不可用 → 静默回退 `build_system_forward_config`（系统 DNS），节点照常启动，且 `server.rs` 内单元测试明确断言此回退预期（属刻意设计而非笔误）。<br>**热更**（`server.rs:543-558` `reload_root_forwarder`）：非空但全不可用时打 warn 并 `return Ok(())`（`:556`），保留旧 root forwarder；由于返回 `Ok`，`reload_dns_policy`（`server_instance.rs:295-303`）判定 `step_failed = false` 返回 `Ok(())`；watch 循环（`server_instance.rs:973-984`）随之执行 `last = cur`，**把这份未生效的配置标记为已处理且永不再重试**，状态对外显示成功。<br>两者一个“静默换成系统 DNS（可能绕过企业指定解析器）”，一个“静默保留旧配置并假报成功”，语义完全分裂。 |
| 补充 C | `dns_config` / `upstream_dns` 不被 underlay 解析器使用，underlay 兜底写死国内公网 UDP DNS | ✅ 属实 | `RuntimeDnsResolver` 走 `resolver_config()`（`common/dns.rs:498-507`），上游来自 `read_system_dns_conf()` + `get_default_resolver_config()`，**完全不读取 `dns_config.upstream_dns` 或 MagicDNS `forwarders`**。`get_default_resolver_config()`（`:306-314`）默认硬编码 `119.29.29.29` 与 `223.5.5.5`（仅 UDP，可通过环境变量覆盖 `DNS_FALLBACK_SERVERS_ENV`）。海外/严格内网环境下这些公网地址不可达或被策略阻断，同时企业私有域名无法通过 `dns_config` 声明给控制面解析。 |
| 补充 D | 数据面初始化窗口与裸 TCP/IPv6 未覆盖叠加导致故障期 OS DNS 黑洞 | ✅ 属实 | `server_instance.rs` 初始化顺序：`do_system_config`（OS DNS 指向 fake_ip）在 `:989-991` 已执行，而 NIC filter 注册 `register_magic_dns_resolver` 在 `:996-998` 才完成——OS 已经把 DNS 指到 fake_ip 但 NIC filter 尚未接管，存在短暂丢包窗口。再叠加 fake_ip 本身不接 TCP/53（P0-4），任何客户端回退 TCP 都直接失败。 |

### 3.3 第一轮报告勘误汇总表（Self-Corrections）

为便于对照原聊天报告，集中列出所有已修正的表述：

1. **`tld_dns_zone="."` 的影响**：并非所有平台都会“稳定运行后全网 NXDOMAIN”。Linux 会因 `build_drop_in` 报 `missing MagicDNS match domain` 导致 `new()` 启动失败（但已泄漏 `/32` 路由）；Windows/macOS 上则可能成功启动并覆盖根区。
2. **`clean_env` 不删路由的适用范围**：桌面 Win/macOS/Linux 的 `get_system_config` 均返回 `Some`，正常执行完 `clean_env` 时会删除 `/32` 路由（前提 `tun_inet` 不含 fake_ip）。路由残留主要来自启动中途失败无回滚、`Drop` 不清理、5s 超时 `abort` 清理任务、进程强杀/崩溃及 Android 等 `system_config=None` 平台。
3. **外层托管结构名称**：外层运行时托管结构名是 `MagicDnsRuntime`（`runtime_host/magic_dns.rs`），而非 `MagicDnsRunner`；内部 hickory server 包装才是 `DnsRunner`。
4. **macOS `/etc/resolver` 的 `search` 键**：经官方 `resolver(5)` 手册核实，`search` 是该文件格式中的合法关键字（供 Super resolver 使用），撤回“不支持 `search` 键”的说法；保留并精确化真正问题（文件名 `search.easytier` 生成无 `nameserver` 的多余 resolver 客户端、非 TLD 域不建 `/etc/resolver` 条目）。
5. **Linux `wired` 标志**：不要表述为“Linux 从不设置 wired 标志”——Linux 是在 `LinuxResolvedConfigurator` 内部调用 `set_magic_dns_os_wired(true/false)`（`system_config/linux.rs` 多处），而 Windows / macOS(not macos-ne) 是在 `do_system_config` 中调用。
6. **TTL=1s 的范围**：仅远端路由记录固定 1s；静态 hosts 使用 `ttl_secs.unwrap_or(300)`（`DEFAULT_DNS_HOSTS_TTL_SECS = 300`）。
7. **非首实例“共享 Catalog 互相覆盖”**：经核实 `rpc_server.serve().await?` 同步绑定 49813，端口冲突时第二实例直接返回 `Err`，不会与非首实例共享 Catalog。真实成立的是固定端口冲突/抢注 DoS、全局静态 `MAGIC_DNS_OS_WIRED` 被任一实例 `clean_env` 无条件清空、系统级 DNS 配置无跨实例所有权协调。
8. **`observe.rs` 非 `et.net` 学习条件说反 + 丢包/SERVFAIL 边界 + 上游切换概率表述**：
   - `observe.rs:56` 是 `!name_is_in_zone`——**非 `et.net` 域名才学习**，排除 `et.net` 是刻意保护 mesh 流量的设计；保留的 Bug 仅为 CNAME 链所有 A 记录全归到 qname。
   - 静默丢包明确限定在**外层超时取消或响应未成功写回**（以及队列满、inline Pass）路径；非超时的快速上游错误一般能由 hickory Catalog 回 SERVFAIL。
   - “备上游难轮到”升级为精确结论：**首上游 UDP 静默丢包且排首位时，3s（或 5s）预算内备上游收到 0 个包（数学必然）**；首上游快速拒绝（ICMP unreachable 等）时能正常轮到备上游。
   - Linux 发往 `127.0.0.53` 的上游不写成“100% 必然自环”，准确描述为：物理出口 socket 发往本地 stub 地址可能遇到回环路由异常或回到本机 systemd-resolved stub 的非预期路径。

---

## 四、根本原因分析（为什么会同时冒出这么多 P0/P1）

表面看是十几个零散 Bug，实质上是 **5 条结构性根因** + **1 条工程测试方法论根因**在不同模块的投影。

### 根因 R1：自举与信任边界倒置——Underlay（底层网络）反向依赖了 Overlay（隧道内数据面）

- 网络系统的铁律是：**承载隧道建立的控制面依赖（DNS、时钟、初始路由）绝不能依赖隧道自身提供的服务**，否则形成循环依赖（“要进隧道先解析，解析要靠隧道 DNS，隧道 DNS 要靠进隧道后的上游”）。
- 当前实现虽然做了 `prefer_physical_bound_dns()` 和 socket 物理网卡绑定（防止 DNS 包本身进 TUN），却只在“出口链路”上防环路，忽略了**上游服务器地址列表的信任边界**：`resolver_config()` 把 `et` 网卡的 `10.255.255.254` 当作普通系统 DNS 收了进来。
- 一旦 OS 上配置了 fake_ip（P0-5 直接把整个网卡 NameServer 指向 fake_ip），`read_system_conf` 必然把 fake_ip 吸进 underlay 解析器。MagicDNS 一旦假死，config-server 解析随之超时——隧道想重新连上配置服务器自救都做不到。

### 根因 R2：把通用递归客户端（hickory `Resolver`）当“服务端高性能转发器（Forwarder）”直接复用，未对齐其重试/超时模型与失败语义

- 开发者在 `server.rs:142-149` 和 `common/dns.rs:471-477` 凭直觉设置 `timeout=2s, attempts=2`，以为含义是“每次尝试 2 秒，共试 2 次”。`server_instance.rs:70-72` 注释（认为 3s 能装下 “2s per attempt, 2 attempts”）直接暴露了这一心智模型错误。
- hickory 的真实模型是：**池级单趟总 deadline**（而非每服务器独立预算）+ **UDP 交换内部在 2s 内多次补发并挂起等待** + **`RetryDnsHandle` 对整个池从头再做 `attempts` 次重试** + **`UserProvidedOrder` 不记住上次哪个服务器死了**。
- 结果是：这套参数**恰恰最擅长惩罚排在第一位的慢/死服务器之后的所有健康服务器**——重试永远先宠幸排第一的坏服务器，直到外层看门狗超时一刀切。同时 hickory 是面向客户端 `lookup()` 的库，它的 `ForwardZoneHandler` 只负责 `resolver.lookup()` 不操心超时后给原始客户端回什么包（`forwarder.rs:235-257`），把超时包装和报文回注留给了上层——而 EasyTier 上层用 `Arc::into_inner` 拿结果、拿不到就 `return None`，把“解析异常”直接翻译成了“UDP 丢包”。在企业级 DNS 转发器中，**超时必须显式转换为 SERVFAIL，静默丢包是严格反模式**（会导致客户端指数退避重试、多网卡 DNS 顺序重试放大雪崩）。

### 根因 R3：把单机全局独占资源（OS DNS 配置、固定 RPC 端口、进程级静态标志）塞进了多实例、可热插拔的生命周期模型，且缺乏事务与 RAII

- OS 网卡 DNS、`/etc/resolver`、systemd-resolved 配置天然是**机器/网卡级单例**；固定端口 `49813` 也是**进程间单例**。但代码用普通 struct `MagicDnsServerInstance` 的多实例生命周期去管理它们，没有引入：
  - 单一所有者（Single Owner）/命名互斥锁；
  - 副作用前置快照与原子回滚（先备份原 NameServer/路由是否存在，失败逆序 undo）；
  - 不可中断的清理保障（`Drop` 只有 `println!`，5s 超时后直接 `task.abort()` 强杀正在改系统配置的清理任务——这比不清理更危险，因为可能停在“删了 A 还没写 B”的中间态）。
- 同时存在“假抽象”：`SystemConfig` trait 用同一组 `nameservers / search_domains / match_domains` 参数去映射三个平台完全不同的机制（Windows 无 NRPT 的网卡 DNS、macOS `/etc/resolver` 文件名域、Linux resolved 全局 vs per-link 路由域）。**抽象层抹掉了平台分流语义差异，上层就误以为传了 `match_domains` 就实现了 Split DNS**，实际上三个平台都没把 `forwarders.domains` 完整接入系统分流。
- `MAGIC_DNS_OS_WIRED` 用一个进程全局布尔值代表“系统已正确接线和 MagicDNS 工作正常”，且 `set_dns` 一成功就置 true——这是典型的**用“操作调用成功”替代“后置条件验证”**（Enterprise 软件中称为 false-positive health signal）。

### 根因 R4：缺少“声明式目标状态（Desired State）+ 单一仲裁器”，用多账本命令式 upsert/forget 堆叠优先级

- 系统里有四种权威来源：远端路由（`route_store`）、远端/本地静态 hosts（`static_hosts`）、本地配置 `forwarders`（`applied_split_zones`）、TLD（`magic_tld_zone`）+ 根 forwarder。
- 代码试图用 R1/R2/R3/BUG-1/BUG-3 等补丁规则规定“谁先谁后”：routes 先写、hosts 后写覆盖、`retain_zones` 保护、hosts 覆盖 Split 时 `forget_split_zone`、stale_zones 差集删除……
- 这是典型的**分布式状态机退化为手工命令序列**：
  - 多个独立账本各自记一部分真相，一旦某一步失败/跳步/重试顺序变化，账本与真实 Catalog 漂移；
  - 删除与恢复不对称（`forget_split_zone` 删了账本标记，却没有对应的逆操作触发恢复）；
  - 字符串键不做统一规范化（`route_store` key 与 `normalize_forward_zone` 产物直接 `BTreeSet<String>` 比较）；
  - 配置入口不做 Schema 前置校验，把非法输入拖到运行期分散处理，导致启动回退系统 DNS、热更保留旧上游报 Ok 这类互相矛盾的兜底逻辑各自野蛮生长。

### 根因 R5：身份、安全与边界信任的缺位（本机信任过度 + 连接级临时身份当持久身份）

- **本机过度信任**：`127.0.0.1` 绑定不等于安全边界（同机其他用户会话的低权限进程、被入侵的普通软件、恶意脚本都能连 loopback）。无鉴权 + 无 `zone` 白名单意味着本地服务默认信任任何连接方提交的 zone 与 IP 记录。
- **用传输层临时地址当业务身份**：把 `remote_addr`（含临时源端口）当作 DNS 记录的客户端归属 key，违背了分布式系统“身份标识必须稳定于传输连接”的基本原则。连接断开钩子失效（`set_hook` 顺序错）又导致缺乏兜底 GC（租约 TTL），残留记录没有任何自愈机制能清除。

### 根因 R6（工程方法论根因）：单元测试验证“函数内部逻辑正确”，却系统性绕过了“真实装配与真实环境集成”

- 这是以上 Bug 能一路带着单测绿灯进入 `dev` 分支的关键原因：
  - `tests.rs:789` 直接调用 `data.on_client_disconnected(...)`，证明“清理函数本身写得对”，但完全绕过了 `StandAloneServer` 的 hook 注册与触发流程——装配顺序错 100% 测不出来。
  - 超时测试只断言了 `opts.timeout == 2s, opts.attempts == 2` 这几个数字被写进去了（`server.rs:870-877, 1056-1062` 直接断言字段值！），没有起一个**真实的黑洞 UDP socket** 计时验证“备上游是否在预算内收到查询”，也没有用真实 hickory 库验证 `attempts` 的实际语义。测试锁死了错误参数。
  - OS 配置层用 trait mock 测试字符串拼装，没有测试 `close()` 后原 DNS 值是否恢复、测试环境也没有跑真实的 Windows NRPT / `scutil --dns` / `resolvectl status` 断言。

---

## 五、根治方案（架构级重构，而非继续打补丁）

> 设计原则：**隔离自举 → 声明式状态收敛 → 原生平台分流 → 失败必回包 → 最小权限与原子副作用。**

### 5.1 第一优先级（P0 止血包，建议 1–2 周内合入）

#### A1. Underlay / 控制面解析与 MagicDNS 彻底硬隔离（根治 P0-0 与 R1）

1. **过滤自引用 DNS 上游**：在 `resolver_config()` / `contextual_resolver` 构建时：
   - 排除 MagicDNS 已知的所有 fake_ip（至少 `10.255.255.254` 及配置读取到的 fake_ip）；
   - 更彻底的做法：按**网卡接口（ifIndex / LUID / interface name）**识别 TUN 虚拟接口（或 EasyTier 自己创建的 `tun_dev`），在 `read_system_conf` 返回结果中把属于 TUN 接口的 DNS 服务器**整组剔除**，只保留物理网卡（Up 且非 TUN/loopback）的 DNS，并按接口路由 metric 从低到高排序（不要依赖 `get_adapters()` 默认枚举顺序）。
2. **为 config-server 域名提供“带外保底解析与直连缓存”**：
   - 持久化缓存最近一次解析成功并连接成功的 IP 列表（Last-Known-Good IPs，落盘文件仅记录 IP 不记录敏感信息）。当 DNS 解析超时或失败时，用缓存 IP 直接作为 WebSocket 拨号候选地址（TLS/WSS 保留原始域名的 SNI 与 `Host` 头做证书校验），保证“DNS 全挂但 config-server IP 没变”时依然能连上控制面拉取新配置。
   - 兜底 DNS（`get_default_resolver_config()`）改为**可配置项**（新增 `underlay_dns_servers` 配置字段，支持 IP、IP:port、`tcp://`、DoH URL），默认保留物理网卡 DNS 优先，公网兜底按地区/企业配置下发，不要硬编码仅 UDP 的国内公共 DNS。
3. **时间预算收敛与错峰竞速（Hedged Request）**：
   - 设 `opts.attempts = 0`（关闭 `RetryDnsHandle` 内部对整个池的重试），由我们自己的外层调度器掌控重试。
   - `resolver_config()` 中 `num_concurrent_reqs` 改为 2（或实现应用层错峰：先向首选物理 DNS 发请求，若 300ms 未回，并发向第 2、第 3 个上游发同样 query，谁先用有效响应回就用谁，取消其余 future）。
   - 每个上游单跳超时独立计算（如 800ms），整体 `HICKORY_LOOKUP_TIMEOUT` 下调至 **1.5–2s**（而非 5s 死等）；A 与 AAAA 独立返回，不因一路慢拖死另一路。

#### A2. 重构 MagicDNS 上游转发预算与协议条目（根治 P0-3 A 部分）

1. 修正 `parse_upstream_nameserver`（`server.rs:124-139`）：同一个上游地址解析为一个 `NameServerConfig`（或合并协议列表为 `connections: vec![ConnectionConfig::new(Udp), ConnectionConfig::new(Tcp)]`），不要为每个 IP 拆成两个池内服务器条目；开启 `try_tcp_on_error` 与 UDP TC 自动回退 TCP。
2. 明确单层超时预算（杜绝多层乘法爆炸）：
   - 设整体预算常量 `UPSTREAM_TOTAL_BUDGET = 1500ms`（数据面）/ `2000ms`（underlay）；
   - `opts.attempts = 0`，`opts.timeout = 800ms`（单上游/单跳超时），`num_concurrent_reqs = 2` 或使用自研 `UpstreamPool` 错峰并发查询（推荐自研轻量 UDP/TCP 转发池替代 hickory 全功能 `Resolver`，因为 Forwarder 只需要透传原始 DNS Message 字节并做 upstream 选择，不需要 hickory 做复杂的递归 CNAME 追踪/`NameServerPool` 内部重试黑盒——透传原始报文还能完整保留 OPT/EDNS 和 Flags）。
   - 失败剔除：对连续超时上游做短期熔断（如 30s 内降权/移出首选位），而不是 `UserProvidedOrder` 每次傻傻先打最慢的那个。

#### A3. 数据面“任何路径必有响应”，严禁静默丢包与 inline Pass（根治 P0-3 B、P0-4 部分）

1. 在 `packet.rs` 统一收口：无论是正常结果、上游 `None`、worker 超时、队列 `Full`、`Closed`，只要 NIC filter 决定 `Absorb` 这个查询包，**就必须回注一个 DNS 响应报文给客户端**（源 IP = fake_ip，目的 IP = 原查询源 IP，UDP 源端口 53 → 目的端口为原查询源端口，ID 与 Question 段原样拷贝）：
   - 正常有结果 → 原响应（裁剪尺寸、附加合理 TTL）；
   - 超时/上游错误/队列满/worker 异常 → **`SERVFAIL`（RCODE=2，RA=1）**。队列满时也可考虑立即回 `SERVFAIL` 让客户端快速换上游，而不是静默丢弃。
2. 删除/修正 inline 路径（`packet.rs:434-445`）超时后的 `NicFilterOutcome::Pass`：凡是目标地址为 fake_ip 的 UDP/53 查询，**绝不能 Pass 进 overlay**；要么由本地回 SERVFAIL，要么本地丢弃并立即注入 SERVFAIL 回执。
3. 消除 `Arc::into_inner` 依赖：用同步的一次性通道（`tokio::sync::oneshot`）或 `Arc<Mutex<Option<Message>>>` 收集响应，确保任何代码分支只要 `handle_request` 返回都能安全取出已写响应；取不到时由外层兜底构造 SERVFAIL。
4. 扩容与保护：`ABSORB_WORKERS` 提高（如 16，或改为 spawn 独立受控并发任务配 semaphore 限流），`ABSORB_QUEUE_CAP` 提高到 4096，并保证单请求在队列+处理总耗时不超过外层预算；避免单个慢查询无限占用 worker。

#### A4. 本机 RPC 安全加固（根治 P0-2）

1. **首选根治方案（推荐）**：本机控制接口改用操作系统原生 IPC 替代裸 TCP loopback：
   - Windows：Named Pipe，通过 ACL 限定仅当前用户 SID / Administrators 可访问；
   - Linux/macOS：Unix Domain Socket，文件权限设 `0600`（属主即启动用户）。
   传输层隔离本身即可替代应用层 token，彻底杜绝跨用户/低权限本机进程乱连。
2. **短期兼容补丁（若必须保留 TCP 49813）**：
   - 随机动态端口（`:0` 绑定）或固定端口 + 每次启动生成 128-bit 随机 token，写入仅本用户可读的配置/状态文件（`0600`），要求请求携带 token（自定义 header/metadata 或连接握手首帧验证）。
   - `update_dns_record` 强制校验 `zone` 白名单：显式拒绝 `"."`、根别名、单标签公共后缀，且 `zone` 必须属于本实例允许的 route zone 集合（不能任意新建 Catalog 区），static_hosts 写入必须限定其所属 zone 与该客户端身份绑定。

#### A5. 统一配置 Schema 校验与失败语义（根治 P0-7、P1 补充 A/B）

1. 在 `easytier-core/src/config/dns.rs` 新增唯一入口：
   `pub fn validate_dns_config(dns: &DnsConfig, tld_dns_zone: &str) -> Result<(), String>`
   - `tld_dns_zone`：去除首尾空白后规范化为带尾点小写形式；**拒绝 `.`/空串**；每个标签非空（拒绝 `a..b`）、长度 1–63、合法 LDH 字符；**拒绝单标签公共 TLD**（除非在显式白名单如内网保留 `.internal`——更稳妥是拒绝已知 IANA 公共后缀列表与长度≤2 的短 TLD 误配，至少拒绝 `com`、`net`、`org`、`cn` 等常见后缀及任何纯根域）；规范化结果统一回写 flags/config，**禁止后续同时出现原始串和规范化串两条路径**。
   - `forwarders.domains`：若以 `*.` 开头则显式剥离为父域并记录为后缀分流规则（或者干脆拒绝带 `*` 配置并在文档说明 Split 本身匹配后缀），其余位置的 `*` 一律报错；所有标签做 LDH 校验。
   - `hosts`：`name` 必须合法 FQDN，`ips` 至少包含一个合法 `Ipv4Addr`（当前只支持 A 记录，含 IPv6 地址应明确报错或支持 AAAA），`ttl_secs` 限定合理范围（如 1–86400）。
   - `upstream_dns` 与 `forwarders.servers`：每个条目必须能通过 `parse_upstream_nameserver` 解析；**非空列表不允许全部非法**。
   - 冲突校验：静态 hosts 的精确 zone 若与 `forwarders.domains` 重叠，直接报错返回（或显式声明由配置指定优先级并警告，禁止运行时靠 upsert 顺序互杀）。
2. 在 `api_input.rs:911`、`config_patch.rs:126`、TOML 加载、CLI `core.rs:1297` 和 `tld_dns_zone` CLI 设置处**落库前**统一调用；校验失败 API 返回 4xx/明确错误信息给前端展示。
3. 统一启动与热更的 upstream 全非法语义（废除 `server.rs:541-557` 互相矛盾的两套行为）：
   - **启动时**：非空 `upstream_dns` 全部不可用 → 启动返回明确 `Err`（或明确标记 MagicDNS 实例 `Failed` 状态并在实例状态 RPC / GUI 上展示），**禁止静默替换成系统 DNS**（这会把本该只走企业内网解析的查询泄漏到公网/家庭 DNS）。
   - **热更时**：若新配置非法，API 层在落库阶段就已拒绝（做不到落库后非法）；若热更应用过程中运行时构建失败（如临时资源不足），保留旧运行态，但**在实例状态中记录 `last_apply_error` 并标记 `converged = false`**，watch 后台按退避重试直到收敛，绝不能 `return Ok(())` 更新 `last`。

#### A6. 修复 `set_hook` 顺序与客户端身份键（止血 P0-1）

1. 给 `StandAloneServer`（`easytier-core/src/rpc/standalone.rs`）增加 Builder 方法 `with_hook(mut self, hook: Arc<dyn RpcServerHook>) -> Self`，**删除公开的可后调 `set_hook` 或标注 `debug_assert!(!self.started)`**；`MagicDnsServerInstance::new` 在 `StandAloneServer::new(...)` 链式构造时就传入 `data` 的引用/hook 再调 `.serve().await?`，从结构上保证 hook 先于 `self.hook.take()` 注入。
2. 客户端 key 改用稳定身份：若隧道 metadata 中携带 `peer_id` / `instance_uuid`，`tunnel_info` 扩展取对端持久 ID 作为 client key（本地裸 TCP loopback 才退化为连接序号）；并在 `route_store` / `static_hosts` 上加**租约 TTL**（如每条记录 `last_seen` 60s 过期，后台每 15s sweep 一次过期条目并重建受影响 zone），即便断连事件丢失，记录也最多残留一个租约周期，永不形成永久孤儿。
3. 本地裸 TCP 连接与远端隧道连接区分权限：非本地管理的 loopback 连接不要和真实远端路由推送走同一无差别 key 命名空间。

### 5.2 第二优先级（P1 结构性根治，建议 2–6 周）

#### B1. 声明式 DesiredCatalog 纯函数 + 版本化应用器（根治 R4 与所有 Zone 账本漂移）

- **废除**手工维护的 `applied_static_zones`、`applied_split_zones`、`forget_split_zone`、`retain_zones` 等易漂移中间账本。
- 定义唯一输入状态 `DnsDesiredInput`：
  - `tld_zone: NormalizedZone`
  - `local_routes: BTreeMap<Name, Vec<Ipv4Addr>>`（本地 TUN IP/hostname）
  - `remote_leases: BTreeMap<StablePeerId, Lease<RoutesAndHosts>>`（带租约过期的远端记录）
  - `config_hosts: Vec<ValidatedHost>`
  - `config_forwarders: Vec<ValidatedForwarder>`
  - `root_upstreams: ValidatedUpstreams`
- 纯函数 `compute_catalog_plan(input: &DnsDesiredInput) -> CatalogPlan`：
  - 先计算每个候选 zone 的有效记录（过滤非法/空 IP 记录，**只把实际产出非空记录或明确保留意图的 zone 纳入 retain 集合**）；
  - 按**单一显式优先级规则**决定每个 zone 的最终 `ZoneKind`（`PrimaryHosts` / `RouteRecords` / `SplitForward` / `RootForward`）。冲突时优先选择“配置期已拒绝冲突，运行时同 zone 合并”的确定性规则，不再发生 hosts 覆盖 Split 后 Split 账本丢失的问题（因为每次都是从全部输入完整重算）；
  - 输出目标全集 `zones: BTreeMap<LowerName, DesiredZone>`。
- `apply_catalog_plan(server, plan)`：与当前 Catalog 实际 key 集合求 diff（或直接对统一原子 `Catalog` 快照执行替换 + 计算需 upsert/remove 的最小集合），所有比较键一律使用 `LowerName`（规范化类型），禁止裸 `String` 比较域名。
- watch 循环用单调递增的 `desired_revision` 与 `applied_revision` 跟踪收敛：只有 `applied_revision == desired_revision` 才视为完成；任何一步失败不推进 `applied_revision` 并写入可查询的 `status().last_error`，支持外部 RPC 查询“当前期望配置 vs 实际生效配置是否一致”。

#### B2. 平台原生 Split DNS + 事务式 RAII 清理（根治 P0-5、P0-6、P1-①②）

**核心思路：能不碰物理网卡的原 DNS 就不碰。** 物理网卡 DNS 保持原样，只把需要走隧道的域名通过原生分流规则指向 MagicDNS，这样公网域名（包括 config-server 域名）天然由物理 DNS 解析，从根上减少自举污染。

1. **Windows：默认使用 NRPT（Name Resolution Policy Table）替代网卡 NameServer 覆盖**
   - 通过 NRPT 规则（WMI `root\StandardCimv2` / `Add-DnsClientNrptRule` 或官方策略 API）为 `<tld_dns_zone>` 以及所有 `forwarders.domains`、非 `et.net` 的 hosts 父域各下发一条规则，NameServers 设为 `10.255.255.254`。
   - **不再修改** `et` 或其他网卡的全局 `NameServer`（除非用户显式开启兼容模式）；关闭时按规则名/前缀精确删除本软件创建的 NRPT 规则并执行 `Clear-DnsClientCache`。
   - 若确需兼容模式直接改网卡 DNS，改用官方 `SetInterfaceDnsSettings` API（Windows 10 1809+），并在修改前读取 `GetInterfaceDnsSettings` 备份原值，退出时按备份恢复原值（恢复时即使值原本为空/自动获取也明确还原 `ResetServerAddresses` 语义）。
   - 仅当 NRPT 规则写入成功且查询验证通过后才置 wired 状态；wired 状态改为查询接口当前实际配置（读回校验），不再用全局静态布尔变量自说自话。
2. **macOS：为每个 Split 域建正确的 `/etc/resolver/<domain>`（或 `scutil` SupplementalMatchDomains）**
   - `/etc/resolver/<tld_dns_zone>` 与 `/etc/resolver/<split_domain>`（每个非 TLD 的 `forwarders.domains` 一个文件）均写 `nameserver 10.255.255.254`；若多 resolver 共用域才按需加 `domain` / `search_order`。
   - 删除无意义的 `search.easytier` 文件；如确需全局搜索后缀，通过 `scutil` 操作 `State:/Network/Global/DNS` 的 `SearchDomains` 并先保存原值。关闭时删除本软件创建的文件并恢复备份。
3. **Linux：使用 per-link 配置而非全局 `DNS=` drop-in**
   - 用 `resolvectl dns <tun_ifname> 10.255.255.254` 和 `resolvectl domain <tun_ifname> ~<tld> ~<split1> ~<split2>`（或写 `/etc/systemd/network/<tun>.network.d/90-easytier-dns.conf` 并正确 reload/还原），确保 fake_ip 只挂在本 TUN 链路上且 `Domains` 包含 `~<tld>` 与全部 `~<split_domain>` 路由域（不设置默认路由域 `~.`）。
   - 若系统未运行 systemd-resolved（如纯 `/etc/resolv.conf` 发行版），明确返回不支持并提示用户，不要半配置残留。
4. **统一事务式 RAII 守卫 `OsDnsGuard`**：
   - 创建时按步骤记录 undo 闭包（1. 加路由的逆操作、2. 写 OS 配置的恢复原值快照、3. 注册 filter 的注销）。任何后续初始化步骤失败，`Drop`/显式 `rollback` 逆序执行 undo。
   - 正常关闭/异常退出：`Drop` 执行不依赖网络 await 的同步尽力恢复，或用独立 OS 线程执行带超时的阻塞清理；`clean_env` 拆成“必须先完成的核心还原步骤（不可被外层 abort 随意打断）”与“可选收尾”两段，外层 stop 超时不得 abort 核心还原过程。进程崩溃兜底：启动时先检测上次非正常退出留下的标记文件（其中记录了备份的原 DNS 值），启动新实例前先恢复旧残留（Clean-on-start）。

#### B3. 单机唯一 MagicDNS 服务与实例解耦（根治 P0-6）

- 一台机器上 MagicDNS 监听与 OS 分流服务只允许**一个受控 Owner**（通过命名 Mutex / 单实例守护进程或在本机首次 `accept_dns` 的实例上运行一次，用引用计数管理生命周期）。
- 其他 `accept_dns` 实例：
  - 只向共享服务提交**自己独立的私有记录命名空间**（如 `hostname + instance_id` 后缀隔离）和路由租约，**绝不重新执行 `do_system_config`、不重建根 forwarder、不改写共享 root upstream**（如确需合并 `upstream_dns`，应通过声明式并集+配置优先级仲裁后统一生效）。
  - 实例退出时仅注销自己的租约与路由命名空间，只有最后一个引用归零才关闭 OS Split 规则并还原系统 DNS。
- `MAGIC_DNS_OS_WIRED` 全局变量改为按实例/按 OS 实际状态查询的只读接口（或按 NIC LUID 键控的 map），删除 `clean_env` 中无条件 `clear_magic_dns_os_wired()`。

#### B4. 数据面协议完整性、尺寸限制、缓存与可观测性（根治 P0-4 与 P1-⑧）

1. **TCP/53 支持**：在 NIC filter 增加对 `fake_ip:53` TCP 流的接管（基于已有 `tcp_proxy`/virtual socket 能力接入本地 hickory TCP listener），支持 2 字节长度前缀的 DNS over TCP 报文流重组与转发。若短期不做 TCP 接管，则必须：
   - 严格控制非 EDNS UDP 响应 ≤ **512 字节**（超出截断置 `TC=1`），EDNS 响应上限取 `min(client_edns_size, 1232)`（RFC 6891 与 DNS Flag Day 2020 建议值）；
   - 因为 TCP 不通，应尽量保证非截断响应可用（如裁剪冗余 additional 记录）。
2. **IP 分片处理**：对发往 fake_ip 的 IPv4 分片 UDP 包在 NIC filter 做受控重组（小窗口超时 2s、上限 64 个并发分片队列），避免分片包直接 Pass 进 overlay 黑洞。
3. **TTL 与缓存**：
   - 远端路由记录默认 TTL 从 1s 调整为 **5–30s 可配置**（如默认 10s，路由变更时通过 Catalog 立即更新，不依赖 TTL 过期，LAN 内无需每秒查询）；
   - SOA `minimum`（negative TTL）同步设为合理值（如 5–10s）而非 86400s；
   - 增加带大小上限（如 4096 条 LRU）的正向/负向缓存层（缓存上游 A 记录按剩余 TTL 递减，上限 60s 可选），并提供 Stale-While-Revalidate / Stale-if-Error（上游全部超时但有旧缓存时返回旧 IP，保证业务连续性——对动态 IP 场景可设较短的 stale 容忍窗如 30s）。对 config-server 域名等关键解析， stale-if-error 能显著提升弱网可用性。
4. **可观测性（企业级必备）**：
   - 移除指标的 `#[cfg(test)]` 限制，接入现有 metrics/CLI/GUI 状态页，暴露：`magic_dns_queries_total`、`servfail_total`、`upstream_timeout_total`、`queue_full_drop_total`、`active_leases`、`cache_hit_ratio`、`upstream_rtt_ms`、`applied_revision` vs `desired_revision`、`os_dns_wired_verified`（实际读回 OS 配置校验的结果）与 `last_apply_error`。
   - 当连续 N 秒 fake_ip 健康自检失败时，自动进入安全降级（撤除 OS 分流/DNS 指向，避免本机 DNS 全断——**自愈熔断**，优于让 `et` 网卡一直挂在死 fake_ip 上）。

#### B5. 域名策略路由观察的归属修正（根治 P1-⑦ 剩余问题）

- `observe.rs` 中 `parse_dns_a_records` 改为解析完整 Answer 的 RR 名称：只收集 **owner name 与 `qname` 相等，或属于 `qname` 经 Answer 内 CNAME 链可达的别名节点且其 owner 仍在被策略域名后缀覆盖范围内**的 A 记录；对于 CNAME 跨出策略域进入公共 CDN（如 `*.cdn.net`）的共享 IP，若确实需要代理 CDN 业务 IP，至少采用“域名→当前实际访问连接目的 IP”的精确流匹配策略路由而非把共享 IP 静态绑定给原域名（现有域名策略路由模块本身有 IP 归属更新与过期机制，应与之一并对齐 TTL 与过期时间）。
- 保留 `!name_is_in_zone(&qname, &mesh_zone)` 的 `et.net` 排除逻辑（这是保护 mesh 正确性的好设计，不要误删）。

### 5.3 关于本机当前 DNS 残留的恢复建议（非代码改动）

审计时发现当前机器 `et` 网卡（ifIndex 47）NameServer 仍为 `10.255.255.254`，而 fake_ip 当前对所有 DNS 查询无回包，这正在影响本机包括 config-server 在内的域名解析。代码修复落地前，可由管理员手动恢复 `et` 网卡 DNS（本报告**未擅自执行**）：

```powershell
# 方式一：临时恢复为物理网卡可用 DNS（立即恢复网络）
Set-DnsClientServerAddress -InterfaceAlias "et" -ServerAddresses ("192.168.10.201")
ipconfig /flushdns

# 方式二：若不再需要 MagicDNS，关闭该实例的 accept_dns（TOML: [flags] accept_dns = false）
# 并重启实例，让 clean_env 正常执行清理；若需彻底恢复网卡自动 DNS：
# Set-DnsClientServerAddress -InterfaceAlias "et" -ResetServerAddresses
```

---

## 六、落地路线图与验收测试门禁（防止“修了旧的、冒出新的”）

### 6.1 分阶段实施建议

| 阶段 | 目标 | 包含项 | 建议周期 | 验收准出条件 |
|---|---|---|---|---|
| 第 1 阶段（止血） | 保证控制面永不因 MagicDNS 挂掉而失联；消除静默丢包与本地 RPC 裸奔 | A1（underlay 隔离+缓存直连）、A2（预算模型）、A3（必回 SERVFAIL）、A4（本机鉴权/IPC）、A5（配置校验统一失败语义）、A6（hook 顺序+稳定身份/租约） | 1–2 周 | 下文 T1–T7 全部通过；本机故障场景不再复现 config-server DNS 超时 |
| 第 2 阶段（结构收敛） | 消除多账本漂移、系统 DNS 残留与跨平台伪 Split | B1（DesiredCatalog）、B2（Win NRPT / macOS per-domain / Linux per-link + RAII 备份还原）、B3（单 Owner 引用计数） | 2–4 周 | 下文 T8–T11 通过；连续 kill -9 / 中途注入故障后系统 DNS 与路由无残留 |
| 第 3 阶段（企业级完备） | 协议完整、性能容量达标、可观测可运维 | B4（TCP/53、EDNS 1232、缓存、Prometheus 指标与自愈熔断）、B5（CNAME 归属修正）、UI 展示真实状态与错误 | 2 周+ | 下文 T12–T14 通过；压测与长稳 soak 达标 |

### 6.2 必须补齐的测试用例清单（替代“断言参数常量等于 2”式测试）

- **T1（自举隔离测试）**：在 mock 系统中让 TUN 网卡 DNS 配置为 `10.255.255.254`，物理网卡 DNS 为 mock 健康 DNS；令 `10.255.255.254` 为**零回包黑洞 socket**。断言 `RuntimeDnsResolver::resolve` 解析 config-server 域名在 **< 1s** 内成功返回健康 IP，且黑洞 socket 收到 **0** 个或仅有非阻塞探测包，绝不能靠黑洞超时成功。
- **T2（上游黑洞 failover 测试）**：上游列表写 `[黑洞 UDP socket, 健康 mock UDP DNS]`。向 MagicDNS 转发查询 100 次，断言 **100% 在 500ms 内得到正确 A 记录**（证明备上游必然被触发，而不是每趟都先等死上游 2s）。另测首上游 ICMP 拒绝与首上游返回 NXDOMAIN（NXDOMAIN 是权威答案，按 `trust_negative_responses=true` 必须采纳，**不得**重试备上游——补充当前 `trust_negative_responses` 行为回归测试）。
- **T3（失败必回包测试）**：上游全黑洞 + 外层超时触发；分别从数据面 async absorb 路径与 inline 路径发查询，断言客户端**收到带相同 Query ID 和原 Question 的 `SERVFAIL` 包**，且线上无原始查询被 Pass 进 overlay。
- **T4（真实装配生命周期测试）**：通过真实 `StandAloneServer`（不是直接调 `on_client_disconnected`）连接两个客户端（源端口不同），推送路由和 static hosts 后**主动关闭 TCP 连接**，断言在租约/回调清理时间窗内对应路由与 hosts 自动从 Catalog 消失；模拟网络闪断立即重连（新临时端口），断言旧 key 不与新 key 冲突。
- **T5（本机安全测试）**：无 token/跨权限客户端连接 49813 调用 `update_dns_record` 断言鉴权失败；携带合法身份但传 `zone="."`、`zone="com"`、`zone=""`（越界）断言全部返回参数错误，Catalog 根 forwarder 不变。测试普通进程 `bind 127.0.0.1:49813` 占用时 MagicDNS 的报错清晰可诊断（若改动态端口则不存在此失败）。
- **T6（配置 Schema 测试）**：对 `tld_dns_zone ∈ {".", "com", "com.", "et..net", "", "a b", "*.example"}`、`hosts` 空 IP/非法 IP、`forwarders.domains = ["*."]` / `["*.com"]`（父域单标签过宽）逐项断言 API 与 CLI/TOML 落库层均拒绝且原有效配置不受影响。非空 `upstream_dns` 全非法在启动与热更返回一致错误语义，绝不回退到非预期系统 DNS、绝不 `last = cur` 假成功。
- **T7（字符串归一化测试）**：远端 zone 分别传 `"et.net"` 和 `"et.net."`，混合静态 hosts/路由/Split 配置，验证 `DesiredCatalog` 生成的 zone 集合一致、无重复、无 `retain` 误判。
- **T8（Windows NRPT 集成测试，CI Windows runner 跑）**：启用 MagicDNS 后断言物理网卡原 `NameServer` **完全未改变**，`Get-DnsClientNrptRule` 中存在 `et.net` 与各 Split 域规则；正常关闭与模拟中途启动失败后，NRPT 规则完全消失、原 DNS 零变化。
- **T9（macOS/Linux 原生分流断言）**：macOS 上 `scutil --dns` 输出中存在 `et.net` 及每个 `forwarders.domains` 对应的 domain resolver（而非 `search.easytier`）；Linux 上 `resolvectl status` 显示 fake_ip 与 `~` 路由域仅在 TUN link 下，全局 DNS 不被污染；`resolvectl`/reload 注入失败时 `/etc` 文件与路由恢复原状。
- **T10（崩溃与强杀残留恢复测试）**：启动 MagicDNS 后 `SIGKILL` / `TerminateProcess` 强杀进程，再启动新实例，验证 Clean-on-start 能从备份恢复残留 DNS 与路由；模拟 `clean_env` 超过 5s，验证核心系统还原步骤不被 `abort` 打断在半途中。
- **T11（多实例隔离测试）**：同进程同时启动两个 `accept_dns` 实例，关闭其中非主实例，断言共享 OS Split 配置与 wired 真实状态保持生效、主实例 Catalog 不受影响。
- **T12（报文尺寸与协议测试）**：构造无 EDNS 查询（客户端 512 缓冲），确保超大响应返回 ≤512 字节且 `TC=1` 时 TCP/53 能成功取得完整响应；EDNS 声明 4096 时返回 UDP 响应 ≤1232；IP 分片 UDP 查询可被正确处理；非 53 端口与 ICMP 行为符合预期。
- **T13（CNAME 策略路由归属测试）**：`app.corp.example` CNAME 到 `x.cdn-shared.com` 并返回 CDN IP，断言不会把不属于策略范围的共享 CDN IP 错误绑定到 `app.corp.example`（或按 B5 明确的精确流规则生效）。
- **T14（长稳与容量压测）**：2–4 worker 旧模型会崩溃的突发 2000 QPS 查询场景下，验证扩容后的 worker + 队列 + 缓存命中下 P99 延迟与 `queue_full` 指标达标，无泄漏 goroutine/task 持续增长（含租约 sweeper 清理验证）。

---

## 七、附：本次核验引用的主要代码与依赖位置索引

| 模块 | 文件路径（相对 `D:\Easytier`） | 关键行号 |
|---|---|---|
| MagicDNS 实例生命周期与 Catalog/RPC | `easytier/src/instance/dns_server/server_instance.rs` | `:73`（3s 常量与注释 `:70-72`）、`:107-161`（路由区 upsert TTL 1s / SOA）、`:176-194`（do_system_config）、`:240-304`（reload_dns_policy）、`:399-521`（stale 清理与 hosts 覆盖 Split）、`:585-641`（update_dns_record RPC）、`:841-865`（get_system_config）、`:870-1007`（new 装配顺序、:877 serve、:948 set_hook、:962-986 watch last、:989 OS 配置、:996 filter）、`:1009-1034`（clean_env 与 Drop） |
| MagicDNS hickory Server 与 Forwarder | `easytier/src/instance/dns_server/server.rs` | `:65-71`（build_authority）、`:115-140`（上游 NS 拆 UDP/TCP）、`:142-149`（ordered_failover_opts）、`:190-233`（系统/启动 root forwarder 回退）、`:235-240`（normalize_forward_zone 不剥 `*.`）、`:430-536`（forget_split_zone / reload_split_forwarders）、`:543-570`（reload_root_forwarder 热更假成功） |
| 系统配置平台实现 | `easytier/src/instance/dns_server/system_config/{windows,darwin,linux}.rs` | Windows 注册表 NameServer/SearchList 无 NRPT；darwin `/etc/resolver` 仅 match_domains 与 `search.easytier`；linux 全局 resolved drop-in |
| 外层运行托管与全局 wired 标志 | `easytier/src/runtime_host/magic_dns.rs`、`easytier-core/src/gateway/magic_dns/os_wired.rs` | `stop()` 5s 超时后 `abort`（`:98-105`）；`os_wired.rs:13-24` 全局 AtomicU8 |
| 数据面 NIC filter 与协议分类 | `easytier-core/src/gateway/magic_dns/packet.rs` | `:97-105`（队列/worker 常量与 inline 环境变量）、`:266-281`（`None`/超时无回包）、`:363,393-445`（队列满 Absorb 丢弃与 inline Pass）、`:481-537`（仅非分片 IPv4 UDP/53） |
| 域名路由观察 | `easytier-core/src/gateway/magic_dns/observe.rs` | `:48-66`（`!name_is_in_zone` 排除 mesh、所有 A 记录归 qname） |
| Underlay / 进程解析器 | `easytier/src/common/dns.rs` | `:77`（5s 外层超时）、`:306-314`（默认兜底 DNSPod/AliDNS UDP）、`:471-507`（apply_bounded_resolver_budget 与 resolver_config）、`:657-660`（is_process_default）、`:692-789`（RuntimeDnsIoProvider 与 MagicDnsForwardConnector）、`:809-849`（contextual hickory lookup_ip）、`:918-925`（RuntimeDnsResolver::resolve） |
| 物理绑定回退 | `easytier/src/socket/udp.rs`、`easytier/src/tunnel/common.rs` | `udp.rs:145-160`（bind_device_for None+DirectConnect → `BindDev::Auto`）；`tunnel/common.rs:250`（Auto 按目的 IP 查默认出口） |
| RPC StandAlone 与测试 | `easytier-core/src/rpc/standalone.rs` | `:22-35`（hook trait/DefaultHook）、`:114-120`（每连接捕获 hook 与断连回调）、`:178`（serve 时 take hook）、`:181`（同步 listen）、`:488-493`（裸 TCP 有 tunnel_info 单测） |
| 配置入口与默认值 | `easytier-core/src/config/api_input.rs`、`easytier-core/src/management/full/config_patch.rs`、`easytier-core/src/config/toml.rs`、`easytier/src/core.rs` | `api_input.rs:911`、`config_patch.rs:125-127` 无校验直接 set；`toml.rs:24-26` 默认值（`et.net.`、300s）；`core.rs:1281-1297, 1445-1446` |
| 记录存储 | `easytier-core/src/gateway/magic_dns/records.rs` | `:129-168`（replace_client_routes 原始字符串 key、remove_client） |
| hickory 0.26.3 外部源码证据 | `hickory-resolver/src/name_server_pool.rs`、`resolver.rs`、`connection_provider.rs`、`config.rs`、`system_conf/windows.rs`；`hickory-net/src/udp/udp_client_stream.rs`、`src/xfer/retry_dns_handle.rs`、`src/udp/mod.rs`；`hickory-server/src/store/forwarder.rs`、`src/zone_handler/catalog.rs` | pool 总 deadline（`name_server_pool.rs:313,323`）、`UserProvidedOrder` 不旋转（`:277,285`）、`attempts` 额外重试（`resolver.rs:542`、`retry_dns_handle.rs:56-60,85-99`）、UDP 2s 包装（`connection_provider.rs:85,94`、`udp_client_stream.rs:90-92,456-485`）、`MAX_RECEIVE_BUFFER_SIZE = 4096`（`udp/mod.rs:30`）、`try_tcp_on_error` 默认 false（`config.rs:670`）、Windows DNS 收集（`system_conf/windows.rs:24-38`）、forwarder lookup（`forwarder.rs:235-257`）、Catalog ServFail（`catalog.rs:380-386`） |
| Apple 官方手册 | `resolver(5)`（macOS 14，2022-11-23 版） | https://keith.github.io/xcode-man-pages/resolver.5.html （`/etc/resolver/*` 格式、`domain` 文件名规则、`nameserver` 缺省本机、`search` 供 Super resolver 使用） |

---

## 八、现场闭环验证与根因修正增补（2026-12-25 第二轮实测）

> 本章记录用户补充实测事实并亲自执行“关闭 MagicDNS”实验后，本报告获取到的完整日志铁证与因果验证。所有检查均为只读（除用户本人关闭 MagicDNS 外，助手未修改任何系统/服务配置、未重启进程）；用于核对 hickory 源码而临时下载到 `.cache/audit-verify` 的文件已删除，工作区保持干净。

### 8.1 用户补充的本机实测事实

1. 本机开启 MagicDNS（`accept_dns = true`），未配置静态主机、分流 DNS、上游 DNS。
2. `et` 网卡 DNS 被设为 `10.255.255.254`；交互式 `nslookup` 默认服务器 `UnKnown (10.255.255.254)`，查询 `et.scmec.vip`、`oms.scmec.vip`、`www.baidu.com` 全部出现 2s×5 次 `DNS request timed out`，最终 `*** 请求 UnKnown 超时`。
3. **同一时刻实际访问网站并没有问题**。
4. config-server 依然报：`config-server connection failed for all dial candidates: wss://et.scmec.vip/__et_ws/admin: contextual hickory lookup_ip timed out after 5s, host: et.scmec.vip`。

### 8.2 环境、配置与对照实验核实结果

- **运行载体**：Windows 服务 `ET-Gui`（Running），命令行为 `C:\Program Files\ET\ET.exe --config-dir ... --rpc-portal 127.0.0.1:15999 --file-log-level info ... --daemon --config-server wss://et.scmec.vip/__et_ws/admin`（文件版本 `2.7.15`）。日志文件 `C:\Users\Kevin\AppData\Local\com.kkrainbow.easytier\logs\easytier.log`（时间戳为 UTC）。
- **网卡与路由**：
  - `et`（ifIndex 47，接口名 `et Tunnel`）：IPv4 `10.10.10.16/24`，`InterfaceMetric = 5`，DNS `10.255.255.254`，`Suffix` / `SuffixSearchList` 为 `et.net`，`10.255.255.254/32` 路由指向该接口（RouteMetric 4）。NRPT 规则为空。
  - `以太网`（ifIndex 8，物理 ASIX 网卡）：`192.168.11.124`，`InterfaceMetric = 25`，DNS `192.168.10.201`，IPv4 默认路由 `0.0.0.0/0 via 192.168.11.1`（活动路由仅此一条物理 `/0`）。
  - `WLAN`（ifIndex 2）：`Disconnected`（仅注册表中保留 DNS `192.168.10.201, 119.29.29.29`）。
  - `Tailscale`（ifIndex 40）：`Up`，仅配置 IPv6 DNS `fec0:0:0:ffff::1, ::2, ::3`——这三个地址正是 hickory `system_conf/windows.rs` 中 `FORBIDDEN_ADDRS` 显式过滤的保留地址，**不会**进入 `read_system_dns_conf()` 结果。
  - 因此在本机 `Up` 网卡中，hickory `read_system_conf()` 实际能收集到的 IPv4 系统 DNS **只有** `et` 的 `10.255.255.254` 和 `以太网` 的 `192.168.10.201`（顺序由 Win32 `GetAdaptersAddresses` 链表顺序决定）。
- **落盘配置核实**：`config.d\acc3da74-ca1e-4f4c-94b0-efbe12b27524.toml` 中 `[flags] accept_dns = true`，`[dns_config]` 为空（无 `upstream_dns`、无 split DNS、无静态 hosts），仅有 `[[policy_routes]]`（`github.com`、`opencode.ai`、`*.opencode.ai`、`*.github.com` 路由到 peer `10.10.10.50`），与域名 DNS 上游无关。用户所述配置属实。

| 对照探测（只读） | 结果 |
|---|---|
| 原生 `UdpClient` 直发 DNS 包到 `192.168.10.201:53` / `223.5.5.5:53` | **1–49ms** 正常收到应答（`rcode=0`） |
| `nslookup -timeout=1 -retry=1 et.scmec.vip 10.255.255.254` | 全部 5 次超时，**0 字节回包**；同期日志持续新增 `magic dns resolve timed out timeout=3s` |
| `nslookup et.scmec.vip 192.168.10.201` | **立即返回** A `43.154.13.211` 与 AAAA `240d:c000:...`（开头的一次 2s 超时是 `nslookup` 自行查询服务器 PTR 反向名未应答，不影响正向 A/AAAA 成功） |
| 严格 A/B 对照：相同 DNS 报文下测试 `IP_UNICAST_IF`（optname 31）设为物理接口索引 `8`（大端字节序，与 ET `set_ip_unicast_if` 中 `htonl` 一致），覆盖隐式绑定与显式 `0.0.0.0` 绑定 | 设/不设 `IP_UNICAST_IF=8` 的 5 组测试向 `192.168.10.201`、`223.5.5.5` 查询**全部在 0–18ms 内成功收到回复** |

### 8.3 关键日志铁证：把 §2.3 的推测升级为实锤

关闭 MagicDNS 前，日志中三条告警同时高频持续出现（以下均为 UTC 时间）：

```text
2026-12-25T01:58:45.102Z WARN easytier::instance::dns_server::server_instance: magic dns resolve timed out timeout=3s
2026-12-25T01:58:44.510Z WARN easytier_core::management::full::config_server_status: config-server DNS lookup timed out for underlay exclude host=et.scmec.vip timeout_ms=300
2026-12-25T01:58:58.625Z WARN easytier_core::management::full::web_client: config-server dial candidate failed url=wss://et.scmec.vip/__et_ws/admin error=contextual hickory lookup_ip timed out after 5s, host: et.scmec.vip
2026-12-25T01:58:58.625Z WARN easytier_core::management::full::web_client: failed to connect to config server; retrying error=config-server connection failed for all dial candidates: wss://et.scmec.vip/__et_ws/admin: contextual hickory lookup_ip timed out after 5s, host: et.scmec.vip retry_in_ms=30000
2026-12-25T01:58:46.652Z WARN easytier_core::connectivity::stun::client: lookup host for stun failed host="stun.radiojar.com" error=contextual hickory lookup_ip timed out after 5s, host: stun.radiojar.com
```

这组日志直接证明：
1. **fake_ip 查询确实进入了 MagicDNS 内部解析**：`magic dns resolve timed out` 只在 `resolve_query_inner` 的 `tokio::time::timeout(MAGIC_DNS_RESOLVE_TIMEOUT, snapshot.handle_request(...))` 超时分支打印（`easytier/src/instance/dns_server/server_instance.rs:773-780`）。在实验中它每秒约出现 1 次（累计数千次），即使停止手动 `nslookup` 也持续出现——说明 **Windows 后台系统解析也在持续向 `10.255.255.254` 发问并被拖死**。
2. **超时后走的就是 P0-3 的“零回包静默丢弃”路径**：`resolve_query_inner` 超时返回 `None`（`:780`）→ `easytier-core/src/gateway/magic_dns/packet.rs:271-274` 命中 `Ok(None)` 分支，`metrics.resolve_none.fetch_add(1, ...)` 后直接 `return`，**不向客户端注回任何 DNS 报文（连 SERVFAIL 都没有）**。这与 `nslookup`、原生 `UdpClient` 看到的“0 字节回包、纯超时”100% 吻合。
3. **STUN 域名也全部超时**，证明 contextual 解析故障不是 `et.scmec.vip` 域名单独的问题，而是整条内部解析通道失效。
4. **错误字符串精确锁定代码分支**：报错中的 `contextual hickory lookup_ip timed out after ...` 只出现在 `common/dns.rs:828-831`（对应 `resolve_process_ips` 中 `prefer_physical_bound_dns() == true` 的上下文 hickory 分支 `:841-849`；非上下文回退分支的文案是 `hickory dns lookup_ip timed out after ...`，见 `:871`）。这从字符串层面证明本机执行的就是自建 `contextual_resolver`（`:809-815`）+ `RuntimeDnsIoProvider`。

### 8.4 为什么“上网正常”与“nslookup / config-server 全超时”同时成立（完全不矛盾）

四者走的是三条不同的解析通道：

- **浏览器上网走 Windows `Dnscache`（`getaddrinfo`）**：多宿主并发/故障切换解析器，不经过 ET 内部 hickory，也不死磕单个服务器。它向物理网卡 `以太网` 的 `192.168.10.201` 查询（普通未绑定物理接口的 socket），`192.168.10.201` 毫秒级回包，系统拿到 IP 后 TCP 连接 `43.154.13.211:443` 正常。代价仅是后台发往 `10.255.255.254` 的并行查询在悄悄超时，通常被缓存与并发掩盖。
- **`nslookup` 是单服务器直连工具**：不走 Windows Dnscache 多网卡故障切换，直接向默认服务器发问；由于 `et` 的 `InterfaceMetric = 5` 小于 `以太网` 的 25，默认服务器选中 `10.255.255.254`，于是每次查询都落入 MagicDNS 的 3s 静默丢包黑洞。此外 `et` 网卡带搜索后缀 `et.net`，还会额外产生 `*.et.net` 后缀拼接查询，同样落入黑洞。
- **config-server 与 STUN 走 ET 自建 contextual hickory**：既不走 Windows Dnscache 多网卡切换，又因 `resolver_config()` **未排除 fake_ip** 把 `10.255.255.254` 收进上游池。配合 `num_concurrent_reqs=1`、`timeout=2s`、`attempts=2`（额外重试 2 次共 3 趟，每趟从池头重来）和外层 5s 超时，当 `10.255.255.254` 排在 `192.168.10.201` 前面时，0–2s 第 1 趟问 fake_ip、2–4s 第 2 趟又从 fake_ip 问起、4–5s 第 3 趟未完成即被外层 5s 掐断——**排在后面的物理 DNS 与兜底 DNS（`119.29.29.29`、`223.5.5.5`）在 5s 预算内可能收到 0 个查询**。这是 P0-0 与 P0-3 预算饥饿的精确现场算术。
- **Underlay 排除路由形成自举死锁**：`config_server_status` 为给 config-server 配置物理直连排除路由，以 `timeout_ms=300` 的超短预算查询 `et.scmec.vip`，同样持续超时；同时 `et.scmec.vip` 的 AAAA（`240d:c000:...`）每秒报 `skip underlay IPv6 exclude; no physical default route`，IPv6 underlay 路由也加不上。最终形成“解析不了 config-server 域名 → 连不上 config-server → 无法从远端配置自愈”的闭环。

### 8.5 关闭 MagicDNS 后的验证时间线与关键新发现

用户随后在本机 GUI 中关闭 MagicDNS。日志时间线（UTC）如下：

| UTC 时间（北京时间 = UTC+8） | 事件与日志证据 |
|---|---|
| `2026-12-25T02:16:29.403Z`（10:16:29） | 关闭 MagicDNS 触发实例重建，既有 peer 连接批量断开（`peer connection removed` / `peer removed`） |
| 随后只读检查 | `et` 网卡 IPv4 DNS 变为 `{}`（`10.255.255.254` 已清除；仅恢复 Windows 默认 IPv6 占位 `fec0:0:0:ffff::1..3`，会被 hickory 过滤）；路由表中 `10.255.255.254/32` 已消失；`magic dns resolve timed out` 日志彻底停止 |
| `02:16:46.051Z`（10:16:46） | `CORE: Web client started successfully... server="wss://et.scmec.vip/__et_ws/admin"` |
| `02:16:46.179Z`（10:16:46） | `dialed config server; negotiating session ... resolved_remote_addr: Some(Url { url: "wss://43.154.13.211/" })`——**从启动到解析出 IP 并发起连接仅约 128ms** |
| `02:16:46.357Z`（10:16:46） | `connected to config server (secure tunnel)`（完成 secure upgrade 重拨与握手） |
| `02:16:46.392Z`（10:16:46） | `config-server boot gate evaluated got_heartbeat=true ...`——控制台会话与心跳确认完全正常 |

**关闭 MagicDNS → 控制台立即恢复，反证了“fake_ip 进入系统 DNS 并被 underlay 解析器吸收”这条自举因果链成立**（`contextual_resolver` 每次解析请求级新建，见 `common/dns.rs:823` → `:809-815`，无跨调用旧缓存；`et` 网卡 fake_ip 被清除后，web_client 重启时系统 DNS 列表已不含 `10.255.255.254`）。

#### ⚠️ 关键新发现：关闭 MagicDNS 后，内部 hickory 域名解析仍在持续超时

控制台连上并不意味着内部 DNS 已全部恢复正常。在控制台成功连接（`02:16:46`）之后的 `02:17:35` 至 `02:18:08+`（乃至更晚），日志仍在持续报：

```text
02:17:50.734Z WARN easytier_core::connectivity::stun::client: lookup host for stun failed host="stun.hot-chilli.net" error=contextual hickory lookup_ip timed out after 5s, host: stun.hot-chilli.net
02:17:54.399Z WARN ... lookup host for stun failed host="stun.fitauto.ru" error=contextual hickory lookup_ip timed out after 5s ...
02:17:55.430Z WARN ... lookup host for stun failed host="stun.l.google.com" error=contextual hickory lookup_ip timed out after 5s ...
02:17:56.615Z INFO CORE::INSTANCE::CONNECTION: ... connect to peer error dst="udp://et.scmec.vip:11010" ip_version="Both" error="resolve timeout after 1.999999959s"
02:17:59.618Z INFO CORE::INSTANCE::CONNECTION: ... connect to peer error dst="tcp://et.scmec.vip:11010" ... error="resolve timeout after 1.999999903s"
02:18:08.461Z WARN ... config-server DNS lookup timed out for underlay exclude host=et.scmec.vip timeout_ms=300
```

**为什么控制台能正常用，而这些内部解析还在全挂？**
1. 控制台在实例重建后 `02:16:46.051Z` 启动的瞬间（约 128ms 内）完成了域名解析（此刻新实例 TUN exclude 尚未重新注册或解析走了系统解析器分支，具体窗口时序取决于装配顺序），一旦 WSS 连接建立到具体 IP `43.154.13.211` 并完成 secure upgrade，**后续在这条已建立的长连接上收发数据不再需要做 DNS**，因此可持续保持在线。
2. STUN 探测、手动域名对端重连、underlay exclude 解析都是**每次新建域名解析请求**，走 `prefer_physical_bound_dns() == true`（TUN exclude 仍存在，因为关闭的只是 MagicDNS 而非 TUN）→ `RuntimeDnsIoProvider`。它们全部仍在超时，包括手动对端解析的 `2s` 超时。

**这一发现对根因模型做出了重要收敛（比单纯 fake_ip 污染更深一层）**：
- 在关闭 MagicDNS 后，`read_system_dns_conf()` 收集到的 IPv4 系统 DNS 已经不再包含 `10.255.255.254`（只剩 `192.168.10.201` 及追加的兜底 `119.29.29.29`、`223.5.5.5`），但 `contextual hickory` 查询 `stun.*` 和 `et.scmec.vip` 依然 100% 超时。
- 同时回顾 8.3 节：**MagicDNS 根转发器本身排除了 fake_ip**（`excluded_forward_nameservers`），上游只剩健康的 `192.168.10.201`，却也全部卡到 3s 超时。
- 这两条独立路径的**唯一共同底层组件**就是给 hickory 提供 UDP/TCP socket 的 **`RuntimeDnsIoProvider`**（`common/dns.rs:677-789`）。而绕开 `RuntimeDnsIoProvider` 的普通 `UdpClient` / `Resolve-DnsName` 查同一个 `192.168.10.201` 都是 1–47ms 成功；且 8.2 已证明单独设置 `IP_UNICAST_IF=8` 在普通 socket 上并不导致超时。
- 因此：**`RuntimeDnsIoProvider` 构建/绑定/发包回包链路与 hickory 的集成层在本机存在独立的确定性黑洞缺陷（升级为 P0 级共性底座缺陷）**。之前“根转发器内层 6s 预算叠加导致超 3s”的推测降级为次要可能；主矛盾是**经 `RuntimeDnsIoProvider` 发出的 DNS 查询本身收不到应答**。fake_ip 自举污染（P0-0）和串行预算饥饿（P0-3 前半）在“存在可达上游”的场景下依然会叠加放大故障，但与“所有上游经同一 provider 都收不到回包”必须区分对待。

### 8.6 根治方案优先级更新（在第五章基础上增补/上调）

在原有 A1–A6 / B1–B5 方案不变的前提下，新增并上调以下 P0 级事项：

1. **【新增 P0-A0，最高优先级】修复 `RuntimeDnsIoProvider` 黑洞并内置自检与自动降级**
   - 排查并修复 `bind_udp`/`connect_tcp`（`common/dns.rs:714-789`）经 `create_udp_socket` → `setup_socket2_ext` → `set_ip_unicast_if` 及 `need_protect`（`default_need_protect() = true`）路径与 hickory `NextRandomUdpSocket` 端口绑定（`udp_stream.rs:273-299`，随机本地端口 `1024..=65535`）组合时的丢包点（需 `debug`/`trace` 级日志记录 hickory `send_to` 目标、绑定本地 `local_addr`、`bind_device` 名称与索引，以及 socket 实际收到/超时情况）。
   - 校验 `physical_dns_bind_device` / `find_physical_default` 选出的接口必须是 `OperStatus == Up` 且与目的 IP 实际出接口匹配（当前 `ifcfg/windows.rs:510-567` 主要按 `PrefixLength == 0` 与 `row.Metric` 选路，需显式排除非 Up 接口并核对 `InterfaceMetric`）。
   - **工程兜底（企业级必需）**：自建 hickory 通道必须做周期或失败触发的健康自检（如对已知可靠上游做短探测）；一旦自建物理绑定通道连续失败（如 2 次超时），自动降级到普通 `tokio::net::UdpSocket`（系统路由，不绑 `IP_UNICAST_IF`）或系统 `getaddrinfo`（`lookup_host`），绝不能无限期把 config-server、STUN、underlay exclude 绑死在一条黑洞通道上。
2. **【上调 P0】`resolver_config()` 与 MagicDNS 根转发器对齐 fake_ip 排除策略**
   - `resolver_config()`（`common/dns.rs:498`）读取系统 DNS 后必须**剔除所有已注册的 fake_ip 地址及 TUN 网卡上的 DNS 服务器**（或缓存开启 MagicDNS 前的物理 DNS 快照），根转发器 `build_system_forward_config` 已有排除参数的做法应复用到 underlay 解析器，消除两条路径排除策略不一致的问题。
3. **【保持 P0】超时与 `None` 必须显式回 `SERVFAIL`，收敛预算**
   - 消除 `packet.rs:271-282` 的静默丢弃：超时、队列满、`None`、错误一律构造对应 query ID 的 `SERVFAIL` 注回客户端；内部 hickory 预算收敛到严格小于外层 3s（建议总预算 ≤2.5s），外层 3s 仅作最后兜底。
4. **【保持 P0】Underlay 排除路由与 config-server 连接解耦**
   - `config_server_status` 的 300ms underlay exclude 查询不应依赖自建 hickory 黑洞通道；可使用已缓存的成功解析 IP、系统解析器并发查询或已有 peer/配置下发的静态地址，避免“解析不了控制服务器 IP → 加不上排除路由 → 更解析不了”的循环。
