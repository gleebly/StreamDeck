use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use streamdeck_proto::packet::MAX_DISCOVER_ENDPOINTS;

/// How often local interfaces (LAN, Global IPv6, Tailscale) are re-checked without touching the router.
const LOCAL_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// How often UPnP port mapping is renewed with the router.
const UPNP_REFRESH_INTERVAL: Duration = Duration::from_secs(20 * 60);

/// Discovers and refreshes the host's live reachable endpoints (LAN IPv4, Tailscale IPv4 & IPv6,
/// Global IPv6, and UPnP-mapped Public IPv4 if not behind CGNAT), and keeps router UPnP port forwarding alive.
///
/// Advertised inside every `Pong`, `DiscoverReply`, and `PairBundle` so paired Steam Deck clients
/// learn both direct and Tailscale paths automatically and swap over when leaving home Wi-Fi!
#[derive(Clone)]
pub struct HostEndpoints {
    inner: Arc<RwLock<Vec<SocketAddr>>>,
}

impl HostEndpoints {
    pub fn none() -> Self {
        Self { inner: Arc::default() }
    }

    pub fn start_background_discovery(port: u16) -> Self {
        // Fast synchronous local LAN + Tailscale + Global IPv6 discovery (<5ms) so UDP socket starts
        // accepting connections instantaneously; slow router UPnP runs asynchronously in the background thread!
        let initial = discover_local_fast(port);
        log::info!("Initial fast host endpoints: {:?}", initial);
        let inner = Arc::new(RwLock::new(initial.clone()));
        let inner_bg = Arc::clone(&inner);

        std::thread::Builder::new()
            .name("ds-net-disc".into())
            .spawn(move || {
                let mut last_logged = initial;
                let mut last_upnp_at: Option<Instant> = None;
                let mut last_upnp_lan: Option<Ipv4Addr> = None;
                let mut cached_upnp_v4: Option<Ipv4Addr> = None;
                let mut logged_first_upnp = false;

                loop {
                    let lan = detect_lan_ipv4();
                    let need_upnp = last_upnp_at.is_none_or(|t| t.elapsed() >= UPNP_REFRESH_INTERVAL)
                        || lan != last_upnp_lan;
                    if need_upnp {
                        cached_upnp_v4 = lan.and_then(|ip| try_upnp_map(ip, port));
                        last_upnp_at = Some(Instant::now());
                        last_upnp_lan = lan;
                    }

                    let global_v6s = detect_global_ipv6s();
                    let (ts_v4s, ts_v6s) = detect_tailscale_addrs();
                    let updated =
                        assemble_endpoints(port, lan, cached_upnp_v4, &global_v6s, &ts_v4s, &ts_v6s);

                    if updated != last_logged || !logged_first_upnp {
                        log::info!("Live advertised host endpoints (incl. UPnP check): {:?}", updated);
                        last_logged = updated.clone();
                        logged_first_upnp = true;
                    }
                    *inner_bg.write().unwrap() = updated;
                    std::thread::sleep(LOCAL_REFRESH_INTERVAL);
                }
            })
            .ok();

        Self { inner }
    }

    pub fn snapshot(&self) -> Vec<SocketAddr> {
        self.inner.read().unwrap().clone()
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
fn classify_tailscale_addrs(addrs: &[(String, IpAddr)]) -> (Vec<Ipv4Addr>, Vec<Ipv6Addr>) {
    let mut ts_v4 = Vec::new();
    let mut ts_v6 = Vec::new();
    for (name, ip) in addrs {
        match ip {
            IpAddr::V4(v4) if is_cgnat(*v4) && name.starts_with("tailscale") => {
                if !ts_v4.contains(v4) {
                    ts_v4.push(*v4);
                }
            }
            IpAddr::V6(v6) if is_tailscale_v6(*v6) => {
                if !ts_v6.contains(v6) {
                    ts_v6.push(*v6);
                }
            }
            _ => {}
        }
    }
    (ts_v4, ts_v6)
}

#[cfg(target_os = "linux")]
fn interface_addrs() -> Vec<(String, IpAddr)> {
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
        let ip = match family {
            libc::AF_INET => {
                // SAFETY: `AF_INET` addresses are `sockaddr_in`; read unaligned defensively.
                let sin = unsafe { std::ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
            }
            libc::AF_INET6 => {
                // SAFETY: `AF_INET6` addresses are `sockaddr_in6`; read unaligned defensively.
                let sin6 = unsafe { std::ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in6>()) };
                IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr))
            }
            _ => continue,
        };
        out.push((name, ip));
    }
    // SAFETY: `head` came from the successful `getifaddrs` above and is freed once.
    unsafe { libc::freeifaddrs(head) };
    out
}

#[cfg(target_os = "linux")]
fn detect_tailscale_addrs() -> (Vec<Ipv4Addr>, Vec<Ipv6Addr>) {
    classify_tailscale_addrs(&interface_addrs())
}

#[cfg(not(target_os = "linux"))]
fn detect_tailscale_addrs() -> (Vec<Ipv4Addr>, Vec<Ipv6Addr>) {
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

/// Orders the host's advertised endpoints within the wire limit (`MAX_DISCOVER_ENDPOINTS` = 6) so every path
/// family (LAN, Tailscale IPv4, primary Global IPv6, Tailscale IPv6, UPnP Public IPv4) gets a guaranteed slot
/// and cannot be crowded out by temporary IPv6 privacy addresses.
fn assemble_endpoints(
    port: u16,
    lan_v4: Option<Ipv4Addr>,
    upnp_v4: Option<Ipv4Addr>,
    global_v6s: &[Ipv6Addr],
    ts_v4s: &[Ipv4Addr],
    ts_v6s: &[Ipv6Addr],
) -> Vec<SocketAddr> {
    let mut eps = Vec::with_capacity(MAX_DISCOVER_ENDPOINTS);
    let mut push = |ip: IpAddr| {
        let addr = SocketAddr::new(ip, port);
        if eps.len() < MAX_DISCOVER_ENDPOINTS && !eps.contains(&addr) {
            eps.push(addr);
        }
    };
    if let Some(lan) = lan_v4 {
        push(IpAddr::V4(lan));
    }
    if let Some(&v4) = ts_v4s.first() {
        push(IpAddr::V4(v4));
    }
    if let Some(&v6) = global_v6s.first() {
        push(IpAddr::V6(v6));
    }
    if let Some(&v6) = ts_v6s.first() {
        push(IpAddr::V6(v6));
    }
    if let Some(pub_v4) = upnp_v4 {
        push(IpAddr::V4(pub_v4));
    }
    for &v6 in global_v6s.iter().skip(1) {
        push(IpAddr::V6(v6));
    }
    for &v4 in ts_v4s.iter().skip(1) {
        push(IpAddr::V4(v4));
    }
    for &v6 in ts_v6s.iter().skip(1) {
        push(IpAddr::V6(v6));
    }
    eps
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

fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    // Pure cross-platform UDP socket trick (instant <0.5ms, works identically on Windows & Linux!)
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0")
        && sock.connect("1.1.1.1:80").is_ok()
        && let Ok(SocketAddr::V4(v4)) = sock.local_addr()
        && !v4.ip().is_loopback()
        && !v4.ip().is_unspecified()
        && !is_cgnat(*v4.ip())
    {
        return Some(*v4.ip());
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = clean_cmd("ip")
            .args(["-4", "route", "get", "1.1.1.1"])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            let parts: Vec<&str> = txt.split_whitespace().collect();
            if let Some(pos) = parts.iter().position(|&p| p == "src")
                && let Some(ip_str) = parts.get(pos + 1)
                && let Ok(ip) = ip_str.parse::<Ipv4Addr>()
                && !is_cgnat(ip)
            {
                return Some(ip);
            }
        }
        // Fallback when a Tailscale exit node owns the default route: pick a private LAN interface address.
        for (name, ip) in interface_addrs() {
            if let IpAddr::V4(v4) = ip
                && v4.is_private()
                && !name.starts_with("tailscale")
                && !name.starts_with("docker")
                && !name.starts_with("br-")
                && !name.starts_with("veth")
            {
                return Some(v4);
            }
        }
    }
    None
}

fn detect_global_ipv6s() -> Vec<Ipv6Addr> {
    let mut out_ips = Vec::new();
    // Cross-platform primary outgoing IPv6 via UDP connect trick
    if let Ok(sock) = std::net::UdpSocket::bind("[::]:0")
        && sock.connect("[2606:4700:4700::1111]:80").is_ok()
        && let Ok(SocketAddr::V6(v6)) = sock.local_addr()
        && is_global_v6(*v6.ip())
    {
        out_ips.push(*v6.ip());
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = clean_cmd("ip")
            .args([
                "-6",
                "addr",
                "show",
                "scope",
                "global",
                "-deprecated",
                "-tentative",
            ])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            for line in txt.lines() {
                let line = line.trim();
                if line.contains("deprecated")
                    || line.contains("tentative")
                    || line.contains("dadfailed")
                {
                    continue;
                }
                if let Some(rest) = line.strip_prefix("inet6 ")
                    && let Some(cidr) = rest.split_whitespace().next()
                    && let Some(ip_str) = cidr.split('/').next()
                    && let Ok(ip) = ip_str.parse::<Ipv6Addr>()
                    && is_global_v6(ip)
                    && !out_ips.contains(&ip)
                {
                    out_ips.push(ip);
                }
            }
        }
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

fn discover_local_fast(port: u16) -> Vec<SocketAddr> {
    let lan = detect_lan_ipv4();
    let global_v6s = detect_global_ipv6s();
    let (ts_v4s, ts_v6s) = detect_tailscale_addrs();
    assemble_endpoints(port, lan, None, &global_v6s, &ts_v4s, &ts_v6s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, ip: &str) -> (String, IpAddr) {
        (name.to_string(), ip.parse().unwrap())
    }

    #[test]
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
    fn assemble_endpoints_keeps_tailscale_even_with_many_global_v6s() {
        let lan = Some("192.168.5.13".parse::<Ipv4Addr>().unwrap());
        let upnp = Some("198.51.100.7".parse::<Ipv4Addr>().unwrap());
        let global_v6s: Vec<Ipv6Addr> = (1..=8)
            .map(|i| format!("2403:581b:8899::{i}").parse().unwrap())
            .collect();
        let ts_v4s = vec!["100.84.178.10".parse::<Ipv4Addr>().unwrap()];
        let ts_v6s = vec!["fd7a:115c:a1e0::4d30:b20b".parse::<Ipv6Addr>().unwrap()];

        let eps = assemble_endpoints(47998, lan, upnp, &global_v6s, &ts_v4s, &ts_v6s);
        assert_eq!(eps.len(), MAX_DISCOVER_ENDPOINTS);
        assert_eq!(eps[0], "192.168.5.13:47998".parse().unwrap());
        assert_eq!(eps[1], "100.84.178.10:47998".parse().unwrap());
        assert_eq!(eps[2], "[2403:581b:8899::1]:47998".parse().unwrap());
        assert_eq!(eps[3], "[fd7a:115c:a1e0::4d30:b20b]:47998".parse().unwrap());
        assert_eq!(eps[4], "198.51.100.7:47998".parse().unwrap());
        assert_eq!(eps[5], "[2403:581b:8899::2]:47998".parse().unwrap());
    }
}
