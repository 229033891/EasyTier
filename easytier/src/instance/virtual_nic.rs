use std::{
    collections::BTreeSet,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::common::{
    error::Error,
    global_ctx::{ArcGlobalCtx, GlobalCtxEvent},
    ifcfg::{
        EXIT_IPV6_DEFAULT_METRIC, IfConfiger, IfConfiguerTrait, PUBLIC_IPV6_DEFAULT_METRIC,
        PhysicalDefaultRoute, route_add_already_satisfied, route_remove_already_satisfied,
    },
};

use easytier_core::{
    host::packet::{HostPacket, HostPacketReceiver},
    instance::{CorePacketPlane, UnderlayExcludeState, UnderlayExcludeViaMirror},
    packet::{TAIL_RESERVED_SIZE, ZCPacket, ZCPacketType},
    peers::{FlowHashDispatcher, egress_flow_key_for_payload},
    tunnel::{
        StreamItem, Tunnel, TunnelError, ZCPacketSink, ZCPacketStream,
        framed::{FramedWriter, ZCPacketToBytes, reserve_buf},
        wrapper::TunnelWrapper,
    },
};

use byteorder::{NativeEndian, NetworkEndian, WriteBytesExt as _};
use bytes::{Buf, BufMut, BytesMut};
use cidr::{Ipv4Inet, Ipv6Inet};
use futures::{SinkExt, Stream, StreamExt, lock::BiLock, ready};
use pin_project_lite::pin_project;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Mutex, Notify},
    task::JoinSet,
};
use tokio_util::bytes::Bytes;
#[cfg(all(target_os = "windows", feature = "proxy-packet"))]
use tokio_util::task::AbortOnDropHandle;
use tun::{AbstractDevice, AsyncDevice, Configuration, Layer};

#[cfg(target_os = "windows")]
use crate::common::ifcfg::RegistryManager;

/// Rate-limit third-party `/0` EEXIST warnings so a stuck foreign route does
/// not spam the log every reconcile tick (~1s).
static LAST_THIRD_PARTY_EEXIST_WARN_MS: AtomicU64 = AtomicU64::new(0);
const THIRD_PARTY_EEXIST_WARN_INTERVAL: Duration = Duration::from_secs(60);

fn should_warn_third_party_eexist() -> bool {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let prev = LAST_THIRD_PARTY_EEXIST_WARN_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(prev) < THIRD_PARTY_EEXIST_WARN_INTERVAL.as_millis() as u64 {
        return false;
    }
    LAST_THIRD_PARTY_EEXIST_WARN_MS
        .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
}

/// Count the underlay-exclude `/32`s that must be installed before the TUN
/// IPv4 `/0` is allowed in.
///
/// Only IPv4 excludes matter to the IPv4 `/0` gate: a missing IPv6 exclude
/// cannot pull IPv4 traffic (config server, peer underlays, STUN) into the
/// TUN. Counting every family here deadlocked `/0` forever on hosts that
/// advertise an IPv6 underlay address but have no IPv6 physical default —
/// `reconcile_underlay_exclude_routes` skips IPv6 `/32`s without an IPv6
/// default, so they could never appear in `installed`.
///
/// When there is no IPv4 physical default at all, the reconcile pass skips
/// every IPv4 exclude too (there is no gateway to pin the `/32` to), so there
/// is nothing to wait for; returning 0 preserves the previous `/0` behavior
/// instead of blocking full-tunnel setup indefinitely.
fn missing_gating_underlay_excludes(
    desired: &BTreeSet<IpAddr>,
    installed: &BTreeSet<IpAddr>,
    ipv4_default_present: bool,
) -> usize {
    if !ipv4_default_present {
        return 0;
    }
    desired
        .iter()
        .filter(|ip| ip.is_ipv4() && !installed.contains(*ip))
        .count()
}

pin_project! {
    pub struct TunStream {
        #[pin]
        l: BiLock<AsyncDevice>,
        cur_buf: BytesMut,
        has_packet_info: bool,
        payload_offset: usize,
    }
}

impl TunStream {
    pub fn new(l: BiLock<AsyncDevice>, has_packet_info: bool) -> Self {
        let mut payload_offset = ZCPacketType::NIC.get_packet_offsets().payload_offset;
        if has_packet_info {
            payload_offset -= 4;
        }
        Self {
            l,
            cur_buf: BytesMut::new(),
            has_packet_info,
            payload_offset,
        }
    }
}

impl Stream for TunStream {
    type Item = StreamItem;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamItem>> {
        let self_mut = self.project();
        let mut g = ready!(self_mut.l.poll_lock(cx));
        reserve_buf(self_mut.cur_buf, 2500, 4 * 1024);
        if self_mut.cur_buf.is_empty() {
            unsafe {
                self_mut.cur_buf.set_len(*self_mut.payload_offset);
            }
        }
        let buf = self_mut.cur_buf.chunk_mut().as_mut_ptr();
        let buf = unsafe { std::slice::from_raw_parts_mut(buf, 2500) };
        let mut buf = ReadBuf::new(buf);

        let ret = ready!(g.as_pin_mut().poll_read(cx, &mut buf));
        let len = buf.filled().len();
        if len == 0 {
            return Poll::Ready(None);
        }
        unsafe { self_mut.cur_buf.advance_mut(len + TAIL_RESERVED_SIZE) };

        let mut ret_buf = self_mut.cur_buf.split();
        let cur_len = ret_buf.len();
        ret_buf.truncate(cur_len - TAIL_RESERVED_SIZE);

        match ret {
            Ok(_) => Poll::Ready(Some(Ok(ZCPacket::new_from_buf(ret_buf, ZCPacketType::NIC)))),
            Err(err) => {
                tracing::error!("tun stream error: {:?}", err);
                Poll::Ready(None)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum PacketProtocol {
    #[default]
    IPv4,
    IPv6,
    Other,
}

// Note: the protocol in the packet information header is platform dependent.
impl PacketProtocol {
    #[cfg(any(target_os = "linux", target_os = "android", target_env = "ohos"))]
    fn into_pi_field(self) -> Result<u16, io::Error> {
        use nix::libc;
        match self {
            PacketProtocol::IPv4 => Ok(libc::ETH_P_IP as u16),
            PacketProtocol::IPv6 => Ok(libc::ETH_P_IPV6 as u16),
            PacketProtocol::Other => Err(io::Error::other("neither an IPv4 nor IPv6 packet")),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    fn into_pi_field(self) -> Result<u16, io::Error> {
        use nix::libc;
        match self {
            PacketProtocol::IPv4 => Ok(libc::PF_INET as u16),
            PacketProtocol::IPv6 => Ok(libc::PF_INET6 as u16),
            PacketProtocol::Other => Err(io::Error::other("neither an IPv4 nor IPv6 packet")),
        }
    }

    #[cfg(target_os = "windows")]
    fn into_pi_field(self) -> Result<u16, io::Error> {
        // Windows TUN path never enables packet info today; keep a hard error
        // instead of `unimplemented!` so a future enablement fails loudly.
        Err(io::Error::other(
            "Windows TUN packet-info headers are not supported",
        ))
    }
}

/// Infer the protocol based on the first nibble in the packet buffer.
fn infer_proto(buf: &[u8]) -> PacketProtocol {
    match buf[0] >> 4 {
        4 => PacketProtocol::IPv4,
        6 => PacketProtocol::IPv6,
        _ => PacketProtocol::Other,
    }
}

struct TunZCPacketToBytes {
    has_packet_info: bool,
}

impl TunZCPacketToBytes {
    pub fn new(has_packet_info: bool) -> Self {
        Self { has_packet_info }
    }

    pub fn fill_packet_info(
        &self,
        mut buf: &mut [u8],
        proto: PacketProtocol,
    ) -> Result<(), io::Error> {
        // flags is always 0
        buf.write_u16::<NativeEndian>(0)?;
        // write the protocol as network byte order
        buf.write_u16::<NetworkEndian>(proto.into_pi_field()?)?;
        Ok(())
    }
}

impl ZCPacketToBytes for TunZCPacketToBytes {
    fn zcpacket_into_bytes(&self, zc_packet: ZCPacket) -> Result<Bytes, TunnelError> {
        let payload_offset = zc_packet.payload_offset();
        let mut inner = zc_packet.inner();
        // we have peer manager header, so payload offset must larger than 4
        assert!(payload_offset >= 4);

        let ret = if self.has_packet_info {
            inner.advance(payload_offset - 4);
            let proto = infer_proto(&inner[4..]);
            self.fill_packet_info(&mut inner[0..4], proto)?;
            inner
        } else {
            inner.advance(payload_offset);
            inner
        };

        tracing::debug!(?ret, ?payload_offset, "convert zc packet to tun packet");

        Ok(ret.into())
    }
}

pin_project! {
    pub struct TunAsyncWrite {
        #[pin]
        l: BiLock<AsyncDevice>,
    }
}

impl AsyncWrite for TunAsyncWrite {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        let self_mut = self.project();
        let mut g = ready!(self_mut.l.poll_lock(cx));
        g.as_pin_mut().poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        let self_mut = self.project();
        let mut g = ready!(self_mut.l.poll_lock(cx));
        g.as_pin_mut().poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        let self_mut = self.project();
        let mut g = ready!(self_mut.l.poll_lock(cx));
        g.as_pin_mut().poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<Result<usize, io::Error>> {
        let self_mut = self.project();
        let mut g = ready!(self_mut.l.poll_lock(cx));
        g.as_pin_mut().poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        true
    }
}

pub struct VirtualNic {
    global_ctx: ArcGlobalCtx,

    ifname: Option<String>,
    ifcfg: Box<dyn IfConfiguerTrait + Send + Sync + 'static>,
}

impl Drop for VirtualNic {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            if let Some(ref ifname) = self.ifname {
                // Try to clean up firewall rules, but don't panic in destructor
                if let Err(error) = crate::arch::windows::remove_interface_firewall_rules(ifname) {
                    tracing::warn!(
                        %error,
                        "failed to remove firewall rules for interface {}",
                        ifname
                    );
                }
            }
        }
    }
}

impl VirtualNic {
    pub fn new(global_ctx: ArcGlobalCtx) -> Self {
        Self {
            global_ctx,
            ifname: None,
            ifcfg: Box::new(IfConfiger {}),
        }
    }

    /// Check and create TUN device node if necessary on Linux systems
    #[cfg(target_os = "linux")]
    async fn ensure_tun_device_node() {
        const TUN_DEV_PATH: &str = "/dev/net/tun";
        const TUN_DIR_PATH: &str = "/dev/net";

        // Check if /dev/net/tun already exists
        if tokio::fs::metadata(TUN_DEV_PATH).await.is_ok() {
            tracing::debug!("TUN device node {} already exists", TUN_DEV_PATH);
            return;
        }

        tracing::info!(
            "TUN device node {} not found, attempting to create",
            TUN_DEV_PATH
        );

        // Check if TUN kernel module is available
        let tun_module_available = tokio::fs::metadata("/proc/net/dev").await.is_ok()
            && (tokio::fs::read_to_string("/proc/modules").await)
                .map(|content| content.contains("tun"))
                .unwrap_or(false);

        if !tun_module_available {
            tracing::warn!("TUN kernel module may not be available.");
            tracing::warn!("\tYou may need to load it with: sudo modprobe tun.");
        }

        // Try to create /dev/net directory if it doesn't exist
        if tokio::fs::metadata(TUN_DIR_PATH).await.is_err() {
            if let Err(error) = tokio::fs::create_dir_all(TUN_DIR_PATH).await {
                tracing::warn!(
                    ?error,
                    "Failed to create directory {}. TUN device creation may fail. Continuing anyway.",
                    TUN_DIR_PATH
                );
                tracing::warn!(
                    "\tYou may need to run with root privileges or manually create the TUN device."
                );
                Self::print_troubleshooting_info();
                return;
            }
            tracing::info!("Created directory {}", TUN_DIR_PATH);
        }

        // Try to create the TUN device node
        // Major number 10, minor number 200 for /dev/net/tun
        let dev_node = nix::sys::stat::makedev(10, 200);

        match nix::sys::stat::mknod(
            TUN_DEV_PATH,
            nix::sys::stat::SFlag::S_IFCHR,
            nix::sys::stat::Mode::from_bits(0o600).unwrap(),
            dev_node,
        ) {
            Ok(_) => {
                tracing::info!("Successfully created TUN device node {}", TUN_DEV_PATH);
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Failed to create TUN device node {}. Continuing anyway.",
                    TUN_DEV_PATH,
                );
                Self::print_troubleshooting_info();
            }
        }
    }

    /// Print troubleshooting information for TUN device issues
    #[cfg(target_os = "linux")]
    fn print_troubleshooting_info() {
        tracing::info!(
            "Possible solutions:\
            \n\t1. Run with root privileges: sudo ./easytier-core [options]\
            \n\t2. Manually create TUN device: sudo mkdir -p /dev/net && sudo mknod /dev/net/tun c 10 200\
            \n\t3. Load TUN kernel module: sudo modprobe tun\
            \n\t4. Use --no-tun flag if TUN functionality is not needed\
            \n\t5. Check if your system/container supports TUN devices\
            \nNote: TUN functionality may still work if the kernel supports dynamic device creation."
        );
    }

    /// FreeBSD specific: Rename a TUN interface
    #[cfg(target_os = "freebsd")]
    async fn rename_tun_interface(old_name: &str, new_name: &str) -> Result<(), Error> {
        let output = tokio::process::Command::new("ifconfig")
            .arg(old_name)
            .arg("name")
            .arg(new_name)
            .output()
            .await?;

        if output.status.success() {
            tracing::info!(
                "Successfully renamed interface {} to {}",
                old_name,
                new_name
            );
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!(
                "Failed to rename interface {} to {}: {}",
                old_name,
                new_name,
                stderr
            );
            // Return Ok even if rename fails, as it's not critical
            Ok(())
        }
    }

    /// FreeBSD specific: List all TUN interface names
    #[cfg(target_os = "freebsd")]
    async fn list_tun_names() -> Result<Vec<String>, Error> {
        let output = tokio::process::Command::new("ifconfig")
            .arg("-g")
            .arg("tun")
            .output()
            .await?;

        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let tun_names: Vec<String> = stdout
                .trim()
                .split_whitespace()
                .map(|s| s.to_string())
                .collect();
            tracing::debug!("Found TUN interfaces: {:?}", tun_names);
            Ok(tun_names)
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!("Failed to list TUN interfaces: {}", stderr);
            Ok(Vec::new())
        }
    }

    /// FreeBSD specific: Get interface information
    #[cfg(target_os = "freebsd")]
    async fn get_interface_info(ifname: &str) -> Result<String, Error> {
        let output = tokio::process::Command::new("ifconfig")
            .arg("-v")
            .arg(ifname)
            .output()
            .await?;

        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(
                anyhow::anyhow!("Failed to get interface details for {}: {}", ifname, stderr)
                    .into(),
            )
        }
    }

    /// FreeBSD specific: Extract original name from interface information
    #[cfg(target_os = "freebsd")]
    fn extract_original_name(ifinfo: &str) -> Option<String> {
        ifinfo
            .lines()
            .find(|line| line.trim().starts_with("drivername:"))
            .and_then(|line| line.trim().split_whitespace().nth(1))
            .map(|name| name.to_string())
    }

    /// FreeBSD specific: Check if interface is used by any process
    #[cfg(target_os = "freebsd")]
    fn is_interface_used(ifinfo: &str) -> bool {
        ifinfo.contains("Opened by PID")
    }

    /// FreeBSD specific: Restore TUN interface name to its original value
    #[cfg(target_os = "freebsd")]
    async fn restore_tun_name(dev_name: &str) -> Result<(), Error> {
        let tun_names = Self::list_tun_names().await?;

        // Check if desired dev_name is in use
        if tun_names.iter().any(|name| name == dev_name) {
            tracing::debug!(
                "Desired dev_name {} is in TUN interfaces list, checking if it can be renamed",
                dev_name
            );

            let ifinfo = Self::get_interface_info(dev_name).await?;

            // Check if interface is not occupied
            if !Self::is_interface_used(&ifinfo) {
                // Extract original name
                if let Some(orig_name) = Self::extract_original_name(&ifinfo) {
                    if orig_name != dev_name {
                        tracing::info!(
                            "Restoring dev_name {} to original name {}",
                            dev_name,
                            orig_name
                        );
                        // Rename interface
                        Self::rename_tun_interface(dev_name, &orig_name).await?;
                    }
                }
            } else {
                tracing::debug!(
                    "Interface {} is opened by a process, skipping rename",
                    dev_name
                );
            }
        }

        Ok(())
    }

    async fn create_tun(&self) -> Result<tun::platform::Device, Error> {
        let mut config = Configuration::default();
        config.layer(Layer::L3);

        // FreeBSD specific: Check and restore TUN interfaces before creating new one
        #[cfg(target_os = "freebsd")]
        {
            let dev_name = self.global_ctx.get_flags().dev_name;

            if !dev_name.is_empty() {
                // Restore TUN interface name if needed, ignoring errors as it's not critical
                let _ = Self::restore_tun_name(&dev_name).await;
            }
        }

        #[cfg(target_os = "linux")]
        {
            // Check and create TUN device node if necessary (Linux only)
            Self::ensure_tun_device_node().await;

            let dev_name = self.global_ctx.get_flags().dev_name;
            if !dev_name.is_empty() {
                config.tun_name(&dev_name);
            }
        }

        #[cfg(all(target_os = "macos", not(feature = "macos-ne")))]
        config.platform_config(|config| {
            // disable packet information so we can process the header by ourselves, see tun2 impl for more details
            config.packet_information(false);
        });

        #[cfg(target_os = "windows")]
        {
            let dev_name = self.global_ctx.get_flags().dev_name;

            match crate::arch::windows::add_self_to_firewall_allowlist() {
                Ok(_) => tracing::info!("add_self_to_firewall_allowlist successful!"),
                Err(error) => {
                    tracing::warn!(%error, "Failed to add Easytier to firewall allowlist, Subnet proxy and KCP proxy may not work properly.");
                    tracing::warn!(
                        "You can add firewall rules manually, or use --use-smoltcp to run with user-space TCP/IP stack."
                    );
                }
            }

            match RegistryManager::reg_delete_obsoleted_items(&dev_name) {
                Ok(_) => tracing::trace!("delete successful!"),
                Err(e) => tracing::error!("An error occurred: {}", e),
            }

            if !dev_name.is_empty() {
                match crate::arch::windows::interface_exists(&dev_name) {
                    Some(true) => {
                        config.tun_name(&dev_name);
                    }
                    Some(false) => {
                        // Stale config name (adapter deleted / cleaned). rust-tun still does
                        // open→fail→create; emit a clear WARN and keep the name so recreate
                        // reuses the configured adapter identity.
                        tracing::warn!(
                            %dev_name,
                            "configured WinTun adapter not found; recreating with the same name"
                        );
                        config.tun_name(&dev_name);
                    }
                    None => {
                        // Enumeration failed — do not claim the adapter is missing.
                        tracing::warn!(
                            %dev_name,
                            "failed to enumerate network interfaces; proceeding with configured WinTun name"
                        );
                        config.tun_name(&dev_name);
                    }
                }
            } else {
                use rand::distr::Distribution as _;
                let c = crate::arch::windows::interface_count()?;
                let mut rng = rand::rng();
                let s: String = rand::distr::Alphanumeric
                    .sample_iter(&mut rng)
                    .take(4)
                    .map(char::from)
                    .collect::<String>()
                    .to_lowercase();

                let random_dev_name = format!("et_{}_{}", c, s);
                tracing::info!(
                    %random_dev_name,
                    "allocating new WinTun adapter name (dev_name was empty)"
                );
                config.tun_name(random_dev_name.clone());

                let mut flags = self.global_ctx.get_flags();
                flags.dev_name = random_dev_name.clone();
                self.global_ctx.set_flags(flags);

                // `GlobalCtx::flags` is a runtime copy; management RPCs read the shared TOML
                // model instead (`get_network_instance_config` / `collect_network_info` both go
                // through `instance.toml_config()`). Record the generated name there too —
                // otherwise every readback reports an empty `dev_name`, the GUI keeps saving an
                // empty one, and each run allocates a brand-new `et_*` wintun adapter.
                // Only `dev_name` is touched so runtime-only flag tweaks stay out of the config.
                use crate::common::config::ConfigLoader as _;
                let mut config_flags = self.global_ctx.config.get_flags();
                if config_flags.dev_name != random_dev_name {
                    config_flags.dev_name = random_dev_name.clone();
                    self.global_ctx.config.set_flags(config_flags);
                }
            }

            config.platform_config(|config| {
                config.skip_config(true);
                config.ring_cap(Some(std::cmp::min(
                    config.min_ring_cap() * 32,
                    config.max_ring_cap(),
                )));
            });
        }

        config.up();

        let _g = self.global_ctx.net_ns.guard();
        Ok(tun::create(&config)?)
    }

    #[cfg(mobile)]
    pub async fn create_dev_for_mobile(
        &mut self,
        tun_fd: std::os::fd::RawFd,
    ) -> Result<Box<dyn Tunnel>, Error> {
        tracing::debug!(%tun_fd);
        let mut config = Configuration::default();
        config.layer(Layer::L3);

        #[cfg(any(target_os = "ios", all(target_os = "macos", feature = "macos-ne")))]
        config.platform_config(|config| {
            // disable packet information so we can process the header by ourselves, see tun2 impl for more details
            config.packet_information(false);
        });

        config.raw_fd(tun_fd);
        config.close_fd_on_drop(false);
        config.up();

        let has_packet_info = cfg!(any(
            target_os = "ios",
            all(target_os = "macos", feature = "macos-ne")
        ));
        let dev = tun::create(&config)?;
        let dev = AsyncDevice::new(dev)?;
        let (a, b) = BiLock::new(dev);
        let ft = TunnelWrapper::new(
            TunStream::new(a, has_packet_info),
            FramedWriter::new_with_converter(
                TunAsyncWrite { l: b },
                TunZCPacketToBytes::new(has_packet_info),
            ),
            None,
        );

        self.ifname = Some(format!("tunfd_{}", tun_fd));

        Ok(Box::new(ft))
    }

    pub async fn create_dev(&mut self) -> Result<Box<dyn Tunnel>, Error> {
        let dev = self.create_tun().await?;

        #[cfg(not(target_os = "freebsd"))]
        let ifname = dev.tun_name()?;

        #[cfg(target_os = "freebsd")]
        let mut ifname = dev.tun_name()?;
        self.ifcfg.wait_interface_show(ifname.as_str()).await?;

        // FreeBSD TUN interface rename functionality
        #[cfg(target_os = "freebsd")]
        {
            let dev_name = self.global_ctx.get_flags().dev_name;

            if !dev_name.is_empty() && dev_name != ifname {
                // Use ifconfig to rename the TUN interface
                if Self::rename_tun_interface(&ifname, &dev_name).await.is_ok() {
                    ifname = dev_name;
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            if let Ok(guid) = RegistryManager::find_interface_guid(&ifname) {
                if let Err(e) = RegistryManager::disable_dynamic_updates(&guid) {
                    tracing::error!(
                        "Failed to disable dhcp for interface {} {}: {}",
                        ifname,
                        guid,
                        e
                    );
                }

                // Disable NetBIOS over TCP/IP
                if let Err(e) = RegistryManager::disable_netbios(&guid) {
                    tracing::error!(
                        "Failed to disable netbios for interface {} {}: {}",
                        ifname,
                        guid,
                        e
                    );
                }
            }
        }

        let dev = AsyncDevice::new(dev)?;

        let flags = self.global_ctx.get_flags();
        // CRITICAL (CR-13): this used to be an unchecked `mtu_in_config -= 20`
        // on a `u32`. The subtraction underflows for any configured MTU below
        // the encryption overhead, and on Linux the oversized result then
        // becomes a negative `libc::c_int` in `SIOCSIFMTU`, which fails with a
        // bare `EINVAL` instead of a usable configuration error.
        //
        // `validate_tunnel_mtu` is the single shared rule (also applied by
        // `api_input`), so the config entry point and the consumer cannot
        // disagree about what counts as a usable MTU.
        let mtu_in_config = match easytier_core::config::validate_tunnel_mtu(flags.mtu) {
            Ok(configured) => configured,
            Err(err) => {
                tracing::error!(
                    ?err,
                    configured_mtu = flags.mtu,
                    "refusing to start tun interface with an unusable MTU"
                );
                return Err(anyhow::anyhow!("invalid tunnel MTU {}: {err}", flags.mtu).into());
            }
        };
        // `validate_tunnel_mtu` guarantees `mtu >= MIN_TUNNEL_MTU`, which is
        // `ENCRYPTION_MTU_OVERHEAD` above the IPv6 minimum MTU, so this cannot
        // underflow. `saturating_sub` is kept as a belt-and-braces guarantee
        // that a future constant change can never silently wrap.
        let mtu_in_config = if flags.enable_encryption {
            mtu_in_config.saturating_sub(easytier_core::config::ENCRYPTION_MTU_OVERHEAD)
        } else {
            mtu_in_config
        };
        {
            // set mtu by ourselves, rust-tun does not handle it correctly on windows
            let _g = self.global_ctx.net_ns.guard();
            self.ifcfg.set_mtu(ifname.as_str(), mtu_in_config).await?;
        }

        let has_packet_info = cfg!(all(target_os = "macos", not(feature = "macos-ne")));
        let (a, b) = BiLock::new(dev);
        let ft = TunnelWrapper::new(
            TunStream::new(a, has_packet_info),
            FramedWriter::new_with_converter(
                TunAsyncWrite { l: b },
                TunZCPacketToBytes::new(has_packet_info),
            ),
            None,
        );

        self.ifname = Some(ifname.to_owned());

        #[cfg(target_os = "windows")]
        {
            // Add firewall rules for virtual NIC interface to allow all traffic
            match crate::arch::windows::add_interface_to_firewall_allowlist(&ifname) {
                Ok(_) => {
                    tracing::info!(
                        "Successfully configured Windows Firewall for interface: {}",
                        ifname
                    );
                    tracing::info!(
                        "All protocols (TCP/UDP/ICMP) are now allowed on interface: {}",
                        ifname
                    );
                }
                Err(error) => {
                    tracing::warn!(%error, "Failed to configure Windows Firewall for interface {}\
                    \n\tThis may cause connectivity issues with ping and other network functions.\
                    \n\tPlease run as Administrator or manually configure Windows Firewall.\
                    \n\tAlternatively, you can disable Windows Firewall for testing purposes.", ifname);
                }
            }
        }

        Ok(Box::new(ft))
    }

    pub fn ifname(&self) -> &str {
        self.ifname.as_ref().unwrap().as_str()
    }

    pub fn resolve_route_metric(&self, cidr_prefix: u8, cost: Option<i32>) -> u32 {
        self.ifcfg.resolve_route_metric(cidr_prefix, cost)
    }

    pub async fn link_up(&self) -> Result<(), Error> {
        let _g = self.global_ctx.net_ns.guard();
        self.ifcfg.set_link_status(self.ifname(), true).await?;
        Ok(())
    }

    pub async fn add_route(&self, address: Ipv4Addr, cidr: u8) -> Result<(), Error> {
        let _g = self.global_ctx.net_ns.guard();
        self.ifcfg
            .add_ipv4_route(self.ifname(), address, cidr, None)
            .await?;
        Ok(())
    }

    pub async fn add_ipv6_route(&self, address: Ipv6Addr, cidr: u8) -> Result<(), Error> {
        self.add_ipv6_route_with_cost(address, cidr, None).await
    }

    pub async fn add_ipv6_route_with_cost(
        &self,
        address: Ipv6Addr,
        cidr: u8,
        cost: Option<i32>,
    ) -> Result<(), Error> {
        let _g = self.global_ctx.net_ns.guard();
        self.ifcfg
            .add_ipv6_route(self.ifname(), address, cidr, cost)
            .await?;
        Ok(())
    }

    pub async fn remove_ipv6_route(
        &self,
        address: Ipv6Addr,
        cidr: u8,
        metric: Option<u32>,
    ) -> Result<(), Error> {
        let _g = self.global_ctx.net_ns.guard();
        self.ifcfg
            .remove_ipv6_route(self.ifname(), address, cidr, metric)
            .await?;
        Ok(())
    }

    pub async fn remove_ip(&self, ip: Option<Ipv4Inet>) -> Result<(), Error> {
        let _g = self.global_ctx.net_ns.guard();
        self.ifcfg.remove_ip(self.ifname(), ip).await?;
        Ok(())
    }

    pub async fn remove_ipv6(&self, ip: Option<Ipv6Inet>) -> Result<(), Error> {
        let _g = self.global_ctx.net_ns.guard();
        self.ifcfg.remove_ipv6(self.ifname(), ip).await?;
        Ok(())
    }

    pub async fn add_ip(&self, ip: Ipv4Addr, cidr: i32) -> Result<(), Error> {
        let _g = self.global_ctx.net_ns.guard();
        self.ifcfg
            .add_ipv4_ip(self.ifname(), ip, cidr as u8)
            .await?;
        Ok(())
    }

    pub async fn add_ipv6(&self, ip: Ipv6Addr, cidr: i32) -> Result<(), Error> {
        let _g = self.global_ctx.net_ns.guard();
        self.ifcfg
            .add_ipv6_ip(self.ifname(), ip, cidr as u8)
            .await?;
        Ok(())
    }

    pub fn get_ifcfg(&self) -> impl IfConfiguerTrait + use<> {
        IfConfiger {}
    }
}

pub struct NicCtx {
    global_ctx: ArcGlobalCtx,
    packet_plane: Arc<CorePacketPlane>,
    peer_packet_receiver: Arc<Mutex<HostPacketReceiver>>,

    close_notifier: Arc<Notify>,

    nic: Arc<Mutex<VirtualNic>>,
    tasks: JoinSet<()>,

    #[cfg(all(target_os = "windows", feature = "proxy-packet"))]
    windows_udp_broadcast_relay: Option<AbortOnDropHandle<()>>,
}

impl NicCtx {
    pub(crate) fn new(
        global_ctx: ArcGlobalCtx,
        packet_plane: Arc<CorePacketPlane>,
        peer_packet_receiver: Arc<Mutex<HostPacketReceiver>>,
        close_notifier: Arc<Notify>,
    ) -> Self {
        NicCtx {
            global_ctx: global_ctx.clone(),
            packet_plane,
            peer_packet_receiver,

            close_notifier,

            nic: Arc::new(Mutex::new(VirtualNic::new(global_ctx))),
            tasks: JoinSet::new(),

            #[cfg(all(target_os = "windows", feature = "proxy-packet"))]
            windows_udp_broadcast_relay: None,
        }
    }

    pub async fn ifname(&self) -> Option<String> {
        let nic = self.nic.lock().await;
        nic.ifname.as_ref().map(|s| s.to_owned())
    }

    pub async fn assign_ipv4_to_tun_device(&self, ipv4_addr: cidr::Ipv4Inet) -> Result<(), Error> {
        let nic = self.nic.lock().await;
        nic.link_up().await?;
        nic.remove_ip(None).await?;
        nic.add_ip(ipv4_addr.address(), ipv4_addr.network_length() as i32)
            .await?;
        #[cfg(any(
            all(target_os = "macos", not(feature = "macos-ne")),
            target_os = "freebsd"
        ))]
        {
            nic.add_route(ipv4_addr.first_address(), ipv4_addr.network_length())
                .await?;
        }
        Ok(())
    }

    pub async fn assign_ipv6_to_tun_device(&self, ipv6_addr: cidr::Ipv6Inet) -> Result<(), Error> {
        let nic = self.nic.lock().await;
        nic.link_up().await?;
        nic.remove_ipv6(None).await?;
        nic.add_ipv6(ipv6_addr.address(), ipv6_addr.network_length() as i32)
            .await?;
        #[cfg(any(
            all(target_os = "macos", not(feature = "macos-ne")),
            target_os = "freebsd"
        ))]
        {
            nic.add_ipv6_route(ipv6_addr.first_address(), ipv6_addr.network_length())
                .await?;
        }
        Ok(())
    }

    async fn do_forward_nic_to_peers(ret: ZCPacket, packet_plane: &CorePacketPlane) {
        if ret.payload().is_empty() {
            return;
        }
        tracing::trace!(
            ?ret,
            "[USER_PACKET] recv new packet from tun device and forward to peers."
        );
        if let Err(error) = packet_plane
            .send_ip_packet(HostPacket::from_tun_packet(ret))
            .await
        {
            tracing::trace!(?error, "[USER_PACKET] send_msg failed");
        }
    }

    fn do_forward_nic_to_peers_task(
        &mut self,
        mut stream: Pin<Box<dyn ZCPacketStream>>,
    ) -> Result<(), Error> {
        // read from nic and write to corresponding tunnel.
        // Flow-hash partitioned across workers: a full egress ring on one
        // flow's conn parks only that flow's worker instead of the whole TUN
        // plane (the old single loop stalled every flow for up to one
        // EGRESS_WAIT). Same flow ⇒ same worker ⇒ ordering preserved. See
        // easytier-core docs/current/egress-fair-queue.md.
        let packet_plane = self.packet_plane.clone();
        // `worker` is FnMut (invoked once per worker): clone the handle per
        // invocation inside the closure body — moving it straight into
        // `async move` would try to move out of the FnMut closure (E0507).
        let dispatcher = FlowHashDispatcher::new(move |mut rx| {
            let packet_plane = packet_plane.clone();
            async move {
                while let Some(ret) = rx.recv().await {
                    Self::do_forward_nic_to_peers(ret, packet_plane.as_ref()).await;
                }
            }
        });
        let close_notifier = self.close_notifier.clone();
        let global_ctx = self.global_ctx.clone();
        self.tasks.spawn(async move {
            while let Some(ret) = stream.next().await {
                if ret.is_err() {
                    tracing::error!("read from nic failed: {:?}", ret);
                    break;
                }
                let ret = ret.unwrap();
                let flow_key = egress_flow_key_for_payload(ret.payload());
                if dispatcher.dispatch(flow_key, ret).await.is_err() {
                    break;
                }
            }
            // Surface TUN death so runtime/UI can recover (A7). Intentional
            // JoinSet abort on shutdown cancels before this path runs.
            global_ctx.set_tun_device_error("nic closed when recving from it".to_string());
            close_notifier.notify_one();
            tracing::error!("nic closed when recving from it");
        });

        Ok(())
    }

    fn do_forward_peers_to_nic(&mut self, mut sink: Pin<Box<dyn ZCPacketSink>>) {
        let channel = self.peer_packet_receiver.clone();
        let close_notifier = self.close_notifier.clone();
        let global_ctx = self.global_ctx.clone();
        self.tasks.spawn(async move {
            // unlock until coroutine finished
            let mut channel = channel.lock().await;
            let mut consecutive_sink_errors = 0u32;
            while let Some(packet) = channel.recv().await {
                tracing::trace!(
                    "[USER_PACKET] forward packet from peers to nic. packet: {:?}",
                    packet
                );
                let ret = sink.send(packet.into_tun_packet()).await;
                if ret.is_err() {
                    consecutive_sink_errors = consecutive_sink_errors.saturating_add(1);
                    tracing::error!(
                        ?ret,
                        consecutive_sink_errors,
                        "do_forward_tunnel_to_nic sink error"
                    );
                    // Fuse after repeated failures instead of spinning forever (A7).
                    if consecutive_sink_errors >= 3 {
                        break;
                    }
                } else {
                    consecutive_sink_errors = 0;
                }
            }
            if consecutive_sink_errors > 0 {
                global_ctx.set_tun_device_error("nic closed when sending to it".to_string());
            }
            close_notifier.notify_one();
            tracing::error!("nic closed when sending to it");
        });
    }

    /// Abort forwarding tasks and wait until AsyncFd teardown completes (A10).
    pub async fn shutdown(mut self) {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
    }

    #[cfg(all(target_os = "windows", feature = "proxy-packet"))]
    fn start_windows_udp_broadcast_relay(&mut self, virtual_ipv4: Ipv4Inet) {
        if !self.global_ctx.get_flags().enable_udp_broadcast_relay {
            return;
        }

        match super::windows_udp_broadcast::start(
            self.packet_plane.clone(),
            self.global_ctx.clone(),
            virtual_ipv4,
        ) {
            Ok(handle) => {
                self.windows_udp_broadcast_relay = Some(handle);
                tracing::info!("Windows UDP broadcast relay started");
            }
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "failed to start Windows UDP broadcast relay; administrator privileges are required"
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_route_changes(
        ifcfg: &impl IfConfiguerTrait,
        ifname: &str,
        net_ns: &crate::common::netns::NetNS,
        cur_proxy_cidrs: &mut BTreeSet<cidr::Ipv4Cidr>,
        exit_ipv6_default_installed: &mut bool,
        ipv4_default_uses_exit_metric: &mut bool,
        restore_public_ipv6_default: bool,
        local_exit_default: bool,
        added: Vec<cidr::Ipv4Cidr>,
        removed: Vec<cidr::Ipv4Cidr>,
    ) {
        tracing::debug!(
            ?added,
            ?removed,
            local_exit_default,
            "applying proxy_cidrs route changes"
        );

        for cidr in removed {
            if !cur_proxy_cidrs.contains(&cidr) {
                continue;
            }
            let metric = if cidr.network_length() == 0 {
                // Must match the metric used when this `/0` was installed so we
                // do not delete a peer/escape default when removing exit (or
                // vice versa) on platforms that keep both.
                Some(ifcfg.resolve_route_metric(
                    0,
                    if *ipv4_default_uses_exit_metric {
                        None
                    } else {
                        Some(ifcfg.specific_route_metric())
                    },
                ))
            } else {
                None
            };
            let _g = net_ns.guard();
            match ifcfg
                .remove_ipv4_route(ifname, cidr.first_address(), cidr.network_length(), metric)
                .await
            {
                Ok(()) => {
                    cur_proxy_cidrs.remove(&cidr);
                }
                Err(err) if route_remove_already_satisfied(&err) => {
                    cur_proxy_cidrs.remove(&cidr);
                }
                Err(err) => {
                    tracing::warn!(
                        cidr = ?cidr,
                        ifname,
                        ?err,
                        "remove ipv4 route failed; will retry"
                    );
                }
            }
        }

        for cidr in added {
            if cur_proxy_cidrs.contains(&cidr) {
                continue;
            }
            let cost = if cidr.network_length() == 0 && !local_exit_default {
                // Escape hatch only: peer `/0` without exit uses high metric so a
                // normal physical default still wins. With D+ default filtering,
                // this branch is inactive unless allow_peer_default_without_exit.
                Some(ifcfg.specific_route_metric())
            } else {
                None
            };
            let _g = net_ns.guard();
            match ifcfg
                .add_ipv4_route(ifname, cidr.first_address(), cidr.network_length(), cost)
                .await
            {
                Ok(()) => {
                    cur_proxy_cidrs.insert(cidr);
                    if cidr.network_length() == 0 {
                        *ipv4_default_uses_exit_metric = local_exit_default;
                    }
                }
                Err(err) if route_add_already_satisfied(&err) => {
                    cur_proxy_cidrs.insert(cidr);
                    if cidr.network_length() == 0 {
                        *ipv4_default_uses_exit_metric = local_exit_default;
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        cidr = ?cidr,
                        ifname,
                        ?err,
                        "add ipv4 route failed; will retry"
                    );
                }
            }
        }

        Self::reconcile_ipv4_default_metric(
            ifcfg,
            ifname,
            net_ns,
            cur_proxy_cidrs,
            ipv4_default_uses_exit_metric,
            local_exit_default,
        )
        .await;

        Self::reconcile_exit_ipv6_default(
            ifcfg,
            ifname,
            net_ns,
            cur_proxy_cidrs,
            exit_ipv6_default_installed,
            restore_public_ipv6_default,
            local_exit_default,
        )
        .await;
    }

    /// Install excludes before TUN `/0`; tear down TUN `/0` before clearing excludes.
    ///
    /// D+: excludes are gated solely on whether the post-sync desired set will
    /// contain a TUN default. Peer `/0` only enters that set with a reachable
    /// local exit or `allow_peer_default_without_exit`.
    #[allow(clippy::too_many_arguments)]
    async fn sync_proxy_cidrs_with_underlay_excludes(
        ifcfg: &impl IfConfiguerTrait,
        ifname: &str,
        net_ns: &crate::common::netns::NetNS,
        packet_plane: &CorePacketPlane,
        desired: &BTreeSet<cidr::Ipv4Cidr>,
        installed: &mut BTreeSet<cidr::Ipv4Cidr>,
        exit_ipv6_default_installed: &mut bool,
        ipv4_default_uses_exit_metric: &mut bool,
        exclude_installed: &mut BTreeSet<IpAddr>,
        ipv4_physical_default: &mut Option<PhysicalDefaultRoute>,
        ipv6_physical_default: &mut Option<PhysicalDefaultRoute>,
        local_exit_default: bool,
        added: Vec<cidr::Ipv4Cidr>,
        removed: Vec<cidr::Ipv4Cidr>,
    ) {
        let restore_public_ipv6_default = packet_plane.public_ipv6_addr().await.is_some();

        // Gate the whole batch on the interface actually being enumerable (P3b).
        //
        // Windows does not expose a freshly created WinTun adapter through
        // `GetAdaptersAddresses` synchronously, and an instance stop tears it
        // down while this task is still alive. Without the gate the batch
        // degenerates into one `NotFound` per CIDR (~32 per burst) and
        // `installed` never converges. Skipping wholesale leaves `installed`
        // untouched, so the next tick retries as soon as the adapter is back.
        if !ifcfg.interface_present(ifname) {
            tracing::warn!(
                ifname,
                added = added.len(),
                removed = removed.len(),
                "interface is not enumerable; skipping this route reconcile batch"
            );
            packet_plane.report_proxy_cidr_route_sync(
                desired,
                installed,
                local_exit_default,
                Some(format!("interface {ifname} is not enumerable yet")),
            );
            return;
        }

        let next_desired = {
            let mut next = installed.clone();
            for cidr in &removed {
                next.remove(cidr);
            }
            for cidr in &added {
                next.insert(*cidr);
            }
            next
        };
        // L2: TUN `/0` **or** desired covers an off-link peer underlay IP.
        let exclude_desired = packet_plane.underlay_exclude_ips().await;
        let needs_excludes = packet_plane.needs_underlay_excludes(&next_desired, &exclude_desired);

        if needs_excludes {
            Self::reconcile_underlay_exclude_routes(
                ifcfg,
                ifname,
                net_ns,
                packet_plane,
                true,
                &exclude_desired,
                exclude_installed,
                ipv4_physical_default,
                ipv6_physical_default,
            )
            .await;
            // Fail-closed: never install a TUN `/0` while any underlay-exclude
            // `/32` is still missing. With `/0` present and an exclude absent,
            // the traffic those excludes protect (peer tunnels, the config
            // server, STUN servers) is pulled into the TUN and black-holed —
            // the whole control plane dies and nothing self-heals. Holding
            // `/0` back keeps the underlay reachable; `/0` stays out of
            // `installed`, so the 1s retry (and `excludes_changed`) keeps
            // retrying both. Removals are never deferred: dropping a `/0` only
            // helps.
            let missing_excludes = missing_gating_underlay_excludes(
                &exclude_desired,
                exclude_installed,
                ipv4_physical_default.is_some(),
            );
            let added = if missing_excludes == 0 {
                added
            } else {
                tracing::debug!(
                    ifname,
                    missing_excludes,
                    "underlay excludes incomplete; deferring TUN default route install"
                );
                added
                    .into_iter()
                    .filter(|cidr| cidr.network_length() != 0)
                    .collect()
            };
            Self::apply_route_changes(
                ifcfg,
                ifname,
                net_ns,
                installed,
                exit_ipv6_default_installed,
                ipv4_default_uses_exit_metric,
                restore_public_ipv6_default,
                local_exit_default,
                added,
                removed,
            )
            .await;
        } else {
            Self::apply_route_changes(
                ifcfg,
                ifname,
                net_ns,
                installed,
                exit_ipv6_default_installed,
                ipv4_default_uses_exit_metric,
                restore_public_ipv6_default,
                false,
                added,
                removed,
            )
            .await;
            Self::reconcile_underlay_exclude_routes(
                ifcfg,
                ifname,
                net_ns,
                packet_plane,
                false,
                &BTreeSet::new(),
                exclude_installed,
                ipv4_physical_default,
                ipv6_physical_default,
            )
            .await;
        }

        let last_error = if desired == installed {
            None
        } else {
            Some("proxy CIDR desired set not fully installed yet".to_string())
        };
        packet_plane.report_proxy_cidr_route_sync(
            desired,
            installed,
            local_exit_default,
            last_error,
        );
    }

    /// Host-crate mirror of the installer's via: core stores plain data
    /// (`UnderlayExcludeViaMirror`) so `easytier-core` never depends back on
    /// this crate's `PhysicalDefaultRoute`.
    fn mirror_physical_default_route(
        via: Option<&PhysicalDefaultRoute>,
    ) -> Option<UnderlayExcludeViaMirror> {
        via.map(|v| UnderlayExcludeViaMirror {
            ifindex: v.ifindex,
            ifname: v.ifname.clone(),
            gateway: v.gateway,
        })
    }

    /// Publish the installer's current view after every route mutation
    /// (docs/roadmap/underlay-exclude-onlink-filter.md §4 F2, default
    /// scheme). Window: during each single `add_*_host_route().await` the
    /// published `installed` is a **subset** of the kernel — an abort landing
    /// exactly there leaves that one route unaccounted; publishing only at
    /// the end of a reconcile would widen this to the whole batch. The
    /// "publish intent first" alternative in §4 closes the window; remove
    /// tolerates NotFound either way, so transient over-reporting (e.g. a
    /// remove that later failed) is harmless.
    fn publish_underlay_exclude_state(
        packet_plane: &CorePacketPlane,
        installed: &BTreeSet<IpAddr>,
        ipv4_via: &Option<PhysicalDefaultRoute>,
        ipv6_via: &Option<PhysicalDefaultRoute>,
    ) {
        packet_plane.report_underlay_exclude_state(UnderlayExcludeState {
            installed: installed.clone(),
            ipv4_via: Self::mirror_physical_default_route(ipv4_via.as_ref()),
            ipv6_via: Self::mirror_physical_default_route(ipv6_via.as_ref()),
        });
    }

    async fn clear_underlay_exclude_routes(
        ifcfg: &impl IfConfiguerTrait,
        ifname: &str,
        net_ns: &crate::common::netns::NetNS,
        packet_plane: &CorePacketPlane,
        exclude_installed: &mut BTreeSet<IpAddr>,
        ipv4_physical_default: &mut Option<PhysicalDefaultRoute>,
        ipv6_physical_default: &mut Option<PhysicalDefaultRoute>,
    ) {
        Self::reconcile_underlay_exclude_routes(
            ifcfg,
            ifname,
            net_ns,
            packet_plane,
            false,
            &BTreeSet::new(),
            exclude_installed,
            ipv4_physical_default,
            ipv6_physical_default,
        )
        .await;
    }

    async fn reconcile_ipv4_default_metric(
        ifcfg: &impl IfConfiguerTrait,
        ifname: &str,
        net_ns: &crate::common::netns::NetNS,
        cur_proxy_cidrs: &mut BTreeSet<cidr::Ipv4Cidr>,
        ipv4_default_uses_exit_metric: &mut bool,
        local_exit_default: bool,
    ) {
        let Some(default) = cur_proxy_cidrs
            .iter()
            .copied()
            .find(|cidr| cidr.network_length() == 0)
        else {
            *ipv4_default_uses_exit_metric = false;
            return;
        };
        if *ipv4_default_uses_exit_metric == local_exit_default {
            return;
        }

        let old_cost = if *ipv4_default_uses_exit_metric {
            None
        } else {
            Some(ifcfg.specific_route_metric())
        };
        let new_cost = if local_exit_default {
            None
        } else {
            Some(ifcfg.specific_route_metric())
        };
        let old_metric = ifcfg.resolve_route_metric(0, old_cost);

        let _g = net_ns.guard();
        let remove = ifcfg
            .remove_ipv4_route(ifname, default.first_address(), 0, Some(old_metric))
            .await;
        if let Err(err) = remove
            && !route_remove_already_satisfied(&err)
        {
            tracing::warn!(
                ifname,
                ?err,
                "replace ipv4 default route metric failed on remove; will retry"
            );
            return;
        }
        // Remove succeeded (or was already gone): immediately reflect the kernel
        // state so that the retry ticker can detect the gap and re-add the route
        // if the following add call fails.
        cur_proxy_cidrs.remove(&default);
        *ipv4_default_uses_exit_metric = false;

        let add_ok = match ifcfg
            .add_ipv4_route(ifname, default.first_address(), 0, new_cost)
            .await
        {
            Ok(()) => true,
            Err(err) if route_add_already_satisfied(&err) => {
                // EEXIST may mean the *old* metric is still present. Force
                // remove any `/0` on this iface and retry once so we do not
                // mark the wrong metric as converged.
                let _ = ifcfg
                    .remove_ipv4_route(ifname, default.first_address(), 0, None)
                    .await;
                match ifcfg
                    .add_ipv4_route(ifname, default.first_address(), 0, new_cost)
                    .await
                {
                    Ok(()) => true,
                    Err(err2) if route_add_already_satisfied(&err2) => {
                        // Still present after a force-remove — likely a
                        // third-party same-prefix route. Do not mark
                        // converged; let the ticker keep retrying.
                        if should_warn_third_party_eexist() {
                            tracing::warn!(
                                ifname,
                                ?err2,
                                "replace ipv4 default route still EEXIST after force-remove; will retry (rate-limited)"
                            );
                        }
                        false
                    }
                    Err(err2) => {
                        tracing::warn!(
                            ifname,
                            ?err2,
                            "replace ipv4 default route metric failed on forced re-add; will retry"
                        );
                        false
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    ifname,
                    ?err,
                    "replace ipv4 default route metric failed on add; will retry"
                );
                false
            }
        };

        if add_ok {
            cur_proxy_cidrs.insert(default);
            *ipv4_default_uses_exit_metric = local_exit_default;
        }
    }

    async fn reconcile_exit_ipv6_default(
        ifcfg: &impl IfConfiguerTrait,
        ifname: &str,
        net_ns: &crate::common::netns::NetNS,
        cur_proxy_cidrs: &BTreeSet<cidr::Ipv4Cidr>,
        exit_ipv6_default_installed: &mut bool,
        restore_public_ipv6_default: bool,
        local_exit_default: bool,
    ) {
        let want_exit_ipv6_default = local_exit_default
            && cur_proxy_cidrs
                .iter()
                .any(|cidr| cidr.network_length() == 0);
        if want_exit_ipv6_default == *exit_ipv6_default_installed {
            return;
        }

        let _g = net_ns.guard();
        let exit_metric = ifcfg.resolve_route_metric(0, Some(EXIT_IPV6_DEFAULT_METRIC));
        if want_exit_ipv6_default {
            // Distinct low metric so this wins over the public-provider `::/0`
            // (metric 5) without deleting it; remove targets this metric only.
            match ifcfg
                .add_ipv6_route(
                    ifname,
                    Ipv6Addr::UNSPECIFIED,
                    0,
                    Some(EXIT_IPV6_DEFAULT_METRIC),
                )
                .await
            {
                Ok(()) => *exit_ipv6_default_installed = true,
                Err(err) if route_add_already_satisfied(&err) => {
                    *exit_ipv6_default_installed = true;
                }
                Err(err) => tracing::warn!(
                    ifname,
                    ?err,
                    "add IPv6 default route for exit node failed; will retry"
                ),
            }
            return;
        }

        // Remove only the exit IPv6 default; leave the public-provider `::/0`.
        if let Err(err) = ifcfg
            .remove_ipv6_route(ifname, Ipv6Addr::UNSPECIFIED, 0, Some(exit_metric))
            .await
            && !route_remove_already_satisfied(&err)
        {
            tracing::warn!(
                ifname,
                ?err,
                "remove IPv6 default route for exit node failed; will retry"
            );
            return;
        }
        // Remove succeeded or was already gone: update state and optionally restore
        // the public IPv6 default route if the exit path had been the only writer.
        *exit_ipv6_default_installed = false;
        if restore_public_ipv6_default
            && let Err(err) = ifcfg
                .add_ipv6_route(
                    ifname,
                    Ipv6Addr::UNSPECIFIED,
                    0,
                    Some(PUBLIC_IPV6_DEFAULT_METRIC),
                )
                .await
            && !route_add_already_satisfied(&err)
        {
            tracing::warn!(
                ifname,
                ?err,
                "failed to restore public IPv6 default route after removing exit default"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn reconcile_underlay_exclude_routes(
        ifcfg: &impl IfConfiguerTrait,
        tun_ifname: &str,
        net_ns: &crate::common::netns::NetNS,
        packet_plane: &CorePacketPlane,
        enable_excludes: bool,
        desired: &BTreeSet<IpAddr>,
        installed: &mut BTreeSet<IpAddr>,
        ipv4_via: &mut Option<PhysicalDefaultRoute>,
        ipv6_via: &mut Option<PhysicalDefaultRoute>,
    ) {
        if !enable_excludes {
            let _g = net_ns.guard();
            Self::remove_installed_exclude_routes(
                ifcfg,
                installed,
                ipv4_via.as_ref(),
                ipv6_via.as_ref(),
            )
            .await;
            if installed.is_empty() {
                *ipv4_via = None;
                *ipv6_via = None;
            }
            Self::publish_underlay_exclude_state(packet_plane, installed, ipv4_via, ipv6_via);
            return;
        }

        // Always re-resolve the physical default so a gateway/ifindex change
        // while exit stays on does not leave /32s pinned to a stale next hop.
        let (fresh_v4, fresh_v6) = {
            let _g = net_ns.guard();
            let v4 = match ifcfg.find_ipv4_physical_default(tun_ifname).await {
                Ok(route) => route,
                Err(err) => {
                    tracing::warn!(
                        tun_ifname,
                        ?err,
                        "failed to discover IPv4 physical default for underlay excludes"
                    );
                    None
                }
            };
            let v6 = match ifcfg.find_ipv6_physical_default(tun_ifname).await {
                Ok(route) => route,
                Err(err) => {
                    tracing::warn!(
                        tun_ifname,
                        ?err,
                        "failed to discover IPv6 physical default for underlay excludes"
                    );
                    None
                }
            };
            (v4, v6)
        };

        let v4_changed = ipv4_via.as_ref() != fresh_v4.as_ref();
        let v6_changed = ipv6_via.as_ref() != fresh_v6.as_ref();
        if v4_changed || v6_changed {
            let _g = net_ns.guard();
            let stale: Vec<_> = installed
                .iter()
                .copied()
                .filter(|ip| match ip {
                    IpAddr::V4(_) => v4_changed,
                    IpAddr::V6(_) => v6_changed,
                })
                .collect();
            for ip in stale {
                let result = match ip {
                    IpAddr::V4(v4) => {
                        if let Some(via) = ipv4_via.as_ref() {
                            ifcfg.remove_ipv4_host_route(v4, via).await
                        } else {
                            Ok(())
                        }
                    }
                    IpAddr::V6(v6) => {
                        if let Some(via) = ipv6_via.as_ref() {
                            ifcfg.remove_ipv6_host_route(v6, via).await
                        } else {
                            Ok(())
                        }
                    }
                };
                match result {
                    Ok(()) => {
                        installed.remove(&ip);
                    }
                    Err(err) if route_remove_already_satisfied(&err) => {
                        installed.remove(&ip);
                    }
                    Err(err) => tracing::warn!(
                        ?ip,
                        ?err,
                        "remove stale underlay exclude after physical default change failed; will retry"
                    ),
                }
            }
            // Only switch next-hop after the old host routes for that family are gone;
            // otherwise later removes/adds would target the wrong via.
            if v4_changed && !installed.iter().any(|ip| matches!(ip, IpAddr::V4(_))) {
                *ipv4_via = fresh_v4;
            }
            if v6_changed && !installed.iter().any(|ip| matches!(ip, IpAddr::V6(_))) {
                *ipv6_via = fresh_v6;
            }
            // Via switched: republish so the snapshot matches the via that
            // will be used for the next round of adds/removes.
            Self::publish_underlay_exclude_state(packet_plane, installed, ipv4_via, ipv6_via);
        }

        let to_remove: Vec<_> = installed.difference(desired).copied().collect();
        let to_add: Vec<_> = desired.difference(installed).copied().collect();
        let _g = net_ns.guard();
        for ip in to_remove {
            let result = match ip {
                IpAddr::V4(v4) => {
                    if let Some(via) = ipv4_via.as_ref() {
                        ifcfg.remove_ipv4_host_route(v4, via).await
                    } else {
                        Ok(())
                    }
                }
                IpAddr::V6(v6) => {
                    if let Some(via) = ipv6_via.as_ref() {
                        ifcfg.remove_ipv6_host_route(v6, via).await
                    } else {
                        Ok(())
                    }
                }
            };
            match result {
                Ok(()) => {
                    installed.remove(&ip);
                    Self::publish_underlay_exclude_state(
                        packet_plane,
                        installed,
                        ipv4_via,
                        ipv6_via,
                    );
                }
                Err(err) if route_remove_already_satisfied(&err) => {
                    installed.remove(&ip);
                    Self::publish_underlay_exclude_state(
                        packet_plane,
                        installed,
                        ipv4_via,
                        ipv6_via,
                    );
                }
                Err(err) => tracing::warn!(
                    ?ip,
                    ?err,
                    "remove underlay exclude host route failed; will retry"
                ),
            }
        }
        for ip in to_add {
            let result = match ip {
                IpAddr::V4(v4) => {
                    let Some(via) = ipv4_via.as_ref() else {
                        tracing::warn!(
                            ?ip,
                            "skip underlay IPv4 exclude; no physical default route"
                        );
                        continue;
                    };
                    ifcfg.add_ipv4_host_route(v4, via, Some(1)).await
                }
                IpAddr::V6(v6) => {
                    let Some(via) = ipv6_via.as_ref() else {
                        // Common on IPv4-only desktops; do not warn every tick.
                        tracing::debug!(
                            ?ip,
                            "skip underlay IPv6 exclude; no physical default route"
                        );
                        continue;
                    };
                    ifcfg.add_ipv6_host_route(v6, via, Some(1)).await
                }
            };
            match result {
                Ok(()) => {
                    installed.insert(ip);
                    Self::publish_underlay_exclude_state(
                        packet_plane,
                        installed,
                        ipv4_via,
                        ipv6_via,
                    );
                }
                Err(err) if route_add_already_satisfied(&err) => {
                    installed.insert(ip);
                    Self::publish_underlay_exclude_state(
                        packet_plane,
                        installed,
                        ipv4_via,
                        ipv6_via,
                    );
                }
                Err(err) => tracing::warn!(
                    ?ip,
                    ?err,
                    "add underlay exclude host route failed; will retry"
                ),
            }
        }
    }

    async fn remove_installed_exclude_routes(
        ifcfg: &impl IfConfiguerTrait,
        installed: &mut BTreeSet<IpAddr>,
        ipv4_via: Option<&PhysicalDefaultRoute>,
        ipv6_via: Option<&PhysicalDefaultRoute>,
    ) {
        for ip in installed.iter().copied().collect::<Vec<_>>() {
            let result = match ip {
                IpAddr::V4(v4) => {
                    if let Some(via) = ipv4_via {
                        ifcfg.remove_ipv4_host_route(v4, via).await
                    } else {
                        Ok(())
                    }
                }
                IpAddr::V6(v6) => {
                    if let Some(via) = ipv6_via {
                        ifcfg.remove_ipv6_host_route(v6, via).await
                    } else {
                        Ok(())
                    }
                }
            };
            match result {
                Ok(()) => {
                    installed.remove(&ip);
                }
                Err(err) if route_remove_already_satisfied(&err) => {
                    installed.remove(&ip);
                }
                Err(err) => tracing::warn!(
                    ?ip,
                    ?err,
                    "remove underlay exclude host route failed; will retry"
                ),
            }
        }
    }

    async fn apply_public_ipv6_route_changes(
        ifcfg: &impl IfConfiguerTrait,
        ifname: &str,
        net_ns: &crate::common::netns::NetNS,
        cur_routes: &mut BTreeSet<cidr::Ipv6Inet>,
        added: Vec<cidr::Ipv6Inet>,
        removed: Vec<cidr::Ipv6Inet>,
    ) {
        for route in removed {
            if !cur_routes.contains(&route) {
                continue;
            }
            let _g = net_ns.guard();
            let ret = ifcfg
                .remove_ipv6_route(ifname, route.address(), route.network_length(), None)
                .await;
            if ret.is_err() {
                let err = ret.err().unwrap();
                if route_remove_already_satisfied(&err) {
                    cur_routes.remove(&route);
                    continue;
                }
                tracing::warn!(route = ?route, err = ?err, "remove public ipv6 route failed; will retry");
                continue;
            }
            cur_routes.remove(&route);
        }

        for route in added {
            if cur_routes.contains(&route) {
                continue;
            }
            let _g = net_ns.guard();
            let ret = ifcfg
                .add_ipv6_route(ifname, route.address(), route.network_length(), None)
                .await;
            if let Err(err) = ret {
                if route_add_already_satisfied(&err) {
                    cur_routes.insert(route);
                } else {
                    tracing::warn!(route = ?route, err = ?err, "add public ipv6 route failed; will retry");
                }
            } else {
                cur_routes.insert(route);
            }
        }
    }

    async fn run_proxy_cidrs_route_updater(&mut self) -> Result<(), Error> {
        let packet_plane = self.packet_plane.clone();
        let global_ctx = self.global_ctx.clone();
        let net_ns = self.global_ctx.net_ns.clone();
        let nic = self.nic.lock().await;
        let ifcfg = nic.get_ifcfg();
        let ifname = nic.ifname().to_owned();
        let mut event_receiver = global_ctx.subscribe();

        self.tasks.spawn(async move {
            let mut installed = BTreeSet::<cidr::Ipv4Cidr>::new();
            let mut exit_ipv6_default_installed = false;
            let mut ipv4_default_uses_exit_metric = false;
            let mut exclude_installed = BTreeSet::<IpAddr>::new();
            let mut ipv4_physical_default: Option<PhysicalDefaultRoute> = None;
            let mut ipv6_physical_default: Option<PhysicalDefaultRoute> = None;

            // Seed L1 prune holes before the first desired-set collect so
            // overlapping proxy CIDRs are never installed unpruned at startup.
            {
                let nets = crate::common::network::collect_local_ipv4_networks(
                    net_ns.clone(),
                    Some(ifname.as_str()),
                )
                .await;
                packet_plane.set_local_ipv4_networks(nets);
            }
            const LOCAL_NET_REFRESH: Duration = Duration::from_secs(5);
            let mut next_local_net_refresh = Instant::now() + LOCAL_NET_REFRESH;

            let Some(diff) = packet_plane.proxy_cidr_diff(&installed).await else {
                tracing::error!("proxy CIDR monitor host is unavailable");
                return;
            };
            let mut desired = diff.current;
            let mut desired_local_exit_default = diff.local_exit_default;

            Self::sync_proxy_cidrs_with_underlay_excludes(
                &ifcfg,
                &ifname,
                &net_ns,
                &packet_plane,
                &desired,
                &mut installed,
                &mut exit_ipv6_default_installed,
                &mut ipv4_default_uses_exit_metric,
                &mut exclude_installed,
                &mut ipv4_physical_default,
                &mut ipv6_physical_default,
                desired_local_exit_default,
                diff.added,
                diff.removed,
            )
            .await;

            let mut retry = tokio::time::interval(Duration::from_secs(1));
            retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            retry.tick().await;
            let underlay_exclude_wake = packet_plane.underlay_exclude_wake();

            loop {
                tokio::select! {
                    _ = underlay_exclude_wake.notified() => {
                        // DirectConnector noted dial candidates — pin /32 before
                        // connect races a covering proxy CIDR (LAN multi-home).
                        let underlay_ips = packet_plane.underlay_exclude_ips().await;
                        let needs_excludes = packet_plane
                            .needs_underlay_excludes(&desired, &underlay_ips)
                            || installed.iter().any(|c| c.network_length() == 0);
                        let exclude_desired = if needs_excludes {
                            underlay_ips
                        } else {
                            BTreeSet::new()
                        };
                        Self::reconcile_underlay_exclude_routes(
                            &ifcfg,
                            &ifname,
                            &net_ns,
                            &packet_plane,
                            needs_excludes,
                            &exclude_desired,
                            &mut exclude_installed,
                            &mut ipv4_physical_default,
                            &mut ipv6_physical_default,
                        )
                        .await;
                        packet_plane.notify_underlay_exclude_reconciled();
                    }
                    event = event_receiver.recv() => {
                        let event = match event {
                            Ok(event) => event,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                tracing::debug!("event bus closed, stopping proxy_cidrs route updater");
                                break;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                tracing::warn!(
                                    "event bus lagged in proxy_cidrs route updater, doing full sync"
                                );
                                event_receiver = event_receiver.resubscribe();
                                let Some(diff) = packet_plane.proxy_cidr_diff(&installed).await
                                else {
                                    tracing::error!("proxy CIDR monitor host is unavailable");
                                    Self::clear_underlay_exclude_routes(
                                        &ifcfg,
                                        &ifname,
                                        &net_ns,
                                        &packet_plane,
                                        &mut exclude_installed,
                                        &mut ipv4_physical_default,
                                        &mut ipv6_physical_default,
                                    )
                                    .await;
                                    return;
                                };
                                desired = diff.current.clone();
                                desired_local_exit_default = diff.local_exit_default;
                                GlobalCtxEvent::ProxyCidrsUpdated(
                                    diff.added,
                                    diff.removed,
                                    diff.local_exit_default,
                                )
                            }
                        };

                        if let GlobalCtxEvent::ProxyCidrsUpdated(
                            added,
                            removed,
                            local_exit_default,
                        ) = event
                        {
                            for cidr in &removed {
                                desired.remove(cidr);
                            }
                            desired.extend(added.iter().copied());
                            desired_local_exit_default = local_exit_default;

                            Self::sync_proxy_cidrs_with_underlay_excludes(
                                &ifcfg,
                                &ifname,
                                &net_ns,
                                &packet_plane,
                                &desired,
                                &mut installed,
                                &mut exit_ipv6_default_installed,
                                &mut ipv4_default_uses_exit_metric,
                                &mut exclude_installed,
                                &mut ipv4_physical_default,
                                &mut ipv6_physical_default,
                                desired_local_exit_default,
                                added,
                                removed,
                            )
                            .await;
                        }
                    }
                    _ = retry.tick() => {
                        if Instant::now() >= next_local_net_refresh {
                            let nets = crate::common::network::collect_local_ipv4_networks(
                                net_ns.clone(),
                                Some(ifname.as_str()),
                            )
                            .await;
                            packet_plane.set_local_ipv4_networks(nets);
                            next_local_net_refresh = Instant::now() + LOCAL_NET_REFRESH;
                        }
                        // L2 gate: `/0` **or** desired covers off-link underlay peer.
                        // One underlay snapshot per tick — gate and exclude share it.
                        let underlay_ips = packet_plane.underlay_exclude_ips().await;
                        let needs_excludes = packet_plane
                            .needs_underlay_excludes(&desired, &underlay_ips)
                            || installed.iter().any(|c| c.network_length() == 0);
                        if !needs_excludes && exclude_installed.is_empty() {
                            let added =
                                desired.difference(&installed).copied().collect::<Vec<_>>();
                            let removed =
                                installed.difference(&desired).copied().collect::<Vec<_>>();
                            if added.is_empty()
                                && removed.is_empty()
                                && !exit_ipv6_default_installed
                                && !ipv4_default_uses_exit_metric
                            {
                                continue;
                            }
                            Self::sync_proxy_cidrs_with_underlay_excludes(
                                &ifcfg,
                                &ifname,
                                &net_ns,
                                &packet_plane,
                                &desired,
                                &mut installed,
                                &mut exit_ipv6_default_installed,
                                &mut ipv4_default_uses_exit_metric,
                                &mut exclude_installed,
                                &mut ipv4_physical_default,
                                &mut ipv6_physical_default,
                                false,
                                added,
                                removed,
                            )
                            .await;
                            continue;
                        }

                        let exclude_desired = if needs_excludes {
                            underlay_ips
                        } else {
                            BTreeSet::new()
                        };
                        let excludes_changed = exclude_desired != exclude_installed;
                        let added = desired.difference(&installed).copied().collect::<Vec<_>>();
                        let removed = installed.difference(&desired).copied().collect::<Vec<_>>();
                        let has_default =
                            installed.iter().any(|cidr| cidr.network_length() == 0);
                        let want_exit_default = desired_local_exit_default && has_default;
                        if added.is_empty()
                            && removed.is_empty()
                            && !excludes_changed
                            && exit_ipv6_default_installed == want_exit_default
                            && ipv4_default_uses_exit_metric == want_exit_default
                        {
                            continue;
                        }
                        Self::sync_proxy_cidrs_with_underlay_excludes(
                            &ifcfg,
                            &ifname,
                            &net_ns,
                            &packet_plane,
                            &desired,
                            &mut installed,
                            &mut exit_ipv6_default_installed,
                            &mut ipv4_default_uses_exit_metric,
                            &mut exclude_installed,
                            &mut ipv4_physical_default,
                            &mut ipv6_physical_default,
                            desired_local_exit_default,
                            added,
                            removed,
                        )
                        .await;
                    }
                }
            }

            Self::clear_underlay_exclude_routes(
                &ifcfg,
                &ifname,
                &net_ns,
                &packet_plane,
                &mut exclude_installed,
                &mut ipv4_physical_default,
                &mut ipv6_physical_default,
            )
            .await;
        });

        Ok(())
    }

    async fn run_public_ipv6_route_updater(&mut self) -> Result<(), Error> {
        let packet_plane = self.packet_plane.clone();
        let global_ctx = self.global_ctx.clone();
        let net_ns = self.global_ctx.net_ns.clone();
        let nic = self.nic.lock().await;
        let ifcfg = nic.get_ifcfg();
        let ifname = nic.ifname().to_owned();
        let mut event_receiver = global_ctx.subscribe();

        self.tasks.spawn(async move {
            let mut cur_routes = BTreeSet::<cidr::Ipv6Inet>::new();
            let initial_routes = packet_plane.public_ipv6_routes().await;
            let initial_added = initial_routes.iter().copied().collect::<Vec<_>>();
            Self::apply_public_ipv6_route_changes(
                &ifcfg,
                &ifname,
                &net_ns,
                &mut cur_routes,
                initial_added,
                Vec::new(),
            )
            .await;

            loop {
                let event = match event_receiver.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        event_receiver = event_receiver.resubscribe();
                        let latest = packet_plane.public_ipv6_routes().await;
                        let added = latest.difference(&cur_routes).copied().collect::<Vec<_>>();
                        let removed = cur_routes.difference(&latest).copied().collect::<Vec<_>>();
                        GlobalCtxEvent::PublicIpv6RoutesUpdated(added, removed)
                    }
                };

                let (added, removed) = match event {
                    GlobalCtxEvent::PublicIpv6RoutesUpdated(added, removed) => (added, removed),
                    _ => continue,
                };

                Self::apply_public_ipv6_route_changes(
                    &ifcfg,
                    &ifname,
                    &net_ns,
                    &mut cur_routes,
                    added,
                    removed,
                )
                .await;
            }
        });

        Ok(())
    }

    async fn run_public_ipv6_addr_updater(&mut self) -> Result<(), Error> {
        let packet_plane = self.packet_plane.clone();
        let global_ctx = self.global_ctx.clone();
        let nic = self.nic.clone();
        let mut event_receiver = global_ctx.subscribe();

        self.tasks.spawn(async move {
            let mut current_addr = packet_plane.public_ipv6_addr().await;
            if let Some(addr) = current_addr {
                let nic = nic.lock().await;
                if let Err(err) = nic.link_up().await {
                    tracing::warn!(?err, "failed to bring public ipv6 nic link up");
                }
                if let Err(err) = nic.add_ipv6(addr.address(), addr.network_length() as i32).await {
                    tracing::warn!(addr = ?addr, ?err, "failed to add public ipv6 address");
                }
                if let Err(err) = nic
                    .add_ipv6_route_with_cost(
                        Ipv6Addr::UNSPECIFIED,
                        0,
                        Some(PUBLIC_IPV6_DEFAULT_METRIC),
                    )
                    .await
                {
                    tracing::warn!(route = %Ipv6Addr::UNSPECIFIED, prefix = 0, ?err, "failed to add default public ipv6 route");
                }
            }

            loop {
                let event = match event_receiver.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        event_receiver = event_receiver.resubscribe();
                        let latest = packet_plane.public_ipv6_addr().await;
                        GlobalCtxEvent::PublicIpv6Changed(current_addr, latest)
                    }
                };

                let (old, new) = match event {
                    GlobalCtxEvent::PublicIpv6Changed(old, new) => (old, new),
                    _ => continue,
                };

                current_addr = new;
                let nic = nic.lock().await;
                if let Err(err) = nic.link_up().await {
                    tracing::warn!(?err, "failed to bring public ipv6 nic link up");
                }
                if let Some(old) = old {
                    if let Err(err) = nic
                        .remove_ipv6_route(
                            Ipv6Addr::UNSPECIFIED,
                            0,
                            Some(nic.resolve_route_metric(0, Some(PUBLIC_IPV6_DEFAULT_METRIC))),
                        )
                        .await
                    {
                        tracing::warn!(route = %Ipv6Addr::UNSPECIFIED, prefix = 0, ?err, "failed to remove default public ipv6 route");
                    }
                    if let Err(err) = nic.remove_ipv6(Some(old)).await {
                        tracing::warn!(addr = ?old, ?err, "failed to remove old public ipv6 address");
                    }
                }
                if let Some(new) = new {
                    if let Err(err) = nic.add_ipv6(new.address(), new.network_length() as i32).await
                    {
                        tracing::warn!(addr = ?new, ?err, "failed to add public ipv6 address");
                    }
                    if let Err(err) = nic
                        .add_ipv6_route_with_cost(
                            Ipv6Addr::UNSPECIFIED,
                            0,
                            Some(PUBLIC_IPV6_DEFAULT_METRIC),
                        )
                        .await
                    {
                        tracing::warn!(route = %Ipv6Addr::UNSPECIFIED, prefix = 0, ?err, "failed to add default public ipv6 route");
                    }
                }
            }
        });

        Ok(())
    }

    pub async fn run(
        &mut self,
        ipv4_addr: Option<cidr::Ipv4Inet>,
        ipv6_addr: Option<cidr::Ipv6Inet>,
    ) -> Result<(), Error> {
        let tunnel = {
            let mut nic = self.nic.lock().await;
            match nic.create_dev().await {
                Ok(ret) => {
                    #[cfg(target_os = "windows")]
                    {
                        let dev_name = self.global_ctx.get_flags().dev_name;
                        let _ = RegistryManager::reg_change_catrgory_in_profile(&dev_name);
                    }

                    #[cfg(any(
                        all(target_os = "macos", not(feature = "macos-ne")),
                        target_os = "freebsd"
                    ))]
                    {
                        // remove the 10.0.0.0/24 route (which is added by rust-tun by default)
                        let _ = nic
                            .ifcfg
                            .remove_ipv4_route(nic.ifname(), "10.0.0.0".parse().unwrap(), 24, None)
                            .await;
                    }

                    self.global_ctx
                        .set_tun_device_ready(nic.ifname().to_string());
                    ret
                }
                Err(err) => {
                    self.global_ctx.set_tun_device_error(err.to_string());
                    return Err(err);
                }
            }
        };

        let (stream, sink) = tunnel.split();

        self.do_forward_nic_to_peers_task(stream)?;
        self.do_forward_peers_to_nic(sink);

        // Assign IPv4 address if provided
        if let Some(ipv4_addr) = ipv4_addr {
            self.assign_ipv4_to_tun_device(ipv4_addr).await?;
            #[cfg(all(target_os = "windows", feature = "proxy-packet"))]
            self.start_windows_udp_broadcast_relay(ipv4_addr);
        }

        // Assign IPv6 address if provided
        if let Some(ipv6_addr) = ipv6_addr {
            self.assign_ipv6_to_tun_device(ipv6_addr).await?;
        }

        self.run_proxy_cidrs_route_updater().await?;
        self.run_public_ipv6_route_updater().await?;
        // Keep the updater running so runtime config patches can enable auto mode
        // without recreating the NIC.
        self.run_public_ipv6_addr_updater().await?;

        Ok(())
    }

    #[cfg(mobile)]
    pub async fn run_for_mobile(&mut self, tun_fd: std::os::fd::RawFd) -> Result<(), Error> {
        // Do not emit TunDeviceError here: `tun_mobile` may retry transient
        // attach races (R7) and only surfaces a final failure to the GUI.
        let tunnel = {
            let mut nic = self.nic.lock().await;
            let ret = nic.create_dev_for_mobile(tun_fd).await?;
            self.global_ctx
                .set_tun_device_ready(nic.ifname().to_string());
            ret
        };

        let (stream, sink) = tunnel.split();

        self.do_forward_nic_to_peers_task(stream)?;
        self.do_forward_peers_to_nic(sink);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, net::IpAddr};

    use crate::common::{error::Error, global_ctx::tests::get_mock_global_ctx};

    use super::{VirtualNic, missing_gating_underlay_excludes};

    fn ips(list: &[&str]) -> BTreeSet<IpAddr> {
        list.iter().map(|s| s.parse().unwrap()).collect()
    }

    #[test]
    fn missing_gating_underlay_excludes_ignores_ipv6_and_requires_ipv4() {
        let desired = ips(&["1.1.1.1", "2.2.2.2", "2606:4700::1111"]);
        let installed = ips(&["1.1.1.1", "2606:4700::1111"]);

        // 2.2.2.2 is still missing → one blocking IPv4 exclude.
        assert_eq!(
            missing_gating_underlay_excludes(&desired, &installed, true),
            1
        );

        // The IPv6 address is irrelevant to the IPv4 `/0` gate: even with no
        // IPv6 exclude installed, the IPv4 excludes alone decide readiness.
        let installed_v4 = ips(&["1.1.1.1", "2.2.2.2"]);
        assert_eq!(
            missing_gating_underlay_excludes(&desired, &installed_v4, true),
            0
        );

        // No physical IPv4 default → reconcile installs no excludes; do not
        // block the TUN `/0` forever waiting for them.
        assert_eq!(
            missing_gating_underlay_excludes(&desired, &installed, false),
            0
        );
    }

    async fn run_test_helper() -> Result<VirtualNic, Error> {
        let mut dev = VirtualNic::new(get_mock_global_ctx());
        let _tunnel = dev.create_dev().await?;

        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

        dev.link_up().await?;
        dev.remove_ip(None).await?;
        dev.add_ip("10.144.111.1".parse().unwrap(), 24).await?;
        Ok(dev)
    }

    #[tokio::test]
    async fn tun_test() {
        let _dev = run_test_helper().await.unwrap();

        // let mut stream = nic.pin_recv_stream();
        // while let Some(item) = stream.next().await {
        //     println!("item: {:?}", item);
        // }

        // let framed = dev.into_framed();
        // let (mut s, mut b) = framed.split();
        // loop {
        //     let tmp = b.next().await.unwrap().unwrap();
        //     let tmp = EthernetPacket::new(tmp.get_bytes());
        //     println!("ret: {:?}", tmp.unwrap());
        // }
    }
}
