#[cfg(feature = "management")]
mod compiled;
mod config_patch;
pub(crate) mod config_server_client;
pub(crate) mod config_server_status;
mod instance_info;
#[cfg(feature = "management")]
mod logger_rpc;
#[cfg(feature = "management")]
pub(super) mod packet_proxy;
mod process_rpc;
#[cfg(feature = "management")]
pub mod remote_client;
mod web_client;

use std::sync::Arc;

#[cfg(any(not(feature = "management"), test))]
use easytier_proto::api::config::ConfigRpcServer;
use easytier_proto::api::manage::WebClientServiceServer;
#[cfg(feature = "management")]
use easytier_proto::{
    api::logger::{LoggerRpc, LoggerRpcServer},
    rpc_types::controller::BaseController,
};

use crate::{
    config::toml::ConfigSource,
    instance::{
        CoreInstance, CoreInstanceHost,
        manager::{InstanceFactory, InstanceManager},
    },
    rpc::service_registry::ServiceRegistry,
};

use super::{
    ConfigFileControl, ConfigFilePermission, DaemonGuard, resolve_optional_instance_by_name,
};

#[cfg(feature = "management")]
pub use compiled::register_instance_management_rpc;
pub use config_patch::{ConfigPatchPersistence, apply_config_patch};
pub use config_server_client::{
    ReportNetworkConfigError, config_server_report_client, gui_sync_message_for_error_code,
    persist_active_managed_config_revision, report_via_process_client,
};
pub use config_server_status::{
    ConfigServerStatusSnapshot, clear as clear_config_server_status,
    generation as config_server_status_generation, notify_ui as notify_config_server_status_ui,
    set_host_dns_lookup, snapshot as config_server_status,
    underlay_exclude_candidate_ips as config_server_underlay_ips,
    wait_changed as wait_config_server_status_changed,
};
pub use instance_info::network_instance_running_info;
#[cfg(feature = "management")]
pub use logger_rpc::{
    LoggerControl, LoggerManagementRpc, UnsupportedLoggerControl, log_level_name, parse_log_level,
};
pub use process_rpc::{
    ConfigFileStorage, InstanceMutationHooks, InstanceMutationResult, ProcessManagement,
    ProcessManagementRpc, UnsupportedConfigFileStorage,
};
#[cfg(target_os = "wasi")]
pub(crate) use web_client::WebClientBackend;
pub use web_client::{
    CONFIG_SERVER_DEFAULT_PORT, CONFIG_SERVER_WS_PATH_PREFIX, ConfigServerDialOutcome,
    ConfigServerEndpoint, WebClient, WebClientConfig, build_config_server_url,
    config_server_dial_candidates, dial_config_server_with_scheme_fallback,
    normalize_config_server_input,
};

#[cfg(feature = "management")]
pub use super::instance_rpc::full::call_instance_json_rpc;

pub fn config_source_from_rpc(source: i32) -> Option<ConfigSource> {
    match easytier_proto::api::manage::ConfigSource::try_from(source).ok() {
        Some(easytier_proto::api::manage::ConfigSource::Web) => Some(ConfigSource::Web),
        Some(easytier_proto::api::manage::ConfigSource::User) => Some(ConfigSource::User),
        _ => None,
    }
}

pub fn config_source_to_rpc(source: ConfigSource) -> i32 {
    match source {
        ConfigSource::User => easytier_proto::api::manage::ConfigSource::User as i32,
        ConfigSource::Web => easytier_proto::api::manage::ConfigSource::Web as i32,
    }
}

/// Registers the complete process-level management surface once.
#[cfg(feature = "management")]
pub fn register_management_rpc<F, H>(
    instances: Arc<InstanceManager<F>>,
    registry: &ServiceRegistry,
    hooks: Arc<dyn InstanceMutationHooks>,
    storage: Arc<dyn ConfigFileStorage>,
    logger: Arc<dyn LoggerControl>,
) where
    F: InstanceFactory<Instance = CoreInstance<H>, CreateContext = ()>,
    F::Error: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
    H: CoreInstanceHost,
{
    register_instance_management_rpc(instances.clone(), registry, storage.clone(), hooks.clone());
    registry.register(LoggerRpcServer::new(LoggerManagementRpc::new(logger)), "");
    registry.register(
        WebClientServiceServer::new(ProcessManagementRpc::<F>::new(instances, hooks, storage)),
        "",
    );
}

/// Registers the compact reverse-RPC surface required by easytier-web.
#[cfg(any(not(feature = "management"), test))]
pub(crate) fn register_web_client_rpc<F, H>(
    instances: Arc<InstanceManager<F>>,
    registry: &ServiceRegistry,
    hooks: Arc<dyn InstanceMutationHooks>,
    storage: Arc<dyn ConfigFileStorage>,
) where
    F: InstanceFactory<Instance = CoreInstance<H>, CreateContext = ()>,
    F::Error: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
    H: CoreInstanceHost,
{
    let config_rpc =
        super::instance_rpc::InstanceManagementRpc::<F>::new_with_config_storage_and_hooks(
            instances.clone(),
            storage.clone(),
            Some(hooks.clone()),
        );
    registry.register(ConfigRpcServer::new(config_rpc), "");
    registry.register(
        WebClientServiceServer::new(ProcessManagementRpc::<F>::new(instances, hooks, storage)),
        "",
    );
}

#[cfg(feature = "management")]
pub async fn call_management_json_rpc<F, H>(
    manager: &Arc<InstanceManager<F>>,
    logger: Arc<dyn LoggerControl>,
    service_name: &str,
    method_name: &str,
    domain_name: Option<&str>,
    payload: serde_json::Value,
) -> crate::proto::rpc_types::error::Result<serde_json::Value>
where
    F: InstanceFactory<Instance = CoreInstance<H>>,
    H: CoreInstanceHost,
{
    if service_name == "api.manage.WebClientService" {
        return Err(anyhow::anyhow!(
            "service {service_name} is not exposed through FFI/JNI generic RPC"
        )
        .into());
    }
    if service_name == "api.logger.LoggerRpcService" {
        return LoggerRpc::json_call_method(
            &LoggerManagementRpc::new(logger),
            BaseController::default(),
            method_name,
            payload,
        )
        .await;
    }
    call_instance_json_rpc(manager, service_name, method_name, domain_name, payload).await
}
