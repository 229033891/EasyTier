# Web 控制台前后端 / API 协议与端口：现状与收敛建议

Status: Ops
最近审阅：2026-12-28
范围：`easytier-web` 控制台（前端 + REST API）、config server、节点接入端口；不含节点间数据面细节（仅列相关默认端口）。

## 1. 结论摘要

- **术语约定**：本文把 **Web 前端 + REST API + config server** 统称为**控制台服务端（Console Server）**，即 `easytier-web` 这一个进程；三块共享进程与后端数据，但监听端口/协议/服务对象相互独立。节点 `easytier-core` 不属于控制台服务端。
- **控制台前端与 API 已经同进程、同端口**（`embed` 构建），不存在独立的前端端口；协议是 **HTTP/1.1 over TCP**，没有 UDP。
- **config server 服务端支持 `udp` / `ws` / `api-ws`**（`tcp` 已从服务端与客户端移除）；`wss` 只是客户端侧 scheme，TLS 由 nginx / Cloudflare 终结后再转本机 `ws`。`api-ws`（形态 B）把 config server 的 WebSocket 直接挂在 API HTTP 监听器的 `/__et_ws/<token>` 上，**不再单独开端口**。
- **代码默认（已落地）**：API / embed UI **`22020`**；config 默认 **`api-ws`**（仅 API 口 `/__et_ws/<token>`，**无**独立 config UDP/TCP）。
- **现网实际**：公网 `443`（nginx）→ `127.0.0.1:22021` 控制台；源站已按 `api-ws` 迁移（`tcp` 协议已移除，若仍传 `tcp` 会启动失败）；`22021` 对公网可达需收紧。
- **建议目标**：公网只保留 **443/TCP**；`easytier-web` 只监听 loopback API 口；节点统一 `wss://…/__et_ws/<token>`。

## 2. 现状：代码支持 vs 现网实际

### 2.1 控制台（前端 + REST API，`easytier-web`）

| 项目 | 代码默认 / 支持 | 现网实际 | 说明 |
|---|---|---|---|
| API 监听地址 | `--api-server-addr`（`ET_API_SERVER_ADDR`），默认 `0.0.0.0` | `0.0.0.0`（公网 `22021` 实测返回 200） | 建议改为 `127.0.0.1`，只让 nginx 访问 |
| API 端口 | `--api-server-port` / `-a`（`ET_API_SERVER_PORT`），默认 **`22020`** | **`22021`** | 现网仍为 `22021`；新装应对齐代码默认 `22020` 或经 Nginx 只暴露 443 |
| 传输协议 | **TCP 上的 HTTP/1.1**（axum），无 UDP | 同左 | 浏览器侧由 nginx 提供 HTTPS（HTTP/2 可选） |
| 前端静态资源 | `embed` 构建时与 API 共用端口 | 与 API 共用 `22021` | 不存在独立前端端口 |
| 独立前端端口 | `--web-server-port` / `-l`（`ET_WEB_SERVER_PORT`），默认不启用 | 未启用 | 仅当显式指定且与 API 端口不同时才会另起监听 |
| 前端 API 地址 | `/api_meta.js` 注入 `--api-host`（`ET_API_HOST`）；未配置则前端用 `location.origin` | 现网 `api_meta.js` 为 `https://et.scmec.vip/`（说明启动时传了 `--api-host`） | 同源部署应去掉该参数（`et.scmec.us.ci` CF 反代已于 2026-12-28 下线） |
| API 路由 | `/api/v1/*`（如 `/api/v1/auth/login`、`/api/v1/devices`、`/api/v1/summary` 等） | 同左 | 前端资源：`/`、`/assets/*`、`/api_meta.js` |
| 会话 Cookie | `HttpOnly`、`SameSite=Lax`，`Secure` 由环境开关控制 | 经 HTTPS 访问 | 跨站（如 `us.ci` 页面调 `vip` API）时 Cookie 不会携带，会登录失败；`et.scmec.us.ci` 反代已下线，现为 `et.scmec.vip` 同源访问 |
| 本地前端开发 | Vite 默认 `5173`，`/api` 与 `/api_meta.js` 代理到 `http://localhost:22020`（`API_BASE_URL` 可覆盖） | — | 仅开发用 |

### 2.2 config server（节点接入配置下发）

| 项目 | 代码默认 / 支持 | 现网实际 | 说明 |
|---|---|---|---|
| 端口 | `--config-server-port` / `-c`（`ET_CONFIG_SERVER_PORT`），默认 `22020` | **`22020`** | 与 API 端口相互独立 |
| 服务端协议 | `--config-server-protocol` / `-p`（`ET_CONFIG_SERVER_PROTOCOL`），默认 **`api-ws`**；仍可显式 `udp`/`ws`（大小写不敏感，`api_ws` 为别名） | 现网已迁至 `api-ws`；`tcp` 已移除（传 `tcp` 启动会报错） | `api-ws` 复用 API 监听端口（`/__et_ws/<token>`）；队列满时返回 503 |
| `api-ws`（形态 B） | 挂载在 API HTTP 监听器上的 WS 路由，路径 `/__et_ws/<token>`，免浏览器会话鉴权（节点用 token 握手） | 待启用 | 默认即此形态；nginx `location /` 透传 Upgrade 即可 |
| `wss` | **不是服务端监听协议** | — | 由 nginx / CF 在 443 终结 TLS，再反代到本机 `ws`/`api-ws` |
| 客户端 scheme | 推荐 **`wss://` / `ws://`**（GUI 仅展示这两项）；`udp://` 为旧用法 | 旧节点可能仍为 `udp://`；`tcp://` 已不支持 | path 最后一段为 token；`ws`/`wss` 单段 path 会自动补 `/__et_ws/` |
| 客户端降级 | **无**自动协议降级（不再试 `udp`/`tcp`） | — | 主 URL 失败即按重连策略重试同一 URL |
| 心跳 | 约 3.5s 一次（`ET_HEARTBEAT_MIN_RESPONSE_MS` 默认 3500） | — | 可覆盖 CF 免费版约 100s 的 WS 空闲断开 |

### 2.3 入口与反代层（现网）

| 入口 | 端口 / 协议 | 后端目标 | 备注 |
|---|---|---|---|
| `https://et.scmec.vip` | 443/TCP，TLS（`*.scmec.vip` 通配符），HTTP/2 | nginx → `http://127.0.0.1:22021` | 80 只做 301 与 `/.well-known`；已定义 `$connection_upgrade` |
| ~~`https://et.scmec.us.ci`~~ | 已下线（2026-12-28） | — | 原为 CF 橙云 + Worker `et-proxy` → 源站 443；Worker、路由、DNS CNAME、HTTP→HTTPS 重定向规则均已删除，域名不解析（NXDOMAIN） |
| `cs.scmec.us.ci` | 22020/TCP+UDP，灰云 A 记录 | 直连源站 `43.154.13.211` | 仅换域名，不经 CF、不隐藏源站 |
| `et.scmec.vip:22021` | TCP（公网可达） | `easytier-web` API | **绕过 nginx/CF 的暴露面，需收紧** |
| `et.scmec.vip:22020` | UDP（`tcp` 监听已随协议移除） | config server | 节点直连，不经 nginx/CF |

### 2.4 节点侧相关端口（仅列默认，便于区分）

| 端口 | 协议 | 用途 |
|---|---|---|
| 11010 | TCP + UDP | 节点默认 P2P 监听基准端口 |
| 11011 | UDP（WireGuard）/ TCP（WebSocket） | `wg` / `ws` 默认端口（基准 +1） |
| 11012 | TCP | `wss` / `quic` 默认端口（基准 +2） |
| 15888 | TCP | 本机 RPC portal，默认 `127.0.0.1:15888` |

## 3. 现状问题与风险

1. **22021 对公网暴露**：实测 `http://et.scmec.vip:22021/` 直接返回 200，可绕过 nginx/CF 的 TLS、WAF、限流与审计；应立即改为只监听 `127.0.0.1` 或由防火墙阻断。
2. **端口/协议认知易混**：旧文档可能仍写 `11211`；代码默认 API 已是 **`22020`**，现网过渡口是 **`22021`**；需在运维文档中固定口径。
3. **`--api-host` 注入绝对地址**：导致多域名访问必须依赖 Worker 重写，且 `us.ci` 调 `vip` API 属跨站，会话 Cookie 不生效（`et.scmec.us.ci` 反代已于 2026-12-28 下线，此问题随同源部署消除）。
4. **config server 仍有裸 UDP 22020 兜底**：企业网络常封非标端口和 UDP；`ws/wss` 走 443 更标准、更易穿防火墙，但客户端对 `ws/wss` 没有自动降级，需保留 UDP 兜底或后续补降级逻辑（裸 `tcp` 监听已移除，不再作为兜底）。
5. **缺少 L7 治理**：`/api/` 未单独限流/禁缓存；`/api_meta.js` 若被缓存会导致 API 地址变更后客户端指向旧地址。

## 4. 建议的目标架构

```
公网 443/TCP（HTTPS，TLS 由 nginx 终结；80 仅 301）
  ├── /                     → 前端静态资源（embed）
  ├── /api/v1/*             → REST API
  ├── /api_meta.js          → 不再注入绝对地址（同源）
  └── /__et_ws/<token>      → config server WS 隧道（形态 B，同一进程）
        │
        └─ nginx → 127.0.0.1:22020（easytier-web，仅本机监听）
                 └─ axum：HTTP 控制台 + `/__et_ws/<token>` WebSocket 升级

```

| 链路 | 目标协议 | 目标端口 |
|---|---|---|
| 浏览器 → nginx | HTTPS（HTTP/1.1 / HTTP/2） | 443/TCP |
| nginx → `easytier-web` | HTTP/1.1（loopback） | `127.0.0.1:22020` |
| 浏览器 → 控制台 API | HTTPS REST（同源相对路径） | 443/TCP |
| 节点 → config server | `wss://`（HTTP/1.1 Upgrade over TLS） | 443/TCP |
| nginx → config server | `ws`（loopback，同一 axum 监听器） | 同 API 口 |

说明：`wss` 是 RFC 6455 标准协议，握手就是标准 HTTPS 请求 + `Upgrade`，在只放行 443 的企业网络中通常比裸 TCP/UDP 22020 更容易通过。**不建议**把 config server 重写为纯 REST 轮询/SSE：它是长连接双向会话（服务端主动下发 revision、客户端上报心跳/状态），改造量大且失去实时性；除非合规明确禁止 `Upgrade`。

### 4.1 协议 / 端口能否合并

| 组合 | 能否合并到同一端口 | 说明 |
|---|---|---|
| 控制台 HTTP/HTTPS + config server `ws`/`wss` | **可以** | 都是 HTTP/1.1（WS 是 `Upgrade`），可按路径分流：`/`、`/api/v1/*` 走控制台，`/__et_ws/*` 走 WS 隧道；对外统一 443 |
| config server 裸 `tcp` | **已移除** | 服务端与客户端均不再支持 `tcp`；历史实现下裸协议不是 HTTP，也不能与 443 合并 |
| 控制台 HTTP/HTTPS + config server `udp` | **不可以** | UDP 与 TCP 是不同传输层；同端口号可共存（如 `udp`+`ws` 都绑 22020），但这是两个传输层端口，不是“合并” |
| config server `udp` + `ws` 同端口号 | **可以（同号不同层）** | `-p udp,ws` 允许：22020/UDP 走裸协议，22020/TCP 走 WS |
| 控制台服务端与节点 P2P 端口（11010 等） | **不相关** | 11010/11011 等监听在节点上，不在控制台服务器上；控制台只暴露 443（+可选 22020/UDP） |

### 4.2 三种整合形态

| 形态 | 公网端口 | 内部监听 | 改动 | 评价 |
|---|---|---|---|---|
| **A. nginx 路径分流（过渡）** | 仅 **443/TCP** | 如 `127.0.0.1:22021`（控制台 HTTP）、`127.0.0.1:22020`（config `ws`） | 源站 `-p udp,ws` + nginx `/__et_ws/`；节点改 `wss://` | 零代码，但需两个内部口；已被 B 取代 |
| **B. 进程内单端口（代码整合，已实现，默认）** | 仅 **443/TCP** | 仅 `127.0.0.1:22020`（axum 同时提供 HTTP 与 `/__et_ws/` 升级） | `-p api-ws`（或 `udp,api-ws` 保留 UDP 兜底），`easytier-web` 不再单独监听 config TCP | 最干净：一个进程一个监听端口；**代码默认** |
| **C. 保留裸 UDP（不推荐长期）** | 443 + 22020/UDP | 例如 `127.0.0.1:22021`（API）、`22020`（config `udp`） | 无 | 端口多、UDP 常被封、暴露面大；仅作迁移过渡或受限网络兜底（`tcp` 选项已移除） |

**推荐最终形态**：对外只开 **443/TCP**（80 仅做 301 与 ACME，或交给 CF/自动跳转）；控制台服务端内部只监听 loopback（形态 A 两个、形态 B 一个）；config server 以 `wss` 为主，`udp` 仅在需要兼容受限网络时保留 22020/UDP，全部节点迁移完成后关闭。

### 4.3 是否去掉 UDP 22020，只用 `ws/wss`

在形态 B（`-p api-ws`）下，**去掉 UDP 会更简单**，且是推荐终态：

- **收益**：`easytier-web` 只监听 1 个端口（`127.0.0.1:22020`），`-c/--config-server-port` 不再绑定任何 socket；防火墙/安全组只放行 443/TCP；运维只需维护一条 `wss://` 链路与一份 nginx 配置；诊断页只检查 API 端口。
- **代价**：节点只剩 `wss` 一条链路，`config_server_scheme_alternate` 目前不做 `ws/wss → udp` 自动降级，遇到禁止 `Upgrade`/WS 的网络会直接失联，只能手工切换节点配置；另外 CF 免费版对 WS 空闲约 100s 断开，依赖节点 3.5s 心跳保活（已满足）。
- **建议节奏**：迁移期用 `-p udp,api-ws` 保留 UDP 22020 兜底，同时让新旧节点并存；全部节点改为 `wss://` 并稳定运行后改为 `-p api-ws`，关闭 22020（UDP 不再监听，独立 `ws` 也已不需要）。若确定所有节点网络都允许 443 WS，可一开始就 `-p api-ws`。`tcp` 协议已从服务端与客户端删除，不作为迁移选项。

### 4.4 最小 nginx 参考配置

```nginx
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 443 ssl;
    http2 on;   # nginx < 1.25.1 改用 `listen 443 ssl http2;`
    server_name et.scmec.vip;
    # ssl_certificate / ssl_certificate_key 略

    location / {
        proxy_pass http://127.0.0.1:22020;   # 形态 B：前端 + API + /__et_ws 同一端口
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_buffering off;
        proxy_read_timeout 86400s;
    }
}
```

说明：`X-Forwarded-For` 仅在来源是受信代理（loopback/私网，见 `TRUSTED_PROXIES`）时被 config server 采信，用于会话展示与 GeoIP；`proxy_buffering off` 与长 `proxy_read_timeout` 是 WS 隧道长连接所需。（若未来再次接入 Cloudflare 橙云回源，同样需透传 `/__et_ws/*` 与 `Upgrade`。）

## 5. 改造清单

### P0（安全，立即）

1. 启动参数改为只监听本机：
   ```bash
   easytier-web-embed --api-server-addr 127.0.0.1 --api-server-port 22020
   ```
2. 去掉 `--api-host` / `ET_API_HOST`，让 `/api_meta.js` 不再注入绝对地址，前端默认走 `location.origin`。
3. 防火墙/安全组只放行 443（及 80 跳转/证书续期），关闭 API 端口（22020）对外入站（仅 loopback 监听）。
4. 验证：
   ```bash
   ss -lntp | grep -E '22020|22021|11211'
   curl -sS -o /dev/null -w '%{http_code}\n' https://et.scmec.vip/
   curl -sS --max-time 5 http://et.scmec.vip:22020/   # 期望超时/拒绝
   curl -sS --max-time 5 http://et.scmec.vip:22021/   # 旧过渡口，期望超时/拒绝
   ```

### P1（nginx 与前端收敛）

- `location /api/`：关闭缓存，加 `limit_req` 限流，保留 `X-Forwarded-*` 与真实 IP 头。
- `location /assets/`：`expires 1y; Cache-Control: public, immutable`。
- `/api_meta.js`：`Cache-Control: no-store`。
- 确认生产会话 Cookie 为 `Secure; HttpOnly; SameSite=Lax`。
- `et.scmec.us.ci` 的 CF 反代已于 2026-12-28 下线，无需再维护 Worker 重写；去掉 `--api-host` 后仅需 `et.scmec.vip` 同源访问。

### P2（config server 收敛到 443，形态 B 已实现）

1. 源站启动参数改为 `-p api-ws`（推荐，仅单端口）；需要 UDP 兜底时用 `-p udp,api-ws`。不要同时再传 `ws`（独立的 22020 TCP 监听已不需要）。`-p api-ws` 时 `-c/--config-server-port` 不再绑定任何 socket。
2. nginx **无需新增 location**：现有 `location /` 把 `/`、`/api/v1/*`、`/__et_ws/*` 一并反代到 `127.0.0.1:22020`，且已透传 `Upgrade`/`Connection`、关闭缓冲、读超时 86400s；只需确认 upstream 使用 `proxy_http_version 1.1`（现有配置已满足，WebSocket 不支持 h2c 上游）。
3. 节点改为 `-w wss://et.scmec.vip/__et_ws/<token>`（`et.scmec.us.ci` 反代已下线，不再作为兼容入口）。
4. 所有节点切换完成后，关闭 22020 公网；如使用 `-p api-ws`，22020/TCP 与 22020/UDP 都不再监听。
5. 诊断页 `config_server_protocol` 会把 `api-ws` 归一化为 `ws` 与实际监听比对，`config_server_port` 检查期望 API 端口；`config_server_listening` 显示 `ws`。

> 已知取舍：节点 token 位于 URL path（`/__et_ws/<token>`），nginx/CF 访问日志会记录路径；需在 nginx 日志或日志采集侧脱敏，或限制访问日志留存。

### P3（可选代码增强）

- [x] 默认已去掉 config UDP；客户端无 `ws/wss → udp` 自动降级。
- 支持逗号分隔的多个 config-server URL 做显式 failover。

## 6. 验收清单

- [ ] `ss -lntp` 显示 `easytier-web` 只监听 `127.0.0.1:22020`，无 `0.0.0.0:22020`
- [ ] 公网 `22020` 不可达（仅 loopback / nginx 反代）；旧过渡口 `22021` 与旧默认 `11211` 未监听
- [ ] `https://et.scmec.vip/` 返回控制台，`/api/v1/*` 正常，`/api_meta.js` 不含硬编码 `https://et.scmec.vip`
- [ ] ~~`https://et.scmec.us.ci/` 与 `et.scmec.vip` 行为一致~~（该反代已于 2026-12-28 下线，此条作废）
- [ ] 响应头含 `Strict-Transport-Security`、`X-Content-Type-Options`、`Referrer-Policy`
- [ ] （P2 后）`wss://.../__et_ws/<token>` 可接入，心跳稳定；默认 `-p api-ws` 时无独立 config UDP/TCP 监听；诊断页协议/端口检查通过

## 7. 代码锚点

- `easytier-web/src/main.rs`：`api_server_port` / `api_server_addr` / `web_server_port` / `api_host` / `config_server_port` / `config_server_protocol`；`ConfigServerProtocol` / `parse_config_server_protocols`（`udp|ws|api-ws`；`tcp` 已移除）；`add_config_server_listeners`
- `easytier-web/src/config_server_ws.rs`：`/__et_ws/*` axum 路由、`EmbeddedWsListener`（通道式 `SocketListener`）、axum `Message` ↔ `ZCPacket` 适配
- `easytier/src/tunnel/websocket.rs`：`resolve_ws_remote_url` / `ws_tunnel_info`（独立 ws 监听与内置路由共用 XFF/Trusted-Proxy 与 TunnelInfo 逻辑）
- `easytier-web/src/restful/admin_diagnostics.rs`：`normalize_protocol_list`（`api-ws` → `ws`）、`expected_config_server_ports`
- `easytier-web/src/restful/mod.rs`：`/api/v1/*` 路由；`config_server_ws::router` 在鉴权层之后合并；`into_make_service_with_connect_info`
- `easytier-web/frontend/src/modules/api-host.ts`：`api_meta.api_host` 优先，否则 `location.origin`
- `easytier-web/frontend/vite.config.ts`：开发代理 `/api`、`/api_meta.js` → `http://localhost:22020`
- `easytier-core/src/management/full/web_client.rs`：`config_server_dial_candidates`（无协议降级；仅 sticky 排序）
- `easytier-core/src/connectivity/protocol/mod.rs`：`protocol_port_offset` / `protocol_default_port`
