use arc_swap::ArcSwapOption;
use crossbeam::atomic::AtomicCell;
use futures::{StreamExt, TryFutureExt};
use std::{
    any::Any,
    fmt::Debug,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use tokio::sync::Mutex;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use guarden::guard;
use hmac::Mac;
use prost::Message;

use tokio::{sync::broadcast, task::JoinSet};

use tracing::Instrument;

use snow::{HandshakeState, params::NoiseParams};

use crate::foundation::time::{Duration, timeout};

use super::{
    peer_conn_liveness::{FEATURE as LIVENESS_ECHO_FEATURE, PeerConnLiveness},
    peer_conn_ping::PeerConnPinger,
    peer_session::{PeerSession, PeerSessionAction},
};
use crate::peers::{
    PacketRecvChan, PeerConnectionOrigin, PeerPacketIngress,
    context::{ArcPeerContext, NetworkIdentity, NetworkSecretDigest},
    send_peer_packet_to_chan,
    traffic_metrics::data_packet_payload_len,
};
use crate::{
    config::PeerId,
    packet::{PacketType, ZCPacket},
    peers::conn::peer_session::{PeerSessionStore, SessionKey, UpsertResponderSessionReturn},
    peers::error::Error,
    proto::{
        common::{SecureModeConfig, TunnelInfo},
        core_peer::peer::{PeerConnInfo, PeerConnStats},
        peer_rpc::{
            HandshakeRequest, PeerConnNoiseMsg1Pb, PeerConnNoiseMsg2Pb, PeerConnNoiseMsg3Pb,
            PeerConnSessionActionPb, PeerIdentityType, SecureAuthLevel,
        },
    },
    tunnel::{
        Tunnel, TunnelError, ZCPacketStream,
        filter::{StatsRecorderTunnelFilter, TunnelFilter, TunnelFilterChain, TunnelWithFilter},
        mpsc::{MpscTunnel, MpscTunnelSender},
        stats::{Throughput, WindowLatency},
    },
};

use super::egress_fq::{EGRESS_FLOW_LANES, EGRESS_LANE_CAP, EGRESS_PRIORITY_CAP, EgressFairQueue};

pub type PeerConnId = uuid::Uuid;

const MAGIC: u32 = 0xd1e1a5e1;
const VERSION: u32 = 1;

/// The proof of client secret.
#[derive(Debug)]
struct SecretProof {
    challenge: Vec<u8>,
    proof: Vec<u8>,
}

/// The result of noise handshake.
#[derive(Debug)]
#[allow(dead_code)]
struct NoiseHandshakeResult {
    peer_id: PeerId,
    session: Arc<PeerSession>,
    local_static_pubkey: Vec<u8>,
    remote_static_pubkey: Vec<u8>,
    secure_auth_level: SecureAuthLevel,
    peer_identity_type: PeerIdentityType,
    remote_network_name: String,

    secret_digest: Vec<u8>,

    // foreign network manager use this to verify peer.
    // the challenge will be sent to authorized peer and compare the proof against it.
    client_secret_proof: Option<SecretProof>,
    remote_features: Vec<String>,
}

#[derive(Clone)]
struct PeerSessionTunnelFilter {
    enabled: bool,
    my_peer_id: Arc<AtomicCell<PeerId>>,
    peer_id: Arc<AtomicCell<Option<PeerId>>>,
    session: Arc<ArcSwapOption<PeerSession>>,
}

impl PeerSessionTunnelFilter {
    fn new_with_peer(my_peer_id: PeerId, enabled: bool) -> Self {
        Self {
            enabled,
            my_peer_id: Arc::new(AtomicCell::new(my_peer_id)),
            peer_id: Arc::new(AtomicCell::new(None)),
            session: Arc::new(ArcSwapOption::empty()),
        }
    }

    fn set_my_peer_id(&self, my_peer_id: PeerId) {
        self.my_peer_id.store(my_peer_id);
    }

    fn set_peer_id(&self, peer_id: PeerId) {
        self.peer_id.store(Some(peer_id));
    }

    fn set_session(&self, session: Arc<PeerSession>) {
        self.session.store(Some(session));
    }

    fn should_skip_encrypt(&self, hdr: &crate::packet::PeerManagerHeader) -> bool {
        hdr.packet_type == PacketType::NoiseHandshakeMsg1 as u8
            || hdr.packet_type == PacketType::NoiseHandshakeMsg2 as u8
            || hdr.packet_type == PacketType::NoiseHandshakeMsg3 as u8
            || hdr.packet_type == PacketType::RelayHandshake as u8
            || hdr.packet_type == PacketType::RelayHandshakeAck as u8
            || hdr.packet_type == PacketType::Rehandshake as u8
            || hdr.packet_type == PacketType::Ping as u8
            || hdr.packet_type == PacketType::Pong as u8
    }
}

impl TunnelFilter for PeerSessionTunnelFilter {
    type FilterOutput = ();

    fn before_send(&self, mut data: crate::tunnel::SinkItem) -> Option<crate::tunnel::SinkItem> {
        if !self.enabled {
            return Some(data);
        }

        let Some(hdr) = data.peer_manager_header() else {
            return Some(data);
        };

        if self.should_skip_encrypt(hdr) {
            return Some(data);
        }

        let Some(peer_id) = self.peer_id.load() else {
            return Some(data);
        };

        let my_peer_id = self.my_peer_id.load();
        if my_peer_id != hdr.from_peer_id.get() || hdr.to_peer_id.get() != peer_id {
            return Some(data);
        }

        let session_guard = self.session.load();
        let Some(session) = session_guard.as_deref() else {
            return Some(data);
        };
        if let Err(e) = session.encrypt_payload(my_peer_id, peer_id, &mut data) {
            tracing::warn!(
                ?my_peer_id,
                ?peer_id,
                ?e,
                "PeerSessionTunnelFilter: encrypt failed, dropping packet"
            );
            return None;
        }

        Some(data)
    }

    fn after_received(&self, data: crate::tunnel::StreamItem) -> Option<crate::tunnel::StreamItem> {
        if !self.enabled {
            return Some(data);
        }

        let mut data = match data {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };

        let Some(hdr) = data.peer_manager_header() else {
            return Some(Ok(data));
        };

        if self.should_skip_encrypt(hdr) {
            return Some(Ok(data));
        }

        let from_peer_id = hdr.from_peer_id.get();
        if from_peer_id == 0 {
            return Some(Ok(data));
        }

        let Some(peer_id) = self.peer_id.load() else {
            return Some(Ok(data));
        };

        if from_peer_id != peer_id {
            return Some(Ok(data));
        }

        let session_guard = self.session.load();
        let Some(session) = session_guard.as_deref() else {
            return Some(Ok(data));
        };

        let my_peer_id = self.my_peer_id.load();
        if hdr.to_peer_id.get() != my_peer_id {
            return Some(Ok(data));
        }

        if let Err(e) = session.decrypt_payload(from_peer_id, my_peer_id, &mut data) {
            if !session.is_valid() {
                // Session auto-invalidated after too many consecutive failures.
                // Close the connection to trigger reconnection with a fresh handshake.
                tracing::error!(?e, "session invalidated, closing connection");
                return Some(Err(TunnelError::InternalError(
                    "session invalidated due to consecutive decrypt failures".to_string(),
                )));
            }
            // Transient failure, drop this packet but keep the connection alive.
            return None;
        }

        Some(Ok(data))
    }

    fn filter_output(&self) {}
}

pub struct PeerConnCloseNotify {
    conn_id: PeerConnId,
    sender: Arc<std::sync::Mutex<Option<broadcast::Sender<()>>>>,
}

impl PeerConnCloseNotify {
    pub(super) fn new(conn_id: PeerConnId) -> Self {
        let (sender, _) = broadcast::channel(1);
        Self {
            conn_id,
            sender: Arc::new(std::sync::Mutex::new(Some(sender))),
        }
    }

    /// Mark this conn closed. Idempotent (`take` twice is a no-op).
    ///
    /// `pub(crate)` so [`super::peer::Peer`] can claim a ping-fail teardown under
    /// its lock (P1.5) before concurrent peers re-check alternatives.
    pub(crate) fn notify_close(&self) {
        self.sender.lock().unwrap().take();
    }

    pub async fn get_waiter(&self) -> Option<broadcast::Receiver<()>> {
        if let Some(sender) = self.sender.lock().unwrap().as_mut() {
            let receiver = sender.subscribe();
            return Some(receiver);
        }
        None
    }

    pub fn get_conn_id(&self) -> PeerConnId {
        self.conn_id
    }

    pub fn is_closed(&self) -> bool {
        self.sender.lock().unwrap().is_none()
    }
}

/// First packet types that only an *already established* peer (or a peer that
/// still believes the session is alive) sends. Seeing one before our handshake
/// means the remote holds a stale PeerConn for a session this node lost
/// (restart / teardown race) — distinct from garbage traffic that should just
/// be rejected as `unexpected packet type`.
pub(crate) fn is_stale_session_first_packet(packet_type: u8) -> bool {
    matches!(
        packet_type,
        t if t == PacketType::Data as u8
            || t == PacketType::Ping as u8
            || t == PacketType::Pong as u8
            || t == PacketType::RpcReq as u8
            || t == PacketType::RpcResp as u8
            || t == PacketType::ForeignNetworkPacket as u8
            || t == PacketType::KcpSrc as u8
            || t == PacketType::KcpDst as u8
            || t == PacketType::QuicSrc as u8
            || t == PacketType::QuicDst as u8
            || t == PacketType::DataWithKcpSrcModified as u8
            || t == PacketType::DataWithQuicSrcModified as u8
    )
}

pub struct PeerConn {
    conn_id: PeerConnId,
    origin: PeerConnectionOrigin,

    my_peer_id: PeerId,
    peer_id_hint: Option<PeerId>,
    context: ArcPeerContext,

    secure_mode_cfg: Option<SecureModeConfig>,
    session_filter: PeerSessionTunnelFilter,
    noise_handshake_result: Option<NoiseHandshakeResult>,

    #[allow(dead_code)]
    tunnel: Arc<Mutex<Box<dyn Any + Send + 'static>>>,
    sink: MpscTunnelSender,
    recv: Mutex<Option<Pin<Box<dyn ZCPacketStream>>>>,
    tunnel_info: Option<TunnelInfo>,
    /// Per-flow egress fair queue (`enable_egress_fair_queue`, default on).
    /// `None` restores the direct-sink FIFO path. The drain task lives in
    /// `tasks` and owns a clone of `sink`.
    egress_fq: Option<std::sync::Arc<EgressFairQueue>>,

    tasks: JoinSet<Result<(), TunnelError>>,

    info: Option<HandshakeRequest>,
    is_client: Option<bool>,

    // remote or local
    is_hole_punched: bool,
    // Optional cap for ping backoff. Set at TCP hole-punch admission so idle
    // NAT mappings stay alive; None keeps the historical ~32s schedule.
    ping_max_interval: Option<Duration>,

    close_event_notifier: Arc<PeerConnCloseNotify>,

    ctrl_resp_sender: broadcast::Sender<ZCPacket>,

    latency_stats: Arc<WindowLatency>,
    throughput: Arc<Throughput>,
    loss_rate_stats: Arc<AtomicU32>,
    /// Phase F: set by the fast liveness probe while the link stops
    /// round-tripping. Published as 100% loss by `loss_rate()` so the edge cost
    /// is inflated and OSPF re-routes, without closing the conn.
    fast_probe_degraded: Arc<AtomicBool>,
    /// Phase F2: `fast_probe_degraded` past the sustained window. This one, and
    /// only this one, is allowed to re-price **our own** outgoing edge in the local
    /// SPF — see `FAST_PROBE_SUSTAINED_ROUNDS` for why that needs more evidence.
    fast_probe_sustained: Arc<AtomicBool>,
    /// Every proven round trip on the keepalive path, as a monotonically
    /// increasing counter. The fast probe is the sole writer of the two flags
    /// above; the keepalive contributes evidence through this epoch instead of
    /// clearing them directly (which used to flip the published loss rate on
    /// every keepalive pong, re-pricing the edge and re-running SPF).
    fast_probe_roundtrip_epoch: Arc<AtomicU32>,
    liveness: PeerConnLiveness,

    peer_session_store: Arc<PeerSessionStore>,
    my_encrypt_algo: String,
}

impl Debug for PeerConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerConn")
            .field("conn_id", &self.conn_id)
            .field("my_peer_id", &self.my_peer_id)
            .field("info", &self.info)
            .finish()
    }
}

impl PeerConn {
    #[cfg(test)]
    pub(crate) fn new(
        my_peer_id: PeerId,
        context: ArcPeerContext,
        tunnel: Box<dyn Tunnel>,
        peer_session_store: Arc<PeerSessionStore>,
    ) -> Self {
        Self::new_with_peer_id_hint_and_origin(
            my_peer_id,
            context,
            tunnel,
            None,
            peer_session_store,
            PeerConnectionOrigin::Network,
        )
    }

    pub(crate) fn new_with_peer_id_hint_and_origin(
        my_peer_id: PeerId,
        context: ArcPeerContext,
        tunnel: Box<dyn Tunnel>,
        peer_id_hint: Option<PeerId>,
        peer_session_store: Arc<PeerSessionStore>,
        origin: PeerConnectionOrigin,
    ) -> Self {
        let flags = context.flags();
        let tunnel_info = tunnel.info();
        let (ctrl_sender, _ctrl_receiver) = broadcast::channel(8);

        let secure_mode_cfg = context.secure_mode();
        let session_filter = PeerSessionTunnelFilter::new_with_peer(
            my_peer_id,
            secure_mode_cfg
                .as_ref()
                .map(|cfg| cfg.enabled)
                .unwrap_or(false),
        );

        let peer_conn_tunnel_filter = StatsRecorderTunnelFilter::new();
        let throughput = peer_conn_tunnel_filter.filter_output();
        let liveness = PeerConnLiveness::new();
        let filter_chain = TunnelFilterChain::new(session_filter.clone(), peer_conn_tunnel_filter)
            .chain(liveness.clone());
        let peer_conn_tunnel = TunnelWithFilter::new(tunnel, filter_chain);
        // No-progress write budget (was a 7s whole-batch timeout that tore down
        // healthy ≤50kbps links). Liveness is owned by ping/fast-probe.
        let mut mpsc_tunnel = MpscTunnel::new(peer_conn_tunnel, Some(Duration::from_secs(30)));

        let (recv, sink) = (mpsc_tunnel.get_stream(), mpsc_tunnel.get_sink());

        let conn_id = PeerConnId::new_v4();
        let my_encrypt_algo = flags.encryption_algorithm;

        // Egress fair queue: per-flow lanes so a bulk transfer cannot hog the
        // tunnel sink ahead of interactive flows (RDP, VoIP). Control packets
        // take a priority lane. Disable via `enable_egress_fair_queue = false`
        // to restore the exact historical direct-sink FIFO. The flag is read
        // per conn, so a runtime change applies to newly created conns.
        let egress_fq = if flags.enable_egress_fair_queue {
            // Grace-period observability: without this line there is nothing in
            // the log that distinguishes "FQ is on and the tunnel is slow" from
            // "FQ never got enabled on this conn".
            tracing::debug!(
                ?conn_id,
                ?peer_id_hint,
                priority_cap = EGRESS_PRIORITY_CAP,
                lane_cap = EGRESS_LANE_CAP,
                lanes = EGRESS_FLOW_LANES,
                "egress fair queue enabled for new peer conn"
            );
            Some(std::sync::Arc::new(
                EgressFairQueue::new().with_throughput(throughput.clone()),
            ))
        } else {
            None
        };
        let mut tasks = JoinSet::new();
        if let Some(fq) = &egress_fq {
            let fq = fq.clone();
            let sink_for_drain = sink.clone();
            tasks.spawn(async move {
                fq.run(sink_for_drain).await;
                Ok(())
            });
        }

        PeerConn {
            conn_id,
            origin,

            my_peer_id,
            peer_id_hint,
            context,

            secure_mode_cfg,
            session_filter,
            noise_handshake_result: None,

            tunnel: Arc::new(Mutex::new(
                Box::new(guard!([mut mpsc_tunnel] mpsc_tunnel.close()))
                    as Box<dyn Any + Send + 'static>,
            )),
            sink,
            recv: Mutex::new(Some(recv)),
            tunnel_info,
            egress_fq,

            tasks,

            info: None,
            is_client: None,

            is_hole_punched: true,
            ping_max_interval: None,

            close_event_notifier: Arc::new(PeerConnCloseNotify::new(conn_id)),

            ctrl_resp_sender: ctrl_sender,

            latency_stats: Arc::new(WindowLatency::new(15)),
            throughput,
            loss_rate_stats: Arc::new(AtomicU32::new(0)),
            fast_probe_degraded: Arc::new(AtomicBool::new(false)),
            fast_probe_sustained: Arc::new(AtomicBool::new(false)),
            fast_probe_roundtrip_epoch: Arc::new(AtomicU32::new(0)),
            liveness,

            peer_session_store,
            my_encrypt_algo,
        }
    }
    fn get_peer_session_store(&self) -> &Arc<PeerSessionStore> {
        &self.peer_session_store
    }

    pub fn is_secure_mode_enabled(&self) -> bool {
        self.secure_mode_cfg
            .as_ref()
            .map(|cfg| cfg.enabled)
            .unwrap_or(false)
    }

    // pri, pub
    fn get_keypair(&self) -> Result<(Vec<u8>, Vec<u8>), Error> {
        let cfg = self
            .secure_mode_cfg
            .as_ref()
            .ok_or_else(|| Error::WaitRespError("secure mode config not set".to_owned()))?;
        Ok((
            cfg.private_key()?.as_bytes().to_vec(),
            cfg.public_key()?.as_bytes().to_vec(),
        ))
    }

    pub fn get_conn_id(&self) -> PeerConnId {
        self.conn_id
    }

    #[cfg(test)]
    pub(crate) fn is_attached(&self) -> bool {
        self.origin == PeerConnectionOrigin::Attached
    }

    pub fn set_is_hole_punched(&mut self, is_hole_punched: bool) {
        self.is_hole_punched = is_hole_punched;
    }

    pub fn is_hole_punched(&self) -> bool {
        self.is_hole_punched
    }

    pub(crate) fn set_ping_max_interval(&mut self, max_interval: Option<Duration>) {
        self.ping_max_interval = max_interval;
    }

    pub(crate) fn tunnel_type(&self) -> Option<&str> {
        self.tunnel_info
            .as_ref()
            .map(|info| info.tunnel_type.as_str())
    }

    /// Maximum idle gap between control pings.
    ///
    /// Defaults to `flags.ping_interval_max_sec` (10s since 2026-10; was 32s before).
    /// Per-conn override (TCP hole-punch → 1s) wins when it is stricter (lower).
    pub(crate) fn max_ping_interval(&self) -> Duration {
        let flags_max = {
            let secs = self.context.flags().ping_interval_max_sec;
            let secs = if secs == 0 {
                crate::config::toml::DEFAULT_PING_INTERVAL_MAX_SEC
            } else {
                secs
            };
            Duration::from_secs(secs as u64)
        };
        match self.ping_max_interval {
            Some(cap) => cap.min(flags_max),
            None => flags_max,
        }
    }

    fn ping_fail_close_count(&self) -> u32 {
        let n = self.context.flags().ping_fail_close_count;
        if n == 0 {
            crate::config::toml::DEFAULT_PING_FAIL_CLOSE_COUNT
        } else {
            n
        }
    }

    pub fn is_closed(&self) -> bool {
        self.close_event_notifier.is_closed()
    }

    async fn wait_handshake(&self, need_retry: &mut bool) -> Result<HandshakeRequest, Error> {
        *need_retry = false;

        let mut locked = self.recv.lock().await;
        let recv = locked.as_mut().unwrap();
        let rsp = match recv.next().await {
            Some(Ok(rsp)) => rsp,
            Some(Err(e)) => {
                return Err(Error::WaitRespError(format!(
                    "conn recv error during wait handshake response, err: {:?}",
                    e
                )));
            }
            None => {
                return Err(Error::WaitRespError(
                    "conn closed during wait handshake response".to_owned(),
                ));
            }
        };

        *need_retry = true;
        let rsp_len = rsp.buf_len() as u64;

        let Some(peer_mgr_hdr) = rsp.peer_manager_header() else {
            return Err(Error::WaitRespError(format!(
                "unexpected packet: {:?}, cannot decode peer manager hdr",
                rsp
            )));
        };

        if peer_mgr_hdr.packet_type != PacketType::HandShake as u8 {
            return Err(Error::WaitRespError(format!(
                "unexpected packet type: {:?}, packet: {:?}",
                peer_mgr_hdr.packet_type, rsp
            )));
        }

        let rsp = HandshakeRequest::decode(rsp.payload()).map_err(|e| {
            Error::WaitRespError(format!("decode handshake response error: {:?}", e))
        })?;

        if rsp.network_secret_digest.len() != std::mem::size_of::<NetworkSecretDigest>() {
            return Err(Error::WaitRespError(
                "invalid network secret digest".to_owned(),
            ));
        }

        self.record_control_rx(&rsp.network_name, rsp_len);

        Ok(rsp)
    }

    async fn wait_handshake_loop(&self) -> Result<HandshakeRequest, Error> {
        timeout(Duration::from_secs(5), async move {
            loop {
                let mut need_retry = true;
                match self.wait_handshake(&mut need_retry).await {
                    Ok(rsp) => return Ok(rsp),
                    Err(e) => {
                        // `need_retry == false` means the stream ended before a handshake
                        // packet (closed / recv error) — expected on teardown, not a decode bug.
                        if need_retry {
                            tracing::warn!("wait handshake error: {:?}", e);
                        } else {
                            tracing::debug!("wait handshake error: {:?}", e);
                            return Err(e);
                        }
                    }
                }
            }
        })
        .map_err(|e| Error::WaitRespError(format!("wait handshake timeout: {:?}", e)))
        .await?
    }

    async fn send_handshake(
        &self,
        send_secret_digest: bool,
        metric_network_name: &str,
    ) -> Result<(), Error> {
        let network = self.context.network_identity();
        let mut req = HandshakeRequest {
            magic: MAGIC,
            my_peer_id: self.my_peer_id,
            version: VERSION,
            features: vec![LIVENESS_ECHO_FEATURE.to_owned()],
            network_name: network.network_name.clone(),
            ..Default::default()
        };

        // only send network secret digest if the network is the same
        if send_secret_digest {
            req.network_secret_digest
                .extend_from_slice(&network.secret_digest().unwrap_or_default());
        } else {
            // fill zero
            req.network_secret_digest
                .extend_from_slice(&[0u8; std::mem::size_of::<NetworkSecretDigest>()]);
        }

        let hs_req = req.encode_to_vec();
        let mut zc_packet = ZCPacket::new_with_payload(&hs_req);
        zc_packet.fill_peer_manager_hdr(
            self.my_peer_id,
            PeerId::default(),
            PacketType::HandShake as u8,
        );
        let pkt_len = zc_packet.buf_len() as u64;

        self.sink.send(zc_packet).await.map_err(|e| {
            tracing::warn!("send handshake request error: {:?}", e);
            Error::WaitRespError("send handshake request error".to_owned())
        })?;
        self.record_control_tx(metric_network_name, pkt_len);

        // yield to send the response packet
        tokio::task::yield_now().await;

        Ok(())
    }

    /// Tell `remote_peer_id` that it is talking to a session this node no longer
    /// has, so it closes its stale PeerConn and re-dials with a fresh handshake.
    ///
    /// Best-effort: the hint is one unencrypted, header-only packet sent on the
    /// raw sink (it must work before any session keys exist, see
    /// [`PeerSessionTunnelFilter::should_skip_encrypt`]).
    async fn send_rehandshake_hint(&self, remote_peer_id: PeerId) -> Result<(), Error> {
        let mut pkt = ZCPacket::new_with_payload(&[]);
        pkt.fill_peer_manager_hdr(
            self.my_peer_id,
            remote_peer_id,
            PacketType::Rehandshake as u8,
        );
        self.sink
            .send(pkt)
            .await
            .map_err(|e| Error::WaitRespError(format!("send re-handshake hint error: {e:?}")))
    }

    fn decode_handshake_packet(pkt: &ZCPacket) -> Result<HandshakeRequest, Error> {
        let Some(peer_mgr_hdr) = pkt.peer_manager_header() else {
            return Err(Error::WaitRespError(
                "unexpected packet: cannot decode peer manager hdr".to_owned(),
            ));
        };

        if peer_mgr_hdr.packet_type != PacketType::HandShake as u8 {
            return Err(Error::WaitRespError(format!(
                "unexpected packet type: {:?}",
                peer_mgr_hdr.packet_type
            )));
        }

        let rsp = HandshakeRequest::decode(pkt.payload()).map_err(|e| {
            Error::WaitRespError(format!("decode handshake response error: {:?}", e))
        })?;

        if rsp.network_secret_digest.len() != std::mem::size_of::<NetworkSecretDigest>() {
            return Err(Error::WaitRespError(
                "invalid network secret digest".to_owned(),
            ));
        }

        Ok(rsp)
    }

    pub(crate) async fn recv_next_peer_manager_packet(
        &self,
        expected_pkt_type: Option<PacketType>,
    ) -> Result<ZCPacket, Error> {
        let mut locked = self.recv.lock().await;
        let recv = locked.as_mut().unwrap();

        loop {
            let Some(ret) = recv.next().await else {
                return Err(Error::WaitRespError(
                    "conn closed during wait handshake response".to_owned(),
                ));
            };
            let pkt = match ret {
                Ok(v) => v,
                Err(e) => {
                    return Err(Error::WaitRespError(format!(
                        "conn recv error during wait handshake response, err: {:?}",
                        e
                    )));
                }
            };

            let Some(peer_mgr_hdr) = pkt.peer_manager_header() else {
                continue;
            };

            if expected_pkt_type.is_none()
                || peer_mgr_hdr.packet_type == *expected_pkt_type.as_ref().unwrap() as u8
            {
                return Ok(pkt);
            }
        }
    }

    fn decode_b64_32(input: &str) -> Result<Vec<u8>, Error> {
        let decoded = BASE64_STANDARD
            .decode(input)
            .map_err(|e| Error::WaitRespError(format!("base64 decode failed: {e:?}")))?;
        if decoded.len() != 32 {
            return Err(Error::WaitRespError(format!(
                "invalid key length: {}",
                decoded.len()
            )));
        }
        Ok(decoded)
    }

    fn get_pinned_remote_static_pubkey_b64(&self) -> Option<String> {
        self.context
            .pinned_remote_static_pubkey(self.tunnel_info.as_ref())
    }

    async fn send_noise_msg<Msg: prost::Message + Debug>(
        &self,
        pb: Msg,
        packet_type: PacketType,
        remote_peer_id: PeerId,
        metric_network_name: &str,
        hs: &mut snow::HandshakeState,
    ) -> Result<(), Error> {
        tracing::info!(
            "send noise msg: {:?}, packet_type: {:?}, from: {:?}, to: {:?}",
            pb,
            packet_type,
            self.my_peer_id,
            remote_peer_id
        );
        let payload = pb.encode_to_vec();
        let mut msg = vec![0u8; 4096];
        let msg_len = hs
            .write_message(&payload, &mut msg)
            .map_err(|e| Error::WaitRespError(format!("noise write msg1 failed: {e:?}")))?;
        let mut pkt = ZCPacket::new_with_payload(&msg[..msg_len]);
        pkt.fill_peer_manager_hdr(self.my_peer_id, remote_peer_id, packet_type as u8);
        let pkt_len = pkt.buf_len() as u64;
        self.sink.send(pkt).await?;
        self.record_control_tx(metric_network_name, pkt_len);
        Ok(())
    }

    /// Unified remote peer authentication verification.
    ///
    /// Auth outcome matrix (current behavior):
    ///
    /// | Client role | Server role | Typical credential condition | Client auth level | Server auth level | Client sees server type | Server sees client type |
    /// | --- | --- | --- | --- | --- | --- | --- |
    /// | Admin | Admin | same network_secret, proof verified | NetworkSecretConfirmed | NetworkSecretConfirmed | Admin | Admin |
    /// | Credential | Admin | admin key is pinned and client key is trusted | PeerVerified | PeerVerified | Admin | Credential |
    /// | Credential | Admin | client pubkey is trusted, admin key is not pinned | EncryptedUnauthenticated | PeerVerified | Admin | Credential |
    /// | Credential | Admin | client pubkey is unknown | handshake may fail | handshake reject | unknown | unknown |
    /// | Admin | SharedNode | pinned key match | PeerVerified | EncryptedUnauthenticated | SharedNode | Admin |
    /// | Admin | SharedNode | local has no pinned key requirement | EncryptedUnauthenticated | EncryptedUnauthenticated | SharedNode | Admin |
    /// | Credential | SharedNode | no pin and not trusted | EncryptedUnauthenticated | EncryptedUnauthenticated | SharedNode | Credential |
    /// | Credential | Credential | should reject | handshake reject | handshake reject | unknown | unknown |
    ///
    /// Logic (in priority order):
    /// 1. **NetworkSecretConfirmed**: proof verification succeeds
    /// 2. **PeerVerified**: pinned_pubkey matches
    /// 3. **PeerVerified**: pubkey is in trusted list
    /// 4. **EncryptedUnauthenticated**: initiator without network_secret
    /// 5. **Reject**: none of the above
    #[allow(clippy::too_many_arguments)]
    fn verify_remote_auth(
        &self,
        proof: Option<&[u8]>,
        handshake_hash: &[u8],
        remote_pubkey: &[u8],
        pinned_pubkey: Option<&[u8]>,
        has_network_secret: bool,
        is_initiator: bool,
        remote_network_name: &str,
    ) -> Result<SecureAuthLevel, Error> {
        // 1. Verify proof
        if let Some(proof) = proof
            && let Some(mac) = self.context.secret_proof(handshake_hash)
            && mac.verify_slice(proof).is_ok()
        {
            return Ok(SecureAuthLevel::NetworkSecretConfirmed);
        }

        // 2. Check pinned pubkey
        if let Some(pinned) = pinned_pubkey {
            if pinned != remote_pubkey {
                return Err(Error::PinnedRemotePubkeyMismatch);
            }
            return Ok(SecureAuthLevel::PeerVerified);
        }

        // 3. Check if pubkey is in trusted list
        if self
            .context
            .is_pubkey_trusted(remote_pubkey, remote_network_name)
        {
            return Ok(SecureAuthLevel::PeerVerified);
        }

        // 4. If we are the initiator without network_secret, keep encrypted channel only.
        if is_initiator && !has_network_secret {
            return Ok(SecureAuthLevel::EncryptedUnauthenticated);
        }

        // 5. Reject
        Err(Error::WaitRespError(
            "authentication failed: invalid proof and unknown credential".to_owned(),
        ))
    }

    fn classify_remote_identity(
        &self,
        remote_network_name: &str,
        secure_auth_level: SecureAuthLevel,
        remote_role_hint_is_same_network: bool,
        remote_sent_secret_proof: bool,
        is_client: bool,
    ) -> PeerIdentityType {
        if !remote_role_hint_is_same_network || remote_network_name != self.context.network_name() {
            if is_client {
                PeerIdentityType::SharedNode
            } else if remote_sent_secret_proof {
                PeerIdentityType::Admin
            } else {
                PeerIdentityType::Credential
            }
        } else {
            if matches!(secure_auth_level, SecureAuthLevel::NetworkSecretConfirmed)
                || remote_sent_secret_proof
            {
                return PeerIdentityType::Admin;
            }

            PeerIdentityType::Credential
        }
    }

    async fn do_noise_handshake_as_client(&self) -> Result<NoiseHandshakeResult, Error> {
        let prologue = b"easytier-peerconn-noise".to_vec();

        let params: NoiseParams = "Noise_XX_25519_ChaChaPoly_SHA256"
            .parse()
            .map_err(|e| Error::WaitRespError(format!("parse noise params failed: {e:?}")))?;

        let pinned_remote_pubkey = self
            .get_pinned_remote_static_pubkey_b64()
            .map(|v| Self::decode_b64_32(&v))
            .transpose()?;

        let builder = snow::Builder::new(params);
        let (local_private_key, local_static_pubkey) = self.get_keypair()?;

        let network = self.context.network_identity();
        let a_session_generation = self
            .peer_id_hint
            .and_then(|peer_id| {
                self.get_peer_session_store()
                    .get(&SessionKey::new(network.network_name.clone(), peer_id))
            })
            .map(|s| s.session_generation());

        let a_conn_id = uuid::Uuid::new_v4();
        let msg1_pb = PeerConnNoiseMsg1Pb {
            version: VERSION,
            a_network_name: network.network_name.clone(),
            a_session_generation,
            a_conn_id: Some(a_conn_id.into()),
            client_encryption_algorithm: self.my_encrypt_algo.clone(),
            features: vec![LIVENESS_ECHO_FEATURE.to_owned()],
        };

        let mut hs = builder
            .prologue(&prologue)
            .map_err(|e| Error::WaitRespError(format!("set noise prologue failed: {e:?}")))?
            .local_private_key(&local_private_key)
            .map_err(|e| Error::WaitRespError(format!("set noise local key failed: {e:?}")))?
            .build_initiator()
            .map_err(|e| Error::WaitRespError(format!("build noise initiator failed: {e:?}")))?;

        self.send_noise_msg(
            msg1_pb,
            PacketType::NoiseHandshakeMsg1,
            PeerId::default(),
            &network.network_name,
            &mut hs,
        )
        .await?;

        let server_handshake_hash = hs.get_handshake_hash().to_vec();

        let msg2 = timeout(
            Duration::from_secs(5),
            self.recv_next_peer_manager_packet(Some(PacketType::NoiseHandshakeMsg2)),
        )
        .await
        .map_err(|e| Error::WaitRespError(format!("timed out waiting for noise msg2: {e:?}")))??;
        self.record_control_rx(&network.network_name, msg2.buf_len() as u64);
        let remote_peer_id = msg2.get_src_peer_id().expect("missing src peer id");
        if let Some(hint) = self.peer_id_hint
            && hint != remote_peer_id
        {
            return Err(Error::WaitRespError("peer_id mismatch".to_owned()));
        }
        let msg2_pb = Self::decode_handshake_message::<PeerConnNoiseMsg2Pb>(
            PacketType::NoiseHandshakeMsg2,
            Some(&mut hs),
            msg2,
        )?;
        if msg2_pb.a_conn_id_echo != Some(a_conn_id.into()) {
            return Err(Error::WaitRespError(
                "noise msg2 conn_id_echo mismatch".to_owned(),
            ));
        }
        let action = PeerConnSessionActionPb::try_from(msg2_pb.action)
            .map_err(|_| Error::WaitRespError("invalid session action".to_owned()))?;
        let remote_network_name = msg2_pb.b_network_name.clone();
        let remote_sent_secret_proof = msg2_pb.secret_proof_32.is_some();

        if remote_network_name == network.network_name && msg2_pb.role_hint != 1 {
            return Err(Error::WaitRespError(
                "role_hint must be 1 when network_name is same".to_owned(),
            ));
        }

        let handshake_hash_for_proof = hs.get_handshake_hash().to_vec();
        let secret_proof_32 = self
            .context
            .secret_proof(&handshake_hash_for_proof)
            .map(|mac| mac.finalize().into_bytes().to_vec());

        let secret_digest = self.context.secret_digest(&network);

        let msg3_pb = PeerConnNoiseMsg3Pb {
            a_conn_id_echo: Some(a_conn_id.into()),
            b_conn_id_echo: msg2_pb.b_conn_id,
            secret_proof_32,
            secret_digest: secret_digest.clone(),
        };
        self.send_noise_msg(
            msg3_pb,
            PacketType::NoiseHandshakeMsg3,
            remote_peer_id,
            &network.network_name,
            &mut hs,
        )
        .await?;

        let remote_static = hs
            .get_remote_static()
            .map(|x: &[u8]| x.to_vec())
            .unwrap_or_default();
        let remote_static_key = if remote_static.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&remote_static);
            Some(key)
        } else {
            None
        };

        // Effective pin: URI match first; else identity hit on any configured pin
        // (direct / hole-punch / relay remote_addr may not equal the manual URI).
        let identity_pin = pinned_remote_pubkey
            .is_none()
            .then(|| {
                self.context
                    .remote_matches_configured_pin(&remote_static)
                    .then_some(remote_static.as_slice())
            })
            .flatten();
        let effective_pinned_pubkey = pinned_remote_pubkey.as_deref().or(identity_pin);

        // Verify server authentication using unified logic
        let secure_auth_level = if msg2_pb.role_hint != 1 && effective_pinned_pubkey.is_none() {
            SecureAuthLevel::EncryptedUnauthenticated
        } else {
            self.verify_remote_auth(
                msg2_pb.secret_proof_32.as_deref(),
                &server_handshake_hash,
                &remote_static,
                effective_pinned_pubkey,
                network.network_secret.is_some(),
                true, // is_initiator
                &remote_network_name,
            )?
        };
        let peer_identity_type = self.classify_remote_identity(
            &remote_network_name,
            secure_auth_level,
            msg2_pb.role_hint == 1,
            remote_sent_secret_proof,
            true,
        );

        let algo = self.context.flags().encryption_algorithm.clone();
        let root_key = msg2_pb
            .root_key_32
            .as_deref()
            .filter(|v| v.len() == 32)
            .map(|v| {
                let mut key = [0u8; 32];
                key.copy_from_slice(v);
                key
            });
        let session_action = match action {
            PeerConnSessionActionPb::Join => PeerSessionAction::Join,
            PeerConnSessionActionPb::Sync => PeerSessionAction::Sync,
            PeerConnSessionActionPb::Create => PeerSessionAction::Create,
        };
        let session = self.get_peer_session_store().apply_initiator_action(
            &SessionKey::new(network.network_name.clone(), remote_peer_id),
            session_action,
            msg2_pb.b_session_generation,
            root_key,
            msg2_pb.initial_epoch,
            algo,
            msg2_pb.server_encryption_algorithm.clone(),
            remote_static_key,
        )?;

        Ok(NoiseHandshakeResult {
            peer_id: remote_peer_id,
            session,
            local_static_pubkey: local_static_pubkey.to_vec(),
            remote_static_pubkey: remote_static,
            secure_auth_level,
            peer_identity_type,
            remote_network_name,
            // we have authorized the peer with noise handshake, so just set secret digest same as us even remote is a shared node.
            secret_digest,
            client_secret_proof: None,
            remote_features: msg2_pb.features,
        })
    }

    fn decode_handshake_message<MsgT>(
        expected_pkt_type: PacketType,
        hs: Option<&mut HandshakeState>,
        pkt: ZCPacket,
    ) -> Result<MsgT, Error>
    where
        MsgT: prost::Message + Default,
    {
        tracing::info!(
            "decode_handshake_message: {:?}, expected_pkt_type: {:?}",
            pkt,
            expected_pkt_type
        );
        let Some(hdr) = pkt.peer_manager_header() else {
            return Err(Error::WaitRespError(
                "packet without peer manager header".to_owned(),
            ));
        };

        if hdr.packet_type != expected_pkt_type as u8 {
            return Err(Error::WaitRespError(format!(
                "packet type not {:?}",
                expected_pkt_type
            )));
        }

        let msg = match hs {
            Some(hs) => {
                let mut out = vec![0u8; 4096];
                let out_len = hs
                    .read_message(pkt.payload(), &mut out)
                    .map_err(|e| Error::WaitRespError(format!("noise read msg failed: {e:?}")))?;
                MsgT::decode(&out[..out_len])
                    .map_err(|e| Error::WaitRespError(format!("decode message failed: {e:?}")))?
            }
            None => MsgT::decode(pkt.payload())
                .map_err(|e| Error::WaitRespError(format!("decode message failed: {e:?}")))?,
        };

        Ok(msg)
    }

    async fn do_noise_handshake_as_server<Fn>(
        &mut self,
        first_msg1: ZCPacket,
        mut handshake_recved: Fn,
    ) -> Result<NoiseHandshakeResult, Error>
    where
        Fn: FnMut(&mut PeerConn, &str) -> Result<(), Error> + Send,
    {
        let prologue = b"easytier-peerconn-noise".to_vec();

        let params: NoiseParams = "Noise_XX_25519_ChaChaPoly_SHA256"
            .parse()
            .map_err(|e| Error::WaitRespError(format!("parse noise params failed: {e:?}")))?;
        let builder = snow::Builder::new(params);

        let (local_static_private_key, local_static_pubkey) = self.get_keypair()?;

        let mut hs = builder
            .prologue(&prologue)
            .map_err(|e| Error::WaitRespError(format!("set noise prologue failed: {e:?}")))?
            .local_private_key(&local_static_private_key)
            .map_err(|e| Error::WaitRespError(format!("set noise local key failed: {e:?}")))?
            .build_responder()
            .map_err(|e| Error::WaitRespError(format!("build noise responder failed: {e:?}")))?;

        let remote_peer_id = first_msg1
            .get_src_peer_id()
            .expect("msg1 must have src peer id");
        let first_msg1_len = first_msg1.buf_len() as u64;

        let msg1_pb = Self::decode_handshake_message::<PeerConnNoiseMsg1Pb>(
            PacketType::NoiseHandshakeMsg1,
            Some(&mut hs),
            first_msg1,
        )?;
        let remote_network_name = msg1_pb.a_network_name.clone();
        self.record_control_rx(&remote_network_name, first_msg1_len);

        // this may update my peer id
        handshake_recved(self, &remote_network_name)?;

        let server_network_name = self.context.network_name();
        let (role_hint, secret_proof_32) = if msg1_pb.a_network_name == server_network_name {
            (
                1,
                self.context
                    .secret_proof(hs.get_handshake_hash())
                    .map(|m| m.finalize().into_bytes().to_vec()),
            )
        } else {
            (2, None)
        };

        let algo = self.context.flags().encryption_algorithm.clone();
        let UpsertResponderSessionReturn {
            session,
            action,
            session_generation: b_session_generation,
            root_key: root_key_32,
            initial_epoch,
        } = self.get_peer_session_store().upsert_responder_session(
            &SessionKey::new(remote_network_name.clone(), remote_peer_id),
            msg1_pb.a_session_generation,
            algo.clone(),
            msg1_pb.client_encryption_algorithm.clone(),
            None,
        )?;

        let b_conn_id = uuid::Uuid::new_v4();
        let msg2_pb = PeerConnNoiseMsg2Pb {
            b_network_name: server_network_name,
            role_hint,
            action: match action {
                PeerSessionAction::Join => PeerConnSessionActionPb::Join as i32,
                PeerSessionAction::Sync => PeerConnSessionActionPb::Sync as i32,
                PeerSessionAction::Create => PeerConnSessionActionPb::Create as i32,
            },
            b_session_generation,
            root_key_32: root_key_32.map(|k| k.to_vec()),
            initial_epoch,
            b_conn_id: Some(b_conn_id.into()),
            a_conn_id_echo: msg1_pb.a_conn_id,
            secret_proof_32,
            server_encryption_algorithm: algo,
            features: vec![LIVENESS_ECHO_FEATURE.to_owned()],
        };
        self.send_noise_msg(
            msg2_pb,
            PacketType::NoiseHandshakeMsg2,
            remote_peer_id,
            &remote_network_name,
            &mut hs,
        )
        .await?;

        let handshake_hash_for_proof = hs.get_handshake_hash().to_vec();

        let msg3_pkt = timeout(
            Duration::from_secs(5),
            self.recv_next_peer_manager_packet(Some(PacketType::NoiseHandshakeMsg3)),
        )
        .await
        .map_err(|e| Error::WaitRespError(format!("timed out waiting for noise msg3: {e:?}")))??;
        self.record_control_rx(&remote_network_name, msg3_pkt.buf_len() as u64);
        let msg3_pb = Self::decode_handshake_message::<PeerConnNoiseMsg3Pb>(
            PacketType::NoiseHandshakeMsg3,
            Some(&mut hs),
            msg3_pkt,
        )?;

        if msg3_pb.a_conn_id_echo != msg1_pb.a_conn_id {
            return Err(Error::WaitRespError(
                "noise msg3 a_conn_id mismatch".to_owned(),
            ));
        }
        if msg3_pb.b_conn_id_echo != Some(b_conn_id.into()) {
            return Err(Error::WaitRespError(
                "noise msg3 b_conn_id mismatch".to_owned(),
            ));
        }

        let remote_static = hs
            .get_remote_static()
            .map(|x: &[u8]| x.to_vec())
            .unwrap_or_default();
        let remote_static_key = if remote_static.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&remote_static);
            Some(key)
        } else {
            None
        };
        session.check_or_set_peer_static_pubkey(remote_static_key)?;

        // Verify client authentication using unified logic
        // Note: Server doesn't use pinned_pubkey since it's the responder
        let secure_auth_level = if role_hint == 1 {
            self.verify_remote_auth(
                msg3_pb.secret_proof_32.as_deref(),
                &handshake_hash_for_proof,
                &remote_static,
                None, // Server doesn't have pinned_remote_pubkey
                self.context.network_identity().network_secret.is_some(),
                false, // is_initiator
                &remote_network_name,
            )?
        } else {
            SecureAuthLevel::EncryptedUnauthenticated
        };
        let peer_identity_type = self.classify_remote_identity(
            &remote_network_name,
            secure_auth_level,
            role_hint == 1,
            msg3_pb.secret_proof_32.is_some(),
            false,
        );

        Ok(NoiseHandshakeResult {
            peer_id: remote_peer_id,
            session,
            local_static_pubkey: local_static_pubkey.to_vec(),
            remote_static_pubkey: remote_static,
            secure_auth_level,
            peer_identity_type,
            remote_network_name,
            secret_digest: msg3_pb.secret_digest,
            client_secret_proof: msg3_pb.secret_proof_32.as_ref().map(|p| SecretProof {
                challenge: handshake_hash_for_proof,
                proof: p.clone(),
            }),
            remote_features: msg1_pb.features,
        })
    }

    fn build_handshake_rsp(&self, noise: &NoiseHandshakeResult) -> HandshakeRequest {
        tracing::info!("build_handshake_rsp: {:?}", noise);
        HandshakeRequest {
            magic: MAGIC,
            my_peer_id: noise.peer_id,
            version: VERSION,
            network_name: noise.remote_network_name.clone(),

            features: noise.remote_features.clone(),
            network_secret_digest: noise.secret_digest.clone(),
        }
    }

    #[tracing::instrument(skip(handshake_recved))]
    pub async fn do_handshake_as_server_ext<Fn>(
        &mut self,
        mut handshake_recved: Fn,
    ) -> Result<(), Error>
    where
        Fn: FnMut(&mut PeerConn, &str) -> Result<(), Error> + Send,
    {
        let first_pkt = timeout(
            Duration::from_secs(5),
            self.recv_next_peer_manager_packet(None),
        )
        .await
        .map_err(|e| {
            Error::WaitRespError(format!(
                "timed out waiting for first handshake packet: {e:?}"
            ))
        })??;
        let Some(hdr) = first_pkt.peer_manager_header() else {
            return Err(Error::WaitRespError(
                "first packet must have peer manager header".to_owned(),
            ));
        };

        if self.is_secure_mode_enabled() && hdr.packet_type == PacketType::NoiseHandshakeMsg1 as u8
        {
            let noise = self
                .do_noise_handshake_as_server(first_pkt, handshake_recved)
                .await?;
            // construct handshake rsp from noise result for compat.
            let handshake_rsp = self.build_handshake_rsp(&noise);
            self.session_filter.set_session(noise.session.clone());
            self.session_filter.set_peer_id(noise.peer_id);
            self.noise_handshake_result = Some(noise);

            self.info = Some(handshake_rsp);
            self.is_client = Some(false);
        } else if hdr.packet_type == PacketType::HandShake as u8 {
            let rsp = Self::decode_handshake_packet(&first_pkt)?;
            handshake_recved(self, &rsp.network_name)?;
            tracing::info!("handshake request: {:?}", rsp);
            self.record_control_rx(&rsp.network_name, first_pkt.buf_len() as u64);
            self.info = Some(rsp);
            self.is_client = Some(false);

            let send_digest = self.get_network_identity() == self.context.network_identity();
            self.send_handshake(send_digest, &self.get_network_identity().network_name)
                .await?;
        } else if is_stale_session_first_packet(hdr.packet_type) {
            // The peer talks to us as if this tunnel already carried an
            // established PeerConn (Ping/Pong/Data/RPC before any handshake):
            // typical when our instance restarted and lost its session state
            // while the remote side still holds the old PeerConn. Rejecting with
            // a generic error leaves the remote pinging a dead session until its
            // own keepalive gives up (tens of seconds), and every inbound retry
            // pays the 5s first-packet wait. Instead, bounce a `Rehandshake`
            // hint so the remote tears the stale conn down and re-dials at once.
            let first_type = hdr.packet_type;
            let remote_peer_id = first_pkt
                .get_src_peer_id()
                .filter(|id| *id != PeerId::default() && *id != self.my_peer_id);
            if let Some(remote_peer_id) = remote_peer_id
                && let Err(e) = self.send_rehandshake_hint(remote_peer_id).await
            {
                tracing::debug!(
                    ?remote_peer_id,
                    error = ?e,
                    "failed to send re-handshake hint for stale peer session"
                );
            }
            return Err(Error::WaitRespError(match remote_peer_id {
                Some(remote_peer_id) => format!(
                    "stale peer session during handshake (first packet type: {first_type}); \
                     re-handshake hint sent to peer {remote_peer_id:?}"
                ),
                None => format!(
                    "stale peer session during handshake (first packet type: {first_type}); \
                     no source peer id to notify"
                ),
            }));
        } else {
            return Err(Error::WaitRespError(format!(
                "unexpected packet type during handshake: {}",
                hdr.packet_type
            )));
        }

        self.liveness
            .set_remote_features(&self.info.as_ref().unwrap().features);

        if self.get_peer_id() == self.my_peer_id {
            Err(Error::WaitRespError("peer id conflict".to_owned()))
        } else {
            Ok(())
        }
    }

    #[tracing::instrument]
    pub async fn do_handshake_as_client(&mut self) -> Result<(), Error> {
        if self.is_secure_mode_enabled() {
            let noise = self.do_noise_handshake_as_client().await?;
            self.session_filter.set_session(noise.session.clone());
            self.session_filter.set_peer_id(noise.peer_id);

            let handshake_rsp = self.build_handshake_rsp(&noise);
            self.noise_handshake_result = Some(noise);
            self.info = Some(handshake_rsp);
            self.is_client = Some(true);
        } else {
            let network = self.context.network_identity();
            self.send_handshake(true, &network.network_name).await?;
            tracing::info!("waiting for handshake request from server");
            let rsp = self.wait_handshake_loop().await?;
            tracing::info!("handshake response: {:?}", rsp);
            self.info = Some(rsp);
            self.is_client = Some(true);
        }

        self.liveness
            .set_remote_features(&self.info.as_ref().unwrap().features);

        if self.get_peer_id() == self.my_peer_id {
            Err(Error::WaitRespError(
                "peer id conflict, are you connecting to yourself?".to_owned(),
            ))
        } else {
            Ok(())
        }
    }

    fn record_control_tx(&self, network_name: &str, bytes: u64) {
        self.context.record_control_tx(network_name, bytes);
    }

    fn record_control_rx(&self, network_name: &str, bytes: u64) {
        self.context.record_control_rx(network_name, bytes);
    }

    pub async fn start_recv_loop(&mut self, packet_recv_chan: PacketRecvChan) {
        let mut stream = self.recv.lock().await.take().unwrap();
        let sink = self.sink.clone();
        let sender = packet_recv_chan.clone();
        let close_event_notifier = self.close_event_notifier.clone();
        let ctrl_sender = self.ctrl_resp_sender.clone();
        let conn_info_for_instrument = self.get_conn_info();
        let context = self.context.clone();
        let ingress = PeerPacketIngress::Peer {
            peer_id: self.get_peer_id(),
            conn_id: self.conn_id,
            origin: self.origin,
        };
        let recv_peer_id = self.get_peer_id();
        let my_peer_id = self.my_peer_id;
        let control_network_name = conn_info_for_instrument.network_name.clone();

        let is_foreign_network =
            conn_info_for_instrument.network_name != self.context.network_identity().network_name;
        let recv_limiter = self
            .context
            .recv_limiter(&conn_info_for_instrument.network_name, is_foreign_network);

        // ---- STALL PROBE (temporary instrumentation) --------------------
        // Closes the one gap the 15~26 s tunnel-stall analysis could not close:
        //
        //     "our recv loop is parked"   vs   "the peer stopped sending"
        //
        // Both look identical from the outside (`rx_delta = 0`, tunnel ICMP all
        // black, physical ICMP fine). One of them is our bug, the other is not —
        // and the fix is completely different, so this must be measured, not
        // assumed. See docs/current/high-concurrency-tunnel-stall-2026-11.md §5.5.
        //
        // Cost: two relaxed atomics per packet, one 1 Hz timer. No await is
        // added to the hot path, so behaviour is unchanged.
        let loop_iters = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let loop_alive = Arc::new(AtomicBool::new(true));

        {
            let iters = loop_iters.clone();
            let alive = loop_alive.clone();
            self.tasks.spawn(async move {
                // Only report a stall when the stream was *bulk-busy* right
                // before it went silent. Two reasons:
                //  - an idle conn legitimately sits in `stream.next()` for a
                //    long time (keepalive backs off to 32 s), and
                //  - light traffic must never trip this, or the one message
                //    that matters gets ignored.
                // 1000 pkt/s ≈ 1.2 MB/s at MTU 1280: only sustained bulk load
                // qualifies, which is exactly the reproducing condition.
                const BUSY_PPS: u64 = 1000;
                let mut last_iters = 0u64;
                let mut last_busy_pps = 0u64;
                let mut stalled_s = 0u64;
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if !alive.load(Ordering::Relaxed) {
                        if stalled_s >= 2 {
                            tracing::warn!(stalled_s, "STALL PROBE: recv loop ended while parked");
                        }
                        return Ok(());
                    }
                    let now = iters.load(Ordering::Relaxed);
                    let pps = now.saturating_sub(last_iters);
                    if pps == 0 {
                        if last_busy_pps >= BUSY_PPS {
                            stalled_s += 1;
                            if stalled_s == 2 {
                                tracing::warn!(
                                    stalled_s,
                                    iters = now,
                                    last_busy_pps,
                                    "STALL PROBE: busy recv loop stopped iterating (parked?)"
                                );
                            } else if stalled_s <= 60 && stalled_s.is_multiple_of(5) {
                                tracing::warn!(
                                    stalled_s,
                                    iters = now,
                                    "STALL PROBE: recv loop still parked"
                                );
                            }
                        }
                    } else {
                        if stalled_s >= 2 {
                            tracing::warn!(
                                stalled_s,
                                iters = now,
                                "STALL PROBE: recv loop resumed"
                            );
                        }
                        stalled_s = 0;
                        last_busy_pps = pps;
                    }
                    last_iters = now;
                }
            });
        }

        self.tasks.spawn(
            async move {
                // `stall_probe` marks builds that carry the 2026-11 stall
                // instrumentation, so a capture can prove which binary ran
                // without checking file timestamps.
                tracing::info!(stall_probe = true, "start recving peer conn packet");
                let mut task_ret = Ok(());
                // STALL PROBE: `stream.next()` is the *only* await that
                // actually parks under load. In the 2026-11-09 captures the
                // loop stayed frozen for 25 s while neither the Pong sink nor
                // the packet publish ever exceeded 20 ms — and one 7 s stretch
                // had 46–55 MB/s arriving at the NIC with zero kernel drops
                // while `iters` did not move. Timing this await separates
                // "nothing arrived" from "arrived and was swallowed inside the
                // filter/decrypt path without ever being returned".
                const LONG_IDLE: Duration = Duration::from_millis(1000);
                while let Some(ret) = {
                    let next_started = std::time::Instant::now();
                    let next_item = stream.next().await;
                    let next_idle = next_started.elapsed();
                    if next_idle >= LONG_IDLE {
                        tracing::warn!(
                            idle_ms = next_idle.as_millis() as u64,
                            iters = loop_iters.load(Ordering::Relaxed),
                            "STALL PROBE: stream.next() returned after a long idle gap"
                        );
                    }
                    next_item
                } {
                    loop_iters.fetch_add(1, Ordering::Relaxed);
                    if ret.is_err() {
                        tracing::error!(error = ?ret, "peer conn recv error");
                        task_ret = Err(ret.err().unwrap());
                        break;
                    }

                    let mut zc_packet = ret.unwrap();
                    let buf_len = zc_packet.buf_len() as u64;
                    if let Some(payload_len) = data_packet_payload_len(&zc_packet)
                        && let Some(limiter) = recv_limiter.as_ref()
                        && !limiter.try_consume(payload_len)
                    {
                        continue;
                    }
                    let Some(peer_mgr_hdr) = zc_packet.mut_peer_manager_header() else {
                        tracing::error!(
                            "unexpected packet: {:?}, cannot decode peer manager hdr",
                            zc_packet
                        );
                        break;
                    };

                    if peer_mgr_hdr.packet_type == PacketType::Ping as u8 {
                        context.record_control_rx(&control_network_name, buf_len);
                        peer_mgr_hdr.packet_type = PacketType::Pong as u8;
                        // STALL PROBE: this is the second unbounded `await` on the
                        // recv path (the first is the data publish below). Timing
                        // it tells us which of the two parked the loop.
                        let send_start = std::time::Instant::now();
                        let sent = sink.send(zc_packet).await;
                        let blocked = send_start.elapsed();
                        if blocked >= std::time::Duration::from_millis(20) {
                            tracing::warn!(
                                blocked_ms = blocked.as_millis() as u64,
                                "STALL PROBE: pong reply blocked on a full tunnel sink"
                            );
                        }
                        if let Err(e) = sent {
                            tracing::error!(?e, "peer conn send req error");
                        } else {
                            context.record_control_tx(&control_network_name, buf_len);
                        }
                    } else if peer_mgr_hdr.packet_type == PacketType::Pong as u8 {
                        context.record_control_rx(&control_network_name, buf_len);
                        // `ctrl_resp_sender` is a **broadcast** whose only
                        // subscribers are the keepalive / fast-probe round
                        // currently in flight (they subscribe for the duration of
                        // `do_pingpong_once`). A Pong arriving with no subscriber
                        // is the *normal* case — the round that sent the Ping has
                        // already given up, typically because it timed out and
                        // this Pong came back late. tokio reports "no receiver"
                        // through `SendError`, so this used to be logged at ERROR
                        // with the whole `ZCPacket` dumped, which read like a
                        // socket write failure while nothing was ever written.
                        if ctrl_sender.receiver_count() == 0 {
                            tracing::trace!(
                                %control_network_name,
                                packet_len = buf_len,
                                "peer conn dropped late Pong: no probe waiting"
                            );
                        } else if let Err(_e) = ctrl_sender.send(zc_packet) {
                            // Lost the race with the last waiting probe.
                            tracing::trace!(
                                %control_network_name,
                                packet_len = buf_len,
                                "peer conn dropped late Pong: probe stopped waiting first"
                            );
                        }
                    } else if peer_mgr_hdr.packet_type == PacketType::Rehandshake as u8
                        && peer_mgr_hdr.from_peer_id.get() == recv_peer_id
                        && peer_mgr_hdr.to_peer_id.get() == my_peer_id
                    {
                        // The remote listener saw one of our packets on a session
                        // it has no state for (we hold a stale PeerConn after its
                        // restart / teardown race). Close this conn so the
                        // connector re-dials and handshakes from scratch.
                        // Header must address this exact conn: the hint is sent
                        // unencrypted before any session keys exist, so do not
                        // let a stray/mismatched header tear down a live conn.
                        tracing::info!(
                            peer_id = recv_peer_id,
                            %control_network_name,
                            "peer requested re-handshake; closing stale peer conn"
                        );
                        break;
                    } else if send_peer_packet_to_chan(&sender, zc_packet, ingress)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }

                tracing::info!("end recving peer conn packet");
                loop_alive.store(false, Ordering::Relaxed);

                drop(sink);
                close_event_notifier.notify_close();

                task_ret
            }
            .instrument(
                tracing::info_span!("peer conn recv loop", conn_info = ?conn_info_for_instrument),
            ),
        );
    }

    /// Start keepalive + fast probe.
    ///
    /// `close_gate` (P1.5): when consecutive ping failures reach the close
    /// threshold, the ordinary pinger only tears down if the gate returns true.
    /// Peer wires a gate that requires a verified unfused alternative under a
    /// peer-wide lock. Fast probe never closes and always gets `None`.
    pub fn start_pingpong(&mut self, close_gate: Option<super::peer_conn_ping::PingFailCloseGate>) {
        let mut pingpong = PeerConnPinger::new(
            self.my_peer_id,
            self.get_peer_id(),
            self.sink.clone(),
            self.ctrl_resp_sender.clone(),
            self.latency_stats.clone(),
            self.loss_rate_stats.clone(),
            self.throughput.clone(),
            self.context.clone(),
            self.get_conn_info().network_name,
            self.liveness.clone(),
            self.fast_probe_degraded.clone(),
            self.fast_probe_sustained.clone(),
            self.fast_probe_roundtrip_epoch.clone(),
            self.close_event_notifier.clone(),
            self.max_ping_interval(),
            self.ping_fail_close_count(),
            close_gate,
        );

        // Phase F: a second, much faster probe whose only output is the degraded
        // flag read by `loss_rate()`. Separate instance because `pingpong()` owns
        // its pinger; the two share only the Arcs (sink, stats, liveness).
        let mut fast_probe = PeerConnPinger::new(
            self.my_peer_id,
            self.get_peer_id(),
            self.sink.clone(),
            self.ctrl_resp_sender.clone(),
            self.latency_stats.clone(),
            self.loss_rate_stats.clone(),
            self.throughput.clone(),
            self.context.clone(),
            self.get_conn_info().network_name,
            self.liveness.clone(),
            self.fast_probe_degraded.clone(),
            self.fast_probe_sustained.clone(),
            self.fast_probe_roundtrip_epoch.clone(),
            self.close_event_notifier.clone(),
            self.max_ping_interval(),
            self.ping_fail_close_count(),
            None,
        );

        let close_event_notifier = self.close_event_notifier.clone();
        let conn_id = self.conn_id;

        self.tasks.spawn(
            async move {
                pingpong.pingpong().await;

                tracing::warn!(?pingpong, "pingpong task exit");

                close_event_notifier.notify_close();

                Ok(())
            }
            .instrument(tracing::info_span!("peer_conn_pingpong", ?conn_id)),
        );

        self.tasks.spawn(async move {
            fast_probe.fast_probe().await;
            Ok(())
        });
    }

    pub async fn send_msg(&self, msg: ZCPacket) -> Result<(), Error> {
        // Bounded egress wait (not unbounded `send`, not pure `try_send`):
        // - The fair queue (when enabled) enqueues into a per-flow lane first;
        //   the common empty-lane path never parks the caller.
        // - On a full lane/ring we wait briefly for the forwarder to drain —
        //   enough for in-process / lightly loaded tunnels to absorb TCP
        //   segments and UDP fragments, short enough that a stuck peer
        //   surfaces as `BufferFull` instead of HOL-blocking every other conn.
        // - BufferFull is counted at the router and must not tear the conn
        //   down; only Shutdown / hard errors do.
        const EGRESS_WAIT: Duration = Duration::from_millis(100);
        let Some(fq) = &self.egress_fq else {
            // Historical direct-sink path (`enable_egress_fair_queue = false`).
            return match timeout(EGRESS_WAIT, self.sink.send(msg)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => {
                    self.close_event_notifier.notify_close();
                    Err(error.into())
                }
                Err(_) => {
                    // Same accounting the fair queue does for its own refused
                    // push, so `Throughput::egress_drops` means the same thing
                    // in both configurations. Without this the fast probe's
                    // "drops > 0 ⇒ our egress is saturated, not the path"
                    // inference silently never fires on deployments that turned
                    // `enable_egress_fair_queue` off.
                    self.throughput.record_egress_drop();
                    Err(TunnelError::BufferFull.into())
                }
            };
        };
        match fq.push(msg, EGRESS_WAIT).await {
            Ok(()) => Ok(()),
            Err(TunnelError::Shutdown) => {
                self.close_event_notifier.notify_close();
                Err(TunnelError::Shutdown.into())
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn get_peer_id(&self) -> PeerId {
        self.info.as_ref().unwrap().my_peer_id
    }

    pub fn get_network_identity(&self) -> NetworkIdentity {
        let info = self.info.as_ref().unwrap();
        let mut ret = NetworkIdentity {
            network_name: info.network_name.clone(),
            network_secret: None,
            network_secret_digest: Some([0u8; 32]),
        };
        ret.network_secret_digest
            .as_mut()
            .unwrap()
            .copy_from_slice(&info.network_secret_digest);
        ret
    }

    fn network_secret_digest_is_empty(network: &NetworkIdentity) -> bool {
        network
            .secret_digest()
            .as_ref()
            .is_none_or(|digest| digest.iter().all(|byte| *byte == 0))
    }

    fn matches_local_secret_proof(&self) -> bool {
        let Some(secret_proof) = self
            .noise_handshake_result
            .as_ref()
            .and_then(|noise| noise.client_secret_proof.as_ref())
        else {
            return false;
        };

        self.context
            .secret_proof(&secret_proof.challenge)
            .is_some_and(|mac| mac.verify_slice(&secret_proof.proof).is_ok())
    }

    pub fn matches_local_network_secret(&self) -> bool {
        if self.matches_local_secret_proof() {
            return true;
        }

        let my_identity = self.context.network_identity();
        let peer_identity = self.get_network_identity();

        !Self::network_secret_digest_is_empty(&my_identity)
            && !Self::network_secret_digest_is_empty(&peer_identity)
            && my_identity.secret_digest() == peer_identity.secret_digest()
    }

    pub fn get_close_notifier(&self) -> Arc<PeerConnCloseNotify> {
        self.close_event_notifier.clone()
    }

    pub fn get_stats(&self) -> PeerConnStats {
        PeerConnStats {
            latency_us: self.latency_stats.get_latency_us(),
            jitter_us: self.latency_stats.get_jitter_us(),

            tx_bytes: self.throughput.tx_bytes(),
            rx_bytes: self.throughput.rx_bytes(),

            tx_packets: self.throughput.tx_packets(),
            rx_packets: self.throughput.rx_packets(),
        }
    }

    /// Ping-derived loss rate in \[0, 1\] (same scale as `PeerConnInfo.loss_rate`).
    ///
    /// The fast liveness probe (Phase F) reports 100% loss as soon as the link
    /// stops round-tripping, well before the keepalive would tear the conn down.
    /// That is what makes the degradation visible to OSPF in time to re-route —
    /// and it also means the status surface stops claiming "connected, 0% loss"
    /// for a conn that is silently black-holing traffic.
    ///
    /// **Transition-driven, not sample-driven.** The degradation flag has exactly
    /// one writer (the fast probe, gated by `FAST_PROBE_MISSES_TO_DEGRADE` /
    /// `FAST_PROBE_RECOVER_ROUNDS`), so this function returns the same value for
    /// as long as the verdict holds, and every consumer downstream re-derives on
    /// its own clock and acts only on a change: `score_conn` →
    /// `ospf_edge_cost_from_score` → `best_edge_cost`/`direct_peer_info` (with the
    /// publisher hysteresis) → `report_can_be_skipped` → the center's global map
    /// digest → `RouteCostCalculatorImpl::need_update` → SPF. No notification
    /// channel is needed between the two; what was needed was to stop the keepalive
    /// from writing this flag directly, which silently changed the sampled value
    /// between two unchanged verdicts and re-ran SPF for it.
    pub fn loss_rate(&self) -> f32 {
        if self.fast_probe_degraded.load(Ordering::Relaxed) {
            return 1.0;
        }
        (f64::from(self.loss_rate_stats.load(Ordering::Relaxed)) / 100.0) as f32
    }

    /// Whether this conn has been failing the fast liveness probe long enough
    /// that the **local** routing view may stop using it.
    ///
    /// This is deliberately a stricter bar than [`Self::loss_rate`] reporting
    /// 100%: raising a metric only makes the network *prefer* other paths, while
    /// re-pricing our own outgoing edge moves real traffic and — if it is the
    /// only path — can make a perfectly good peer look unreachable. See
    /// `FAST_PROBE_SUSTAINED_ROUNDS`.
    ///
    /// Still purely local: it never closes the conn, and it never changes what we
    /// advertise to other nodes (that stays on the reported-cost path, so a
    /// degraded-but-usable link is not deleted from anyone else's table).
    pub fn is_fast_probe_sustainedly_degraded(&self) -> bool {
        self.fast_probe_sustained.load(Ordering::Relaxed)
    }

    pub fn get_conn_info(&self) -> PeerConnInfo {
        let info = self.info.as_ref().unwrap();
        PeerConnInfo {
            conn_id: self.conn_id.to_string(),
            my_peer_id: self.my_peer_id,
            peer_id: self.get_peer_id(),
            features: info.features.clone(),
            tunnel: self.tunnel_info.clone(),
            stats: Some(self.get_stats()),
            loss_rate: self.loss_rate(),
            is_client: self.is_client.unwrap_or_default(),
            network_name: info.network_name.clone(),
            is_closed: self.close_event_notifier.is_closed(),
            noise_local_static_pubkey: self
                .noise_handshake_result
                .as_ref()
                .map(|x| x.local_static_pubkey.clone())
                .unwrap_or_default(),
            noise_remote_static_pubkey: self
                .noise_handshake_result
                .as_ref()
                .map(|x| x.remote_static_pubkey.clone())
                .unwrap_or_default(),
            secure_auth_level: self
                .noise_handshake_result
                .as_ref()
                .map(|x| x.secure_auth_level as i32)
                .unwrap_or_default(),
            peer_identity_type: self
                .noise_handshake_result
                .as_ref()
                .map(|x| x.peer_identity_type as i32)
                .unwrap_or(PeerIdentityType::Admin as i32),
            // Filled by Peer::list_peer_conns for status observability (P2.1 / P2.3).
            quality_score: 0.0,
            quality_fused: false,
            unverified_hole_punch: false,
            // Filled by Peer::list_peer_conns from the bond send set (Phase 2b).
            in_bond_set: false,
            bond_class: String::new(),
        }
    }

    pub fn get_peer_identity_type(&self) -> PeerIdentityType {
        self.noise_handshake_result
            .as_ref()
            .map(|x| x.peer_identity_type)
            .unwrap_or(PeerIdentityType::Admin)
    }

    pub fn set_peer_id(&mut self, peer_id: PeerId) {
        if self.info.is_some() {
            panic!("set_peer_id should only be called before handshake");
        }
        self.my_peer_id = peer_id;
        self.session_filter.set_my_peer_id(peer_id);
    }

    pub fn get_my_peer_id(&self) -> PeerId {
        self.my_peer_id
    }
}

impl Drop for PeerConn {
    fn drop(&mut self) {
        // if someone drop a conn manually, the notifier is not called.
        self.close_event_notifier.notify_close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peers::test_support::NoopPeerContext;
    use crate::tunnel::ring::create_ring_tunnel_pair;

    #[tokio::test]
    async fn tcp_hole_punch_ping_policy_is_admission_driven() {
        let (tunnel, _remote) = create_ring_tunnel_pair();
        let mut conn = PeerConn::new(
            1,
            Arc::new(NoopPeerContext::default()),
            tunnel,
            Arc::new(PeerSessionStore::new()),
        );

        assert_eq!(
            conn.max_ping_interval(),
            Duration::from_secs(crate::config::toml::DEFAULT_PING_INTERVAL_MAX_SEC as u64)
        );
        assert!(conn.is_hole_punched());

        // Direct / listener / UDP hole-punch keep the default schedule.
        conn.set_is_hole_punched(true);
        assert_eq!(
            conn.max_ping_interval(),
            Duration::from_secs(crate::config::toml::DEFAULT_PING_INTERVAL_MAX_SEC as u64)
        );

        // TCP hole-punch admission sets an explicit 1s cap without expanding
        // PeerConnectionOrigin on this branch.
        conn.set_is_hole_punched(true);
        conn.set_ping_max_interval(Some(Duration::from_secs(1)));
        assert!(conn.is_hole_punched());
        assert_eq!(conn.max_ping_interval(), Duration::from_secs(1));
    }

    /// Phase F: the fast probe's degraded flag is what makes a silently
    /// black-holing conn visible to OSPF (`loss_rate` -> `score_conn` fused ->
    /// edge cost bonus) and to the status surface, without closing the conn.
    #[tokio::test]
    async fn fast_probe_degraded_flag_drives_reported_loss() {
        let (tunnel, _remote) = create_ring_tunnel_pair();
        let conn = PeerConn::new(
            1,
            Arc::new(NoopPeerContext::default()),
            tunnel,
            Arc::new(PeerSessionStore::new()),
        );

        assert_eq!(conn.loss_rate(), 0.0);
        assert!(!conn.is_closed());

        conn.fast_probe_degraded.store(true, Ordering::Relaxed);
        assert_eq!(conn.loss_rate(), 1.0);
        // The conn stays live: degradation must not be treated as teardown, or
        // the flap tolerance of `ping_fail_close_count` would be lost.
        assert!(!conn.is_closed());

        conn.fast_probe_degraded.store(false, Ordering::Relaxed);
        assert_eq!(conn.loss_rate(), 0.0);
    }
}
