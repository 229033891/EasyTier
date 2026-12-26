pub mod discovery;

use std::{
    collections::BTreeSet,
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use anyhow::Context as _;
use async_trait::async_trait;
use dashmap::{DashMap, DashSet};
use percent_encoding::percent_decode_str;
use quanta::Instant;
use rand::seq::IndexedRandom;
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use url::Url;

use crate::tunnel::ring::RingTunnelRegistry;
use crate::{
    connectivity::{
        protocol::{ClientProtocolUpgrader, ProtocolTransport, protocol_transport},
        transport::{self, ConnectedByteStream, ConnectedTransport, UdpSessionMode},
    },
    events::{CoreEvent, CoreEventSink},
    host::dns::{DnsQuery, DnsResolver},
    peers::peer_manager::PeerManagerCore,
    proto::common::TunnelInfo,
    socket::{
        IpVersion, SocketContext,
        tcp::{TcpBindOptions, TcpSocketPurpose, VirtualTcpSocketFactory},
        udp::{UdpBindOptions, VirtualUdpSocketFactory},
    },
    tunnel::{SplitTunnel, Tunnel, TunnelError},
};

const MANUAL_PREFLIGHT_DEFAULT_PORT: u16 = 1000;
const MAX_MANUAL_ENDPOINT_HOPS: usize = 16;

/// Poison-tolerant mutex guard for the reconnect loop: a poisoned mutex
/// (previous holder panicked) still yields usable state instead of
/// panicking the connector task.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn manual_default_port(url: &Url) -> u16 {
    crate::connectivity::protocol::protocol_default_port(url.scheme()).unwrap_or(11010)
}

fn is_manual_endpoint_scheme(scheme: &str) -> bool {
    matches!(scheme, "http" | "https" | "txt" | "srv")
}

fn validate_manual_url(url: &Url) -> anyhow::Result<()> {
    if ManualTransport::from_url(url).is_ok() || is_manual_endpoint_scheme(url.scheme()) {
        Ok(())
    } else {
        anyhow::bail!("unsupported core manual connector URL: {url}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManualTransport {
    Tcp(TcpSocketPurpose),
    Udp(UdpSessionMode),
    ByteStream,
}

impl ManualTransport {
    pub(crate) fn from_url(url: &Url) -> anyhow::Result<Self> {
        match protocol_transport(url.scheme()) {
            Some(ProtocolTransport::Tcp) => Ok(Self::Tcp(TcpSocketPurpose::ManualConnect)),
            Some(ProtocolTransport::FakeTcp) => Ok(Self::Tcp(TcpSocketPurpose::FakeTcp)),
            Some(ProtocolTransport::Udp(mode)) => Ok(Self::Udp(mode)),
            None if matches!(url.scheme(), "ring" | "unix") => Ok(Self::ByteStream),
            None => anyhow::bail!("unsupported core manual connector URL: {url}"),
        }
    }

    fn is_udp(self) -> bool {
        matches!(self, Self::Udp(_))
    }

    fn supports_interface_bind(self) -> bool {
        !matches!(
            self,
            Self::Tcp(TcpSocketPurpose::FakeTcp) | Self::ByteStream
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualInterfaceAddrs {
    pub interface_ipv4s: Vec<Ipv4Addr>,
    pub interface_ipv6s: Vec<Ipv6Addr>,
    pub public_ipv6: Option<Ipv6Addr>,
}

#[async_trait]
pub trait ManualConnectorHost: VirtualTcpSocketFactory + VirtualUdpSocketFactory {
    fn supports_external_tunnel(&self, _scheme: &str) -> bool {
        false
    }

    async fn connect_external_tunnel(&self, _url: &Url) -> anyhow::Result<Option<Box<dyn Tunnel>>> {
        Ok(None)
    }

    async fn local_addr_for_remote(
        &self,
        remote_addr: SocketAddr,
        context: SocketContext,
    ) -> anyhow::Result<SocketAddr>;

    async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs>;

    async fn connect_byte_stream(
        &self,
        url: &Url,
    ) -> anyhow::Result<ConnectedByteStream<<Self as VirtualTcpSocketFactory>::Socket>> {
        anyhow::bail!("host does not support external byte stream: {url}")
    }
}

#[async_trait]
pub trait ExternalTunnelConnector: Send + Sync + 'static {
    fn supports_scheme(&self, scheme: &str) -> bool;

    async fn connect(&self, url: &Url) -> anyhow::Result<Box<dyn Tunnel>>;
}

#[async_trait]
pub(crate) trait ManualEndpointResolver: Send + Sync + 'static {
    async fn resolve_endpoint(&self, url: &Url) -> anyhow::Result<Url>;
}

/// Connects one endpoint without owning peer-manager retry or admission policy.
///
/// This is intended for application protocols such as standalone RPC and the
/// configuration client. The host creates transports, while core resolves the
/// endpoint chain and upgrades the resulting socket or session into a tunnel.
pub struct ManualTunnelConnector<H>
where
    H: ManualConnectorHost,
{
    host: Arc<H>,
    dns: Arc<dyn DnsResolver>,
    endpoint_resolver: Arc<dyn ManualEndpointResolver>,
    protocol: Arc<dyn ClientProtocolUpgrader<<H as VirtualTcpSocketFactory>::Socket>>,
    options: ManualConnectorOptions,
    ring_registry: Option<Arc<RingTunnelRegistry>>,
}

impl<H> ManualTunnelConnector<H>
where
    H: ManualConnectorHost,
{
    pub(crate) fn new(
        host: Arc<H>,
        dns: Arc<dyn DnsResolver>,
        endpoint_resolver: Arc<dyn ManualEndpointResolver>,
        protocol: Arc<dyn ClientProtocolUpgrader<<H as VirtualTcpSocketFactory>::Socket>>,
        options: ManualConnectorOptions,
    ) -> Self {
        Self {
            host,
            dns,
            endpoint_resolver,
            protocol,
            options,
            ring_registry: None,
        }
    }

    pub(crate) fn with_ring_registry(mut self, ring_registry: Arc<RingTunnelRegistry>) -> Self {
        self.ring_registry = Some(ring_registry);
        self
    }

    pub async fn connect(
        &self,
        requested_url: Url,
        ip_version: IpVersion,
    ) -> anyhow::Result<Box<dyn Tunnel>> {
        validate_manual_url(&requested_url)?;
        let endpoint = resolve_manual_endpoint(
            self.endpoint_resolver.as_ref(),
            convert_idn_to_ascii(requested_url.clone())?,
        )
        .await?;
        if endpoint.url.scheme() == "ring" {
            let registry = self
                .ring_registry
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("ring registry is not configured"))?;
            let tunnel = connect_ring_tunnel(registry, &endpoint.url)?;
            return Ok(apply_resolved_endpoint_info(
                tunnel,
                requested_url,
                endpoint.tunnel_prefixes,
            ));
        }

        if let Some(tunnel) = self.host.connect_external_tunnel(&endpoint.url).await? {
            return Ok(apply_resolved_endpoint_info(
                tunnel,
                requested_url,
                endpoint.tunnel_prefixes,
            ));
        }

        if !self.protocol.supports_scheme(endpoint.url.scheme()) {
            anyhow::bail!(
                "unsupported client protocol upgrader: {}",
                endpoint.url.scheme()
            );
        }

        let transport = ManualTransport::from_url(&endpoint.url)?;
        let connected = if transport == ManualTransport::ByteStream {
            ConnectedTransport::ByteStream(self.host.connect_byte_stream(&endpoint.url).await?)
        } else {
            let context = self.options.socket_context(transport, ip_version);
            let addrs = resolve_url_addrs(
                &endpoint.url,
                manual_default_port(&endpoint.url),
                context,
                self.dns.as_ref(),
            )
            .await?;
            // Same failover contract as the peer reconnect path
            // ([`reconnect`]): try every resolved address in a bounded budget
            // instead of picking one at random. A dual-stack host with a
            // blackholed IPv6 default used to lose the coin flip and burn the
            // whole dial budget on an unreachable address.
            let attempt_budget = self
                .options
                .connect_timeout(&endpoint.url, self.protocol.as_ref());
            let budget = (attempt_budget.saturating_mul(3)).max(Duration::from_secs(4));
            let ordered = order_dial_addrs(addrs);
            let started = std::time::Instant::now();
            let mut last_error: Option<anyhow::Error> = None;
            let mut connected = None;
            for addr in ordered {
                let remaining = budget.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    break;
                }
                let this_attempt = attempt_budget.min(remaining);
                match crate::foundation::time::timeout(
                    this_attempt,
                    connect_resolved(
                        self.host.clone(),
                        transport,
                        addr,
                        Vec::new(),
                        self.options.tcp_bind.clone(),
                        self.options.udp_bind.clone(),
                    ),
                )
                .await
                {
                    Ok(Ok(conn)) => {
                        connected = Some(conn);
                        break;
                    }
                    Ok(Err(e)) => {
                        last_error = Some(e.context(format!("dial {addr} ({})", endpoint.url)));
                    }
                    Err(_) => {
                        last_error = Some(anyhow::anyhow!(
                            "dial {addr} ({}) timed out after {this_attempt:?}",
                            endpoint.url
                        ));
                    }
                }
            }
            let Some(connected) = connected else {
                return Err(match last_error {
                    Some(e) => e.context(format!(
                        "no reachable address for {} within {:?}",
                        endpoint.url, budget
                    )),
                    None => anyhow::anyhow!("no resolved address to dial for {}", endpoint.url),
                });
            };
            connected
        };

        let tunnel = self
            .protocol
            .upgrade_client(connected, endpoint.url.clone())
            .await
            .with_context(|| {
                format!(
                    "tunnel upgrade (TLS/WS handshake) failed for {}",
                    endpoint.url
                )
            })?;
        Ok(apply_resolved_endpoint_info(
            tunnel,
            requested_url,
            endpoint.tunnel_prefixes,
        ))
    }
}

struct ResolvedManualTunnel {
    inner: Box<dyn Tunnel>,
    info: TunnelInfo,
}

impl Tunnel for ResolvedManualTunnel {
    fn split(&self) -> SplitTunnel {
        self.inner.split()
    }

    fn info(&self) -> Option<TunnelInfo> {
        Some(self.info.clone())
    }
}

#[derive(Debug)]
struct ResolvedManualEndpoint {
    url: Url,
    tunnel_prefixes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualConnectorStatus {
    Connected,
    Disconnected,
    Connecting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualConnectorSnapshot {
    /// Configured peer URL (stable identity for add/remove).
    pub url: Url,
    /// Winning dial URL when connected via a rewritten scheme; `None` if disconnected
    /// or the live URL equals `url`.
    pub active_url: Option<Url>,
    pub status: ManualConnectorStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualConnectorOptions {
    pub reconnect_interval: Duration,
    pub connect_timeout: Duration,
    pub endpoint_discovery_timeout: Duration,
    pub bind_device: bool,
    pub allow_interface_bind: bool,
    pub tcp_bind: TcpBindOptions,
    pub udp_bind: UdpBindOptions,
    /// CSV scheme preference (`flags.default_protocol`); used for URL×scheme failover.
    #[serde(default = "default_manual_protocol_preference")]
    pub default_protocol: String,
}

fn default_manual_protocol_preference() -> String {
    // Must stay in sync with gen_default_flags() (config/toml.rs): plain udp
    // first (no retransmission on top of inner TCP), tcp as the blocked-UDP
    // fallback. This serde default only kicks in on deserialization paths
    // without flags.default_protocol passthrough, but a split default here
    // would silently prefer TCP for those instances.
    "udp,tcp".to_owned()
}

impl Default for ManualConnectorOptions {
    fn default() -> Self {
        Self {
            reconnect_interval: Duration::from_secs(1),
            connect_timeout: Duration::from_secs(2),
            endpoint_discovery_timeout: Duration::from_secs(20),
            bind_device: false,
            allow_interface_bind: true,
            tcp_bind: TcpBindOptions::default(),
            udp_bind: UdpBindOptions::direct_connect(),
            default_protocol: default_manual_protocol_preference(),
        }
    }
}

impl ManualConnectorOptions {
    fn connect_timeout<TcpSocket: 'static>(
        &self,
        url: &Url,
        protocol: &dyn ClientProtocolUpgrader<TcpSocket>,
    ) -> Duration {
        if is_manual_endpoint_scheme(url.scheme()) {
            self.endpoint_discovery_timeout
        } else {
            protocol
                .connect_timeout(url.scheme())
                .unwrap_or(self.connect_timeout)
        }
    }

    pub(crate) fn socket_context(
        &self,
        transport: ManualTransport,
        ip_version: IpVersion,
    ) -> SocketContext {
        let context = match transport {
            ManualTransport::Tcp(_) => self.tcp_bind.context.clone(),
            ManualTransport::Udp(_) => self.udp_bind.context.clone(),
            ManualTransport::ByteStream => SocketContext::default(),
        };
        context.with_ip_version(ip_version)
    }
}

/// Upper bound for the per-connector reconnect backoff.
///
/// A connector whose peer is behind a blackholed underlay used to be redialed
/// every `reconnect_interval` (1s) forever, each attempt burning up to a full
/// `connect_timeout` — a reconnect storm exactly while the network is down.
/// The backoff slows the probe rate per connector and resets on the first
/// success or when the connector is re-added.
const MAX_MANUAL_RECONNECT_BACKOFF: Duration = Duration::from_secs(30);

/// Cap for a connector that had a live connection before the current outage.
///
/// A transient link flap (netns link down/up, Wi-Fi roam, brief carrier loss)
/// is not a blackholed underlay: the peer is usually back within seconds.
/// Escalating straight to the 30s cap leaves a previously healthy connector
/// asleep long after the path recovered, so keep redials short for a while
/// after it first fails. Prolonged outages still escalate past the window.
const FLAP_RECOVERY_BACKOFF_CAP: Duration = Duration::from_secs(2);
/// How long the short flap-recovery cap applies after the first failure.
const FLAP_RECOVERY_WINDOW: Duration = Duration::from_secs(60);

/// Consecutive-failure gate for one connector URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReconnectBackoff {
    consecutive_failures: u32,
    /// When the current failure streak started; anchors the flap window.
    first_failure_at: std::time::Instant,
    next_attempt: std::time::Instant,
}

impl ReconnectBackoff {
    fn after_failure(
        now: std::time::Instant,
        consecutive_failures: u32,
        base: Duration,
        previously_connected: bool,
        first_failure_at: std::time::Instant,
    ) -> Self {
        // 1st failure → base, 2nd → 2×base, 3rd → 4×base … capped.
        let exponent = consecutive_failures.saturating_sub(1).min(16);
        let recovering_flap = previously_connected
            && now.saturating_duration_since(first_failure_at) < FLAP_RECOVERY_WINDOW;
        let max_delay = if recovering_flap {
            FLAP_RECOVERY_BACKOFF_CAP
                .max(base)
                .min(MAX_MANUAL_RECONNECT_BACKOFF)
        } else {
            MAX_MANUAL_RECONNECT_BACKOFF
        };
        let delay = base.saturating_mul(1u32 << exponent).min(max_delay);
        Self {
            consecutive_failures,
            first_failure_at,
            next_attempt: now + delay,
        }
    }

    fn due(&self, now: std::time::Instant) -> bool {
        now >= self.next_attempt
    }
}

#[derive(Default)]
struct ManualConnectorState {
    connectors: DashSet<Url>,
    reconnecting: DashSet<Url>,
    removed: DashSet<Url>,
    /// Per-connector consecutive failure gate (see [`ReconnectBackoff`]).
    reconnect_backoff: DashMap<Url, ReconnectBackoff>,
    /// Connectors that completed at least one live connection since being
    /// added. Used to keep the post-flap retry short instead of immediately
    /// treating the peer as a blackholed underlay.
    previously_connected: DashSet<Url>,
    state_lock: Mutex<()>,
}

struct ManualConnectorData<H>
where
    H: ManualConnectorHost,
{
    state: Arc<ManualConnectorState>,
    peer_manager: Weak<PeerManagerCore>,
    host: Arc<H>,
    dns: Arc<dyn DnsResolver>,
    endpoint_resolver: Arc<dyn ManualEndpointResolver>,
    protocol: Arc<dyn ClientProtocolUpgrader<<H as VirtualTcpSocketFactory>::Socket>>,
    ring_registry: Arc<RingTunnelRegistry>,
    events: Arc<dyn CoreEventSink>,
    options: ManualConnectorOptions,
}

pub(crate) struct ManualConnectorManager<H>
where
    H: ManualConnectorHost,
{
    data: Arc<ManualConnectorData<H>>,
    task: Mutex<Option<ManualConnectorTask>>,
}

struct ManualConnectorTask {
    cancel: CancellationToken,
    handle: AbortOnDropHandle<()>,
}

struct ReconnectReservation {
    state: Arc<ManualConnectorState>,
    url: Url,
}

impl ReconnectReservation {
    fn new(state: Arc<ManualConnectorState>, url: Url) -> Self {
        Self { state, url }
    }
}

impl Drop for ReconnectReservation {
    fn drop(&mut self) {
        let _state_guard = self
            .state
            .state_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if finish_reconnect_attempt(&self.state, &self.url) {
            tracing::warn!(url = %self.url, "manual connector removed after reconnect");
        }
    }
}

impl<H> ManualConnectorManager<H>
where
    H: ManualConnectorHost,
{
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        peer_manager: Arc<PeerManagerCore>,
        host: Arc<H>,
        dns: Arc<dyn DnsResolver>,
        endpoint_resolver: Arc<dyn ManualEndpointResolver>,
        protocol: Arc<dyn ClientProtocolUpgrader<<H as VirtualTcpSocketFactory>::Socket>>,
        ring_registry: Arc<RingTunnelRegistry>,
        options: ManualConnectorOptions,
        events: Arc<dyn CoreEventSink>,
    ) -> Self {
        let data = Arc::new(ManualConnectorData {
            state: Arc::new(ManualConnectorState::default()),
            peer_manager: Arc::downgrade(&peer_manager),
            host,
            dns,
            endpoint_resolver,
            protocol,
            ring_registry,
            events,
            options,
        });
        Self {
            data,
            task: Mutex::new(None),
        }
    }

    pub fn start(&self) {
        let mut task_slot = lock(&self.task);
        if task_slot
            .as_ref()
            .is_some_and(|task| !task.handle.is_finished())
        {
            return;
        }
        let cancel = CancellationToken::new();
        task_slot.replace(ManualConnectorTask {
            handle: AbortOnDropHandle::new(tokio::spawn(Self::run(
                self.data.clone(),
                cancel.clone(),
            ))),
            cancel,
        });
    }

    pub async fn stop(&self) {
        let task = lock(&self.task).take();
        if let Some(task) = task {
            task.cancel.cancel();
            let _ = task.handle.await;
        }
        let _state_guard = lock(&self.data.state.state_lock);
        restore_interrupted_connectors(&self.data.state);
    }

    pub fn add_connector(&self, url: Url) -> anyhow::Result<()> {
        validate_manual_url(&url)?;
        let _state_guard = lock(&self.data.state.state_lock);
        self.data.state.reconnect_backoff.remove(&url);
        self.data.state.previously_connected.remove(&url);
        self.data.state.removed.remove(&url);
        if !self.data.state.reconnecting.contains(&url) {
            self.data.state.connectors.insert(url);
        }
        Ok(())
    }

    pub fn remove_connector(&self, url: &Url) -> bool {
        let preference =
            crate::config::parse_protocol_preference(&self.data.options.default_protocol);
        let _state_guard = lock(&self.data.state.state_lock);
        if self.data.state.connectors.remove(url).is_some() {
            self.data.state.reconnect_backoff.remove(url);
            self.data.state.previously_connected.remove(url);
            tracing::warn!(%url, "manual connector removed");
            return true;
        }
        // Accept active/rewritten URL from ListConnector so operators can remove
        // the row they see after L1 failover.
        if let Some(configured) =
            find_configured_connector_for_url(&self.data.state.connectors, url, &preference)
        {
            let _ = self.data.state.connectors.remove(&configured);
            self.data.state.reconnect_backoff.remove(&configured);
            self.data.state.previously_connected.remove(&configured);
            tracing::warn!(%url, %configured, "manual connector removed via active/candidate URL");
            return true;
        }
        if self.data.state.reconnecting.contains(url) {
            self.data.state.removed.insert(url.clone());
            self.data.state.reconnect_backoff.remove(url);
            self.data.state.previously_connected.remove(url);
            return true;
        }
        if let Some(configured) =
            find_configured_connector_for_url(&self.data.state.reconnecting, url, &preference)
        {
            self.data.state.reconnect_backoff.remove(&configured);
            self.data.state.previously_connected.remove(&configured);
            self.data.state.removed.insert(configured);
            return true;
        }
        false
    }

    pub fn clear_connectors(&self) {
        let _state_guard = lock(&self.data.state.state_lock);
        self.data.state.connectors.clear();
        self.data.state.reconnect_backoff.clear();
        self.data.state.previously_connected.clear();
        for url in self.data.state.reconnecting.iter() {
            self.data.state.removed.insert(url.key().clone());
        }
    }

    pub fn list_connectors(&self) -> Vec<ManualConnectorSnapshot> {
        let _state_guard = lock(&self.data.state.state_lock);
        let peer_manager = self.data.peer_manager.upgrade();
        let preference =
            crate::config::parse_protocol_preference(&self.data.options.default_protocol);
        let mut snapshots = self
            .data
            .state
            .connectors
            .iter()
            .map(|entry| {
                let configured = entry.key().clone();
                let active = peer_manager.as_ref().and_then(|peer_manager| {
                    active_client_url_for_connector(peer_manager, &configured, &preference)
                });
                let status = if active.is_some() {
                    ManualConnectorStatus::Connected
                } else {
                    ManualConnectorStatus::Disconnected
                };
                let active_url = active.filter(|alive| alive != &configured);
                ManualConnectorSnapshot {
                    url: configured,
                    active_url,
                    status,
                }
            })
            .collect::<Vec<_>>();
        snapshots.extend(self.data.state.reconnecting.iter().map(|entry| {
            ManualConnectorSnapshot {
                url: entry.key().clone(),
                active_url: None,
                status: ManualConnectorStatus::Connecting,
            }
        }));
        snapshots
    }

    async fn run(data: Arc<ManualConnectorData<H>>, cancel: CancellationToken) {
        let mut interval = crate::foundation::time::interval(data.options.reconnect_interval);
        let mut reconnect_tasks = JoinSet::new();

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    for url in take_dead_connectors_for_reconnect(&data) {
                        let task_data = data.clone();
                        let reservation =
                            ReconnectReservation::new(data.state.clone(), url.clone());
                        reconnect_tasks.spawn(async move {
                            let result = reconnect(task_data.clone(), url.clone()).await;
                            // Record the outcome before releasing the reservation:
                            // otherwise the next tick could already pick the URL
                            // up again before the backoff entry exists.
                            if result.is_ok() {
                                task_data.state.reconnect_backoff.remove(&url);
                                task_data.state.previously_connected.insert(url.clone());
                            } else {
                                let now = std::time::Instant::now();
                                let previous = task_data
                                    .state
                                    .reconnect_backoff
                                    .get(&url)
                                    .map(|entry| *entry);
                                let consecutive_failures = previous
                                    .map(|backoff| backoff.consecutive_failures)
                                    .unwrap_or(0)
                                    .saturating_add(1);
                                let first_failure_at = previous
                                    .map(|backoff| backoff.first_failure_at)
                                    .unwrap_or(now);
                                let backoff = ReconnectBackoff::after_failure(
                                    now,
                                    consecutive_failures,
                                    task_data.options.reconnect_interval,
                                    task_data.state.previously_connected.contains(&url),
                                    first_failure_at,
                                );
                                task_data
                                    .state
                                    .reconnect_backoff
                                    .insert(url.clone(), backoff);
                            }
                            drop(reservation);
                            (url, result)
                        });
                    }
                }
                result = reconnect_tasks.join_next(), if !reconnect_tasks.is_empty() => {
                    let Some(result) = result else {
                        continue;
                    };
                    match result {
                        Ok((url, reconnect_result)) => {
                            // A successful reconnect is not a warning; only the
                            // failing outcome deserves warn.
                            if reconnect_result.is_ok() {
                                tracing::info!(?url, ?reconnect_result, "manual reconnect task done");
                            } else {
                                let next_retry_in_ms = data
                                    .state
                                    .reconnect_backoff
                                    .get(&url)
                                    .map(|entry| {
                                        entry
                                            .next_attempt
                                            .saturating_duration_since(std::time::Instant::now())
                                            .as_millis() as u64
                                    })
                                    .unwrap_or(0);
                                tracing::warn!(
                                    ?url,
                                    ?reconnect_result,
                                    next_retry_in_ms,
                                    "manual reconnect attempt failed"
                                );
                            }
                        }
                        Err(error) => {
                            tracing::error!(?error, "manual reconnect task failed");
                        }
                    }
                }
            }
        }

        reconnect_tasks.abort_all();
        while reconnect_tasks.join_next().await.is_some() {}

        let _state_guard = lock(&data.state.state_lock);
        restore_interrupted_connectors(&data.state);
    }
}

fn finish_reconnect_attempt(state: &ManualConnectorState, url: &Url) -> bool {
    if state.reconnecting.remove(url).is_none() {
        return false;
    }
    if state.removed.remove(url).is_some() {
        return true;
    }
    state.connectors.insert(url.clone());
    false
}

fn restore_interrupted_connectors(state: &ManualConnectorState) {
    let interrupted = state
        .reconnecting
        .iter()
        .map(|entry| entry.key().clone())
        .collect::<Vec<_>>();
    for url in interrupted {
        finish_reconnect_attempt(state, &url);
    }
}

fn take_dead_connectors_for_reconnect<H>(data: &ManualConnectorData<H>) -> BTreeSet<Url>
where
    H: ManualConnectorHost,
{
    let _state_guard = lock(&data.state.state_lock);
    let Some(peer_manager) = data.peer_manager.upgrade() else {
        tracing::warn!("peer manager is gone, skip manual reconnect");
        return BTreeSet::new();
    };
    let preference = crate::config::parse_protocol_preference(&data.options.default_protocol);
    let now = std::time::Instant::now();
    let dead_connectors = data
        .state
        .connectors
        .iter()
        .filter_map(|entry| {
            let url = entry.key();
            if active_client_url_for_connector(&peer_manager, url, &preference).is_some() {
                // Still/recovered live: forget the failure streak so the next
                // outage starts again at the base interval, and remember that
                // this URL had a working path (short flap-recovery retries).
                data.state.reconnect_backoff.remove(url);
                data.state.previously_connected.insert(url.clone());
                return None;
            }
            // Backed off after consecutive failures? Leave it in `connectors`
            // (status: Disconnected) until `next_attempt` is due.
            let due = data
                .state
                .reconnect_backoff
                .get(url)
                .map(|backoff| backoff.due(now))
                .unwrap_or(true);
            due.then(|| url.clone())
        })
        .collect::<BTreeSet<_>>();
    for url in &dead_connectors {
        let removed = data.state.connectors.remove(url);
        debug_assert!(removed.is_some());
        let inserted = data.state.reconnecting.insert(url.clone());
        debug_assert!(inserted);
    }
    dead_connectors
}

fn client_url_is_alive(peer_manager: &PeerManagerCore, url: &Url) -> bool {
    peer_manager.get_peer_map().is_client_url_alive(url)
        || peer_manager
            .get_foreign_network_client()
            .is_client_url_alive(url)
}

/// Winning dial URL among preference candidates for a configured connector, if any is alive.
fn active_client_url_for_connector(
    peer_manager: &PeerManagerCore,
    configured: &Url,
    preference: &[String],
) -> Option<Url> {
    crate::config::preference_candidate_urls(configured, preference)
        .into_iter()
        .find(|candidate| client_url_is_alive(peer_manager, candidate))
}

fn find_configured_connector_for_url(
    set: &DashSet<Url>,
    needle: &Url,
    preference: &[String],
) -> Option<Url> {
    set.iter().find_map(|entry| {
        let configured = entry.key();
        crate::config::preference_candidate_urls(configured, preference)
            .iter()
            .any(|candidate| candidate == needle)
            .then(|| configured.clone())
    })
}

async fn resolve_manual_endpoint(
    resolver: &dyn ManualEndpointResolver,
    requested_url: Url,
) -> anyhow::Result<ResolvedManualEndpoint> {
    let mut url = requested_url;
    let mut tunnel_prefixes = Vec::new();
    let mut visited = BTreeSet::new();
    loop {
        if !visited.insert(url.clone()) {
            anyhow::bail!("manual endpoint resolution cycle detected at {url}");
        }
        if ManualTransport::from_url(&url).is_ok() {
            return Ok(ResolvedManualEndpoint {
                url,
                tunnel_prefixes,
            });
        }
        if !is_manual_endpoint_scheme(url.scheme()) {
            anyhow::bail!("unsupported resolved manual connector URL: {url}");
        }
        if tunnel_prefixes.len() >= MAX_MANUAL_ENDPOINT_HOPS {
            anyhow::bail!("manual endpoint resolution exceeded {MAX_MANUAL_ENDPOINT_HOPS} hops");
        }
        tunnel_prefixes.push(url.scheme().to_owned());
        url = convert_idn_to_ascii(resolver.resolve_endpoint(&url).await?)?;
    }
}

/// Attach peer-identity URL for pin lookup / status.
///
/// `identity_url` is the configured peer URI (from `peers`), not a preference-rewritten
/// dial candidate. Pin matching keys off `TunnelInfo.remote_addr`; using the configured
/// URI keeps `peer_public_key` enforcement when failover dials e.g. `udp://` after `tcp://`.
fn apply_resolved_endpoint_info(
    tunnel: Box<dyn Tunnel>,
    identity_url: Url,
    tunnel_prefixes: Vec<String>,
) -> Box<dyn Tunnel> {
    let inner_info = tunnel.info().unwrap_or_default();
    let tunnel_type = if tunnel_prefixes.is_empty() {
        inner_info.tunnel_type.clone()
    } else {
        format!("{}-{}", tunnel_prefixes.join("-"), inner_info.tunnel_type)
    };
    Box::new(ResolvedManualTunnel {
        inner: tunnel,
        info: TunnelInfo {
            local_addr: inner_info.local_addr,
            remote_addr: Some(identity_url.into()),
            resolved_remote_addr: inner_info.resolved_remote_addr.or(inner_info.remote_addr),
            tunnel_type,
        },
    })
}

fn connect_ring_tunnel(
    registry: &RingTunnelRegistry,
    endpoint: &Url,
) -> anyhow::Result<Box<dyn Tunnel>> {
    let remote_id = endpoint
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("ring URL has no peer id: {endpoint}"))?
        .parse()?;
    Ok(registry.connect(remote_id)?.into_tunnel())
}

async fn resolve_reconnect_ip_versions(
    url: &Url,
    connect_timeout: Duration,
    context: SocketContext,
    dns: &dyn DnsResolver,
) -> anyhow::Result<Vec<IpVersion>> {
    if matches!(
        ManualTransport::from_url(url),
        Ok(ManualTransport::ByteStream)
    ) {
        return Ok(vec![IpVersion::Both]);
    }
    if matches!(url.scheme(), "txt" | "srv") {
        return Ok(vec![IpVersion::Both]);
    }

    let addrs = with_timeout_budget(
        "resolve",
        Instant::now(),
        connect_timeout,
        resolve_url_addrs(
            url,
            MANUAL_PREFLIGHT_DEFAULT_PORT,
            context.with_ip_version(IpVersion::Both),
            dns,
        ),
    )
    .await?;
    tracing::info!(?addrs, %url, "manual preflight resolve done");

    let mut ip_versions = Vec::new();
    if addrs.iter().any(SocketAddr::is_ipv4) {
        ip_versions.push(IpVersion::V4);
    }
    if addrs.iter().any(SocketAddr::is_ipv6) {
        ip_versions.push(IpVersion::V6);
    }
    Ok(ip_versions)
}

async fn reconnect<H>(data: Arc<ManualConnectorData<H>>, url: Url) -> anyhow::Result<()>
where
    H: ManualConnectorHost,
{
    validate_manual_url(&url)?;
    // P-AUTO.L1: the configured URL dials first; preference schemes are failover.
    let preference = crate::config::parse_protocol_preference(&data.options.default_protocol);
    let candidates = crate::config::preference_candidate_urls(&url, &preference);
    // Cap total failover time so a long preference list cannot stall reconnect for
    // candidates.len() × connect_timeout × IP versions.
    let per_attempt = data.options.connect_timeout(&url, data.protocol.as_ref());
    let budget = (per_attempt.saturating_mul(3)).max(Duration::from_secs(4));
    // Use std Instant for wall-clock budget (quanta::Instant lacks saturating_duration_since).
    let deadline = std::time::Instant::now() + budget;
    let mut last_error = anyhow::anyhow!("no preference candidates for {url}");
    for candidate in candidates {
        let now = std::time::Instant::now();
        if now >= deadline {
            tracing::warn!(
                %url,
                ?budget,
                "manual preference failover budget exhausted; will retry next cycle"
            );
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        match reconnect_candidate(data.clone(), url.clone(), candidate, remaining).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                // Wrong peer_public_key (admin pin) is not "tcp unreachable" —
                // do not preference-failover to another scheme (would bypass pin
                // if TunnelInfo.remote_addr were the dial candidate).
                if crate::peers::error::anyhow_is_pinned_remote_pubkey_mismatch(&error) {
                    tracing::warn!(
                        %url,
                        %error,
                        "pinned remote pubkey mismatch; skipping preference failover"
                    );
                    return Err(error);
                }
                last_error = error;
            }
        }
    }
    Err(last_error)
}

async fn reconnect_candidate<H>(
    data: Arc<ManualConnectorData<H>>,
    configured_url: Url,
    url: Url,
    budget: Duration,
) -> anyhow::Result<()>
where
    H: ManualConnectorHost,
{
    let connect_timeout = data
        .options
        .connect_timeout(&url, data.protocol.as_ref())
        .min(budget);
    if connect_timeout.is_zero() {
        anyhow::bail!("preference failover budget exhausted before trying {url}");
    }
    tracing::info!(%configured_url, %url, ?connect_timeout, "manual reconnect start");
    let normalized_url = match convert_idn_to_ascii(url.clone()) {
        Ok(url) => url,
        Err(error) => {
            emit_connect_error(&data, &url, IpVersion::Both, &error);
            return Err(error);
        }
    };
    let ip_versions = match if data.host.supports_external_tunnel(normalized_url.scheme()) {
        Ok(vec![IpVersion::Both])
    } else {
        resolve_reconnect_ip_versions(
            &normalized_url,
            connect_timeout,
            ManualTransport::from_url(&normalized_url)
                .ok()
                .map(|transport| data.options.socket_context(transport, IpVersion::Both))
                .unwrap_or_default(),
            data.dns.as_ref(),
        )
        .await
    } {
        Ok(ip_versions) => ip_versions,
        Err(error) => {
            emit_connect_error(&data, &url, IpVersion::Both, &error);
            return Err(error);
        }
    };

    let mut last_error = anyhow::anyhow!("cannot get IP from URL");
    for ip_version in ip_versions {
        let started_at = Instant::now();
        match reconnect_with_ip_version(
            data.clone(),
            configured_url.clone(),
            url.clone(),
            ip_version,
            started_at,
            connect_timeout,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(error) => {
                if crate::peers::error::anyhow_is_pinned_remote_pubkey_mismatch(&error) {
                    return Err(error);
                }
                emit_connect_error(&data, &url, ip_version, &error);
                last_error = error;
            }
        }
    }
    Err(last_error)
}

async fn reconnect_with_ip_version<H>(
    data: Arc<ManualConnectorData<H>>,
    configured_url: Url,
    dial_url: Url,
    ip_version: IpVersion,
    started_at: Instant,
    connect_timeout: Duration,
) -> anyhow::Result<()>
where
    H: ManualConnectorHost,
{
    let endpoint = with_timeout_budget(
        "discover",
        started_at,
        connect_timeout,
        resolve_manual_endpoint(
            data.endpoint_resolver.as_ref(),
            convert_idn_to_ascii(dial_url.clone())?,
        ),
    )
    .await?;
    let uses_external_tunnel = data.host.supports_external_tunnel(endpoint.url.scheme());
    if endpoint.url.scheme() != "ring"
        && !uses_external_tunnel
        && !data.protocol.supports_scheme(endpoint.url.scheme())
    {
        anyhow::bail!(
            "unsupported client protocol upgrader: {}",
            endpoint.url.scheme()
        );
    }
    let transport = (endpoint.url.scheme() != "ring" && !uses_external_tunnel)
        .then(|| ManualTransport::from_url(&endpoint.url))
        .transpose()?;
    let resolved = match transport {
        None | Some(ManualTransport::ByteStream) => None,
        Some(transport) => Some(
            with_timeout_budget("resolve", started_at, connect_timeout, async {
                let peer_manager = data.peer_manager.upgrade().ok_or_else(|| {
                    anyhow::anyhow!("peer manager is gone, cannot resolve connector")
                })?;
                let remote_addr = resolve_remote_addr(
                    peer_manager.as_ref(),
                    data.host.as_ref(),
                    data.dns.as_ref(),
                    &endpoint.url,
                    manual_default_port(&endpoint.url),
                    data.options.socket_context(transport, ip_version),
                )
                .await?;
                let bind_addrs = if data.options.bind_device
                    && data.options.allow_interface_bind
                    && transport.supports_interface_bind()
                {
                    collect_bind_addrs(
                        peer_manager.as_ref(),
                        data.host.as_ref(),
                        transport.is_udp(),
                        remote_addr,
                    )
                    .await?
                } else {
                    Vec::new()
                };
                Ok((remote_addr, bind_addrs))
            })
            .await?,
        ),
    };
    data.events.emit(CoreEvent::ManualConnecting {
        url: configured_url.clone(),
    });

    let tunnel = with_timeout_budget("connect", started_at, connect_timeout, async {
        if endpoint.url.scheme() == "ring" {
            return connect_ring_tunnel(&data.ring_registry, &endpoint.url);
        }
        if uses_external_tunnel {
            return data
                .host
                .connect_external_tunnel(&endpoint.url)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("host did not provide external tunnel for {}", endpoint.url)
                });
        }
        let transport = transport.expect("non-Ring endpoint should have a transport");
        let connected = match resolved {
            Some((remote_addr, bind_addrs)) => {
                connect_resolved(
                    data.host.clone(),
                    transport,
                    remote_addr,
                    bind_addrs,
                    data.options.tcp_bind.clone(),
                    data.options.udp_bind.clone(),
                )
                .await?
            }
            None => {
                ConnectedTransport::ByteStream(data.host.connect_byte_stream(&endpoint.url).await?)
            }
        };
        data.protocol.upgrade_client(connected, endpoint.url).await
    })
    .await?;
    // Pin lookup keys off configured peer URI, not the dialed preference candidate.
    let tunnel =
        apply_resolved_endpoint_info(tunnel, configured_url.clone(), endpoint.tunnel_prefixes);
    let peer_manager = data
        .peer_manager
        .upgrade()
        .ok_or_else(|| anyhow::anyhow!("peer manager is gone, cannot reconnect"))?;
    let (peer_id, conn_id) =
        with_timeout_budget("handshake", started_at, connect_timeout, async move {
            peer_manager
                .add_client_tunnel_with_peer_id_hint(tunnel, true, None)
                .await
                .map_err(anyhow::Error::from)
        })
        .await?;
    tracing::info!(peer_id, %conn_id, %configured_url, %dial_url, "manual reconnect succeeded");
    Ok(())
}

pub(crate) async fn connect_resolved<H>(
    host: Arc<H>,
    transport: ManualTransport,
    remote_addr: SocketAddr,
    bind_addrs: Vec<SocketAddr>,
    tcp_bind: TcpBindOptions,
    udp_bind: UdpBindOptions,
) -> anyhow::Result<ConnectedTransport<<H as VirtualTcpSocketFactory>::Socket>>
where
    H: ManualConnectorHost,
{
    match transport {
        ManualTransport::Tcp(purpose) => {
            transport::connect_tcp(host, remote_addr, bind_addrs, tcp_bind, purpose)
                .await
                .map(ConnectedTransport::Tcp)
        }
        ManualTransport::Udp(mode) => {
            transport::connect_udp(host, remote_addr, bind_addrs, udp_bind, mode)
                .await
                .map(ConnectedTransport::Udp)
        }
        ManualTransport::ByteStream => {
            anyhow::bail!("external byte streams do not use an IP transport address")
        }
    }
}

pub(crate) async fn resolve_remote_addr<H>(
    peer_manager: &PeerManagerCore,
    host: &H,
    dns: &dyn DnsResolver,
    url: &Url,
    default_port: u16,
    context: SocketContext,
) -> anyhow::Result<SocketAddr>
where
    H: ManualConnectorHost,
{
    let ip_version = context.ip_version;
    let addrs = resolve_url_addrs(url, default_port, context.clone(), dns).await?;
    let mut usable = Vec::new();
    let mut rejected_reason = None;
    for addr in addrs {
        let SocketAddr::V6(v6_addr) = addr else {
            usable.push(addr);
            continue;
        };
        if peer_manager.is_easytier_managed_ipv6(v6_addr.ip()).await {
            rejected_reason = Some(format!(
                "{url} resolves to EasyTier-managed IPv6 {}",
                v6_addr.ip()
            ));
            continue;
        }
        match host.local_addr_for_remote(addr, context.clone()).await {
            Ok(SocketAddr::V6(local_addr))
                if peer_manager.is_easytier_managed_ipv6(local_addr.ip()).await =>
            {
                rejected_reason = Some(format!(
                    "{url} would use EasyTier-managed IPv6 {} as local source for {v6_addr}",
                    local_addr.ip()
                ));
            }
            Ok(_) => usable.push(addr),
            Err(error) => return Err(error),
        }
    }

    if usable.is_empty() {
        if let Some(reason) = rejected_reason {
            anyhow::bail!("{reason}, refusing overlay-backed underlay connection");
        }
        return Err(TunnelError::NoDnsRecordFound(ip_version).into());
    }
    usable
        .choose(&mut rand::rng())
        .copied()
        .ok_or_else(|| TunnelError::NoDnsRecordFound(ip_version).into())
}

pub(crate) async fn collect_bind_addrs<H>(
    peer_manager: &PeerManagerCore,
    host: &H,
    is_udp: bool,
    remote_addr: SocketAddr,
) -> anyhow::Result<Vec<SocketAddr>>
where
    H: ManualConnectorHost,
{
    if is_udp && remote_addr.is_ipv6() {
        return Ok(Vec::new());
    }

    let addrs = host.interface_addrs().await?;
    if remote_addr.is_ipv4() {
        let mut ret = Vec::new();
        for addr in addrs.interface_ipv4s {
            // L0: do not bind overlay / managed VIP as underlay source.
            if peer_manager.is_easytier_managed_ipv4(&addr).await {
                continue;
            }
            ret.push(SocketAddr::new(IpAddr::V4(addr), 0));
        }
        return Ok(ret);
    }

    let mut ipv6s = addrs.interface_ipv6s;
    ipv6s.extend(addrs.public_ipv6);
    let mut ret = Vec::new();
    for addr in ipv6s {
        if !peer_manager.is_easytier_managed_ipv6(&addr).await {
            ret.push(SocketAddr::new(IpAddr::V6(addr), 0));
        }
    }
    Ok(ret)
}

/// Order resolved dial addresses so every one is tried in a predictable order:
/// IPv4 first, then IPv6, preserving resolver order within each family.
///
/// A dual-stack host frequently has A records that work and AAAA records that
/// blackhole (no global IPv6 default, or a broken upstream). The old
/// single-random-pick dial lost that coin flip and burned the whole budget on
/// the unreachable family; [`ManualTunnelConnector::connect`] now walks this
/// list with a per-address budget, so IPv4 is simply preferred first.
fn order_dial_addrs(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let (v4, v6): (Vec<_>, Vec<_>) = addrs.into_iter().partition(SocketAddr::is_ipv4);
    v4.into_iter().chain(v6).collect()
}

pub(crate) async fn resolve_url_addrs(
    url: &Url,
    default_port: u16,
    context: SocketContext,
    dns: &dyn DnsResolver,
) -> anyhow::Result<Vec<SocketAddr>> {
    let ip_version = context.ip_version;
    let host = url
        .host()
        .ok_or_else(|| anyhow::anyhow!("URL has no host: {url}"))?;
    let port = url.port().unwrap_or(default_port);
    let addrs = match host {
        url::Host::Ipv4(addr) => vec![SocketAddr::new(IpAddr::V4(addr), port)],
        url::Host::Ipv6(addr) => vec![SocketAddr::new(IpAddr::V6(addr), port)],
        url::Host::Domain(host) => dns
            .resolve(DnsQuery::new(host, context))
            .await?
            .into_iter()
            .map(|addr| SocketAddr::new(addr, port))
            .collect(),
    };
    let addrs = addrs
        .into_iter()
        .filter(|addr| match ip_version {
            IpVersion::V4 => addr.is_ipv4(),
            IpVersion::V6 => addr.is_ipv6(),
            IpVersion::Both => true,
        })
        .collect::<Vec<_>>();
    if addrs.is_empty() {
        return Err(TunnelError::NoDnsRecordFound(ip_version).into());
    }
    Ok(addrs)
}

pub(crate) fn convert_idn_to_ascii(mut url: Url) -> anyhow::Result<Url> {
    if url.is_special() {
        return Ok(url);
    }
    if let Some(domain) = url.domain() {
        let domain = percent_decode_str(domain).decode_utf8()?;
        let domain = idna::domain_to_ascii(&domain)?;
        url.set_host(Some(&domain))?;
    }
    Ok(url)
}

fn emit_connect_error<H>(
    data: &ManualConnectorData<H>,
    url: &Url,
    ip_version: IpVersion,
    error: &anyhow::Error,
) where
    H: ManualConnectorHost,
{
    data.events.emit(CoreEvent::ManualConnectError {
        url: url.clone(),
        ip_version,
        error: format!("{error:#?}"),
    });
}

async fn with_timeout_budget<T, F>(
    stage: &'static str,
    started_at: Instant,
    total_timeout: Duration,
    future: F,
) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
{
    let remaining = total_timeout
        .checked_sub(started_at.elapsed())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| anyhow::anyhow!("{stage} timeout after {:?}", started_at.elapsed()))?;
    crate::foundation::time::timeout(remaining, future)
        .await
        .map_err(|_| anyhow::anyhow!("{stage} timeout after {remaining:?}"))?
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crate::socket::udp::UdpSessionProtocol;

    use super::*;

    fn reserve_pending_connector(
        state: &Arc<ManualConnectorState>,
        url: &Url,
    ) -> ReconnectReservation {
        let _state_guard = state.state_lock.lock().unwrap();
        assert!(state.connectors.remove(url).is_some());
        assert!(state.reconnecting.insert(url.clone()));
        ReconnectReservation::new(state.clone(), url.clone())
    }

    fn assert_connector_is_pending(state: &ManualConnectorState, url: &Url) {
        assert!(state.connectors.contains(url));
        assert!(!state.reconnecting.contains(url));
        assert!(!state.removed.contains(url));
    }

    #[test]
    fn idn_normalization_covers_connector_schemes_and_url_round_trips() {
        let cases = [
            ("example.com", "example.com"),
            ("test.org:8080/path", "test.org:8080/path"),
            ("räksmörgås.nu", "xn--rksmrgs-5wao1o.nu"),
            ("中文.测试", "xn--fiq228c.xn--0zwm56d"),
            ("räksmörgås.nu:8080", "xn--rksmrgs-5wao1o.nu:8080"),
            ("例子.测试/path", "xn--fsqu00a.xn--0zwm56d/path"),
            ("中文.测试:9000/api", "xn--fiq228c.xn--0zwm56d:9000/api"),
            ("räksmörgås.nu:8080/path", "xn--rksmrgs-5wao1o.nu:8080/path"),
            (
                "中文.测试:8000/用户/管理",
                "xn--fiq228c.xn--0zwm56d:8000/%E7%94%A8%E6%88%B7/%E7%AE%A1%E7%90%86",
            ),
            ("[2001:db8::1]:8080", "[2001:db8::1]:8080"),
            ("[2001:db8::1]/path", "[2001:db8::1]/path"),
            (
                "[2001:db8::1]/路径/资源",
                "[2001:db8::1]/%E8%B7%AF%E5%BE%84/%E8%B5%84%E6%BA%90",
            ),
        ];
        let schemes = ["tcp", "udp", "ws", "wss", "wg", "quic", "http", "https"];

        for (host_part, expected_host_part) in cases {
            for scheme in schemes {
                for round_trip in [false, true] {
                    let input = Url::parse(&format!("{scheme}://{host_part}")).unwrap();
                    let input = if round_trip {
                        input.to_string().parse().unwrap()
                    } else {
                        input
                    };
                    let actual = convert_idn_to_ascii(input.clone()).unwrap().to_string();
                    let mut expected = format!("{scheme}://{expected_host_part}");
                    if input.is_special()
                        && actual.ends_with('/')
                        && !expected_host_part.ends_with('/')
                    {
                        expected.push('/');
                    }
                    assert_eq!(actual, expected, "scheme={scheme}, input={host_part}");
                }
            }
        }
    }

    struct StaticDnsResolver {
        ips: Vec<IpAddr>,
        queries: Mutex<Vec<DnsQuery>>,
    }

    struct ChainedEndpointResolver;

    struct CyclingEndpointResolver;

    #[async_trait]
    impl ManualEndpointResolver for ChainedEndpointResolver {
        async fn resolve_endpoint(&self, url: &Url) -> anyhow::Result<Url> {
            match url.scheme() {
                "http" => Ok("txt://discovery.example".parse().unwrap()),
                "txt" => Ok("tcp://peer.example:12000".parse().unwrap()),
                scheme => anyhow::bail!("unexpected endpoint scheme: {scheme}"),
            }
        }
    }

    #[async_trait]
    impl ManualEndpointResolver for CyclingEndpointResolver {
        async fn resolve_endpoint(&self, url: &Url) -> anyhow::Result<Url> {
            Ok(url.clone())
        }
    }

    #[async_trait]
    impl DnsResolver for StaticDnsResolver {
        async fn resolve(&self, query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
            self.queries.lock().unwrap().push(query);
            Ok(self.ips.clone())
        }
    }

    #[test]
    fn manual_transport_maps_ip_protocols_to_their_socket_boundary() {
        let cases = [
            (
                "tcp://127.0.0.1:1",
                ManualTransport::Tcp(TcpSocketPurpose::ManualConnect),
            ),
            (
                "ws://127.0.0.1:1",
                ManualTransport::Tcp(TcpSocketPurpose::ManualConnect),
            ),
            (
                "wss://127.0.0.1:1",
                ManualTransport::Tcp(TcpSocketPurpose::ManualConnect),
            ),
            (
                "faketcp://127.0.0.1:1",
                ManualTransport::Tcp(TcpSocketPurpose::FakeTcp),
            ),
            (
                "udp://127.0.0.1:1",
                ManualTransport::Udp(UdpSessionMode::EasyTierMux),
            ),
            (
                "wg://127.0.0.1:1",
                ManualTransport::Udp(UdpSessionMode::Classified(UdpSessionProtocol::WireGuard)),
            ),
            (
                "quic://127.0.0.1:1",
                ManualTransport::Udp(UdpSessionMode::Classified(UdpSessionProtocol::Quic)),
            ),
            ("ring://local", ManualTransport::ByteStream),
            ("unix:///tmp/easytier.sock", ManualTransport::ByteStream),
        ];

        for (url, expected) in cases {
            assert_eq!(
                ManualTransport::from_url(&url.parse().unwrap()).unwrap(),
                expected
            );
        }
        assert!(ManualTransport::from_url(&"http://127.0.0.1:1".parse().unwrap()).is_err());
        assert!(validate_manual_url(&"http://127.0.0.1:1".parse().unwrap()).is_ok());
    }

    #[tokio::test]
    async fn manual_endpoint_resolution_preserves_the_discovery_chain() {
        let endpoint = resolve_manual_endpoint(
            &ChainedEndpointResolver,
            "http://discovery.example".parse().unwrap(),
        )
        .await
        .unwrap();

        assert_eq!(endpoint.url.as_str(), "tcp://peer.example:12000");
        assert_eq!(endpoint.tunnel_prefixes, ["http", "txt"]);
    }

    #[tokio::test]
    async fn manual_endpoint_resolution_rejects_cycles() {
        let error = resolve_manual_endpoint(
            &CyclingEndpointResolver,
            "http://discovery.example".parse().unwrap(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("cycle detected"));
    }

    #[tokio::test]
    async fn txt_discovery_does_not_require_address_records() {
        let resolver = StaticDnsResolver {
            ips: Vec::new(),
            queries: Mutex::new(Vec::new()),
        };
        let versions = resolve_reconnect_ip_versions(
            &"txt://discovery.example".parse().unwrap(),
            Duration::from_secs(1),
            SocketContext::default(),
            &resolver,
        )
        .await
        .unwrap();

        assert_eq!(versions, [IpVersion::Both]);
        assert!(resolver.queries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn external_byte_stream_does_not_require_address_records() {
        let resolver = StaticDnsResolver {
            ips: Vec::new(),
            queries: Mutex::new(Vec::new()),
        };
        let versions = resolve_reconnect_ip_versions(
            &"ring://local".parse().unwrap(),
            Duration::from_secs(1),
            SocketContext::default(),
            &resolver,
        )
        .await
        .unwrap();

        assert_eq!(versions, [IpVersion::Both]);
        assert!(resolver.queries.lock().unwrap().is_empty());
    }

    #[test]
    fn external_protocol_and_discovery_timeouts_are_explicit() {
        struct Protocol;

        #[async_trait]
        impl ClientProtocolUpgrader<()> for Protocol {
            fn supports_scheme(&self, scheme: &str) -> bool {
                scheme == "external"
            }

            fn connect_timeout(&self, scheme: &str) -> Option<Duration> {
                (scheme == "external").then_some(Duration::from_secs(20))
            }

            async fn upgrade_client(
                &self,
                _connected: ConnectedTransport<()>,
                _requested_url: Url,
            ) -> anyhow::Result<Box<dyn Tunnel>> {
                unreachable!()
            }
        }

        let options = ManualConnectorOptions::default();
        assert_eq!(
            options.connect_timeout(&"external://127.0.0.1".parse().unwrap(), &Protocol),
            Duration::from_secs(20)
        );
        assert_eq!(
            options.connect_timeout(&"txt://example.com".parse().unwrap(), &Protocol),
            Duration::from_secs(20)
        );
        assert_eq!(
            options.connect_timeout(&"tcp://127.0.0.1".parse().unwrap(), &Protocol),
            Duration::from_secs(2)
        );
    }

    #[tokio::test]
    async fn resolver_receives_instance_socket_context_and_filters_family() {
        let resolver = StaticDnsResolver {
            ips: vec![IpAddr::from([127, 0, 0, 1]), Ipv6Addr::LOCALHOST.into()],
            queries: Mutex::new(Vec::new()),
        };
        let url: Url = "udp://example.com:12000".parse().unwrap();

        let addrs = resolve_url_addrs(
            &url,
            crate::connectivity::protocol::protocol_default_port("tcp").unwrap(),
            SocketContext::default()
                .with_ip_version(IpVersion::V6)
                .with_socket_mark(Some(7)),
            &resolver,
        )
        .await
        .unwrap();

        assert_eq!(addrs, vec!["[::1]:12000".parse().unwrap()]);
        assert_eq!(
            resolver.queries.lock().unwrap().as_slice(),
            &[DnsQuery::new(
                "example.com",
                SocketContext {
                    ip_version: IpVersion::V6,
                    socket_mark: Some(7),
                    netns: None,
                }
            )]
        );
    }

    #[tokio::test]
    async fn timeout_budget_reports_the_active_stage() {
        let error =
            with_timeout_budget("connect", Instant::now(), Duration::from_millis(1), async {
                crate::foundation::time::sleep(Duration::from_millis(20)).await;
                Ok::<(), anyhow::Error>(())
            })
            .await
            .unwrap_err();

        assert!(error.to_string().contains("connect timeout after"));
    }

    #[test]
    fn interrupted_reconnects_return_to_the_pending_set_unless_removed() {
        let state = ManualConnectorState::default();
        let retained: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        let deleted: Url = "udp://127.0.0.1:11010".parse().unwrap();
        state.reconnecting.insert(retained.clone());
        state.reconnecting.insert(deleted.clone());
        state.removed.insert(deleted.clone());

        restore_interrupted_connectors(&state);
        restore_interrupted_connectors(&state);

        assert!(state.connectors.contains(&retained));
        assert!(!state.connectors.contains(&deleted));
        assert!(state.reconnecting.is_empty());
        assert!(state.removed.is_empty());
    }

    #[test]
    fn reconnect_reservation_restores_connector_on_normal_drop() {
        let state = Arc::new(ManualConnectorState::default());
        let url: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        state.connectors.insert(url.clone());

        let reservation = reserve_pending_connector(&state, &url);
        assert!(!state.connectors.contains(&url));
        assert!(state.reconnecting.contains(&url));

        drop(reservation);

        assert_connector_is_pending(&state, &url);
    }

    #[tokio::test]
    async fn reconnect_reservation_restores_connector_after_attempt_panic() {
        let state = Arc::new(ManualConnectorState::default());
        let url: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        state.connectors.insert(url.clone());
        let reservation = reserve_pending_connector(&state, &url);

        let task = tokio::spawn(async move {
            let _reservation = reservation;
            panic!("reconnect attempt panic");
        });
        assert!(task.await.unwrap_err().is_panic());
        assert_connector_is_pending(&state, &url);

        let retry_reservation = reserve_pending_connector(&state, &url);
        drop(retry_reservation);
        assert_connector_is_pending(&state, &url);
    }

    #[tokio::test]
    async fn reconnect_reservation_restores_connector_after_attempt_abort() {
        let state = Arc::new(ManualConnectorState::default());
        let url: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        state.connectors.insert(url.clone());
        let reservation = reserve_pending_connector(&state, &url);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();

        let task = tokio::spawn(async move {
            let _reservation = reservation;
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        started_rx.await.unwrap();
        task.abort();

        assert!(task.await.unwrap_err().is_cancelled());
        assert_connector_is_pending(&state, &url);

        let retry_reservation = reserve_pending_connector(&state, &url);
        drop(retry_reservation);
        assert_connector_is_pending(&state, &url);
    }

    #[test]
    fn reconnect_reservation_does_not_restore_removed_connector() {
        let state = Arc::new(ManualConnectorState::default());
        let url: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        state.connectors.insert(url.clone());
        let reservation = reserve_pending_connector(&state, &url);
        state.removed.insert(url.clone());

        drop(reservation);

        assert!(!state.connectors.contains(&url));
        assert!(!state.reconnecting.contains(&url));
        assert!(!state.removed.contains(&url));
    }

    #[test]
    fn order_dial_addrs_prefers_ipv4_then_keeps_resolver_order() {
        let addrs: Vec<SocketAddr> = vec![
            "[2001:db8::1]:443".parse().unwrap(),
            "203.0.113.2:443".parse().unwrap(),
            "[2001:db8::2]:443".parse().unwrap(),
            "198.51.100.1:443".parse().unwrap(),
        ];
        assert_eq!(
            order_dial_addrs(addrs),
            vec![
                "203.0.113.2:443".parse::<SocketAddr>().unwrap(),
                "198.51.100.1:443".parse::<SocketAddr>().unwrap(),
                "[2001:db8::1]:443".parse::<SocketAddr>().unwrap(),
                "[2001:db8::2]:443".parse::<SocketAddr>().unwrap(),
            ]
        );
    }

    #[test]
    fn reconnect_backoff_escalates_from_base_and_caps() {
        let base = Duration::from_secs(1);
        let now = std::time::Instant::now();

        let first = ReconnectBackoff::after_failure(now, 1, base, false, now);
        assert_eq!(first.consecutive_failures, 1);
        assert_eq!(first.first_failure_at, now);
        assert_eq!(first.next_attempt - now, Duration::from_secs(1));
        assert!(!first.due(now));
        assert!(first.due(now + Duration::from_secs(1)));

        let second = ReconnectBackoff::after_failure(now, 2, base, false, now);
        assert_eq!(second.next_attempt - now, Duration::from_secs(2));

        let fifth = ReconnectBackoff::after_failure(now, 5, base, false, now);
        assert_eq!(fifth.next_attempt - now, Duration::from_secs(16));

        // Capped: never further apart than MAX_MANUAL_RECONNECT_BACKOFF, even
        // after the exponent clamp (u32::MAX must not shift-overflow).
        for failures in [10u32, 40, u32::MAX] {
            let capped = ReconnectBackoff::after_failure(now, failures, base, false, now);
            assert_eq!(capped.next_attempt - now, MAX_MANUAL_RECONNECT_BACKOFF);
        }
    }

    #[test]
    fn reconnect_backoff_keeps_flap_cap_for_previously_connected_connectors() {
        let base = Duration::from_secs(1);
        let first_failure = std::time::Instant::now();

        // A connector that had a live path before the outage stays at the
        // short flap cap well past the old 8s/16s backoff steps.
        let first = ReconnectBackoff::after_failure(first_failure, 1, base, true, first_failure);
        assert_eq!(first.next_attempt - first_failure, Duration::from_secs(1));

        for failures in [2u32, 3, 5, 10, 40] {
            let at = first_failure + Duration::from_secs(20);
            let backoff = ReconnectBackoff::after_failure(at, failures, base, true, first_failure);
            assert!(
                backoff.next_attempt - at <= FLAP_RECOVERY_BACKOFF_CAP,
                "failures={failures} delayed {:?}",
                backoff.next_attempt - at
            );
            assert_eq!(backoff.first_failure_at, first_failure);
        }

        // Past the flap window a still-dead connector resumes full escalation.
        let beyond_window = first_failure + FLAP_RECOVERY_WINDOW + Duration::from_secs(1);
        let escalated =
            ReconnectBackoff::after_failure(beyond_window, 5, base, true, first_failure);
        assert_eq!(
            escalated.next_attempt - beyond_window,
            Duration::from_secs(16)
        );
    }

    #[test]
    fn never_connected_connector_still_uses_full_backoff() {
        let base = Duration::from_secs(1);
        let now = std::time::Instant::now();
        let backoff = ReconnectBackoff::after_failure(now, 5, base, false, now);
        assert_eq!(backoff.next_attempt - now, Duration::from_secs(16));
    }
}
