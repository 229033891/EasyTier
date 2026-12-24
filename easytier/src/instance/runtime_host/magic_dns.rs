use cidr::Ipv4Inet;
use easytier_core::instance::CorePacketPlane;
#[cfg(feature = "magic-dns")]
use std::time::Duration;
#[cfg(feature = "magic-dns")]
use tokio::task::JoinHandle;
#[cfg(feature = "magic-dns")]
use tokio_util::sync::CancellationToken;

use crate::common::global_ctx::ArcGlobalCtx;
#[cfg(feature = "magic-dns")]
use crate::instance::dns_server::{MAGIC_DNS_FAKE_IP, runner::DnsRunner};

/// Cap cooperative MagicDNS shutdown so a stuck `ipconfig` / registry close
/// cannot block TUN teardown indefinitely. Residual fake-IP DNS is still
/// stripped afterwards by `cleanup_tun_leftovers`.
#[cfg(feature = "magic-dns")]
const MAGIC_DNS_STOP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct MagicDnsRuntime {
    #[cfg(feature = "magic-dns")]
    active: Option<MagicDnsTask>,
}

#[cfg(feature = "magic-dns")]
struct MagicDnsTask {
    cancel: CancellationToken,
    /// Plain JoinHandle (not AbortOnDrop): Drop only cancels so DnsRunner can
    /// finish `clean_env` (Windows DNS rollback) instead of being aborted.
    /// Wrapped in Option so `stop` can take-and-await without fighting Drop.
    task: Option<JoinHandle<()>>,
}

#[cfg(feature = "magic-dns")]
impl Drop for MagicDnsTask {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl MagicDnsRuntime {
    #[cfg(feature = "magic-dns")]
    pub(super) fn start(
        global_ctx: ArcGlobalCtx,
        packet_plane: std::sync::Arc<CorePacketPlane>,
        tun_dev: Option<String>,
        tun_ip: Ipv4Inet,
    ) -> Self {
        let accept_dns = global_ctx.get_flags().accept_dns;
        // When MagicDNS is off, still clear leftover fake-IP DNS on Windows so a
        // previous crash / hard kill cannot keep hijacking system resolution.
        #[cfg(all(feature = "tun", target_os = "windows"))]
        if !accept_dns && let Some(ref ifname) = tun_dev {
            crate::instance::dns_server::clear_residual_magic_dns_adapter_dns(ifname);
        }
        let active = accept_dns.then(|| {
            let mut runner = DnsRunner::new(
                packet_plane,
                global_ctx,
                tun_dev,
                tun_ip,
                MAGIC_DNS_FAKE_IP.parse().unwrap(),
            );
            let cancel = CancellationToken::new();
            let task_cancel = cancel.clone();
            let task = tokio::spawn(async move {
                let _ = runner.run(task_cancel).await;
            });
            MagicDnsTask {
                cancel,
                task: Some(task),
            }
        });
        Self { active }
    }

    #[cfg(not(feature = "magic-dns"))]
    pub(super) fn start(
        _global_ctx: ArcGlobalCtx,
        _packet_plane: std::sync::Arc<CorePacketPlane>,
        _tun_dev: Option<String>,
        _tun_ip: Ipv4Inet,
    ) -> Self {
        Self::default()
    }

    #[cfg(feature = "magic-dns")]
    pub(super) async fn stop(&mut self) {
        if let Some(mut active) = self.active.take() {
            active.cancel.cancel();
            if let Some(mut task) = active.task.take() {
                tokio::select! {
                    biased;
                    res = &mut task => {
                        let _ = res;
                    }
                    _ = tokio::time::sleep(MAGIC_DNS_STOP_TIMEOUT) => {
                        tracing::warn!(
                            timeout = ?MAGIC_DNS_STOP_TIMEOUT,
                            "MagicDNS clean_env timed out; aborting task (residual DNS strip still runs on TUN cleanup)"
                        );
                        task.abort();
                        let _ = task.await;
                    }
                }
            }
        }
    }

    #[cfg(not(feature = "magic-dns"))]
    pub(super) async fn stop(&mut self) {}
}
