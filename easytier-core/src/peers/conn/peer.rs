use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use arc_swap::ArcSwapOption;
use crossbeam::atomic::AtomicCell;
use dashmap::{DashMap, DashSet};
use parking_lot::{Mutex, RwLock};

use tokio::{select, sync::mpsc};

use tracing::Instrument;

use super::conn_bond::{
    BondCandidate, BondConfig, bond_flow_to_conn_hash, conn_diversity_class, flow_key_from_payload,
    pick_bond_set,
};
use super::conn_select::{
    ConnMetrics, ConnSelectConfig, cached_path_unusable, is_unfused_verified, pick_default_conn,
    score_conn,
};
use super::peer_conn::{PeerConn, PeerConnId};
use super::peer_conn_ping::{PingFailCloseGate, may_tear_down_for_ping_failure};
use crate::peers::{
    PacketRecvChan,
    context::{ArcPeerContext, PeerEvent},
    flow_table::{FlowDirection, FlowTable},
    util::shrink_dashmap,
};
use crate::{
    config::PeerId,
    packet::ZCPacket,
    peers::error::Error,
    proto::{core_peer::peer::PeerConnInfo, peer_rpc::PeerIdentityType},
};
use tokio_util::task::AbortOnDropHandle;

type ArcPeerConn = Arc<PeerConn>;
type ConnMap = Arc<DashMap<PeerConnId, ArcPeerConn>>;

pub struct Peer {
    pub peer_node_id: PeerId,
    conns: ConnMap,
    context: ArcPeerContext,

    packet_recv_chan: PacketRecvChan,

    close_event_sender: mpsc::Sender<PeerConnId>,
    #[allow(dead_code)]
    close_event_listener: AbortOnDropHandle<()>,

    shutdown_notifier: Arc<tokio::sync::Notify>,

    default_conn: Arc<ArcSwapOption<PeerConn>>,
    /// Cached bond members when `peer_link_bond_count > 1` (cleared with default_conn).
    bond_conns: Arc<ArcSwapOption<Vec<ArcPeerConn>>>,
    default_conn_update_lock: Arc<Mutex<()>>,
    /// Survives periodic default_conn cache clears for hysteresis (P1.7).
    last_default_conn_id: AtomicCell<Option<PeerConnId>>,
    better_streak: AtomicU32,
    peer_identity_type: Arc<AtomicCell<Option<PeerIdentityType>>>,
    peer_public_key: Arc<RwLock<Option<Vec<u8>>>>,
    #[allow(dead_code)]
    default_conn_clear_task: AbortOnDropHandle<()>,
    /// Per-tunnel IP flow accounting (disabled by default).
    flow_table: Arc<FlowTable>,
    /// P1.5: times we refused to tear the last verified PeerConn on ping failure.
    close_skipped_last: Arc<AtomicU64>,
}

impl Peer {
    pub(crate) fn new(
        peer_node_id: PeerId,
        packet_recv_chan: PacketRecvChan,
        context: ArcPeerContext,
        flow_table: Arc<FlowTable>,
    ) -> Self {
        let conns: ConnMap = Arc::new(DashMap::new());
        let (close_event_sender, mut close_event_receiver) = mpsc::channel(10);
        let shutdown_notifier = Arc::new(tokio::sync::Notify::new());
        let peer_identity_type = Arc::new(AtomicCell::new(None));
        let peer_identity_type_copy = peer_identity_type.clone();
        let peer_public_key = Arc::new(RwLock::new(None));
        let peer_public_key_copy = peer_public_key.clone();
        let default_conn = Arc::new(ArcSwapOption::empty());
        let bond_conns = Arc::new(ArcSwapOption::empty());
        let default_conn_update_lock = Arc::new(Mutex::new(()));
        let last_default_conn_id = AtomicCell::new(None);
        let better_streak = AtomicU32::new(0);

        let conns_copy = conns.clone();
        let shutdown_notifier_copy = shutdown_notifier.clone();
        let context_copy = context.clone();
        let default_conn_copy = default_conn.clone();
        let bond_conns_copy_close = bond_conns.clone();
        let default_conn_update_lock_copy = default_conn_update_lock.clone();
        let close_event_listener = AbortOnDropHandle::new(tokio::spawn(
            async move {
                loop {
                    select! {
                        ret = close_event_receiver.recv() => {
                            if ret.is_none() {
                                break;
                            }
                            let ret = ret.unwrap();

                            let removed_conn = {
                                let _update_guard = default_conn_update_lock_copy.lock();
                                let removed_conn = conns_copy.remove(&ret);
                                if let Some((_, conn)) = removed_conn.as_ref() {
                                    let cached_conn = default_conn_copy.load();
                                    if cached_conn
                                        .as_ref()
                                        .is_some_and(|cached| Arc::ptr_eq(cached, conn))
                                    {
                                        default_conn_copy.store(None);
                                    }
                                    // Drop bond cache if the closed conn was a member.
                                    if bond_conns_copy_close
                                        .load()
                                        .as_ref()
                                        .is_some_and(|members: &Arc<Vec<ArcPeerConn>>| {
                                            members.iter().any(|m| Arc::ptr_eq(m, conn))
                                        })
                                    {
                                        bond_conns_copy_close.store(None);
                                    }
                                }
                                removed_conn
                            };

                            // Warn only when we actually remove — duplicate close
                            // events (list cleanup + Drop waiter) previously logged twice.
                            if let Some((_, conn)) = removed_conn {
                                tracing::warn!(
                                    ?peer_node_id,
                                    ?ret,
                                    "notified that peer conn is closed",
                                );
                                context_copy.issue_event(PeerEvent::PeerConnRemoved(
                                    conn.get_conn_info(),
                                ));
                                shrink_dashmap(&conns_copy, Some(4));
                                if conns_copy.is_empty() {
                                    peer_identity_type_copy.store(None);
                                    *peer_public_key_copy.write() = None;
                                }
                            }
                        }

                        _ = shutdown_notifier_copy.notified() => {
                            close_event_receiver.close();
                            tracing::warn!(?peer_node_id, "peer close event listener notified");
                        }
                    }
                }
                tracing::info!("peer {} close event listener exit", peer_node_id);
            }
            .instrument(tracing::info_span!(
                "peer_close_event_listener",
                ?peer_node_id,
            )),
        ));

        let conns_copy = conns.clone();
        let default_conn_copy = default_conn.clone();
        let bond_conns_copy = bond_conns.clone();
        let default_conn_clear_task = AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                crate::foundation::time::sleep(std::time::Duration::from_secs(5)).await;
                if conns_copy.len() > 1 {
                    default_conn_copy.store(None);
                    bond_conns_copy.store(None);
                }
            }
        }));

        Peer {
            peer_node_id,
            conns,
            packet_recv_chan,
            context,

            close_event_sender,
            close_event_listener,

            shutdown_notifier,
            default_conn,
            bond_conns,
            default_conn_update_lock,
            last_default_conn_id,
            better_streak,
            peer_identity_type,
            peer_public_key,
            default_conn_clear_task,
            flow_table,
            close_skipped_last: Arc::new(AtomicU64::new(0)),
        }
    }

    /// How many times ping-fail teardown was skipped because this was the last
    /// verified path (P1.5). Useful for status / existing-network acceptance.
    pub fn close_skipped_last_count(&self) -> u64 {
        self.close_skipped_last.load(Ordering::Relaxed)
    }

    /// Build the P1.5 close gate for `conn_id` / `notifier`.
    ///
    /// Under [`Self::default_conn_update_lock`]: if a verified unfused alternative
    /// exists, mark this conn closed (so concurrent gates cannot both close) and
    /// allow teardown; otherwise increment [`Self::close_skipped_last`] and deny.
    fn build_ping_fail_close_gate(
        &self,
        conn_id: PeerConnId,
        notifier: Arc<super::peer_conn::PeerConnCloseNotify>,
    ) -> PingFailCloseGate {
        let conns = self.conns.clone();
        let context = self.context.clone();
        let lock = self.default_conn_update_lock.clone();
        let skipped = self.close_skipped_last.clone();
        Arc::new(move || {
            let _guard = lock.lock();
            if notifier.is_closed() {
                return true;
            }
            let cfg = context.conn_select_config();
            let alternatives: Vec<ConnMetrics> = conns
                .iter()
                .filter_map(|entry| {
                    let conn = entry.value();
                    if conn.is_closed() || conn.get_conn_id() == conn_id {
                        return None;
                    }
                    Some(Self::conn_select_metrics(conn))
                })
                .collect();
            if !may_tear_down_for_ping_failure(alternatives.iter(), cfg) {
                skipped.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            // Claim close under the lock so a racing peer_conn cannot also pass
            // the alternative check against this still-open conn.
            notifier.notify_close();
            true
        })
    }

    pub async fn add_peer_conn(&self, mut conn: PeerConn) -> Result<(), Error> {
        let conn_identity_type = conn.get_peer_identity_type();
        let peer_identity_type = self.peer_identity_type.load();
        if let Some(peer_identity_type) = peer_identity_type {
            if peer_identity_type != conn_identity_type {
                return Err(Error::SecretKeyError(format!(
                    "peer identity type mismatch. peer: {:?}, conn: {:?}",
                    peer_identity_type, conn_identity_type
                )));
            }
        } else {
            self.peer_identity_type.store(Some(conn_identity_type));
        }

        let close_notifier = conn.get_close_notifier();
        // Subscribe *before* start_pingpong: the P1.5 close gate may call
        // `notify_close` under the peer lock while the keepalive task is still
        // running. If we subscribed afterwards, `get_waiter` would see a taken
        // sender and the close event would never reach the peer map.
        let close_waiter = close_notifier.get_waiter().await;
        let conn_id_for_close = close_notifier.get_conn_id();
        let conn_info = conn.get_conn_info();
        let conn_pubkey = conn_info.noise_remote_static_pubkey.clone();
        {
            let mut peer_pubkey = self.peer_public_key.write();
            if let Some(existing_pubkey) = peer_pubkey.as_ref() {
                if existing_pubkey != &conn_pubkey {
                    return Err(Error::SecretKeyError(format!(
                        "peer public key mismatch. peer_id: {}, existing_len: {}, new_len: {}",
                        self.peer_node_id,
                        existing_pubkey.len(),
                        conn_pubkey.len()
                    )));
                }
            } else {
                *peer_pubkey = Some(conn_pubkey);
            }
        }

        conn.start_recv_loop(self.packet_recv_chan.clone()).await;
        let close_gate =
            self.build_ping_fail_close_gate(conn.get_conn_id(), conn.get_close_notifier());
        conn.start_pingpong(Some(close_gate));
        self.conns.insert(conn.get_conn_id(), Arc::new(conn));

        let close_event_sender = self.close_event_sender.clone();
        tokio::spawn(async move {
            if let Some(mut waiter) = close_waiter {
                let _ = waiter.recv().await;
            }
            if let Err(e) = close_event_sender.send(conn_id_for_close).await {
                tracing::warn!(?conn_id_for_close, "failed to send close event: {}", e);
            }
        });

        self.context
            .issue_event(PeerEvent::PeerConnAdded(conn_info));
        Ok(())
    }

    fn select_conn(&self) -> Option<ArcPeerConn> {
        let _update_guard = self.default_conn_update_lock.lock();
        if let Some(conn) = self.default_conn.load_full() {
            return Some(conn);
        }

        let cfg = ConnSelectConfig::from_flags(&self.context.flags());
        let mut scored = Vec::with_capacity(self.conns.len());
        let mut by_id = std::collections::HashMap::with_capacity(self.conns.len());
        for entry in self.conns.iter() {
            let conn = entry.value().clone();
            // Closing tunnels must not win default_conn on stale metrics.
            if conn.is_closed() {
                continue;
            }
            let stats = conn.get_stats();
            let metrics = ConnMetrics {
                conn_id: conn.get_conn_id(),
                latency_us: stats.latency_us,
                loss_rate: conn.loss_rate(),
                jitter_us: stats.jitter_us,
                is_hole_punched: conn.is_hole_punched(),
            };
            scored.push(score_conn(&metrics, cfg));
            by_id.insert(conn.get_conn_id(), conn);
        }

        let last = self.last_default_conn_id.load();
        let streak = self.better_streak.load(Ordering::Relaxed);
        let (picked_id, next_streak) = pick_default_conn(&scored, last, streak, cfg)?;
        self.better_streak.store(next_streak, Ordering::Relaxed);
        self.last_default_conn_id.store(Some(picked_id));

        let selected = by_id.get(&picked_id).cloned();
        if let Some(conn) = selected.as_ref() {
            self.default_conn.store(Some(conn.clone()));
        }
        selected
    }

    pub async fn send_msg(&self, msg: ZCPacket) -> Result<(), Error> {
        // `bond_config()` borrows the config snapshot; `context.flags()` would
        // deep-copy `FlagsInConfig` on every packet (bond is enabled by
        // default via `peer_link_bond_count = 2`).
        let bond = self.context.bond_config();
        if bond.enabled() {
            let members = self.select_bond_conns(bond);
            if let Some(members) = members
                && !members.is_empty()
            {
                // Prefer precomputed key (plaintext before encrypt); payload hash
                // is only a fallback for paths that never set bond_flow_key.
                let key = msg
                    .bond_flow_key()
                    .unwrap_or_else(|| flow_key_from_payload(msg.payload()));
                // Consistent hashing over conn ids, not `key % member_count`:
                // hashing the member's *position* re-points unrelated flows
                // whenever the member set changes (S4). Inlined here rather
                // than calling `bond_member_for_flow` so no `Vec<PeerConnId>`
                // is allocated per packet.
                let mut picked: Option<&ArcPeerConn> = None;
                let mut picked_hash = u64::MAX;
                for conn in members.iter() {
                    let h = bond_flow_to_conn_hash(key, conn.get_conn_id());
                    if h < picked_hash {
                        picked_hash = h;
                        picked = Some(conn);
                    }
                }
                let Some(conn) = picked else {
                    // Unreachable: guarded by `!members.is_empty()` above.
                    return Err(Error::PeerNoConnectionError(self.peer_node_id));
                };
                // Capture meta before move; book only after the sink accepts the
                // packet so failed sends do not inflate TX counters.
                let meta = msg.flow_meta();
                let conn_id = conn.get_conn_id();
                // On member failure drop the cached set so the next packet rebuilds
                // without a half-dead member (matches single-path cache-clear semantics).
                return match conn.send_msg(msg).await {
                    Ok(()) => {
                        self.record_tx_flow(conn_id, meta);
                        Ok(())
                    }
                    Err(e) => {
                        self.bond_conns.store(None);
                        Err(e)
                    }
                };
            }
            // Fall through to single-path select if bond set empty.
        }

        let default_conn = self.default_conn.load();
        if let Some(conn) = default_conn.as_ref() {
            if self.cached_conn_should_invalidate(conn) {
                self.default_conn.store(None);
            } else {
                let meta = msg.flow_meta();
                let conn_id = conn.get_conn_id();
                conn.send_msg(msg).await?;
                self.record_tx_flow(conn_id, meta);
                return Ok(());
            }
        }
        drop(default_conn);

        let Some(conn) = self.select_conn() else {
            return Err(Error::PeerNoConnectionError(self.peer_node_id));
        };
        let meta = msg.flow_meta();
        let conn_id = conn.get_conn_id();
        conn.send_msg(msg).await?;
        self.record_tx_flow(conn_id, meta);

        Ok(())
    }

    /// Book a locally originated packet after the chosen tunnel accepted it.
    ///
    /// The inner destination IP is attached to the packet as a local-only field
    /// before it is compressed/encrypted (see
    /// [`crate::packet::ZCPacket::flow_meta`]); control packets and forwarded
    /// packets carry no such field and are therefore not counted. Callers must
    /// invoke this only after `send_msg` returns `Ok`, so sink failures do not
    /// inflate TX totals.
    fn record_tx_flow(&self, conn_id: PeerConnId, meta: Option<crate::packet::FlowMeta>) {
        if !self.flow_table.is_enabled() {
            return;
        }
        let Some(meta) = meta else {
            return;
        };
        self.flow_table.record(
            conn_id,
            self.peer_node_id,
            meta.dst_ip,
            FlowDirection::Tx,
            u64::from(meta.inner_len),
            1,
            crate::peers::flow_table::now_unix_millis(),
        );
    }

    /// Sends on one **specific** PeerConn instead of letting `send_msg` pick
    /// (bond hash / `select_conn`).
    ///
    /// Needed by per-link diagnostics such as the VIP reachability prober: to
    /// answer "is *this* tunnel usable" you must not let conn selection quietly
    /// substitute a healthy path — that would make a dead link look healthy
    /// whenever a standby exists.
    ///
    /// Deliberately bypasses `default_conn` caching and bond fan-out: the caller
    /// named the link, so there is nothing to select.
    pub async fn send_msg_on_conn(&self, conn_id: &PeerConnId, msg: ZCPacket) -> Result<(), Error> {
        let Some(conn) = self.conns.get(conn_id).map(|entry| entry.value().clone()) else {
            return Err(Error::NotFound);
        };
        if conn.is_closed() {
            return Err(Error::NotFound);
        }
        conn.send_msg(msg).await
    }

    /// Live (non-closed) PeerConn ids, for callers that need to enumerate links.
    pub fn live_conn_ids(&self) -> Vec<PeerConnId> {
        self.conns
            .iter()
            .filter(|entry| !entry.value().is_closed())
            .map(|entry| *entry.key())
            .collect()
    }

    fn conn_select_metrics(conn: &PeerConn) -> ConnMetrics {
        let stats = conn.get_stats();
        ConnMetrics {
            conn_id: conn.get_conn_id(),
            latency_us: stats.latency_us,
            loss_rate: conn.loss_rate(),
            jitter_us: stats.jitter_us,
            is_hole_punched: conn.is_hole_punched(),
        }
    }

    /// True when another live PeerConn is a *real* alternative: verified and
    /// below the loss fuse. Unverified hole-punches do not count, matching the
    /// `has_unfused` rule in `pick_default_conn` / `pick_bond_set`.
    fn has_unfused_alternative(&self, exclude: PeerConnId, cfg: ConnSelectConfig) -> bool {
        self.conns.iter().any(|entry| {
            let conn = entry.value();
            if conn.is_closed() || conn.get_conn_id() == exclude {
                return false;
            }
            is_unfused_verified(&Self::conn_select_metrics(conn), cfg)
        })
    }

    fn cached_conn_should_invalidate(&self, conn: &PeerConn) -> bool {
        if conn.is_closed() {
            return true;
        }
        // `conn_select_config()` borrows the config snapshot, so the fuse scan
        // costs only atomic loads on each conn's latency window.
        let cfg = self.context.conn_select_config();
        cached_path_unusable(
            false,
            &Self::conn_select_metrics(conn),
            cfg,
            self.has_unfused_alternative(conn.get_conn_id(), cfg),
        )
    }

    /// Bond cache is stale if any member is closed/fused while a better path exists.
    fn bond_cache_should_invalidate(&self, members: &[ArcPeerConn], cfg: ConnSelectConfig) -> bool {
        let any_member_bad = members.iter().any(|conn| {
            let metrics = Self::conn_select_metrics(conn);
            let scored = score_conn(&metrics, cfg);
            conn.is_closed() || scored.fused
        });
        if !any_member_bad {
            return false;
        }
        // Rebuild only when a verified, unfused path exists (unverified hole-punch
        // does not count — same rule as pick_default_conn).
        self.conns.iter().any(|entry| {
            let conn = entry.value();
            !conn.is_closed() && is_unfused_verified(&Self::conn_select_metrics(conn), cfg)
        })
    }

    /// Build / refresh the bond member cache (diversity-first, replica-fill).
    fn select_bond_conns(&self, bond: BondConfig) -> Option<Arc<Vec<ArcPeerConn>>> {
        let cfg = self.context.conn_select_config();
        if let Some(cached) = self.bond_conns.load_full()
            && !cached.is_empty()
            && !self.bond_cache_should_invalidate(cached.as_slice(), cfg)
        {
            return Some(cached);
        }

        let _update_guard = self.default_conn_update_lock.lock();
        // Re-check under lock.
        if let Some(cached) = self.bond_conns.load_full()
            && !cached.is_empty()
            && !self.bond_cache_should_invalidate(cached.as_slice(), cfg)
        {
            return Some(cached);
        }

        let mut candidates = Vec::with_capacity(self.conns.len());
        let mut by_id = std::collections::HashMap::with_capacity(self.conns.len());
        for entry in self.conns.iter() {
            let conn = entry.value().clone();
            if conn.is_closed() {
                continue;
            }
            let metrics = Self::conn_select_metrics(&conn);
            candidates.push(BondCandidate {
                scored: score_conn(&metrics, cfg),
                class: conn_diversity_class(&conn),
            });
            by_id.insert(conn.get_conn_id(), conn);
        }

        let ids = pick_bond_set(&candidates, bond, cfg);
        if ids.is_empty() {
            self.bond_conns.store(None);
            return None;
        }
        let mut members: Vec<ArcPeerConn> = ids
            .into_iter()
            .filter_map(|id| by_id.get(&id).cloned())
            .collect();
        if members.is_empty() {
            self.bond_conns.store(None);
            return None;
        }
        // Stable order so 5s cache rebuild keeps the same flow→member mapping
        // when the member set is unchanged (conn_id is stable).
        members.sort_by_key(|c| c.get_conn_id());
        let members = Arc::new(members);
        self.bond_conns.store(Some(members.clone()));
        Some(members)
    }

    pub async fn close_peer_conn(&self, conn_id: &PeerConnId) -> Result<(), Error> {
        // Route through the conn's close notifier so the waiter is the only
        // sender on `close_event_sender`. Pushing the UUID here as well caused
        // duplicate "peer conn is closed" events for the same conn.
        let Some(conn) = self.conns.get(conn_id).map(|entry| entry.value().clone()) else {
            return Err(Error::NotFound);
        };
        conn.get_close_notifier().notify_close();
        Ok(())
    }

    pub async fn list_peer_conns(&self) -> Vec<PeerConnInfo> {
        let mut conns = vec![];
        for conn in self.conns.iter() {
            // do not lock here, otherwise it will cause dashmap deadlock
            conns.push(conn.clone());
        }

        let cfg = ConnSelectConfig::from_flags(&self.context.flags());
        let mut live: Vec<(uuid::Uuid, ArcPeerConn, PeerConnInfo)> = Vec::new();
        for conn in conns {
            let info = conn.get_conn_info();
            if info.is_closed {
                let conn_id = info.conn_id.parse().ok();
                if let Some(conn_id) = conn_id {
                    let _ = self.close_peer_conn(&conn_id).await;
                }
                continue;
            }
            let Ok(conn_id) = info.conn_id.parse::<uuid::Uuid>() else {
                continue;
            };
            live.push((conn_id, conn, info));
        }

        // Attach the same quality score/fuse flags used by select_conn so the
        // status surface can explain why a path is (or is not) default_conn.
        let scored: Vec<_> = live
            .iter()
            .map(|(conn_id, conn, _)| {
                let stats = conn.get_stats();
                score_conn(
                    &ConnMetrics {
                        conn_id: *conn_id,
                        latency_us: stats.latency_us,
                        loss_rate: conn.loss_rate(),
                        jitter_us: stats.jitter_us,
                        is_hole_punched: conn.is_hole_punched(),
                    },
                    cfg,
                )
            })
            .collect();
        let by_id: std::collections::HashMap<_, _> =
            scored.iter().map(|s| (s.conn_id, *s)).collect();

        // Bond membership for status: conn ids currently in the bond send set.
        let bond_members: std::collections::HashSet<PeerConnId> = self
            .bond_conns
            .load_full()
            .map(|members| members.iter().map(|c| c.get_conn_id()).collect())
            .unwrap_or_default();

        live.into_iter()
            .map(|(conn_id, conn, mut info)| {
                if let Some(s) = by_id.get(&conn_id) {
                    info.quality_score = s.score as f32;
                    info.quality_fused = s.fused;
                    info.unverified_hole_punch = s.unverified_hole_punch;
                }
                if bond_members.contains(&conn_id) {
                    info.in_bond_set = true;
                    info.bond_class = conn_diversity_class(&conn).scheme;
                }
                info
            })
            .collect()
    }

    pub fn has_live_conns(&self) -> bool {
        self.conns.iter().any(|entry| !entry.value().is_closed())
    }

    /// ≥1 live conn that is not *sustainedly* fast-probe degraded.
    ///
    /// The narrower sibling of [`Self::has_live_conns`]: a conn that is open but
    /// has stopped round-tripping still counts as live there (correctly — we do
    /// not want to tear it down), but it must not be the last thing standing
    /// between us and an expensive detour. `false` here means "connected, and
    /// carrying nothing".
    pub fn has_usable_conns(&self) -> bool {
        self.conns.iter().any(|entry| {
            let conn = entry.value();
            !conn.is_closed() && !conn.is_fast_probe_sustainedly_degraded()
        })
    }

    pub fn live_conn_count(&self) -> usize {
        self.conns
            .iter()
            .filter(|entry| !entry.value().is_closed())
            .count()
    }

    /// Current bond send-set size (see `pick_bond_set`), building the cached set
    /// if it is absent. `0` when bonding is off or no candidate qualifies.
    ///
    /// Used by bond fill: a live out-of-band standby path is not a member, so
    /// fill must key off the send set, not the live conn count.
    pub fn bond_set_size(&self) -> usize {
        let bond = BondConfig::from_flags(&self.context.flags());
        if !bond.enabled() {
            return 0;
        }
        self.select_bond_conns(bond)
            .map(|members| members.len())
            .unwrap_or(0)
    }

    pub fn has_directly_connected_conn(&self) -> bool {
        self.conns
            .iter()
            .any(|entry| !entry.value().is_closed() && !entry.value().is_hole_punched())
    }

    #[cfg(test)]
    pub(crate) fn has_direct_attached_conn(&self) -> bool {
        self.conns.iter().any(|entry| {
            let conn = entry.value();
            !conn.is_closed() && !conn.is_hole_punched() && conn.is_attached()
        })
    }

    pub fn get_directly_connections(&self) -> DashSet<uuid::Uuid> {
        self.conns
            .iter()
            .filter(|entry| !(entry.value()).is_hole_punched())
            .map(|entry| (entry.value()).get_conn_id())
            .collect()
    }

    pub fn get_default_conn_id(&self) -> PeerConnId {
        if let Some(conn) = self.default_conn.load().as_ref() {
            return conn.get_conn_id();
        }
        // Bonding send may never cache `default_conn`; select so status / close
        // helpers still see a real path when any live PeerConn exists.
        self.select_conn()
            .map(|conn| conn.get_conn_id())
            .unwrap_or_default()
    }

    pub fn get_peer_identity_type(&self) -> Option<PeerIdentityType> {
        self.peer_identity_type.load()
    }

    pub fn get_peer_public_key(&self) -> Option<Vec<u8>> {
        self.peer_public_key.read().clone()
    }
}

// pritn on drop
impl Drop for Peer {
    fn drop(&mut self) {
        self.conns.retain(|_, conn| {
            self.context
                .issue_event(PeerEvent::PeerConnRemoved(conn.get_conn_info()));
            false
        });
        self.shutdown_notifier.notify_one();
        tracing::info!("peer {} drop", self.peer_node_id);
    }
}

#[cfg(test)]
mod tests {
    use super::super::conn_select::{
        ConnMetrics, ConnSelectConfig, conn_quality_score, pick_default_conn, score_conn,
    };
    use uuid::Uuid;

    fn id(n: u8) -> Uuid {
        Uuid::from_bytes([n; 16])
    }

    #[test]
    fn measured_relay_precedes_unverified_hole_punch_path() {
        let cfg = ConnSelectConfig::default();
        let scored = [
            score_conn(
                &ConnMetrics {
                    conn_id: id(1),
                    latency_us: 0,
                    loss_rate: 0.0,
                    jitter_us: 0,
                    is_hole_punched: true,
                },
                cfg,
            ),
            score_conn(
                &ConnMetrics {
                    conn_id: id(2),
                    latency_us: 20_000,
                    loss_rate: 0.0,
                    jitter_us: 0,
                    is_hole_punched: false,
                },
                cfg,
            ),
        ];
        let (picked, _) = pick_default_conn(&scored, None, 0, cfg).unwrap();
        assert_eq!(picked, id(2));
    }

    #[test]
    fn unverified_regular_connection_keeps_existing_priority() {
        // latency 0 on a non-hole-punched path is still a valid measured-or-idle RTT;
        // quality score treats it as best RTT (not deferred).
        let cfg = ConnSelectConfig::default();
        let a = conn_quality_score(0, 0.0, 0, cfg);
        let b = conn_quality_score(20_000, 0.0, 0, cfg);
        assert!(a < b);
    }

    #[test]
    fn verified_lower_quality_path_can_be_preferred() {
        let cfg = ConnSelectConfig::default();
        let a = conn_quality_score(5_000, 0.0, 0, cfg);
        let b = conn_quality_score(20_000, 0.0, 0, cfg);
        assert!(a < b);
    }
}
