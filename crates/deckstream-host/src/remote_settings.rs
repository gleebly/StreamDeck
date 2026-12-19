//! Host settings from the Deck's launcher (`SettingsReq`, answered with `SettingsReply`).
//!
//! A request has already passed its PSK tag when it gets here. What this adds, before the request reaches the same
//! `handle_control` the control socket uses:
//! - **Copies:** every nonce is remembered for as long as any challenge it could carry is accepted, and a nonce seen
//!   before is dropped. A change also has to carry a challenge from a recent reply, so a recorded change cannot be
//!   played back later, after its nonce was forgotten. A read needs no challenge: a copy of one only gets a reply.
//! - **Rate:** a small token bucket, shared by all senders, because a sender's address proves nothing.
//!
//! Only explicit on and off travel, never toggle, so a client may repeat a change whose reply was lost.

use crate::control::{ControlCommand, Switch};
use deckstream_proto::packet::{SettingsAction, SettingsReply, SettingsRequest};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A new challenge is handed out after this long. A challenge is accepted for twice as long after it was made, so one
/// just received is good for at least this long.
const CHALLENGE_PERIOD: Duration = Duration::from_secs(30);
const CHALLENGE_LIFETIME: Duration = Duration::from_secs(60);
/// Most nonces remembered at once. Past it requests are dropped until old ones are forgotten (fail closed); an honest
/// launcher sends a few a minute.
const MAX_NONCES: usize = 256;
/// Requests taken at once, and one more back every `REFILL`.
const BURST: u32 = 8;
const REFILL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Carry this out with `handle_control`, then reply.
    Run(ControlCommand),
    /// Authentic and new, but its challenge expired: change nothing, reply with a fresh one.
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

#[derive(Debug)]
pub struct RemoteSettings {
    current: Challenge,
    previous: Option<Challenge>,
    /// Nonces of the requests taken, oldest first, with when each arrived.
    nonces: VecDeque<([u8; 16], Instant)>,
    tokens: u32,
    refilled_at: Instant,
}

impl RemoteSettings {
    pub fn new(now: Instant) -> Self {
        Self {
            current: Challenge::new(now),
            previous: None,
            nonces: VecDeque::new(),
            tokens: BURST,
            refilled_at: now,
        }
    }

    /// The challenge to put in a reply now; a new one once the current one is `CHALLENGE_PERIOD` old.
    pub fn challenge(&mut self, now: Instant) -> [u8; 16] {
        if now.saturating_duration_since(self.current.made_at) >= CHALLENGE_PERIOD {
            self.previous = Some(std::mem::replace(&mut self.current, Challenge::new(now)));
        }
        self.current.value
    }

    /// What to do with an authenticated request.
    pub fn check(&mut self, req: &SettingsRequest, now: Instant) -> Verdict {
        while let Some(&(_, at)) = self.nonces.front()
            && now.saturating_duration_since(at) >= CHALLENGE_LIFETIME
        {
            self.nonces.pop_front();
        }
        if self.nonces.iter().any(|(seen, _)| *seen == req.nonce) {
            return Verdict::Drop("its nonce was used before (a copy)");
        }
        if self.nonces.len() >= MAX_NONCES {
            return Verdict::Drop("too many requests in the last minute");
        }
        // Remembered before the rate check, so that a request dropped for its rate cannot be played back later.
        self.nonces.push_back((req.nonce, now));
        if !self.take_token(now) {
            return Verdict::Drop("too many requests at once");
        }
        let switch = |on| if on { Switch::On } else { Switch::Off };
        let command = match req.action {
            SettingsAction::Get => return Verdict::Run(ControlCommand::Status),
            SettingsAction::Web(on) => ControlCommand::Web(switch(on)),
            SettingsAction::Virtual(on) => ControlCommand::Virtual(switch(on)),
        };
        let current = self.current.accepts(&req.challenge, now);
        if current || self.previous.as_ref().is_some_and(|p| p.accepts(&req.challenge, now)) {
            Verdict::Run(command)
        } else {
            Verdict::Stale
        }
    }

    fn take_token(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.refilled_at);
        let earned = u32::try_from(elapsed.as_millis() / REFILL.as_millis()).unwrap_or(u32::MAX);
        if earned > 0 {
            self.tokens = self.tokens.saturating_add(earned).min(BURST);
            // A full bucket starts counting afresh; otherwise the part of a refill already waited for is kept.
            self.refilled_at = if self.tokens == BURST { now } else { self.refilled_at + REFILL * earned };
        }
        if self.tokens == 0 {
            return false;
        }
        self.tokens -= 1;
        true
    }
}

/// The reply to a request with `nonce`. `answer` is `handle_control`'s line (`ok web=on virtual=off`, or
/// `err <reason>`), `None` for a stale request. Settings the answer does not name come from `web_running` and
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
    let reason = if failed { answer.strip_prefix("err ").unwrap_or(answer) } else { "" };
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
    fn a_copy_is_dropped_however_it_arrives() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        let c = gate.challenge(t0);
        let change = req(SettingsAction::Web(false), c, 1);
        assert_eq!(gate.check(&change, t0), Verdict::Run(ControlCommand::Web(Switch::Off)));
        assert!(matches!(gate.check(&change, t0 + Duration::from_secs(1)), Verdict::Drop(_)));
        // Still a copy just before its nonce is forgotten; after that, its challenge has expired with it.
        assert!(matches!(gate.check(&change, t0 + CHALLENGE_LIFETIME - Duration::from_millis(1)), Verdict::Drop(_)));
        assert_eq!(gate.check(&change, t0 + CHALLENGE_LIFETIME), Verdict::Stale);
        // A read is also dropped when copied.
        let read = req(SettingsAction::Get, [0; 16], 2);
        let t1 = t0 + Duration::from_secs(120);
        assert_eq!(gate.check(&read, t1), Verdict::Run(ControlCommand::Status));
        assert!(matches!(gate.check(&read, t1), Verdict::Drop(_)));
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
    fn requests_beyond_the_rate_are_dropped_and_the_bucket_refills() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        let mut nonce = 0u8;
        let mut read = |gate: &mut RemoteSettings, at| {
            nonce += 1;
            gate.check(&req(SettingsAction::Get, [0; 16], nonce), at)
        };
        for _ in 0..BURST {
            assert_eq!(read(&mut gate, t0), Verdict::Run(ControlCommand::Status));
        }
        assert!(matches!(read(&mut gate, t0), Verdict::Drop(_)));
        assert!(matches!(read(&mut gate, t0 + REFILL - Duration::from_millis(1)), Verdict::Drop(_)));
        assert_eq!(read(&mut gate, t0 + REFILL), Verdict::Run(ControlCommand::Status));
        assert!(matches!(read(&mut gate, t0 + REFILL), Verdict::Drop(_)));
        // A long pause fills the bucket, never beyond its size.
        let later = t0 + Duration::from_secs(3600);
        for _ in 0..BURST {
            assert_eq!(read(&mut gate, later), Verdict::Run(ControlCommand::Status));
        }
        assert!(matches!(read(&mut gate, later), Verdict::Drop(_)));
    }

    #[test]
    fn a_full_nonce_memory_fails_closed_until_old_nonces_expire() {
        let t0 = Instant::now();
        let mut gate = RemoteSettings::new(t0);
        for i in 0..MAX_NONCES {
            let nonce: [u8; 16] = std::array::from_fn(|b| (i >> (8 * (b % 2))) as u8);
            gate.check(&SettingsRequest { action: SettingsAction::Get, challenge: [0; 16], nonce }, t0);
        }
        let fresh = req(SettingsAction::Get, [0; 16], 0xEE);
        assert!(matches!(gate.check(&fresh, t0 + Duration::from_secs(30)), Verdict::Drop(_)));
        assert_eq!(gate.check(&fresh, t0 + CHALLENGE_LIFETIME), Verdict::Run(ControlCommand::Status));
    }

    /// The packet path in `main`: bytes from a launcher, through the gate and `handle_control`, to the reply's bytes.
    #[test]
    fn launcher_packets_go_through_handle_control_and_back() {
        use deckstream_proto::packet::{decode_settings_reply, decode_settings_req, encode_settings_reply};
        use deckstream_proto::packet::{HEADER_LEN, encode_settings_req};
        const PSK: &str = "test key";
        let dir = std::env::temp_dir().join(format!("deckstream-remote-settings-{}", std::process::id()));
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
                Verdict::Run(command) => Some(crate::handle_control(command, &mut config, &mut web, &mut stopping, || {
                    Err(anyhow::anyhow!("TCP port 47990 is taken"))
                })),
            };
            let out = reply(req.nonce, gate.challenge(t0), answer.as_deref(), web.is_some(), config.virtual_display);
            let bytes = encode_settings_reply(PSK, &out);
            decode_settings_reply(PSK, &bytes[HEADER_LEN..]).ok()
        };

        let read = encode_settings_req(PSK, &req(SettingsAction::Get, [0; 16], 1));
        let state = ask(&read).expect("a read is answered");
        assert_eq!((state.nonce, state.web, state.virtual_display, state.failed), ([1; 16], false, false, false));

        let on = encode_settings_req(PSK, &req(SettingsAction::Virtual(true), state.challenge, 2));
        let after = ask(&on).expect("a change is answered");
        assert!(after.virtual_display && !after.failed, "{after:?}");
        assert!(ask(&on).is_none(), "a copy of the change is dropped");

        let web_on = encode_settings_req(PSK, &req(SettingsAction::Web(true), after.challenge, 3));
        let failed = ask(&web_on).expect("a failed change is answered");
        assert!(failed.failed && !failed.web && failed.virtual_display, "{failed:?}");
        assert!(failed.reason.contains("TCP port 47990 is taken"), "{}", failed.reason);

        let forged = encode_settings_req("another key", &req(SettingsAction::Virtual(false), after.challenge, 4));
        assert!(ask(&forged).is_none());
        assert!(config.virtual_display, "a request under another key changes nothing");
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

        let stale = reply([1; 16], [3; 16], None, true, false);
        assert!(stale.failed && stale.stale && stale.web && !stale.virtual_display);
        assert_eq!(stale.challenge, [3; 16]);
    }
}
