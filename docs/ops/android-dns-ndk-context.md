# Android：hickory 系统 DNS 与 ndk-context

## Status

- Status: **Ops**
- 最近审阅：2026-12-20
- 索引：[`../README.md`](../README.md)
- 相关：[`android-startup-auto-stop.md`](./android-startup-auto-stop.md)、[`ci-failure-log.md`](./ci-failure-log.md)

---

## 1. 现象（2.7.14 回归）

安装 2.7.14 后，在**等待系统 VPN 授权 / 首次 DNS** 时 App 进程直接消失（非 `shutdown withdrawal`）。2.7.13 正常。Windows 不受影响。

日志侧有时能看到配置服 dial timeout；真正杀进程的是 Release `panic = abort`。

---

## 2. 根因

`hickory-resolver` **0.26** 在 Android 上实现 `read_system_conf` 时调用 `ndk_context::android_context()`。
Tauri **≤2.11** 不会初始化 `ndk-context` → `expect("android context was not initialized")` → **abort**。

升级路径：`8023c180`（hickory 0.25 → 0.26）进入 2.7.14。

---

## 3. 代码策略（企业级热修 + 能力恢复）

| 层 | 行为 |
|----|------|
| **安全网** | 未安装 ndk-context 时**不**调用 `read_system_conf`，改用内置 fallback；预安装阶段只 `warn!` 一次 |
| **能力恢复** | GUI `MainActivity.onCreate`（`super` 之后）与 JNI `EasyTierJNI.installAndroidNdkContext` 安装 Application Context；Context 转为 **JNI global ref** 并在进程内保活，不用 native 调用返回即失效的 local ref |
| **幂等 / 防 panic** | `install_android_ndk_context` 内部互斥 + READY 原子发布，只调用一次 `ndk_context::initialize_android_context`；Activity 重建、重复调用均被忽略，不再触发 `ndk-context` 二次初始化断言 |
| **可刷新（不 panic）** | 安装后 `reload_global_dns_resolver()` 在锁外构建新 resolver；构建失败返回 `false`、保留旧 resolver 并打 error，不在 JNI 边界 `expect`/panic |
| **优先级** | 系统 DNS 优先；内置/env fallback 追加在后（`UserProvidedOrder`），仅作后备 |
| **可配置** | 环境变量 `ET_DNS_FALLBACK_SERVERS`（逗号分隔 IP）覆盖内置公共 DNS |

内置默认：DNSPod `119.29.29.29` + AliDNS `223.5.5.5`（偏大陆可达）。海外 / 企业环境优先走系统 DNS（安装 ndk-context 后）；需要覆盖 fallback 时设 `ET_DNS_FALLBACK_SERVERS`（如 `1.1.1.1,8.8.8.8`）。

---

## 4. 现场验收

1. 新包装上后连 VPN：进程不应消失。
2. 同进程内触发 Activity 重建（旋转、字体/深色切换、退后台重进）：进程不应消失，重复 `initNdkContext` 被忽略。
3. 设备配置内网/公司 DNS 时，连接后内网域名应由系统 DNS 优先解析；公网域名正常；`ET_DNS_FALLBACK_SERVERS` 仅作后备。
4. 日志（日志初始化后可见）：期望 `android ndk-context installed; system DNS lookups enabled`；安装后读取失败应见
   `android system DNS read failed after ndk-context install; using built-in fallback resolvers`。
   注意：启动早期日志可能早于 GUI logger 初始化而不可见，以行为验收（进程不消失、解析正常）为准；若持续只见预安装 fallback warn，查 `initNdkContext` / `installAndroidNdkContext` 是否被调用。
5. 与「自动停实例」区分：本条是 **FATAL / 进程没了**；自动停见 [`android-startup-auto-stop.md`](./android-startup-auto-stop.md)。

---

## 5. 后续（未做）

- 升到 **Tauri ≥2.12** 前先确认框架是否已自行初始化 `ndk-context`：若已初始化，需跳过本仓显式初始化（`ndk-context 0.1.1` 二次初始化会触发断言），仅保留安全网与 resolver 刷新。
- MagicDNS / 配置服超时另案（网络策略），与 abort 无关。
