// This module is copy and modified from https://github.com/fanyang89/libdns
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub(crate) mod config;
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub(crate) mod server;

#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub mod client_instance;
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub mod runner;
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub mod server_instance;
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub mod system_config;

#[cfg(all(test, feature = "tun", feature = "magic-dns"))]
mod tests;

pub static MAGIC_DNS_INSTANCE_ADDR: &str = "tcp://127.0.0.1:49813";
pub static MAGIC_DNS_INSTANCE_SOCKET_ADDR: &str = "127.0.0.1:49813";
pub static MAGIC_DNS_FAKE_IP: &str = "10.255.255.254"; // Private fake DNS IP (was CGNAT 100.100.100.53, then 10.10.10.10)

/// Windows: remove residual `NameServer=MAGIC_DNS_FAKE_IP` from a TUN adapter.
#[cfg(all(feature = "magic-dns", feature = "tun", target_os = "windows"))]
pub fn clear_residual_magic_dns_adapter_dns(tun_dev_name: &str) {
    system_config::windows::clear_residual_magic_dns_adapter_dns(tun_dev_name);
}
/// UpdateDnsRecord `client` hint for DnsConfig.hosts (dns-policy R1 channel).
pub static MAGIC_DNS_STATIC_HOSTS_CLIENT: &str = "static-hosts";
/// Store key for the elected MagicDNS server's own DnsConfig.hosts.
pub static MAGIC_DNS_STATIC_HOSTS_LOCAL_CLIENT: &str = "static-hosts:local";
pub use easytier_core::config::toml::DEFAULT_ET_DNS_ZONE;
