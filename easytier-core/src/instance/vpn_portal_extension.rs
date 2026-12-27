#[cfg(feature = "web-client")]
use crate::config::runtime::CoreInstanceRuntimeConfig;
#[cfg(feature = "web-client")]
use crate::gateway::vpn_portal::PortalClientConfig;
use crate::{
    gateway::vpn_portal::PortalInfoSnapshot,
    instance::{CoreInstance, CoreInstanceHost},
};

impl<H> CoreInstance<H>
where
    H: CoreInstanceHost,
{
    pub async fn vpn_portal_info(&self) -> PortalInfoSnapshot {
        self.vpn_portal.info_snapshot().await
    }

    /// Replaces the VPN portal client set at runtime without restarting the
    /// instance. Untouched clients keep their established sessions.
    ///
    /// The caller supplies the runtime snapshot the new set is validated
    /// against, so a combined configuration patch is judged by its final
    /// state rather than the currently running one.
    ///
    /// Only the management / web-client config-patch path calls this; gate on
    /// `web-client` so `vpn-portal` alone (cargo-hack) does not leave a
    /// dead_code method.
    #[cfg(feature = "web-client")]
    pub(crate) async fn update_vpn_portal_clients(
        &self,
        clients: Vec<PortalClientConfig>,
        runtime: &CoreInstanceRuntimeConfig,
    ) -> anyhow::Result<Vec<PortalClientConfig>> {
        self.vpn_portal.update_clients(clients, runtime).await
    }
}
