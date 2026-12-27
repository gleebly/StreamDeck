use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use streamdeck_proto::packet::MAX_DISCOVER_ENDPOINTS;

/// How often local interfaces are re-checked without touching the router.
const LOCAL_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// How often UPnP port mapping is renewed with the router.
const UPNP_REFRESH_INTERVAL: Duration = Duration::from_secs(20 * 60);

/// Discovers and refreshes LAN, Tailscale, ZeroTier, global IPv6 and UPnP endpoints.
#[derive(Clone)]
pub struct HostEndpoints {
    inner: Arc<RwLock<EndpointSnapshot>>,
}

#[derive(Default)]
struct EndpointSnapshot {
    endpoints: Vec<SocketAddr>,
    zerotier: ZeroTierSubnets,
}

// Pairing and the browser use the same live snapshot as native streaming.
static LOCAL_ENDPOINTS: RwLock<Option<HostEndpoints>> = RwLock::new(None);

impl HostEndpoints {
    pub fn none() -> Self {
        Self { inner: Arc::default() }
    }

    pub fn start_background_discovery(port: u16) -> Self {
        // Discover local paths before serving requests. Router UPnP runs on the discovery thread.
        let initial = LocalEndpoints::detect().assemble(port, None);
        log::info!("Initial host endpoints: {:?}", initial.endpoints);
        let last_logged = initial.endpoints.clone();
        let endpoints = Self { inner: Arc::new(RwLock::new(initial)) };
        *LOCAL_ENDPOINTS.write().unwrap() = Some(endpoints.clone());
        let inner_bg = Arc::clone(&endpoints.inner);

        std::thread::Builder::new()
            .name("ds-net-disc".into())
            .spawn(move || {
                let mut last_logged = last_logged;
                let mut last_upnp_at: Option<Instant> = None;
                let mut last_upnp_lan: Option<Ipv4Addr> = None;
                let mut cached_upnp_v4: Option<Ipv4Addr> = None;
                let mut logged_first_upnp = false;

                loop {
                    let local = LocalEndpoints::detect();
                    let lan = local.lan_v4;
                    let need_upnp = last_upnp_at.is_none_or(|t| t.elapsed() >= UPNP_REFRESH_INTERVAL)
                        || lan != last_upnp_lan;
                    if need_upnp {
                        cached_upnp_v4 = lan.and_then(|ip| try_upnp_map(ip, port));
                        last_upnp_at = Some(Instant::now());
                        last_upnp_lan = lan;
                    }
                    let updated = local.assemble(port, cached_upnp_v4);

                    if updated.endpoints != last_logged || !logged_first_upnp {
                        log::info!("Live advertised host endpoints (incl. UPnP check): {:?}", updated.endpoints);
                        last_logged = updated.endpoints.clone();
                        logged_first_upnp = true;
                    }
                    *inner_bg.write().unwrap() = updated;
                    std::thread::sleep(LOCAL_REFRESH_INTERVAL);
                }
            })
            .ok();

        endpoints
    }

    pub fn snapshot(&self) -> Vec<SocketAddr> {
        self.inner.read().unwrap().endpoints.clone()
    }

    pub fn is_overlay_ip(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        let tailscale = match ip {
            IpAddr::V4(v4) => is_cgnat(v4),
            IpAddr::V6(v6) => is_tailscale_v6(v6),
        };
        tailscale || self.inner.read().unwrap().zerotier.contains(ip)
    }

    pub fn is_local_peer(&self, ip: IpAddr) -> bool {
        is_private_peer(ip) || self.is_overlay_ip(ip)
    }
}

pub(crate) fn is_private_peer(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local() || is_cgnat(v4),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

pub(crate) fn is_local_peer(ip: IpAddr) -> bool {
    is_private_peer(ip) || is_ip_in_local_zerotier(ip)
}

pub(crate) fn is_ip_in_local_zerotier(ip: IpAddr) -> bool {
    LOCAL_ENDPOINTS.read().unwrap().as_ref().is_some_and(|host| {
        host.inner.read().unwrap().zerotier.contains(ip.to_canonical())
    })
}

#[cfg(any(target_os = "linux", target_os = "windows", test))]
pub(crate) fn is_zerotier_iface(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.starts_with("zt") || low.contains("zerotier")
}

#[cfg(any(target_os = "linux", target_os = "windows", test))]
pub(crate) fn is_tailscale_iface(name: &str) -> bool {
    name.to_ascii_lowercase().contains("tailscale")
}

#[cfg(any(target_os = "linux", target_os = "windows", test))]
pub(crate) fn is_vpn_iface(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    if is_tailscale_iface(&low) || is_zerotier_iface(&low) {
        return false;
    }
    low.starts_with("wg")
        || low.contains("mullvad")
        || low.starts_with("tun")
        || low.starts_with("tap")
        || low.starts_with("nordlynx")
        || low.starts_with("proton")
        || low.starts_with("ppp")
        || low.starts_with("utun")
        || low.starts_with("ipsec")
        || low.contains("wireguard")
}

#[cfg(any(target_os = "linux", target_os = "windows", test))]
fn is_virtual_non_lan_iface(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    is_tailscale_iface(&low)
        || is_zerotier_iface(&low)
        || is_vpn_iface(&low)
        || low.starts_with("docker")
        || low.starts_with("br-")
        || low.starts_with("veth")
        || low.starts_with("virbr")
        || low.starts_with("podman")
        || low.starts_with("cni")
        || low.starts_with("flannel")
        || low.starts_with("kube")
}

#[derive(Default)]
struct ZeroTierSubnets {
    v4: Vec<(u32, u32)>,
    v6: Vec<(u128, u128)>,
}

impl ZeroTierSubnets {
    fn contains(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => self.v4.iter().any(|&(net, mask)| u32::from(v4) & mask == net),
            IpAddr::V6(v6) => self.v6.iter().any(|&(net, mask)| u128::from(v6) & mask == net),
        }
    }
}

#[derive(Default)]
struct ZeroTierAddrs {
    v4: Vec<Ipv4Addr>,
    v6: Vec<Ipv6Addr>,
    subnets: ZeroTierSubnets,
}

impl ZeroTierAddrs {
    fn add(&mut self, ip: IpAddr, prefix_len: Option<u32>) {
        if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
            return;
        }
        match ip {
            IpAddr::V4(v4) if !v4.is_link_local() => {
                if !self.v4.contains(&v4) {
                    self.v4.push(v4);
                }
                if let Some(mask) = prefix_len.map(ipv4_mask).filter(|&mask| mask != 0) {
                    let subnet = (u32::from(v4) & mask, mask);
                    if !self.subnets.v4.contains(&subnet) {
                        self.subnets.v4.push(subnet);
                    }
                }
            }
            IpAddr::V6(v6) if !v6.is_unicast_link_local() && v6.to_ipv4_mapped().is_none() => {
                if !self.v6.contains(&v6) {
                    self.v6.push(v6);
                }
                let mask = !u128::MAX.checked_shr(prefix_len.unwrap_or(64)).unwrap_or(0);
                let subnet = (u128::from(v6) & mask, mask);
                if mask != 0 && !self.subnets.v6.contains(&subnet) {
                    self.subnets.v6.push(subnet);
                }
            }
            _ => {}
        }
    }
}

fn is_cgnat(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0xC0) == 64 // 100.64.0.0/10
}

#[cfg(target_os = "linux")]
fn is_public_v4(ip: Ipv4Addr) -> bool {
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_unspecified()
        && !is_cgnat(ip)
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    // Global unicast IPv6 (2000::/3): excludes loopback, link-local, ULA/Tailscale, multicast, and IPv4-mapped.
    (seg0 & 0xe000) == 0x2000
}

fn is_tailscale_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    // Tailscale's fixed ULA prefix fd7a:115c:a1e0::/48.
    s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
}

fn clean_cmd(prog: &str) -> Command {
    let mut cmd = Command::new(prog);
    cmd.env_remove("LD_LIBRARY_PATH").env_remove("LD_PRELOAD");
    cmd
}

/// Extracts Tailscale IPv4 (`100.64.0.0/10` on a `tailscale*` interface) and Tailscale IPv6
/// (`fd7a:115c:a1e0::/48`) from a list of `(interface_name, ip)` pairs.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn classify_tailscale_addrs(addrs: &[InterfaceAddr]) -> (Vec<Ipv4Addr>, Vec<Ipv6Addr>) {
    let mut ts_v4 = Vec::new();
    let mut ts_v6 = Vec::new();
    for addr in addrs {
        match addr.ip {
            IpAddr::V4(v4) if is_cgnat(v4) && is_tailscale_iface(&addr.name) && !ts_v4.contains(&v4) => {
                ts_v4.push(v4);
            }
            IpAddr::V6(v6) if is_tailscale_v6(v6) && !ts_v6.contains(&v6) => {
                ts_v6.push(v6);
            }
            _ => {}
        }
    }
    (ts_v4, ts_v6)
}

fn ipv4_mask(prefix_len: u32) -> u32 {
    !u32::MAX.checked_shr(prefix_len).unwrap_or(0)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
struct InterfaceAddr {
    name: String,
    ip: IpAddr,
    v4_mask: Option<u32>,
    #[cfg(target_os = "windows")]
    v6_prefix_len: Option<u32>,
}

#[cfg(target_os = "linux")]
fn interface_addrs_with_masks() -> Vec<InterfaceAddr> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `head` is a valid out-pointer; on success getifaddrs allocates a list freed once below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = head;
    while !cursor.is_null() {
        // SAFETY: `cursor` points to a node owned by `head`, valid until `freeifaddrs`.
        let ifa = unsafe { &*cursor };
        cursor = ifa.ifa_next;
        let up = ifa.ifa_flags & (libc::IFF_UP as libc::c_uint) != 0;
        if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() || !up {
            continue;
        }
        // SAFETY: non-null `ifa_addr` and NUL-terminated `ifa_name` live as long as the list.
        let (family, name) = unsafe {
            (
                (*ifa.ifa_addr).sa_family as libc::c_int,
                std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned(),
            )
        };
        let (ip, v4_mask) = match family {
            libc::AF_INET => {
                // SAFETY: `AF_INET` addresses are `sockaddr_in`; read unaligned defensively.
                let sin = unsafe { std::ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                let v4_mask = if ifa.ifa_netmask.is_null() {
                    None
                } else {
                    // SAFETY: the non-null netmask for an AF_INET interface is also a sockaddr_in.
                    let mask = unsafe { std::ptr::read_unaligned(ifa.ifa_netmask.cast::<libc::sockaddr_in>()) };
                    let mask = u32::from_be(mask.sin_addr.s_addr);
                    (mask == ipv4_mask(mask.leading_ones())).then_some(mask)
                };
                (IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))), v4_mask)
            }
            libc::AF_INET6 => {
                // SAFETY: `AF_INET6` addresses are `sockaddr_in6`; read unaligned defensively.
                let sin6 = unsafe { std::ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in6>()) };
                (IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr)), None)
            }
            _ => continue,
        };
        out.push(InterfaceAddr { name, ip, v4_mask });
    }
    // SAFETY: `head` came from the successful `getifaddrs` above and is freed once.
    unsafe { libc::freeifaddrs(head) };
    out
}

#[cfg(target_os = "windows")]
mod windows_adapters {
    use super::*;
    use std::ffi::c_void;
    use std::{ptr, slice};

    const AF_UNSPEC: u32 = 0;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;
    const IF_OPER_STATUS_UP: i32 = 1;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const SKIP_ANYCAST_MULTICAST_DNS: u32 = 0x02 | 0x04 | 0x08;

    // Prefix of IP_ADAPTER_ADDRESSES_LH through OperStatus. The leading union is 8-byte aligned.
    #[repr(C)]
    struct Adapter {
        alignment: u64,
        next: *const Adapter,
        adapter_name: *const u8,
        first_unicast: *const UnicastAddress,
        first_anycast: *const c_void,
        first_multicast: *const c_void,
        first_dns_server: *const c_void,
        dns_suffix: *const u16,
        description: *const u16,
        friendly_name: *const u16,
        physical_address: [u8; 8],
        physical_address_length: u32,
        flags: u32,
        mtu: u32,
        if_type: u32,
        oper_status: i32,
    }

    #[repr(C)]
    struct SocketAddress {
        sockaddr: *const u8,
        len: i32,
    }

    #[repr(C)]
    struct UnicastAddress {
        alignment: u64,
        next: *const UnicastAddress,
        address: SocketAddress,
        prefix_origin: i32,
        suffix_origin: i32,
        dad_state: i32,
        valid_lifetime: u32,
        preferred_lifetime: u32,
        lease_lifetime: u32,
        on_link_prefix_length: u8,
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetAdaptersAddresses(
            family: u32,
            flags: u32,
            reserved: *const c_void,
            addresses: *mut Adapter,
            size: *mut u32,
        ) -> u32;
    }

    /// Friendly name and description, IP, then IPv4 netmask or IPv6 prefix length.
    pub(super) fn addresses() -> Vec<(String, IpAddr, Option<u32>)> {
        let mut size = 15 * 1024;
        for _ in 0..3 {
            let mut buffer = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
            let head = buffer.as_mut_ptr().cast::<Adapter>();
            // SAFETY: The buffer is aligned for the adapter structures and holds at least size bytes.
            match unsafe { GetAdaptersAddresses(AF_UNSPEC, SKIP_ANYCAST_MULTICAST_DNS, ptr::null(), head, &mut size) } {
                ERROR_BUFFER_OVERFLOW => continue,
                0 => {
                    // SAFETY: Success gives linked adapter, address, and name records in the live buffer.
                    return unsafe { collect(head) };
                }
                _ => break,
            }
        }
        Vec::new()
    }

    unsafe fn collect(mut head: *const Adapter) -> Vec<(String, IpAddr, Option<u32>)> {
        let mut addresses = Vec::new();
        // SAFETY: All non-null links come from GetAdaptersAddresses and are valid for this traversal.
        while let Some(adapter) = unsafe { head.as_ref() } {
            head = adapter.next;
            if adapter.oper_status != IF_OPER_STATUS_UP {
                continue;
            }
            // SAFETY: Non-null names returned by the API are NUL-terminated UTF-16 strings.
            let friendly = unsafe { wide_name(adapter.friendly_name) };
            let description = unsafe { wide_name(adapter.description) };
            let name = if friendly.is_empty() {
                description
            } else if description.is_empty() || friendly == description {
                friendly
            } else {
                format!("{friendly} {description}")
            };

            let mut unicast = adapter.first_unicast;
            // SAFETY: The unicast list belongs to this adapter in the same live buffer.
            while let Some(entry) = unsafe { unicast.as_ref() } {
                unicast = entry.next;
                // SAFETY: lpSockaddr and its length were filled in together by the API.
                if let Some(ip) = unsafe { entry.address.ip() } {
                    let prefix = u32::from(entry.on_link_prefix_length);
                    let mask_or_prefix = match ip {
                        IpAddr::V4(_) => (prefix <= 32).then(|| ipv4_mask(prefix)),
                        IpAddr::V6(_) => (prefix <= 128).then_some(prefix),
                    };
                    addresses.push((name.clone(), ip, mask_or_prefix));
                }
            }
        }
        addresses
    }

    unsafe fn wide_name(name: *const u16) -> String {
        if name.is_null() {
            return String::new();
        }
        let mut len = 0;
        // SAFETY: The caller provides a NUL-terminated string in the adapter buffer.
        unsafe {
            while *name.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(slice::from_raw_parts(name, len))
        }
    }

    impl SocketAddress {
        unsafe fn ip(&self) -> Option<IpAddr> {
            if self.sockaddr.is_null() || self.len < 2 {
                return None;
            }
            // SAFETY: The API guarantees lpSockaddr holds len bytes. Read the family in native order and the
            // addresses in network byte order, at the WinSock SOCKADDR_IN and SOCKADDR_IN6 offsets.
            let bytes = unsafe { slice::from_raw_parts(self.sockaddr, self.len as usize) };
            match u16::from_ne_bytes([bytes[0], bytes[1]]) {
                AF_INET if bytes.len() >= 16 => Some(Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7]).into()),
                AF_INET6 if bytes.len() >= 28 => {
                    let address: [u8; 16] = bytes[8..24].try_into().ok()?;
                    Some(Ipv6Addr::from(address).into())
                }
                _ => None,
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn interface_addrs_with_masks() -> Vec<InterfaceAddr> {
    windows_adapters::addresses().into_iter().map(|(name, ip, mask_or_prefix)| InterfaceAddr {
        name,
        ip,
        v4_mask: if ip.is_ipv4() { mask_or_prefix } else { None },
        v6_prefix_len: if ip.is_ipv6() { Some(mask_or_prefix.unwrap_or(128)) } else { None },
    }).collect()
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn classify_zerotier_addrs(addrs: &[InterfaceAddr]) -> ZeroTierAddrs {
    let mut zerotier = ZeroTierAddrs::default();
    for addr in addrs.iter().filter(|addr| is_zerotier_iface(&addr.name)) {
        let prefix_len = addr.v4_mask.map(u32::leading_ones);
        #[cfg(target_os = "windows")]
        let prefix_len = prefix_len.or(addr.v6_prefix_len);
        zerotier.add(addr.ip, prefix_len);
    }
    zerotier
}

#[cfg(not(target_os = "linux"))]
fn detect_zerotier_addrs(#[cfg(target_os = "windows")] addrs: &[InterfaceAddr]) -> ZeroTierAddrs {
    #[cfg(target_os = "windows")]
    {
        let zerotier = classify_zerotier_addrs(addrs);
        if !zerotier.v4.is_empty() || !zerotier.v6.is_empty() {
            return zerotier;
        }
    }
    clean_cmd("zerotier-cli").args(["-j", "listnetworks"]).output().ok()
        .filter(|out| out.status.success())
        .map_or_else(ZeroTierAddrs::default, |out| parse_zerotier_networks(&out.stdout))
}

#[cfg(any(not(target_os = "linux"), test))]
fn parse_zerotier_networks(json: &[u8]) -> ZeroTierAddrs {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Network {
        status: String,
        #[serde(default)]
        assigned_addresses: Vec<String>,
    }

    let mut zerotier = ZeroTierAddrs::default();
    let Ok(networks) = serde_json::from_slice::<Vec<Network>>(json) else {
        return zerotier;
    };
    for cidr in networks.iter().filter(|n| n.status == "OK").flat_map(|n| &n.assigned_addresses) {
        if let Some((ip, prefix)) = cidr.split_once('/')
            && let (Ok(ip), Ok(prefix)) = (ip.parse::<IpAddr>(), prefix.parse::<u32>())
            && prefix <= if ip.is_ipv4() { 32 } else { 128 }
        {
            zerotier.add(ip, Some(prefix));
        }
    }
    zerotier
}

#[cfg(not(target_os = "linux"))]
fn detect_tailscale_addrs(#[cfg(target_os = "windows")] addrs: &[InterfaceAddr]) -> (Vec<Ipv4Addr>, Vec<Ipv6Addr>) {
    #[cfg(target_os = "windows")]
    {
        let detected = classify_tailscale_addrs(addrs);
        if !detected.0.is_empty() || !detected.1.is_empty() {
            return detected;
        }
    }
    let mut ts_v4 = Vec::new();
    let mut ts_v6 = Vec::new();
    if let Ok(out) = clean_cmd("tailscale").args(["ip", "-4"]).output()
        && out.status.success()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Ok(ip) = line.trim().parse::<Ipv4Addr>()
                && is_cgnat(ip)
                && !ts_v4.contains(&ip)
            {
                ts_v4.push(ip);
            }
        }
    }
    if let Ok(out) = clean_cmd("tailscale").args(["ip", "-6"]).output()
        && out.status.success()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Ok(ip) = line.trim().parse::<Ipv6Addr>()
                && is_tailscale_v6(ip)
                && !ts_v6.contains(&ip)
            {
                ts_v6.push(ip);
            }
        }
    }
    (ts_v4, ts_v6)
}

/// Reserve one slot per path in priority order before filling spare slots with additional addresses.
#[allow(clippy::too_many_arguments)]
fn assemble_endpoints(
    port: u16,
    lan_v4: Option<Ipv4Addr>,
    upnp_v4: Option<Ipv4Addr>,
    global_v6s: &[Ipv6Addr],
    ts_v4s: &[Ipv4Addr],
    ts_v6s: &[Ipv6Addr],
    zt_v4s: &[Ipv4Addr],
    zt_v6s: &[Ipv6Addr],
) -> Vec<SocketAddr> {
    let primaries = [
        lan_v4.map(IpAddr::V4),
        ts_v4s.first().copied().map(IpAddr::V4),
        zt_v4s.first().copied().map(IpAddr::V4),
        global_v6s.first().copied().map(IpAddr::V6),
        ts_v6s.first().copied().map(IpAddr::V6),
        upnp_v4.map(IpAddr::V4),
        zt_v6s.first().copied().map(IpAddr::V6),
    ];
    let remaining = global_v6s.iter().skip(1).copied().map(IpAddr::V6)
        .chain(ts_v4s.iter().skip(1).copied().map(IpAddr::V4))
        .chain(ts_v6s.iter().skip(1).copied().map(IpAddr::V6))
        .chain(zt_v4s.iter().skip(1).copied().map(IpAddr::V4))
        .chain(zt_v6s.iter().skip(1).copied().map(IpAddr::V6));
    let mut endpoints = Vec::with_capacity(MAX_DISCOVER_ENDPOINTS);
    for ip in primaries.into_iter().flatten().chain(remaining) {
        let addr = SocketAddr::new(ip, port);
        if !endpoints.contains(&addr) {
            endpoints.push(addr);
        }
        if endpoints.len() == MAX_DISCOVER_ENDPOINTS {
            break;
        }
    }
    endpoints
}

#[cfg(target_os = "linux")]
fn detect_default_gateway() -> Option<String> {
    let out = clean_cmd("ip").args(["route"]).output().ok()?;
    let txt = String::from_utf8_lossy(&out.stdout);
    let mut best: Option<(u32, String)> = None;
    for line in txt.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.first() == Some(&"default")
            && let Some(pos) = parts.iter().position(|&p| p == "via")
            && let Some(gw) = parts.get(pos + 1)
        {
            let metric = parts
                .iter()
                .position(|&p| p == "metric")
                .and_then(|i| parts.get(i + 1))
                .and_then(|m| m.parse::<u32>().ok())
                .unwrap_or(0);
            if best.as_ref().is_none_or(|(bm, _)| metric < *bm) {
                best = Some((metric, (*gw).to_string()));
            }
        }
    }
    best.map(|(_, gw)| gw)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn fallback_lan_ipv4(addrs: &[InterfaceAddr]) -> Option<Ipv4Addr> {
    addrs.iter().find_map(|addr| {
        if let IpAddr::V4(v4) = addr.ip
            && v4.is_private()
            && !is_virtual_non_lan_iface(&addr.name)
        {
            return Some(v4);
        }
        None
    })
}

fn detect_lan_ipv4(
    zt_v4s: &[Ipv4Addr],
    #[cfg(any(target_os = "linux", target_os = "windows"))] addrs: &[InterfaceAddr],
) -> Option<Ipv4Addr> {
    let is_lan_candidate = |ip: Ipv4Addr| {
        if ip.is_loopback() || ip.is_unspecified() || is_cgnat(ip) || zt_v4s.contains(&ip) {
            return false;
        }
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        if addrs
            .iter()
            .any(|addr| addr.ip == IpAddr::V4(ip) && is_virtual_non_lan_iface(&addr.name))
        {
            return false;
        }
        true
    };

    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0")
        && sock.connect("1.1.1.1:80").is_ok()
        && let Ok(SocketAddr::V4(v4)) = sock.local_addr()
        && is_lan_candidate(*v4.ip())
    {
        return Some(*v4.ip());
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = clean_cmd("ip").args(["-4", "route", "get", "1.1.1.1"]).output()
            && out.status.success()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            let mut fields = txt.split_whitespace();
            let dev = fields.clone().skip_while(|&field| field != "dev").nth(1);
            if dev.is_none_or(|name| !is_virtual_non_lan_iface(name))
                && fields.any(|field| field == "src")
                && let Some(ip) = fields.next().and_then(|field| field.parse().ok())
                && is_lan_candidate(ip)
            {
                return Some(ip);
            }
        }
        // An overlay or VPN exit node can own the default route. Find a LAN interface directly.
        fallback_lan_ipv4(addrs)
    }
    #[cfg(target_os = "windows")]
    {
        fallback_lan_ipv4(addrs).or_else(|| addrs.iter().find_map(|addr| match addr.ip {
            IpAddr::V4(ip) if ip.is_link_local() && is_lan_candidate(ip) => Some(ip),
            _ => None,
        }))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    None
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn classify_global_ipv6s(addrs: &[InterfaceAddr]) -> Vec<Ipv6Addr> {
    let mut out_ips = Vec::new();
    for addr in addrs {
        if is_virtual_non_lan_iface(&addr.name) {
            continue;
        }
        if let IpAddr::V6(ip) = addr.ip
            && is_global_v6(ip)
            && !out_ips.contains(&ip)
        {
            out_ips.push(ip);
        }
    }
    out_ips
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn detect_global_ipv6s(addrs: &[InterfaceAddr]) -> Vec<Ipv6Addr> {
    let mut out_ips = Vec::new();
    // Prefer the primary outgoing global IPv6 when it lives on a non-VPN/non-overlay interface.
    if let Ok(sock) = std::net::UdpSocket::bind("[::]:0")
        && sock.connect("[2606:4700:4700::1111]:80").is_ok()
        && let Ok(SocketAddr::V6(v6)) = sock.local_addr()
        && is_global_v6(*v6.ip())
        && !addrs
            .iter()
            .any(|a| a.ip == IpAddr::V6(*v6.ip()) && is_virtual_non_lan_iface(&a.name))
    {
        out_ips.push(*v6.ip());
    }
    for ip in classify_global_ipv6s(addrs) {
        if !out_ips.contains(&ip) {
            out_ips.push(ip);
        }
    }
    out_ips
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn detect_global_ipv6s() -> Vec<Ipv6Addr> {
    let mut out_ips = Vec::new();
    if let Ok(sock) = std::net::UdpSocket::bind("[::]:0")
        && sock.connect("[2606:4700:4700::1111]:80").is_ok()
        && let Ok(SocketAddr::V6(v6)) = sock.local_addr()
        && is_global_v6(*v6.ip())
    {
        out_ips.push(*v6.ip());
    }
    out_ips
}

#[cfg(target_os = "linux")]
fn try_upnp_map(lan_ip: Ipv4Addr, port: u16) -> Option<Ipv4Addr> {
    let port_str = port.to_string();
    let lan_str = lan_ip.to_string();

    // Try direct IGD URL first (works reliably with eero & multi-homed Tailscale hosts),
    // then fall back to standard SSDP discovery bound to the LAN IP.
    let direct_url = detect_default_gateway().map(|gw| format!("http://{gw}:1900/igd.xml"));
    let mut mapped_via_url: Option<String> = None;

    if let Some(ref igd_url) = direct_url
        && let Ok(out) = clean_cmd("upnpc")
            .args([
                "-u",
                igd_url,
                "-e",
                "StreamDeck",
                "-a",
                &lan_str,
                &port_str,
                &port_str,
                "UDP",
                "3600",
            ])
            .output()
        && out.status.success()
    {
        let txt = String::from_utf8_lossy(&out.stdout);
        if txt.contains("is redirected to internal") {
            mapped_via_url = Some(igd_url.clone());
        }
    }

    let mapped_ssdp = if mapped_via_url.is_none() {
        clean_cmd("upnpc")
            .args([
                "-m",
                &lan_str,
                "-e",
                "StreamDeck",
                "-a",
                &lan_str,
                &port_str,
                &port_str,
                "UDP",
                "3600",
            ])
            .output()
            .ok()
            .is_some_and(|out| {
                out.status.success()
                    && String::from_utf8_lossy(&out.stdout).contains("is redirected to internal")
            })
    } else {
        false
    };

    if mapped_via_url.is_none() && !mapped_ssdp {
        return None;
    }

    // Query router's external IPv4 address using the same discovery mode that succeeded
    let out = if let Some(ref igd_url) = mapped_via_url {
        clean_cmd("upnpc")
            .args(["-u", igd_url, "-s"])
            .output()
            .ok()?
    } else {
        clean_cmd("upnpc")
            .args(["-m", &lan_str, "-s"])
            .output()
            .ok()?
    };
    let txt = String::from_utf8_lossy(&out.stdout);
    for line in txt.lines() {
        if let Some(rest) = line.trim().strip_prefix("ExternalIPAddress =")
            && let Ok(ext_ip) = rest.trim().parse::<Ipv4Addr>()
        {
            if is_public_v4(ext_ip) {
                log::info!("UPnP mapped public IPv4 {ext_ip}:{port} -> {lan_ip}:{port}");
                return Some(ext_ip);
            } else if is_cgnat(ext_ip) {
                log::info!(
                    "ISP IPv4 is behind CGNAT ({ext_ip}); remote direct access will use Global IPv6 + Tailscale P2P!"
                );
                return None;
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn try_upnp_map(_lan_ip: Ipv4Addr, _port: u16) -> Option<Ipv4Addr> {
    None
}

struct LocalEndpoints {
    lan_v4: Option<Ipv4Addr>,
    global_v6s: Vec<Ipv6Addr>,
    ts_v4s: Vec<Ipv4Addr>,
    ts_v6s: Vec<Ipv6Addr>,
    zerotier: ZeroTierAddrs,
}

impl LocalEndpoints {
    fn detect() -> Self {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let addrs = interface_addrs_with_masks();
        #[cfg(target_os = "linux")]
        let (zerotier, (ts_v4s, ts_v6s), lan_v4, mut global_v6s) = {
            let zerotier = classify_zerotier_addrs(&addrs);
            let lan_v4 = detect_lan_ipv4(&zerotier.v4, &addrs);
            let global_v6s = detect_global_ipv6s(&addrs);
            (zerotier, classify_tailscale_addrs(&addrs), lan_v4, global_v6s)
        };
        #[cfg(not(target_os = "linux"))]
        let (zerotier, (ts_v4s, ts_v6s), lan_v4, mut global_v6s) = {
            let zerotier = detect_zerotier_addrs(#[cfg(target_os = "windows")] &addrs);
            let lan_v4 = detect_lan_ipv4(&zerotier.v4, #[cfg(target_os = "windows")] &addrs);
            let tailscale = detect_tailscale_addrs(#[cfg(target_os = "windows")] &addrs);
            let global_v6s = detect_global_ipv6s(#[cfg(target_os = "windows")] &addrs);
            (zerotier, tailscale, lan_v4, global_v6s)
        };
        global_v6s.retain(|ip| !zerotier.v6.contains(ip));
        Self { lan_v4, global_v6s, ts_v4s, ts_v6s, zerotier }
    }

    fn assemble(self, port: u16, upnp_v4: Option<Ipv4Addr>) -> EndpointSnapshot {
        EndpointSnapshot {
            endpoints: assemble_endpoints(
                port, self.lan_v4, upnp_v4, &self.global_v6s, &self.ts_v4s, &self.ts_v6s,
                &self.zerotier.v4, &self.zerotier.v6,
            ),
            zerotier: self.zerotier.subnets,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn iface(name: &str, ip: &str) -> InterfaceAddr {
        InterfaceAddr { name: name.into(), ip: ip.parse().unwrap(), v4_mask: None }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn classifies_tailscale_v4_and_v6_without_isp_cgnat() {
        let addrs = [
            iface("lo", "127.0.0.1"),
            iface("wlan0", "192.168.5.13"),
            iface("wlan0", "100.75.140.226"), // ISP CGNAT on wlan0: NOT Tailscale
            iface("wlan0", "fd0e:10c4:aa42:1::1"), // local ULA: NOT Tailscale
            iface("wlan0", "2403:581b:8899::45dd"),
            iface("tailscale0", "100.84.178.10"),
            iface("tailscale0", "fd7a:115c:a1e0::4d30:b20b"),
            iface("tailscale0", "fe80::1"),
        ];
        let (ts_v4, ts_v6) = classify_tailscale_addrs(&addrs);
        assert_eq!(ts_v4, vec!["100.84.178.10".parse::<Ipv4Addr>().unwrap()]);
        assert_eq!(ts_v6, vec!["fd7a:115c:a1e0::4d30:b20b".parse::<Ipv6Addr>().unwrap()]);
    }

    #[test]
    fn recognizes_zerotier_interface_names() {
        for name in ["ztabcdefghijkl", "ZT0", "Ethernet ZeroTier One"] {
            assert!(is_zerotier_iface(name), "{name}");
            assert!(!is_tailscale_iface(name), "{name}");
        }
        assert!(!is_zerotier_iface("wlan0"));
        assert!(is_tailscale_iface("Ethernet Tailscale"));
    }

    #[test]
    fn zerotier_cli_lists_active_subnets() {
        let addrs = parse_zerotier_networks(br#"[
            {"status":"ACCESS_DENIED","assignedAddresses":["10.0.0.2/24"]},
            {"status":"OK","assignedAddresses":["198.51.100.150/27","fd00:1234::1/80","10.0.0.3/33","bad/8"]}
        ]"#);
        assert_eq!(addrs.v4, ["198.51.100.150".parse::<Ipv4Addr>().unwrap()]);
        assert_eq!(addrs.v6, ["fd00:1234::1".parse::<Ipv6Addr>().unwrap()]);
        assert!(addrs.subnets.contains("198.51.100.129".parse().unwrap()));
        assert!(!addrs.subnets.contains("198.51.100.160".parse().unwrap()));
        assert!(addrs.subnets.contains("fd00:1234::2".parse().unwrap()));
        assert!(!addrs.subnets.contains("fd00:1234:0:0:1::2".parse().unwrap()));
        assert!(parse_zerotier_networks(b"error").v4.is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn collects_zerotier_addresses_and_exact_subnets() {
        let mut addrs = [
            iface("zt0", "198.51.100.150"),
            iface("ZeroTier One", "2001:db8:aa:bb::2"),
            iface("zt0", "127.0.0.1"),
            iface("zt0", "0.0.0.0"),
            iface("zt0", "169.254.0.10"),
            iface("zt0", "224.0.0.1"),
            iface("zt0", "::"),
            iface("zt0", "::1"),
            iface("zt0", "fe80::1"),
            iface("zt0", "ff02::1"),
            iface("wlan0", "10.0.0.10"),
        ];
        addrs[0].v4_mask = Some(ipv4_mask(27));
        let zt = classify_zerotier_addrs(&addrs);
        assert_eq!(zt.v4, ["198.51.100.150".parse::<Ipv4Addr>().unwrap()]);
        assert_eq!(zt.v6, ["2001:db8:aa:bb::2".parse::<Ipv6Addr>().unwrap()]);
        assert_eq!(zt.subnets.v4, [(0xc6336480, 0xffffffe0)]);
        assert_eq!(zt.subnets.v6, [(0x20010db800aa00bb0000000000000000, u128::from(u64::MAX) << 64)]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn lan_fallback_skips_zerotier_tailscale_and_bridges() {
        let mut addrs = vec![
            iface("zt0", "10.0.0.10"),
            iface("Ethernet ZeroTier One", "192.168.99.1"),
            iface("Tailscale", "10.1.0.10"),
            iface("wg0-mullvad", "10.64.12.34"),
            iface("wg0-mullvad", "2001:db8:aaaa::1"),
            iface("tun0", "10.8.0.2"),
            iface("docker0", "172.17.0.1"),
            iface("br-abcd", "172.18.0.1"),
            iface("veth0", "172.19.0.1"),
            iface("virbr0", "192.168.122.1"),
        ];
        assert_eq!(fallback_lan_ipv4(&addrs), None);
        assert!(classify_global_ipv6s(&addrs).is_empty());
        addrs.push(iface("wlan0", "192.168.5.13"));
        addrs.push(iface("wlan0", "2403:581b:8899::45dd"));
        assert_eq!(fallback_lan_ipv4(&addrs), Some(Ipv4Addr::new(192, 168, 5, 13)));
        assert_eq!(
            classify_global_ipv6s(&addrs),
            vec!["2403:581b:8899::45dd".parse::<Ipv6Addr>().unwrap()]
        );
        assert!(is_vpn_iface("wg0-mullvad"));
        assert!(is_vpn_iface("tun0"));
        assert!(!is_vpn_iface("tailscale0"));
        assert!(!is_vpn_iface("zt0"));
    }

    #[test]
    fn overlay_and_local_peer_include_custom_zerotier_subnets() {
        let mut zt = ZeroTierAddrs::default();
        zt.add("198.51.100.150".parse().unwrap(), Some(27));
        zt.add("2001:db8:aa:bb::2".parse().unwrap(), None);
        let host = HostEndpoints::none();
        host.inner.write().unwrap().zerotier = zt.subnets;

        for ip in ["100.64.0.1", "100.127.255.254", "fd7a:115c:a1e0::1", "198.51.100.128",
            "::ffff:198.51.100.159", "2001:db8:aa:bb:ffff::1"]
        {
            assert!(host.is_overlay_ip(ip.parse().unwrap()), "{ip}");
            assert!(host.is_local_peer(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["127.0.0.1", "192.168.5.13", "169.254.0.1", "::1", "fc00::1", "fe80::1"] {
            assert!(!host.is_overlay_ip(ip.parse().unwrap()), "{ip}");
            assert!(host.is_local_peer(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["100.63.255.255", "100.128.0.1", "198.51.100.127", "198.51.100.160", "2001:db8:aa:bc::1"] {
            assert!(!host.is_overlay_ip(ip.parse().unwrap()), "{ip}");
            assert!(!host.is_local_peer(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn assemble_endpoints_prioritizes_primary_paths() {
        let lan = Some("192.168.5.13".parse().unwrap());
        let upnp = Some("198.51.100.7".parse().unwrap());
        let global_v6s: Vec<Ipv6Addr> = (1..=8)
            .map(|i| format!("2403:581b:8899::{i}").parse().unwrap())
            .collect();
        let ts_v4s = ["100.84.178.10".parse().unwrap()];
        let ts_v6s = ["fd7a:115c:a1e0::4d30:b20b".parse().unwrap()];
        let zt_v4s = ["10.147.20.5".parse().unwrap()];
        let zt_v6s = ["fd00:1234::1".parse().unwrap()];
        let assemble = |upnp| assemble_endpoints(47998, lan, upnp, &global_v6s, &ts_v4s, &ts_v6s, &zt_v4s, &zt_v6s);
        let eps = assemble(upnp);
        let expected = [
            "192.168.5.13:47998",
            "100.84.178.10:47998",
            "10.147.20.5:47998",
            "[2403:581b:8899::1]:47998",
            "[fd7a:115c:a1e0::4d30:b20b]:47998",
            "198.51.100.7:47998",
        ].map(|addr| addr.parse::<SocketAddr>().unwrap());
        assert_eq!(eps, expected);

        let eps = assemble(None);
        assert_eq!(eps.len(), MAX_DISCOVER_ENDPOINTS);
        assert_eq!(eps[..5], expected[..5]);
        assert_eq!(eps[5], "[fd00:1234::1]:47998".parse().unwrap());
    }
}
