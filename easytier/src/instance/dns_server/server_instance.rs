// single-instance server in one machine, every easytier instance that has ip address and tun device will try to create a server instance.

// magic dns client will connect to this server to update the dns records.
// magic dns server will add the dns server ip address to the tun device, and forward the dns request to the dns server

// magic dns client will establish a long live tcp connection to the magic dns server, and when the server stops or crashes,
// all the clients will exit and let the easytier instance to launch a new server instance.

use super::{
    MAGIC_DNS_INSTANCE_SOCKET_ADDR, MAGIC_DNS_STATIC_HOSTS_CLIENT,
    MAGIC_DNS_STATIC_HOSTS_LOCAL_CLIENT,
    config::{GeneralConfigBuilder, RunConfigBuilder, SplitForwarderConfig},
    server::Server,
    system_config::{OSConfig, SystemConfig},
};
use crate::{
    common::{
        global_ctx::ArcGlobalCtx,
        ifcfg::{IfConfiger, IfConfiguerTrait},
    },
    instance::dns_server::{
        config::{Record, RecordBuilder, RecordType},
        server::build_authority,
    },
    proto::{
        common::{TunnelInfo, Void},
        magic_dns::{
            DnsRecord, DnsRecordA, DnsRecordList, GetDnsRecordResponse, HandshakeRequest,
            HandshakeResponse, MagicDnsServerRpc, MagicDnsServerRpcServer, UpdateDnsRecordRequest,
            dns_record::{self},
        },
        rpc::standalone::{
            RpcServerHook, RuntimeRpcListener, StandAloneServer, runtime_rpc_listener,
        },
        rpc_types::controller::{BaseController, Controller},
    },
};
use anyhow::Context;
use cidr::Ipv4Inet;
use easytier_core::config::toml::DEFAULT_DNS_HOSTS_TTL_SECS;
use easytier_core::config::{DnsConfig, DnsHostEntry, classify_host_name};
#[cfg(any(
    target_os = "windows",
    all(target_os = "macos", not(feature = "macos-ne"))
))]
use easytier_core::gateway::magic_dns::set_magic_dns_os_wired;
use easytier_core::gateway::magic_dns::{
    MagicDnsQuery, MagicDnsQueryResolver, MagicDnsRecordStore, MagicDnsResolverRegistration,
    MagicDnsRoute, clear_magic_dns_os_wired,
};
use easytier_core::instance::CorePacketPlane;
use hickory_net::NetError;
use hickory_net::runtime::TokioTime;
use hickory_proto::rr::LowerName;
use hickory_proto::serialize::binary::BinEncoder;
use hickory_server::server::{Request, RequestHandler, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::MessageResponse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::{io, net::Ipv4Addr, str::FromStr, sync::Arc, time::Duration};
use tokio_util::task::AbortOnDropHandle;

/// Upper bound for one MagicDNS resolution.
///
/// The resolver is invoked from the **data plane**: the MagicDNS NIC filter
/// awaits it for every query towards the fake IP, on the same task that also
/// carries overlay traffic. An unbounded upstream stall would therefore show
/// up as overlay latency, not just as a slow DNS answer.
///
/// Sized above one hickory pool trip ([`crate::common::dns::HICKORY_REQUEST_TIMEOUT`],
/// attempts disabled) with margin for Catalog work + SERVFAIL encode — not a
/// multiple of the old misunderstood "2s × 2 attempts" model.
const MAGIC_DNS_RESOLVE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct MagicDnsServerInstanceData {
    dns_server: Server,
    tun_dev: Option<String>,
    fake_ip: Ipv4Addr,
    /// MagicDNS route TLD zone (e.g. `et.net.`); wildcards must not own this.
    magic_tld_zone: String,
    route_store: MagicDnsRecordStore,
    /// Per-client static hosts (`static-hosts:<tunnel>` or `static-hosts:local`).
    static_hosts_by_client: Mutex<BTreeMap<String, Vec<DnsHostEntry>>>,
    /// Zones currently installed by the static-hosts path (for cleanup).
    applied_static_zones: Mutex<BTreeSet<String>>,
    record_apply: tokio::sync::Mutex<()>,

    system_config: Option<Box<dyn SystemConfig>>,
}

impl MagicDnsServerInstanceData {
    pub async fn update_dns_records<'a, T: Iterator<Item = &'a MagicDnsRoute>>(
        &self,
        routes: T,
        zone: &str,
    ) -> Result<(), anyhow::Error> {
        let mut records: Vec<Record> = vec![];
        for route in routes {
            if route.hostname.is_empty() {
                continue;
            }

            let Some(ipv4_addr) = route.ipv4_addr else {
                continue;
            };

            let record = RecordBuilder::default()
                .rr_type(RecordType::A)
                .name(format!("{}.{}", route.hostname, zone))
                .value(ipv4_addr.to_string())
                .ttl(Duration::from_secs(1))
                .build()?;

            // check record name valid for dns
            if let Err(e) = record.name() {
                tracing::error!("Invalid subdomain label: {}", e);
                continue;
            }

            records.push(record);
        }

        let soa_record = RecordBuilder::default()
            .rr_type(RecordType::SOA)
            .name(zone.to_string())
            .value(format!(
                "ns.{} hostmaster.{} 2023101001 7200 3600 1209600 86400",
                zone, zone
            ))
            .ttl(Duration::from_secs(60))
            .build()?;
        records.push(soa_record);

        let authority = build_authority(zone, &records)?;

        self.dns_server
            .upsert(
                LowerName::from_str(zone)
                    .with_context(|| "Invalid zone name, expect format like \"et.net.\"")?,
                Arc::new(authority),
            )
            .await;

        tracing::debug!("Updated DNS records for zone {}: {:?}", zone, records);

        Ok(())
    }

    pub async fn update(&self) {
        let snapshot = self.route_store.snapshot();
        for (zone, routes) in &snapshot.zones {
            if let Err(e) = self.update_dns_records(routes.iter(), zone).await {
                tracing::error!("Failed to update DNS records for zone {}: {:?}", zone, e);
            }
        }
        // Route upsert replaces Catalog authorities; re-evaluate static hosts so
        // late-arriving route zones skip conflicting entries (dns-policy-audit BUG-1).
        if let Err(e) = self.reapply_static_hosts().await {
            tracing::error!("Failed to reapply static hosts after route update: {:?}", e);
        }
    }

    async fn keep_zone_authoritative(&self, zone: &str) {
        if let Err(e) = self
            .update_dns_records(std::iter::empty::<&MagicDnsRoute>(), zone)
            .await
        {
            tracing::error!(
                "Failed to keep DNS zone {} authoritative after route prune: {:?}",
                zone,
                e
            );
        }
    }

    fn do_system_config(&self, zone: &str) -> Result<(), anyhow::Error> {
        if let Some(c) = &self.system_config {
            c.set_dns(&OSConfig {
                nameservers: vec![self.fake_ip.to_string()],
                search_domains: vec![zone.to_string()],
                match_domains: vec![zone.to_string()],
            })?;
            // Linux publishes wired status inside LinuxResolvedConfigurator
            // (may soft-skip without Err). Desktop auto-wire success → true.
            #[cfg(any(
                target_os = "windows",
                all(target_os = "macos", not(feature = "macos-ne"))
            ))]
            set_magic_dns_os_wired(true);
        }
        // Android/iOS have no SystemConfig here; VpnService may report via JNI
        // `setMagicDnsOsWired` — do not clear an already-reported flag.
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn catalog_split_zones(&self) -> BTreeSet<String> {
        self.dns_server.split_zones()
    }

    #[cfg(test)]
    pub(super) fn applied_static_zones_for_test(&self) -> BTreeSet<String> {
        self.applied_static_zones.lock().unwrap().clone()
    }

    /// Install static hosts as authoritative Catalog zones so they win over
    /// parent MagicDNS route zones (dns-policy B2). Long TTL by default.
    ///
    /// Exact names (`app.internal.`) become a zone with an apex A.
    /// Single-label wildcards (`*.corp.example`) become parent zone
    /// `corp.example.` with a `*.corp.example.` A record (RFC 1034).
    pub async fn apply_static_hosts(&self, hosts: &[DnsHostEntry]) -> Result<(), anyhow::Error> {
        self.set_static_hosts_for_client(MAGIC_DNS_STATIC_HOSTS_LOCAL_CLIENT, hosts.to_vec())
            .await
    }

    fn static_hosts_client_key(remote_addr: &url::Url) -> String {
        format!("{MAGIC_DNS_STATIC_HOSTS_CLIENT}:{remote_addr}")
    }

    /// Replace one client's static hosts and reinstall Catalog zones (B2).
    pub async fn set_static_hosts_for_client(
        &self,
        client: &str,
        hosts: Vec<DnsHostEntry>,
    ) -> Result<(), anyhow::Error> {
        {
            let mut map = self.static_hosts_by_client.lock().unwrap();
            if hosts.is_empty() {
                map.remove(client);
            } else {
                map.insert(client.to_string(), hosts);
            }
        }
        self.reapply_static_hosts().await
    }

    /// Hot-reload local DnsConfig policy (hosts + split + upstream) without restarting UDP.
    ///
    /// Each step is isolated so one failure does not block the others (BUG-2). Soft
    /// per-row skips inside a step still count as success. If any step returns Err,
    /// this returns Err so the policy watch does **not** advance `last` and will
    /// retry (R2).
    pub async fn reload_dns_policy(&self, dns: Option<&DnsConfig>) -> Result<(), anyhow::Error> {
        let hosts = dns.map(|d| d.hosts.clone()).unwrap_or_default();
        let forwarders = dns.map(|d| d.forwarders.clone()).unwrap_or_default();
        let upstream = dns.map(|d| d.upstream_dns.clone()).unwrap_or_default();

        let splits = forwarders
            .into_iter()
            .map(|f| SplitForwarderConfig {
                domains: f.domains,
                servers: f.servers,
            })
            .collect::<Vec<_>>();
        // Retain: routes / TLD / this round's **exact** hosts zones.
        // Not previous `applied_static_zones` (R3); not wildcards (F1 — Split wins).
        let retain_zones: BTreeSet<String> = {
            let mut zones = self
                .route_store
                .snapshot()
                .zones
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>();
            if !self.magic_tld_zone.is_empty() {
                zones.insert(self.magic_tld_zone.clone());
            }
            for host in &hosts {
                if let Ok(target) = classify_host_name(&host.name)
                    && target.reject_reason().is_none()
                    && !target.is_wildcard
                {
                    zones.insert(target.zone);
                }
            }
            zones
        };
        let mut step_failed = false;
        if let Err(e) = self
            .dns_server
            .reload_split_forwarders(&splits, &retain_zones)
            .await
        {
            tracing::error!("MagicDNS split forwarder reload failed: {:?}", e);
            step_failed = true;
        }
        if let Err(e) = self
            .set_static_hosts_for_client(MAGIC_DNS_STATIC_HOSTS_LOCAL_CLIENT, hosts)
            .await
        {
            tracing::error!("MagicDNS static hosts reload failed: {:?}", e);
            step_failed = true;
        }
        if let Err(e) = self.dns_server.reload_root_forwarder(&upstream).await {
            tracing::error!("MagicDNS root forwarder reload failed: {:?}", e);
            step_failed = true;
        }
        if step_failed {
            anyhow::bail!("MagicDNS dns_config hot-reload had step failures (will retry)");
        }
        tracing::info!("MagicDNS dns_config policy reloaded");
        Ok(())
    }

    /// Why a classified static host must not own a Catalog zone (ops / apply share this).
    fn static_host_skip_reason(
        &self,
        target: &easytier_core::config::HostZoneTarget,
        route_zones: &BTreeSet<String>,
        split_zones: &BTreeSet<String>,
    ) -> Option<&'static str> {
        // Shared syntax/policy verdict: empty zone, single-label zone (`*.com`).
        if let Some(reason) = target.reject_reason() {
            return Some(reason);
        }
        // Owning a zone that routes also own is not durable: `update()` rebuilds
        // that authority from routes then re-runs `reapply_static_hosts()`, which
        // skips these entries. Refuse up front for exact names too — not just wildcards.
        if route_zones.contains(&target.zone) {
            return Some("conflicts with MagicDNS route zone");
        }
        // The route TLD zone is installed in `new()` before any route arrives,
        // so it may not be present in `route_zones` yet.
        if !self.magic_tld_zone.is_empty() && target.zone == self.magic_tld_zone {
            return Some("conflicts with MagicDNS TLD zone");
        }
        // A wildcard owns its parent zone: if a split forwarder already owns it
        // the wildcard would shadow every name under it, so the split wins.
        // Exact child zones (e.g. `app.et.net.`) stay allowed: hosts win (B2).
        if target.is_wildcard && split_zones.contains(&target.zone) {
            return Some("wildcard conflicts with split Catalog zone");
        }
        None
    }

    async fn reapply_static_hosts(&self) -> Result<(), anyhow::Error> {
        let route_zones: BTreeSet<String> =
            self.route_store.snapshot().zones.keys().cloned().collect();
        let mut split_zones = self.dns_server.split_zones();

        // zone -> (rr_name -> StaticHostRr). Remote clients first, then local
        // (`static-hosts:local`) so dns_config.hosts wins over mesh peers (C3).
        // Exact apex and `*.zone` can share a zone.
        let mut zones: BTreeMap<String, BTreeMap<String, StaticHostRr>> = BTreeMap::new();
        let mut rr_owners: BTreeMap<(String, String), String> = BTreeMap::new();
        {
            let map = self.static_hosts_by_client.lock().unwrap();
            let mut clients: Vec<(&String, &Vec<DnsHostEntry>)> = map.iter().collect();
            clients.sort_by_key(|(key, _)| {
                if *key == MAGIC_DNS_STATIC_HOSTS_LOCAL_CLIENT {
                    1u8
                } else {
                    0u8
                }
            });
            for (client_key, hosts) in clients {
                for entry in hosts {
                    let target = match classify_host_name(&entry.name) {
                        Ok(t) => t,
                        Err(reason) => {
                            tracing::warn!(
                                name = %entry.name,
                                %reason,
                                "skipping invalid DnsHostEntry name"
                            );
                            continue;
                        }
                    };
                    if let Some(reason) =
                        self.static_host_skip_reason(&target, &route_zones, &split_zones)
                    {
                        tracing::warn!(
                            name = %entry.name,
                            zone = %target.zone,
                            %reason,
                            "skipping static host"
                        );
                        continue;
                    }
                    let rr = StaticHostRr {
                        rr_name: target.rr_name.clone(),
                        ips: entry.ips.clone(),
                        ttl_secs: entry.ttl_secs,
                    };
                    let zone_map = zones.entry(target.zone.clone()).or_default();
                    // Track which client last wrote this RR so we only warn on
                    // cross-client conflicts (R4); same-client duplicates are quiet.
                    let owner_key = (target.zone.clone(), target.rr_name.clone());
                    let prev_owner = rr_owners.insert(owner_key, (*client_key).clone());
                    if let Some(prev) = zone_map.insert(target.rr_name.clone(), rr) {
                        let cross_client = prev_owner
                            .as_ref()
                            .map(|prev_client| prev_client.as_str() != client_key.as_str())
                            .unwrap_or(false);
                        if cross_client
                            && (prev.ips != entry.ips || prev.ttl_secs != entry.ttl_secs)
                        {
                            tracing::warn!(
                                name = %entry.name,
                                zone = %target.zone,
                                client = %client_key,
                                prev_client = %prev_owner.as_deref().unwrap_or(""),
                                prev_ips = ?prev.ips,
                                new_ips = ?entry.ips,
                                "static host RR conflict; later client wins (local preferred)"
                            );
                        }
                    }
                }
            }
        }

        // Only zones we successfully upsert count as applied (empty/invalid IP sets
        // must not block prune of a previously installed authority).
        let mut applied_next: BTreeSet<String> = BTreeSet::new();
        let candidate_zones: BTreeSet<String> = zones.keys().cloned().collect();
        let stale_zones: Vec<String> = {
            let applied = self.applied_static_zones.lock().unwrap();
            applied.difference(&candidate_zones).cloned().collect()
        };
        for zone in &stale_zones {
            if zone == &self.magic_tld_zone
                || route_zones.contains(zone)
                || split_zones.contains(zone)
            {
                tracing::debug!(
                    zone = %zone,
                    "keeping catalog zone owned by MagicDNS TLD/routes/splits while pruning static hosts"
                );
                continue;
            }
            if let Ok(name) = LowerName::from_str(zone) {
                self.dns_server.remove(&name).await;
            }
        }

        for (zone, rrs) in &zones {
            let mut records: Vec<Record> = Vec::new();
            for rr in rrs.values() {
                let ttl_secs = rr
                    .ttl_secs
                    .filter(|ttl| *ttl > 0)
                    .unwrap_or(DEFAULT_DNS_HOSTS_TTL_SECS);
                let ttl = Duration::from_secs(ttl_secs as u64);
                for ip in &rr.ips {
                    let Ok(addr) = Ipv4Addr::from_str(ip.trim()) else {
                        tracing::warn!(
                            name = %rr.rr_name,
                            ip = %ip,
                            "skipping invalid host IP"
                        );
                        continue;
                    };
                    let record = RecordBuilder::default()
                        .rr_type(RecordType::A)
                        .name(rr.rr_name.clone())
                        .value(addr.to_string())
                        .ttl(ttl)
                        .build()?;
                    if let Err(e) = record.name() {
                        tracing::error!("Invalid static host name {}: {}", rr.rr_name, e);
                        continue;
                    }
                    records.push(record);
                }
            }

            if records.is_empty() {
                // Drop a previously applied zone that now has no usable A records.
                if !route_zones.contains(zone)
                    && !split_zones.contains(zone)
                    && zone != &self.magic_tld_zone
                    && let Ok(name) = LowerName::from_str(zone)
                {
                    self.dns_server.remove(&name).await;
                }
                continue;
            }

            let a_count = records.len();
            let soa_record = RecordBuilder::default()
                .rr_type(RecordType::SOA)
                .name(zone.clone())
                .value(format!(
                    "ns.{} hostmaster.{} 2023101001 7200 3600 1209600 86400",
                    zone, zone
                ))
                .ttl(Duration::from_secs(60))
                .build()?;
            records.push(soa_record);

            let authority = build_authority(zone, &records)?;
            // Exact hosts may own a zone that a Split forwarder also claimed —
            // hosts win (roadmap §3.8); drop stale split bookkeeping (BUG-3).
            if split_zones.contains(zone) {
                tracing::warn!(
                    zone = %zone,
                    "exact static host zone overrides split forwarder (hosts win)"
                );
                self.dns_server.forget_split_zone(zone);
                split_zones.remove(zone);
            }
            self.dns_server
                .upsert(
                    LowerName::from_str(zone)
                        .with_context(|| format!("Invalid static host zone: {zone}"))?,
                    Arc::new(authority),
                )
                .await;
            applied_next.insert(zone.clone());
            tracing::info!(
                zone = %zone,
                records = a_count,
                "applied static DNS host zone"
            );
        }

        *self.applied_static_zones.lock().unwrap() = applied_next;
        Ok(())
    }
}

struct StaticHostRr {
    rr_name: String,
    ips: Vec<String>,
    ttl_secs: Option<u32>,
}

/// Absolute DNS zone for an exact hosts entry (trailing dot, lowercased).
pub(crate) fn normalize_host_zone(name: &str) -> String {
    classify_host_name(name)
        .ok()
        .filter(|t| !t.is_wildcard)
        .map(|t| t.zone)
        .unwrap_or_default()
}

#[cfg(test)]
mod host_name_tests {
    use super::*;
    use easytier_core::config::HostZoneTarget;

    #[test]
    fn normalize_skips_wildcards() {
        assert_eq!(normalize_host_zone("app.internal."), "app.internal.");
        assert_eq!(normalize_host_zone("*.corp.example"), "");
    }

    #[test]
    fn classify_reexported() {
        let t = classify_host_name("*.Corp.Example.").unwrap();
        assert_eq!(
            t,
            HostZoneTarget {
                zone: "corp.example.".into(),
                rr_name: "*.corp.example.".into(),
                is_wildcard: true,
            }
        );
    }
}

#[async_trait::async_trait]
impl MagicDnsServerRpc for MagicDnsServerInstanceData {
    type Controller = BaseController;
    async fn handshake(
        &self,
        _ctrl: Self::Controller,
        _input: HandshakeRequest,
    ) -> crate::proto::rpc_types::error::Result<HandshakeResponse> {
        Ok(Default::default())
    }

    async fn heartbeat(
        &self,
        _ctrl: Self::Controller,
        _input: Void,
    ) -> crate::proto::rpc_types::error::Result<Void> {
        Ok(Default::default())
    }

    async fn update_dns_record(
        &self,
        ctrl: Self::Controller,
        input: UpdateDnsRecordRequest,
    ) -> crate::proto::rpc_types::error::Result<Void> {
        let Some(tunnel_info) = ctrl.get_tunnel_info() else {
            return Err(anyhow::anyhow!("No tunnel info").into());
        };
        let Some(remote_addr) = &tunnel_info.remote_addr else {
            return Err(anyhow::anyhow!("No remote addr").into());
        };
        let _apply = self.record_apply.lock().await;
        let zone = input.zone.clone();
        let remote_addr: url::Url = remote_addr.clone().into();

        let wants_static = input.client.as_deref() == Some(MAGIC_DNS_STATIC_HOSTS_CLIENT)
            || !input.static_hosts.is_empty();
        let static_hosts = input.static_hosts;

        // Routes before hosts: update() rebuilds route authorities then re-applies
        // static hosts, so same-request hosts cannot be silently overwritten (BUG-1).
        if !zone.is_empty() {
            let routes = input
                .routes
                .into_iter()
                .map(|route| MagicDnsRoute {
                    hostname: route.hostname,
                    ipv4_addr: route.ipv4_addr.unwrap_or_default().address.map(Into::into),
                })
                .collect();
            let zone_removed = self.route_store.replace_client_routes(
                zone.clone(),
                remote_addr.to_string(),
                routes,
            );

            if zone_removed {
                self.keep_zone_authoritative(&zone).await;
            }

            self.update().await;
        }

        if wants_static {
            let hosts = static_hosts
                .into_iter()
                .map(|h| DnsHostEntry {
                    name: h.name,
                    ips: h.ips,
                    ttl_secs: h.ttl_secs,
                })
                .collect::<Vec<_>>();
            let client_key = Self::static_hosts_client_key(&remote_addr);
            self.set_static_hosts_for_client(&client_key, hosts)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
        }
        Ok(Default::default())
    }

    async fn get_dns_record(
        &self,
        _ctrl: Self::Controller,
        _input: Void,
    ) -> crate::proto::rpc_types::error::Result<GetDnsRecordResponse> {
        let mut ret = BTreeMap::new();
        for (zone, routes) in self.route_store.snapshot().zones {
            let mut dns_records = DnsRecordList::default();
            for route in routes {
                dns_records.records.push(DnsRecord {
                    record: Some(dns_record::Record::A(DnsRecordA {
                        name: format!("{}.{}", route.hostname, zone),
                        value: route.ipv4_addr.map(Into::into),
                        ttl: 1,
                    })),
                });
            }
            ret.insert(zone, dns_records);
        }

        let route_zones: BTreeSet<String> =
            self.route_store.snapshot().zones.keys().cloned().collect();
        let split_zones = self.dns_server.split_zones();
        let static_hosts = self.static_hosts_by_client.lock().unwrap().clone();
        for hosts in static_hosts.values() {
            for entry in hosts {
                let Ok(target) = classify_host_name(&entry.name) else {
                    continue;
                };
                // Match Catalog apply policy so RPC status does not advertise skipped hosts.
                if self
                    .static_host_skip_reason(&target, &route_zones, &split_zones)
                    .is_some()
                {
                    continue;
                }
                let ttl = entry
                    .ttl_secs
                    .filter(|ttl| *ttl > 0)
                    .unwrap_or(DEFAULT_DNS_HOSTS_TTL_SECS) as i32;
                let list = ret.entry(target.zone).or_default();
                for ip in &entry.ips {
                    let Ok(addr) = Ipv4Addr::from_str(ip.trim()) else {
                        continue;
                    };
                    list.records.push(DnsRecord {
                        record: Some(dns_record::Record::A(DnsRecordA {
                            name: target.rr_name.clone(),
                            value: Some(addr.into()),
                            ttl,
                        })),
                    });
                }
            }
        }

        Ok(GetDnsRecordResponse { records: ret })
    }
}

// This should only be used for UDP response.
// For other protocols, the variable `max_size` in `send_response` should be u16::MAX.
#[derive(Clone)]
struct ResponseWrapper {
    response: Arc<Mutex<Vec<u8>>>,
}

trait RecordIter<'a>: Iterator<Item = &'a hickory_proto::rr::Record> + Send + 'a {}
impl<'a, T> RecordIter<'a> for T where T: Iterator<Item = &'a hickory_proto::rr::Record> + Send + 'a {}

#[async_trait::async_trait]
impl ResponseHandler for ResponseWrapper {
    async fn send_response<'a>(
        &mut self,
        response: MessageResponse<
            '_,
            'a,
            impl RecordIter<'a>,
            impl RecordIter<'a>,
            impl RecordIter<'a>,
            impl RecordIter<'a>,
        >,
    ) -> Result<ResponseInfo, NetError> {
        let mut buffer = self
            .response
            .lock()
            .map_err(|_| NetError::from(io::Error::other("lock poisoned")))?;

        let mut encoder = BinEncoder::new(&mut buffer);

        // `max_size` should be u16::MAX for protocol other than UDP.
        let max_size = if let Some(edns) = response.edns() {
            edns.max_payload()
        } else {
            hickory_net::udp::MAX_RECEIVE_BUFFER_SIZE as u16
        };

        encoder.set_max_size(max_size);
        response
            .destructive_emit(&mut encoder)
            .map_err(NetError::from)
    }
}

impl MagicDnsServerInstanceData {
    async fn resolve_query_inner(&self, query: MagicDnsQuery) -> Option<Vec<u8>> {
        let request = Request::from_bytes(
            query.payload,
            query.source,
            hickory_net::xfer::Protocol::Udp,
        )
        .ok()?;
        let response = Arc::new(Mutex::new(Vec::with_capacity(512)));

        // Resolve against a **snapshot** of the catalog so the shared read lock
        // is not held across the (slow) upstream query. Holding it blocks the
        // write lock that a root forwarder / policy hot-reload needs, so one
        // slow upstream query could stall a reload.
        let query_name = request.request_info().ok()?.query.name().clone();
        let snapshot = self.dns_server.snapshot_catalog_for(&query_name).await?;

        // Bound the wait: this resolver runs on the **data plane** path (the
        // MagicDNS NIC filter awaits it for every query towards the fake IP),
        // so an unbounded upstream stall would also stall overlay traffic.
        let resolve = snapshot.handle_request::<_, TokioTime>(
            &request,
            ResponseWrapper {
                response: response.clone(),
            },
        );
        match tokio::time::timeout(MAGIC_DNS_RESOLVE_TIMEOUT, resolve).await {
            Ok(_) => {}
            Err(_) => {
                tracing::warn!(
                    timeout = ?MAGIC_DNS_RESOLVE_TIMEOUT,
                    "magic dns resolve timed out"
                );
                return None;
            }
        }

        Arc::into_inner(response)?.into_inner().ok()
    }
}

#[async_trait::async_trait]
impl MagicDnsQueryResolver for MagicDnsServerInstanceData {
    async fn resolve(&self, query: MagicDnsQuery) -> Option<Vec<u8>> {
        self.resolve_query_inner(query).await
    }
}

#[async_trait::async_trait]
impl RpcServerHook for MagicDnsServerInstanceData {
    async fn on_new_client(
        &self,
        tunnel_info: Option<TunnelInfo>,
    ) -> Result<Option<TunnelInfo>, anyhow::Error> {
        tracing::info!(?tunnel_info, "New client connected");
        Ok(tunnel_info)
    }

    async fn on_client_disconnected(&self, tunnel_info: Option<TunnelInfo>) {
        tracing::info!(?tunnel_info, "Client disconnected");
        let Some(tunnel_info) = tunnel_info else {
            return;
        };
        let Some(remote_addr) = tunnel_info.remote_addr else {
            return;
        };
        let _apply = self.record_apply.lock().await;
        let remote_addr: url::Url = remote_addr.into();
        let static_key = Self::static_hosts_client_key(&remote_addr);
        if let Err(e) = self
            .set_static_hosts_for_client(&static_key, Vec::new())
            .await
        {
            tracing::error!(
                client = %static_key,
                "Failed to clear static hosts on disconnect: {:?}",
                e
            );
        }
        for zone in self.route_store.remove_client(remote_addr.as_ref()) {
            self.keep_zone_authoritative(&zone).await;
        }
        self.update().await;
    }
}

pub struct MagicDnsServerInstance {
    _rpc_server: StandAloneServer<RuntimeRpcListener>,
    pub(super) data: Arc<MagicDnsServerInstanceData>,
    packet_filter: MagicDnsResolverRegistration,
    tun_inet: Ipv4Inet,
    _dns_policy_watch: tokio_util::task::AbortOnDropHandle<()>,
}

fn get_system_config(
    _tun_name: Option<&str>,
) -> Result<Option<Box<dyn SystemConfig>>, anyhow::Error> {
    #[cfg(target_os = "windows")]
    {
        use super::system_config::windows::WindowsDNSManager;
        let tun_name = _tun_name.ok_or_else(|| anyhow::anyhow!("No tun name"))?;
        return Ok(Some(Box::new(WindowsDNSManager::new(tun_name)?)));
    }

    #[cfg(all(target_os = "macos", not(feature = "macos-ne")))]
    {
        use super::system_config::darwin::DarwinConfigurator;
        return Ok(Some(Box::new(DarwinConfigurator::new())));
    }

    #[cfg(target_os = "linux")]
    {
        use super::system_config::linux::LinuxResolvedConfigurator;
        return Ok(Some(Box::new(LinuxResolvedConfigurator::new())));
    }

    #[allow(unreachable_code)]
    Ok(None)
}

impl MagicDnsServerInstance {
    pub(crate) async fn new(
        packet_plane: Arc<CorePacketPlane>,
        global_ctx: ArcGlobalCtx,
        tun_dev: Option<String>,
        tun_inet: Ipv4Inet,
        fake_ip: Ipv4Addr,
    ) -> Result<Self, anyhow::Error> {
        let tcp_listener = runtime_rpc_listener(MAGIC_DNS_INSTANCE_SOCKET_ADDR.parse()?);
        let mut rpc_server = StandAloneServer::new(tcp_listener);
        rpc_server.serve().await?;

        let policy = global_ctx.config.get_dns_config();
        let mut run_cfg = RunConfigBuilder::default();
        run_cfg
            .general(GeneralConfigBuilder::default().build()?)
            .excluded_forward_nameservers(vec![fake_ip.into()]);
        if let Some(dns) = &policy {
            if !dns.upstream_dns.is_empty() {
                // R3: user-ordered upstreams. Forward sockets use
                // magic_dns_forward_connector() (physical NIC bind, dns-policy §7).
                run_cfg.forward_nameservers(dns.upstream_dns.clone());
                tracing::info!(
                    upstreams = ?dns.upstream_dns,
                    "MagicDNS using configured upstream_dns (ordered failover, underlay-bound)"
                );
            }
            if !dns.forwarders.is_empty() {
                let splits = dns
                    .forwarders
                    .iter()
                    .map(|f| SplitForwarderConfig {
                        domains: f.domains.clone(),
                        servers: f.servers.clone(),
                    })
                    .collect::<Vec<_>>();
                run_cfg.split_forwarders(splits);
                tracing::info!(
                    forwarders = dns.forwarders.len(),
                    "MagicDNS split forwarder zones configured"
                );
            }
        }
        let dns_config = run_cfg.build()?;
        let mut dns_server = Server::new(dns_config)?;
        dns_server.run().await?;

        if !tun_inet.contains(&fake_ip)
            && let Some(tun_dev_name) = &tun_dev
        {
            let cost = if cfg!(target_os = "windows") {
                Some(4)
            } else {
                None
            };
            let ifcfg = IfConfiger {};
            ifcfg
                .add_ipv4_route(tun_dev_name, fake_ip, 32, cost)
                .await?;
        }

        // Use configured tld_dns_zone or fall back to DEFAULT_ET_DNS_ZONE if empty
        let flags = global_ctx.get_flags();
        let tld_dns_zone_clone = flags.tld_dns_zone.clone();
        let magic_tld_zone = normalize_host_zone(&tld_dns_zone_clone);

        let data = Arc::new(MagicDnsServerInstanceData {
            dns_server,
            tun_dev: tun_dev.clone(),
            fake_ip,
            magic_tld_zone,
            route_store: MagicDnsRecordStore::default(),
            static_hosts_by_client: Mutex::new(BTreeMap::new()),
            applied_static_zones: Mutex::new(BTreeSet::new()),
            record_apply: tokio::sync::Mutex::new(()),
            system_config: get_system_config(tun_dev.as_deref())?,
        });

        rpc_server
            .registry()
            .register(MagicDnsServerRpcServer::new_arc(data.clone()), "");
        rpc_server.set_hook(data.clone());

        data.update_dns_records(std::iter::empty(), &tld_dns_zone_clone)
            .await
            .context("Failed to initialize DNS zone")?;

        if let Some(dns_config) = global_ctx.config.get_dns_config() {
            data.apply_static_hosts(&dns_config.hosts)
                .await
                .context("Failed to apply static DNS hosts")?;
        }

        let watch_data = data.clone();
        let watch_ctx = global_ctx.clone();
        let dns_policy_watch = AbortOnDropHandle::new(tokio::spawn(async move {
            let mut last = watch_ctx.config.get_dns_config();
            // Log once per failed config snapshot (R2: avoid 1Hz error spam while retrying).
            let mut logged_fail_for: Option<Option<DnsConfig>> = None;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let cur = watch_ctx.config.get_dns_config();
                if cur == last {
                    continue;
                }
                let _apply = watch_data.record_apply.lock().await;
                if let Err(e) = watch_data.reload_dns_policy(cur.as_ref()).await {
                    if logged_fail_for.as_ref() != Some(&cur) {
                        tracing::error!(
                            "MagicDNS dns_config hot-reload failed (will retry until success): {:?}",
                            e
                        );
                        logged_fail_for = Some(cur.clone());
                    }
                    continue;
                }
                logged_fail_for = None;
                last = cur;
            }
        }));

        let data_clone = data.clone();
        tokio::task::spawn_blocking(move || data_clone.do_system_config(&tld_dns_zone_clone))
            .await
            .context("Failed to configure system")??;

        // Install the resolver only after all fallible initialization has
        // completed, so construction failure cannot leave a managed pipeline
        // registration that never reaches async cleanup.
        let packet_filter = packet_plane
            .register_magic_dns_resolver(fake_ip, data.clone())
            .await;

        Ok(Self {
            _rpc_server: rpc_server,
            data,
            packet_filter,
            tun_inet,
            _dns_policy_watch: dns_policy_watch,
        })
    }

    pub async fn clean_env(&self) {
        if let Some(configer) = &self.data.system_config {
            let ret = configer.close();
            if let Err(e) = ret {
                tracing::error!("Failed to close system config: {:?}", e);
            }
            if !self.tun_inet.contains(&self.data.fake_ip)
                && let Some(tun_dev_name) = &self.data.tun_dev
            {
                let ifcfg = IfConfiger {};
                let _ = ifcfg
                    .remove_ipv4_route(tun_dev_name, self.data.fake_ip, 32, None)
                    .await;
            }
        }
        clear_magic_dns_os_wired();

        self.packet_filter.close().await;
    }
}

impl Drop for MagicDnsServerInstance {
    fn drop(&mut self) {
        println!("MagicDnsServerInstance dropped");
    }
}
