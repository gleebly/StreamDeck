//! The browser stream's `quality:` line in `host.log`, every five seconds: what the host sent and what came back in
//! the browser's receiver reports, then the browser's own account of what it decoded and showed. Like the Deck's
//! line, it tells a weak link (loss, resend asks, keyframe asks) from a slow browser (dropped pictures, long decode).

use super::protocol::{BrowserStats, SoundStats};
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
    /// The picture's own stream (not its resends'), which the browser's receiver reports are about.
    pub media_ssrc: Option<u32>,
    pub media_packets_sent: u64,
    /// From the newest receiver report about the picture's stream. `packets_lost` counts since the stream began, and
    /// goes down again when duplicates arrive; `highest_seq` is the report's extended highest sequence number, so
    /// that the packets a report covers are known (webrtcbin has it only in its own `gst-rtpsource-stats`).
    pub rtt_s: Option<f64>,
    pub packets_lost: Option<i64>,
    pub highest_seq: Option<u32>,
    pub jitter_s: Option<f64>,
}

impl HostStats {
    /// Share of the picture's packets lost between `before` and these statistics, from the counters: the browser's
    /// `fraction-lost` belongs to its newest receiver report, which two replies can share and which stays after the
    /// reports stop. The packets the reports in between cover come from their highest sequence numbers: reports come
    /// every second or so from a browser (every five from webrtcbin), not with each reply, and the packets sent
    /// between two replies would put a long report's loss onto one second. Without those numbers, the packets sent
    /// stand in. The same report in both gives no loss. `None` without a report at both ends or when webrtcbin started
    /// over (a new stream, fewer packets sent than before, a lower sequence number).
    pub fn loss_since(&self, before: &HostStats) -> Option<f64> {
        let (lost, lost_before) = (self.packets_lost?, before.packets_lost?);
        if self.media_ssrc.is_none() || self.media_ssrc != before.media_ssrc {
            return None;
        }
        let sent = self.media_packets_sent.checked_sub(before.media_packets_sent)?;
        let covered = match (self.highest_seq, before.highest_seq) {
            (Some(now), Some(then)) => u64::from(now.checked_sub(then)?),
            _ => sent,
        };
        if covered == 0 {
            return (lost == lost_before).then_some(0.0);
        }
        // Fewer lost than before: duplicates arrived, or the browser started its count over. Neither is loss.
        let lost = (lost - lost_before).max(0) as f64;
        Some((lost / covered as f64).min(1.0))
    }
}

/// The video part of a webrtcbin `get-stats` report: the `outbound-rtp` entries summed (the picture's and, should
/// webrtcbin list them, its resends'), and the `remote-inbound-rtp` entry about the picture's own stream.
///
/// The picture's stream is the outbound entry with the SSRC of the codec it names (webrtcbin's codec entry carries
/// the picture's SSRC, not the resends'), or else the one that sent the most. Its receiver report names it in
/// `local-id`, or else has its SSRC.
pub fn host_stats(report: &gst::StructureRef) -> HostStats {
    use gst_webrtc::WebRTCStatsType as T;
    let count = |s: &gst::StructureRef, name: &str| {
        s.get::<u64>(name).ok().or_else(|| s.get::<u32>(name).ok().map(u64::from)).unwrap_or(0)
    };
    let entries: Vec<gst::Structure> =
        report.iter().filter_map(|(_, value)| value.get::<gst::Structure>().ok()).collect();
    let of_type = |t: T| entries.iter().filter(move |e| e.get::<T>("type").ok() == Some(t));
    let video = |t: T| of_type(t).filter(|e| e.get::<&str>("kind").ok() == Some("video"));
    let codec_ssrc = |outbound: &gst::Structure| {
        let codec = outbound.get::<&str>("codec-id").ok()?;
        of_type(T::Codec).find(|c| c.get::<&str>("id").ok() == Some(codec))?.get::<u32>("ssrc").ok()
    };

    let mut out = HostStats::default();
    for entry in video(T::OutboundRtp) {
        out.bytes_sent += count(entry, "bytes-sent");
        out.packets_sent += count(entry, "packets-sent");
        out.nacks += count(entry, "nack-count");
        out.keyframe_asks += count(entry, "pli-count") + count(entry, "fir-count");
    }
    let media = video(T::OutboundRtp)
        .find(|e| e.get::<u32>("ssrc").ok().is_some_and(|ssrc| codec_ssrc(e) == Some(ssrc)))
        .or_else(|| video(T::OutboundRtp).max_by_key(|e| count(e, "packets-sent")));
    let Some(media) = media else { return out };
    out.media_ssrc = media.get::<u32>("ssrc").ok();
    out.media_packets_sent = count(media, "packets-sent");
    let id = media.get::<&str>("id").ok();
    let ssrc = out.media_ssrc;
    let remote = video(T::RemoteInboundRtp)
        .find(|e| id.is_some() && e.get::<&str>("local-id").ok() == id)
        .or_else(|| video(T::RemoteInboundRtp).find(|e| ssrc.is_some() && e.get::<u32>("ssrc").ok() == ssrc));
    if let Some(remote) = remote {
        out.rtt_s = remote.get::<f64>("round-trip-time").ok();
        // gint64 in GStreamer 1.28; a gint is taken too.
        out.packets_lost =
            remote.get::<i64>("packets-lost").ok().or_else(|| remote.get::<i32>("packets-lost").ok().map(i64::from));
        out.jitter_s = remote.get::<f64>("jitter").ok();
        out.highest_seq = remote
            .get::<gst::Structure>("gst-rtpsource-stats")
            .ok()
            .filter(|s| s.get::<bool>("have-rb").unwrap_or(false))
            .and_then(|s| s.get::<u32>("rb-exthighestseq").ok());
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
        if let Some(lost) = host.loss_since(&before) {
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
                if let (Some(now), Some(then)) = (b.sound, p.sound) {
                    line.push_str(&sound_part(now, then));
                }
            }
            (Some(b), None) => line.push_str(&format!(" | browser {} fps (first report)", b.fps)),
            _ => line.push_str(" | browser sent no report"),
        }
        Some(line)
    }
}

/// The sound's share that the browser made up or stretched since the previous report: a few tenths of a percent is
/// inaudible, whole percents are heard as clicks and warble.
fn sound_part(now: SoundStats, then: SoundStats) -> String {
    let received = now.received.saturating_sub(then.received);
    let share = |n: u32| if received > 0 { f64::from(n) / f64::from(received) * 100.0 } else { 0.0 };
    format!(
        " | sound {:.1}% concealed ({} times), {:.1}% stretched, buffer {} ms, {} lost",
        share(now.concealed.saturating_sub(then.concealed)),
        now.concealments.saturating_sub(then.concealments),
        share(now.stretched.saturating_sub(then.stretched)),
        now.buffer_ms,
        now.lost.saturating_sub(then.lost)
    )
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
            media_ssrc: Some(7),
            media_packets_sent: packets,
            rtt_s: Some(0.0041),
            packets_lost: Some(0),
            highest_seq: None,
            jitter_s: Some(0.0012),
        }
    }

    fn lost(packets: u64, lost: i64) -> HostStats {
        HostStats { packets_lost: Some(lost), ..host(0, packets, 0, 0) }
    }

    fn browser(decoded: u32, dropped: u32, freezes: u32, freeze_ms: u32, decode_ms: u32, lost: u32) -> BrowserStats {
        BrowserStats { fps: 89, decoded, dropped, freezes, freeze_ms, decode_ms, buffer_ms: 31, lost, sound: None }
    }

    #[test]
    fn reads_the_video_entries_of_a_webrtcbin_report() {
        use gst_webrtc::WebRTCStatsType as T;
        gst::init().unwrap();
        // Shaped like webrtcbin's own (GStreamer 1.28), with a resend stream listed first. webrtcbin lists none so far,
        // but should it, the resends' receiver report must not stand for the picture's.
        let entry = |t: T, id: &str, kind: &str, ssrc: u32| {
            gst::Structure::builder("application/x-webrtc-stats")
                .field("type", t)
                .field("id", id)
                .field("kind", kind)
                .field("ssrc", ssrc)
                .field("codec-id", if kind == "video" { "codec-stats-sink_0" } else { "codec-stats-sink_1" })
        };
        let outbound = |id: &str, kind: &str, ssrc: u32, bytes: u64| {
            entry(T::OutboundRtp, id, kind, ssrc)
                .field("bytes-sent", bytes)
                .field("packets-sent", bytes / 1000)
                .field("nack-count", 3u32)
                .field("pli-count", 1u32)
                .field("fir-count", 1u32)
                .build()
        };
        let remote = |local: &str, kind: &str, ssrc: u32, rtt: f64, lost: i64| {
            entry(T::RemoteInboundRtp, &format!("rtp-remote-inbound-stream-stats_{ssrc}"), kind, ssrc)
                .field("local-id", local)
                .field("round-trip-time", rtt)
                .field("fraction-lost", 0.5f64)
                .field("jitter", 0.002f64)
                .field("packets-lost", lost)
                .field(
                    "gst-rtpsource-stats",
                    gst::Structure::builder("application/x-rtp-source-stats")
                        .field("have-rb", true)
                        .field("rb-ssrc", ssrc)
                        .field("rb-exthighestseq", 20_000 + ssrc)
                        .build(),
                )
                .build()
        };
        let codec = |id: &str, ssrc: u32| {
            gst::Structure::builder("application/x-webrtc-stats")
                .field("type", T::Codec)
                .field("id", id)
                .field("ssrc", ssrc)
                .field("payload-type", 96u32)
                .field("mime-type", "video/H264")
                .build()
        };
        let out = |ssrc: u32| format!("rtp-outbound-stream-stats_{ssrc}");
        let report = gst::Structure::builder("application/x-webrtc-stats")
            .field("codec-stats-sink_0", codec("codec-stats-sink_0", 111))
            .field("codec-stats-sink_1", codec("codec-stats-sink_1", 333))
            .field(out(222), outbound(&out(222), "video", 222, 2_000))
            .field("rtp-remote-inbound-stream-stats_222", remote(&out(222), "video", 222, 0.9, -1))
            .field(out(111), outbound(&out(111), "video", 111, 50_000))
            .field("rtp-remote-inbound-stream-stats_111", remote(&out(111), "video", 111, 0.004, 4))
            .field(out(333), outbound(&out(333), "audio", 333, 9_000_000))
            .field("rtp-remote-inbound-stream-stats_333", remote(&out(333), "audio", 333, 0.5, 99))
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
                media_ssrc: Some(111),
                media_packets_sent: 50,
                rtt_s: Some(0.004),
                packets_lost: Some(4),
                highest_seq: Some(20_111),
                jitter_s: Some(0.002),
            }
        );
    }

    /// Without `local-id` links or codec SSRCs, the stream that sent the most is the picture, and its report the one
    /// with its SSRC.
    #[test]
    fn finds_the_pictures_report_by_ssrc_when_nothing_links_them() {
        use gst_webrtc::WebRTCStatsType as T;
        gst::init().unwrap();
        let entry = |t: T, ssrc: u32, packets: u64, lost: i32| {
            gst::Structure::builder("application/x-webrtc-stats")
                .field("type", t)
                .field("kind", "video")
                .field("ssrc", ssrc)
                .field("packets-sent", packets)
                .field("packets-lost", lost)
                .field("round-trip-time", 0.001 * f64::from(ssrc))
                .build()
        };
        let report = gst::Structure::builder("application/x-webrtc-stats")
            .field("a", entry(T::OutboundRtp, 2, 30, 0))
            .field("b", entry(T::RemoteInboundRtp, 2, 0, 0))
            .field("c", entry(T::OutboundRtp, 1, 900, 0))
            .field("d", entry(T::RemoteInboundRtp, 1, 0, 12))
            .build();
        let stats = host_stats(&report);
        assert_eq!((stats.media_ssrc, stats.media_packets_sent, stats.packets_sent), (Some(1), 900, 930));
        assert_eq!((stats.packets_lost, stats.rtt_s, stats.highest_seq), (Some(12), Some(0.001), None));
        let empty = gst::Structure::builder("application/x-webrtc-stats").build();
        assert_eq!(host_stats(&empty), HostStats::default());
    }

    fn report(packets: u64, lost: i64, highest_seq: u32) -> HostStats {
        HostStats { highest_seq: Some(highest_seq), ..self::lost(packets, lost) }
    }

    #[test]
    fn loss_is_the_share_of_the_packets_the_new_receiver_reports_cover() {
        // A report every five seconds, replies every second: the report's loss is over its five seconds of packets.
        assert_eq!(report(2_000, 100, 6_000).loss_since(&report(1_000, 50, 4_750)), Some(0.04));
        // No new report since the previous reply: no loss, however much was sent.
        assert_eq!(report(2_000, 50, 4_750).loss_since(&report(1_000, 50, 4_750)), Some(0.0));
        assert_eq!(report(2_000, 90, 4_750).loss_since(&report(1_000, 50, 4_750)), None, "not one report");
        // Duplicates, or a browser that starts its count over, are no loss; a lower sequence number starts over.
        assert_eq!(report(2_000, 40, 5_000).loss_since(&report(1_000, 50, 4_750)), Some(0.0));
        assert_eq!(report(2_000, 0, 4_000).loss_since(&report(1_000, 50, 4_750)), None);
        // Fewer packets sent than before: webrtcbin started over.
        assert_eq!(report(10, 60, 5_000).loss_since(&report(1_000, 50, 4_750)), None);
        // Without sequence numbers at both ends the packets sent stand in.
        assert_eq!(lost(1_200, 30).loss_since(&report(200, 10, 4_750)), Some(0.02));
    }

    /// Without sequence numbers: the packets sent between the replies.
    #[test]
    fn loss_is_the_share_of_packets_lost_between_two_replies() {
        assert_eq!(lost(1_200, 30).loss_since(&lost(200, 10)), Some(0.02));
        // The same receiver report read twice: nothing new was lost.
        assert_eq!(lost(1_200, 30).loss_since(&lost(1_000, 30)), Some(0.0));
        // Duplicates make the count go down; a browser that starts its count over too. Neither is loss.
        assert_eq!(lost(1_200, 28).loss_since(&lost(1_000, 30)), Some(0.0));
        assert_eq!(lost(1_200, 0).loss_since(&lost(1_000, 90_000)), Some(0.0));
        // A report that covers packets sent before the previous reply cannot make it more than all.
        assert_eq!(lost(1_010, 40).loss_since(&lost(1_000, 0)), Some(1.0));
        // No signal: losses with nothing sent in between, webrtcbin started over, a new stream, no report yet at
        // either end.
        assert_eq!(lost(1_000, 35).loss_since(&lost(1_000, 30)), None);
        assert_eq!(lost(10, 35).loss_since(&lost(1_000, 30)), None);
        assert_eq!(HostStats { media_ssrc: Some(8), ..lost(1_200, 40) }.loss_since(&lost(1_000, 30)), None);
        assert_eq!(HostStats { media_ssrc: None, ..lost(1_200, 40) }.loss_since(&lost(1_000, 30)), None);
        assert_eq!(HostStats { packets_lost: None, ..lost(1_200, 40) }.loss_since(&lost(1_000, 30)), None);
        assert_eq!(lost(1_200, 40).loss_since(&HostStats { packets_lost: None, ..lost(1_000, 30) }), None);
    }

    #[test]
    fn reports_changes_over_the_window() {
        let t0 = Instant::now();
        let mut log = QualityLog::default();
        assert_eq!(log.line(t0, host(0, 0, 0, 0), Some(browser(0, 0, 0, 0, 0, 0))), None, "first sample: baseline");
        let line = log
            .line(
                t0 + Duration::from_secs(5),
                HostStats { packets_lost: Some(36), ..host(12_500_000, 9_000, 12, 1) },
                Some(browser(445, 2, 1, 120, 890, 7)),
            )
            .unwrap();
        assert_eq!(
            line,
            "quality: sent 20.0 Mbps (1800 packets/s), rtt 4.1 ms, loss 0.4%, jitter 1.2 ms, 12 resend asks, \
             1 keyframe asks | browser 89 fps, 2 dropped, 1 freezes (120 ms), decode 2.0 ms, buffer 31 ms, 7 lost"
        );
    }

    #[test]
    fn reports_the_sound_the_browser_made_up_or_stretched() {
        let t0 = Instant::now();
        let mut log = QualityLog::default();
        let sound = |received, concealed, concealments, stretched, lost| SoundStats {
            received,
            concealed,
            concealments,
            stretched,
            buffer_ms: 40,
            lost,
        };
        let with = |b: BrowserStats, s| BrowserStats { sound: Some(s), ..b };
        log.line(t0, host(0, 0, 0, 0), Some(with(browser(0, 0, 0, 0, 0, 0), sound(1_000, 0, 0, 0, 0))));
        let line = log
            .line(
                t0 + Duration::from_secs(5),
                host(1, 1, 0, 0),
                Some(with(browser(445, 2, 1, 120, 890, 7), sound(481_000, 9_600, 14, 2_400, 3))),
            )
            .unwrap();
        assert!(
            line.ends_with("7 lost | sound 2.0% concealed (14 times), 0.5% stretched, buffer 40 ms, 3 lost"),
            "{line}"
        );
        // A page from before the sound's part: the line has none.
        let line = log.line(t0 + Duration::from_secs(10), host(2, 2, 0, 0), Some(browser(890, 2, 1, 120, 999, 7)));
        assert!(!line.unwrap().contains("sound"));
    }

    #[test]
    fn counters_that_start_over_report_no_change() {
        let t0 = Instant::now();
        let mut log = QualityLog::default();
        log.line(t0, host(9_000_000, 500, 40, 3), Some(browser(900, 5, 2, 300, 1_000, 9)));
        let line = log.line(t0 + Duration::from_secs(5), host(10, 1, 0, 0), Some(browser(1, 0, 0, 0, 0, 0))).unwrap();
        assert!(line.starts_with("quality: sent 0.0 Mbps (0 packets/s), rtt 4.1 ms, jitter"), "no loss: {line}");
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
