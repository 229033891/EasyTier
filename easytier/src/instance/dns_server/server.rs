use anyhow::{Context, Result};
use hickory_net::runtime::Time;
use hickory_net::udp::MAX_RECEIVE_BUFFER_SIZE;
use hickory_net::xfer::Protocol;
use hickory_proto::rr;
use hickory_proto::rr::LowerName;
use hickory_resolver::config::{
    ConnectionConfig, NameServerConfig, ProtocolConfig, ResolverOpts, ServerOrderingStrategy,
};
use hickory_server::server::Server as HickoryDnsServer;
use hickory_server::server::{Request, RequestHandler, ResponseHandler, ResponseInfo};
use hickory_server::store::forwarder::{ForwardConfig, ForwardZoneHandler};
use hickory_server::store::in_memory::InMemoryZoneHandler;
use hickory_server::zone_handler::{AxfrPolicy, Catalog, ZoneHandler, ZoneType};
use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::RwLock;
#[cfg(test)]
use tokio::sync::RwLockReadGuard;

use crate::common::dns::{
    get_default_resolver_config, magic_dns_forward_connector, read_system_dns_conf,
};

use super::config::{GeneralConfig, Record, RunConfig, SplitForwarderConfig};

pub struct Server {
    server: HickoryDnsServer<CatalogRequestHandler>,
    catalog: Arc<RwLock<Catalog>>,
    general_config: GeneralConfig,
    udp_local_addr: Option<SocketAddr>,
    excluded_forward_nameservers: Vec<IpAddr>,
    applied_split_zones: Mutex<BTreeSet<String>>,
}

struct CatalogRequestHandler {
    catalog: Arc<RwLock<Catalog>>,
}

impl CatalogRequestHandler {
    fn new(catalog: Arc<RwLock<Catalog>>) -> CatalogRequestHandler {
        Self { catalog }
    }
}

#[async_trait::async_trait]
impl RequestHandler for CatalogRequestHandler {
    async fn handle_request<R: ResponseHandler, T: Time>(
        &self,
        request: &Request,
        response_handle: R,
    ) -> ResponseInfo {
        self.catalog
            .read()
            .await
            .handle_request::<R, T>(request, response_handle)
            .await
    }
}

pub fn build_authority(domain: &str, records: &[Record]) -> Result<InMemoryZoneHandler> {
    let zone = rr::Name::from_str(domain)?;
    let mut authority = InMemoryZoneHandler::empty(zone, ZoneType::Primary, AxfrPolicy::Deny);
    for record in records.iter() {
        let r = record.try_into()?;
        authority.upsert_mut(r, 0);
    }
    Ok(authority)
}

/// Parse one upstream entry (`1.1.1.1`, `1.1.1.1:53`, `udp://1.1.1.1:53`, `tcp://…`).
pub fn parse_upstream_nameserver(raw: &str) -> Result<Vec<NameServerConfig>> {
    let raw = raw.trim();
    if raw.is_empty() {
        anyhow::bail!("empty upstream DNS entry");
    }

    let (proto_hint, hostport) = if let Some(rest) = raw.strip_prefix("udp://") {
        (Some(Protocol::Udp), rest)
    } else if let Some(rest) = raw.strip_prefix("tcp://") {
        (Some(Protocol::Tcp), rest)
    } else if raw.contains("://") {
        anyhow::bail!(
            "unsupported upstream DNS scheme in `{raw}` (first phase: udp:// or tcp:// only)"
        );
    } else {
        (None, raw)
    };

    // Bare IPv6 (e.g. `fd00::1`) contains `:`; only treat `host:port` when the
    // host side has no colon (IPv4 / hostname), or when brackets are used.
    let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
        if let Some((addr, rest)) = h.split_once("]:") {
            (
                addr,
                rest.parse::<u16>()
                    .with_context(|| format!("invalid upstream DNS port in `{raw}`"))?,
            )
        } else {
            (h.trim_end_matches(']'), 53u16)
        }
    } else if let Some((h, p)) = hostport.rsplit_once(':')
        && !h.is_empty()
        && !h.contains(':')
        && p.parse::<u16>().is_ok()
    {
        (
            h,
            p.parse::<u16>()
                .with_context(|| format!("invalid upstream DNS port in `{raw}`"))?,
        )
    } else {
        (hostport, 53)
    };

    let ip: IpAddr = host
        .parse()
        .with_context(|| format!("invalid upstream DNS address `{raw}`"))?;

    let protocols: Vec<ProtocolConfig> = match proto_hint {
        Some(Protocol::Udp) => vec![ProtocolConfig::Udp],
        Some(Protocol::Tcp) => vec![ProtocolConfig::Tcp],
        Some(_) => vec![ProtocolConfig::Udp],
        // Bare IP: one NameServerConfig with UDP+TCP connections so TCP is not
        // a separate pool entry that a 800ms pool deadline never reaches.
        None => vec![ProtocolConfig::Udp, ProtocolConfig::Tcp],
    };

    let connections = protocols
        .into_iter()
        .map(|protocol| {
            let mut conn = ConnectionConfig::new(protocol);
            conn.port = port;
            conn
        })
        .collect();
    // NXDOMAIN from an authoritative upstream must stick (dns-policy §6).
    Ok(vec![NameServerConfig::new(ip, true, connections)])
}

fn ordered_failover_opts() -> ResolverOpts {
    let mut opts = ResolverOpts::default();
    // Same budget as underlay / STUN (`apply_bounded_resolver_budget`): short
    // pool deadline, no RetryDnsHandle restarts, concurrent probe of next NS.
    crate::common::dns::apply_bounded_resolver_budget(&mut opts);
    opts
}

fn build_forward_config_from_servers(
    servers: &[String],
    excluded: &[IpAddr],
) -> Result<ForwardConfig> {
    // One bad entry must not abort MagicDNS / hot-reload (dns-policy-audit BUG-2).
    // Warn + skip invalid lines; only fail when nothing usable remains.
    let mut group: Vec<NameServerConfig> = Vec::new();
    for entry in servers {
        let parsed = match parse_upstream_nameserver(entry) {
            Ok(nss) => nss,
            Err(e) => {
                tracing::warn!(
                    upstream = %entry,
                    error = %e,
                    "skipping invalid upstream DNS entry"
                );
                continue;
            }
        };
        for ns in parsed {
            if excluded.contains(&ns.ip) {
                tracing::warn!(
                    upstream = %ns.ip,
                    "skipping upstream DNS that matches excluded/fake MagicDNS address"
                );
                continue;
            }
            group.push(ns);
        }
    }
    if group.is_empty() {
        anyhow::bail!("all configured upstream DNS entries were empty, invalid, or excluded");
    }
    Ok(ForwardConfig {
        name_servers: group,
        options: Some(ordered_failover_opts()),
    })
}

fn build_system_forward_config(excluded: &[IpAddr]) -> Result<ForwardConfig> {
    // B1: empty / unusable upstream_dns → system DNS nameservers, but apply the
    // same failover budget as explicit `upstream_dns` (Windows `read_system_conf`
    // otherwise returns ResolverOpts::default: 2 concurrent × 5s × 2 attempts).
    let system_conf =
        read_system_dns_conf().unwrap_or((get_default_resolver_config(), ResolverOpts::default()));
    let servers: Vec<_> = system_conf
        .0
        .name_servers()
        .iter()
        .filter(|&x| !excluded.contains(&x.ip))
        .cloned()
        .collect();
    if servers.is_empty() {
        anyhow::bail!("no usable system upstream DNS after exclusions (or system DNS unavailable)");
    }
    Ok(ForwardConfig {
        name_servers: servers,
        options: Some(ordered_failover_opts()),
    })
}

/// Startup / `Server::new` root forwarder build.
///
/// Custom upstreams all unusable → fall back to system DNS (node must still start).
/// Hot-reload must **not** use this path for that case — see [`Server::reload_root_forwarder`]
/// (keep previous forwarder so a bad edit cannot silently bypass enterprise resolvers).
fn build_forward_config(config: &RunConfig) -> Result<ForwardConfig> {
    let excluded = config.excluded_forward_nameservers();

    if !config.forward_nameservers().is_empty() {
        match build_forward_config_from_servers(config.forward_nameservers(), excluded) {
            Ok(fc) => return Ok(fc),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "all configured upstream_dns entries unusable; falling back to system DNS"
                );
            }
        }
    }

    build_system_forward_config(excluded)
}

fn normalize_forward_zone(domain: &str) -> Result<String> {
    let trimmed = domain.trim().trim_end_matches('.').trim();
    if trimmed.is_empty() {
        anyhow::bail!("empty split forwarder domain");
    }
    Ok(format!("{}.", trimmed.to_ascii_lowercase()))
}

impl Server {
    pub fn new(config: RunConfig) -> Result<Self> {
        Self::try_new(config)
    }

    fn try_new(config: RunConfig) -> Result<Self> {
        let mut catalog = Catalog::new();
        for (domain, records) in config.zones().iter() {
            let zone = rr::Name::from_str(domain.as_str())?;
            let authroty = build_authority(domain, records)?;
            catalog.upsert(zone.clone().into(), vec![Arc::new(authroty)]);
        }

        // Split forwarders (domain suffix → dedicated upstreams). Catalog
        // longest-match makes these win over the root forwarder but lose to
        // more-specific hosts / MagicDNS route zones when names overlap.
        // One bad split row must not abort Server::new (R1): warn + skip.
        let excluded = config.excluded_forward_nameservers().clone();
        let mut applied_split_zones = BTreeSet::new();
        for split in config.split_forwarders() {
            if split.domains.is_empty() || split.servers.is_empty() {
                continue;
            }
            let forward_config = match build_forward_config_from_servers(&split.servers, &excluded)
            {
                Ok(fc) => fc,
                Err(e) => {
                    tracing::warn!(
                        servers = ?split.servers,
                        error = %e,
                        "skipping split forwarder with no usable servers"
                    );
                    continue;
                }
            };
            for domain in &split.domains {
                let zone = match normalize_forward_zone(domain) {
                    Ok(z) => z,
                    Err(e) => {
                        tracing::warn!(
                            domain = %domain,
                            error = %e,
                            "skipping invalid split forwarder domain"
                        );
                        continue;
                    }
                };
                let auth = match ForwardZoneHandler::builder_with_config(
                    forward_config.clone(),
                    magic_dns_forward_connector(),
                )
                .build()
                {
                    Ok(a) => a,
                    Err(e) => {
                        tracing::warn!(
                            zone = %zone,
                            error = %e,
                            "skipping split forwarder zone (ForwardZoneHandler build failed)"
                        );
                        continue;
                    }
                };
                let Ok(lower) = LowerName::from_str(&zone) else {
                    tracing::warn!(zone = %zone, "skipping invalid split forwarder zone name");
                    continue;
                };
                catalog.upsert(lower, vec![Arc::new(auth)]);
                tracing::info!(
                    zone = %zone,
                    servers = ?split.servers,
                    "MagicDNS split forwarder zone installed"
                );
                applied_split_zones.insert(zone);
            }
        }

        let forward_config = build_forward_config(&config)?;
        let auth =
            ForwardZoneHandler::builder_with_config(forward_config, magic_dns_forward_connector())
                .build()
                .map_err(|e| anyhow::anyhow!("root ForwardZoneHandler build failed: {e}"))?;

        catalog.upsert(rr::Name::from_str(".")?.into(), vec![Arc::new(auth)]);

        let catalog = Arc::new(RwLock::new(catalog));
        let handler = CatalogRequestHandler::new(catalog.clone());
        let server = HickoryDnsServer::new(handler);

        Ok(Self {
            server,
            catalog,
            general_config: config.general().clone(),
            udp_local_addr: None,
            excluded_forward_nameservers: excluded,
            applied_split_zones: Mutex::new(applied_split_zones),
        })
    }

    #[cfg(test)]
    pub fn udp_local_addr(&self) -> Option<SocketAddr> {
        self.udp_local_addr
    }

    pub async fn register_udp_socket(&mut self, address: String) -> Result<SocketAddr> {
        let bind_addr = SocketAddr::from_str(&address)
            .with_context(|| format!("DNS Server failed to parse address {}", address))?;
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .with_context(|| {
            format!(
                "DNS Server failed to create UDP socket for address {}",
                address
            )
        })?;
        socket2::SockRef::from(&socket)
            .set_reuse_address(true)
            .with_context(|| {
                format!(
                    "DNS Server failed to set reuse address on socket {}",
                    address
                )
            })?;
        socket.bind(&bind_addr.into()).with_context(|| {
            format!("DNS Server failed to bind socket to address {}", bind_addr)
        })?;
        socket
            .set_nonblocking(true)
            .with_context(|| "DNS Server failed to set socket to non-blocking".to_string())?;
        let socket = UdpSocket::from_std(socket.into()).with_context(|| {
            format!(
                "DNS Server failed to convert socket to UdpSocket for address {}",
                address
            )
        })?;

        let local_addr = socket
            .local_addr()
            .with_context(|| "DNS Server failed to get local address".to_string())?;
        self.server.register_socket(socket);

        Ok(local_addr)
    }

    pub async fn run(&mut self) -> Result<()> {
        if let Some(address) = self.general_config.listen_tcp() {
            let tcp_listener = TcpListener::bind(address.clone())
                .await
                .with_context(|| format!("DNS Server failed to bind TCP address {}", address))?;
            self.server.register_listener(
                tcp_listener,
                Duration::from_secs(5),
                MAX_RECEIVE_BUFFER_SIZE,
            );
        }

        if let Some(address) = self.general_config.listen_udp() {
            let local_addr = self.register_udp_socket(address.clone()).await?;
            self.udp_local_addr = Some(local_addr);
        };

        Ok(())
    }

    #[cfg(test)]
    pub async fn shutdown(&mut self) -> Result<()> {
        self.server.shutdown_gracefully().await?;
        Ok(())
    }

    pub async fn upsert(&self, name: LowerName, authority: Arc<dyn ZoneHandler>) {
        self.catalog.write().await.upsert(name, vec![authority]);
    }

    pub async fn remove(&self, name: &LowerName) {
        self.catalog.write().await.remove(name);
    }

    pub fn split_zones(&self) -> BTreeSet<String> {
        self.applied_split_zones.lock().unwrap().clone()
    }

    /// Drop a zone from the split bookkeeping when an exact static host takes it
    /// over (hosts win). Catalog already holds the hosts Authority.
    pub fn forget_split_zone(&self, zone: &str) -> bool {
        self.applied_split_zones.lock().unwrap().remove(zone)
    }

    /// Hot-reload split forwarder zones (R2) without recreating the UDP listener.
    ///
    /// Zones in `retain_zones` (e.g. route / static hosts) are not removed when
    /// they disappear from the split config.
    pub async fn reload_split_forwarders(
        &self,
        splits: &[SplitForwarderConfig],
        retain_zones: &BTreeSet<String>,
    ) -> Result<()> {
        let excluded = &self.excluded_forward_nameservers;
        let mut next_zones = BTreeSet::new();
        let mut pending: Vec<(String, ForwardConfig)> = Vec::new();

        // Per-row warn+skip (R1): one all-invalid servers list must not abort
        // the whole reload before stale prune (R2 residue).
        for split in splits {
            if split.domains.is_empty() || split.servers.is_empty() {
                continue;
            }
            let forward_config = match build_forward_config_from_servers(&split.servers, excluded) {
                Ok(fc) => fc,
                Err(e) => {
                    tracing::warn!(
                        servers = ?split.servers,
                        error = %e,
                        "skipping split forwarder with no usable servers"
                    );
                    continue;
                }
            };
            for domain in &split.domains {
                let zone = match normalize_forward_zone(domain) {
                    Ok(z) => z,
                    Err(e) => {
                        tracing::warn!(
                            domain = %domain,
                            error = %e,
                            "skipping invalid split forwarder domain"
                        );
                        continue;
                    }
                };
                // R3: do not upsert Split over zones already owned by hosts/routes/TLD;
                // avoids a brief Catalog flip before hosts reapply.
                if retain_zones.contains(&zone) {
                    tracing::debug!(
                        zone = %zone,
                        "deferring split forwarder; zone retained by routes/static hosts/TLD"
                    );
                    continue;
                }
                next_zones.insert(zone.clone());
                pending.push((zone, forward_config.clone()));
            }
        }

        let stale: Vec<String> = {
            let applied = self.applied_split_zones.lock().unwrap();
            applied.difference(&next_zones).cloned().collect()
        };
        for zone in &stale {
            if retain_zones.contains(zone) {
                tracing::debug!(
                    zone = %zone,
                    "keeping catalog zone owned by routes/static hosts while reloading splits"
                );
                continue;
            }
            if let Ok(name) = LowerName::from_str(zone) {
                self.remove(&name).await;
            }
        }

        for (zone, forward_config) in pending {
            let auth = match ForwardZoneHandler::builder_with_config(
                forward_config,
                magic_dns_forward_connector(),
            )
            .build()
            {
                Ok(a) => a,
                Err(e) => {
                    tracing::warn!(
                        zone = %zone,
                        error = %e,
                        "skipping split forwarder zone reload (ForwardZoneHandler build failed)"
                    );
                    next_zones.remove(&zone);
                    continue;
                }
            };
            let Ok(lower) = LowerName::from_str(&zone) else {
                tracing::warn!(zone = %zone, "skipping invalid split forwarder zone name");
                next_zones.remove(&zone);
                continue;
            };
            self.upsert(lower, Arc::new(auth)).await;
            tracing::info!(zone = %zone, "MagicDNS split forwarder zone reloaded");
        }

        *self.applied_split_zones.lock().unwrap() = next_zones;
        Ok(())
    }

    /// Hot-reload root `.` forwarder (B1).
    ///
    /// - Empty `upstream_dns` → system DNS (intentional clear).
    /// - Non-empty but all unusable → **keep previous** root forwarder + warn
    ///   (do not silently fall back to system DNS and bypass enterprise resolvers).
    pub async fn reload_root_forwarder(&self, upstream_dns: &[String]) -> Result<()> {
        let excluded = &self.excluded_forward_nameservers;
        let forward_config = if upstream_dns.is_empty() {
            build_system_forward_config(excluded)?
        } else {
            match build_forward_config_from_servers(upstream_dns, excluded) {
                Ok(fc) => fc,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        upstreams = ?upstream_dns,
                        "all configured upstream_dns entries unusable; keeping previous root forwarder"
                    );
                    return Ok(());
                }
            }
        };
        let auth =
            ForwardZoneHandler::builder_with_config(forward_config, magic_dns_forward_connector())
                .build()
                .map_err(|e| anyhow::anyhow!("root ForwardZoneHandler rebuild failed: {e}"))?;
        self.upsert(rr::Name::from_str(".")?.into(), Arc::new(auth))
            .await;
        tracing::info!(
            upstreams = ?upstream_dns,
            "MagicDNS root forwarder reloaded"
        );
        Ok(())
    }

    /// Test/debug helper: hold a shared catalog read lock. Production resolve
    /// paths use [`Self::snapshot_catalog_for`] so the lock is not held across
    /// upstream I/O.
    #[cfg(test)]
    pub async fn read_catalog(&self) -> RwLockReadGuard<'_, Catalog> {
        self.catalog.read().await
    }

    /// Snapshot the catalog entries that can answer `name`.
    ///
    /// `Catalog::handle_request` keeps the `RwLock` read guard alive for the
    /// whole lookup, including the forward to the upstream DNS server. A slow
    /// upstream therefore blocks the write lock that `reload_root_forwarder` /
    /// `reload_dns_policy` need, so one unlucky query can stall a hot reload.
    ///
    /// Here the matching authority is cloned out under a short-lived read lock
    /// and the guard is dropped immediately; the (slow) lookup then runs
    /// lock-free. The authority list is `Arc`-based, so cloning it is cheap
    /// and keeps the same authority instance alive for the lookup.
    ///
    /// The snapshot re-registers under the **Catalog map key** that answered
    /// `name` (see [`catalog_zone_key`]), not [`ZoneHandler::origin`].
    /// `ForwardZoneHandler` always reports origin `.`, while split forwarders are
    /// installed under their zone name — using origin as the key would diverge
    /// from the shared catalog's longest-match layout.
    pub async fn snapshot_catalog_for(&self, name: &LowerName) -> Option<Catalog> {
        let catalog = self.catalog.read().await;
        let zone_key = catalog_zone_key(&catalog, name)?;
        let authorities = catalog.find(name)?;
        if authorities.is_empty() {
            return None;
        }
        let mut snapshot = Catalog::new();
        snapshot.upsert(zone_key, authorities.clone());
        Some(snapshot)
    }
}

/// Catalog map key that answers `name` (longest registered ancestor).
///
/// `Catalog::find` walks `base_name` and returns authorities only — not the
/// key they were upserted under. `ZoneHandler::origin` is also wrong for
/// split forwarders (`ForwardZoneHandler` origin is always root). Walk from
/// `name` toward root and stop at the first label whose parent resolves to a
/// different authority set (or to nothing).
fn catalog_zone_key(catalog: &Catalog, name: &LowerName) -> Option<LowerName> {
    let matched = catalog.find(name)?;
    let mut cursor = name.clone();
    loop {
        if cursor.is_root() {
            return Some(cursor);
        }
        let parent = cursor.base_name();
        match catalog.find(&parent) {
            None => return Some(cursor),
            Some(parent_auth) if !std::ptr::eq(parent_auth, matched) => {
                return Some(cursor);
            }
            Some(_) => cursor = parent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::dns_server::config::{
        GeneralConfigBuilder, RecordBuilder, RecordType, RunConfigBuilder, SplitForwarderConfig,
    };
    use anyhow::Result;
    use hickory_net::runtime::TokioRuntimeProvider;
    use hickory_net::udp::UdpClientStream;
    use hickory_net::xfer::{DnsRequestSender as _, FirstAnswer as _};
    use hickory_proto::op::{DnsRequest, DnsRequestOptions, Message, Query};
    use hickory_proto::rr;
    use hickory_proto::rr::RData;

    use hickory_resolver::config::ServerOrderingStrategy;
    use maplit::hashmap;
    use std::time::Duration;

    #[tokio::test]
    async fn it_works() -> Result<()> {
        let mut server = Server::new(
            RunConfigBuilder::default()
                .general(GeneralConfigBuilder::default().build()?)
                .build()?,
        )?;
        server.run().await?;
        server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn can_resolve_records() -> Result<()> {
        let configured_record = RecordBuilder::default()
            .rr_type(RecordType::A)
            .name("www.et.internal.".to_string())
            .value("123.123.123.123".to_string())
            .ttl(Duration::from_secs(60))
            .build()?;
        let configured_record2 = RecordBuilder::default()
            .rr_type(RecordType::A)
            .name("中文.et.internal.".to_string())
            .value("123.123.123.123".to_string())
            .ttl(Duration::from_secs(60))
            .build()?;
        let soa_record = RecordBuilder::default()
            .rr_type(RecordType::SOA)
            .name("et.internal.".to_string())
            .value(
                "ns.et.internal. hostmaster.et.internal. 2023101001 7200 3600 1209600 86400"
                    .to_string(),
            )
            .ttl(Duration::from_secs(60))
            .build()?;
        let config = RunConfigBuilder::default()
            .general(
                GeneralConfigBuilder::default()
                    .listen_udp("127.0.0.1:0")
                    .build()?,
            )
            .zones(hashmap! {
                "et.internal.".to_string() => vec![configured_record.clone(), soa_record.clone(), configured_record2.clone()],
            })
            .build()?;

        let mut server = Server::new(config)?;
        server.run().await?;

        let local_addr = server.udp_local_addr().unwrap();
        let mut stream =
            UdpClientStream::builder(local_addr, TokioRuntimeProvider::default()).build();

        let mut message = Message::query();
        message.add_query(Query::query(
            rr::Name::from_str("www.et.internal")?,
            rr::RecordType::A,
        ));
        let response = stream
            .send_message(DnsRequest::new(message, DnsRequestOptions::default()))
            .first_answer()
            .await?;

        println!("Response: {:?}", response);

        assert_eq!(response.answers.len(), 1);
        let expected_record: rr::Record = configured_record.try_into()?;
        assert_eq!(response.answers.first().unwrap(), &expected_record);

        server.shutdown().await?;
        Ok(())
    }

    /// Static hosts wildcards install as parent-zone `*.suffix.` A records.
    #[tokio::test]
    async fn can_resolve_wildcard_a_record() -> Result<()> {
        let wildcard = RecordBuilder::default()
            .rr_type(RecordType::A)
            .name("*.corp.example.".to_string())
            .value("10.9.9.9".to_string())
            .ttl(Duration::from_secs(60))
            .build()?;
        let apex = RecordBuilder::default()
            .rr_type(RecordType::A)
            .name("corp.example.".to_string())
            .value("10.9.9.1".to_string())
            .ttl(Duration::from_secs(60))
            .build()?;
        let soa = RecordBuilder::default()
            .rr_type(RecordType::SOA)
            .name("corp.example.".to_string())
            .value(
                "ns.corp.example. hostmaster.corp.example. 2023101001 7200 3600 1209600 86400"
                    .to_string(),
            )
            .ttl(Duration::from_secs(60))
            .build()?;
        let config = RunConfigBuilder::default()
            .general(
                GeneralConfigBuilder::default()
                    .listen_udp("127.0.0.1:0")
                    .build()?,
            )
            .zones(hashmap! {
                "corp.example.".to_string() => vec![wildcard, apex.clone(), soa],
            })
            .build()?;

        let mut server = Server::new(config)?;
        server.run().await?;

        let local_addr = server.udp_local_addr().unwrap();
        let mut stream =
            UdpClientStream::builder(local_addr, TokioRuntimeProvider::default()).build();

        let mut apex_query = Message::query();
        apex_query.add_query(Query::query(
            rr::Name::from_str("corp.example")?,
            rr::RecordType::A,
        ));
        let apex_resp = stream
            .send_message(DnsRequest::new(apex_query, DnsRequestOptions::default()))
            .first_answer()
            .await?;
        assert_eq!(apex_resp.answers.len(), 1);
        let apex_record = apex_resp.answers.first().unwrap();
        let RData::A(a) = &apex_record.data else {
            panic!("expected A record: {apex_record:?}")
        };
        assert_eq!(a.0, "10.9.9.1".parse::<std::net::Ipv4Addr>()?);

        let mut wild_query = Message::query();
        wild_query.add_query(Query::query(
            rr::Name::from_str("foo.corp.example")?,
            rr::RecordType::A,
        ));
        let wild_resp = stream
            .send_message(DnsRequest::new(wild_query, DnsRequestOptions::default()))
            .first_answer()
            .await?;
        assert_eq!(wild_resp.answers.len(), 1);
        let wild_record = wild_resp.answers.first().unwrap();
        let RData::A(a) = &wild_record.data else {
            panic!("expected A record: {wild_record:?}")
        };
        assert_eq!(a.0, "10.9.9.9".parse::<std::net::Ipv4Addr>()?);

        // RFC 4592 / hickory inner_lookup_wildcard: multi-label under the parent
        // also synthesizes from `*.corp.example.` (peels labels until match).
        let mut deep_query = Message::query();
        deep_query.add_query(Query::query(
            rr::Name::from_str("a.b.corp.example")?,
            rr::RecordType::A,
        ));
        let deep_resp = stream
            .send_message(DnsRequest::new(deep_query, DnsRequestOptions::default()))
            .first_answer()
            .await?;
        assert_eq!(
            deep_resp.answers.len(),
            1,
            "multi-label query should match *.corp.example: {deep_resp:?}"
        );
        let deep_record = deep_resp.answers.first().unwrap();
        let RData::A(a) = &deep_record.data else {
            panic!("expected A record: {deep_record:?}")
        };
        assert_eq!(a.0, "10.9.9.9".parse::<std::net::Ipv4Addr>()?);

        server.shutdown().await?;
        Ok(())
    }

    #[test]
    fn parse_upstream_accepts_ip_port_and_url_forms() -> Result<()> {
        let plain = parse_upstream_nameserver("1.1.1.1")?;
        assert_eq!(plain.len(), 1, "bare IP must be one NameServerConfig");
        assert_eq!(plain[0].ip, "1.1.1.1".parse::<std::net::IpAddr>()?);
        assert_eq!(plain[0].connections.len(), 2);
        assert_eq!(plain[0].connections[0].port, 53);
        assert_eq!(plain[0].connections[0].protocol, ProtocolConfig::Udp);
        assert_eq!(plain[0].connections[1].protocol, ProtocolConfig::Tcp);

        let with_port = parse_upstream_nameserver("8.8.8.8:5353")?;
        assert_eq!(with_port[0].ip, "8.8.8.8".parse::<std::net::IpAddr>()?);
        assert_eq!(with_port[0].connections[0].port, 5353);

        let udp_only = parse_upstream_nameserver("udp://9.9.9.9:53")?;
        assert_eq!(udp_only.len(), 1);
        assert_eq!(udp_only[0].connections.len(), 1);
        assert_eq!(udp_only[0].connections[0].protocol, ProtocolConfig::Udp);

        let tcp_only = parse_upstream_nameserver("tcp://9.9.9.9")?;
        assert_eq!(tcp_only.len(), 1);
        assert_eq!(tcp_only[0].connections.len(), 1);
        assert_eq!(tcp_only[0].connections[0].protocol, ProtocolConfig::Tcp);
        assert_eq!(tcp_only[0].connections[0].port, 53);

        assert!(parse_upstream_nameserver("https://1.1.1.1/dns-query").is_err());

        // Bare IPv6 must not be split on the last `:`.
        let v6 = parse_upstream_nameserver("fd00::1")?;
        assert_eq!(v6.len(), 1);
        assert_eq!(v6[0].connections.len(), 2);
        assert_eq!(v6[0].ip, "fd00::1".parse::<std::net::IpAddr>()?);
        assert_eq!(v6[0].connections[0].port, 53);
        let v6_bracket = parse_upstream_nameserver("[fd00::1]:5353")?;
        assert_eq!(v6_bracket[0].connections[0].port, 5353);
        assert_eq!(v6_bracket[0].ip, "fd00::1".parse::<std::net::IpAddr>()?);
        Ok(())
    }

    #[test]
    fn build_forward_config_uses_user_order_for_custom_upstreams() -> Result<()> {
        let cfg = RunConfigBuilder::default()
            .general(GeneralConfigBuilder::default().build()?)
            .forward_nameservers(vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()])
            .excluded_forward_nameservers(vec!["10.255.255.254".parse()?])
            .build()?;
        let forward = build_forward_config(&cfg)?;
        let opts = forward.options.expect("custom upstream must set opts");
        assert_eq!(
            opts.server_ordering_strategy,
            ServerOrderingStrategy::UserProvidedOrder
        );
        assert_eq!(
            opts.num_concurrent_reqs,
            crate::common::dns::HICKORY_CONCURRENT_REQS
        );
        assert_eq!(opts.timeout, crate::common::dns::HICKORY_REQUEST_TIMEOUT);
        assert_eq!(opts.attempts, crate::common::dns::HICKORY_RETRY_ATTEMPTS);
        assert!(opts.try_tcp_on_error);
        let expected_ip: std::net::IpAddr = "1.1.1.1".parse()?;
        assert!(forward.name_servers.iter().any(|ns| ns.ip == expected_ip));
        Ok(())
    }

    #[test]
    fn build_forward_config_skips_invalid_entries_keeps_valid() -> Result<()> {
        let excluded = vec!["10.255.255.254".parse()?];
        let forward = build_forward_config_from_servers(
            &[
                "not-an-ip".to_string(),
                "1.1.1.1".to_string(),
                "doh://example.com/dns-query".to_string(),
            ],
            &excluded,
        )?;
        let ips: Vec<_> = forward.name_servers.iter().map(|ns| ns.ip).collect();
        assert!(ips.contains(&"1.1.1.1".parse()?));
        assert!(!ips.is_empty());
        Ok(())
    }

    #[test]
    fn build_forward_config_from_servers_fails_when_all_entries_invalid() {
        let excluded: Vec<std::net::IpAddr> = vec![];
        let err = build_forward_config_from_servers(
            &["hostname.example".to_string(), "dot://1.1.1.1".to_string()],
            &excluded,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("invalid") || err.to_string().contains("empty"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn build_forward_config_falls_back_to_system_when_all_custom_invalid() -> Result<()> {
        let cfg = RunConfigBuilder::default()
            .general(GeneralConfigBuilder::default().build()?)
            .forward_nameservers(vec![
                "hostname.example".to_string(),
                "dot://1.1.1.1".to_string(),
            ])
            .excluded_forward_nameservers(vec!["10.255.255.254".parse()?])
            .build()?;
        // R1: must not fail Server root build — fall back to system DNS.
        let forward = build_forward_config(&cfg)?;
        assert!(!forward.name_servers.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn reload_root_keeps_previous_when_all_custom_invalid() -> Result<()> {
        let cfg = RunConfigBuilder::default()
            .general(GeneralConfigBuilder::default().build()?)
            .forward_nameservers(vec!["1.1.1.1".to_string()])
            .excluded_forward_nameservers(vec!["10.255.255.254".parse()?])
            .build()?;
        let mut server = Server::new(cfg)?;
        server.run().await?;
        // Bad hot-reload must not Err (would block last) and must not fall back
        // via build_forward_config — keep previous root forwarder.
        server
            .reload_root_forwarder(&["hostname.example".to_string()])
            .await?;
        server.shutdown().await?;
        Ok(())
    }

    #[test]
    fn try_new_skips_all_invalid_split_keeps_sibling() -> Result<()> {
        let cfg = RunConfigBuilder::default()
            .general(GeneralConfigBuilder::default().build()?)
            .split_forwarders(vec![
                SplitForwarderConfig {
                    domains: vec!["bad.example".to_string()],
                    servers: vec!["not-an-ip".to_string()],
                },
                SplitForwarderConfig {
                    domains: vec!["good.example".to_string()],
                    servers: vec!["1.1.1.1".to_string()],
                },
            ])
            .excluded_forward_nameservers(vec!["10.255.255.254".parse()?])
            .build()?;
        let server = Server::new(cfg)?;
        let zones = server.split_zones();
        assert!(
            zones.contains("good.example."),
            "usable split must install: {zones:?}"
        );
        assert!(
            !zones.contains("bad.example."),
            "all-invalid split must be skipped: {zones:?}"
        );
        Ok(())
    }

    #[test]
    fn normalize_forward_zone_adds_trailing_dot_and_lowercases() -> Result<()> {
        assert_eq!(normalize_forward_zone("Corp.Example")?, "corp.example.");
        assert_eq!(normalize_forward_zone("corp.example.")?, "corp.example.");
        assert!(normalize_forward_zone("  ").is_err());
        Ok(())
    }

    #[test]
    fn split_forwarder_config_builds_per_suffix_zones() -> Result<()> {
        let cfg = RunConfigBuilder::default()
            .general(GeneralConfigBuilder::default().build()?)
            .split_forwarders(vec![SplitForwarderConfig {
                domains: vec!["corp.example".to_string(), "INTRA.".to_string()],
                servers: vec!["10.0.0.53".to_string()],
            }])
            .excluded_forward_nameservers(vec!["10.255.255.254".parse()?])
            .build()?;
        // Must not panic; installs suffix forward zones + root forwarder.
        let _server = Server::new(cfg)?;
        Ok(())
    }

    #[tokio::test]
    async fn catalog_zone_key_prefers_split_registration_over_forward_origin() -> Result<()> {
        let cfg = RunConfigBuilder::default()
            .general(GeneralConfigBuilder::default().build()?)
            .split_forwarders(vec![SplitForwarderConfig {
                domains: vec!["hostname.example".to_string()],
                servers: vec!["1.1.1.1".to_string()],
            }])
            .excluded_forward_nameservers(vec!["10.255.255.254".parse()?])
            .build()?;
        let server = Server::new(cfg)?;
        let catalog = server.read_catalog().await;
        let query: LowerName = rr::Name::from_str("app.hostname.example.")?.into();
        let key = catalog_zone_key(&catalog, &query).expect("split zone must answer");
        assert_eq!(
            key,
            LowerName::from(rr::Name::from_str("hostname.example.")?)
        );
        // ForwardZoneHandler.origin() is root — must not be used as the Catalog key.
        let authorities = catalog.find(&query).expect("authorities");
        assert_ne!(
            key,
            authorities[0].origin().clone(),
            "zone key must be the registration name, not ForwardZoneHandler origin"
        );
        Ok(())
    }

    #[tokio::test]
    async fn snapshot_catalog_for_keeps_split_zone_key() -> Result<()> {
        let cfg = RunConfigBuilder::default()
            .general(GeneralConfigBuilder::default().build()?)
            .split_forwarders(vec![SplitForwarderConfig {
                domains: vec!["hostname.example".to_string()],
                servers: vec!["1.1.1.1".to_string()],
            }])
            .excluded_forward_nameservers(vec!["10.255.255.254".parse()?])
            .build()?;
        let server = Server::new(cfg)?;
        let query: LowerName = rr::Name::from_str("app.hostname.example.")?.into();
        let snapshot = server.snapshot_catalog_for(&query).await.expect("snapshot");
        let expected = LowerName::from(rr::Name::from_str("hostname.example.")?);
        assert!(
            snapshot.find(&expected).is_some(),
            "snapshot must register under the split zone name"
        );
        // Longest-match from the query name must still hit the split authority.
        assert!(snapshot.find(&query).is_some());
        Ok(())
    }

    #[test]
    fn build_system_forward_config_uses_ordered_failover_opts() -> Result<()> {
        let excluded: Vec<IpAddr> = vec!["10.255.255.254".parse()?];
        let forward = build_system_forward_config(&excluded)?;
        let opts = forward.options.expect("system forward must set opts");
        assert_eq!(
            opts.server_ordering_strategy,
            ServerOrderingStrategy::UserProvidedOrder
        );
        assert_eq!(
            opts.num_concurrent_reqs,
            crate::common::dns::HICKORY_CONCURRENT_REQS
        );
        assert_eq!(opts.timeout, crate::common::dns::HICKORY_REQUEST_TIMEOUT);
        assert_eq!(opts.attempts, crate::common::dns::HICKORY_RETRY_ATTEMPTS);
        assert!(opts.try_tcp_on_error);
        Ok(())
    }
}
