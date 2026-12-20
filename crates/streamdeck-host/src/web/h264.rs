//! Which H.264 profile a browser gets. WebRTC browsers accept a stream only in a profile they list, matched exactly
//! by `profile_idc` and constraint flags (`profile-level-id`, RFC 6184), the way libwebrtc's profile table reads them.
//! Constrained Baseline is the one everybody lists, and the worst: no CABAC, no 8x8 transform. So the browser sends
//! what it lists, and the host encodes the best of it.

/// In order of preference: later is better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum H264Profile {
    ConstrainedBaseline,
    Main,
    /// High without B-frames, as Chrome's Android hardware decoders list it.
    ConstrainedHigh,
    High,
}

impl H264Profile {
    /// The `profile` vah264enc is asked for. Constrained High is High as this host encodes it: no B-frames,
    /// progressive.
    pub fn encoder_profile(self) -> &'static str {
        match self {
            Self::ConstrainedBaseline => "constrained-baseline",
            Self::Main => "main",
            Self::ConstrainedHigh | Self::High => "high",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::ConstrainedBaseline => "Constrained Baseline",
            Self::Main => "Main",
            Self::ConstrainedHigh => "Constrained High",
            Self::High => "High",
        }
    }
}

/// The profile to encode, and the `profile_idc` and `profile-iop` bytes the browser listed for it, which the offer
/// has to repeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H264Choice {
    pub profile: H264Profile,
    pub profile_iop: [u8; 2],
}

impl Default for H264Choice {
    /// Constrained Baseline as every browser lists it (`42e0`).
    fn default() -> Self {
        Self { profile: H264Profile::ConstrainedBaseline, profile_iop: [0x42, 0xe0] }
    }
}

/// Whether `iop` matches a libwebrtc pattern: eight characters for bits 7 to 0, each '0', '1' or 'x' (either).
fn iop_matches(iop: u8, pattern: &[u8; 8]) -> bool {
    pattern.iter().enumerate().all(|(i, &c)| {
        let bit = (iop >> (7 - i)) & 1;
        match c {
            b'0' => bit == 0,
            b'1' => bit == 1,
            _ => true,
        }
    })
}

/// The profile a `profile-level-id` (six hex digits) names, if it is one this host can send. Baseline (not
/// constrained) counts as Constrained Baseline: a Constrained Baseline stream is a valid Baseline stream.
pub fn classify(profile_level_id: &str) -> Option<H264Choice> {
    if profile_level_id.len() != 6 || !profile_level_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(profile_level_id.get(i..i + 2)?, 16).ok();
    let (idc, iop) = (byte(0)?, byte(2)?);
    let profile = match idc {
        0x42 => H264Profile::ConstrainedBaseline, // x1xx0000 constrained, x0xx0000 plain Baseline
        0x4d if iop_matches(iop, b"1xxx0000") => H264Profile::ConstrainedBaseline,
        0x4d if iop_matches(iop, b"0x0x0000") => H264Profile::Main,
        0x58 if iop_matches(iop, b"1xxx0000") => H264Profile::ConstrainedBaseline,
        0x64 if iop == 0x00 => H264Profile::High,
        0x64 if iop == 0x0c => H264Profile::ConstrainedHigh,
        _ => return None,
    };
    if idc == 0x42 && !iop_matches(iop, b"xxxx0000") {
        return None;
    }
    Some(H264Choice { profile, profile_iop: [idc, iop] })
}

/// The best profile among those the browser lists, or Constrained Baseline when it lists none this host can send.
pub fn choose(listed: &[String]) -> H264Choice {
    listed.iter().filter_map(|id| classify(id)).max_by_key(|c| c.profile).unwrap_or_default()
}

/// The offer with every `profile-level-id` saying the chosen profile in the browser's own words, at the level the
/// encoder declared. Lines without one stay as they are.
pub fn rewrite_offer(sdp: &str, choice: H264Choice) -> String {
    const KEY: &str = "profile-level-id=";
    let prefix = format!("{:02x}{:02x}", choice.profile_iop[0], choice.profile_iop[1]);
    let mut out = String::with_capacity(sdp.len());
    for line in sdp.split_inclusive('\n') {
        match line.find(KEY) {
            Some(at) if line.starts_with("a=fmtp:") => {
                let value_at = at + KEY.len();
                let level = line.get(value_at + 4..value_at + 6).filter(|l| l.bytes().all(|b| b.is_ascii_hexdigit()));
                match level {
                    Some(level) => {
                        out.push_str(&line[..value_at]);
                        out.push_str(&prefix);
                        out.push_str(level);
                        out.push_str(&line[value_at + 6..]);
                    }
                    None => out.push_str(line),
                }
            }
            _ => out.push_str(line),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn classifies_like_libwebrtc() {
        let p = |id| classify(id).map(|c| c.profile);
        assert_eq!(p("42e01f"), Some(H264Profile::ConstrainedBaseline));
        assert_eq!(p("42001f"), Some(H264Profile::ConstrainedBaseline), "plain Baseline takes a CB stream");
        assert_eq!(p("4d001f"), Some(H264Profile::Main));
        assert_eq!(p("4d4028"), Some(H264Profile::Main));
        assert_eq!(p("4d801f"), Some(H264Profile::ConstrainedBaseline), "Main flagged as Baseline-conformant");
        assert_eq!(p("640c1f"), Some(H264Profile::ConstrainedHigh));
        assert_eq!(p("640C1F"), Some(H264Profile::ConstrainedHigh), "hex in either case");
        assert_eq!(p("64001f"), Some(H264Profile::High));
        assert_eq!(p("f4001f"), None, "High 4:4:4 is not sent");
        assert_eq!(p("6410 1f"), None);
        assert_eq!(p("64001"), None);
        assert_eq!(p("64001fa"), None);
        assert_eq!(p(""), None);
        assert_eq!(p("zz001f"), None);
        assert_eq!(p("é4001f"), None, "multi-byte input is refused, not sliced");
    }

    #[test]
    fn picks_the_best_listed_profile() {
        assert_eq!(choose(&ids(&["42e01f", "640c1f", "4d001f"])).profile, H264Profile::ConstrainedHigh);
        assert_eq!(choose(&ids(&["42e01f", "64001f", "640c1f"])).profile, H264Profile::High);
        assert_eq!(
            choose(&ids(&["42001f", "4d001f"])),
            H264Choice { profile: H264Profile::Main, profile_iop: [0x4d, 0] }
        );
        assert_eq!(choose(&ids(&["42001f"])).profile_iop, [0x42, 0x00], "repeats the browser's own flags");
        assert_eq!(choose(&ids(&[])), H264Choice::default());
        assert_eq!(choose(&ids(&["junk", "f4001f"])), H264Choice::default());
    }

    #[test]
    fn rewrites_only_the_profile_and_keeps_the_level() {
        let sdp = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96 97\r\na=rtpmap:96 H264/90000\r\n\
                   a=fmtp:96 packetization-mode=1;profile-level-id=64002a;level-asymmetry-allowed=1\r\n\
                   a=fmtp:97 apt=96\r\na=extmap:1 profile-level-id=640000\r\n";
        let ch = classify("640c1f").unwrap();
        let out = rewrite_offer(sdp, ch);
        assert!(
            out.contains("a=fmtp:96 packetization-mode=1;profile-level-id=640c2a;level-asymmetry-allowed=1\r\n"),
            "{out}"
        );
        assert!(out.contains("a=fmtp:97 apt=96\r\n"));
        assert!(out.contains("a=extmap:1 profile-level-id=640000\r\n"), "only fmtp lines change");
        assert_eq!(out.len(), sdp.len());
        assert_eq!(
            rewrite_offer("a=fmtp:96 profile-level-id=64\r\n", ch),
            "a=fmtp:96 profile-level-id=64\r\n",
            "cut short"
        );
        assert_eq!(rewrite_offer("", ch), "");
    }
}
