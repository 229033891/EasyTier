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

fn build_tunnel(socket: WebSocket, local_url: &url::Url, remote_url: url::Url) -> Box<dyn Tunnel> {
    let (write, read) = socket.split();
    let info = ws_tunnel_info(local_url, remote_url);
    Box::new(TunnelWrapper::new(
        read.filter_map(map_ws_message),
        WsPacketSink::new(write),
        Some(info),
    ))
}

fn ws_error(error: impl std::fmt::Display) -> TunnelError {
    TunnelError::ProtocolError(format!("websocket error: {error}"))
}

async fn map_ws_message(
    message: Result<Message, axum::Error>,
) -> Option<Result<ZCPacket, TunnelError>> {
    let message = match message {
        Ok(message) => message,
        Err(error) => {
            tracing::error!(?error, "recv from websocket error");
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
}

impl<S> WsPacketSink<S> {
    fn new(inner: S) -> Self {
        Self { inner }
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

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_flush(cx)
            .map(|result| result.map_err(ws_error))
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
    use easytier::{
        common::MachineIdOptions, instance::factory::native_instance_manager,
        web_client::run_web_client,
    };
    use std::{sync::Arc, time::Duration};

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
