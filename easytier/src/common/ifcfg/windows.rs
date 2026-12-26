use crate::common::ifcfg::win::types::{RouteDataIpv4, RouteDataIpv6};

use super::win::luid::InterfaceLuid;
use async_trait::async_trait;
use cidr::{Ipv4Inet, Ipv6Inet};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};
use windows::Win32::NetworkManagement::IpHelper::INTERNAL_IF_OPER_STATUS;
use windows::Win32::{
    Foundation::{NO_ERROR, WIN32_ERROR},
    NetworkManagement::IpHelper::{
        GetIfEntry, GetIpInterfaceEntry, IF_OPER_STATUS_OPERATIONAL, IF_TYPE_SOFTWARE_LOOPBACK,
        MIB_IFROW, MIB_IPINTERFACE_ROW, SetIfEntry,
    },
    Networking::WinSock::{ADDRESS_FAMILY, AF_INET, AF_INET6, SOCKADDR_INET},
    System::Diagnostics::Debug::{
        FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS, FormatMessageW,
    },
};
use windows::core::PWSTR;
use winreg::{
    RegKey,
    enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE},
};

use super::{Error, IfConfiguerTrait};
pub struct WindowsIfConfiger {}

/// How long to wait for a freshly created interface to become enumerable.
///
/// Generous enough for a slow WinTun adapter creation, short enough that a
/// silent creation failure surfaces as a clear error instead of an instance
/// that never leaves `Starting`.
const WAIT_INTERFACE_SHOW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

// Every helper below that resolves the adapter by name is annotated
// `#[tracing::instrument(err(level = WARN), ret)]` rather than plain `err`:
// they all return `Error::NotFound` whenever the adapter is momentarily
// unenumerable (WinTun being (re)created, an instance stop in flight). The
// default `err` level is ERROR, which duplicated the `arch::windows` line for
// the same fact and made one transient look like two failures. Callers retry,
// so WARN is the honest level.

/// `ConvertInterfaceIndexToLuid` codes that mean the interface behind that
/// index is gone: `ERROR_FILE_NOT_FOUND` (2), `ERROR_DEV_NOT_EXIST` (55),
/// `ERROR_NOT_FOUND` (1168). Typical on a hot-unplugged / recreated adapter
/// (USB NIC, dock, VPN / WinTun adapter) or an `ifindex` that was reused.
fn is_missing_interface_error(error: WIN32_ERROR) -> bool {
    matches!(error.0, 2 | 55 | 1168)
}

/// Resolve the interface LUID needed to delete a host route.
///
/// `Ok(None)` means the interface no longer exists: the kernel drops every
/// route owned by a removed interface together with it, so the route is
/// already gone. Callers must treat that as "removed" — retrying the delete
/// with the dead index forever is what kept `installed` non-empty and pinned
/// the underlay-exclude next hop to an interface that no longer exists.
fn interface_luid_for_route_removal(
    via: &super::PhysicalDefaultRoute,
) -> Result<Option<InterfaceLuid>, Error> {
    match InterfaceLuid::luid_from_index(via.ifindex) {
        Ok(luid) => Ok(Some(luid)),
        Err(e) if is_missing_interface_error(e) => Ok(None),
        Err(e) => {
            Err(anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e)).into())
        }
    }
}

fn format_win_error(error: WIN32_ERROR) -> String {
    let code = error.0;
    // use FormatMessageW to get the error message
    let mut buffer = vec![0; 1024];
    let size = buffer.len() as u32;
    let flags = FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS;

    unsafe {
        FormatMessageW(flags, None, code, 0, PWSTR(buffer.as_mut_ptr()), size, None);
    }
    let str_end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    format!(
        "{} (code: {})",
        String::from_utf16_lossy(&buffer[..str_end]).trim(),
        code
    )
}

impl WindowsIfConfiger {
    pub fn get_interface_index(name: &str) -> Option<u32> {
        crate::arch::windows::find_interface_index(name).ok()
    }

    #[tracing::instrument(err(level = tracing::Level::WARN), ret)]
    async fn add_ip_address(name: &str, addr: Ipv4Inet) -> Result<(), Error> {
        let if_index = Self::get_interface_index(name).ok_or(Error::NotFound)?;
        let luid = InterfaceLuid::luid_from_index(if_index).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;
        luid.add_ipv4_address(&addr)
            .map_err(|e| anyhow::anyhow!("Failed to add IPv4 address: {}", format_win_error(e)))?;
        Ok(())
    }

    #[tracing::instrument(err(level = tracing::Level::WARN), ret)]
    async fn remove_ip_address(name: &str, addr: Option<Ipv4Inet>) -> Result<(), Error> {
        let Some(if_index) = Self::get_interface_index(name) else {
            return Err(Error::NotFound);
        };
        let luid = InterfaceLuid::luid_from_index(if_index).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;
        if let Some(addr) = addr {
            luid.delete_ipv4_address(&addr).map_err(|e| {
                anyhow::anyhow!("Failed to delete IPv4 address: {}", format_win_error(e))
            })?;
        } else {
            luid.flush_ipv4_addresses().map_err(|e| {
                anyhow::anyhow!("Failed to flush IPv4 addresses: {}", format_win_error(e))
            })?;
        }
        Ok(())
    }

    #[tracing::instrument(err(level = tracing::Level::WARN), ret)]
    async fn set_interface_status(name: &str, up: bool) -> Result<(), Error> {
        let Some(if_index) = Self::get_interface_index(name) else {
            return Err(Error::NotFound);
        };

        unsafe {
            let mut if_row = MIB_IFROW {
                wszName: [0; 256],
                dwIndex: if_index,
                dwType: 0,
                dwMtu: 0,
                dwSpeed: 0,
                dwPhysAddrLen: 0,
                bPhysAddr: [0; 8],
                dwAdminStatus: if up { 1 } else { 2 }, // 1 = up, 2 = down
                dwOperStatus: INTERNAL_IF_OPER_STATUS(0),
                dwLastChange: 0,
                dwInOctets: 0,
                dwInUcastPkts: 0,
                dwInNUcastPkts: 0,
                dwInDiscards: 0,
                dwInErrors: 0,
                dwInUnknownProtos: 0,
                dwOutOctets: 0,
                dwOutUcastPkts: 0,
                dwOutNUcastPkts: 0,
                dwOutDiscards: 0,
                dwOutErrors: 0,
                dwOutQLen: 0,
                dwDescrLen: 0,
                bDescr: [0; 256],
            };

            if GetIfEntry(&mut if_row) == NO_ERROR.0 {
                if SetIfEntry(&if_row) == NO_ERROR.0 {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("Failed to set interface status").into())
                }
            } else {
                Err(anyhow::anyhow!("Failed to get interface entry").into())
            }
        }
    }

    #[tracing::instrument(err(level = tracing::Level::WARN), ret)]
    async fn set_interface_mtu(name: &str, mtu: u32) -> Result<(), Error> {
        let Some(if_index) = Self::get_interface_index(name) else {
            return Err(Error::NotFound);
        };
        let luid = InterfaceLuid::luid_from_index(if_index).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;
        luid.set_iface_config(mtu).map_err(|e| {
            anyhow::anyhow!("Failed to set interface config: {}", format_win_error(e))
        })?;
        Ok(())
    }

    #[tracing::instrument(err(level = tracing::Level::WARN), ret)]
    async fn add_ipv6_address(name: &str, addr: Ipv6Inet) -> Result<(), Error> {
        let Some(if_index) = Self::get_interface_index(name) else {
            return Err(Error::NotFound);
        };
        let luid = InterfaceLuid::luid_from_index(if_index).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;
        luid.add_ipv6_address(&addr)
            .map_err(|e| anyhow::anyhow!("Failed to add IPv6 address: {}", format_win_error(e)))?;
        Ok(())
    }

    #[tracing::instrument(err(level = tracing::Level::WARN), ret)]
    async fn remove_ipv6_address(name: &str, addr: Option<Ipv6Inet>) -> Result<(), Error> {
        let Some(if_index) = Self::get_interface_index(name) else {
            return Err(Error::NotFound);
        };
        let luid = InterfaceLuid::luid_from_index(if_index).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;
        if let Some(addr) = addr {
            luid.delete_ipv6_address(&addr).map_err(|e| {
                anyhow::anyhow!("Failed to delete IPv6 address: {}", format_win_error(e))
            })?;
        } else {
            luid.flush_ipv6_addresses().map_err(|e| {
                anyhow::anyhow!("Failed to flush IPv6 addresses: {}", format_win_error(e))
            })?;
        }
        Ok(())
    }
}

#[async_trait]
impl IfConfiguerTrait for WindowsIfConfiger {
    async fn add_ipv4_route(
        &self,
        name: &str,
        address: Ipv4Addr,
        cidr_prefix: u8,
        cost: Option<i32>,
    ) -> Result<(), Error> {
        let Some(if_index) = Self::get_interface_index(name) else {
            return Err(Error::NotFound);
        };
        let luid = InterfaceLuid::luid_from_index(if_index).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;

        luid.add_routes_ipv4([RouteDataIpv4 {
            destination: Ipv4Inet::new(address, cidr_prefix).unwrap(),
            next_hop: Ipv4Addr::UNSPECIFIED,
            metric: cost
                .map(|v| v as u32)
                .unwrap_or_else(|| super::implicit_route_metric(cidr_prefix, 9000, 1)),
        }])
        .map_err(|e| anyhow::anyhow!("Failed to add route: {}", format_win_error(e)))?;
        Ok(())
    }

    async fn remove_ipv4_route(
        &self,
        name: &str,
        address: Ipv4Addr,
        cidr_prefix: u8,
        _metric: Option<u32>,
    ) -> Result<(), Error> {
        // Windows cannot delete by metric; API matches destination + next hop
        // only. Exit vs public-provider `::/0` / IPv4 `/0` dual writers must
        // therefore rely on a single installed default per iface on this OS.
        let Some(if_index) = Self::get_interface_index(name) else {
            return Err(Error::NotFound);
        };
        let luid = InterfaceLuid::luid_from_index(if_index).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;
        luid.delete_route_ipv4(
            &Ipv4Inet::new(address, cidr_prefix).unwrap(),
            &Ipv4Addr::UNSPECIFIED,
        )
        .map_err(|e| anyhow::anyhow!("Failed to delete route: {}", format_win_error(e)))?;
        Ok(())
    }

    async fn add_ipv4_ip(
        &self,
        name: &str,
        address: Ipv4Addr,
        cidr_prefix: u8,
    ) -> Result<(), Error> {
        Self::add_ip_address(name, Ipv4Inet::new(address, cidr_prefix).unwrap()).await
    }

    async fn set_link_status(&self, name: &str, up: bool) -> Result<(), Error> {
        Self::set_interface_status(name, up).await
    }

    async fn remove_ip(&self, name: &str, ip: Option<Ipv4Inet>) -> Result<(), Error> {
        Self::remove_ip_address(name, ip).await
    }

    async fn wait_interface_show(&self, name: &str) -> Result<(), Error> {
        // Windows does not expose a newly created WinTun adapter through
        // `GetAdaptersAddresses` synchronously, so a short poll is required.
        // But an unbounded wait turns "adapter creation silently failed" into an
        // instance stuck in `Starting` until something cancels it — observed as
        // `core instance start cancelled` with no root-cause error. Cap it and
        // report a clear failure instead.
        //
        // Poll with the *quiet* existence probe: `get_interface_index` goes
        // through `find_interface_index`, which logs a WARN per miss — 10/s for
        // the whole 30s cap, i.e. the same log burst this batch of fixes set out
        // to remove. The index is resolved once the adapter is actually there
        // (a hit logs nothing).
        let deadline = std::time::Instant::now() + WAIT_INTERFACE_SHOW_TIMEOUT;
        loop {
            if crate::arch::windows::interface_exists(name) == Some(true) {
                // Quiet hit. The indexed lookup logs nothing on a hit; a miss
                // here just means the adapter raced away — fall through and keep
                // waiting until the deadline.
                if let Some(idx) = Self::get_interface_index(name) {
                    tracing::info!(?name, ?idx, "Interface found");
                    return Ok(());
                }
            }
            if std::time::Instant::now() >= deadline {
                tracing::error!(
                    ?name,
                    timeout = ?WAIT_INTERFACE_SHOW_TIMEOUT,
                    "interface did not appear before the deadline; giving up"
                );
                return Err(Error::NotFound);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    async fn set_mtu(&self, name: &str, mtu: u32) -> Result<(), Error> {
        Self::set_interface_mtu(name, mtu).await
    }

    fn interface_present(&self, name: &str) -> bool {
        // Quiet probe: reuse the same helper as the pre-create check so a
        // per-tick readiness gate does not re-introduce the log noise it
        // removes (calling `get_interface_index` here would log a WARN on every
        // miss). `None` means enumeration itself failed — treat that as
        // "present" so an unrelated enumeration hiccup cannot silently stop
        // route reconciliation.
        crate::arch::windows::interface_exists(name).unwrap_or(true)
    }

    async fn add_ipv6_ip(
        &self,
        name: &str,
        address: Ipv6Addr,
        cidr_prefix: u8,
    ) -> Result<(), Error> {
        Self::add_ipv6_address(name, Ipv6Inet::new(address, cidr_prefix).unwrap()).await
    }

    async fn remove_ipv6(&self, name: &str, ip: Option<Ipv6Inet>) -> Result<(), Error> {
        Self::remove_ipv6_address(name, ip).await
    }

    async fn add_ipv6_route(
        &self,
        name: &str,
        address: Ipv6Addr,
        cidr_prefix: u8,
        cost: Option<i32>,
    ) -> Result<(), Error> {
        let Some(if_index) = Self::get_interface_index(name) else {
            return Err(Error::NotFound);
        };

        let luid = InterfaceLuid::luid_from_index(if_index).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;

        luid.add_routes_ipv6([RouteDataIpv6 {
            destination: Ipv6Inet::new(address, cidr_prefix).unwrap(),
            next_hop: Ipv6Addr::UNSPECIFIED,
            metric: cost
                .map(|v| v as u32)
                .unwrap_or_else(|| super::implicit_route_metric(cidr_prefix, 9000, 1)),
        }])
        .map_err(|e| anyhow::anyhow!("Failed to add route: {}", format_win_error(e)))?;
        Ok(())
    }

    async fn remove_ipv6_route(
        &self,
        name: &str,
        address: Ipv6Addr,
        cidr_prefix: u8,
        _metric: Option<u32>,
    ) -> Result<(), Error> {
        // Same limitation as `remove_ipv4_route`: Windows cannot filter by
        // metric, so exit vs public-provider dual `::/0` writers collapse to
        // one route per interface on this OS.
        let Some(if_index) = Self::get_interface_index(name) else {
            return Err(Error::NotFound);
        };

        let luid = InterfaceLuid::luid_from_index(if_index).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;

        luid.delete_route_ipv6(
            &Ipv6Inet::new(address, cidr_prefix).unwrap(),
            &Ipv6Addr::UNSPECIFIED,
        )
        .map_err(|e| anyhow::anyhow!("Failed to delete route: {}", format_win_error(e)))?;
        Ok(())
    }

    fn specific_route_metric(&self) -> i32 {
        9000
    }

    fn default_route_metric(&self) -> i32 {
        1
    }

    async fn find_ipv4_physical_default(
        &self,
        exclude_ifname: &str,
    ) -> Result<Option<super::PhysicalDefaultRoute>, Error> {
        Self::find_physical_default(AF_INET, exclude_ifname).await
    }

    async fn find_ipv6_physical_default(
        &self,
        exclude_ifname: &str,
    ) -> Result<Option<super::PhysicalDefaultRoute>, Error> {
        Self::find_physical_default(AF_INET6, exclude_ifname).await
    }

    async fn add_ipv4_host_route(
        &self,
        dest: Ipv4Addr,
        via: &super::PhysicalDefaultRoute,
        cost: Option<i32>,
    ) -> Result<(), Error> {
        let luid = InterfaceLuid::luid_from_index(via.ifindex).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;
        let next_hop = match via.gateway {
            Some(IpAddr::V4(ip)) => ip,
            Some(IpAddr::V6(_)) => {
                return Err(anyhow::anyhow!("IPv4 host route requires IPv4 gateway").into());
            }
            None => Ipv4Addr::UNSPECIFIED,
        };
        luid.add_route_ipv4(
            &Ipv4Inet::new(dest, 32).unwrap(),
            &next_hop,
            cost.map(|v| v as u32).unwrap_or(1),
        )
        .map_err(|e| anyhow::anyhow!("Failed to add host route: {}", format_win_error(e)))?;
        Ok(())
    }

    async fn remove_ipv4_host_route(
        &self,
        dest: Ipv4Addr,
        via: &super::PhysicalDefaultRoute,
    ) -> Result<(), Error> {
        let Some(luid) = interface_luid_for_route_removal(via)? else {
            // Interface gone → its routes went with it.
            return Ok(());
        };
        let next_hop = match via.gateway {
            Some(IpAddr::V4(ip)) => ip,
            _ => Ipv4Addr::UNSPECIFIED,
        };
        luid.delete_route_ipv4(&Ipv4Inet::new(dest, 32).unwrap(), &next_hop)
            .map_err(|e| anyhow::anyhow!("Failed to delete host route: {}", format_win_error(e)))?;
        Ok(())
    }

    async fn add_ipv6_host_route(
        &self,
        dest: Ipv6Addr,
        via: &super::PhysicalDefaultRoute,
        cost: Option<i32>,
    ) -> Result<(), Error> {
        let luid = InterfaceLuid::luid_from_index(via.ifindex).map_err(|e| {
            anyhow::anyhow!("Failed to get interface luid: {}", format_win_error(e))
        })?;
        let next_hop = match via.gateway {
            Some(IpAddr::V6(ip)) => ip,
            Some(IpAddr::V4(_)) => {
                return Err(anyhow::anyhow!("IPv6 host route requires IPv6 gateway").into());
            }
            None => Ipv6Addr::UNSPECIFIED,
        };
        luid.add_route_ipv6(
            &Ipv6Inet::new(dest, 128).unwrap(),
            &next_hop,
            cost.map(|v| v as u32).unwrap_or(1),
        )
        .map_err(|e| anyhow::anyhow!("Failed to add host route: {}", format_win_error(e)))?;
        Ok(())
    }

    async fn remove_ipv6_host_route(
        &self,
        dest: Ipv6Addr,
        via: &super::PhysicalDefaultRoute,
    ) -> Result<(), Error> {
        let Some(luid) = interface_luid_for_route_removal(via)? else {
            // Interface gone → its routes went with it.
            return Ok(());
        };
        let next_hop = match via.gateway {
            Some(IpAddr::V6(ip)) => ip,
            _ => Ipv6Addr::UNSPECIFIED,
        };
        luid.delete_route_ipv6(&Ipv6Inet::new(dest, 128).unwrap(), &next_hop)
            .map_err(|e| anyhow::anyhow!("Failed to delete host route: {}", format_win_error(e)))?;
        Ok(())
    }
}

impl WindowsIfConfiger {
    /// Find the best physical default route, excluding the TUN interface.
    ///
    /// Both `GetIpForwardTable2` and the adapter enumeration behind
    /// [`interface_name_table`] are synchronous Win32 calls. On a host
    /// with several adapters (tunnels included) the enumeration alone was
    /// measured at 28ms median / 914ms worst case, and it used to run **once
    /// per default-route row** because it sat inside the loop. Blocking a tokio
    /// worker for that long stalls every other task sharing the worker —
    /// including the overlay data plane — so the whole lookup runs on the
    /// blocking pool and the adapter table is built once up front.
    async fn find_physical_default(
        family: ADDRESS_FAMILY,
        exclude_ifname: &str,
    ) -> Result<Option<super::PhysicalDefaultRoute>, Error> {
        let exclude_ifname = exclude_ifname.to_owned();
        // The error is converted to `anyhow::Error` **inside** the closure:
        // `anyhow::Error` is unconditionally `Send + Sync + 'static`, while the
        // local `Error` enum embeds `tun::Error` whose `Send`ness we do not
        // want to depend on for a `spawn_blocking` return type.
        let result = tokio::task::spawn_blocking(move || {
            Self::find_physical_default_blocking(family, &exclude_ifname)
                .map_err(|e| anyhow::anyhow!("{e}"))
        })
        .await
        .map_err(|e| anyhow::anyhow!("physical default route lookup task failed: {e}"))?;
        result.map_err(Error::AnyhowError)
    }

    /// Find the best Up physical route toward `target` on an interface whose name
    /// is not in `exclude_ifnames` (all TUN excludes at once).
    ///
    /// Unlike [`Self::find_physical_default`], longest-prefix match applies so a
    /// private/split route on a physical NIC beats `/0`, while TUN `/0` or `/1`
    /// routes are skipped entirely.
    #[cfg(feature = "dns-resolver")]
    pub(crate) async fn find_physical_route_for_target(
        &self,
        target: IpAddr,
        exclude_ifnames: &[String],
    ) -> Result<Option<super::PhysicalDefaultRoute>, Error> {
        let exclude_ifnames = exclude_ifnames.to_vec();
        // Convert to `anyhow::Error` inside the closure (see `find_physical_default`).
        let result = tokio::task::spawn_blocking(move || {
            let family = if target.is_ipv4() { AF_INET } else { AF_INET6 };
            Self::find_physical_route_blocking(family, Some(target), &exclude_ifnames)
                .map_err(|e| anyhow::anyhow!("{e}"))
        })
        .await
        .map_err(|e| anyhow::anyhow!("physical route lookup task failed: {e}"))?;
        result.map_err(Error::AnyhowError)
    }

    fn find_physical_default_blocking(
        family: ADDRESS_FAMILY,
        exclude_ifname: &str,
    ) -> Result<Option<super::PhysicalDefaultRoute>, Error> {
        Self::find_physical_route_blocking(family, None, &[exclude_ifname.to_string()])
    }

    fn find_physical_route_blocking(
        family: ADDRESS_FAMILY,
        target: Option<IpAddr>,
        exclude_ifnames: &[String],
    ) -> Result<Option<super::PhysicalDefaultRoute>, Error> {
        use windows::Win32::NetworkManagement::IpHelper::{
            GetIpForwardTable2, MIB_IPFORWARD_TABLE2,
        };

        // One adapter enumeration serves both directions of the lookup
        // (name -> index for the exclude, index -> name for the route row).
        let ifaces = InterfaceSnapshot::new();
        let mut excluded_indices = Vec::new();
        for name in exclude_ifnames.iter().filter(|n| !n.is_empty()) {
            match ifaces.index_of(name) {
                Some(index) => excluded_indices.push(index),
                None if target.is_none() && exclude_ifnames.len() == 1 => {
                    // WARN, not ERROR: the excluded adapter is normally the TUN,
                    // which is legitimately absent while it is being (re)created.
                    // Mirrors the historical `find_interface_index` diagnostic.
                    tracing::warn!(
                        iface_name = %name,
                        "interface not found in the current enumeration (adapter missing or not yet visible)"
                    );
                }
                None => {
                    // DNS TUN excludes are registered before the adapter may exist.
                    tracing::debug!(iface_name = %name, "excluded DNS interface not enumerated");
                }
            }
        }

        let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
        let status = unsafe { GetIpForwardTable2(family, &mut table) };
        if status != NO_ERROR {
            return Err(
                anyhow::anyhow!("GetIpForwardTable2 failed: {}", format_win_error(status)).into(),
            );
        }
        if table.is_null() {
            return Ok(None);
        }
        let _table_guard = MibTableGuard(table as *const _);

        let mut route_rows = Vec::new();
        unsafe {
            let table_ref = &*table;
            let rows =
                std::slice::from_raw_parts(table_ref.Table.as_ptr(), table_ref.NumEntries as usize);
            for row in rows {
                let prefix_len = row.DestinationPrefix.PrefixLength;
                if target.is_none() && prefix_len != 0 {
                    continue;
                }
                let Some(prefix) = sockaddr_inet_to_ipaddr(&row.DestinationPrefix.Prefix) else {
                    continue;
                };
                if prefix.is_ipv4() != (family == AF_INET) {
                    continue;
                }
                if let Some(t) = target
                    && !ip_in_prefix(t, prefix, prefix_len)
                {
                    continue;
                }
                route_rows.push(CandidateRouteRow {
                    prefix,
                    prefix_len,
                    ifindex: row.InterfaceIndex,
                    route_metric: row.Metric,
                    gateway: sockaddr_inet_to_ipaddr(&row.NextHop),
                });
            }
        }

        // Query per-interface link state and InterfaceMetric once per candidate
        // interface (never inside the per-row loop).
        let mut interfaces = std::collections::HashMap::new();
        for row in &route_rows {
            if interfaces.contains_key(&row.ifindex) {
                continue;
            }
            let name = ifaces
                .name_of(row.ifindex)
                .unwrap_or_else(|| format!("if{}", row.ifindex));
            let mut if_row = MIB_IFROW {
                dwIndex: row.ifindex,
                ..Default::default()
            };
            let (is_up, is_loopback) = if unsafe { GetIfEntry(&mut if_row) } == NO_ERROR.0 {
                (
                    if_row.dwOperStatus == IF_OPER_STATUS_OPERATIONAL,
                    if_row.dwType == IF_TYPE_SOFTWARE_LOOPBACK,
                )
            } else {
                (false, false)
            };
            let mut ip_if_row = MIB_IPINTERFACE_ROW {
                Family: family,
                InterfaceIndex: row.ifindex,
                ..Default::default()
            };
            let interface_metric = if unsafe { GetIpInterfaceEntry(&mut ip_if_row) } == NO_ERROR {
                ip_if_row.Metric
            } else {
                0
            };
            interfaces.insert(
                row.ifindex,
                InterfaceRouteInfo {
                    name,
                    is_up,
                    is_loopback,
                    interface_metric,
                },
            );
        }

        Ok(select_physical_route(
            target,
            &route_rows,
            &interfaces,
            exclude_ifnames,
            &excluded_indices,
        ))
    }
}

/// Frees a Win32 MIB table on scope exit so early returns cannot leak it.
struct MibTableGuard(*const std::ffi::c_void);

impl Drop for MibTableGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows::Win32::NetworkManagement::IpHelper::FreeMibTable(self.0);
            }
        }
    }
}

#[derive(Clone, Debug)]
struct CandidateRouteRow {
    prefix: IpAddr,
    prefix_len: u8,
    ifindex: u32,
    route_metric: u32,
    gateway: Option<IpAddr>,
}

#[derive(Clone, Debug)]
struct InterfaceRouteInfo {
    name: String,
    is_up: bool,
    is_loopback: bool,
    interface_metric: u32,
}

fn ip_in_prefix(target: IpAddr, prefix: IpAddr, prefix_len: u8) -> bool {
    match (target, prefix) {
        (IpAddr::V4(t), IpAddr::V4(p)) if prefix_len <= 32 => {
            let t = u32::from_be_bytes(t.octets());
            let p = u32::from_be_bytes(p.octets());
            let mask = if prefix_len == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(prefix_len))
            };
            (t & mask) == (p & mask)
        }
        (IpAddr::V6(t), IpAddr::V6(p)) if prefix_len <= 128 => {
            let t = u128::from_be_bytes(t.octets());
            let p = u128::from_be_bytes(p.octets());
            let mask = if prefix_len == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(prefix_len))
            };
            (t & mask) == (p & mask)
        }
        _ => false,
    }
}

/// Pure route selection shared by physical default lookup and DNS target lookup.
///
/// Ranking mirrors Windows best-route order on non-excluded interfaces:
/// 1. longest matching prefix (`prefix_len`), for default lookup only `/0` qualifies;
/// 2. lowest effective metric `RouteMetric + InterfaceMetric` (computed in `u64`);
/// 3. lowest `RouteMetric`, then deterministic lowest `ifindex`.
///
/// Disconnected (`OperStatus != OPERATIONAL`) and loopback interfaces are always
/// rejected — binding `IP_UNICAST_IF` to a down NIC silently blackholes UDP.
fn select_physical_route(
    target: Option<IpAddr>,
    rows: &[CandidateRouteRow],
    interfaces: &std::collections::HashMap<u32, InterfaceRouteInfo>,
    excluded_ifnames: &[String],
    excluded_indices: &[u32],
) -> Option<super::PhysicalDefaultRoute> {
    // `score < best_score` keeps the lexicographically smallest tuple, so:
    // - longer prefix wins ONLY when wrapped in `Reverse` (Reverse(64) < Reverse(0));
    // - metrics and tie-breakers stay unwrapped so lower numeric values win.
    type RouteScore = (std::cmp::Reverse<u8>, u64, u32, u32);
    let mut best: Option<(RouteScore, super::PhysicalDefaultRoute)> = None;

    for row in rows {
        let matched = match target {
            Some(t) => ip_in_prefix(t, row.prefix, row.prefix_len),
            None => row.prefix_len == 0,
        };
        if !matched || excluded_indices.contains(&row.ifindex) {
            continue;
        }
        let Some(iface) = interfaces.get(&row.ifindex) else {
            continue;
        };
        if !iface.is_up || iface.is_loopback {
            continue;
        }
        if !iface.name.is_empty() && excluded_ifnames.iter().any(|name| name == &iface.name) {
            continue;
        }
        let total_metric = u64::from(row.route_metric) + u64::from(iface.interface_metric);
        let score: RouteScore = (
            std::cmp::Reverse(row.prefix_len),
            total_metric,
            row.route_metric,
            row.ifindex,
        );
        let replace = match &best {
            Some((best_score, _)) => score < *best_score,
            None => true,
        };
        if replace {
            best = Some((
                score,
                super::PhysicalDefaultRoute {
                    ifindex: row.ifindex,
                    ifname: iface.name.clone(),
                    gateway: row.gateway,
                },
            ));
        }
    }

    best.map(|(_, route)| route)
}

#[cfg(test)]
mod physical_route_tests {
    use super::*;

    fn iface(name: &str, is_up: bool, interface_metric: u32) -> InterfaceRouteInfo {
        InterfaceRouteInfo {
            name: name.to_string(),
            is_up,
            is_loopback: false,
            interface_metric,
        }
    }

    fn row(prefix: &str, prefix_len: u8, ifindex: u32, route_metric: u32) -> CandidateRouteRow {
        CandidateRouteRow {
            prefix: prefix.parse().unwrap(),
            prefix_len,
            ifindex,
            route_metric,
            gateway: None,
        }
    }

    #[test]
    fn disconnected_wlan_is_not_selected_over_up_ethernet() {
        // Field reproduction: both `/0` rows have RouteMetric=0, GetIpForwardTable2
        // lists disconnected WLAN (ifIndex 2, InterfaceMetric 25) before Ethernet.
        let rows = vec![row("0.0.0.0", 0, 2, 0), row("0.0.0.0", 0, 8, 0)];
        let mut interfaces = std::collections::HashMap::new();
        interfaces.insert(2, iface("WLAN", false, 25));
        interfaces.insert(8, iface("以太网", true, 50));

        let best_default = select_physical_route(None, &rows, &interfaces, &[], &[]).unwrap();
        assert_eq!(best_default.ifindex, 8);
        assert_eq!(best_default.ifname, "以太网");

        let best_dns = select_physical_route(
            Some("43.154.13.211".parse().unwrap()),
            &rows,
            &interfaces,
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(best_dns.ifindex, 8);
    }

    #[test]
    fn excluded_tun_and_loopback_are_skipped_for_target_routes() {
        let rows = vec![
            row("0.0.0.0", 0, 1, 0),
            row("10.8.0.0", 24, 47, 5),
            row("0.0.0.0", 0, 8, 0),
        ];
        let mut interfaces = std::collections::HashMap::new();
        let mut lo = iface("Loopback", true, 1);
        lo.is_loopback = true;
        interfaces.insert(1, lo);
        interfaces.insert(47, iface("et", true, 5));
        interfaces.insert(8, iface("以太网", true, 50));

        let excludes = vec!["et".to_string()];
        let indices = vec![47];

        // /24 is longer than /0, but only non-excluded interfaces are eligible.
        let best = select_physical_route(
            Some("10.8.0.53".parse().unwrap()),
            &rows,
            &interfaces,
            &excludes,
            &indices,
        )
        .unwrap();
        assert_eq!(best.ifindex, 8);

        // Also excluded by name alone (index not yet enumerable).
        let best_name_only = select_physical_route(
            Some("10.8.0.53".parse().unwrap()),
            &rows,
            &interfaces,
            &excludes,
            &[],
        )
        .unwrap();
        assert_eq!(best_name_only.ifindex, 8);
    }

    #[test]
    fn effective_metric_adds_interface_metric_without_overflow() {
        let rows = vec![row("0.0.0.0", 0, 10, 10), row("0.0.0.0", 0, 11, 50)];
        let mut interfaces = std::collections::HashMap::new();
        interfaces.insert(10, iface("nic-a", true, 100));
        interfaces.insert(11, iface("nic-b", true, 40));

        // RouteMetric alone would pick ifIndex 10 (10 < 50), but effective cost
        // is 110 vs 90, so ifIndex 11 must win.
        let best = select_physical_route(None, &rows, &interfaces, &[], &[]).unwrap();
        assert_eq!(best.ifindex, 11);

        let huge_rows = vec![row("0.0.0.0", 0, 12, u32::MAX)];
        interfaces.insert(12, iface("nic-c", true, u32::MAX));
        assert_eq!(
            select_physical_route(None, &huge_rows, &interfaces, &[], &[])
                .unwrap()
                .ifindex,
            12
        );
    }

    #[test]
    fn route_score_tuple_order_matches_min_selection() {
        use std::cmp::Reverse;
        // Must select prefix 64 over prefix 0 under `<` comparison.
        assert!((Reverse(64u8), 100u64) < (Reverse(0u8), 10u64));
        // Must select effective metric 90 over 110 under `<` comparison.
        assert!((Reverse(0u8), 90u64) < (Reverse(0u8), 110u64));
    }

    #[test]
    fn ipv6_longest_prefix_and_family_separation() {
        let rows = vec![row("::", 0, 20, 0), row("2001:db8:53::", 64, 21, 0)];
        let mut interfaces = std::collections::HashMap::new();
        interfaces.insert(20, iface("eth6", true, 10));
        interfaces.insert(21, iface("eth6-sub", true, 10));

        let best = select_physical_route(
            Some("2001:db8:53::10".parse().unwrap()),
            &rows,
            &interfaces,
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(best.ifindex, 21);

        let v4_only = [row("0.0.0.0", 0, 20, 0)];
        let target_v6 = "2001:db8::1".parse().unwrap();
        assert!(select_physical_route(Some(target_v6), &v4_only, &interfaces, &[], &[]).is_none());
    }
}

/// Snapshot of the host's network adapters.
///
/// `network_interface::NetworkInterface::show()` walks every adapter on the
/// host (tunnels included) and was measured at 28ms median / 914ms worst case
/// on a Windows host with five adapters. Callers must take **one** snapshot
/// and query it in both directions — never call `show()` per route row.
struct InterfaceSnapshot {
    by_name: std::collections::HashMap<String, u32>,
    by_index: std::collections::HashMap<u32, String>,
}

impl InterfaceSnapshot {
    fn new() -> Self {
        use network_interface::NetworkInterfaceConfig as _;
        let mut by_name = std::collections::HashMap::new();
        let mut by_index = std::collections::HashMap::new();
        if let Ok(ifaces) = network_interface::NetworkInterface::show() {
            for iface in ifaces {
                by_name.insert(iface.name.clone(), iface.index);
                by_index.insert(iface.index, iface.name);
            }
        }
        Self { by_name, by_index }
    }

    fn index_of(&self, name: &str) -> Option<u32> {
        self.by_name.get(name).copied()
    }

    fn name_of(&self, index: u32) -> Option<String> {
        self.by_index.get(&index).cloned()
    }
}

fn sockaddr_inet_to_ipaddr(addr: &SOCKADDR_INET) -> Option<IpAddr> {
    unsafe {
        match addr.si_family {
            AF_INET => {
                let v4 = addr.Ipv4.sin_addr.S_un.S_addr;
                Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(v4))))
            }
            AF_INET6 => {
                let bytes = addr.Ipv6.sin6_addr.u.Byte;
                Some(IpAddr::V6(Ipv6Addr::from(bytes)))
            }
            _ => None,
        }
    }
}

pub struct RegistryManager;

impl RegistryManager {
    pub const IPV4_TCPIP_INTERFACE_PREFIX: &str =
        r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\";
    pub const IPV6_TCPIP_INTERFACE_PREFIX: &str =
        r"SYSTEM\CurrentControlSet\Services\Tcpip6\Parameters\Interfaces\";
    pub const NETBT_INTERFACE_PREFIX: &str =
        r"SYSTEM\CurrentControlSet\Services\NetBT\Parameters\Interfaces\Tcpip_";

    pub fn reg_delete_obsoleted_items(dev_name: &str) -> io::Result<()> {
        use winreg::{RegKey, enums::HKEY_LOCAL_MACHINE, enums::KEY_ALL_ACCESS};
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let profiles_key = hklm.open_subkey_with_flags(
            "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\NetworkList\\Profiles",
            KEY_ALL_ACCESS,
        )?;
        let unmanaged_key = hklm.open_subkey_with_flags(
            "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\NetworkList\\Signatures\\Unmanaged",
            KEY_ALL_ACCESS,
        )?;
        // collect subkeys to delete
        let mut keys_to_delete = Vec::new();
        let mut keys_to_delete_unmanaged = Vec::new();
        for subkey_name in profiles_key.enum_keys().filter_map(Result::ok) {
            let subkey = profiles_key.open_subkey(&subkey_name)?;
            // check if ProfileName contains "et"
            match subkey.get_value::<String, _>("ProfileName") {
                Ok(profile_name) => {
                    if profile_name.contains("et_")
                        || (!dev_name.is_empty() && dev_name == profile_name)
                    {
                        keys_to_delete.push(subkey_name);
                    }
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to read ProfileName for subkey {}: {}",
                        subkey_name,
                        e
                    );
                }
            }
        }
        for subkey_name in unmanaged_key.enum_keys().filter_map(Result::ok) {
            let subkey = unmanaged_key.open_subkey(&subkey_name)?;
            // check if ProfileName contains "et"
            match subkey.get_value::<String, _>("Description") {
                Ok(profile_name) => {
                    if profile_name.contains("et_")
                        || (!dev_name.is_empty() && dev_name == profile_name)
                    {
                        keys_to_delete_unmanaged.push(subkey_name);
                    }
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to read ProfileName for subkey {}: {}",
                        subkey_name,
                        e
                    );
                }
            }
        }
        // delete collected subkeys
        if !keys_to_delete.is_empty() {
            for subkey_name in keys_to_delete {
                match profiles_key.delete_subkey_all(&subkey_name) {
                    Ok(_) => tracing::trace!("Successfully deleted subkey: {}", subkey_name),
                    Err(e) => tracing::error!("Failed to delete subkey {}: {}", subkey_name, e),
                }
            }
        }
        if !keys_to_delete_unmanaged.is_empty() {
            for subkey_name in keys_to_delete_unmanaged {
                match unmanaged_key.delete_subkey_all(&subkey_name) {
                    Ok(_) => tracing::trace!("Successfully deleted subkey: {}", subkey_name),
                    Err(e) => tracing::error!("Failed to delete subkey {}: {}", subkey_name, e),
                }
            }
        }
        Ok(())
    }

    pub fn reg_change_catrgory_in_profile(dev_name: &str) -> io::Result<()> {
        use winreg::{RegKey, enums::HKEY_LOCAL_MACHINE, enums::KEY_ALL_ACCESS};
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let profiles_key = hklm.open_subkey_with_flags(
            "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\NetworkList\\Profiles",
            KEY_ALL_ACCESS,
        )?;

        for subkey_name in profiles_key.enum_keys().filter_map(Result::ok) {
            let subkey = profiles_key.open_subkey_with_flags(&subkey_name, KEY_ALL_ACCESS)?;
            match subkey.get_value::<String, _>("ProfileName") {
                Ok(profile_name) => {
                    if !dev_name.is_empty() && dev_name == profile_name {
                        match subkey.set_value("Category", &1u32) {
                            Ok(_) => tracing::trace!("Successfully set Category in registry"),
                            Err(e) => tracing::error!("Failed to set Category in registry: {}", e),
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to read ProfileName for subkey {}: {}",
                        subkey_name,
                        e
                    );
                }
            }
        }
        Ok(())
    }

    // 根据接口名称查找 GUID
    pub fn find_interface_guid(interface_name: &str) -> io::Result<String> {
        // 注册表路径：所有网络接口的根目录
        let network_key_path =
            r"SYSTEM\CurrentControlSet\Control\Network\{4D36E972-E325-11CE-BFC1-08002BE10318}";

        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let network_key = hklm.open_subkey_with_flags(network_key_path, KEY_READ)?;

        // 遍历该路径下的所有 GUID 子键
        for guid in network_key.enum_keys().map_while(Result::ok) {
            if let Ok(guid_key) = network_key.open_subkey_with_flags(&guid, KEY_READ) {
                // 检查 Connection/Name 是否匹配目标接口名
                if let Ok(conn_key) = guid_key.open_subkey_with_flags("Connection", KEY_READ)
                    && let Ok(name) = conn_key.get_value::<String, _>("Name")
                    && name == interface_name
                {
                    return Ok(guid);
                }
            }
        }

        // 如果没有找到对应的接口
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Interface not found",
        ))
    }

    // 打开注册表键
    pub fn open_interface_key(interface_guid: &str, prefix: &str) -> io::Result<RegKey> {
        let path = format!(r"{}{}", prefix, interface_guid);
        let hkey_local_machine = RegKey::predef(HKEY_LOCAL_MACHINE);
        hkey_local_machine.open_subkey_with_flags(&path, KEY_WRITE)
    }

    // 禁用动态 DNS 更新
    // disableDynamicUpdates sets the appropriate registry values to prevent the
    // Windows DHCP client from sending dynamic DNS updates for our interface to
    // AD domain controllers.
    pub fn disable_dynamic_updates(interface_guid: &str) -> io::Result<()> {
        let prefixes = [
            Self::IPV4_TCPIP_INTERFACE_PREFIX,
            Self::IPV6_TCPIP_INTERFACE_PREFIX,
        ];

        for prefix in &prefixes {
            let key = match Self::open_interface_key(interface_guid, prefix) {
                Ok(k) => k,
                Err(e) => {
                    // 模拟 mute-key-not-found-if-closing 行为
                    if matches!(e.kind(), io::ErrorKind::NotFound) {
                        continue;
                    } else {
                        return Err(e);
                    }
                }
            };

            key.set_value("RegistrationEnabled", &0u32)?;
            key.set_value("DisableDynamicUpdate", &1u32)?;
            key.set_value("MaxNumberOfAddressesToRegister", &0u32)?;
        }

        Ok(())
    }

    // 设置单个 DWORD 值到指定的注册表路径下
    fn set_single_dword(
        interface_guid: &str,
        prefix: &str,
        value_name: &str,
        data: u32,
    ) -> io::Result<()> {
        let key = match Self::open_interface_key(interface_guid, prefix) {
            Ok(k) => k,
            Err(e) => {
                // 模拟 muteKeyNotFoundIfClosing 行为：忽略 Key Not Found 错误
                return if matches!(e.kind(), io::ErrorKind::NotFound) {
                    Ok(())
                } else {
                    Err(e)
                };
            }
        };

        key.set_value(value_name, &data)?;
        Ok(())
    }

    // 禁用 NetBIOS 名称解析请求
    pub fn disable_netbios(interface_guid: &str) -> io::Result<()> {
        Self::set_single_dword(
            interface_guid,
            Self::NETBT_INTERFACE_PREFIX,
            "NetbiosOptions",
            2,
        )
    }
}
