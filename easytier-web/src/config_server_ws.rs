//! Config-server WebSocket endpoint embedded in the API HTTP listener.
//!
//! One TCP listener then serves both the console (`/`, `/api/v1/*`) and the
//! node config channel (`GET /__et_ws/<token>` + `Upgrade: websocket`), so a
//! single public port (443 via nginx / Cloudflare) covers both.

use std::{
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};

use axum::{
    Router,
    extract::{
        ConnectInfo, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::BytesMut;
use easytier::tunnel::websocket::{resolve_ws_remote_url, ws_tunnel_info};
use easytier_core::{
    packet::{ZCPacket, ZCPacketType},
    socket::SocketListener,
    tunnel::{Tunnel, TunnelError, wrapper::TunnelWrapper},
};
use futures::{Sink, StreamExt};
use tokio::sync::mpsc;

/// Path prefix of the embedded config-server WebSocket endpoint.
pub const EMBEDDED_WS_PATH_PREFIX: &str = "/__et_ws";

/// Max upgraded sockets waiting for the accept loop to pick them up.
const EMBEDDED_WS_QUEUE: usize = 256;

/// Router state for [`router`].
#[derive(Clone)]
pub struct ConfigServerWsState {
    tx: mpsc::Sender<Box<dyn Tunnel>>,
    local_url: url::Url,
}

/// In-memory [`SocketListener`] feeding tunnels accepted by the HTTP server
/// into [`crate::client_manager::ClientManager`].
pub struct EmbeddedWsListener {
    local_url: url::Url,
    rx: mpsc::Receiver<Box<dyn Tunnel>>,
}

impl std::fmt::Debug for EmbeddedWsListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddedWsListener")
            .field("local_url", &self.local_url)
            .finish_non_exhaustive()
    }
}

impl EmbeddedWsListener {
    pub fn new(local_url: url::Url) -> (Self, ConfigServerWsState) {
        let (tx, rx) = mpsc::channel(EMBEDDED_WS_QUEUE);
        (
            Self {
                local_url: local_url.clone(),
                rx,
            },
            ConfigServerWsState { tx, local_url },
        )
    }
}

#[async_trait::async_trait]
impl SocketListener for EmbeddedWsListener {
    type Accepted = Box<dyn Tunnel>;

    async fn listen(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
        match self.rx.recv().await {
            Some(tunnel) => Ok(tunnel),
            // The HTTP server (sender owner) is gone. Park instead of returning
            // an error, which would make `accept_with_rebind` spin forever.
            None => std::future::pending().await,
        }
    }

    fn local_url(&self) -> url::Url {
        self.local_url.clone()
    }
}

/// Build the `/__et_ws/*` router.
///
/// Mount it after the session/auth layers: nodes authenticate with their
/// config token inside the tunnel handshake, not with a browser session.
pub fn router(state: ConfigServerWsState) -> Router {
    Router::new()
        .route(
            &format!("{EMBEDDED_WS_PATH_PREFIX}/{{*path}}"),
            get(handle_upgrade),
        )
        .with_state(state)
}

async fn handle_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<ConfigServerWsState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let remote_url = match resolve_ws_remote_url("ws", peer_addr, |name| {
        headers.get(name).and_then(|value| value.to_str().ok())
    }) {
        Ok(url) => url,
        Err(error) => {
            tracing::warn!(%peer_addr, %error, "rejecting config-server websocket: bad forwarded address");
            return (StatusCode::BAD_REQUEST, "bad forwarded address").into_response();
        }
    };

    // Reserve a queue slot *before* the HTTP Upgrade so a saturated bridge
    // rejects with 503 instead of holding unbounded upgraded sockets.
    let permit = match state.tx.clone().try_reserve_owned() {
        Ok(permit) => permit,
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::warn!(
                %peer_addr,
                capacity = EMBEDDED_WS_QUEUE,
                "rejecting config-server websocket: accept queue full"
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "config-server websocket queue full",
            )
                .into_response();
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            tracing::warn!(%peer_addr, "rejecting config-server websocket: bridge closed");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "config-server websocket bridge closed",
            )
                .into_response();
        }
    };

    let local_url = state.local_url.clone();
    ws.on_upgrade(move |socket| async move {
        let tunnel = build_tunnel(socket, &local_url, remote_url);
        permit.send(tunnel);
    })
}

/// Interval between keepalive pings on an idle config-server WebSocket.
///
/// Middleboxes (CLB / NAT / reverse proxies) drop WebSocket connections that
/// stay silent for too long. Sending a Ping well inside that window keeps the
/// connection demonstrably alive. The peer stack auto-answers Ping with Pong;
/// control frames may still surface on the reader and are filtered in
/// [`map_ws_message`].
const WS_KEEPALIVE_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(25);

fn build_tunnel(socket: WebSocket, local_url: &url::Url, remote_url: url::Url) -> Box<dyn Tunnel> {
    let (write, read) = socket.split();
    let info = ws_tunnel_info(local_url, remote_url);
    Box::new(TunnelWrapper::new(
        read.filter_map(map_ws_message),
        WsPacketSink::with_keepalive(write, WS_KEEPALIVE_PING_INTERVAL),
        Some(info),
    ))
}

fn ws_error(error: impl std::fmt::Display) -> TunnelError {
    TunnelError::ProtocolError(format!("websocket error: {error}"))
}

fn is_expected_ws_disconnect(text: &str) -> bool {
    text.contains("ResetWithoutClosingHandshake")
        || text.contains("Connection reset without closing handshake")
        || text.contains("Trying to work with closed connection")
}

async fn map_ws_message(
    message: Result<Message, axum::Error>,
) -> Option<Result<ZCPacket, TunnelError>> {
    let message = match message {
        Ok(message) => message,
        Err(error) => {
            // Clients often probe cleartext then TLS, or NAT/middleboxes reset
            // without a close frame — expected churn, not a server defect.
            let text = error.to_string();
            if is_expected_ws_disconnect(&text) {
                tracing::debug!(?error, "recv from websocket closed by remote");
            } else {
                tracing::error!(?error, "recv from websocket error");
            }
            return Some(Err(ws_error(error)));
        }
    };
    match message {
        Message::Binary(bytes) => Some(Ok(ZCPacket::new_from_buf(
            BytesMut::from(bytes.as_ref()),
            ZCPacketType::DummyTunnel,
        ))),
        Message::Close(_) => {
            tracing::warn!("recv close message from websocket");
            None
        }
        // Ping/Pong are answered by the WebSocket stack; skip if surfaced.
        Message::Ping(_) | Message::Pong(_) => None,
        Message::Text(_) => {
            let message = format!("{message:?}");
            tracing::error!(?message, "Invalid packet");
            Some(Err(TunnelError::InvalidPacket(message)))
        }
    }
}

struct WsPacketSink<S> {
    inner: S,
    /// Fires when the next keepalive ping is due. `None` keeps the sink
    /// unit-testable without a tokio timer.
    keepalive: Option<Pin<Box<tokio::time::Sleep>>>,
    keepalive_interval: std::time::Duration,
    /// `start_send(Ping)` succeeded but the subsequent `poll_flush` is still
    /// pending. Prevents queueing a second Ping while the Sleep stays Ready.
    ping_inflight: bool,
}

impl<S> WsPacketSink<S> {
    fn with_keepalive(inner: S, interval: std::time::Duration) -> Self {
        Self {
            inner,
            keepalive: Some(Box::pin(tokio::time::sleep(interval))),
            keepalive_interval: interval,
            ping_inflight: false,
        }
    }

    fn reset_keepalive(&mut self) {
        if let Some(sleep) = self.keepalive.as_mut() {
            tokio::time::Sleep::reset(
                sleep.as_mut(),
                tokio::time::Instant::now() + self.keepalive_interval,
            );
        }
    }

    /// Flush queued frames, and when the keepalive deadline has passed queue
    /// and flush a Ping frame. Returns `Ready` once everything is flushed.
    ///
    /// On `Pending` the keepalive timer is left Ready so the next flush
    /// retries; the timer is only reset after a Ping has been fully flushed.
    fn poll_flush_inner<E>(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), TunnelError>>
    where
        S: Sink<Message, Error = E> + Unpin,
        E: std::fmt::Display,
    {
        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(error)) => return Poll::Ready(Err(ws_error(error))),
            Poll::Pending => return Poll::Pending,
        }

        if self.ping_inflight {
            self.ping_inflight = false;
            self.reset_keepalive();
            return Poll::Ready(Ok(()));
        }

        let keepalive_due = self
            .keepalive
            .as_mut()
            .is_some_and(|sleep| sleep.as_mut().poll(cx).is_ready());
        if !keepalive_due {
            return Poll::Ready(Ok(()));
        }

        match Pin::new(&mut self.inner).poll_ready(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(error)) => return Poll::Ready(Err(ws_error(error))),
            Poll::Pending => return Poll::Pending,
        }

        if let Err(error) = Pin::new(&mut self.inner)
            .start_send(Message::Ping(bytes::Bytes::from_static(b"keepalive")))
        {
            return Poll::Ready(Err(ws_error(error)));
        }
        self.ping_inflight = true;

        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                self.ping_inflight = false;
                self.reset_keepalive();
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => {
                self.ping_inflight = false;
                Poll::Ready(Err(ws_error(error)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S, E> Sink<ZCPacket> for WsPacketSink<S>
where
    S: Sink<Message, Error = E> + Unpin,
    E: std::fmt::Display,
{
    type Error = TunnelError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_ready(cx)
            .map(|result| result.map_err(ws_error))
    }

    fn start_send(mut self: Pin<&mut Self>, packet: ZCPacket) -> Result<(), Self::Error> {
        Pin::new(&mut self.inner)
            .start_send(Message::Binary(packet.tunnel_payload_bytes().freeze()))
            .map_err(ws_error)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_flush_inner::<E>(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_close(cx)
            .map(|result| result.map_err(ws_error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FeatureFlags,
        client_manager::{ClientManager, HeartbeatPolicy},
        db::Db,
        webhook::WebhookConfig,
    };

    #[test]
    fn expected_ws_disconnect_matches_reset_without_handshake() {
        assert!(is_expected_ws_disconnect(
            "Protocol(ResetWithoutClosingHandshake)"
        ));
        assert!(is_expected_ws_disconnect(
            "Trying to work with closed connection"
        ));
        assert!(!is_expected_ws_disconnect("InvalidOpcode(0x7)"));
    }
    use easytier::{
        common::MachineIdOptions, instance::factory::native_instance_manager,
        web_client::run_web_client,
    };
    use std::{sync::Arc, time::Duration};

    /// Records every frame the sink hands to the underlying WebSocket sink.
    struct RecordingWebSocketSink {
        sent: Vec<Message>,
        /// When true, the first `poll_flush` after a `start_send` returns
        /// `Pending` once (simulates backpressure on the wire).
        defer_flush_once: bool,
        has_unflushed: bool,
    }

    impl RecordingWebSocketSink {
        fn new() -> Self {
            Self {
                sent: Vec::new(),
                defer_flush_once: false,
                has_unflushed: false,
            }
        }
    }

    impl Sink<Message> for RecordingWebSocketSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.sent.push(item);
            self.has_unflushed = true;
            Ok(())
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self.has_unflushed && self.defer_flush_once {
                self.defer_flush_once = false;
                return Poll::Pending;
            }
            self.has_unflushed = false;
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn config_ws_sink_sends_keepalive_ping_only_when_due() {
        let mut sink =
            WsPacketSink::with_keepalive(RecordingWebSocketSink::new(), Duration::from_millis(10));

        futures::future::poll_fn(|cx| Pin::new(&mut sink).poll_flush(cx))
            .await
            .expect("flush before deadline");
        assert!(sink.inner.sent.is_empty(), "no ping before the deadline");

        tokio::time::sleep(Duration::from_millis(30)).await;
        futures::future::poll_fn(|cx| Pin::new(&mut sink).poll_flush(cx))
            .await
            .expect("flush after deadline");
        assert_eq!(sink.inner.sent.len(), 1);
        assert!(matches!(sink.inner.sent[0], Message::Ping(_)));

        futures::future::poll_fn(|cx| Pin::new(&mut sink).poll_flush(cx))
            .await
            .expect("flush right after ping");
        assert_eq!(sink.inner.sent.len(), 1);
    }

    #[tokio::test]
    async fn config_ws_sink_pending_flush_does_not_duplicate_ping() {
        let mut sink = WsPacketSink::with_keepalive(
            RecordingWebSocketSink {
                sent: Vec::new(),
                defer_flush_once: true,
                has_unflushed: false,
            },
            Duration::from_millis(10),
        );

        tokio::time::sleep(Duration::from_millis(30)).await;

        {
            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);
            assert!(
                Pin::new(&mut sink).poll_flush(&mut cx).is_pending(),
                "first flush after due ping must be Pending"
            );
        }
        assert_eq!(sink.inner.sent.len(), 1, "exactly one Ping queued");
        assert!(sink.ping_inflight);

        futures::future::poll_fn(|cx| Pin::new(&mut sink).poll_flush(cx))
            .await
            .expect("flush completes after Pending");
        assert_eq!(sink.inner.sent.len(), 1, "no duplicate Ping");
        assert!(!sink.ping_inflight);
    }

    #[tokio::test]
    async fn map_ws_message_ignores_ping_and_pong() {
        assert!(
            map_ws_message(Ok(Message::Ping(bytes::Bytes::from_static(b"k"))))
                .await
                .is_none()
        );
        assert!(
            map_ws_message(Ok(Message::Pong(bytes::Bytes::from_static(b"k"))))
                .await
                .is_none()
        );
    }

    async fn wait_for_session(mgr: &ClientManager) -> url::Url {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(entry) = mgr.client_sessions.iter().next() {
                    return entry.key().clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("ws client did not create a config-server session")
    }

    #[tokio::test]
    async fn embedded_ws_rejects_upgrade_when_queue_full() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let local_url: url::Url = format!("ws://{addr}").parse().unwrap();
        let (_ws_listener, state) = EmbeddedWsListener::new(local_url);

        // Hold every queue slot so the next upgrade must be rejected before
        // the HTTP Upgrade response is sent.
        let mut permits = Vec::with_capacity(EMBEDDED_WS_QUEUE);
        for _ in 0..EMBEDDED_WS_QUEUE {
            permits.push(state.tx.clone().try_reserve_owned().unwrap());
        }
        assert!(
            state.tx.clone().try_reserve_owned().is_err(),
            "queue should be saturated"
        );

        let app = router(state);
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let resp = reqwest::Client::new()
            .get(format!("http://{addr}{EMBEDDED_WS_PATH_PREFIX}/test-token"))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(permits);
        server.abort();
    }

    #[tokio::test]
    async fn embedded_ws_serves_config_server_tunnel() {
        let db = Db::memory_db().await;
        db.auto_create_user("test-token").await.unwrap();
        let mut mgr = ClientManager::new(
            db,
            None,
            HeartbeatPolicy::default(),
            Arc::new(FeatureFlags::default()),
            Arc::new(WebhookConfig::new(None, None, None, None, None)),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let local_url: url::Url = format!("ws://{addr}").parse().unwrap();
        let (ws_listener, state) = EmbeddedWsListener::new(local_url);
        mgr.add_listener(ws_listener).await.unwrap();
        assert!(mgr.is_running());
        assert_eq!(
            mgr.config_server_listening_schemes(),
            vec!["ws".to_string()]
        );
        let mgr = Arc::new(mgr);

        let app = router(state);
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // Plain HTTP GET on the tunnel path must not require a browser session.
        let resp = reqwest::get(format!("http://{addr}{EMBEDDED_WS_PATH_PREFIX}/test-token"))
            .await
            .unwrap();
        assert!(resp.status().is_client_error());
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);

        let manager = Arc::new(native_instance_manager());
        let machine_id = uuid::Uuid::new_v4();
        let _client = run_web_client(
            &format!("ws://{addr}{EMBEDDED_WS_PATH_PREFIX}/test-token"),
            MachineIdOptions {
                explicit_machine_id: Some(machine_id.to_string()),
                state_dir: None,
            },
            Some("embedded-ws-core".to_string()),
            false,
            manager,
            None,
        )
        .await
        .unwrap();

        let client_url = wait_for_session(&mgr).await;
        assert_eq!(client_url.scheme(), "ws");
        assert_eq!(client_url.host_str(), Some("127.0.0.1"));
        server.abort();
    }
}
