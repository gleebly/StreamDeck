//! Sound that survives a lost packet: RFC 2198 redundancy (RED) for Opus, the way Chrome and Meet send their own.
//! Every packet also carries the 10 ms before it, so the browser rebuilds a lost packet from the next one instead of
//! concealing the gap. Opus's own in-band FEC does nothing for this stream (CELT-only, `restricted-lowdelay`, has
//! none), and resent sound would put a second SSRC into the audio section, which older Chromium refuses.
//!
//! webrtcbin does the wrapping itself: every transceiver has an `rtpredenc`, which it sets to RED's payload type when
//! the negotiated description has RED for that section, and to pass packets through when not. What it lacks is an
//! offer Chrome takes and redundancy: with the transceiver's `fec-type` it offers `red/48000` without the channel
//! count (libwebrtc matches channels exactly, absent meaning one), no `a=fmtp:<red> 111/111` naming what RED wraps
//! (libwebrtc matches RED only when both sides have one) and an `ulpfec` entry, which Chrome has for video only; and
//! it never sets the encoder's `distance`, so each packet is wrapped with nothing earlier in it. So `rewrite_offer`
//! adds RED to the audio section as Chrome writes it, and once the answer took it, the session sets the distance on
//! webrtcbin's encoder (`session::carry_earlier_sound`). A browser that answers without RED gets plain Opus, as before.

/// The Opus payload type, as `rtpopuspay` is told and Chrome numbers it too.
pub const OPUS_PT: u8 = 111;
/// RED's payload type, as Chrome numbers it: not one webrtcbin hands out (it picks 96 and up), and below the range
/// 64-95 that rtcp-mux rules out.
pub const RED_PT: u8 = 63;
/// Which earlier packet each packet carries: the one right before, as Chrome sends by default. `rtpredenc` carries
/// just one, so a larger distance trades the single loss for the burst: 2 would cover two lost in a row, but the
/// copy would come 20 ms after its time, and the browser plays the sound as it comes, from a jitter buffer of a few
/// tens of milliseconds, so it would often be too late to be played and the gap concealed anyway.
pub const DISTANCE: u32 = 1;

/// Whether the browser decodes RED (`RTCRtpReceiver.getCapabilities`), as Chromium has since RED for Opus was
/// turned on by default.
pub fn listed(codecs: &[String]) -> bool {
    codecs.iter().any(|c| c.eq_ignore_ascii_case("audio/red"))
}

/// The offer with RED in the audio section, as Chrome offers it: `<red>` after Opus in the m-line, then
/// `a=rtpmap:<red> red/48000/2` and `a=fmtp:<red> 111/111` after Opus's own lines. None when the offer is not the
/// expected one (no audio section with Opus at `OPUS_PT`, or `RED_PT` already in use): the sound then goes out
/// without RED.
/// Off: measured in real Chrome 159, RED made the browser hold about 114 ms of sound against 39 ms without it,
/// which put the sound about 75 ms behind the picture. Opus's in-band FEC (on in the encoder) recovers a single
/// lost packet without that wait.
pub const OFFER: bool = false;

pub fn rewrite_offer(sdp: &str) -> Option<String> {
    let lines: Vec<&str> = sdp.split_inclusive('\n').collect();
    if lines.iter().any(|l| payload_attribute(l).is_some_and(|(_, pt)| pt == RED_PT)) {
        return None;
    }
    let start = lines.iter().position(|l| l.starts_with("m=audio "))?;
    let end = lines[start + 1..].iter().position(|l| l.starts_with("m=")).map_or(lines.len(), |i| start + 1 + i);
    let m_line = lines[start];
    let body = m_line.trim_end_matches(['\r', '\n']);
    let formats: Vec<&str> = body.split(' ').skip(3).collect();
    let (opus, red) = (OPUS_PT.to_string(), RED_PT.to_string());
    if !formats.contains(&opus.as_str()) || formats.contains(&red.as_str()) {
        return None;
    }
    let section = &lines[start + 1..end];
    let is_opus = |l: &&str| {
        payload_attribute(l).is_some_and(|(name, pt)| pt == OPUS_PT && name == "rtpmap")
            && l.to_ascii_lowercase().contains(" opus/48000/2")
    };
    if !section.iter().any(is_opus) {
        return None;
    }
    // After the last of Opus's own lines (rtpmap, rtcp-fb, fmtp), as Chrome lists them.
    let opus_line = |l: &&str| payload_attribute(l).is_some_and(|(_, pt)| pt == OPUS_PT);
    let last_opus = start + 1 + section.iter().rposition(opus_line)?;
    let eol = &m_line[body.len()..];
    let mut out = String::with_capacity(sdp.len() + 64);
    lines[..start].iter().for_each(|l| out.push_str(l));
    out.push_str(&format!("{body} {RED_PT}{eol}"));
    lines[start + 1..=last_opus].iter().for_each(|l| out.push_str(l));
    out.push_str(&format!("a=rtpmap:{RED_PT} red/48000/2{eol}a=fmtp:{RED_PT} {OPUS_PT}/{OPUS_PT}{eol}"));
    lines[last_opus + 1..].iter().for_each(|l| out.push_str(l));
    Some(out)
}

/// Whether the browser's answer took RED: its audio section lists `RED_PT`, mapped to `red/48000`. If not, the
/// browser would drop every packet of sound wrapped in RED.
pub fn answered(sdp: &str) -> bool {
    let mut in_audio = false;
    let (mut listed, mut mapped) = (false, false);
    for line in sdp.lines() {
        if line.starts_with("m=") {
            if in_audio {
                break;
            }
            in_audio = line.starts_with("m=audio ");
            listed = in_audio && line.split(' ').skip(3).any(|f| f == RED_PT.to_string());
        } else if in_audio
            && let Some(rest) = line.strip_prefix(&format!("a=rtpmap:{RED_PT} "))
        {
            mapped = rest.trim().to_ascii_lowercase().starts_with("red/48000");
        }
    }
    listed && mapped
}

/// `a=rtpmap:<pt> ...`, `a=rtcp-fb:<pt> ...` or `a=fmtp:<pt> ...`: the attribute and the payload type.
fn payload_attribute(line: &str) -> Option<(&str, u8)> {
    let rest = line.strip_prefix("a=")?;
    let (name, rest) = rest.split_once(':')?;
    if !["rtpmap", "rtcp-fb", "fmtp"].contains(&name) {
        return None;
    }
    let pt = rest.split([' ', '\r', '\n']).next()?;
    Some((name, pt.parse().ok()?))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// webrtcbin's offer for Opus and H.264 as the browser stream makes it (shortened: no ICE, no data channel).
    pub const WEBRTCBIN_OFFER: &str = "v=0\r\n\
        o=- 1 0 IN IP4 0.0.0.0\r\n\
        s=-\r\n\
        t=0 0\r\n\
        a=group:BUNDLE audio0 video1\r\n\
        m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
        c=IN IP4 0.0.0.0\r\n\
        a=sendonly\r\n\
        a=rtpmap:111 OPUS/48000/2\r\n\
        a=rtcp-fb:111 transport-cc\r\n\
        a=fmtp:111 sprop-stereo=1;sprop-maxcapturerate=48000\r\n\
        a=ssrc:1 msid:s-sound t0\r\n\
        a=mid:audio0\r\n\
        m=video 9 UDP/TLS/RTP/SAVPF 96 97\r\n\
        a=rtpmap:96 H264/90000\r\n\
        a=rtpmap:97 rtx/90000\r\n\
        a=fmtp:97 apt=96\r\n\
        a=mid:video1\r\n";

    /// FIXTURE, written from knowledge of Chrome's SDP (about M110-M130), not captured from the TV: the audio
    /// section of a Chrome offer with RED for Opus on (the default since about M96). Chrome lists RED after Opus.
    pub const CHROME_OFFER_AUDIO: &str = "m=audio 9 UDP/TLS/RTP/SAVPF 111 63 9 0 8 13 110 126\r\n\
        c=IN IP4 0.0.0.0\r\n\
        a=rtcp:9 IN IP4 0.0.0.0\r\n\
        a=ice-ufrag:Hc2p\r\n\
        a=ice-pwd:bqmbcPLJXAMKmPuGdXu8Tl6l\r\n\
        a=ice-options:trickle\r\n\
        a=fingerprint:sha-256 4B:2D:7D:93:61:2C:17:53:4E:D1:83:2E:4E:2B:7A:D4:5A:0B:\
        52:62:5F:6E:6F:48:A0:27:3A:45:D0:C4:51:31\r\n\
        a=setup:actpass\r\n\
        a=mid:0\r\n\
        a=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level\r\n\
        a=extmap:2 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\r\n\
        a=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n\
        a=extmap:4 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
        a=sendrecv\r\n\
        a=msid:- 6c3fd8a0-7a3c-4b8e-9d1e-2a7f0e4b5c61\r\n\
        a=rtcp-mux\r\n\
        a=rtcp-rsize\r\n\
        a=rtpmap:111 opus/48000/2\r\n\
        a=rtcp-fb:111 transport-cc\r\n\
        a=fmtp:111 minptime=10;useinbandfec=1\r\n\
        a=rtpmap:63 red/48000/2\r\n\
        a=fmtp:63 111/111\r\n\
        a=rtpmap:9 G722/8000\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:8 PCMA/8000\r\n\
        a=rtpmap:13 CN/8000\r\n\
        a=rtpmap:110 telephone-event/48000\r\n\
        a=rtpmap:126 telephone-event/8000\r\n\
        a=ssrc:3970541387 cname:Vx2Yy0iQfZ3rR2kT\r\n\
        a=ssrc:3970541387 msid:- 6c3fd8a0-7a3c-4b8e-9d1e-2a7f0e4b5c61\r\n";

    /// FIXTURE, written from knowledge of Chrome's SDP, not captured from the TV: the audio section of Chrome's
    /// answer (a receive-only transceiver) to an offer with Opus and RED, as `rewrite_offer` makes it. libwebrtc keeps
    /// the offer's order and payload types, and repeats the offer's RED fmtp.
    pub const CHROME_ANSWER_AUDIO: &str = "m=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\n\
        c=IN IP4 0.0.0.0\r\n\
        a=rtcp:9 IN IP4 0.0.0.0\r\n\
        a=ice-ufrag:Zp4c\r\n\
        a=ice-pwd:F2tWJm2bm0PjvOgMbNwT9sGc\r\n\
        a=ice-options:trickle\r\n\
        a=fingerprint:sha-256 0E:61:C4:8D:3B:5A:7F:29:E4:12:A0:6B:9C:D7:33:58:F1:2E:8B:\
        C4:70:1D:5F:A9:36:E2:4C:0B:97:D8:15:6A\r\n\
        a=setup:active\r\n\
        a=mid:audio0\r\n\
        a=recvonly\r\n\
        a=rtcp-mux\r\n\
        a=rtcp-rsize\r\n\
        a=rtpmap:111 opus/48000/2\r\n\
        a=rtcp-fb:111 transport-cc\r\n\
        a=fmtp:111 minptime=10;useinbandfec=1\r\n\
        a=rtpmap:63 red/48000/2\r\n\
        a=fmtp:63 111/111\r\n";

    /// The audio codecs of an SDP: payload type, then (name in lower case, clock rate, channels, fmtp).
    type Codecs = Vec<(u8, (String, u32, u32, Option<String>))>;

    fn audio_codecs(sdp: &str) -> Codecs {
        let section: Vec<&str> =
            sdp.lines().skip_while(|l| !l.starts_with("m=audio ")).take_while(|l| !l.starts_with("m=video")).collect();
        let order: Vec<u8> = section[0].split(' ').skip(3).map(|f| f.parse().unwrap()).collect();
        let attribute = |name: &str, pt: u8| {
            section.iter().find_map(|l| l.strip_prefix(&format!("a={name}:{pt} ")).map(str::to_string))
        };
        order
            .iter()
            .filter_map(|&pt| {
                let rtpmap = attribute("rtpmap", pt)?.to_ascii_lowercase();
                let mut parts = rtpmap.split('/');
                let name = parts.next()?.to_string();
                let clock = parts.next()?.parse().ok()?;
                // RFC 4566: no channel count means one, which is how libwebrtc compares them.
                let channels = parts.next().map_or(Some(1), |c| c.parse().ok())?;
                Some((pt, (name, clock, channels, attribute("fmtp", pt))))
            })
            .collect()
    }

    /// The RED codec Chrome would answer with, by libwebrtc's rules for matching an offered codec to its own
    /// (`FindMatchingCodec`): same name, clock rate and channels; for RED, a fmtp on both sides or neither, and the
    /// first payload type each fmtp names a codec that matches the other's.
    fn chrome_takes_red(offer: &str) -> bool {
        let (offered, chrome) = (audio_codecs(offer), audio_codecs(CHROME_OFFER_AUDIO));
        let same = |a: &(String, u32, u32, Option<String>), b: &(String, u32, u32, Option<String>)| {
            a.0 == b.0 && a.1 == b.1 && a.2 == b.2
        };
        let named = |codecs: &Codecs, fmtp: &str| {
            let pt: u8 = fmtp.split('/').next()?.parse().ok()?;
            codecs.iter().find(|c| c.0 == pt).map(|c| c.1.clone())
        };
        offered.iter().filter(|(_, c)| c.0 == "red").any(|(_, ours)| {
            chrome.iter().filter(|(_, c)| same(c, ours)).any(|(_, theirs)| match (&ours.3, &theirs.3) {
                (Some(a), Some(b)) => match (named(&offered, a), named(&chrome, b)) {
                    (Some(x), Some(y)) => same(&x, &y),
                    _ => false,
                },
                (None, None) => true,
                _ => false,
            })
        })
    }

    #[test]
    fn red_is_offered_as_chrome_offers_it() {
        let out = rewrite_offer(WEBRTCBIN_OFFER).unwrap();
        let expected = WEBRTCBIN_OFFER
            .replace("SAVPF 111\r\n", "SAVPF 111 63\r\n")
            .replace(
                "a=fmtp:111 sprop-stereo=1;sprop-maxcapturerate=48000\r\n",
                "a=fmtp:111 sprop-stereo=1;sprop-maxcapturerate=48000\r\n\
                 a=rtpmap:63 red/48000/2\r\na=fmtp:63 111/111\r\n",
            );
        assert_eq!(out, expected);
        assert!(out.contains(
            "m=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\nc=IN IP4 0.0.0.0\r\na=sendonly\r\na=rtpmap:111 OPUS/48000/2\r\n\
             a=rtcp-fb:111 transport-cc\r\na=fmtp:111 sprop-stereo=1;sprop-maxcapturerate=48000\r\n\
             a=rtpmap:63 red/48000/2\r\na=fmtp:63 111/111\r\na=ssrc:1 msid:s-sound t0\r\n"
        ));
        assert!(out.ends_with("m=video 9 UDP/TLS/RTP/SAVPF 96 97\r\na=rtpmap:96 H264/90000\r\na=rtpmap:97 rtx/90000\r\n\
                               a=fmtp:97 apt=96\r\na=mid:video1\r\n"), "the picture's section stays");

        // Plain line ends stay plain, and the RED lines follow Opus's last line, whichever it is.
        let bare = "m=audio 9 RTP/AVP 111\na=rtpmap:111 opus/48000/2\na=ssrc:1 cname:c\n";
        assert_eq!(
            rewrite_offer(bare).unwrap(),
            "m=audio 9 RTP/AVP 111 63\na=rtpmap:111 opus/48000/2\na=rtpmap:63 red/48000/2\na=fmtp:63 111/111\n\
             a=ssrc:1 cname:c\n"
        );
    }

    #[test]
    fn red_is_left_out_of_unexpected_offers() {
        let none = |sdp: &str| rewrite_offer(sdp).is_none();
        assert!(none(""));
        assert!(none("m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 H264/90000\r\n"), "no sound");
        assert!(none("m=audio 9 UDP/TLS/RTP/SAVPF 112\r\na=rtpmap:112 OPUS/48000/2\r\n"), "Opus elsewhere");
        assert!(none("m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 PCMU/8000\r\n"), "not Opus");
        assert!(none("m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"), "no rtpmap");
        assert!(none("m=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\na=rtpmap:111 OPUS/48000/2\r\n"), "63 taken");
        assert!(
            none(
                "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 OPUS/48000/2\r\n\
                 m=video 9 x 63\r\na=rtpmap:63 VP8/90000\r\n"
            ),
            "63 taken by the picture, in the same bundle"
        );
        let once = rewrite_offer(WEBRTCBIN_OFFER).unwrap();
        assert!(rewrite_offer(&once).is_none(), "RED once only");
    }

    /// The rewritten offer's audio section matches Chrome's own form, line for line where it matters, and by
    /// libwebrtc's matching rules Chrome would take its RED; webrtcbin's own (`fec-type`) form it would not.
    #[test]
    fn chrome_would_take_the_offered_red() {
        let out = rewrite_offer(WEBRTCBIN_OFFER).unwrap();
        let ours = audio_codecs(&out);
        let chrome = audio_codecs(CHROME_OFFER_AUDIO);
        let order = |codecs: &Codecs| codecs.iter().map(|c| c.0).take(2).collect::<Vec<_>>();
        assert_eq!(order(&ours), [111, 63], "Opus, then RED, as Chrome orders them");
        assert_eq!(order(&ours), order(&chrome));
        assert_eq!(ours[1], chrome[1], "RED's rtpmap and fmtp as Chrome writes them");
        assert_eq!((&ours[0].1.0, ours[0].1.1, ours[0].1.2), (&chrome[0].1.0, chrome[0].1.1, chrome[0].1.2));
        for line in ["a=rtpmap:63 red/48000/2", "a=fmtp:63 111/111"] {
            assert!(out.contains(line) && CHROME_OFFER_AUDIO.contains(line) && CHROME_ANSWER_AUDIO.contains(line));
        }
        assert!(chrome_takes_red(&out));
        assert!(chrome_takes_red(CHROME_ANSWER_AUDIO), "the fixtures agree");

        // What webrtcbin offers with `fec-type=ulp-red` on the sound (seen in GStreamer 1.28).
        let fec_type = "m=audio 9 UDP/TLS/RTP/SAVPF 111 96 97\r\na=rtpmap:111 OPUS/48000/2\r\n\
                        a=rtcp-fb:111 transport-cc\r\na=fmtp:111 sprop-stereo=1;sprop-maxcapturerate=48000\r\n\
                        a=rtpmap:96 red/48000\r\na=rtpmap:97 ulpfec/48000\r\n";
        assert!(!chrome_takes_red(fec_type));
        assert!(!chrome_takes_red(&fec_type.replace("red/48000\r\n", "red/48000/2\r\n")), "still no fmtp");
        assert!(chrome_takes_red(&fec_type.replace("red/48000\r\n", "red/48000/2\r\na=fmtp:96 111/111\r\n")));
    }

    #[test]
    fn an_answer_takes_red_only_where_the_offer_put_it() {
        assert!(answered(CHROME_ANSWER_AUDIO));
        let without =
            CHROME_ANSWER_AUDIO.replace("SAVPF 111 63", "SAVPF 111").replace("a=rtpmap:63 red/48000/2\r\n", "");
        assert!(!answered(&without), "declined");
        assert!(!answered(&CHROME_ANSWER_AUDIO.replace(":63 ", ":64 ").replace(" 63\r\n", " 64\r\n")), "moved");
        assert!(!answered(&CHROME_ANSWER_AUDIO.replace("a=rtpmap:63 red/48000/2\r\n", "")), "not mapped");
        assert!(!answered(&CHROME_ANSWER_AUDIO.replace("red/48000/2", "opus/48000/2")), "not RED");
        assert!(!answered(&format!("m=video 9 x 63\r\na=rtpmap:63 red/90000\r\n{without}")), "the picture's");
        assert!(!answered(""));
    }

    #[test]
    fn red_is_taken_when_listed() {
        let codecs = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(listed(&codecs(&["audio/opus", "audio/red", "video/H264"])));
        assert!(listed(&codecs(&["audio/RED"])));
        assert!(!listed(&codecs(&["audio/opus", "video/red", "video/ulpfec"])));
        assert!(!listed(&[]));
    }
}
