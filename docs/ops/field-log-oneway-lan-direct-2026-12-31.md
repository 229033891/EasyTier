# 现场日志：LAN 直连单向死链 + Center 超时（2026-12-31）

- Status: **Ops**（现场观察记录；**根因待验收，勿写入 Current 行为断言**）
- 最近审阅：2027-01-01
- 索引：[`../README.md`](../README.md)
- 关联 Roadmap：[`../roadmap/lan-direct-underlay-guard.md`](../roadmap/lan-direct-underlay-guard.md)（同网段直连 / L1 剪枝 + L2 `/32` 钉扎）、[`../roadmap/underlay-exclude-onlink-filter.md`](../roadmap/underlay-exclude-onlink-filter.md)
- 关联 Current：[`../current/underlay.md`](../current/underlay.md)、[`../current/peer-connections.md`](../current/peer-connections.md)、[`../current/high-concurrency-tunnel-stall-2026-11.md`](../current/high-concurrency-tunnel-stall-2026-11.md)（同类日志签名对照；本次**不是**高并发满载场景）

---

## 0. 结论摘要（2026-12-31 更新）

| 项 | 内容 |
|----|------|
| 日志源 | **KWANG** `192.168.11.124`，VIP `10.10.10.16`，`my_peer_id=3835155985` |
| 对端 | **SHDX** OpenWrt `.96`；**FNNAS** Docker 双址 `.105`/`.106`；**DEV** `.101`（代理进 `et` 可接受） |
| 日志异常 | **成立**：握手后 `rx_delta=0`、SPF 剔边、OSPF/Center Timeout |
| **已证实** | KWANG 上 L1 留下 `192.168.10.0/24 → et`；**漏钉** `.105` 时直连 underlay 被抢进 TUN（H1）。手工钉 `.105/32` 后三条均走物理。 |
| **已证实（SHDX）** | 卸载关、11010 在听、到 KWANG 的 `/32` 走 `eth0`、**tcpdump 双向 UDP 有包** → SHDX **不是**「整段 L3/UDP 黑洞」 |
| **已排除** | 高并发饿死控制面；IPv6 exclude 主因；SHDX flow offload；「KWANG 到不了 10 网段」 |
| **未收口** | 钉路由后 **liveness 仍抖**；`remote=.105 resolved=.96` 跨主机映射；**FNNAS Docker 网络模式未查**；Center Timeout 是否独立；KWANG 是否应用层未吃到包 |
| 产品含义 | 支撑 Roadmap「**L1 alone 不够，必须 L2 覆盖全部直连候选 IP**」（含同机多址 `.105`+`.106`）；**不能**仅凭本次就宣称「现网已永久关闭」 |
| 代码补强 | 2026-12-31：**P0/P1/P2 已合入工作区**（双地址排除、拨号前候选 TTL=600s、日志降噪）；**待 KWANG 去掉手工 `/32` 后现网验收** |

详见 §7 / Roadmap [`lan-direct-underlay-guard.md` §12](../roadmap/lan-direct-underlay-guard.md)。

---

## 1. 时间线（压缩）

| 时间 | 事件 |
|------|------|
| 09:07:30 | 连上 `647851807`（UDP→`192.168.10.105`，resolved `…106`）；OSPF initiator 从 `1758046655` 切到 `647851807`；大量 `proxy cidr pruned…` |
| 09:07:30+ | L1 剪枝：`192.168.8.0/22` → `192.168.8.0/23` + **`192.168.10.0/24`**；holes 含本机 `192.168.11.0/24` |
| 09:07:31 | `stop ospf sync session peer_id=1758046655`；开始刷 `skip underlay IPv6 exclude`（`240d:c000:…`） |
| 09:07:33 | `4208714092` pingpong 连续失败关连（`loss≈0.93`，`hold_expired`）；随后「all connections round-trip again」短暂恢复表述 |
| 09:07:34 | `report peers to center … Timeout` |
| 09:07:35 | 对 `4208714092` 取 IP 列表后，另建 TCP→`116.226.122.33` 到 `2596445554`：**握手后同秒拆除**；同时 `192.168.10.96:63045` UDP 入站重建 `4208714092` |
| 09:07:35–39 | `647851807`/`4208714092`：`fast liveness probe` `rx_delta=0` → `degradation sustained` |
| 09:07:36 | `sync_route_info failed … dst=647851807 Timeout` |
| 09:07:40–42 | OSPF：`pricing our edges … out of the local SPF`，集合扩到 `{647851807, 4208714092}` |
| 09:07:44–49 | Center `report` / `get global info` 再 Timeout |
| 全程 | `CORE::FLOW`：`conns=28`，速率约 0.4–0.9 KB/s |

---

## 2. 日志分级（复用口径）

### 2.1 高优先（控制面/直连质量）

| 签名 | 含义 |
|------|------|
| `fast liveness probe: link not round-tripping` + `rx_delta=0` + `tx_delta>0` | 连接对象仍在，**回程丢失或未进本 conn** |
| `degradation sustained, local edge cost will be overridden` | 持续单向 → 准备抬高本地边代价 |
| `pricing our edges to them out of the local SPF` | 本地 SPF **不再选用**这些直连边 |
| `too many consecutive pingpong failures, closing the connection` | 慢路径心跳也失败 → 拆连 |
| `sync_route_info failed … Timeout` | OSPF 同步对端超时（与坏边同源或叠加） |
| `report peers to center` / `get global info … Timeout` | Center 控制面不可达或路径异常 |

### 2.2 中优先（路径抖动）

| 签名 | 含义 |
|------|------|
| 同 peer 关连后秒级换端口重连（如 `64615`→`63045`） | NAT/路径抖或对端重拨 |
| TCP 公网握手后同秒 `PeerConnRemoved` | 重复路径/立即替换/对端拒持；**单独不足以定案** |

### 2.3 低优先 / 噪音（本次勿当主因）

| 签名 | 含义 |
|------|------|
| `proxy cidr pruned by local networks` 高频 | L1 **在工作**；刷屏可降噪，本身不是失败 |
| `skip underlay IPv6 exclude; no physical default route` | 无 IPv6 默认路由，跳过对该 AAAA 的 underlay `/128`；依赖 IPv6 underlay 时才升级 |
| `new_initiator` / `stop ospf sync session` | initiator 拓扑切换，属预期 |

### 2.4 与「高并发停摆」文档的差异

[`high-concurrency-tunnel-stall-2026-11.md`](../current/high-concurrency-tunnel-stall-2026-11.md) 同类签名出现在**满速数据面饿死控制面**时。本窗口 `rate_bytes_per_sec` 仅数百 B/s，**不像**满载饥饿；优先查 **underlay/代理路由抢路** 与 **多网卡回程**。

---

## 3. 最短排查清单（建议按序）

在**本机**（日志源，`192.168.11.124` 侧）与相关对端各执行；结果贴回本文 §5。

### 3.1 确认 L1 之后是否仍覆盖对端 underlay（首选）

日志已给出：

```text
before=…, "192.168.8.0/22", …
after =…, "192.168.8.0/23", "192.168.10.0/24", "192.168.10.101", …
holes=["169.254.0.0/16", "192.168.11.0/24", "10.10.10.0/24"]
```

核对：

1. 对端 underlay 是否落在 **`192.168.10.0/24`**（本窗：`.96` / `.105` / `.106`）——是则与 Roadmap「剪掉本机 `/24` 后仍留下覆盖对端物理 IP」一致。
2. OS 路由表：到 `192.168.10.96`（及 `.105/.106`）的出接口是**物理网卡**还是 **TUN/`et*`**？
3. 是否存在对端 `/32` underlay 排除（L2）：`ip route` / Windows `route print` 查 `192.168.10.96/32` 等是否钉在物理网关/直连。

**临时验证（可回滚）**：在本机临时去掉覆盖 `192.168.10.0/24` 的 proxy/子网代理宣告（或缩小为不含对端物理段的前缀），观察 `fast liveness` / `pricing our edges` 是否在 30s 内消失。

### 3.2 多网卡 / 源地址一致性

本窗同时出现：

- CIDR holes → 本机认为自己在 **`192.168.11.0/24`**
- 出站 TCP 源 **`192.168.11.124`**
- 对端/列表侧出现 **`192.168.10.101`**（需分清是本机还是对端接口列表）

检查：

1. 本机是否双归属（11.x + 10.x）或仅 11.x 经三层到 10.x。
2. UDP 直连实际源 IP：是否与对端回程期望一致（抓包看 request/response 五元组）。
3. Windows：有无「弱主机发送/接收」、策略路由、第三方 VPN 抢默认路由。

### 3.3 对端与 Center

| 检查 | 通过标准 |
|------|----------|
| 本机 ↔ `192.168.10.96:11010`（及 `.105/.106`）UDP/ICMP | 双向通；防火墙放行 |
| 对端 CPU/日志 | 无对端侧同等 `rx_delta=0` 或入向丢包风暴 |
| Center 地址连通 | `report`/`get global info` 不再 Timeout；或确认 Center 进程/端口正常 |
| 本窗 `240d:…` AAAA | 仅当业务依赖 IPv6 underlay/config-server 时再追；否则记为噪音 |

### 3.4 日志侧复现采集（下次窗口）

```text
# 本机连续 60s，保留这些关键字即可对照
fast liveness probe
pricing our edges
too many consecutive pingpong failures
sync_route_info failed
report peers to center
get global info from center
proxy cidr pruned by local networks
skip underlay IPv6 exclude
PeerConnAdded|PeerConnRemoved|new peer connection
```

同时导出：本机 `route` 快照、`ipconfig`/`ip addr`、相关 peer 的 `easytier-cli route`（若可用）。

---

## 4. 假设与证伪状态

| ID | 假设 | 状态 | 备注 |
|----|------|------|------|
| H1 | 代理 CIDR `192.168.10.0/24`（L1 残留）劫持对端 underlay → 单向死链 | **已证实（KWANG）** | `.105` 走 `et`；见 §5.1 |
| H2 | 缺 L2 `/32` underlay 钉扎或钉扎不全 | **部分证实** | `.96`/`.106` 有物理 `/32`；**缺 `.105`**；`.101` 被钉进 `et` |
| H3 | 多网卡源/回程不一致 | **降级** | 主物理口单一 `11.124`；WLAN/`Tailscale` 次要，非本窗主因 |
| H4 | 对端或中间设备丢回程 | **次要/待排除** | 先修抢路后再看 |
| H5 | 高并发出向饿死控制面 | **否** | 本窗吞吐极低 |
| H6 | IPv6 exclude 跳过导致主故障 | **否** | 故障边为 IPv4 |
| H7 | Center Timeout 为独立故障 | **待分** | 公网 `/32` 排除已在表；修好直连边后再观察 |

---

## 5. 后续记录（验收填空）

| 日期 | 操作 | 结果 |
|------|------|------|
| 2026-12-31 | 日志初判 + 本文建档 | 见 §0–§4 |
| 2026-12-31 | KWANG（`192.168.11.124`）`Find-NetRoute` / `route print` | **H1 证实、H2 部分证实**，见 §5.1 |
| 2026-12-31 | 管理员 `New-NetRoute` 钉 `192.168.10.105/32` → `192.168.11.1` / `以太网` | **路由侧验证通过**（见 §5.2）；liveness 日志待贴 |
| | 根因定案 / 是否回写 Roadmap 验收勾选 | |

### 5.1 KWANG 路由取证（2026-12-31）

主机：`KWANG`，物理 `以太网`=`192.168.11.124/24` gw=`192.168.11.1`；overlay `et`=`10.10.10.16/24`。另有 Tailscale（`169.254.83.107`）、断开的 OpenVPN TAP。

| 目的 | 实际出接口 | NextHop / 前缀 | 判定 |
|------|------------|----------------|------|
| `192.168.10.96` | **以太网** | `192.168.11.1`，`/32` | L2 underlay 排除已生效 |
| `192.168.10.106` | **以太网** | `192.168.11.1`，`/32` | 同上 |
| `192.168.10.105` | **`et`** | `192.168.10.0/24` on-link（metric 9000） | **代理 CIDR 劫持 underlay** |
| `192.168.10.101` | **`et`** | `192.168.10.101/32` on-link | 代理主机路由进 TUN（非物理） |

相关活动路由摘录：

- `192.168.8.0/23` → `et`（L1 剪枝后的 `/22` 残留）
- `192.168.10.0/24` → `et`（L1 留下的对端 LAN 代理段）
- `192.168.10.96/32`、`192.168.10.106/32`、`192.168.10.201/32`、若干公网 `/32` → 物理网关（排除正常）
- **缺** `192.168.10.105/32` 物理排除 → 直连拨 `.105` 时进 TUN → 与日志中 `647851807`（remote `.105`→resolved `.106`）单向死链同构

结论：不是「完全没有 L2」，而是 **L2 未覆盖全部直连候选 underlay**；只要候选落在 `192.168.10.0/24` 且无更长 `/32` 排除，就会被 `et` 抢走。

### 5.2 临时 `/32` 钉扎后（KWANG）

```text
DestinationPrefix : 192.168.10.105/32
InterfaceAlias    : 以太网
NextHop           : 192.168.11.1
RouteMetric       : 1
```

`route print 192.168.10.105` 可见该活动路由。`ping` 仍报 **TTL=63**：在 `11.x → 11.1 → 10.x` 三层转发下，对端若初始 TTL=64，回程减 1 后为 63，**属物理跨网段正常现象**，不能再单独当作「仍走隧道」的证据；以 `Find-NetRoute` 出接口为准。

待确认：钉扎后 EasyTier 日志中针对 `647851807` / `.105` 的 `fast liveness` / `pricing our edges` 是否收敛。

### 5.3 钉扎后日志（09:16:44–09:17:01）— **未收敛**

- 仍有：`sync_route_info … 647851807 Timeout`、`pricing … {647851807}`、两 peer pingpong 拆连、Center Timeout。
- `4208714092` 仍走 `192.168.10.96`（本有物理 `/32`）却继续 `rx_delta=0` → **不能单用「漏钉 .105」解释全部**。
- 异常映射：关连/重连时出现  
  `remote_addr=udp://192.168.10.105:11010` 且 **`resolved_remote_addr=udp://192.168.10.96:11010`**  
  （`.105` 拨号却落到 `.96`）。另有一条到 `.106` 的 conn 同时拆掉。
- 09:17:01 重连：一条到 `.106`（resolved `.106`），一条到 `.105`（resolved 仍为 **`.96`**）；initiator 又切回 `647851807`。
- `1758046655` 曾 `round-trips again`（RTT~195ms），说明中继/远端边未全死。

下一步：核对 `.96/.105/.106` 是否同机多址或网关改写；对端防火墙/UDP 11010；Center 独立连通性。

### 5.4 ping/tracert（KWANG，钉 `.105` 之后）

- `tracert`：`.96` / `.105` / `.106` 均为 `11.124 → 192.168.11.1 → 目标`（两跳），**三者终点不同** → 不是同机多址糊成一个 IP。
- ICMP ping 全通，TTL=63（经 `11.1` 的正常跨网段）。
- 本机 `arp -a` 无 `.96/.105/.106` 条目属预期（跨三层，ARP 只见网关侧）。
- 注：用户一次 `foreach` 未加 `;`，`Find-NetRoute` 被当成 `Write-Host` 参数未执行，路由表需重采。

**阶段性判断**：KWANG→对端的 **ICMP/L3 物理路径正常**；ET 仍挂 → 优先查 **UDP 11010 双向**、对端防火墙、以及应用层 `resolved=.96 while remote=.105` 的候选选择，而不是再怀疑「到不了 10 网段」。

### 5.5 节点身份（用户确认）

| IP | 主机 | 备注 |
|----|------|------|
| `192.168.10.96` | **SHDX**（**OpenWrt**） | peer `4208714092`；KWANG 物理 `/32` 已正确仍单向死链 |
| `192.168.10.105` | **FNNAS**（ET **Docker**） | 与 `.106` **同机双地址**；peer `647851807`；曾漏 L2，已手工钉 |
| `192.168.10.106` | **FNNAS**（同上） | KWANG 物理 `/32` 本就有 |
| `192.168.10.101` | **DEV** | 代理主机路由进 `et` |
| `192.168.11.124` | **KWANG** | 日志源；VIP `10.10.10.16`；`.96/.105/.106` 现均 `以太网→11.1` |

含义：

1. 日志里对 `647851807` 同时拨 `.105` 与 `.106` = 正常（FNNAS 双栈 IPv4）。
2. `remote=.105` 且 **`resolved=.96`(SHDX)** 跨主机，**不正常**——需在 FNNAS/SHDX 侧查 Docker/DNAT/监听地址，或确认是否日志串连。
3. SHDX 在「已有物理排除」下仍死链 → 下一刀在 **SHDX（OpenWrt 流量卸载 / UDP）与 FNNAS（Docker 网络模式）**，不是再改 KWANG `192.168.10.0/24` alone。见 [`openwrt-node-runbook.md`](./openwrt-node-runbook.md)（**ping 通 ≠ 隧道通**）。
4. 2026-12-31：KWANG 上 `.96/.105/.106` 均已确认 `以太网 → 192.168.11.1`。
5. 2026-12-31 SHDX：ImmortalWrt 25.12.1；`ET-core` 宿主机监听 `0.0.0.0:11010/udp`；**flow_offloading 已为 0**；`ip route get 192.168.11.124` → `via 192.168.10.1 dev eth0`，ping KWANG 通。卸载假设对本窗 **否**。
6. 2026-12-31 SHDX 深查：
   - 路由：`192.168.11.124/32`（及 `.249`）已钉 `via 10.1 dev eth0`；**无** `192.168.11.0/24 → et`。
   - fw4：`udp dport 11010 accept`（`easytier_tcp_udp`）存在。
   - `tcpdump -ni eth0 … host 192.168.11.124`：**双向 UDP 可见**（`.96:11010 ↔ .11.124:57165` 及 `.11.124:11010 ↔ .96:57791`）；同窗 `.10.201↔KWANG` 也正常。
   - 形态：SHDX→KWANG 大包多、KWANG→SHDX 多为 length 28；**不是「SHDX 发不出去 / 整段黑洞」**。
   - 下一步：KWANG 侧同步抓包（包是否进网卡/是否进错 `et`）；**FNNAS Docker**；KWANG 进程是否在收。

定案后：只更新绑定 Roadmap 勾选与本文 §5；**未过验收不得写入 `docs/current/` 新行为**（见 [`doc-update-after-task.md`](./doc-update-after-task.md) §1）。

---

## 7. 可对外陈述的结论（基于已取证）

### 7.1 可以下的结论

1. **初始日志窗口确有控制面/直连异常**（单向 liveness、剔边、OSPF/Center 超时），不是纯噪音。
2. **KWANG 存在代理 CIDR 与 LAN 直连冲突**：L1 剪枝后仍装 `192.168.10.0/24 → et`；在缺少更长 `/32` underlay 排除时，对 FNNAS `.105` 的拨号会进 TUN——与 [`lan-direct-underlay-guard`](../roadmap/lan-direct-underlay-guard.md)「L1 alone 不够」**同构且已在本机路由表证实**。
3. **L2 覆盖不完整**：同一 FNNAS 的 `.106` 已有物理 `/32`，`.105` 曾缺失；同机多址时必须**每个** underlay 候选都钉排除。
4. **SHDX（OpenWrt）本窗不是主锅**：卸载已关、监听正常、回程 `/32` 正确、网卡上 UDP 双向可见。
5. **ICMP/tracert 通不能证明 ET 直连健康**（跨网段 TTL=63 也正常）；要以 `Find-NetRoute` / 抓包 / liveness 为准。

### 7.2 还不能下的结论

1. **「只修 KWANG `.105` 排除即可恢复」**——钉上后日志仍抖，说明还有第二因素（FNNAS Docker、KWANG 收包路径、或其它 peer/中继状态）。
2. **`resolved_remote_addr=.96` 而 `remote=.105` 的机制**——尚未用代码路径+对端配置钉死。
3. **Center Timeout 的独立根因**——可能是坏边连带，也可能是 center 自身。
4. **FNNAS Docker 是否错误暴露 11010**——尚未取 `NetworkMode`/端口映射证据。

### 7.3 建议动作（工程 / 运维）

| 优先级 | 动作 |
|--------|------|
| P0 产品 | L2 underlay 排除必须覆盖 **全部** 直连候选 IP（含同机多址），不能只钉「当前 default_conn」的一个地址 |
| P0 运维 | KWANG 临时保留 `.105/32`（或等价）直至发版；验收时看 liveness 是否收敛 |
| P1 取证 | FNNAS：`docker inspect` NetworkMode + UDP 11010 映射 |
| P1 取证 | KWANG 侧与 SHDX 同步抓包，确认大包是否进物理栈并被 ET 读到 |
| P2 | Center 单独连通性；清理日志噪音（cidr prune / IPv6 exclude 刷屏） |

---

## 8. FNNAS Docker / Center（P2 运维清单）

FNNAS 上 ET 跑在 **Docker** 时，直连失败优先核对：

```bash
docker ps --format 'table {{.Names}}\t{{.Ports}}\t{{.Status}}'
docker inspect "$NAME" --format 'NetworkMode={{.HostConfig.NetworkMode}}'
docker port "$NAME"
```

| 期望 | 风险 |
|------|------|
| `host` 网络，或明确 `11010:11010/udp`（及 TCP） | bridge 未映射 UDP → 握手/单向死 |
| 宿主机 `netstat -ulnp \| grep 11010` 有监听 | 仅容器内网 IP 在听 |

Center Timeout：先确认 center 主机/端口可达；KWANG 路由表对 center 公网 IP 应有物理 `/32`。修好 LAN 直连后再观察是否仍 Timeout。

## 6. Changelog

- 2027-01-01：代码补强——UDP SACK **拒绝跨主机 IP 重绑**（无 hole-punch 观察时）；`close_peer_conn` 只走 `notify_close`（去重关连 WARN）；TCP hole-punch 预期超时不再经 `instrument(err)` 升 ERROR。现网仍待验收。
- 2026-12-31：根据现网片段建档；分级日志 + 最短排查清单 + 假设表；关联 LAN 直连加固 Roadmap。
- 2026-12-31：KWANG 路由取证 → H1 证实、H2 部分证实（`.105` 无物理 `/32`，落入 `et` 上 `192.168.10.0/24`）。
- 2026-12-31：SHDX tcpdump 双向 + 路由/防火墙正常；§0/§7 收口「可下 / 不可下」结论。
- 2026-12-31：代码 P0/P1/P2（双地址排除、拨号前候选、日志降噪）；§8 Docker/Center 清单；**现网验收未做**。

