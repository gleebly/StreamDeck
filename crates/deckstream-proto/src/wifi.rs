//! What the system knows about the Wi-Fi link this machine is using (Linux, via `iw`; needs no privileges).

use std::fmt;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WifiLink {
    pub freq_mhz: u32,
    pub signal_dbm: i32,
    pub rx_mbps: f32,
    pub tx_mbps: f32,
}

impl WifiLink {
    /// The link behind the default route, falling back to an active Wi-Fi interface when a VPN/Tailscale
    /// tunnel owns the default route. `None` on a cable, when disconnected, or without `iw`.
    #[cfg(target_os = "linux")]
    pub fn current() -> Option<Self> {
        let iface = active_wifi_iface()?;
        let out = std::process::Command::new("iw")
            .args(["dev", &iface, "link"])
            // Ours point at the bundled GStreamer.
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("LD_PRELOAD")
            .output()
            .ok()?;
        Self::parse(&String::from_utf8_lossy(&out.stdout))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn current() -> Option<Self> {
        None
    }

    #[cfg(target_os = "linux")]
    fn parse(iw_link: &str) -> Option<Self> {
        let field = |name: &str| {
            let value = iw_link.lines().find_map(|l| l.trim().strip_prefix(name))?;
            value.split_whitespace().next()?.parse::<f32>().ok()
        };
        let bitrate_mbps = |name: &str| {
            let value = iw_link.lines().find_map(|l| l.trim().strip_prefix(name))?;
            let mut parts = value.split_whitespace();
            let num: f32 = parts.next()?.parse().ok()?;
            let scale = match parts.next() {
                Some("kBit/s") => 0.001,
                Some("GBit/s") => 1000.0,
                Some("Bit/s") => 1e-6,
                _ => 1.0,
            };
            Some(num * scale)
        };
        Some(Self {
            freq_mhz: field("freq:")? as u32,
            signal_dbm: field("signal:")? as i32,
            rx_mbps: bitrate_mbps("rx bitrate:").unwrap_or(0.0),
            tx_mbps: bitrate_mbps("tx bitrate:").unwrap_or(0.0),
        })
    }

    pub fn band(&self) -> &'static str {
        match self.freq_mhz {
            0..3000 => "2.4 GHz",
            3000..5925 => "5 GHz",
            _ => "6 GHz",
        }
    }

    /// Below this, fades and retries interrupt a game stream whatever its bitrate.
    pub fn is_weak(&self) -> bool {
        self.signal_dbm <= -76
    }
}

impl fmt::Display for WifiLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} dBm rx {:.0}M tx {:.0}M", self.band(), self.signal_dbm, self.rx_mbps, self.tx_mbps)
    }
}

/// Bytes received so far on the interface of the default route, Wi-Fi or cable. On the host this is mostly other
/// downloads (a Steam update, say): what the Deck sends it is well under a megabit per second.
#[cfg(target_os = "linux")]
pub fn received_bytes() -> Option<u64> {
    let iface = default_route_iface(&std::fs::read_to_string("/proc/net/route").ok()?)?;
    std::fs::read_to_string(format!("/sys/class/net/{iface}/statistics/rx_bytes")).ok()?.trim().parse().ok()
}

#[cfg(not(target_os = "linux"))]
pub fn received_bytes() -> Option<u64> {
    None
}

/// The IP traffic class DeckStream marks its packets with (DSCP AF41, "multimedia conferencing"), or `None` when
/// `DECKSTREAM_WIFI_PRIORITY=0` asks for unmarked packets.
///
/// Wi-Fi sends AF41 in its video class (WMM AC_VI): Linux maps it there on the PC's and the Deck's radio, and the
/// router does on its way to the other machine. A download on the same radio, such as a Steam update while playing,
/// stays in the best-effort class, so its long bursts no longer hold the stream up. Unmarked, Steam updates on the
/// PC made the Deck stutter 6 to 40 times a minute instead of less than once. Measured on that PC's Wi-Fi during a
/// 450 Mbps download: router round trips of 13-18 ms (worst 155-211 ms) unmarked, 6 ms (worst 18-22 ms) marked.
pub fn priority_tos() -> Option<u32> {
    const AF41: u32 = 34 << 2;
    match std::env::var("DECKSTREAM_WIFI_PRIORITY").as_deref() {
        Ok("0" | "off" | "no" | "false") => None,
        _ => Some(AF41),
    }
}

/// Interface of the default route with the lowest metric, from `/proc/net/route`.
#[cfg(target_os = "linux")]
fn default_route_iface(table: &str) -> Option<String> {
    table
        .lines()
        .skip(1)
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|f| {
            f.len() > 7
                && f[1] == "00000000"
                && f[7] == "00000000"
                && (u32::from_str_radix(f[3], 16).unwrap_or(0) & 1) != 0
        })
        .min_by_key(|f| f[6].parse::<u32>().unwrap_or(u32::MAX))
        .map(|f| f[0].to_string())
}

#[cfg(target_os = "linux")]
fn active_wifi_iface() -> Option<String> {
    if let Some(iface) = std::fs::read_to_string("/proc/net/route")
        .ok()
        .and_then(|t| default_route_iface(&t))
    {
        if std::path::Path::new(&format!("/sys/class/net/{iface}/phy80211")).exists() {
            return Some(iface);
        }
        // Only fall back to scanning for Wi-Fi when the default route is a virtual/tunnel interface
        // (no underlying physical `device` symlink, e.g. tailscale0 / wg0 / tun0), not a wired NIC.
        if std::path::Path::new(&format!("/sys/class/net/{iface}/device")).exists() {
            return None;
        }
    }
    let entries = std::fs::read_dir("/sys/class/net").ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.join("phy80211").exists() {
            continue;
        }
        let state = std::fs::read_to_string(p.join("operstate")).unwrap_or_default();
        if state.trim() == "up" {
            return entry.file_name().into_string().ok();
        }
    }
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn reads_iw_output() {
        let text = "Connected to 02:00:00:00:00:01 (on wlan0)\n\tSSID: home\n\tfreq: 6295.0\n\tRX: 1 bytes (1 packets)\n\t\
                    signal: -81 dBm\n\trx bitrate: 288.2 MBit/s 160MHz HE-MCS 1\n\ttx bitrate: 432.3 MBit/s 160MHz\n";
        let link = WifiLink::parse(text).unwrap();
        assert_eq!(link, WifiLink { freq_mhz: 6295, signal_dbm: -81, rx_mbps: 288.2, tx_mbps: 432.3 });
        assert!(link.is_weak() && link.band() == "6 GHz");
        assert_eq!(WifiLink::parse("Not connected.\n"), None);

        let scaled = "Connected to 02:00:00:00:00:01 (on wlan0)\n\tfreq: 5180.0\n\tsignal: -70 dBm\n\t\
                      rx bitrate: 500.0 kBit/s\n\ttx bitrate: 1.2 GBit/s\n";
        let link2 = WifiLink::parse(scaled).unwrap();
        assert!((link2.rx_mbps - 0.5).abs() < 1e-4);
        assert!((link2.tx_mbps - 1200.0).abs() < 1e-2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn picks_the_preferred_default_route() {
        let table = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n\
                     wlan0 00000000 0104A8C0 0003 0 0 600 00000000 0 0 0\n\
                     eth0 00000000 0104A8C0 0003 0 0 100 00000000 0 0 0\n\
                     down0 00000000 0104A8C0 0002 0 0 10 00000000 0 0 0\n\
                     eth0 0004A8C0 00000000 0001 0 0 10 00FCFFFF 0 0 0\n";
        assert_eq!(default_route_iface(table).as_deref(), Some("eth0"));
    }
}
