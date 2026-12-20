use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// Discovers and refreshes the host's live reachable endpoints (LAN IPv4, Global IPv6,
/// and UPnP-mapped Public IPv4 if not behind CGNAT), and keeps router UPnP port forwarding alive.
///
/// Advertised inside every `Pong` so remote Steam Deck clients bootstrapping over Tailscale
/// automatically discover fresh direct IPv6/IPv4 paths even after ISP IP rotation!
#[derive(Clone)]
pub struct HostEndpoints {
    inner: Arc<RwLock<Vec<SocketAddr>>>,
}

impl HostEndpoints {
    pub fn none() -> Self {
        Self { inner: Arc::default() }
    }

    pub fn start_background_discovery(port: u16) -> Self {
        // Fast synchronous local LAN + Global IPv6 discovery (<5ms) so UDP socket starts accepting
        // connections instantaneously; slow router UPnP runs asynchronously in the background thread!
        let initial = discover_local_fast(port);
        log::info!("Initial fast host endpoints: {:?}", initial);
        let inner = Arc::new(RwLock::new(initial));
        let inner_bg = Arc::clone(&inner);

        std::thread::Builder::new()
            .name("ds-net-disc".into())
            .spawn(move || {
                loop {
                    let updated = discover_and_map(port);
                    log::info!("Live advertised host endpoints (incl. UPnP check): {:?}", updated);
                    *inner_bg.write().unwrap() = updated;
                    std::thread::sleep(Duration::from_secs(20 * 60));
                }
            })
            .ok();

        Self { inner }
    }

    pub fn snapshot(&self) -> Vec<SocketAddr> {
        self.inner.read().unwrap().clone()
    }
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
fn clean_cmd(prog: &str) -> Command {
    let mut cmd = Command::new(prog);
    cmd.env_remove("LD_LIBRARY_PATH").env_remove("LD_PRELOAD");
    cmd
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
    {
        return Some(*v4.ip());
    }
    #[cfg(target_os = "linux")]
    {
        let out = clean_cmd("ip")
            .args(["-4", "route", "get", "1.1.1.1"])
            .output()
            .ok()?;
        let txt = String::from_utf8_lossy(&out.stdout);
        let parts: Vec<&str> = txt.split_whitespace().collect();
        if let Some(pos) = parts.iter().position(|&p| p == "src")
            && let Some(ip_str) = parts.get(pos + 1)
        {
            return ip_str.parse::<Ipv4Addr>().ok();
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
    let mut eps = Vec::new();
    if let Some(lan) = detect_lan_ipv4() {
        eps.push(SocketAddr::new(IpAddr::V4(lan), port));
    }
    for v6 in detect_global_ipv6s() {
        eps.push(SocketAddr::new(IpAddr::V6(v6), port));
    }
    eps
}

fn discover_and_map(port: u16) -> Vec<SocketAddr> {
    let mut eps = Vec::new();
    if let Some(lan) = detect_lan_ipv4() {
        eps.push(SocketAddr::new(IpAddr::V4(lan), port));
        if let Some(pub_v4) = try_upnp_map(lan, port) {
            eps.push(SocketAddr::new(IpAddr::V4(pub_v4), port));
        }
    }
    for v6 in detect_global_ipv6s() {
        eps.push(SocketAddr::new(IpAddr::V6(v6), port));
    }
    eps
}
