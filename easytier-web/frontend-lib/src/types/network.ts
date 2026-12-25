import { v4 as uuidv4 } from 'uuid'
import {
  NetworkConfig as NetworkConfigPb,
  NetworkingMethod,
  type NetworkPeerConfig,
  type NetworkConfig as ProtoNetworkConfig,
  type PortForwardConfig,
  type VpnPortalClientConfig,
  type VpnPortalConfig,
  type DnsConfig,
  type DnsHostEntry,
  type DnsForwarder,
  type PolicyRouteConfig,
} from '../generated/proto/api_manage'
import {
  VpnPortalClientState,
  VpnPortalInfo as VpnPortalInfoPb,
  type VpnPortalClientInfo,
  type VpnPortalInfo,
} from '../generated/proto/api_instance'
import {
  Action as AclAction,
  ChainType as AclChainType,
  Protocol as AclProtocol,
  type Acl,
  type AclV1,
  type Chain as AclChain,
  type GroupIdentity,
  type GroupInfo,
  type Rule as AclRule,
} from '../generated/proto/acl'
import {
  CompressionAlgoPb,
  NatType,
  type PeerFeatureFlag,
  type SecureModeConfig,
} from '../generated/proto/common'
import { prepareNetworkConfigForProtoJson } from './networkCompat'
import {
  collectConfigConflictWarnings,
  type ConfigConflictWarning,
} from '../modules/configConflicts'

export { AclAction, AclChainType, AclProtocol, CompressionAlgoPb, NatType, NetworkingMethod }
export { VpnPortalClientState }
export { collectConfigConflictWarnings }
export type { ConfigConflictWarning }
export type { Acl, AclChain, AclRule, AclV1, DnsConfig, DnsForwarder, DnsHostEntry, GroupIdentity, GroupInfo, NetworkPeerConfig, PeerFeatureFlag, PolicyRouteConfig, PortForwardConfig, SecureModeConfig, VpnPortalClientConfig, VpnPortalClientInfo, VpnPortalConfig, VpnPortalInfo }

export type NetworkConfig = Omit<
  ProtoNetworkConfig,
  | 'instance_id'
  | 'instance_recv_bps_limit'
  | 'mtu'
  | 'networking_method'
  | 'socket_mark'
  | 'peer_link_bond_count'
  | 'peer_link_replica_fill_max'
  | 'ping_interval_max_sec'
  | 'ping_fail_close_count'
> & {
  instance_id: string
  mtu: number | null
  instance_recv_bps_limit: number | string | null
  networking_method: NetworkingMethod | string
  /**
   * Linux SO_MARK（fwmark）。null = 不设置，0 = 显式设为 0。
   * 后端用 Option<u32> 区分这两者（`socket_mark.is_some()`），所以这里必须用 null 而不是 0 表示「未设置」。
   */
  socket_mark: number | null
  /** D+: opt-in peer `/0` without local exit_nodes. */
  allow_peer_default_without_exit?: boolean | null
  /**
   * 多链路聚合目标并行数。null = 未设置（后端按出厂默认 2 处理）。
   * 前端输入框留空即为 null。设为 1 时走单 default_conn。
   */
  peer_link_bond_count: number | null
  /** bond 补齐时同多样性类别成员上限。null = 未设置（后端按出厂默认 2 处理）。 */
  peer_link_replica_fill_max: number | null
  /**
   * 自适应保活 ping 的最大退避间隔（秒）。null = 未设置（后端按出厂默认 32 处理）。
   * 直连（非打洞）隧道沿用该全局值；NAT 后节点建议 10，见 help。
   */
  ping_interval_max_sec: number | null
  /** PeerConn 连续保活失败多少次后拆连重建。null = 未设置（后端按出厂默认 10 处理）。 */
  ping_fail_close_count: number | null
}

export type NormalizedAclV1 = AclV1 & {
  group: GroupInfo
}

const UINT64_MAX = (1n << 64n) - 1n

interface NetworkingConfigFields {
  peer_urls: string[]
  peers?: NetworkPeerConfig[]
  public_server_url?: string
  networking_method?: NetworkingMethod | string
}

interface NetworkingMethodOptions {
  fillPeerUrlsFromPeers?: boolean
}

function emptyGroupInfo(): GroupInfo {
  return {
    declares: [],
    members: [],
  }
}

function emptyAcl(): Acl {
  return {
    acl_v1: {
      group: emptyGroupInfo(),
      chains: [],
    },
  }
}

export function DEFAULT_NETWORK_CONFIG(): NetworkConfig {
  return {
    ...NetworkConfigPb.create(),

    instance_id: uuidv4(),

    dhcp: true,
    virtual_ipv4: '',
    network_length: 24,
    network_name: 'easytier',
    network_secret: '',
    credential_file: '',

    networking_method: NetworkingMethod.Manual,
    public_server_url: '',
    peer_urls: [],

    proxy_cidrs: [],

    advanced_settings: false,

    listener_urls: [
      'tcp://0.0.0.0:11010',
      'udp://0.0.0.0:11010',
      'wg://0.0.0.0:11011',
    ],
    latency_first: true,
    dev_name: '',

    use_smoltcp: false,
    disable_ipv6: false,
    ipv6_public_addr_auto: false,
    ipv6_public_addr_provider: false,
    ipv6_public_addr_prefix: '',
    // KCP is off by default, matching core `gen_default_flags()`: the lossy-link
    // proxy costs CPU on every hop and its auto-enable policy is still a roadmap
    // item (P2.5). Users who want it opt in explicitly.
    enable_kcp_proxy: false,
    disable_kcp_input: false,
    enable_quic_proxy: false,
    disable_quic_input: false,
    disable_p2p: false,
    p2p_only: false,
    lazy_p2p: false,
    bind_device: true,
    no_tun: false,
    enable_exit_node: false,
    relay_all_peer_rpc: false,
    disable_relay_data: false,
    need_p2p: false,
    multi_thread: true,
    proxy_forward_by_system: false,
    disable_encryption: false,
    encryption_algorithm: 'aes-gcm',
    data_compress_algo: CompressionAlgoPb.None,
    prefer_peer_relay: false,
    socket_mark: null,
    default_protocol: 'udp,tcp',
    disable_tcp_hole_punching: false,
    disable_udp_hole_punching: false,
    disable_upnp: false,
    enable_udp_broadcast_relay: false,
    disable_sym_hole_punching: false,
    enable_relay_network_whitelist: false,
    relay_network_whitelist: [],
    enable_manual_routes: false,
    routes: [],
    exit_nodes: [],
    // Form owns `policy_routes` (incl. empty = clear). Proto3 repeated fields
    // have no presence, so the backend needs this bit to distinguish "clear"
    // from "field omitted by an older client".
    policy_routes: [],
    has_policy_routes: true,
    enable_socks5: false,
    socks5_port: 1080,
    // Match core `gen_default_flags().mtu = 1380` (toml.rs). This used to be
    // `null`, which resolved to the core default anyway (api_input.rs only
    // applies `if let Some(mtu)`), so the effective value was never wrong — but
    // a new network showed an empty MTU field while a TOML one showed a
    // literal, and any round-trip through `new_from_config` pinned a literal
    // instead of deferring to the core default. Spell it out so both ends
    // display and persist the same number.
    mtu: 1380,
    instance_recv_bps_limit: null,
    peer_link_bond_count: 2,
    peer_link_replica_fill_max: 2,
    // Match core `gen_default_flags()` (toml.rs): ping_interval_max_sec = 10,
    // ping_fail_close_count = 10. Spelled out like `mtu` so both ends display
    // and persist the same number. The 10s interval is deliberate: 32s used to
    // outlive a ~30s carrier-NAT UDP mapping on *direct* tunnels and blackhole
    // them between keepalives (tailscale-gap audit §5). Set 32 explicitly to
    // restore the old slower pacing.
    ping_interval_max_sec: 10,
    ping_fail_close_count: 10,
    mapped_listeners: [],
    enable_magic_dns: false,
    enable_private_mode: false,
    port_forwards: [],
    acl: emptyAcl(),
  }
}

function cleanPeerUrls(urls: string[] | undefined): string[] {
  return (urls ?? []).map((url) => url.trim()).filter((url) => url.length > 0)
}

function cleanNetworkPeers(peers: NetworkPeerConfig[] | undefined): NetworkPeerConfig[] {
  return (peers ?? [])
    .map((peer) => ({
      ...peer,
      uri: peer.uri.trim(),
    }))
    .filter((peer) => peer.uri.length > 0)
}

function peersFromUrls(urls: string[], existingPeers: NetworkPeerConfig[]): NetworkPeerConfig[] {
  const peersByUri = new Map<string, NetworkPeerConfig>()
  for (const peer of existingPeers) {
    if (!peersByUri.has(peer.uri)) {
      peersByUri.set(peer.uri, peer)
    }
  }

  return urls.map((uri) => ({
    ...(peersByUri.get(uri) ?? {}),
    uri,
  }))
}

export function ensureAclRuleLists(rule: AclRule): AclRule {
  rule.ports ??= []
  rule.source_ips ??= []
  rule.destination_ips ??= []
  rule.source_ports ??= []
  rule.source_groups ??= []
  rule.destination_groups ??= []
  return rule
}

export function ensureAclChain(chain: AclChain): AclChain {
  chain.rules ??= []
  chain.rules.forEach(ensureAclRuleLists)
  return chain
}

export function ensureGroupInfo(group: GroupInfo): GroupInfo {
  group.declares ??= []
  group.members ??= []
  return group
}

export function ensureAclV1(acl: Acl): NormalizedAclV1 {
  acl.acl_v1 ??= { chains: [], group: emptyGroupInfo() }
  acl.acl_v1.chains ??= []
  acl.acl_v1.chains.forEach(ensureAclChain)
  acl.acl_v1.group = ensureGroupInfo(acl.acl_v1.group ?? emptyGroupInfo())
  return acl.acl_v1 as NormalizedAclV1
}

function normalizeAcl(acl: Acl | undefined): Acl {
  const source = acl ?? emptyAcl()
  const aclV1 = source.acl_v1 ?? { chains: [], group: emptyGroupInfo() }
  return {
    ...source,
    acl_v1: {
      ...aclV1,
      chains: (aclV1.chains ?? []).map((chain) => ({
        ...chain,
        rules: (chain.rules ?? []).map((rule) => ({ ...ensureAclRuleLists({ ...rule }) })),
      })),
      group: ensureGroupInfo({
        ...(aclV1.group ?? emptyGroupInfo()),
        declares: aclV1.group?.declares ?? [],
        members: aclV1.group?.members ?? [],
      }),
    },
  }
}

function isGroupInfoEmpty(group: GroupInfo | undefined): boolean {
  return (group?.declares?.length ?? 0) === 0 && (group?.members?.length ?? 0) === 0
}

function isAclEmpty(acl: Acl | undefined): boolean {
  const aclV1 = acl?.acl_v1
  return !aclV1 || ((aclV1.chains?.length ?? 0) === 0 && isGroupInfoEmpty(aclV1.group))
}

function normalizeUint64ForInput(v: bigint | number | string | null | undefined): number | string | null {
  if (v == null) return null

  try {
    const n = typeof v === 'bigint' ? v : BigInt(v)
    if (n === 0n || n > UINT64_MAX) return null
    return n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : n.toString()
  } catch {
    return null
  }
}

function normalizeNumberForInput(v: number | string | null | undefined): number | null {
  if (v == null) return null
  const n = Number(v)
  return Number.isFinite(n) ? n : null
}

function toBackendUint64(v: number | bigint | string | null | undefined): bigint | undefined {
  if (v == null || v === '') return undefined
  try {
    const n = typeof v === 'bigint' ? v : BigInt(v)
    return n > 0n && n <= UINT64_MAX ? n : undefined
  } catch {
    return undefined
  }
}

function applyNetworkingMethod(
  config: NetworkingConfigFields,
  options: NetworkingMethodOptions = {},
): void {
  const existingPeers = cleanNetworkPeers(config.peers)
  config.peer_urls = cleanPeerUrls(config.peer_urls)
  if (options.fillPeerUrlsFromPeers && config.peer_urls.length === 0 && existingPeers.length > 0) {
    config.peer_urls = existingPeers.map((peer) => peer.uri)
  }

  const publicServerUrl = config.public_server_url?.trim() ?? ''
  const networkingMethod = config.networking_method ?? NetworkingMethod.Manual

  switch (networkingMethod) {
    case NetworkingMethod.PublicServer:
      config.peer_urls = publicServerUrl
        ? [publicServerUrl]
        : (options.fillPeerUrlsFromPeers ? existingPeers.map((peer) => peer.uri) : [])
      break
    case NetworkingMethod.Manual:
      break
    case NetworkingMethod.Standalone:
    default:
      config.peer_urls = []
      break
  }

  config.networking_method = NetworkingMethod.Manual
  config.public_server_url = ''
  config.peers = peersFromUrls(config.peer_urls, existingPeers)
}

/**
 * Schemes allowed in `default_protocol` preference CSV (P-AUTO.L1).
 * Direct sorts advertised listeners by this list (including wg/faketcp).
 * Manual URL failover only rewrites among tcp/udp/ws/wss/quic on the core side.
 */
export const DEFAULT_PROTOCOL_SCHEMES = ['tcp', 'udp', 'ws', 'wss', 'quic', 'wg', 'faketcp'] as const

export type DefaultProtocolScheme = (typeof DEFAULT_PROTOCOL_SCHEMES)[number]

/**
 * Parse CSV / legacy single value into an ordered unique preference list.
 *
 * Empty / all-invalid falls back to the same default the core uses
 * (`udp,tcp`): udp first so an inner TCP flow (RDP/SSH/HTTP) is not wrapped in
 * another retransmitting transport, tcp second so "UDP blocked, fall back to
 * TCP" still works. Keep in sync with `easytier-core/src/config/protocol_preference.rs`.
 */
export function parseDefaultProtocolList(raw: string | null | undefined): DefaultProtocolScheme[] {
  const allowed = new Set<string>(DEFAULT_PROTOCOL_SCHEMES)
  const out: DefaultProtocolScheme[] = []
  const seen = new Set<string>()
  for (const token of (raw ?? '').split(',')) {
    const scheme = token.trim().toLowerCase()
    if (!scheme || !allowed.has(scheme) || seen.has(scheme))
      continue
    seen.add(scheme)
    out.push(scheme as DefaultProtocolScheme)
  }
  return out.length > 0 ? out : ['udp', 'tcp']
}

/** Canonical CSV for `flags.default_protocol`. */
export function normalizeDefaultProtocol(raw: string | null | undefined): string {
  return parseDefaultProtocolList(raw).join(',')
}

/**
 * Normalize config for form / proto round-trip.
 * Does **not** rewrite mutually exclusive flags — call
 * {@link collectConfigConflictWarnings} for tip-only conflict alerts.
 */
export function normalizeNetworkConfig(config: NetworkConfig): NetworkConfig {
  const normalized = NetworkConfigPb.fromJson(prepareNetworkConfigForProtoJson(config) as any, {
    ignoreUnknownFields: true,
  }) as unknown as NetworkConfig

  applyNetworkingMethod(normalized, { fillPeerUrlsFromPeers: true })
  normalized.mtu = normalizeNumberForInput(normalized.mtu)
  normalized.peer_link_bond_count = normalizeNumberForInput(normalized.peer_link_bond_count as number | null | undefined)
  normalized.peer_link_replica_fill_max = normalizeNumberForInput(normalized.peer_link_replica_fill_max as number | null | undefined)
  normalized.ping_interval_max_sec = normalizeNumberForInput(normalized.ping_interval_max_sec as number | null | undefined)
  normalized.ping_fail_close_count = normalizeNumberForInput(normalized.ping_fail_close_count as number | null | undefined)
  normalized.socket_mark = normalizeNumberForInput(normalized.socket_mark as number | null | undefined)
  // 枚举/算法串归一到 canonical 默认值，避免下拉框显示空白。
  // 0（Invalid）与 1（None）等价、'' 与 'aes-gcm' 等价，所以这么夹不会改变语义。
  normalized.data_compress_algo =
    (normalized.data_compress_algo ?? 0) < 1 ? CompressionAlgoPb.None : normalized.data_compress_algo
  normalized.encryption_algorithm = normalized.encryption_algorithm || 'aes-gcm'
  normalized.default_protocol = normalizeDefaultProtocol(normalized.default_protocol)
  normalized.instance_recv_bps_limit = normalizeUint64ForInput(
    normalized.instance_recv_bps_limit as any,
  )
  normalized.proxy_cidrs ??= []
  normalized.listener_urls ??= []
  normalized.relay_network_whitelist ??= []
  normalized.routes ??= []
  normalized.exit_nodes ??= []
  normalized.policy_routes ??= []
  // Always claim ownership when the form normalizes a config — otherwise an
  // empty list cannot clear an existing `[[policy_routes]]` table on save.
  normalized.has_policy_routes = true
  normalized.mapped_listeners ??= []
  normalized.port_forwards ??= []
  if (normalized.dns_config) {
    normalized.dns_config.hosts ??= []
    normalized.dns_config.forwarders ??= []
    normalized.dns_config.upstream_dns ??= []
  }
  normalized.disable_relay_data ??= false
  normalized.manual_routes_append ??= false
  if (normalized.vpn_portal_config) {
    normalized.vpn_portal_config.clients ??= []
    normalized.vpn_portal_config.clients.forEach((client) => {
      client.groups ??= []
    })
  }
  normalized.acl = config.acl === undefined ? undefined : normalizeAcl(normalized.acl)

  return normalized
}

export function toBackendNetworkConfig(config: NetworkConfig): NetworkConfig {
  const backend = NetworkConfigPb.fromJson(prepareNetworkConfigForProtoJson(config) as any, {
    ignoreUnknownFields: true,
  })

  applyNetworkingMethod(backend)
  // See normalizeNetworkConfig: the form always owns `policy_routes`.
  backend.has_policy_routes = true
  backend.policy_routes ??= []
  backend.mtu = normalizeNumberForInput(config.mtu) ?? undefined
  // null 必须转成 undefined（字段缺席），否则后端会把「未设置」当成「设为 0」处理
  backend.peer_link_bond_count = normalizeNumberForInput(config.peer_link_bond_count) ?? undefined
  backend.peer_link_replica_fill_max = normalizeNumberForInput(config.peer_link_replica_fill_max) ?? undefined
  // 0 会被后端按「未设置」处理（api_input.rs 只接受 >0），留空 → undefined 即可
  backend.ping_interval_max_sec = normalizeNumberForInput(config.ping_interval_max_sec) ?? undefined
  backend.ping_fail_close_count = normalizeNumberForInput(config.ping_fail_close_count) ?? undefined
  // null 必须转成 undefined（字段缺席），否则后端会把「未设置」当成「设为 0」处理
  backend.socket_mark = normalizeNumberForInput(config.socket_mark) ?? undefined
  backend.instance_recv_bps_limit = toBackendUint64(config.instance_recv_bps_limit)
  if (config.acl === undefined || isAclEmpty(config.acl)) {
    backend.acl = undefined
  }
  if (backend.dns_config?.upstream_dns) {
    // List editor can leave blank draft rows; empty strings fail parse_upstream_nameserver.
    backend.dns_config.upstream_dns = backend.dns_config.upstream_dns
      .map((s) => s.trim())
      .filter((s) => s.length > 0)
  }
  if (backend.dns_config?.hosts) {
    // Blank draft host rows (Add → no name/ips yet) must not look dirty just
    // because the editor injects a default TTL.
    backend.dns_config.hosts = backend.dns_config.hosts.filter(
      (h) =>
        (h.name ?? '').trim().length > 0 ||
        (h.ips ?? []).some((ip) => (ip ?? '').trim().length > 0),
    )
  }
  if (backend.dns_config?.forwarders) {
    // Same for split-DNS rows: a row the user added but never filled carries no
    // information (`reload_split_forwarders` skips domains/servers-empty splits
    // anyway), so drop it. Keeping it would also make an untouched blank row look
    // like an unsaved edit.
    backend.dns_config.forwarders = backend.dns_config.forwarders.filter(
      (f) =>
        (f.domains ?? []).some((d) => (d ?? '').trim().length > 0) ||
        (f.servers ?? []).some((s) => (s ?? '').trim().length > 0),
    )
  }

  return NetworkConfigPb.toJson(backend, {
    useProtoFieldName: true,
  }) as unknown as NetworkConfig
}

export function normalizeVpnPortalInfo(info: unknown): VpnPortalInfo {
  return VpnPortalInfoPb.fromJson(info as any, { ignoreUnknownFields: true })
}

export interface NetworkInstance {
  instance_id: string

  running: boolean
  error_msg: string

  detail?: NetworkInstanceRunningInfo
}

export interface NetworkInstanceRunningInfo {
  dev_name: string
  my_node_info: NodeInfo
  events: Array<string>,
  routes: Route[]
  peers: PeerInfo[]
  peer_route_pairs: PeerRoutePair[]
  running: boolean
  error_msg?: string
  /** Desktop L2 sync summary: desired vs installed proxy CIDRs. */
  proxy_cidr_route_sync?: string
  /**
   * Presence bit for "new core" route-policy fields (proto optional bool).
   * Hosts treat `!= null/undefined` as new-core and install `desired_proxy_cidrs`
   * verbatim; absent ⇒ fall back to legacy local assembly (Android JNI / GUI / OHOS).
   */
  allow_peer_default_without_exit?: boolean | null
  /** Configured exit VIPs mirrored for host-side aggregators. */
  exit_nodes?: string[]
  /**
   * Core-computed L2 desired proxy-CIDR set. Empty arrays may be omitted on the
   * JSON wire; combine with `allow_peer_default_without_exit` presence.
   */
  desired_proxy_cidrs?: string[]
  /**
   * VIP dataplane reachability, **one entry per PeerConn**. A peer with several
   * tunnels therefore has several entries, each probed on its own conn.
   * Absent on old cores ⇒ all rows "unknown", never "unreachable".
   */
  peer_vip_reachability?: PeerVipReachabilityInfo[]
  /**
   * Runtime `[[policy_routes]]` after live exit_nodes merge (L6).
   * Absent on old cores ⇒ hide the status panel (do not show an empty table).
   */
  policy_routes_effective?: EffectivePolicyRouteInfo[]
}

/** Mirrors api.instance.EffectivePolicyRoute. */
export interface EffectivePolicyRouteInfo {
  rule_id: number | string
  cidr?: string | null
  domains?: string[]
  config_peers?: string[]
  effective_candidates?: string[]
  merge_exit_nodes?: boolean
  select_by?: string
  failover_when?: string
  if_all_unavailable?: string
  state?: string
  active_peer_id?: number | string | null
  resolved_peer_ids?: Array<number | string>
  /**
   * L3: peer a `failover_when = never` rule is pinned to. Stays set (and the
   * rule keeps routing to it) while that peer is unreachable.
   */
  pinned_peer_id?: number | string | null
  /**
   * L2: per-candidate composite cost + source for `quality` / `degraded` rules.
   * Same unit for both sources, but "path" is accumulated from published edge
   * weights and "edge" is a local first-hop measurement.
   */
  peer_costs?: PeerCostInfo[]
  sugar?: boolean
}

/** Mirrors api.instance.PeerCost. */
export interface PeerCostInfo {
  peer_id: number | string
  cost: number
  /** "path" | "edge" */
  source?: string
}

/**
 * Mirrors api.instance.PeerVipReachability (see generated proto for enum values).
 *
 * Joining rules: match `peer_id`, then `conn_id` for a specific link.
 * `conn_id === ''` marks a peer-level entry, i.e. a peer reached over a path we
 * cannot attribute to one of its conns (relay-only); per-row Tags fall back to it
 * when the row's own conn has no entry.
 */
export interface PeerVipReachabilityInfo {
  peer_id: number | string
  /** The PeerConn this result belongs to; empty for a peer-level entry. */
  conn_id?: string
  /**
   * PeerVipState on the wire:
   * - numeric 0–3 from some paths, or
   * - pbjson string `"PEER_VIP_STATE_*"` from Tauri serde (and omitted when 0).
   * Normalize with `normalizeVipState` before comparing.
   */
  state?: number | string
  rtt_ms?: number
  checked_at_unix_ms?: string | number
  error?: string
}

export interface Ipv4Addr {
  addr: number
}

export interface Ipv4Inet {
  address: Ipv4Addr
  network_length: number
}

export interface Ipv6Addr {
  part1: number
  part2: number
  part3: number
  part4: number
}

export interface Url {
  url: string
}

export interface Ipv6Inet {
  address: Ipv6Addr
  network_length: number
}

export interface NodeInfo {
  virtual_ipv4: Ipv4Inet,
  virtual_ipv6?: Ipv6Inet,
  hostname: string
  version: string
  ips: {
    public_ipv4: Ipv4Addr
    interface_ipv4s: Ipv4Addr[]
    public_ipv6: Ipv6Addr
    interface_ipv6s: Ipv6Addr[]
    listeners: {
      serialization: string
      scheme_end: number
      username_end: number
      host_start: number
      host_end: number
      host: any
      port?: number
      path_start: number
      query_start?: number
      fragment_start?: number
    }[]
  }
  stun_info: StunInfo
  listeners: Url[]
  peer_id: number
}

export interface StunInfo {
  /** protobuf JSON may emit numeric or enum name (e.g. "FullCone"). */
  udp_nat_type?: number | string
  tcp_nat_type?: number | string
  last_update_time?: number | string
}

export interface Route {
  peer_id: number
  ipv4_addr: Ipv4Inet | string | null
  next_hop_peer_id: number
  cost: number
  path_latency?: number
  proxy_cidrs: string[]
  hostname: string
  stun_info?: StunInfo
  feature_flag?: PeerFeatureFlag
  inst_id: string
  version: string
  next_hop_peer_id_latency_first?: number
  cost_latency_first?: number
  path_latency_latency_first?: number
}

export interface PeerInfo {
  peer_id: number
  conns: PeerConnInfo[]
  default_conn_id?: CommonUuid
}

export interface PeerConnInfo {
  conn_id: string
  my_peer_id: number
  is_client: boolean
  peer_id: number
  features: string[]
  tunnel?: TunnelInfo
  stats?: PeerConnStats
  loss_rate?: number | string
  /** Lower is better; same formula as core select_conn (P2.1). */
  quality_score?: number
  /** Loss above fuse threshold (may still be default if all paths fused). */
  quality_fused?: boolean
  /** In bond send set when peer_link_bond_count > 1 (Phase 2b). */
  in_bond_set?: boolean
  /** Short diversity summary of a bond member, e.g. tunnel scheme ("udp"). */
  bond_class?: string
  /**
   * Per-tunnel IP flows (empty unless the node has flow accounting enabled).
   * Bytes are inner-IP bytes, not link bytes.
   */
  flows?: PeerConnFlow[]
}

/**
 * One IP flow observed on a tunnel.
 *
 * `ip` is the destination for TX flows and the source for RX flows. When the
 * node answers with masked data it holds the aggregated prefix instead of the
 * exact address and `prefix_len` is non-zero.
 */
export interface PeerConnFlow {
  conn_id: string
  peer_id: number
  ip: string
  /**
   * 0 = tx, 1 = rx. Optional because pbjson omits proto3 default `0`, so TX
   * rows often arrive without this field over JSON RPC — treat missing as tx
   * via `wireFlowDirectionKey`. May also arrive as a numeric string.
   */
  direction?: number | string
  bytes: number | string
  packets: number | string
  /** Bytes per second over the last closed rate window (node-side). */
  rate_bytes_per_sec: number | string
  last_seen_ms: number | string
  /** True when the counters are an estimate (packet sampling was active). */
  sampled?: boolean
  /** 0 = exact IP; > 0 = prefix length used for the aggregation. */
  prefix_len?: number
  /** Number of distinct IPs merged into this entry (masked views only). */
  flow_count?: number
}

export interface PeerRoutePair {
  route: Route
  peer?: PeerInfo
}

export interface UrlPb {
  url: string
}

export interface TunnelInfo {
  tunnel_type: string
  local_addr: UrlPb
  remote_addr: UrlPb
}

export interface PeerConnStats {
  rx_bytes: number | string
  tx_bytes: number | string
  rx_packets: number | string
  tx_packets: number | string
  latency_us: number | string
  /** Mean absolute consecutive RTT delta (microseconds); 0 until ≥2 samples. */
  jitter_us?: number | string
}

export interface CommonUuid {
  part1?: number
  part2?: number
  part3?: number
  part4?: number
}

// 添加新行
export const addRow = (rows: PortForwardConfig[]) => {
  rows.push({
    proto: 'tcp',
    bind_ip: '',
    bind_port: 65535,
    dst_ip: '',
    dst_port: 65535,
  });
};

// 删除行
export const removeRow = (index: number, rows: PortForwardConfig[]) => {
  rows.splice(index, 1);
};

export const DEFAULT_DNS_HOST_TTL_SECS = 300

export function emptyDnsConfig(): DnsConfig {
  return { hosts: [], forwarders: [], upstream_dns: [] }
}

export function addDnsHostRow(rows: DnsHostEntry[]) {
  rows.push({
    name: '',
    ips: [],
    ttl_secs: DEFAULT_DNS_HOST_TTL_SECS,
  })
}

export function removeDnsHostRow(index: number, rows: DnsHostEntry[]) {
  rows.splice(index, 1)
}

/** Defaults for a freshly added `[[policy_routes]]` row (mirrors the TOML example). */
export const DEFAULT_POLICY_ROUTE = {
  select_by: 'priority',
  failover_when: 'unreachable',
  if_all_unavailable: 'open',
} as const

export function addPolicyRouteRow(rows: PolicyRouteConfig[]) {
  rows.push({
    cidr: '',
    domains: [],
    peers: [],
    ...DEFAULT_POLICY_ROUTE,
  })
}

export function removePolicyRouteRow(index: number, rows: PolicyRouteConfig[]) {
  rows.splice(index, 1)
}

export enum EventType {
  TunDeviceReady = 'TunDeviceReady', // string
  TunDeviceError = 'TunDeviceError', // string

  PeerAdded = 'PeerAdded', // number
  PeerRemoved = 'PeerRemoved', // number
  PeerConnAdded = 'PeerConnAdded', // PeerConnInfo
  PeerConnRemoved = 'PeerConnRemoved', // PeerConnInfo

  ListenerAdded = 'ListenerAdded', // any
  ListenerAddFailed = 'ListenerAddFailed', // any, string
  ListenerAcceptFailed = 'ListenerAcceptFailed', // any, string
  ConnectionAccepted = 'ConnectionAccepted', // string, string
  ConnectionError = 'ConnectionError', // string, string, string

  Connecting = 'Connecting', // any
  ConnectError = 'ConnectError', // string, string, string

  VpnPortalStarted = 'VpnPortalStarted', // string
  VpnPortalClientConnected = 'VpnPortalClientConnected', // string, string
  VpnPortalClientDisconnected = 'VpnPortalClientDisconnected', // string, string, string

  DhcpIpv4Changed = 'DhcpIpv4Changed', // ipv4 | null, ipv4 | null
  DhcpIpv4Conflicted = 'DhcpIpv4Conflicted', // ipv4 | null

  PortForwardAdded = 'PortForwardAdded', // PortForwardConfigPb

  ProxyCidrsUpdated = 'ProxyCidrsUpdated', // string[], string[]

  UdpBroadcastRelayStartResult = 'UdpBroadcastRelayStartResult', // { capture_backend?: string, error?: string }
}
