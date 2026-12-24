# EasyTier 部署脚本

## Status

- Status: **Ops**
- 最近审阅：2026-10-11（补充控制台默认文件日志 `./logs` + warn / 关闭方式）
- 索引：[`../README.md`](../README.md)

一键安装 / 更新 / 备份 / 恢复自托管控制台与节点。**默认全程交互式**，无需记忆命令行参数。

脚本位置：

- `script/install.sh` — 安装入口（独立，不调用 `update.sh`）
- `script/update.sh` — 升级入口（独立，不调用 `install.sh`）
- `script/et-ops-common.sh` — 二者共用的函数库（被 source，不是互相调用）

配套静态检查：`script/check-install.sh`。

总方案（GitHub 产物 / Docker / 升级清单）：[`../roadmap/github-release-install.md`](../roadmap/github-release-install.md)。

**Docker Compose**（NAS / 容器；[`docker-up.sh`](../../script/docker-up.sh) 自动建目录 + 启动）：[`docker-compose-deploy.md`](./docker-compose-deploy.md)。

## 远程一键安装（VPS，推荐，无需 clone）

只需拉 `install.sh`（缺失时会再拉 `et-ops-common.sh`），二进制从 [Releases](https://github.com/229033891/EasyTier/releases) 下载；**不必** `git clone` 完整仓库：

```bash
curl -fsSL "https://github.com/229033891/EasyTier/raw/main/script/install.sh" | sudo bash -s install
```

无 TTY 时默认 core 轻量模式。可选：已有本地仓库时再执行 `sudo bash script/install.sh`（交互主菜单见下）。

## 主菜单（可选，需本地脚本）

```bash
# 仅当你已有仓库或已下载 script/ 时
sudo bash script/install.sh
```

可选：安装、更新、备份、恢复、健康检查、状态、卸载。安装过程中会交互询问：

- 部署模式（server 控制台 / client 节点 / core 轻量）
- **控制台域名**（server/client 必填，无默认值）
- 端口、备份、防火墙
- **NAT / 出口转发**（可选，默认关闭）
- **下载源**（自动 / 直连 GitHub / 国内镜像）

脚本固定从 [229033891/EasyTier Releases](https://github.com/229033891/EasyTier/releases)
拉取最新包（包名 `ET-linux-<arch>-<tag>.zip`）。

## NAT / 出口节点转发（可选）

本机作为其他节点上网出口时开启。默认**关闭**；交互安装会询问，或：

```bash
sudo bash script/install.sh install --mode core --auto --enable-nat
# 指定 WAN 网卡（默认自动取默认路由出口）
sudo bash script/install.sh install --mode core --auto --enable-nat --nat-wan eth0
```

开启后脚本会：

1. 持久化 `net.ipv4.ip_forward=1`（`/etc/sysctl.d/99-easytier-forward.conf`）
2. 安装幂等脚本 `ET-nat.sh` + `ET-nat.service`（MASQUERADE / FORWARD，comment=`ET-NAT`）
3. 为 ET-core 打开 `--enable-exit-node` 与 `--proxy-forward-by-system`（core 模式同时写入配置）
4. 若 UFW/firewalld 已启用，尽量放宽转发 / masquerade（不替代云安全组）

卸载时会尝试移除 NAT 规则与 `ET-nat.service`。健康检查会在已开启时校验 `ip_forward` 与 MASQUERADE。

## 默认端口（Server）

| 端口 | 协议 | 用途 |
|------|------|------|
| 22020 | TCP | Web 控制台 / API（本机，或经 Nginx 反代）；默认 `api-ws` 同口提供 `/__et_ws/<token>` |
| 443 | TCP | Web 控制台 + `wss` 配置下发（Nginx HTTPS 反代时对外） |
| 11010 | UDP/TCP | 节点 P2P 组网 |
| 11011 | UDP/TCP | WireGuard / WebSocket（本机节点或 core 默认 listeners） |
| 11012 | TCP | WebSocket Secure（本机节点或 core 默认 listeners） |

防火墙：默认 `api-ws` 不另开 config UDP；经 Nginx 时对外放行 443 即可。本机节点 / core 时额外放行 11011、11012。

### 控制台文件日志（server 模式）

`easytier-web` **默认**把 warn+ 滚动日志写到进程工作目录下的 `logs/`（约最多 4×100MB）。控制台「运行日志」页可切换「文件」来源按时间/级别/关键字查看。

| 项 | 默认 | 覆盖 |
|----|------|------|
| 目录 | `./logs`（相对**启动时 cwd**） | `--file-log-dir` / `ET_WEB_FILE_LOG_DIR`（生产建议绝对路径） |
| 级别 | `warn` | `--file-log-level` / `ET_WEB_FILE_LOG_LEVEL` |
| 关闭 | — | `--file-log-level off` |
| 目录不可写 | 自动降级为仅内存环，**不**阻断启动 | 修权限或改目录 |

systemd / 脚本安装时请确认 unit 的 `WorkingDirectory`（或显式传绝对 `--file-log-dir`），否则相对 `logs/` 可能落在意外路径。Docker Compose 见 [`docker-compose-deploy.md`](./docker-compose-deploy.md)（已挂 `/app/data/logs`）。设计细节：[`../roadmap/web-console-log-persistence.md`](../roadmap/web-console-log-persistence.md)。

服务端默认 `--config-server-protocol api-ws`（API 口 `/__et_ws/<token>`，无独立 config UDP）。Client 使用 `wss://host/__et_ws/<token>`（经 Nginx 443）或本机 `ws://127.0.0.1:22020/__et_ws/<token>`。

安装时可选择 **Nginx HTTPS 443 反代**（脚本仅配置 EasyTier `--api-host` 与防火墙，
**不自动生成 Nginx 配置**）。须手动部署 Nginx，例如：

```nginx
# 全局（若宝塔已有 0.websocket.conf 可省略）
# map $http_upgrade $connection_upgrade { default upgrade; '' close; }

server {
    listen 443 ssl http2;
    server_name et.example.com;   # 改成你的域名

    # ssl_certificate     /path/to/fullchain.pem;
    # ssl_certificate_key /path/to/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:22020;   # 控制台 + /__et_ws 同口（api-ws）
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_buffering off;
        proxy_read_timeout 86400s;
    }
}
```

宝塔可将上述内容放到 `/www/server/panel/vhost/nginx/<域名>.conf`。
默认 **api-ws**：节点走 `wss://域名/__et_ws/<token>`（经 Nginx 443），**不必**再对公网放行 22020。仅在显式启用 `udp`/`tcp`/`ws` 独立 config 口时才需直连对应端口。

```bash
# 自动化示例（Nginx 仍须手动部署）
sudo bash script/install.sh install --mode server --auto \
  --public-host et.example.com \
  --nginx-https-proxy yes
```

Client 节点使用 **接入密钥**（原称接入 Token；默认 `admin`，可在 Web「接入密钥」页管理），不是登录用户名：

```bash
sudo bash script/install.sh install --mode client --auto \
  --server-host et.example.com \
  --config-token admin
# 有 Nginx HTTPS 时脚本会写成 wss://et.example.com/__et_ws/admin
```

也可直接粘贴完整 URL：

```bash
sudo bash script/install.sh install --mode client --auto \
  --server-host 'wss://et.example.com/__et_ws/admin'
# 旧用法（仅服务端仍开 udp 时）：udp://et.example.com:22020/admin（tcp:// 已移除）
```
## 常用操作

```bash
# 升级 —— 推荐远程一键（无需 clone），见下文；有本地脚本时也可用：
sudo bash script/update.sh
# 或
sudo bash script/install.sh update

sudo bash script/install.sh backup
sudo bash script/install.sh restore
sudo bash script/install.sh healthcheck
sudo bash script/install.sh status
sudo bash script/install.sh uninstall
```

`update` / `restore` / `uninstall` 在终端下会二次确认；`restore` 有多份备份时可从列表选择。

## 升级（update.sh）

`script/update.sh` 与 `install.sh` **互不调用**；二者各自 `source et-ops-common.sh`，
固定从 [Releases](https://github.com/229033891/EasyTier/releases) 拉最新包。
（`install.sh update` 仅调用库内函数，不会 exec `update.sh`。）

### 远程一键升级（推荐，无需 clone）

管道执行：只拉 `update.sh`（必要时再拉 `et-ops-common.sh`），再升级本机 `/opt/easytier` 二进制；**不下载、不覆盖本地仓库**：

```bash
# 非交互（已装机器常用）
curl -fsSL "https://github.com/229033891/EasyTier/raw/main/script/update.sh" | sudo bash -s -- --auto

# 交互确认 / 选下载源
curl -fsSL "https://github.com/229033891/EasyTier/raw/main/script/update.sh" | sudo bash -s --
```

国内拉 raw 较慢时，可用镜像拉取脚本（二进制下载仍可在脚本内选「自动」）：

```bash
curl -fsSL "https://ghfast.top/https://raw.githubusercontent.com/229033891/EasyTier/main/script/update.sh" \
  | sudo ET_COMMON_URL="https://ghfast.top/https://raw.githubusercontent.com/229033891/EasyTier/main/script/et-ops-common.sh" \
    bash -s -- --auto
```

说明：

- `curl | bash` 无真实脚本路径时，会从 GitHub 拉 common 到临时文件再 source，用完删除。
- 若本地已有旧版 `~/EasyTier/script/et-ops-common.sh`，管道方式**不会**误用它。
- 强制始终用远端 common：`ET_FORCE_REMOTE_COMMON=1`。

### 本地仓库升级（可选）

仅当你已经 clone 过仓库、想用磁盘上的脚本时：

```bash
cd ~/EasyTier && git pull && sudo bash script/update.sh --auto
```

远程一键与本地升级都会做：

1. 检测已安装角色（server / client / core）
2. 备份 `et.db`（若存在）
3. 停止服务 → 下载 `ET-linux-<arch>-<tag>.zip` → 替换二进制
4. 按原角色重写 systemd（与 install 一致，含 NAT 的 `--enable-exit-node` 等）
5. 若曾开启 NAT：刷新 `ET-nat.service`（从 `install-options.env` / 运行态恢复）
6. 健康检查

可选参数（与 install 对齐）：

```bash
sudo bash script/update.sh --auto
sudo bash script/update.sh --enable-nat          # 强制保留/刷新 NAT
sudo bash script/update.sh --configure-firewall  # 刷新本机防火墙放行
sudo bash script/update.sh --public-host et.example.com
```

## 下载源（国内）

安装或更新时会询问下载源，一般选 **1) 自动** 即可：

1. **自动（推荐）** — 先直连 GitHub，失败再试 ghfast / ghproxy
2. **仅直连 GitHub** — 适合海外 VPS
3. **ghfast.top 镜像**
4. **ghproxy 镜像**
5. **自定义镜像前缀**

也可通过环境变量预设（跳过下载源询问）：

```bash
export GH_PROXY="https://ghfast.top/"
sudo -E bash script/install.sh install
```

## 自动化（CI / 脚本）

须显式指定域名，无默认值：

```bash
sudo bash script/install.sh install --mode server --auto --public-host console.example.com
sudo bash script/install.sh install --mode client --auto --server-host console.example.com
sudo bash script/install.sh restore --file /path/to/backup.tar.gz --auto
```

## 静态检查

```bash
bash script/check-install.sh
```
