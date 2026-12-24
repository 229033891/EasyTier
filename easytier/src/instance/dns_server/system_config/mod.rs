#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(all(target_os = "macos", not(feature = "macos-ne")))]
pub mod darwin;

#[cfg(target_os = "linux")]
pub mod linux;

#[derive(Default, Debug)]
pub struct OSConfig {
    pub nameservers: Vec<String>,
    pub search_domains: Vec<String>,
    pub match_domains: Vec<String>,
}

pub trait SystemConfig: Send + Sync {
    fn set_dns(&self, cfg: &OSConfig) -> std::io::Result<()>;
    fn close(&self) -> std::io::Result<()>;
}

/// Pure decision for stripping MagicDNS fake-IP from a comma-separated NameServer value.
///
/// Compiled on Windows (production cleanup) and under `cfg(test)` so Linux CI can
/// unit-test the planner without pulling in the Windows registry module.
#[cfg(any(test, target_os = "windows"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClearFakeIpPlan {
    Noop,
    /// NameServer is only the fake IP (possibly duplicated) — drop DNS keys entirely.
    DeleteAll,
    /// Mixed list: rewrite NameServer without the fake IP; leave SearchList alone.
    Rewrite(String),
}

#[cfg(any(test, target_os = "windows"))]
pub(crate) fn plan_clear_fake_ip_nameserver(value: &str, fake_ip: &str) -> ClearFakeIpPlan {
    let parts: Vec<&str> = value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() || !parts.contains(&fake_ip) {
        return ClearFakeIpPlan::Noop;
    }
    if parts.iter().all(|part| *part == fake_ip) {
        return ClearFakeIpPlan::DeleteAll;
    }
    let filtered: Vec<&str> = parts.into_iter().filter(|part| *part != fake_ip).collect();
    if filtered.is_empty() {
        ClearFakeIpPlan::DeleteAll
    } else {
        ClearFakeIpPlan::Rewrite(filtered.join(","))
    }
}

#[cfg(test)]
mod plan_clear_fake_ip_tests {
    use super::{ClearFakeIpPlan, plan_clear_fake_ip_nameserver};
    use crate::instance::dns_server::MAGIC_DNS_FAKE_IP;

    #[test]
    fn plan_noop_when_no_fake_ip() {
        assert_eq!(
            plan_clear_fake_ip_nameserver("8.8.8.8,1.1.1.1", MAGIC_DNS_FAKE_IP),
            ClearFakeIpPlan::Noop
        );
        assert_eq!(
            plan_clear_fake_ip_nameserver("", MAGIC_DNS_FAKE_IP),
            ClearFakeIpPlan::Noop
        );
        assert_eq!(
            plan_clear_fake_ip_nameserver("   ", MAGIC_DNS_FAKE_IP),
            ClearFakeIpPlan::Noop
        );
    }

    #[test]
    fn plan_delete_when_only_fake_ip() {
        assert_eq!(
            plan_clear_fake_ip_nameserver(MAGIC_DNS_FAKE_IP, MAGIC_DNS_FAKE_IP),
            ClearFakeIpPlan::DeleteAll
        );
        assert_eq!(
            plan_clear_fake_ip_nameserver(
                &format!("{MAGIC_DNS_FAKE_IP},{MAGIC_DNS_FAKE_IP}"),
                MAGIC_DNS_FAKE_IP
            ),
            ClearFakeIpPlan::DeleteAll
        );
        assert_eq!(
            plan_clear_fake_ip_nameserver(&format!("  {MAGIC_DNS_FAKE_IP}  "), MAGIC_DNS_FAKE_IP),
            ClearFakeIpPlan::DeleteAll
        );
    }

    #[test]
    fn plan_rewrite_when_mixed_list() {
        assert_eq!(
            plan_clear_fake_ip_nameserver(
                &format!("8.8.8.8,{MAGIC_DNS_FAKE_IP},1.1.1.1"),
                MAGIC_DNS_FAKE_IP
            ),
            ClearFakeIpPlan::Rewrite("8.8.8.8,1.1.1.1".to_string())
        );
        assert_eq!(
            plan_clear_fake_ip_nameserver(
                &format!("{MAGIC_DNS_FAKE_IP},8.8.8.8"),
                MAGIC_DNS_FAKE_IP
            ),
            ClearFakeIpPlan::Rewrite("8.8.8.8".to_string())
        );
    }
}
