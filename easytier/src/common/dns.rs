use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};
#[cfg(feature = "dns-resolver")]
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Context;
use async_trait::async_trait;
use easytier_core::host::dns::{DnsQuery, DnsRecordResolver, DnsResolver, DnsSrvRecord};
use easytier_core::socket::SocketContext;
#[cfg(feature = "dns-resolver")]
use hickory_net::runtime::{RuntimeProvider, TokioRuntimeProvider, iocompat::AsyncIoTokioAsStd};
#[cfg(feature = "dns-resolver")]
use hickory_proto::rr::RData;
#[cfg(feature = "dns-resolver")]
use hickory_resolver::config::{LookupIpStrategy, NameServerConfig, ResolverConfig, ResolverOpts};
#[cfg(feature = "dns-resolver")]
use hickory_resolver::system_conf::read_system_conf;
#[cfg(feature = "dns-resolver")]
use hickory_resolver::{Resolver, TokioResolver};
#[cfg(all(feature = "dns-resolver", target_os = "android"))]
use parking_lot::Mutex as ParkingMutex;
#[cfg(feature = "dns-resolver")]
use parking_lot::RwLock as ParkingRwLock;
use tokio::net::lookup_host;
#[cfg(feature = "dns-resolver")]
use tokio::net::{TcpStream, UdpSocket};
#[cfg(feature = "dns-resolver")]
use tokio::sync::Semaphore;

use super::error::Error;
#[cfg(feature = "dns-resolver")]
use super::ifcfg::{IfConfiger, IfConfiguerTrait, physical_default_lookup_supported};
use super::netns::NetNS;
#[cfg(feature = "dns-resolver")]
use crate::{
    socket::{tcp::create_tcp_socket, udp::create_udp_socket},
    socket_protector::native_socket_protection_available,
};
#[cfg(feature = "dns-resolver")]
use easytier_core::socket::{NetNamespace, tcp::TcpBindOptions, udp::UdpBindOptions};

/// TUN ifnames that must not be used as the DNS bind device (exit `/0` lives there).
#[cfg(feature = "dns-resolver")]
static DNS_TUN_EXCLUDES: RwLock<BTreeSet<String>> = RwLock::new(BTreeSet::new());

#[cfg(feature = "dns-resolver")]
static PHYSICAL_DNS_IF_CACHE: RwLock<BTreeMap<IpAddr, (Instant, String)>> =
    RwLock::new(BTreeMap::new());

/// Single-flight flag for background physical-ifname refresh (stale-while-revalidate).
#[cfg(feature = "dns-resolver")]
static PHYSICAL_DNS_IF_REFRESHING: AtomicBool = AtomicBool::new(false);

/// Bumped whenever the physical-ifname cache is intentionally invalidated
/// (TUN exclude register/unregister). Background refresh must not store into
/// a generation that is newer than the one it started with.
#[cfg(feature = "dns-resolver")]
static PHYSICAL_DNS_IF_CACHE_EPOCH: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "dns-resolver")]
const PHYSICAL_DNS_IF_CACHE_TTL: Duration = Duration::from_secs(5);

/// Consecutive contextual / physically-pinned DNS failures before we stop
/// binding `IP_UNICAST_IF` and prefer system `getaddrinfo` + unpinned hickory.
///
/// Field reproduction: pinned sockets can blackhole while plain OS-routed UDP
/// to the same upstream still answers in milliseconds. Two misses are enough to
/// open the breaker without thrashing on a single transient timeout.
#[cfg(feature = "dns-resolver")]
const PHYSICAL_DNS_IO_FAILURE_THRESHOLD: u32 = 2;

/// How long physical pinning stays disabled after the breaker opens.
#[cfg(feature = "dns-resolver")]
const PHYSICAL_DNS_IO_DEGRADE_TTL: Duration = Duration::from_secs(30);

#[cfg(feature = "dns-resolver")]
#[derive(Debug, Default)]
struct PhysicalDnsIoGate {
    consecutive_failures: u32,
    /// When `Some`, physically pinned DNS IO is considered unhealthy until this
    /// instant; sockets fall back to unpinned OS routing and process lookups
    /// prefer system DNS.
    degraded_until: Option<Instant>,
}

#[cfg(feature = "dns-resolver")]
static PHYSICAL_DNS_IO_GATE: RwLock<PhysicalDnsIoGate> = RwLock::new(PhysicalDnsIoGate {
    consecutive_failures: 0,
    degraded_until: None,
});

/// Test / diagnostic counter: how many times the breaker has opened.
#[cfg(feature = "dns-resolver")]
static PHYSICAL_DNS_IO_TRIP_COUNT: AtomicU32 = AtomicU32::new(0);

/// Whether underlay DNS sockets should still pin to a physical iface.
///
/// Returns `false` while the circuit breaker is open (degraded window).
#[cfg(feature = "dns-resolver")]
fn physical_dns_io_should_pin() -> bool {
    let gate = PHYSICAL_DNS_IO_GATE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    !matches!(gate.degraded_until, Some(until) if Instant::now() < until)
}

#[cfg(feature = "dns-resolver")]
fn note_physical_dns_io_success() {
    let mut gate = PHYSICAL_DNS_IO_GATE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if gate.consecutive_failures != 0 || gate.degraded_until.is_some() {
        tracing::info!("physical-bound DNS IO recovered; re-enabling iface pin");
    }
    gate.consecutive_failures = 0;
    gate.degraded_until = None;
}

#[cfg(feature = "dns-resolver")]
fn note_physical_dns_io_failure() {
    let mut gate = PHYSICAL_DNS_IO_GATE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Already degraded: keep the window from being extended by every parallel
    // timeout so recovery probes can resume after the original TTL.
    if gate
        .degraded_until
        .is_some_and(|until| Instant::now() < until)
    {
        return;
    }
    gate.consecutive_failures = gate.consecutive_failures.saturating_add(1);
    if gate.consecutive_failures < PHYSICAL_DNS_IO_FAILURE_THRESHOLD {
        return;
    }
    gate.consecutive_failures = 0;
    gate.degraded_until = Some(Instant::now() + PHYSICAL_DNS_IO_DEGRADE_TTL);
    PHYSICAL_DNS_IO_TRIP_COUNT.fetch_add(1, Ordering::Relaxed);
    tracing::warn!(
        degrade_ttl = ?PHYSICAL_DNS_IO_DEGRADE_TTL,
        "physical-bound DNS IO circuit open; falling back to OS routing / system DNS"
    );
}

#[cfg(all(feature = "dns-resolver", test))]
fn reset_physical_dns_io_gate() {
    let mut gate = PHYSICAL_DNS_IO_GATE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *gate = PhysicalDnsIoGate::default();
    PHYSICAL_DNS_IO_TRIP_COUNT.store(0, Ordering::Relaxed);
}

/// Serialize breaker unit tests that mutate the process-wide gate.
#[cfg(all(feature = "dns-resolver", test))]
static PHYSICAL_DNS_IO_GATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Single `NameServerPool` trip deadline (`ResolverOpts::timeout`).
///
/// Hickory treats this as the **whole-pool** deadline for one attempt, not a
/// per-server budget. Keep it short so a silent UDP blackhole cannot starve
/// later upstreams / the outer wall-clock timeout.
#[cfg(feature = "dns-resolver")]
pub(crate) const HICKORY_REQUEST_TIMEOUT: Duration = Duration::from_millis(800);

/// Extra full-pool retries via `RetryDnsHandle` (`ResolverOpts::attempts`).
///
/// `0` = one pool trip only. Non-zero values restart from server index 0 and
/// multiply blackhole cost under `UserProvidedOrder`.
#[cfg(feature = "dns-resolver")]
pub(crate) const HICKORY_RETRY_ATTEMPTS: usize = 0;

/// How many nameservers to query in parallel within one pool trip.
#[cfg(feature = "dns-resolver")]
pub(crate) const HICKORY_CONCURRENT_REQS: usize = 2;

/// Outer wall-clock budget for a single underlay / process `lookup_ip`.
///
/// Sized above one [`HICKORY_REQUEST_TIMEOUT`] with margin for A+AAAA and
/// fallback work — not a multiple of `attempts` (those are disabled).
#[cfg(feature = "dns-resolver")]
pub(crate) const HICKORY_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Register a TUN device so desktop DNS sockets bind to the physical default instead.
#[cfg(feature = "dns-resolver")]
pub fn register_dns_tun_exclude(ifname: impl Into<String>) {
    let ifname = ifname.into();
    if ifname.is_empty() {
        return;
    }
    DNS_TUN_EXCLUDES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(ifname);
    invalidate_physical_dns_if_cache();
}

/// Drop a TUN device from the DNS bind exclude set (device gone / failed).
#[cfg(feature = "dns-resolver")]
pub fn unregister_dns_tun_exclude(ifname: &str) {
    DNS_TUN_EXCLUDES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(ifname);
    invalidate_physical_dns_if_cache();
}

/// Clear the physical-ifname cache and bump the epoch so in-flight background
/// refreshes cannot restore a stale / pre-invalidate result.
#[cfg(feature = "dns-resolver")]
fn invalidate_physical_dns_if_cache() {
    PHYSICAL_DNS_IF_CACHE_EPOCH.fetch_add(1, Ordering::AcqRel);
    *PHYSICAL_DNS_IF_CACHE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = BTreeMap::new();
}

#[cfg(feature = "dns-resolver")]
fn dns_tun_excludes() -> BTreeSet<String> {
    DNS_TUN_EXCLUDES
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Resolve the physical egress ifname for underlay-bound DNS sockets toward
/// `server_addr` (keyed by destination IP so per-destination routes differ).
///
/// Fresh cache hits return immediately. Expired entries are served as stale
/// while a single background refresh runs (stale-while-revalidate), so DNS
/// socket binds never wait on a route lookup after the first successful fill.
/// Cold start (no cache) still awaits the lookup.
#[cfg(feature = "dns-resolver")]
async fn physical_dns_bind_device(server_addr: SocketAddr) -> Option<String> {
    let target_ip = server_addr.ip();
    let want_v4 = server_addr.is_ipv4();
    let stale = {
        let cache = PHYSICAL_DNS_IF_CACHE
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.get(&target_ip).map(|(at, name)| (*at, name.clone()))
    };

    if let Some((at, name)) = stale.as_ref() {
        if at.elapsed() < PHYSICAL_DNS_IF_CACHE_TTL {
            return Some(name.clone());
        }
        // TTL expired: return stale immediately and refresh in the background.
        spawn_physical_dns_if_refresh(target_ip, want_v4);
        return Some(name.clone());
    }

    let epoch = PHYSICAL_DNS_IF_CACHE_EPOCH.load(Ordering::Acquire);
    let found = lookup_physical_dns_ifname_for_target(target_ip, want_v4).await;
    match found {
        Some(name) => {
            // Only cache if excludes did not change while we looked up.
            if PHYSICAL_DNS_IF_CACHE_EPOCH.load(Ordering::Acquire) == epoch {
                store_physical_dns_if_cache(target_ip, name.clone());
            }
            Some(name)
        }
        None => {
            // Stale is from the current epoch only (`invalidate_physical_dns_if_cache`
            // clears the map when excludes change). Falling back to a stale physical
            // interface keeps queries off a TUN `/0` that may swallow them.
            let fallback = stale.map(|(_, name)| name);
            if fallback.is_some() {
                tracing::debug!(
                    %target_ip,
                    "physical route lookup failed; keeping the stale physical interface"
                );
            }
            fallback
        }
    }
}

#[cfg(feature = "dns-resolver")]
fn store_physical_dns_if_cache(target_ip: IpAddr, name: String) {
    let mut cache = PHYSICAL_DNS_IF_CACHE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.len() >= 256 && !cache.contains_key(&target_ip) {
        cache.retain(|_, (at, _)| at.elapsed() < PHYSICAL_DNS_IF_CACHE_TTL);
        if cache.len() >= 256 {
            cache.clear();
        }
    }
    cache.insert(target_ip, (Instant::now(), name));
}

/// Clears [`PHYSICAL_DNS_IF_REFRESHING`] when the background refresh task ends
/// (including panic / cancellation), so a stuck flag cannot disable SWR forever.
#[cfg(feature = "dns-resolver")]
struct PhysicalDnsIfRefreshGuard;

#[cfg(feature = "dns-resolver")]
impl Drop for PhysicalDnsIfRefreshGuard {
    fn drop(&mut self) {
        PHYSICAL_DNS_IF_REFRESHING.store(false, Ordering::Release);
    }
}

/// Kick a single-flight background refresh of the physical DNS bind ifname.
///
/// Intentionally **global** single-flight (one route lookup at a time, even though
/// the cache is keyed per target IP): when several upstream targets expire in the
/// same window, one background task refreshes one target and callers for the other
/// targets keep serving their stale entries this round, then trigger their own
/// refresh on a subsequent lookup once `PHYSICAL_DNS_IF_REFRESHING` clears. This
/// trades slightly delayed refresh of secondary targets for bounded Win32 load.
#[cfg(feature = "dns-resolver")]
fn spawn_physical_dns_if_refresh(target_ip: IpAddr, want_v4: bool) {
    if PHYSICAL_DNS_IF_REFRESHING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let epoch = PHYSICAL_DNS_IF_CACHE_EPOCH.load(Ordering::Acquire);
    tokio::spawn(async move {
        let _guard = PhysicalDnsIfRefreshGuard;
        let found = lookup_physical_dns_ifname_for_target(target_ip, want_v4).await;
        if PHYSICAL_DNS_IF_CACHE_EPOCH.load(Ordering::Acquire) != epoch {
            tracing::debug!(
                %target_ip,
                "background physical DNS route refresh discarded; cache was invalidated"
            );
            return;
        }
        if let Some(name) = found {
            store_physical_dns_if_cache(target_ip, name);
        } else {
            tracing::debug!(
                %target_ip,
                want_v4,
                "background physical DNS route refresh found nothing; keeping stale cache"
            );
        }
    });
}

/// Pick a physical egress ifname toward a specific DNS server IP.
///
/// Windows resolves routes toward `target_ip` (excluding **all** TUN interfaces
/// in one pass) so multi-homed hosts pick the NIC that actually reaches the
/// resolver. Other platforms, or Windows lookup misses, fall back to the
/// physical default-route selection.
#[cfg(feature = "dns-resolver")]
async fn lookup_physical_dns_ifname_for_target(target: IpAddr, want_v4: bool) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let excludes = dns_tun_excludes();
        let exclude_list: Vec<String> = excludes.iter().cloned().collect();
        let ifcfg = IfConfiger {};
        match ifcfg
            .find_physical_route_for_target(target, &exclude_list)
            .await
        {
            Ok(Some(route)) if !excludes.contains(&route.ifname) => {
                tracing::debug!(
                    %target,
                    ifname = %route.ifname,
                    ifindex = route.ifindex,
                    "selected physical DNS egress interface for target"
                );
                return Some(route.ifname);
            }
            Ok(Some(route)) => {
                tracing::debug!(
                    %target,
                    ifname = %route.ifname,
                    "target route returned an excluded interface; using default route fallback"
                );
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    %target,
                    %err,
                    "target physical DNS route lookup failed; using default route fallback"
                );
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = target;
    lookup_physical_dns_ifname(want_v4).await
}

/// Pick a physical default ifname that is not in the TUN exclude set.
///
/// Platform `find_*_physical_default` accepts **one** exclude name. When several
/// TUNs are registered (or the first exclude misses because the adapter is not
/// yet visible), the returned route may still be a TUN — retry by feeding that
/// ifname back as the next platform exclude until a non-excluded iface appears
/// or the same excluded iface repeats (stuck).
#[cfg(feature = "dns-resolver")]
async fn lookup_physical_dns_ifname(want_v4: bool) -> Option<String> {
    let excludes = dns_tun_excludes();
    let ifcfg = IfConfiger {};
    let mut prefer_v4 = want_v4;
    let mut platform_exclude = excludes.iter().next().cloned().unwrap_or_default();
    let mut rejected = BTreeSet::new();
    loop {
        let route = if prefer_v4 {
            ifcfg
                .find_ipv4_physical_default(&platform_exclude)
                .await
                .ok()
                .flatten()
        } else {
            ifcfg
                .find_ipv6_physical_default(&platform_exclude)
                .await
                .ok()
                .flatten()
        };
        let Some(route) = route else {
            // No IPv6 default: reuse the IPv4 physical iface on dual-stack hosts.
            if !prefer_v4 {
                prefer_v4 = true;
                platform_exclude = excludes.iter().next().cloned().unwrap_or_default();
                rejected.clear();
                continue;
            }
            return None;
        };
        if excludes.contains(&route.ifname) {
            // Ask the platform to skip this TUN on the next pass. `insert`
            // returning false means we already rejected this name and the
            // platform keeps handing it back (e.g. adapter invisible to the
            // exclude lookup) — stop rather than spin.
            if !rejected.insert(route.ifname.clone()) {
                return None;
            }
            platform_exclude = route.ifname;
            continue;
        }
        return Some(route.ifname);
    }
}

#[cfg(feature = "dns-resolver")]
fn prefer_physical_bound_dns() -> bool {
    !dns_tun_excludes().is_empty()
}

/// Env override for built-in fallback resolvers (appended after system DNS
/// when available). Comma-separated IPs, e.g. `1.1.1.1,8.8.8.8`. Invalid
/// entries are skipped.
#[cfg(feature = "dns-resolver")]
pub const DNS_FALLBACK_SERVERS_ENV: &str = "ET_DNS_FALLBACK_SERVERS";

/// Built-in public resolvers used when system DNS cannot be read, or appended
/// after system DNS servers as fallback when both are available.
///
/// Default (DNSPod + AliDNS) favors mainland reachability; overseas / enterprise
/// deployments should prefer system DNS (after Android ndk-context init) or set
/// [`DNS_FALLBACK_SERVERS_ENV`].
#[cfg(feature = "dns-resolver")]
pub fn get_default_resolver_config() -> ResolverConfig {
    if let Some(from_env) = resolver_config_from_fallback_env() {
        return from_env;
    }
    ResolverConfig::from_name_servers(vec![
        NameServerConfig::udp("119.29.29.29".parse().unwrap()),
        NameServerConfig::udp("223.5.5.5".parse().unwrap()),
    ])
}

#[cfg(feature = "dns-resolver")]
fn parse_fallback_servers(raw: &str) -> Vec<IpAddr> {
    let mut servers = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.parse::<IpAddr>() {
            Ok(ip) => servers.push(ip),
            Err(err) => {
                tracing::warn!(
                    server = part,
                    %err,
                    env = DNS_FALLBACK_SERVERS_ENV,
                    "ignoring invalid DNS fallback server"
                );
            }
        }
    }
    servers
}

#[cfg(feature = "dns-resolver")]
fn fallback_config_from_env_value(raw: Option<&str>) -> Option<ResolverConfig> {
    let servers: Vec<_> = parse_fallback_servers(raw?)
        .into_iter()
        .map(NameServerConfig::udp)
        .collect();
    if servers.is_empty() {
        None
    } else {
        Some(ResolverConfig::from_name_servers(servers))
    }
}

#[cfg(feature = "dns-resolver")]
fn resolver_config_from_fallback_env() -> Option<ResolverConfig> {
    let raw = std::env::var(DNS_FALLBACK_SERVERS_ENV).ok();
    fallback_config_from_env_value(raw.as_deref())
}

#[cfg(all(feature = "dns-resolver", target_os = "android"))]
static ANDROID_NDK_CONTEXT_READY: AtomicBool = AtomicBool::new(false);

/// Serializes first-time `ndk-context` installation (its initializer asserts it
/// is only called once); READY is published afterwards with Release ordering.
#[cfg(all(feature = "dns-resolver", target_os = "android"))]
static ANDROID_NDK_INSTALL_LOCK: ParkingMutex<()> = ParkingMutex::new(());

#[cfg(all(feature = "dns-resolver", target_os = "android"))]
static ANDROID_DNS_FALLBACK_WARNED: AtomicBool = AtomicBool::new(false);

/// Install the Android application `Context` for crates that need JNI
/// (hickory-resolver 0.26 `read_system_conf`).
///
/// Idempotent and thread-safe: only the first call installs the context;
/// repeated calls (e.g. Activity recreation) are ignored. Call after the Rust
/// library is loaded and before the first DNS lookup.
///
/// # Safety
/// - `java_vm` must be a valid JNI `JavaVM*` for the lifetime of the process.
/// - `context` must be a JNI **global reference** (created through
///   `NewGlobalRef`) to an Android `Context` valid for the process lifetime.
///   Local references die when the native call returns and must not be passed
///   here; callers must keep the global reference alive for the process.
#[cfg(all(feature = "dns-resolver", target_os = "android"))]
pub unsafe fn install_android_ndk_context(
    java_vm: *mut std::ffi::c_void,
    context: *mut std::ffi::c_void,
) {
    if java_vm.is_null() || context.is_null() {
        tracing::error!(
            vm_null = java_vm.is_null(),
            context_null = context.is_null(),
            "refusing to install android ndk-context with null JNI pointer"
        );
        return;
    }
    if ANDROID_NDK_CONTEXT_READY.load(Ordering::Acquire) {
        tracing::debug!("android ndk-context already installed; ignoring repeated install");
        return;
    }
    let _install_guard = ANDROID_NDK_INSTALL_LOCK.lock();
    if ANDROID_NDK_CONTEXT_READY.load(Ordering::Acquire) {
        tracing::debug!("android ndk-context already installed; ignoring repeated install");
        return;
    }
    // SAFETY: caller guarantees process-lifetime VM/global-ref pointers, and
    // the mutex + READY check ensure `initialize_android_context` (which
    // asserts it is called only once) runs at most once in this process.
    ndk_context::initialize_android_context(java_vm, context);
    ANDROID_NDK_CONTEXT_READY.store(true, Ordering::Release);
    tracing::info!("android ndk-context installed; system DNS lookups enabled");
    if !reload_global_dns_resolver() {
        tracing::error!(
            "android ndk-context installed, but global DNS resolver reload failed; previous resolver kept"
        );
    }
}

#[cfg(all(feature = "dns-resolver", target_os = "android"))]
fn warn_android_dns_fallback_once(reason: &str) {
    if ANDROID_DNS_FALLBACK_WARNED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
        .is_ok()
    {
        tracing::warn!(
            %reason,
            fallback_env = DNS_FALLBACK_SERVERS_ENV,
            "android system DNS unavailable; using built-in fallback resolvers (install ndk-context at startup to restore system DNS)"
        );
    }
}

/// Read the platform system resolver configuration, if available.
///
/// On Android, hickory-resolver 0.26 calls `ndk_context::android_context()`,
/// which panics when the host never initialized `ndk-context` (Tauri ≤2.11
/// does not). Release builds use `panic = "abort"`, so an uninitialized
/// context aborts the process on first DNS / MagicDNS start. We only call
/// `read_system_conf` after [`install_android_ndk_context`]; otherwise we
/// fall back to [`get_default_resolver_config`] (2.7.13-effective behavior)
/// and emit a one-shot warn. Read failures after installation always warn so
/// a broken JNI context is visible.
#[cfg(feature = "dns-resolver")]
pub fn read_system_dns_conf() -> Option<(ResolverConfig, ResolverOpts)> {
    #[cfg(target_os = "android")]
    {
        if !ANDROID_NDK_CONTEXT_READY.load(Ordering::Acquire) {
            warn_android_dns_fallback_once("ndk-context not installed yet");
            return None;
        }
        match read_system_conf() {
            Ok(cfg) => Some(cfg),
            Err(err) => {
                tracing::warn!(
                    %err,
                    "android system DNS read failed after ndk-context install; using built-in fallback resolvers"
                );
                None
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        read_system_conf().ok()
    }
}

/// Cap resolver wall-clock risk shared by STUN/host DNS and MagicDNS forward
/// paths. Windows `read_system_conf` returns `ResolverOpts::default`
/// (2 concurrent × 5s × 2 attempts ≈ tens of seconds); without this override a
/// single lookup can outrun every outer timeout and starve healthy upstreams.
#[cfg(feature = "dns-resolver")]
pub(crate) fn apply_bounded_resolver_budget(opts: &mut ResolverOpts) {
    opts.num_concurrent_reqs = HICKORY_CONCURRENT_REQS;
    opts.timeout = HICKORY_REQUEST_TIMEOUT;
    opts.attempts = HICKORY_RETRY_ATTEMPTS;
    // Prefer TCP failover on the same server before advancing the pool when UDP
    // errors (not silent blackholes) — pairs with UDP+TCP on one NameServerConfig.
    opts.try_tcp_on_error = true;
    opts.server_ordering_strategy =
        hickory_resolver::config::ServerOrderingStrategy::UserProvidedOrder;
}

/// Merge system DNS (preferred: private / split-horizon names) with fallback
/// servers (appended after, only used when system servers fail).
#[cfg(feature = "dns-resolver")]
fn merge_system_and_fallback(
    system: Option<ResolverConfig>,
    fallback: ResolverConfig,
) -> ResolverConfig {
    match system {
        Some(mut config) => {
            for name_server in fallback.name_servers() {
                config.add_name_server(name_server.clone());
            }
            config
        }
        None => fallback,
    }
}

#[cfg(feature = "dns-resolver")]
fn resolver_config() -> (ResolverConfig, ResolverOpts) {
    let (system, mut options) = match read_system_dns_conf() {
        Some((config, options)) => (Some(config), options),
        None => (None, ResolverOpts::default()),
    };
    apply_bounded_resolver_budget(&mut options);
    options.ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
    // MagicDNS sets the TUN DNS to fake_ip (10.255.255.254). The process-wide
    // fallback hickory resolver must never send upstream queries back to that
    // local MagicDNS address (mirrors `build_system_forward_config` exclusion).
    #[cfg(feature = "magic-dns")]
    let system = system.map(exclude_magic_dns_fake_ip_from_config);
    let config = merge_system_and_fallback(system, get_default_resolver_config());
    (config, options)
}

#[cfg(all(feature = "dns-resolver", feature = "magic-dns"))]
fn exclude_name_server_ips(config: ResolverConfig, excluded: &[IpAddr]) -> ResolverConfig {
    let (domain, search, name_servers) = config.into_parts();
    ResolverConfig::from_parts(
        domain,
        search,
        name_servers
            .into_iter()
            .filter(|ns| !excluded.contains(&ns.ip))
            .collect(),
    )
}

#[cfg(all(feature = "dns-resolver", feature = "magic-dns"))]
fn exclude_magic_dns_fake_ip_from_config(config: ResolverConfig) -> ResolverConfig {
    let fake_ip: IpAddr = crate::instance::dns_server::MAGIC_DNS_FAKE_IP
        .parse()
        .expect("MAGIC_DNS_FAKE_IP is a valid IP literal");
    exclude_name_server_ips(config, &[fake_ip])
}

#[cfg(feature = "dns-resolver")]
fn try_build_global_dns_resolver() -> Result<Arc<TokioResolver>, String> {
    let (config, options) = resolver_config();
    let builder = TokioResolver::builder_with_config(config, TokioRuntimeProvider::default())
        .with_options(options);
    builder.build().map(Arc::new).map_err(|err| err.to_string())
}

#[cfg(feature = "dns-resolver")]
fn build_global_dns_resolver() -> Arc<TokioResolver> {
    try_build_global_dns_resolver()
        .unwrap_or_else(|err| panic!("global DNS resolver build failed: {err}"))
}

/// Process-wide hickory resolver. Reloadable so Android can pick up system DNS
/// after [`install_android_ndk_context`] (a plain `LazyLock` would freeze the
/// first pre-init snapshot forever).
#[cfg(feature = "dns-resolver")]
static RESOLVER: OnceLock<ParkingRwLock<Arc<TokioResolver>>> = OnceLock::new();

#[cfg(feature = "dns-resolver")]
fn resolver_slot() -> &'static ParkingRwLock<Arc<TokioResolver>> {
    RESOLVER.get_or_init(|| ParkingRwLock::new(build_global_dns_resolver()))
}

#[cfg(feature = "dns-resolver")]
fn global_dns_resolver() -> Arc<TokioResolver> {
    resolver_slot().read().clone()
}

/// Rebuild the process-wide resolver from current system / fallback config.
///
/// Returns `false` and keeps the previous resolver if building fails, so JNI
/// callers never panic across the FFI boundary.
#[cfg(feature = "dns-resolver")]
pub fn reload_global_dns_resolver() -> bool {
    match try_build_global_dns_resolver() {
        Ok(built) => {
            let slot = RESOLVER.get_or_init(|| ParkingRwLock::new(built.clone()));
            *slot.write() = built;
            tracing::debug!("global DNS resolver reloaded");
            true
        }
        Err(err) => {
            tracing::error!(
                %err,
                "failed to rebuild global DNS resolver; keeping previous resolver"
            );
            false
        }
    }
}

#[cfg(feature = "dns-resolver")]
const SYSTEM_DNS_LOOKUP_TIMEOUT: Duration = Duration::from_millis(800);

#[cfg(feature = "dns-resolver")]
#[derive(Debug)]
struct SystemDnsResolver {
    lookup_slot: Arc<Semaphore>,
    timeout: Duration,
}

#[cfg(feature = "dns-resolver")]
impl Default for SystemDnsResolver {
    fn default() -> Self {
        Self::new(SYSTEM_DNS_LOOKUP_TIMEOUT)
    }
}

#[cfg(feature = "dns-resolver")]
impl SystemDnsResolver {
    fn new(timeout: Duration) -> Self {
        Self {
            lookup_slot: Arc::new(Semaphore::new(1)),
            timeout,
        }
    }

    async fn resolve<SystemFuture, FallbackFuture>(
        &self,
        system_lookup: SystemFuture,
        fallback_lookup: FallbackFuture,
    ) -> anyhow::Result<Vec<IpAddr>>
    where
        SystemFuture: Future<Output = anyhow::Result<Vec<IpAddr>>> + Send + 'static,
        FallbackFuture: Future<Output = anyhow::Result<Vec<IpAddr>>> + Send,
    {
        // Tokio runs getaddrinfo on its blocking pool and cannot cancel it.
        // Keep the permit in a detached task after a timeout so reconnects do
        // not accumulate blocked system lookups. Once it finishes, later
        // requests can use the system resolver again.
        let lookup_slot = self.lookup_slot.clone();
        let system_attempt = async move {
            let permit = lookup_slot
                .acquire_owned()
                .await
                .context("system DNS lookup slot closed")?;
            tokio::spawn(async move {
                let _permit = permit;
                system_lookup.await
            })
            .await
            .context("system DNS lookup task failed")?
        };

        match tokio::time::timeout(self.timeout, system_attempt).await {
            Ok(Ok(addresses)) => {
                tracing::debug!(?addresses, "system dns lookup done");
                return Ok(addresses);
            }
            Ok(Err(error)) => {
                tracing::warn!(?error, "system dns lookup failed, fallback to hickory");
            }
            Err(_) => {
                tracing::warn!(
                    timeout = ?self.timeout,
                    "system dns lookup timed out, fallback to hickory"
                );
            }
        }

        fallback_lookup.await
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RuntimeDnsIoContext {
    netns: Option<String>,
    socket_mark: Option<u32>,
}

impl RuntimeDnsIoContext {
    fn from_socket_context(context: &SocketContext) -> Self {
        Self {
            netns: context
                .netns
                .as_ref()
                .map(|namespace| namespace.token().to_owned()),
            socket_mark: context.socket_mark,
        }
    }

    fn netns(&self) -> NetNS {
        NetNS::new(self.netns.clone())
    }

    #[cfg(feature = "dns-resolver")]
    fn is_process_default(&self) -> bool {
        self.netns.is_none() && self.socket_mark.is_none() && !native_socket_protection_available()
    }

    #[cfg(feature = "dns-resolver")]
    fn socket_context(&self) -> SocketContext {
        SocketContext::default()
            .with_netns(self.netns.clone().map(NetNamespace::new))
            .with_socket_mark(self.socket_mark)
    }
}

#[cfg(feature = "dns-resolver")]
#[derive(Clone)]
pub(crate) struct RuntimeDnsIoProvider {
    inner: TokioRuntimeProvider,
    context: RuntimeDnsIoContext,
}

#[cfg(feature = "dns-resolver")]
impl RuntimeDnsIoProvider {
    fn new(context: RuntimeDnsIoContext) -> Self {
        Self {
            inner: TokioRuntimeProvider::new(),
            context,
        }
    }
}

/// Hickory connection provider for MagicDNS root-zone forwarding.
///
/// Sockets bind to the physical default iface (skipping registered TUN excludes),
/// matching [`RuntimeDnsResolver`] underlay behavior so configured upstreams
/// (including VPN-internal ones) do not loop into TUN / packet filter.
#[cfg(feature = "magic-dns")]
pub(crate) type MagicDnsForwardConnector = RuntimeDnsIoProvider;

/// Build a forwarder connector that pins UDP/TCP DNS to the underlay NIC.
#[cfg(feature = "magic-dns")]
pub(crate) fn magic_dns_forward_connector() -> MagicDnsForwardConnector {
    RuntimeDnsIoProvider::new(RuntimeDnsIoContext {
        netns: None,
        socket_mark: None,
    })
}

#[cfg(feature = "dns-resolver")]
impl RuntimeProvider for RuntimeDnsIoProvider {
    type Handle = <TokioRuntimeProvider as RuntimeProvider>::Handle;
    type Timer = <TokioRuntimeProvider as RuntimeProvider>::Timer;
    type Udp = UdpSocket;
    type Tcp = AsyncIoTokioAsStd<TcpStream>;

    fn create_handle(&self) -> Self::Handle {
        self.inner.create_handle()
    }

    fn connect_tcp(
        &self,
        server_addr: SocketAddr,
        bind_addr: Option<SocketAddr>,
        wait_for: Option<Duration>,
    ) -> Pin<Box<dyn Send + Future<Output = io::Result<Self::Tcp>>>> {
        let context = self.context.socket_context();
        // Circuit breaker: after repeated pin blackholes, skip `IP_UNICAST_IF`
        // and let the OS route (plain UDP worked in field while pinned did not).
        let pin_physical = self.context.is_process_default()
            && physical_default_lookup_supported()
            && physical_dns_io_should_pin();
        Box::pin(async move {
            // Desktop process-default DNS: pin to the physical default so exit
            // TUN /0 cannot swallow queries. Netns / SO_MARK / VPN-protect paths
            // keep historical Disabled bind-device and rely on their own bypass.
            // Platforms without physical-default lookup (Android/iOS) land there
            // too — their app-level VPN bypass already keeps DNS off the TUN, and
            // warning about it every query was pure noise.
            // Some("") maps to `BindDev::Disabled` (explicit OS routing); never
            // pass `None` here because `direct_connect()` turns `None` into
            // `BindDev::Auto` which may auto-bind a TUN interface.
            let bind_device = if pin_physical {
                Some(
                    physical_dns_bind_device(server_addr)
                        .await
                        .unwrap_or_default(),
                )
            } else {
                Some(String::new())
            };
            if pin_physical && prefer_physical_bound_dns() && bind_device.as_deref() == Some("") {
                tracing::warn!(
                    ?server_addr,
                    "TUN is active but no physical iface was found for DNS bind; falling back to unpinned OS routing"
                );
            }
            let options = TcpBindOptions::default()
                .with_context(context)
                .with_local_addr(bind_addr)
                .with_bind_device(bind_device)
                .with_reuse_addr(false);
            let wait_for = wait_for.unwrap_or(Duration::from_secs(5));
            let connect = async {
                let socket = create_tcp_socket(server_addr, &options)
                    .await
                    .map_err(io::Error::other)?;
                socket.set_nodelay(true)?;
                socket.connect(server_addr).await
            };
            match tokio::time::timeout(wait_for, connect).await {
                Ok(Ok(stream)) => Ok(AsyncIoTokioAsStd(stream)),
                Ok(Err(error)) => Err(error),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("connection to {server_addr:?} timed out after {wait_for:?}"),
                )),
            }
        })
    }

    fn bind_udp(
        &self,
        local_addr: SocketAddr,
        server_addr: SocketAddr,
    ) -> Pin<Box<dyn Send + Future<Output = io::Result<Self::Udp>>>> {
        let context = self.context.socket_context();
        let pin_physical = self.context.is_process_default()
            && physical_default_lookup_supported()
            && physical_dns_io_should_pin();
        Box::pin(async move {
            // See `connect_tcp`: `Some("")` disables interface binding; `None`
            // would fall through to `BindDev::Auto` on `direct_connect()`.
            let bind_device = if pin_physical {
                Some(
                    physical_dns_bind_device(server_addr)
                        .await
                        .unwrap_or_default(),
                )
            } else {
                Some(String::new())
            };
            if pin_physical && prefer_physical_bound_dns() && bind_device.as_deref() == Some("") {
                tracing::warn!(
                    ?server_addr,
                    "TUN is active but no physical iface was found for DNS bind; falling back to unpinned OS routing"
                );
            }
            let options = UdpBindOptions::direct_connect()
                .with_context(context)
                .with_local_addr(Some(local_addr))
                .with_bind_device(bind_device);
            create_udp_socket(&options).await.map_err(io::Error::other)
        })
    }
}

#[cfg(feature = "dns-resolver")]
type ContextualResolver = Resolver<RuntimeDnsIoProvider>;

#[derive(Debug, Default)]
pub(crate) struct RuntimeDnsResolver {
    #[cfg(feature = "dns-resolver")]
    system_dns: SystemDnsResolver,
}

impl RuntimeDnsResolver {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    // A netns token can be deleted and recreated. Keep contextual resolvers
    // request-scoped so pooled DNS sockets cannot outlive that namespace.
    #[cfg(feature = "dns-resolver")]
    fn contextual_resolver(context: RuntimeDnsIoContext) -> ContextualResolver {
        let (config, options) = resolver_config();
        let provider = RuntimeDnsIoProvider::new(context);
        Resolver::builder_with_config(config, provider)
            .with_options(options)
            .build()
            .expect("contextual DNS resolver build failed")
    }

    #[cfg(feature = "dns-resolver")]
    async fn resolve_contextual_with_hickory(
        context: RuntimeDnsIoContext,
        host: String,
    ) -> anyhow::Result<Vec<IpAddr>> {
        // Only score the process-default pin path; netns / mark / VPN-protect
        // callers have their own bypass and must not trip the desktop breaker.
        // Success while already degraded (unpinned OS routing) must not clear
        // the window early — otherwise the next query re-pins and may thrash.
        let track_pin_health = context.is_process_default();
        let was_pinning = track_pin_health && physical_dns_io_should_pin();
        let resolver = Self::contextual_resolver(context);
        let lookup = resolver.lookup_ip(host.clone());
        let (result, timed_out) =
            match tokio::time::timeout(HICKORY_LOOKUP_TIMEOUT, lookup).await {
                Ok(Ok(response)) => (Ok(response.iter().collect()), false),
                Ok(Err(err)) => (
                    Err(err).with_context(|| {
                        format!("contextual hickory lookup_ip failed, host: {host}")
                    }),
                    false,
                ),
                Err(_) => (
                    Err(anyhow::anyhow!(
                        "contextual hickory lookup_ip timed out after {:?}, host: {host}",
                        HICKORY_LOOKUP_TIMEOUT
                    )),
                    true,
                ),
            };
        if track_pin_health {
            // Only a wall-clock timeout strongly indicates a pin blackhole.
            // NXDOMAIN / upstream ServFail / Io errors must not open the
            // breaker — those are DNS answers or network faults, not proof
            // that IP_UNICAST_IF is dead.
            if result.is_ok() && was_pinning {
                note_physical_dns_io_success();
            } else if timed_out && was_pinning {
                note_physical_dns_io_failure();
            }
        }
        result
    }

    /// System `getaddrinfo` first, then process-default (unpinned) hickory.
    ///
    /// Used when TUN is absent, or when the physical-pin circuit breaker is open /
    /// a pinned lookup just failed — never block control-plane DNS on a dead pin.
    #[cfg(feature = "dns-resolver")]
    async fn resolve_system_then_unpinned_hickory(
        &self,
        host: &str,
    ) -> anyhow::Result<Vec<IpAddr>> {
        let system_host = host.to_owned();
        self.system_dns
            .resolve(
                async move {
                    let addresses = lookup_host((system_host.as_str(), 0))
                        .await?
                        .map(|address| address.ip())
                        .collect();
                    Ok(addresses)
                },
                async {
                    let resolver = global_dns_resolver();
                    let lookup = resolver.lookup_ip(host);
                    let response = match tokio::time::timeout(HICKORY_LOOKUP_TIMEOUT, lookup).await
                    {
                        Ok(result) => result.with_context(|| {
                            format!("hickory dns lookup_ip failed, host: {host}")
                        })?,
                        Err(_) => anyhow::bail!(
                            "hickory dns lookup_ip timed out after {:?}, host: {host}",
                            HICKORY_LOOKUP_TIMEOUT
                        ),
                    };
                    Ok(response.iter().collect())
                },
            )
            .await
    }

    #[cfg(feature = "dns-resolver")]
    async fn resolve_process_ips(&self, host: &str) -> anyhow::Result<Vec<IpAddr>> {
        // Only force underlay-bound DNS when a TUN exclude is registered (exit
        // risk). Otherwise keep the historical system resolver + unprotected
        // hickory fallback so split-horizon / corp DNS keep working.
        if prefer_physical_bound_dns() {
            // Breaker open: skip the pinned lookup tax and go straight to system /
            // unpinned hickory. Real traffic after the degrade TTL re-probes pin.
            if !physical_dns_io_should_pin() {
                tracing::debug!(
                    %host,
                    "physical DNS IO degraded; using system/unpinned resolver"
                );
                return self.resolve_system_then_unpinned_hickory(host).await;
            }
            match Self::resolve_contextual_with_hickory(
                RuntimeDnsIoContext {
                    netns: None,
                    socket_mark: None,
                },
                host.to_owned(),
            )
            .await
            {
                Ok(ips) => return Ok(ips),
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        %host,
                        "physical-bound DNS failed; falling back to system/unpinned resolver"
                    );
                    return self.resolve_system_then_unpinned_hickory(host).await;
                }
            }
        }

        self.resolve_system_then_unpinned_hickory(host).await
    }

    #[cfg(feature = "dns-resolver")]
    async fn resolve_contextual_ips(
        &self,
        context: RuntimeDnsIoContext,
        host: String,
    ) -> anyhow::Result<Vec<IpAddr>> {
        if context.socket_mark.is_some() || native_socket_protection_available() {
            return Self::resolve_contextual_with_hickory(context, host).await;
        }

        // libc DNS cannot attach SO_MARK. It remains usable for a
        // namespace-only context when confined to one blocking thread.
        let system_context = context.clone();
        let system_host = host.clone();
        self.system_dns
            .resolve(
                async move {
                    let netns = system_context.netns();
                    let addresses = tokio::task::spawn_blocking(move || {
                        netns.run(|| {
                            (system_host.as_str(), 0)
                                .to_socket_addrs()
                                .map(|addrs| addrs.map(|addr| addr.ip()).collect())
                        })
                    })
                    .await
                    .context("contextual system DNS task failed")??;
                    Ok(addresses)
                },
                Self::resolve_contextual_with_hickory(context, host),
            )
            .await
    }
}

#[async_trait]
impl DnsResolver for RuntimeDnsResolver {
    async fn resolve(&self, query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
        let context = RuntimeDnsIoContext::from_socket_context(&query.context);
        #[cfg(feature = "dns-resolver")]
        {
            if context.is_process_default() {
                return self.resolve_process_ips(&query.host).await;
            }
            return self.resolve_contextual_ips(context, query.host).await;
        }
        #[cfg(not(feature = "dns-resolver"))]
        {
            if context.socket_mark.is_some()
                || crate::socket_protector::native_socket_protection_available()
            {
                anyhow::bail!("socket-marked or VPN-protected DNS requires DNS resolver support");
            }
            if context.netns.is_none() {
                return Ok(resolve_ips(&query.host).await?);
            }
            let host = query.host;
            let netns = context.netns();
            return tokio::task::spawn_blocking(move || {
                netns.run(|| {
                    (host.as_str(), 0)
                        .to_socket_addrs()
                        .map(|addrs| addrs.map(|addr| addr.ip()).collect())
                })
            })
            .await
            .context("contextual system DNS task failed")?
            .map_err(Into::into);
        }
    }
}

#[cfg(feature = "dns-resolver")]
#[async_trait]
impl DnsRecordResolver for RuntimeDnsResolver {
    async fn resolve_txt(&self, query: DnsQuery) -> anyhow::Result<String> {
        let context = RuntimeDnsIoContext::from_socket_context(&query.context);
        if context.is_process_default() && !prefer_physical_bound_dns() {
            return Ok(resolve_txt_record(&query.host).await?);
        }

        let resolver = Self::contextual_resolver(context);
        let lookup = resolver.txt_lookup(query.host.clone());
        let response = match tokio::time::timeout(HICKORY_LOOKUP_TIMEOUT, lookup).await {
            Ok(result) => {
                result.with_context(|| format!("txt_lookup failed, domain_name: {}", query.host))?
            }
            Err(_) => anyhow::bail!(
                "txt_lookup timed out after {:?}, domain_name: {}",
                HICKORY_LOOKUP_TIMEOUT,
                query.host
            ),
        };
        let record = response
            .answers()
            .first()
            .with_context(|| format!("no txt record found, domain_name: {}", query.host))?;
        let data = match &record.data {
            RData::TXT(txt) => txt
                .txt_data
                .first()
                .with_context(|| format!("empty txt record, domain_name: {}", query.host))?,
            _ => anyhow::bail!("unexpected rdata type for txt lookup, host: {}", query.host),
        };
        Ok(String::from_utf8_lossy(data).into_owned())
    }

    async fn resolve_srv(&self, query: DnsQuery) -> anyhow::Result<Vec<DnsSrvRecord>> {
        let context = RuntimeDnsIoContext::from_socket_context(&query.context);
        let response = if context.is_process_default() && !prefer_physical_bound_dns() {
            let resolver = global_dns_resolver();
            match tokio::time::timeout(HICKORY_LOOKUP_TIMEOUT, resolver.srv_lookup(&query.host))
                .await
            {
                Ok(result) => result?,
                Err(_) => anyhow::bail!(
                    "srv_lookup timed out after {:?}, domain_name: {}",
                    HICKORY_LOOKUP_TIMEOUT,
                    query.host
                ),
            }
        } else {
            let resolver = Self::contextual_resolver(context);
            match tokio::time::timeout(HICKORY_LOOKUP_TIMEOUT, resolver.srv_lookup(&query.host))
                .await
            {
                Ok(result) => result?,
                Err(_) => anyhow::bail!(
                    "srv_lookup timed out after {:?}, domain_name: {}",
                    HICKORY_LOOKUP_TIMEOUT,
                    query.host
                ),
            }
        };
        Ok(response
            .answers()
            .iter()
            .filter_map(|record| match &record.data {
                RData::SRV(srv) => Some(DnsSrvRecord {
                    priority: srv.priority,
                    weight: srv.weight,
                    port: srv.port,
                    target: srv.target.to_utf8(),
                }),
                _ => None,
            })
            .collect())
    }
}

#[cfg(not(feature = "dns-resolver"))]
#[async_trait]
impl DnsRecordResolver for RuntimeDnsResolver {
    async fn resolve_txt(&self, _query: DnsQuery) -> anyhow::Result<String> {
        anyhow::bail!("this build does not include TXT DNS resolution")
    }

    async fn resolve_srv(&self, _query: DnsQuery) -> anyhow::Result<Vec<DnsSrvRecord>> {
        anyhow::bail!("this build does not include SRV DNS resolution")
    }
}

#[cfg(feature = "dns-resolver")]
async fn resolve_txt_record(domain_name: &str) -> Result<String, Error> {
    let r = global_dns_resolver();
    let lookup = r.txt_lookup(domain_name.to_owned());
    let response = match tokio::time::timeout(HICKORY_LOOKUP_TIMEOUT, lookup).await {
        Ok(result) => {
            result.with_context(|| format!("txt_lookup failed, domain_name: {domain_name}"))?
        }
        Err(_) => {
            return Err(anyhow::anyhow!(
                "txt_lookup timed out after {:?}, domain_name: {domain_name}",
                HICKORY_LOOKUP_TIMEOUT
            )
            .into());
        }
    };

    let txt_record = response
        .answers()
        .first()
        .with_context(|| format!("no txt record found, domain_name: {domain_name}"))?;

    let RData::TXT(txt) = &txt_record.data else {
        return Err(anyhow::anyhow!(
            "unexpected rdata type for txt lookup, domain_name: {domain_name}"
        )
        .into());
    };
    let txt_data = String::from_utf8_lossy(&txt.txt_data[0]);
    tracing::info!(?txt_data, ?domain_name, "get txt record");

    Ok(txt_data.to_string())
}

pub async fn socket_addrs(
    url: &url::Url,
    default_port_number: impl Fn() -> Option<u16>,
) -> Result<Vec<SocketAddr>, Error> {
    #[cfg(feature = "dns-resolver")]
    // Prefer system DNS when TUN is absent, or when physical-pin IO is degraded
    // (breaker open) so peer/config dials are not stuck on a blackholed pin.
    let allow_system = !prefer_physical_bound_dns() || !physical_dns_io_should_pin();
    #[cfg(not(feature = "dns-resolver"))]
    let allow_system = true;
    socket_addrs_with_system_resolver(url, default_port_number, allow_system).await
}

async fn socket_addrs_with_system_resolver(
    url: &url::Url,
    default_port_number: impl Fn() -> Option<u16>,
    allow_system_resolver: bool,
) -> Result<Vec<SocketAddr>, Error> {
    let host = url.host().ok_or(Error::InvalidUrl(url.to_string()))?;
    let port = url
        .port()
        .or_else(default_port_number)
        .ok_or(Error::InvalidUrl(url.to_string()))?;

    // if host is an ip address, return it directly
    match host {
        url::Host::Ipv4(ip) => return Ok(vec![SocketAddr::new(std::net::IpAddr::V4(ip), port)]),
        url::Host::Ipv6(ip) => return Ok(vec![SocketAddr::new(std::net::IpAddr::V6(ip), port)]),
        _ => {}
    }
    let host = host.to_string();

    if allow_system_resolver {
        let socket_addr = format!("{}:{}", host, port);
        match lookup_host(socket_addr).await {
            Ok(a) => {
                let a = a.collect();
                tracing::debug!(?a, "system dns lookup done");
                return Ok(a);
            }
            Err(e) => {
                tracing::error!(?e, "system dns lookup failed");
                #[cfg(not(feature = "dns-resolver"))]
                return Err(e.into());
            }
        }
    }

    // use hickory_resolver — prefer underlay-bound sockets when TUN may own /0
    #[cfg(feature = "dns-resolver")]
    {
        let ips = match RuntimeDnsResolver::resolve_contextual_with_hickory(
            RuntimeDnsIoContext {
                netns: None,
                socket_mark: None,
            },
            host.clone(),
        )
        .await
        {
            Ok(ips) => ips,
            Err(bound_err) => {
                // Always attempt unpinned hickory after a pin failure (including
                // when TUN is active). Returning hard errors here starved
                // config-server / STUN dials whenever the pin path blackholed.
                tracing::warn!(
                    ?bound_err,
                    %host,
                    "underlay-bound DNS failed; falling back to process-default hickory"
                );
                let resolver = global_dns_resolver();
                resolver
                    .lookup_ip(&host)
                    .await
                    .with_context(|| {
                        format!(
                            "hickory dns lookup_ip failed, host: {}, port: {}",
                            host, port
                        )
                    })?
                    .iter()
                    .collect()
            }
        };
        Ok(ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect::<Vec<_>>())
    }
    #[cfg(not(feature = "dns-resolver"))]
    unreachable!("the system resolver error returns above")
}

#[cfg(not(feature = "dns-resolver"))]
async fn resolve_ips(host: &str) -> Result<Vec<IpAddr>, Error> {
    Ok(lookup_host((host, 0))
        .await?
        .map(|addr| addr.ip())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "dns-resolver")]
    #[tokio::test]
    async fn timed_out_system_lookup_is_not_retried() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let resolver = SystemDnsResolver::new(Duration::from_millis(10));
        let system_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = AtomicUsize::new(0);
        let expected = vec![IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)];

        let first_system_calls = system_calls.clone();
        let first = resolver
            .resolve(
                async move {
                    first_system_calls.fetch_add(1, Ordering::Relaxed);
                    std::future::pending::<anyhow::Result<Vec<IpAddr>>>().await
                },
                async {
                    fallback_calls.fetch_add(1, Ordering::Relaxed);
                    Ok(expected.clone())
                },
            )
            .await;
        let second_system_calls = system_calls.clone();
        let second = resolver
            .resolve(
                async move {
                    second_system_calls.fetch_add(1, Ordering::Relaxed);
                    std::future::pending::<anyhow::Result<Vec<IpAddr>>>().await
                },
                async {
                    fallback_calls.fetch_add(1, Ordering::Relaxed);
                    Ok(expected.clone())
                },
            )
            .await;

        assert_eq!(first.unwrap(), expected);
        assert_eq!(second.unwrap(), expected);
        assert_eq!(system_calls.load(Ordering::Relaxed), 1);
        assert_eq!(fallback_calls.load(Ordering::Relaxed), 2);
    }

    #[cfg(feature = "dns-resolver")]
    #[tokio::test]
    async fn successful_system_lookup_skips_hickory() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let resolver = SystemDnsResolver::new(Duration::from_millis(10));
        let fallback_calls = AtomicUsize::new(0);
        let expected = vec![IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)];
        let system_result = expected.clone();

        let addresses = resolver
            .resolve(async move { Ok(system_result) }, async {
                fallback_calls.fetch_add(1, Ordering::Relaxed);
                Ok(Vec::new())
            })
            .await
            .unwrap();

        assert_eq!(addresses, expected);
        assert_eq!(fallback_calls.load(Ordering::Relaxed), 0);
    }

    #[cfg(feature = "dns-resolver")]
    #[test]
    fn tun_exclude_registration_prefers_physical_bound_dns() {
        unregister_dns_tun_exclude("test-dns-tun0");
        assert!(!prefer_physical_bound_dns());
        register_dns_tun_exclude("test-dns-tun0");
        assert!(prefer_physical_bound_dns());
        unregister_dns_tun_exclude("test-dns-tun0");
        assert!(!prefer_physical_bound_dns());
    }

    #[cfg(feature = "dns-resolver")]
    #[test]
    fn empty_tun_exclude_name_is_ignored() {
        let before = prefer_physical_bound_dns();
        register_dns_tun_exclude("");
        assert_eq!(prefer_physical_bound_dns(), before);
    }

    #[cfg(feature = "dns-resolver")]
    #[test]
    fn fallback_servers_parser_skips_empty_and_invalid_entries() {
        assert_eq!(
            parse_fallback_servers("1.1.1.1, 8.8.8.8,not-an-ip, ,"),
            vec![
                IpAddr::V4(std::net::Ipv4Addr::new(1, 1, 1, 1)),
                IpAddr::V4(std::net::Ipv4Addr::new(8, 8, 8, 8)),
            ]
        );
        assert!(parse_fallback_servers(" , ,bogus").is_empty());
        assert_eq!(
            parse_fallback_servers(" 2001:4860:4860::8888 "),
            vec!["2001:4860:4860::8888".parse::<IpAddr>().unwrap()]
        );
    }

    #[cfg(feature = "dns-resolver")]
    #[test]
    fn fallback_config_from_env_value_parses_valid_and_rejects_empty() {
        let cfg = fallback_config_from_env_value(Some("1.1.1.1, 8.8.8.8, not-an-ip"))
            .expect("valid entries should yield servers");
        let ips: Vec<_> = cfg.name_servers().iter().map(|s| s.ip).collect();
        assert_eq!(
            ips,
            vec![
                IpAddr::V4(std::net::Ipv4Addr::new(1, 1, 1, 1)),
                IpAddr::V4(std::net::Ipv4Addr::new(8, 8, 8, 8)),
            ]
        );
        assert!(fallback_config_from_env_value(Some(" , ,bogus")).is_none());
        assert!(fallback_config_from_env_value(None).is_none());
    }

    #[cfg(feature = "dns-resolver")]
    #[test]
    fn bounded_resolver_budget_disables_retry_tax_and_enables_tcp_failover() {
        let mut opts = ResolverOpts::default();
        apply_bounded_resolver_budget(&mut opts);
        assert_eq!(opts.timeout, HICKORY_REQUEST_TIMEOUT);
        assert_eq!(opts.attempts, HICKORY_RETRY_ATTEMPTS);
        assert_eq!(opts.num_concurrent_reqs, HICKORY_CONCURRENT_REQS);
        assert!(opts.try_tcp_on_error);
        assert_eq!(
            opts.server_ordering_strategy,
            hickory_resolver::config::ServerOrderingStrategy::UserProvidedOrder
        );
        // Outer wall clock must strictly exceed one pool trip.
        assert!(HICKORY_LOOKUP_TIMEOUT > HICKORY_REQUEST_TIMEOUT);
    }

    #[cfg(feature = "dns-resolver")]
    #[test]
    fn system_dns_is_preferred_over_fallback_servers() {
        let system = ResolverConfig::from_name_servers(vec![NameServerConfig::udp(
            "10.0.0.53".parse().unwrap(),
        )]);
        let fallback = ResolverConfig::from_name_servers(vec![NameServerConfig::udp(
            "119.29.29.29".parse().unwrap(),
        )]);

        let merged = merge_system_and_fallback(Some(system), fallback.clone());
        let ips: Vec<_> = merged.name_servers().iter().map(|s| s.ip).collect();
        assert_eq!(
            ips,
            vec![
                "10.0.0.53".parse::<IpAddr>().unwrap(),
                "119.29.29.29".parse::<IpAddr>().unwrap(),
            ]
        );

        let merged = merge_system_and_fallback(None, fallback);
        let ips: Vec<_> = merged.name_servers().iter().map(|s| s.ip).collect();
        assert_eq!(ips, vec!["119.29.29.29".parse::<IpAddr>().unwrap()]);
    }

    #[cfg(all(feature = "dns-resolver", feature = "magic-dns"))]
    #[test]
    fn magic_dns_fake_ip_is_excluded_from_fallback_resolver_upstreams() {
        let fake_ip: IpAddr = crate::instance::dns_server::MAGIC_DNS_FAKE_IP
            .parse()
            .unwrap();
        let system = ResolverConfig::from_name_servers(vec![
            NameServerConfig::udp(fake_ip),
            NameServerConfig::udp("192.168.10.201".parse().unwrap()),
        ]);
        let filtered = exclude_magic_dns_fake_ip_from_config(system);
        let ips: Vec<_> = filtered.name_servers().iter().map(|s| s.ip).collect();
        assert_eq!(ips, vec!["192.168.10.201".parse::<IpAddr>().unwrap()]);

        // Search domains from system DNS must survive upstream filtering.
        let mut with_search =
            ResolverConfig::from_name_servers(vec![NameServerConfig::udp(fake_ip)]);
        with_search.add_search(
            "corp.internal."
                .parse::<hickory_proto::rr::Name>()
                .unwrap(),
        );
        let filtered_with_search = exclude_magic_dns_fake_ip_from_config(with_search);
        assert_eq!(
            filtered_with_search.search().len(),
            1,
            "system DNS search domains must be preserved"
        );

        // Even when fake_ip was the only system server, merging fallbacks must
        // leave a non-empty upstream list (never an empty resolver).
        let only_fake = ResolverConfig::from_name_servers(vec![NameServerConfig::udp(fake_ip)]);
        let merged = merge_system_and_fallback(
            Some(exclude_magic_dns_fake_ip_from_config(only_fake)),
            get_default_resolver_config(),
        );
        assert!(!merged.name_servers().is_empty());
        assert!(merged.name_servers().iter().all(|ns| ns.ip != fake_ip));
    }

    #[test]
    fn runtime_dns_context_preserves_process_routing_inputs() {
        let context = SocketContext::default()
            .with_socket_mark(Some(0))
            .with_netns(Some(easytier_core::socket::NetNamespace::new("instance-a")));

        assert_eq!(
            RuntimeDnsIoContext::from_socket_context(&context),
            RuntimeDnsIoContext {
                netns: Some("instance-a".to_owned()),
                socket_mark: Some(0),
            }
        );
    }

    #[cfg(feature = "dns-resolver")]
    #[test]
    fn physical_dns_io_breaker_opens_after_threshold_and_recovers_on_success() {
        let _lock = PHYSICAL_DNS_IO_GATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset_physical_dns_io_gate();
        assert!(physical_dns_io_should_pin());
        assert_eq!(PHYSICAL_DNS_IO_TRIP_COUNT.load(Ordering::Relaxed), 0);

        // One failure stays under the threshold.
        note_physical_dns_io_failure();
        assert!(physical_dns_io_should_pin());
        assert_eq!(PHYSICAL_DNS_IO_TRIP_COUNT.load(Ordering::Relaxed), 0);

        // Second failure opens the breaker.
        note_physical_dns_io_failure();
        assert!(!physical_dns_io_should_pin());
        assert_eq!(PHYSICAL_DNS_IO_TRIP_COUNT.load(Ordering::Relaxed), 1);

        // Extra failures while already degraded must not extend / re-trip.
        note_physical_dns_io_failure();
        assert!(!physical_dns_io_should_pin());
        assert_eq!(PHYSICAL_DNS_IO_TRIP_COUNT.load(Ordering::Relaxed), 1);

        // A successful lookup clears the degrade window immediately.
        note_physical_dns_io_success();
        assert!(physical_dns_io_should_pin());
        reset_physical_dns_io_gate();
    }

    #[cfg(feature = "dns-resolver")]
    #[test]
    fn physical_dns_io_breaker_success_clears_partial_failure_streak() {
        let _lock = PHYSICAL_DNS_IO_GATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset_physical_dns_io_gate();
        note_physical_dns_io_failure();
        note_physical_dns_io_success();
        note_physical_dns_io_failure();
        // Streak reset after success: still one short of the threshold.
        assert!(physical_dns_io_should_pin());
        assert_eq!(PHYSICAL_DNS_IO_TRIP_COUNT.load(Ordering::Relaxed), 0);
        reset_physical_dns_io_gate();
    }

    #[tokio::test]
    async fn test_socket_addrs() {
        let url = url::Url::parse("tcp://github-ci-test.easytier.cn:80").unwrap();
        let addrs = socket_addrs(&url, || Some(80)).await.unwrap();
        assert!(
            !addrs.is_empty() && addrs.iter().all(|addr| addr.port() == 80),
            "addrs: {:?}",
            addrs
        );
        println!("addrs: {:?}", addrs);

        let addrs = socket_addrs_with_system_resolver(&url, || Some(80), false)
            .await
            .unwrap();
        assert!(
            !addrs.is_empty() && addrs.iter().all(|addr| addr.port() == 80),
            "addrs2: {:?}",
            addrs
        );
        println!("addrs2: {:?}", addrs);
    }

    #[tokio::test]
    async fn socket_addrs_preserves_explicit_zero_port() {
        let cases = [
            ("ws://127.0.0.1:0", 80, 0),
            ("wss://127.0.0.1:0", 443, 0),
            ("ws://127.0.0.1", 80, 80),
            ("wss://127.0.0.1", 443, 443),
        ];

        for (raw_url, default_port, expected_port) in cases {
            let url = url::Url::parse(raw_url).unwrap();
            let addrs = socket_addrs(&url, || Some(default_port)).await.unwrap();
            assert_eq!(
                addrs,
                vec![SocketAddr::from(([127, 0, 0, 1], expected_port))]
            );
        }
    }
}
