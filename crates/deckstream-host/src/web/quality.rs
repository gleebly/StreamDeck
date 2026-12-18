//! The browser stream's `quality:` line in `host.log`, every five seconds: what the host sent and what came back in
//! the browser's receiver reports, then the browser's own account of what it decoded and showed. Like the Deck's
//! line, it tells a weak link (loss, resend asks, keyframe asks) from a slow browser (dropped pictures, long decode).

use super::protocol::BrowserStats;
use gstreamer as gst;
use gstreamer_webrtc as gst_webrtc;
use std::time::Instant;

/// From webrtcbin's statistics, video only.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HostStats {
    pub bytes_sent: u64,
    pub packets_sent: u64,
    /// NACK packets from the browser: each asks for lost packets again.
    pub nacks: u64,
    /// PLI and FIR packets: the browser could not repair a picture and asked for a keyframe.
    pub keyframe_asks: u64,
    /// From the newest receiver report.
    pub rtt_s: Option<f64>,
    pub fraction_lost: Option<f64>,
    pub jitter_s: Option<f64>,
}

/// The video part of a webrtcbin `get-stats` report: the `outbound-rtp` entries summed (the picture's and its
/// resends'), and the first `remote-inbound-rtp` entry that has a round trip.
pub fn host_stats(report: &gst::StructureRef) -> HostStats {
    let count = |s: &gst::StructureRef, name: &str| {
        s.get::<u64>(name).ok().or_else(|| s.get::<u32>(name).ok().map(u64::from)).unwrap_or(0)
    };
    let mut out = HostStats::default();
    for (_, value) in report.iter() {
        let Ok(entry) = value.get::<gst::Structure>() else { continue };
        if entry.get::<&str>("kind").ok() != Some("video") {
            continue;
        }
        match entry.get::<gst_webrtc::WebRTCStatsType>("type") {
            Ok(gst_webrtc::WebRTCStatsType::OutboundRtp) => {
                out.bytes_sent += count(&entry, "bytes-sent");
                out.packets_sent += count(&entry, "packets-sent");
                out.nacks += count(&entry, "nack-count");
                out.keyframe_asks += count(&entry, "pli-count") + count(&entry, "fir-count");
            }
            Ok(gst_webrtc::WebRTCStatsType::RemoteInboundRtp) if out.rtt_s.is_none() => {
                out.rtt_s = entry.get::<f64>("round-trip-time").ok();
                out.fraction_lost = entry.get::<f64>("fraction-lost").ok();
                out.jitter_s = entry.get::<f64>("jitter").ok();
            }
            _ => {}
        }
    }
    out
}

/// Counters from the previous line, to report their change.
#[derive(Default)]
pub struct QualityLog {
    previous: Option<(Instant, HostStats)>,
    previous_browser: Option<BrowserStats>,
}

impl QualityLog {
    /// The line for the time since the previous sample; `None` for the first, which only sets the baseline.
    pub fn line(&mut self, now: Instant, host: HostStats, browser: Option<BrowserStats>) -> Option<String> {
        let previous = self.previous.replace((now, host));
        let previous_browser = self.previous_browser;
        if browser.is_some() {
            self.previous_browser = browser;
        }
        let (then, before) = previous?;
        let secs = now.saturating_duration_since(then).as_secs_f64();
        if secs <= 0.0 {
            return None;
        }
        // Counters only grow; a smaller one means webrtcbin started over, and the change is reported as none.
        let mbps = host.bytes_sent.saturating_sub(before.bytes_sent) as f64 * 8.0 / secs / 1e6;
        let pps = host.packets_sent.saturating_sub(before.packets_sent) as f64 / secs;
        let mut line = format!("quality: sent {mbps:.1} Mbps ({pps:.0} packets/s)");
        if let Some(rtt) = host.rtt_s {
            line.push_str(&format!(", rtt {:.1} ms", rtt * 1000.0));
        }
        if let Some(lost) = host.fraction_lost {
            line.push_str(&format!(", loss {:.1}%", lost * 100.0));
        }
        if let Some(jitter) = host.jitter_s {
            line.push_str(&format!(", jitter {:.1} ms", jitter * 1000.0));
        }
        line.push_str(&format!(
            ", {} resend asks, {} keyframe asks",
            host.nacks.saturating_sub(before.nacks),
            host.keyframe_asks.saturating_sub(before.keyframe_asks)
        ));
        match (browser, previous_browser) {
            (Some(b), Some(p)) if b != p => {
                let decoded = b.decoded.saturating_sub(p.decoded);
                let decode_ms = b.decode_ms.saturating_sub(p.decode_ms);
                let per_picture = if decoded > 0 { f64::from(decode_ms) / f64::from(decoded) } else { 0.0 };
                line.push_str(&format!(
                    " | browser {} fps, {} dropped, {} freezes ({} ms), decode {per_picture:.1} ms, buffer {} ms, {} lost",
                    b.fps,
                    b.dropped.saturating_sub(p.dropped),
                    b.freezes.saturating_sub(p.freezes),
                    b.freeze_ms.saturating_sub(p.freeze_ms),
                    b.buffer_ms,
                    b.lost.saturating_sub(p.lost)
                ));
            }
            (Some(b), None) => line.push_str(&format!(" | browser {} fps (first report)", b.fps)),
            _ => line.push_str(" | browser sent no report"),
        }
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn host(bytes: u64, packets: u64, nacks: u64, asks: u64) -> HostStats {
        HostStats {
            bytes_sent: bytes,
            packets_sent: packets,
            nacks,
            keyframe_asks: asks,
            rtt_s: Some(0.0041),
            fraction_lost: Some(0.004),
            jitter_s: Some(0.0012),
        }
    }

    fn browser(decoded: u32, dropped: u32, freezes: u32, freeze_ms: u32, decode_ms: u32, lost: u32) -> BrowserStats {
        BrowserStats { fps: 89, decoded, dropped, freezes, freeze_ms, decode_ms, buffer_ms: 31, lost }
    }

    #[test]
    fn reads_the_video_entries_of_a_webrtcbin_report() {
        use gst_webrtc::WebRTCStatsType as T;
        gst::init().unwrap();
        let outbound = |kind: &str, bytes: u64| {
            gst::Structure::builder("application/x-webrtc-stats")
                .field("type", T::OutboundRtp)
                .field("kind", kind)
                .field("bytes-sent", bytes)
                .field("packets-sent", bytes / 1000)
                .field("nack-count", 3u32)
                .field("pli-count", 1u32)
                .field("fir-count", 1u32)
                .build()
        };
        let remote = |kind: &str, rtt: f64| {
            gst::Structure::builder("application/x-webrtc-stats")
                .field("type", T::RemoteInboundRtp)
                .field("kind", kind)
                .field("round-trip-time", rtt)
                .field("fraction-lost", 0.01f64)
                .field("jitter", 0.002f64)
                .field("packets-lost", 4i64)
                .build()
        };
        let report = gst::Structure::builder("application/x-webrtc-stats")
            .field("video-picture", outbound("video", 50_000))
            .field("video-resends", outbound("video", 2_000))
            .field("sound", outbound("audio", 9_000_000))
            .field("video-report", remote("video", 0.004))
            .field("sound-report", remote("audio", 0.5))
            .field("transport", gst::Structure::builder("x").field("type", T::Transport).build())
            .field("not-an-entry", 7u32)
            .build();
        let stats = host_stats(&report);
        assert_eq!(
            stats,
            HostStats {
                bytes_sent: 52_000,
                packets_sent: 52,
                nacks: 6,
                keyframe_asks: 4,
                rtt_s: Some(0.004),
                fraction_lost: Some(0.01),
                jitter_s: Some(0.002),
            }
        );
    }

    #[test]
    fn reports_changes_over_the_window() {
        let t0 = Instant::now();
        let mut log = QualityLog::default();
        assert_eq!(log.line(t0, host(0, 0, 0, 0), Some(browser(0, 0, 0, 0, 0, 0))), None, "first sample: baseline");
        let line = log
            .line(t0 + Duration::from_secs(5), host(12_500_000, 9_000, 12, 1), Some(browser(445, 2, 1, 120, 890, 7)))
            .unwrap();
        assert_eq!(
            line,
            "quality: sent 20.0 Mbps (1800 packets/s), rtt 4.1 ms, loss 0.4%, jitter 1.2 ms, 12 resend asks, \
             1 keyframe asks | browser 89 fps, 2 dropped, 1 freezes (120 ms), decode 2.0 ms, buffer 31 ms, 7 lost"
        );
    }

    #[test]
    fn counters_that_start_over_report_no_change() {
        let t0 = Instant::now();
        let mut log = QualityLog::default();
        log.line(t0, host(9_000_000, 500, 40, 3), Some(browser(900, 5, 2, 300, 1_000, 9)));
        let line = log.line(t0 + Duration::from_secs(5), host(10, 1, 0, 0), Some(browser(1, 0, 0, 0, 0, 0))).unwrap();
        assert!(line.starts_with("quality: sent 0.0 Mbps (0 packets/s)"), "{line}");
        assert!(line.contains("0 resend asks, 0 keyframe asks"), "{line}");
        assert!(line.contains("0 dropped, 0 freezes (0 ms), decode 0.0 ms"), "{line}");
    }

    #[test]
    fn says_when_the_browser_is_silent_or_new() {
        let t0 = Instant::now();
        let mut log = QualityLog::default();
        let empty = HostStats::default();
        log.line(t0, empty, None);
        let line = log.line(t0 + Duration::from_secs(5), empty, None).unwrap();
        assert_eq!(
            line,
            "quality: sent 0.0 Mbps (0 packets/s), 0 resend asks, 0 keyframe asks | browser sent no report"
        );
        let line = log.line(t0 + Duration::from_secs(10), empty, Some(browser(10, 0, 0, 0, 5, 0))).unwrap();
        assert!(line.ends_with("| browser 89 fps (first report)"), "{line}");
        // The same report again: the browser has gone quiet since.
        let line = log.line(t0 + Duration::from_secs(15), empty, Some(browser(10, 0, 0, 0, 5, 0))).unwrap();
        assert!(line.ends_with("| browser sent no report"), "{line}");
        assert_eq!(log.line(t0 + Duration::from_secs(15), empty, None), None, "no time passed");
    }
}
