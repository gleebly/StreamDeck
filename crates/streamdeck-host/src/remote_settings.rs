//! Host settings from the Deck's launcher (`SettingsReq`, answered with `SettingsReply`).
//!
//! A request has already passed its PSK tag when it gets here. What this adds, before the request reaches the same
//! `handle_control` the control socket uses:
//! - **Challenges:** a change has to carry a challenge from a recent reply, so a recorded change cannot be played back
//!   once that challenge has expired. A read carries the launcher's challenge too while it has a recent one; a read
//!   with an expired one is dropped. Only a launcher's first read carries none.
//! - **Copies:** the nonce of every change with a current challenge is remembered for as long as that challenge is
//!   accepted, and a copy is dropped. Reads and expired changes are not remembered: a copy of one changes nothing and
//!   only gets a reply, so it cannot fill the memory either.
//! - **Rate:** two token buckets, shared by all senders because a sender's address proves nothing. Reads (and the
//!   answers to expired changes) have a small one of their own, so copies of an old read cannot use up the changes'.
//!
//! What a copier can still do is use up the reads' bucket with copies of a launcher's first read. The launcher then
//! sees no fresh settings, and once its challenge is old, cannot change them either; jamming the radio does as much.
//!
//! Only explicit on and off travel, never toggle, so a client may repeat a change whose reply was lost.

use crate::control::{ControlCommand, Switch};
use streamdeck_proto::packet::{SettingsAction, SettingsReply, SettingsRequest};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A new challenge is handed out after this long. A challenge is accepted for twice as long after it was made, so one
/// just received is good for at least this long.
const CHALLENGE_PERIOD: Duration = Duration::from_secs(30);
const CHALLENGE_LIFETIME: Duration = Duration::from_secs(60);
/// Most change nonces remembered at once. Past it changes are dropped until old ones are forgotten (fail closed). Only
/// a holder of the key can add one, and an honest launcher sends a few a minute.
const MAX_NONCES: usize = 256;
/// Changes: 8 at once, then 4 a second.
const CHANGES: Bucket = Bucket { burst: 8, refill: Duration::from_millis(250) };
/// Reads and the answers to expired changes: 4 at once, then 2 a second. A launcher reads every 20 s, 4 tries at most.
const READS: Bucket = Bucket { burst: 4, refill: Duration::from_millis(500) };
/// Turned-away requests are summed up in the log at most this often.
const REJECT_SUMMARY_EVERY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Carry this out with `handle_control`, then reply.
    Run(ControlCommand),
    /// An authentic change whose challenge expired: change nothing, reply with a fresh one.
    Stale,
    /// No reply at all, for this reason.
    Drop(&'static str),
}

#[derive(Debug)]
struct Challenge {
    value: [u8; 16],
    made_at: Instant,
}

impl Challenge {
    fn new(now: Instant) -> Self {
        Self { value: rand::random(), made_at: now }
    }

    fn accepts(&self, value: &[u8; 16], now: Instant) -> bool {
        // Not secret, so a plain comparison will do; it only has to be recent.
        self.value == *value && now.saturating_duration_since(self.made_at) < CHALLENGE_LIFETIME
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    burst: u32,
    refill: Duration,
}

#[derive(Debug)]
struct Tokens {
    bucket: Bucket,
    left: u32,
    refilled_at: Instant,
}

impl Tokens {
    fn new(bucket: Bucket, now: Instant) -> Self {
        Self { bucket, left: bucket.burst, refilled_at: now }
    }

    fn take(&mut self, now: Instant) -> bool {
        let Bucket { burst, refill } = self.bucket;
        let elapsed = now.saturating_duration_since(self.refilled_at);
        let earned = u32::try_from(elapsed.as_millis() / refill.as_millis()).unwrap_or(u32::MAX);
        if earned > 0 {
            self.left = self.left.saturating_add(earned).min(burst);
            // A full bucket starts counting afresh; otherwise the part of a refill already waited for is kept.
            self.refilled_at = if self.left == burst { now } else { self.refilled_at + refill * earned };
        }
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
        true
    }
}

#[derive(Debug)]
pub struct RemoteSettings {
    current: Challenge,
    previous: Option<Challenge>,
    /// Nonces of the changes taken, oldest first, with when each arrived.
    nonces: VecDeque<([u8; 16], Instant)>,
    changes: Tokens,
    reads: Tokens,
    /// Requests turned away since the last summary, and when that was.
    rejected: u32,
    summarized_at: Option<Instant>,
}

impl RemoteSettings {
    pub fn new(now: Instant) -> Self {
        Self {
            current: Challenge::new(now),
            previous: None,
            nonces: VecDeque::new(),
            changes: Tokens::new(CHANGES, now),
            reads: Tokens::new(READS, now),
            rejected: 0,
            summarized_at: None,
        }
    }

    /// The challenge to put in a reply now; a new one once the current one is `CHALLENGE_PERIOD` old.
    pub fn challenge(&mut self, now: Instant) -> [u8; 16] {
        if now.saturating_duration_since(self.current.made_at) >= CHALLENGE_PERIOD {
            self.previous = Some(std::mem::replace(&mut self.current, Challenge::new(now)));
        }
        self.current.value
    }

    fn accepts(&self, challenge: &[u8; 16], now: Instant) -> bool {
        self.current.accepts(challenge, now) || self.previous.as_ref().is_some_and(|p| p.accepts(challenge, now))
    }

    /// What to do with an authenticated request.
    pub fn check(&mut self, req: &SettingsRequest, now: Instant) -> Verdict {
        while let Some(&(_, at)) = self.nonces.front()
            && now.saturating_duration_since(at) >= CHALLENGE_LIFETIME
        {
            self.nonces.pop_front();
        }
        let switch = |on| if on { Switch::On } else { Switch::Off };
        let command = match req.action {
            SettingsAction::Get => {
                if req.challenge != [0; 16] && !self.accepts(&req.challenge, now) {
                    return Verdict::Drop("a read with an expired challenge (a copy?)");
                }
                return if self.reads.take(now) {
                    Verdict::Run(ControlCommand::Status)
                } else {
                    Verdict::Drop("too many reads at once")
                };
            }
            SettingsAction::Web(on) => ControlCommand::Web(switch(on)),
            SettingsAction::Virtual(on) => ControlCommand::Virtual(switch(on)),
        };
        if !self.accepts(&req.challenge, now) {
            // Nothing changes, so it is answered like a read: from the reads' bucket and without remembering it.
            return if self.reads.take(now) { Verdict::Stale } else { Verdict::Drop("too many reads at once") };
        }
        if self.nonces.iter().any(|(seen, _)| *seen == req.nonce) {
            return Verdict::Drop("its nonce was used before (a copy)");
        }
        if self.nonces.len() >= MAX_NONCES {
            return Verdict::Drop("too many changes in the last minute");
        }
        // Remembered before the rate check, so that a change dropped for its rate cannot be played back later while
        // its challenge lasts. Only a holder of the key makes new ones; copies stop at the check above.
        self.nonces.push_back((req.nonce, now));
        if !self.changes.take(now) {
            return Verdict::Drop("too many changes at once");
        }
        Verdict::Run(command)
    }

    /// Logs a request turned away (a bad tag or length, or a `Drop`): each one at debug, and at most every
    /// `REJECT_SUMMARY_EVERY` a warning with how many there were, so a flood of junk cannot fill the log.
    pub fn turn_away(&mut self, peer: std::net::SocketAddr, why: &dyn std::fmt::Display, now: Instant) {
        log::debug!("Turned away a settings request from {peer}: {why}");
        if let Some(count) = self.rejected(now) {
            log::warn!("Turned away {count} settings request(s) since the last such note; the latest from {peer}: {why}");
        }
    }

    /// Counts a request turned away. Returns how many were since the last summary when one is due (the first one at
    /// once, then at most every `REJECT_SUMMARY_EVERY`), so the log gets a line, not one per packet.
    fn rejected(&mut self, now: Instant) -> Option<u32> {
        self.rejected = self.rejected.saturating_add(1);
        if self.summarized_at.is_some_and(|at| now.saturating_duration_since(at) < REJECT_SUMMARY_EVERY) {
            return None;
        }
        self.summarized_at = Some(now);
        Some(std::mem::take(&mut self.rejected))
    }
}

/// The reply to a request with `nonce`. `answer` is `handle_control`'s line (`ok web=on virtual=off`, maybe with
/// ` note: <text>` after it, which becomes the reason of a reply that did not fail; or `err <reason>`), `None` for a
/// stale request. Settings the answer does not name come from `web_running` and
/// `virtual_display`, the host's state after the command.
pub fn reply(
    nonce: [u8; 16],
    challenge: [u8; 16],
    answer: Option<&str>,
    web_running: bool,
    virtual_display: bool,
) -> SettingsReply {
    let Some(answer) = answer else {
        return SettingsReply {
            nonce,
            web: web_running,
            virtual_display,
            failed: true,
            stale: true,
            challenge,
            reason: "the request expired; try again".into(),
        };
    };
    let (mut web, mut virt) = (web_running, virtual_display);
    // The last mention wins: `err applied but not saved (...); now web=on virtual=off` ends with the state.
    for word in answer.split_ascii_whitespace() {
        match word {
            "web=on" => web = true,
            "web=off" => web = false,
            "virtual=on" => virt = true,
            "virtual=off" => virt = false,
            _ => {}
        }
    }
    let failed = !answer.starts_with("ok");
    let reason = if failed {
        answer.strip_prefix("err ").unwrap_or(answer)
    } else {
        answer.split_once(" note: ").map_or("", |(_, note)| note)
    };
    SettingsReply {
        nonce,
        web,
        virtual_display: virt,
        failed,
        stale: false,
        challenge,
        reason: reason.trim().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(action: SettingsAction, challenge: [u8; 16], nonce: u8) -> SettingsRequest {
        SettingsRequest { action, challenge, nonce: [nonce; 16] }
    }

    #[test]
    fn requests_map_onto_the_control_commands() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        let c = gate.challenge(t0);
        let cases = [
            (SettingsAction::Get, ControlCommand::Status),
            (SettingsAction::Web(true), ControlCommand::Web(Switch::On)),
            (SettingsAction::Web(false), ControlCommand::Web(Switch::Off)),
            (SettingsAction::Virtual(true), ControlCommand::Virtual(Switch::On)),
            (SettingsAction::Virtual(false), ControlCommand::Virtual(Switch::Off)),
        ];
        for (i, (action, command)) in cases.into_iter().enumerate() {
            assert_eq!(gate.check(&req(action, c, i as u8), t0), Verdict::Run(command));
        }
    }

    #[test]
    fn a_copied_change_is_dropped_and_a_copied_read_changes_nothing() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        let c = gate.challenge(t0);
        let change = req(SettingsAction::Web(false), c, 1);
        assert_eq!(gate.check(&change, t0), Verdict::Run(ControlCommand::Web(Switch::Off)));
        assert!(matches!(gate.check(&change, t0 + Duration::from_secs(1)), Verdict::Drop(_)));
        // Still a copy just before its nonce is forgotten; after that, its challenge has expired with it.
        assert!(matches!(gate.check(&change, t0 + CHALLENGE_LIFETIME - Duration::from_millis(1)), Verdict::Drop(_)));
        assert_eq!(gate.check(&change, t0 + CHALLENGE_LIFETIME), Verdict::Stale);
        assert!(gate.nonces.is_empty(), "the first is forgotten by now, and the expired copy is not remembered");
        // A copied read is answered again (it changes nothing) and is not remembered.
        let read = req(SettingsAction::Get, [0; 16], 2);
        let t1 = t0 + Duration::from_secs(120);
        assert_eq!(gate.check(&read, t1), Verdict::Run(ControlCommand::Status));
        assert_eq!(gate.check(&read, t1), Verdict::Run(ControlCommand::Status));
        assert!(gate.nonces.is_empty());
    }

    #[test]
    fn a_change_needs_a_challenge_from_a_recent_reply() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        let first = gate.challenge(t0);
        // Without one (zeros, or made up), nothing changes.
        assert_eq!(gate.check(&req(SettingsAction::Web(true), [0; 16], 1), t0), Verdict::Stale);
        assert_eq!(gate.check(&req(SettingsAction::Web(true), [7; 16], 2), t0), Verdict::Stale);
        // A new challenge after a period; the one before stays good until its lifetime ends.
        let t1 = t0 + CHALLENGE_PERIOD;
        let second = gate.challenge(t1);
        assert_ne!(first, second);
        assert_eq!(gate.challenge(t1 + Duration::from_secs(1)), second);
        let on = ControlCommand::Virtual(Switch::On);
        assert_eq!(gate.check(&req(SettingsAction::Virtual(true), first, 3), t1), Verdict::Run(on));
        let late = t0 + CHALLENGE_LIFETIME;
        assert_eq!(gate.check(&req(SettingsAction::Virtual(true), first, 4), late), Verdict::Stale);
        assert_eq!(gate.check(&req(SettingsAction::Virtual(true), second, 5), late), Verdict::Run(on));
        // Asked long after the last reply, the next reply's challenge is fresh and the one before it is dead.
        let much_later = late + Duration::from_secs(600);
        let third = gate.challenge(much_later);
        assert_eq!(gate.check(&req(SettingsAction::Virtual(true), second, 6), much_later), Verdict::Stale);
        assert_eq!(gate.check(&req(SettingsAction::Virtual(true), third, 7), much_later), Verdict::Run(on));
    }

    #[test]
    fn a_read_with_an_expired_challenge_is_dropped_without_a_token() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        let c = gate.challenge(t0);
        assert_eq!(gate.check(&req(SettingsAction::Get, c, 1), t0), Verdict::Run(ControlCommand::Status));
        let late = t0 + CHALLENGE_LIFETIME;
        let left = gate.reads.left;
        for nonce in 2..50 {
            assert!(matches!(gate.check(&req(SettingsAction::Get, c, nonce), late), Verdict::Drop(_)));
        }
        assert_eq!(gate.reads.left, left);
        assert!(matches!(gate.check(&req(SettingsAction::Get, [9; 16], 50), t0), Verdict::Drop(_)), "made up");
    }

    #[test]
    fn reads_and_changes_each_have_a_bucket_that_refills() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        let c = gate.challenge(t0);
        let mut nonce = 0u8;
        let mut ask = |gate: &mut RemoteSettings, action, at| {
            nonce += 1;
            gate.check(&req(action, c, nonce), at)
        };
        let status = Verdict::Run(ControlCommand::Status);
        let off = Verdict::Run(ControlCommand::Web(Switch::Off));
        for _ in 0..READS.burst {
            assert_eq!(ask(&mut gate, SettingsAction::Get, t0), status);
        }
        assert!(matches!(ask(&mut gate, SettingsAction::Get, t0), Verdict::Drop(_)));
        // Reads used up leave the changes theirs, and the other way round.
        for _ in 0..CHANGES.burst {
            assert_eq!(ask(&mut gate, SettingsAction::Web(false), t0), off);
        }
        assert!(matches!(ask(&mut gate, SettingsAction::Web(false), t0), Verdict::Drop(_)));
        let almost = t0 + READS.refill - Duration::from_millis(1);
        assert!(matches!(ask(&mut gate, SettingsAction::Get, almost), Verdict::Drop(_)));
        assert_eq!(ask(&mut gate, SettingsAction::Get, t0 + READS.refill), status);
        assert!(matches!(ask(&mut gate, SettingsAction::Get, t0 + READS.refill), Verdict::Drop(_)));
        assert_eq!(ask(&mut gate, SettingsAction::Web(false), t0 + CHANGES.refill), off);
        assert!(matches!(ask(&mut gate, SettingsAction::Web(false), t0 + CHANGES.refill), Verdict::Drop(_)));
        // A long pause fills a bucket, never beyond its size.
        let mut tokens = Tokens::new(READS, t0);
        while tokens.take(t0) {}
        let later = t0 + Duration::from_secs(3600);
        assert_eq!((0..10).filter(|_| tokens.take(later)).count(), READS.burst as usize);
    }

    #[test]
    fn a_full_nonce_memory_fails_closed_until_old_nonces_expire() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        let c = gate.challenge(t0);
        let change = |i: usize, challenge| SettingsRequest {
            action: SettingsAction::Virtual(true),
            challenge,
            nonce: std::array::from_fn(|b| (i >> (8 * (b % 2))) as u8),
        };
        // Changes beyond the rate are dropped but remembered, so they cannot be played back later either.
        let ran = (0..MAX_NONCES)
            .filter(|&i| gate.check(&change(i, c), t0) == Verdict::Run(ControlCommand::Virtual(Switch::On)))
            .count();
        assert_eq!(ran, CHANGES.burst as usize);
        assert_eq!(gate.nonces.len(), MAX_NONCES);
        let t1 = t0 + Duration::from_secs(30);
        assert_eq!(gate.check(&change(MAX_NONCES, c), t1), Verdict::Drop("too many changes in the last minute"));
        // Reads do not need the memory.
        assert_eq!(gate.check(&req(SettingsAction::Get, [0; 16], 1), t1), Verdict::Run(ControlCommand::Status));
        let t2 = t0 + CHALLENGE_LIFETIME;
        let fresh = gate.challenge(t2);
        let on = Verdict::Run(ControlCommand::Virtual(Switch::On));
        assert_eq!(gate.check(&change(MAX_NONCES, fresh), t2), on);
        assert_eq!(gate.nonces.len(), 1);
    }

    #[test]
    fn copies_of_an_old_read_or_change_neither_fill_the_memory_nor_block_a_change() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        let old = gate.challenge(t0);
        let first_read = req(SettingsAction::Get, [0; 16], 1);
        let old_change = req(SettingsAction::Web(true), old, 2);
        assert_eq!(gate.check(&old_change, t0), Verdict::Run(ControlCommand::Web(Switch::On)));
        // Ten minutes of copies, five a second, long after both nonces would have been forgotten.
        let mut t = t0 + CHALLENGE_LIFETIME;
        let end = t + Duration::from_secs(600);
        let mut latest = old;
        while t < end {
            for copy in [first_read, old_change] {
                assert_ne!(gate.check(&copy, t), Verdict::Run(ControlCommand::Web(Switch::On)));
            }
            assert!(gate.nonces.is_empty(), "copies are not remembered");
            if t.saturating_duration_since(t0).as_secs().is_multiple_of(20) {
                latest = gate.challenge(t);
            }
            // The real launcher's change, with the challenge of its last reply, goes through.
            if t.saturating_duration_since(t0).as_millis().is_multiple_of(7000) {
                let real = SettingsRequest {
                    action: SettingsAction::Web(false),
                    challenge: latest,
                    nonce: rand::random(),
                };
                assert_eq!(gate.check(&real, t), Verdict::Run(ControlCommand::Web(Switch::Off)));
                gate.nonces.clear();
            }
            t += Duration::from_millis(200);
        }
    }

    #[test]
    fn turned_away_requests_are_summed_up_at_most_every_half_minute() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        assert_eq!(gate.rejected(t0), Some(1));
        for i in 1..100 {
            assert_eq!(gate.rejected(t0 + Duration::from_millis(i * 100)), None);
        }
        assert_eq!(gate.rejected(t0 + REJECT_SUMMARY_EVERY), Some(100));
        assert_eq!(gate.rejected(t0 + REJECT_SUMMARY_EVERY + Duration::from_secs(1)), None);
    }

    /// The packet path in `main`: bytes from a launcher, through the gate and `handle_control`, to the reply's bytes.
    #[test]
    fn launcher_packets_go_through_handle_control_and_back() {
        use streamdeck_proto::packet::{decode_settings_reply, decode_settings_req, encode_settings_reply};
        use streamdeck_proto::packet::{HEADER_LEN, encode_settings_req};
        const PSK: &str = "test key";
        let dir = std::env::temp_dir().join(format!("streamdeck-remote-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = crate::config::HostConfig::load_from(dir.join("host.conf"));
        let mut web = None;
        let mut stopping = None;
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);

        let mut ask = |packet: &[u8]| -> Option<SettingsReply> {
            let req = decode_settings_req(PSK, &packet[HEADER_LEN..]).ok()?;
            let answer = match gate.check(&req, t0) {
                Verdict::Drop(_) => return None,
                Verdict::Stale => None,
                // A test cannot start a real browser server: every start fails as a taken port would.
                Verdict::Run(command) => {
                    let ready = crate::display::Status::Ready;
                    Some(crate::handle_control(command, &mut config, &mut web, &mut stopping, ready, || {
                        Err(anyhow::anyhow!("TCP port 47990 is taken"))
                    }))
                }
            };
            let out = reply(req.nonce, gate.challenge(t0), answer.as_deref(), web.is_some(), config.virtual_display);
            let bytes = encode_settings_reply(PSK, &out);
            decode_settings_reply(PSK, &bytes[HEADER_LEN..]).ok()
        };

        let read = encode_settings_req(PSK, &req(SettingsAction::Get, [0; 16], 1));
        let state = ask(&read).expect("a read is answered");
        // Monitors-off streaming is on by default.
        assert_eq!((state.nonce, state.web, state.virtual_display, state.failed), ([1; 16], false, true, false));

        let off = encode_settings_req(PSK, &req(SettingsAction::Virtual(false), state.challenge, 2));
        let after = ask(&off).expect("a change is answered");
        assert!(!after.virtual_display && !after.failed, "{after:?}");
        assert!(ask(&off).is_none(), "a copy of the change is dropped");

        let web_on = encode_settings_req(PSK, &req(SettingsAction::Web(true), after.challenge, 3));
        let failed = ask(&web_on).expect("a failed change is answered");
        assert!(failed.failed && !failed.web && !failed.virtual_display, "{failed:?}");
        assert!(failed.reason.contains("TCP port 47990 is taken"), "{}", failed.reason);

        let forged = encode_settings_req("another key", &req(SettingsAction::Virtual(true), after.challenge, 4));
        assert!(ask(&forged).is_none());
        assert!(!config.virtual_display, "a request under another key changes nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replies_carry_the_answer_state_and_reason() {
        let ok = reply([1; 16], [2; 16], Some("ok web=on virtual=off"), false, true);
        assert_eq!((ok.web, ok.virtual_display, ok.failed, ok.stale, ok.reason.as_str()), (true, false, false, false, ""));
        assert_eq!((ok.nonce, ok.challenge), ([1; 16], [2; 16]));

        let failed = reply([1; 16], [2; 16], Some("err the browser server did not start: port taken"), false, true);
        assert_eq!(
            (failed.web, failed.virtual_display, failed.failed, failed.reason.as_str()),
            (false, true, true, "the browser server did not start: port taken")
        );

        let unsaved = "err applied but not saved (disk full); now web=off virtual=on";
        let unsaved = reply([1; 16], [2; 16], Some(unsaved), true, false);
        assert_eq!((unsaved.web, unsaved.virtual_display, unsaved.failed), (false, true, true));
        assert!(unsaved.reason.starts_with("applied but not saved"));

        // Monitors-off streaming's extras in the line change nothing in the state read from it.
        let active = reply([1; 16], [2; 16], Some("ok web=off virtual=on fallback=active"), true, false);
        assert_eq!((active.web, active.virtual_display, active.failed), (false, true, false));
        assert_eq!(active.reason, "");
        let note = "ok web=on virtual=off note: saved; it applies when the host captures through KWin (--source auto)";
        let noted = reply([1; 16], [2; 16], Some(note), false, true);
        assert_eq!((noted.web, noted.virtual_display, noted.failed), (true, false, false));
        // The note reaches the Deck as the reason, without the reply counting as failed.
        assert_eq!(noted.reason, "saved; it applies when the host captures through KWin (--source auto)");

        let stale = reply([1; 16], [3; 16], None, true, false);
        assert!(stale.failed && stale.stale && stale.web && !stale.virtual_display);
        assert_eq!(stale.challenge, [3; 16]);
    }
}
