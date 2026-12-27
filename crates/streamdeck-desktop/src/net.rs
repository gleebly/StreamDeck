//! This PC's addresses, for the browser/TV link, its QR code and the endpoints a Deck can be pointed at, worked out
//! without the host (it may not be running). No packet is sent: a UDP socket is only `connect`ed, which picks the
//! route and source address.

use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LocalAddrs {
    /// The address other devices at home reach this PC on.
    pub lan_v4: Option<Ipv4Addr>,
    /// Tailscale (100.64.0.0/10 on a `tailscale*` interface).
    pub tailscale_v4: Vec<Ipv4Addr>,
    /// ZeroTier IPv4 (`zt*` or `*zerotier*` interface).
    pub zerotier_v4: Vec<Ipv4Addr>,
    /// Global IPv6 (2000::/3).
    pub global_v6: Vec<Ipv6Addr>,
    /// ZeroTier IPv6 (`zt*` or `*zerotier*` interface).
    pub zerotier_v6: Vec<Ipv6Addr>,
    /// The interface holding `lan_v4`.
    pub lan_interface: Option<String>,
    /// Active commercial/tunnel VPN interfaces (e.g. Mullvad `wg0-mullvad`, `tun0`).
    pub vpn_interfaces: Vec<String>,
}

fn is_cgnat(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0xC0) == 64
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xe000) == 0x2000
}

fn is_tailscale_iface(name: &str) -> bool {
    name.to_ascii_lowercase().contains("tailscale")
}

fn is_zerotier_iface(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.starts_with("zt") || low.contains("zerotier")
}

pub fn is_vpn_iface(name: &str) -> bool {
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

fn usable_lan_v4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !is_cgnat(ip)
}

fn usable_overlay_v4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() && !ip.is_multicast()
}

fn usable_overlay_v6(ip: Ipv6Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_unicast_link_local()
        && !ip.is_multicast()
}

/// Sorts interface addresses into what the app shows. `routed_v4` is the source address of the default route, which
/// wins as the LAN address when it is one.
pub fn classify(addrs: &[(String, IpAddr)], routed_v4: Option<Ipv4Addr>) -> LocalAddrs {
    let mut out = LocalAddrs::default();
    let v4 = || {
        addrs.iter().filter_map(|(name, ip)| {
            if let IpAddr::V4(v4) = ip {
                Some((name, *v4))
            } else {
                None
            }
        })
    };
    let non_virtual_v4 = || {
        v4().filter(|(name, _)| {
            !is_tailscale_iface(name)
                && !is_zerotier_iface(name)
                && !is_virtual_non_lan_iface(name)
        })
    };
    let routed_is_lan = |ip: Ipv4Addr| {
        usable_lan_v4(ip)
            && !v4().filter(|(_, a)| *a == ip).any(|(name, _)| {
                is_tailscale_iface(name)
                    || is_zerotier_iface(name)
                    || is_virtual_non_lan_iface(name)
            })
    };
    let lan = routed_v4
        .filter(|&ip| routed_is_lan(ip))
        .or_else(|| non_virtual_v4().map(|(_, ip)| ip).find(|ip| ip.is_private()))
        .or_else(|| non_virtual_v4().map(|(_, ip)| ip).find(|&ip| usable_lan_v4(ip)));
    out.lan_v4 = lan;
    out.lan_interface =
        lan.and_then(|ip| non_virtual_v4().find(|(_, a)| *a == ip).map(|(name, _)| name.clone()));
    for (name, ip) in addrs {
        match ip {
            IpAddr::V4(v4)
                if is_cgnat(*v4)
                    && is_tailscale_iface(name)
                    && !out.tailscale_v4.contains(v4) =>
            {
                out.tailscale_v4.push(*v4);
            }
            IpAddr::V4(v4)
                if is_zerotier_iface(name)
                    && usable_overlay_v4(*v4)
                    && !out.zerotier_v4.contains(v4) =>
            {
                out.zerotier_v4.push(*v4);
            }
            IpAddr::V6(v6)
                if is_zerotier_iface(name)
                    && usable_overlay_v6(*v6)
                    && !out.zerotier_v6.contains(v6) =>
            {
                out.zerotier_v6.push(*v6);
            }
            IpAddr::V6(v6)
                if is_global_v6(*v6)
                    && !is_virtual_non_lan_iface(name)
                    && !out.global_v6.contains(v6) =>
            {
                out.global_v6.push(*v6);
            }
            _ => {}
        }
        if is_vpn_iface(name) && !out.vpn_interfaces.iter().any(|n| n == name) {
            out.vpn_interfaces.push(name.clone());
        }
    }
    out
}

/// `https://<address>:<port>` for each address, LAN first: the browser/TV client's link.
pub fn web_urls(addrs: &LocalAddrs, port: u16) -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(ip) = addrs.lan_v4 {
        urls.push(format!("https://{ip}:{port}"));
    }
    urls.extend(
        addrs
            .tailscale_v4
            .iter()
            .map(|ip| format!("https://{ip}:{port}")),
    );
    urls.extend(
        addrs
            .zerotier_v4
            .iter()
            .map(|ip| format!("https://{ip}:{port}")),
    );
    urls.extend(
        addrs
            .global_v6
            .iter()
            .take(1)
            .map(|ip| format!("https://[{ip}]:{port}")),
    );
    urls
}

/// `address:port` for each address, as the host advertises them to a Deck.
pub fn endpoints(addrs: &LocalAddrs, udp_port: u16) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(ip) = addrs.lan_v4 {
        out.push(SocketAddr::from((ip, udp_port)).to_string());
    }
    out.extend(
        addrs
            .global_v6
            .iter()
            .take(1)
            .map(|ip| SocketAddr::from((*ip, udp_port)).to_string()),
    );
    out.extend(
        addrs
            .tailscale_v4
            .iter()
            .map(|ip| SocketAddr::from((*ip, udp_port)).to_string()),
    );
    out.extend(
        addrs
            .zerotier_v4
            .iter()
            .map(|ip| SocketAddr::from((*ip, udp_port)).to_string()),
    );
    out
}

/// The source address of the default IPv4 route.
fn routed_v4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("1.1.1.1:80").ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V4(v4) => Some(*v4.ip()),
        SocketAddr::V6(_) => None,
    }
}

/// Every address of every interface that is up, from getifaddrs(3).
pub fn interface_addrs() -> Vec<(String, IpAddr)> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `head` is a valid out-pointer; on success getifaddrs stores a list that we free below exactly once.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = head;
    while !cursor.is_null() {
        // SAFETY: `cursor` is a node of the list getifaddrs returned, which stays valid until freeifaddrs.
        let ifa = unsafe { &*cursor };
        cursor = ifa.ifa_next;
        let up = ifa.ifa_flags & (libc::IFF_UP as libc::c_uint) != 0;
        if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() || !up {
            continue;
        }
        // SAFETY: `ifa_addr` is non-null and points at a sockaddr whose `sa_family` says which sockaddr_* it is;
        // `ifa_name` is a NUL-terminated string. Both live as long as the list.
        let (family, name) = unsafe {
            (
                (*ifa.ifa_addr).sa_family as libc::c_int,
                std::ffi::CStr::from_ptr(ifa.ifa_name)
                    .to_string_lossy()
                    .into_owned(),
            )
        };
        let ip = match family {
            libc::AF_INET => {
                // SAFETY: an AF_INET address is a sockaddr_in (getifaddrs(3)); read unaligned in case it is packed.
                let sin =
                    unsafe { std::ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
            }
            libc::AF_INET6 => {
                // SAFETY: an AF_INET6 address is a sockaddr_in6 (getifaddrs(3)); read unaligned in case it is packed.
                let sin6 =
                    unsafe { std::ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in6>()) };
                IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr))
            }
            _ => continue,
        };
        out.push((name, ip));
    }
    // SAFETY: `head` came from the successful getifaddrs above and is freed once; no reference into it outlives this.
    unsafe { libc::freeifaddrs(head) };
    out
}

/// This PC's addresses now.
pub fn local_addrs() -> LocalAddrs {
    classify(&interface_addrs(), routed_v4())
}

/// The system's host name, as the host falls back to when host.conf sets none.
pub fn system_host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .map(|s| {
            s.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect::<String>()
        })
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "This PC".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(name: &str, ip: &str) -> (String, IpAddr) {
        (name.to_string(), ip.parse().unwrap())
    }

    #[test]
    fn sorts_lan_tailscale_zerotier_and_global_v6() {
        let addrs = [
            a("lo", "127.0.0.1"),
            a("lo", "::1"),
            a("zt0", "10.147.20.5"),
            a("zt0", "fc12:3456::1"),
            a("zt0", "fe80::2"),
            a("wlan0", "192.168.5.13"),
            a("wlan0", "fe80::1"),
            a("wlan0", "2403:581b:8899::45dd"),
            a("wlan0", "fd00::5"),
            a("tailscale0", "100.101.102.103"),
            a("tailscale0", "fd7a:115c:a1e0::1"),
        ];
        // Even if routed_v4 points at ZeroTier or is missing, zt0 is not treated as LAN.
        for routed in [
            Some("192.168.5.13".parse().unwrap()),
            Some("10.147.20.5".parse().unwrap()),
            None,
        ] {
            let l = classify(&addrs, routed);
            assert_eq!(l.lan_v4, Some("192.168.5.13".parse().unwrap()));
            assert_eq!(l.lan_interface.as_deref(), Some("wlan0"));
            assert_eq!(
                l.tailscale_v4,
                ["100.101.102.103".parse::<Ipv4Addr>().unwrap()]
            );
            assert_eq!(
                l.zerotier_v4,
                ["10.147.20.5".parse::<Ipv4Addr>().unwrap()]
            );
            assert_eq!(
                l.zerotier_v6,
                ["fc12:3456::1".parse::<Ipv6Addr>().unwrap()]
            );
            assert_eq!(
                l.global_v6,
                ["2403:581b:8899::45dd".parse::<Ipv6Addr>().unwrap()]
            );
            assert_eq!(
                web_urls(&l, 47990),
                [
                    "https://192.168.5.13:47990",
                    "https://100.101.102.103:47990",
                    "https://10.147.20.5:47990",
                    "https://[2403:581b:8899::45dd]:47990"
                ]
            );
            assert_eq!(
                endpoints(&l, 47998),
                [
                    "192.168.5.13:47998",
                    "[2403:581b:8899::45dd]:47998",
                    "100.101.102.103:47998",
                    "10.147.20.5:47998"
                ]
            );
        }
    }

    #[test]
    fn excludes_virtual_and_overlay_ifaces_from_lan_fallback() {
        let zt_only = [
            a("zt0", "10.147.20.5"),
            a("zt0", "fc12:3456::1"),
            a("zt0", "2001:db8::1"),
            a("docker0", "172.17.0.1"),
            a("br-abc", "172.18.0.1"),
            a("veth123", "169.254.1.2"),
        ];
        let l = classify(&zt_only, Some("10.147.20.5".parse().unwrap()));
        assert_eq!(l.lan_v4, None);
        assert_eq!(l.lan_interface, None);
        assert_eq!(l.global_v6, Vec::<Ipv6Addr>::new());
        assert_eq!(l.zerotier_v4, ["10.147.20.5".parse::<Ipv4Addr>().unwrap()]);
        assert_eq!(
            l.zerotier_v6,
            [
                "fc12:3456::1".parse::<Ipv6Addr>().unwrap(),
                "2001:db8::1".parse::<Ipv6Addr>().unwrap()
            ]
        );
    }

    #[test]
    fn excludes_mullvad_vpn_from_lan_and_records_it() {
        let addrs = [
            a("wg0-mullvad", "10.64.5.2"),
            a("wg0-mullvad", "2001:db8:aaaa::2"),
            a("wlan0", "192.168.5.13"),
            a("tailscale0", "100.84.178.10"),
            a("zt0", "10.51.2.48"),
        ];
        let l = classify(&addrs, Some("10.64.5.2".parse().unwrap()));
        assert_eq!(l.lan_v4, Some("192.168.5.13".parse().unwrap()));
        assert_eq!(l.lan_interface.as_deref(), Some("wlan0"));
        assert!(l.global_v6.is_empty());
        assert_eq!(l.vpn_interfaces, vec!["wg0-mullvad"]);
    }

    #[test]
    fn falls_back_to_a_private_address_when_the_route_gives_none() {
        let addrs = [a("eth0", "10.0.0.7"), a("docker0", "172.17.0.1")];
        // A Tailscale exit node as the default route is not a LAN address.
        let l = classify(&addrs, Some("100.64.0.9".parse().unwrap()));
        assert_eq!(l.lan_v4, Some("10.0.0.7".parse().unwrap()));
        assert_eq!(
            classify(&addrs, None).lan_v4,
            Some("10.0.0.7".parse().unwrap())
        );
        let none = classify(&[a("lo", "127.0.0.1")], None);
        assert_eq!(none, LocalAddrs::default());
        assert!(web_urls(&none, 47990).is_empty() && endpoints(&none, 47998).is_empty());
    }

    #[test]
    fn reads_this_machine_without_failing() {
        let all = interface_addrs();
        assert!(
            all.iter().any(|(_, ip)| ip.is_loopback()),
            "loopback is always up: {all:?}"
        );
        let _ = local_addrs();
        assert!(!system_host_name().is_empty());
    }
}
