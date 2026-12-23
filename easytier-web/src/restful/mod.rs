mod admin_config_tokens;
mod admin_diagnostics;
mod admin_users;
mod auth;
pub(crate) mod captcha;
mod flow_history;
mod network;
pub(crate) mod oidc;
mod peer_history;
mod rpc;
mod users;

use std::{net::SocketAddr, sync::Arc};

use axum::extract::Path;
use axum::http::{Request, StatusCode, header};
use axum::middleware::{self as axum_mw, Next};
use axum::response::Response;
use axum::routing::{delete, post, put};
use axum::{Extension, Json, Router, extract::State, routing::get};
use axum_login::tower_sessions::{ExpiredDeletion, SessionManagerLayer};
use axum_login::{AuthManagerLayerBuilder, AuthUser, login_required};
use axum_messages::MessagesManagerLayer;
use easytier::common::config::{ConfigLoader, NetworkConfig, NetworkConfigExt, TomlConfigLoader};
use easytier::proto::rpc_types;
use network::NetworkApi;
use sea_orm::DbErr;
use tokio::net::TcpListener;
use tokio_util::task::AbortOnDropHandle;
use tower_sessions::Expiry;
use tower_sessions::cookie::time::Duration;
use tower_sessions::cookie::{Key, SameSite};
use tower_sessions_sqlx_store::SqliteStore;
use users::{AuthSession, Backend};

use crate::FeatureFlags;
use crate::client_manager::ClientManager;
use crate::client_manager::storage::StorageToken;
use crate::db::{Db, UserIdInDb};
use crate::webhook::SharedWebhookConfig;

pub struct RestfulServer {
    bind_addr: SocketAddr,
    client_mgr: Arc<ClientManager>,
    feature_flags: Arc<FeatureFlags>,
    webhook_config: SharedWebhookConfig,
    db: Db,
    oidc_config: oidc::OidcConfig,
    diagnostics: Arc<admin_diagnostics::DiagnosticsState>,
    web_router: Option<Router>,
    config_server_ws: Option<crate::config_server_ws::ConfigServerWsState>,
}

pub use admin_diagnostics::{DiagnosticsState, RuntimeIntentSnapshot};

type AppStateInner = Arc<ClientManager>;
type AppState = State<AppStateInner>;

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct ListSessionJsonResp(Vec<StorageToken>);

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct GetSummaryJsonResp {
    device_count: u32,
    network_count: u32,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct DeviceArchiveItem {
    device_id: String,
    hostname: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    local_edit_locked: bool,
    last_easytier_version: String,
    last_client_url: String,
    last_seen_at: i64,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct ListDevicesJsonResp {
    devices: Vec<DeviceArchiveItem>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct UpdateDeviceDisplayNameJsonReq {
    display_name: String,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct UpdateDeviceLocalEditLockJsonReq {
    local_edit_locked: bool,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct MergeDevicesJsonReq {
    source_device_id: uuid::Uuid,
    target_device_id: uuid::Uuid,
}

/// Normalize a console display alias: strip control chars, trim, cap at 32.
fn normalize_device_display_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(32)
        .collect()
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct GenerateConfigRequest {
    config: NetworkConfig,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct GenerateConfigResponse {
    error: Option<String>,
    toml_config: Option<String>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct ParseConfigRequest {
    toml_config: String,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct ParseConfigResponse {
    error: Option<String>,
    config: Option<NetworkConfig>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct Error {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_config_revision: Option<String>,
}
type RpcError = rpc_types::error::Error;
type HttpHandleError = (StatusCode, Json<Error>);

pub fn other_error<T: ToString>(error_message: T) -> Error {
    Error {
        message: error_message.to_string(),
        code: None,
        current_config_revision: None,
    }
}

pub fn other_error_with_code<M: ToString, C: Into<String>>(error_message: M, code: C) -> Error {
    Error {
        message: error_message.to_string(),
        code: Some(code.into()),
        current_config_revision: None,
    }
}

/// Prefer Display for client responses; keep Debug only in server logs.
pub fn convert_db_error(e: DbErr) -> HttpHandleError {
    tracing::error!(error = %e, "database error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        other_error_with_code("Database operation failed", "db_error").into(),
    )
}

pub fn convert_rpc_error(e: RpcError) -> HttpHandleError {
    let (status_code, code) = match &e {
        RpcError::ExecutionError(_) => (StatusCode::BAD_REQUEST, Some("rpc_execution")),
        RpcError::Timeout(_) => (StatusCode::GATEWAY_TIMEOUT, Some("rpc_timeout")),
        RpcError::TunnelError(_) => (StatusCode::BAD_GATEWAY, Some("rpc_tunnel")),
        RpcError::Shutdown => (StatusCode::BAD_GATEWAY, Some("rpc_shutdown")),
        _ => (StatusCode::BAD_GATEWAY, Some("rpc_error")),
    };
    (
        status_code,
        Json(Error {
            message: e.to_string(),
            code: code.map(str::to_string),
            current_config_revision: None,
        }),
    )
}

impl RestfulServer {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        bind_addr: SocketAddr,
        client_mgr: Arc<ClientManager>,
        db: Db,
        web_router: Option<Router>,
        feature_flags: Arc<FeatureFlags>,
        oidc_config: oidc::OidcConfig,
        webhook_config: SharedWebhookConfig,
        diagnostics: Arc<admin_diagnostics::DiagnosticsState>,
        config_server_ws: Option<crate::config_server_ws::ConfigServerWsState>,
    ) -> anyhow::Result<Self> {
        assert!(client_mgr.is_running());

        Ok(RestfulServer {
            bind_addr,
            client_mgr,
            feature_flags,
            webhook_config,
            db,
            oidc_config,
            diagnostics,
            web_router,
            config_server_ws,
        })
    }

    async fn handle_list_all_sessions(
        auth_session: AuthSession,
        State(client_mgr): AppState,
    ) -> Result<Json<ListSessionJsonResp>, HttpHandleError> {
        let Some(user) = auth_session.user else {
            return Err((StatusCode::UNAUTHORIZED, other_error("No such user").into()));
        };
        let ret = client_mgr.list_sessions_by_user_id(user.id()).await;
        Ok(ListSessionJsonResp(ret).into())
    }

    async fn handle_get_summary(
        auth_session: AuthSession,
        State(client_mgr): AppState,
    ) -> Result<Json<GetSummaryJsonResp>, HttpHandleError> {
        let Some(user) = auth_session.user else {
            return Err((StatusCode::UNAUTHORIZED, other_error("No such user").into()));
        };

        let machines = client_mgr.list_machine_by_user_id(user.id()).await;
        let mut network_count = 0u32;
        for client_url in machines.iter() {
            if let Some(session) = client_mgr.get_heartbeat_requests(client_url).await {
                network_count += session.running_network_instances.len() as u32;
            }
        }

        Ok(GetSummaryJsonResp {
            device_count: machines.len() as u32,
            network_count,
        }
        .into())
    }

    async fn handle_list_devices(
        auth_session: AuthSession,
        Extension(db): Extension<Db>,
    ) -> Result<Json<ListDevicesJsonResp>, HttpHandleError> {
        let Some(user) = auth_session.user else {
            return Err((StatusCode::UNAUTHORIZED, other_error("No such user").into()));
        };

        let devices = db
            .list_user_devices(user.id())
            .await
            .map_err(convert_db_error)?;

        Ok(Json(ListDevicesJsonResp {
            devices: devices
                .into_iter()
                .map(|d| DeviceArchiveItem {
                    device_id: d.device_id,
                    hostname: d.hostname,
                    display_name: d.display_name,
                    local_edit_locked: d.local_edit_locked,
                    last_easytier_version: d.last_easytier_version,
                    last_client_url: d.last_client_url,
                    last_seen_at: d.last_seen_at,
                })
                .collect(),
        }))
    }

    async fn handle_update_device_display_name(
        auth_session: AuthSession,
        Extension(db): Extension<Db>,
        Path(device_id): Path<uuid::Uuid>,
        Json(payload): Json<UpdateDeviceDisplayNameJsonReq>,
    ) -> Result<(), HttpHandleError> {
        let Some(user) = auth_session.user else {
            return Err((StatusCode::UNAUTHORIZED, other_error("No such user").into()));
        };

        let display_name = normalize_device_display_name(&payload.display_name);
        db.set_device_display_name(user.id(), device_id, &display_name)
            .await
            .map_err(convert_db_error)?;
        Ok(())
    }

    /// Toggle the machine-level client-edit lock. When locked, the console
    /// rejects client-side edits/pushes of web-owned configs for this device.
    async fn handle_update_device_local_edit_lock(
        auth_session: AuthSession,
        State(client_mgr): AppState,
        Extension(db): Extension<Db>,
        Path(device_id): Path<uuid::Uuid>,
        Json(payload): Json<UpdateDeviceLocalEditLockJsonReq>,
    ) -> Result<(), HttpHandleError> {
        let Some(user) = auth_session.user else {
            return Err((StatusCode::UNAUTHORIZED, other_error("No such user").into()));
        };

        // `set_device_local_edit_locked` creates a stub archive row when the
        // device was never upserted (rename uses the same pattern). A stub is
        // correct for a device that is *online* but has not archived its first
        // heartbeat yet — the next heartbeat fills hostname/version. For an
        // unknown id it would instead surface as a hostname-less ghost device
        // in the offline list, so only accept those two cases.
        let known_row = db
            .get_device_local_edit_locked(user.id(), device_id)
            .await
            .map_err(convert_db_error)?
            .is_some();
        let live_session = client_mgr
            .get_session_by_machine_id(user.id(), &device_id)
            .is_some();
        if !known_row && !live_session {
            return Err((
                StatusCode::NOT_FOUND,
                other_error_with_code("Device not found", "not_found").into(),
            ));
        }

        db.set_device_local_edit_locked(user.id(), device_id, payload.local_edit_locked)
            .await
            .map_err(convert_db_error)?;
        Ok(())
    }

    async fn handle_delete_device(
        auth_session: AuthSession,
        State(client_mgr): AppState,
        Extension(db): Extension<Db>,
        Path(device_id): Path<uuid::Uuid>,
    ) -> Result<(), HttpHandleError> {
        let Some(user) = auth_session.user else {
            return Err((StatusCode::UNAUTHORIZED, other_error("No such user").into()));
        };

        if client_mgr
            .get_session_by_machine_id(user.id(), &device_id)
            .is_some()
        {
            return Err((
                StatusCode::CONFLICT,
                other_error("Cannot retire an online device; disconnect it first").into(),
            ));
        }

        let deleted = db
            .delete_device(user.id(), device_id)
            .await
            .map_err(convert_db_error)?;
        if !deleted {
            return Err((
                StatusCode::NOT_FOUND,
                other_error("Device not found").into(),
            ));
        }
        Ok(())
    }

    async fn handle_merge_devices(
        auth_session: AuthSession,
        State(client_mgr): AppState,
        Extension(db): Extension<Db>,
        Json(payload): Json<MergeDevicesJsonReq>,
    ) -> Result<(), HttpHandleError> {
        let Some(user) = auth_session.user else {
            return Err((StatusCode::UNAUTHORIZED, other_error("No such user").into()));
        };

        if payload.source_device_id == payload.target_device_id {
            return Err((
                StatusCode::BAD_REQUEST,
                other_error("source and target device must be different").into(),
            ));
        }

        if client_mgr
            .get_session_by_machine_id(user.id(), &payload.source_device_id)
            .is_some()
        {
            return Err((
                StatusCode::CONFLICT,
                other_error("Cannot merge away an online device; disconnect the source first")
                    .into(),
            ));
        }

        match db
            .merge_devices(
                user.id(),
                payload.source_device_id,
                payload.target_device_id,
            )
            .await
        {
            Ok(()) => {
                // Target may be online: force managed-config re-sync after ownership change.
                client_mgr
                    .invalidate_applied_config_revision(user.id(), payload.target_device_id)
                    .await;
                Ok(())
            }
            Err(DbErr::Custom(msg)) if msg == "source device not found" => {
                Err((StatusCode::NOT_FOUND, other_error(msg).into()))
            }
            Err(DbErr::Custom(msg)) if msg.contains("must be different") => {
                Err((StatusCode::BAD_REQUEST, other_error(msg).into()))
            }
            Err(e) => Err(convert_db_error(e)),
        }
    }

    async fn handle_generate_config(
        Json(req): Json<GenerateConfigRequest>,
    ) -> Result<Json<GenerateConfigResponse>, HttpHandleError> {
        let config = req.config.gen_config_validated_for_run();
        match config {
            Ok(c) => Ok(GenerateConfigResponse {
                error: None,
                toml_config: Some(c.dump()),
            }
            .into()),
            Err(e) => Ok(GenerateConfigResponse {
                error: Some(format!("{e:#}")),
                toml_config: None,
            }
            .into()),
        }
    }

    async fn handle_parse_config(
        Json(req): Json<ParseConfigRequest>,
    ) -> Result<Json<ParseConfigResponse>, HttpHandleError> {
        let config = TomlConfigLoader::new_from_str(&req.toml_config)
            .and_then(|config| NetworkConfig::new_from_config(&config));
        match config {
            Ok(c) => Ok(ParseConfigResponse {
                error: None,
                config: Some(c),
            }
            .into()),
            Err(e) => Ok(ParseConfigResponse {
                error: Some(format!("{e:#}")),
                config: None,
            }
            .into()),
        }
    }

    #[allow(unused_mut)]
    pub async fn start(
        mut self,
    ) -> Result<
        (
            AbortOnDropHandle<()>,
            AbortOnDropHandle<tower_sessions::session_store::Result<()>>,
        ),
        anyhow::Error,
    > {
        let listener = TcpListener::bind(self.bind_addr).await?;

        // Session layer.
        //
        // This uses `tower-sessions` to establish a layer that will provide the session
        // as a request extension.
        let session_store = SqliteStore::new(self.db.inner());
        session_store.migrate().await?;

        let delete_task = AbortOnDropHandle::new(tokio::task::spawn(
            session_store
                .clone()
                .continuously_delete_expired(tokio::time::Duration::from_secs(60)),
        ));

        // Persist session signing key next to the DB so restarts don't invalidate cookies.
        let key = load_or_create_session_key(self.db.db_path());
        let cookie_secure = session_cookie_secure_from_env();

        let session_layer = SessionManagerLayer::new(session_store)
            .with_secure(cookie_secure)
            .with_same_site(SameSite::Lax)
            .with_expiry(Expiry::OnInactivity(Duration::days(1)))
            .with_signed(key);

        // Auth service.
        //
        // This combines the session layer with our backend to establish the auth
        // service which will provide the auth session as a request extension.
        let backend = Backend::new(self.db.clone());
        let auth_layer = AuthManagerLayerBuilder::new(backend, session_layer).build();
        let compression_layer = tower_http::compression::CompressionLayer::new()
            .br(true)
            .deflate(true)
            .gzip(true)
            .zstd(true)
            .quality(tower_http::compression::CompressionLevel::Default);

        // Token-authenticated management routes that bypass session auth.
        let internal_app = if self.webhook_config.has_internal_auth() {
            let internal_token = self.webhook_config.internal_auth_token.clone().unwrap();
            let internal_routes = Router::new()
                .route(
                    "/api/internal/sessions",
                    get(Self::handle_list_all_sessions_internal),
                )
                .route(
                    "/api/internal/users/{user-id}/sessions/{machine-id}",
                    delete(Self::handle_disconnect_session_internal),
                )
                .merge(NetworkApi::build_route_internal())
                .merge(rpc::router_internal())
                .with_state(self.client_mgr.clone())
                .layer(axum_mw::from_fn(move |req, next| {
                    let token = internal_token.clone();
                    internal_auth_middleware(token, req, next)
                }));
            Some(internal_routes)
        } else {
            None
        };

        let mut app = Router::new()
            .route("/api/v1/summary", get(Self::handle_get_summary))
            .route("/api/v1/sessions", get(Self::handle_list_all_sessions))
            .route("/api/v1/devices", get(Self::handle_list_devices))
            .route("/api/v1/devices/merge", post(Self::handle_merge_devices))
            .route(
                "/api/v1/devices/{device-id}",
                put(Self::handle_update_device_display_name).delete(Self::handle_delete_device),
            )
            .route(
                "/api/v1/devices/{device-id}/local-edit-lock",
                put(Self::handle_update_device_local_edit_lock),
            )
            .merge(NetworkApi::build_route())
            .merge(peer_history::PeerHistoryApi::build_route())
            .merge(flow_history::FlowHistoryApi::build_route())
            .merge(rpc::router())
            .route_layer(login_required!(Backend))
            .merge(auth::router())
            .merge(admin_users::router())
            .merge(admin_config_tokens::router())
            .merge(admin_diagnostics::router())
            .merge(oidc::router())
            .with_state(self.client_mgr.clone())
            .route(
                "/api/v1/generate-config",
                post(Self::handle_generate_config),
            )
            .route("/api/v1/parse-config", post(Self::handle_parse_config))
            .layer(Extension(self.diagnostics.clone()))
            .layer(Extension(self.oidc_config.clone()))
            .layer(Extension(self.db.clone()))
            .layer(MessagesManagerLayer)
            .layer(auth_layer)
            .layer(tower_http::cors::CorsLayer::very_permissive())
            .layer(compression_layer);

        if let Some(internal_routes) = internal_app {
            app = app.merge(internal_routes);
        }

        // Node config channel on the same listener. Merged after the auth/session
        // layers so it authenticates with the config token in the tunnel
        // handshake rather than a browser session cookie.
        if let Some(ws_state) = self.config_server_ws.take() {
            app = app.merge(crate::config_server_ws::router(ws_state));
        }

        #[cfg(feature = "embed")]
        let app = if let Some(web_router) = self.web_router.take() {
            app.merge(web_router)
        } else {
            app
        };

        let serve_task = AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        }));

        Ok((serve_task, delete_task))
    }

    /// Session listing endpoint for token-authenticated management clients.
    async fn handle_list_all_sessions_internal(
        State(client_mgr): AppState,
    ) -> Result<Json<ListSessionJsonResp>, HttpHandleError> {
        let ret = client_mgr.list_all_sessions().await;
        Ok(ListSessionJsonResp(ret).into())
    }

    async fn handle_disconnect_session_internal(
        Path((user_id, machine_id)): Path<(UserIdInDb, uuid::Uuid)>,
        State(client_mgr): AppState,
    ) -> Result<StatusCode, HttpHandleError> {
        if client_mgr
            .disconnect_session_by_machine_id(user_id, &machine_id)
            .await
        {
            Ok(StatusCode::NO_CONTENT)
        } else {
            Err((
                StatusCode::NOT_FOUND,
                other_error("session not found").into(),
            ))
        }
    }
}

/// Middleware that validates X-Internal-Auth for token-authenticated routes.
async fn internal_auth_middleware(
    expected_token: String,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let auth_header = req
        .headers()
        .get("X-Internal-Auth")
        .and_then(|v| v.to_str().ok());

    match auth_header {
        Some(token) if token == expected_token => next.run(req).await,
        _ => Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(
                r#"{"error":"unauthorized: invalid or missing X-Internal-Auth header"}"#,
            ))
            .unwrap(),
    }
}

fn session_cookie_secure_from_env() -> bool {
    match std::env::var("ET_SESSION_COOKIE_SECURE") {
        Ok(v) => matches!(v.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"),
        Err(_) => false,
    }
}

fn load_or_create_session_key(db_path: &str) -> Key {
    const MIN_LEN: usize = 64;
    if let Ok(from_env) = std::env::var("ET_SESSION_SECRET") {
        let bytes = from_env.into_bytes();
        if bytes.len() >= MIN_LEN {
            if let Ok(key) = Key::try_from(bytes.as_slice()) {
                return key;
            }
        } else {
            // Keep serving (fall back to the key file) but log at error level:
            // a short secret would weaken cookie signing.
            tracing::error!(
                "ET_SESSION_SECRET is too short (need at least {MIN_LEN} bytes); generating a key file instead"
            );
        }
    }

    let Some(path) = filesystem_path_from_sqlite_url(db_path) else {
        return Key::generate();
    };
    let key_path = path.with_file_name(format!(
        "{}.session.key",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("et.db")
    ));

    if let Ok(bytes) = std::fs::read(&key_path)
        && bytes.len() >= MIN_LEN
        && let Ok(key) = Key::try_from(bytes.as_slice())
    {
        return key;
    }

    let key = Key::generate();
    if let Err(e) = std::fs::write(&key_path, key.master()) {
        tracing::warn!(
            "Failed to persist session signing key to {}: {e}",
            key_path.display()
        );
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
        }
        // 0600 is only applied on unix; on Windows the key file has no
        // restrictive ACL, so warn that host file permissions matter.
        #[cfg(not(unix))]
        {
            tracing::warn!(
                "Session signing key persisted to {} without restrictive file permissions (0600 is unix-only); restrict access via host ACLs",
                key_path.display()
            );
        }
    }
    key
}

fn filesystem_path_from_sqlite_url(db_path: &str) -> Option<std::path::PathBuf> {
    if db_path.ends_with(":memory:") || db_path.contains("mode=memory") {
        return None;
    }
    let path = db_path
        .strip_prefix("sqlite://")
        .or_else(|| db_path.strip_prefix("sqlite:"))
        .unwrap_or(db_path);
    let path = path
        .strip_prefix("file:")
        .unwrap_or(path)
        .split('?')
        .next()
        .filter(|p| !p.is_empty())?;
    Some(std::path::PathBuf::from(path))
}
