//! Who may use the browser stream: anyone with a token from pairing. Pairing takes a six-digit code that the PC
//! shows (a desktop notification, which the Deck's stream shows too) and the browser has to type in.
//!
//! A code belongs to the address that asked for it: only guesses from that address can pair with it, so someone who
//! reads the code off the screen (or off the Deck's picture, which crosses the network unencrypted) cannot pair with
//! it from elsewhere, and their wrong guesses cannot use it up either. A code lives five minutes and takes five tries.
//! Each address gets five wrong tries an hour, and all addresses together fifty, after which pairing stops for the
//! rest of that hour. Tokens are stored as BLAKE3 hashes, one paired browser per line; deleting a line (or the file)
//! unpairs.
//!
//! Why guessing does not work: an address can only guess at its own code, which the PC shows on its screen and not to
//! the browser. Every code is a fresh random one of a million, and only guesses at a code count toward the fifty an
//! hour, so finding one by chance takes about 1 000 000 / 50 = 20 000 hours, more than two years, of guessing that
//! can't go unnoticed: every code an attacker asks for pops up as a notification on the PC. Wrong guesses from
//! addresses that own no code can never pair; they count against that address only, so that they cannot lock
//! everyone else out.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);
const TRIES_PER_CODE: u8 = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(60 * 60);
const FAILURES_PER_PEER: usize = 5;
/// A backstop for an attacker with many addresses (IPv6 hands out plenty).
const FAILURES_IN_ALL: usize = 50;
/// Each code is a notification over whatever runs on the PC, so one address gets at most one every this long, be it
/// a new code or the same one again.
const ANNOUNCE_EVERY: Duration = Duration::from_secs(30);
/// Codes waiting at once, one per address, so that a crowd of addresses cannot fill the screen with notifications.
const LIVE_CODES: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairError {
    /// No code is waiting for this address: the browser has to ask for one first.
    NoCode,
    WrongCode {
        tries_left: u8,
    },
    /// Too many wrong tries lately, from this address or all of them; pairing opens again after this long.
    Locked(Duration),
    /// The last notification for this address was too recent; a new code may be asked for after this long.
    TooSoon(Duration),
    /// Other browsers' codes are waiting.
    Busy,
}

impl std::fmt::Display for PairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCode => write!(f, "No code is waiting. Ask for a new one."),
            Self::WrongCode { tries_left: 0 } => write!(f, "Wrong code. Ask for a new one."),
            Self::WrongCode { tries_left } => write!(f, "Wrong code, {tries_left} tries left."),
            Self::Locked(d) => {
                write!(f, "Too many wrong codes. Pairing opens again in {} minutes.", d.as_secs().div_ceil(60).max(1))
            }
            Self::TooSoon(d) => write!(f, "Wait {} seconds before asking for a new code.", d.as_secs().max(1)),
            Self::Busy => write!(f, "Other browsers are pairing. Try again in a few minutes."),
        }
    }
}

/// A code waiting for a browser, for the local control socket only (never served over HTTP): whoever reads it could
/// pair from that address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingWebPairing {
    pub peer_ip: String,
    pub code: String,
    pub expires_in_secs: u64,
}

/// A code to show on the PC, and whether to show it now: asking again for a code still waiting shows it again only
/// once in a while.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requested {
    pub code: String,
    pub announce: bool,
}

struct ActiveCode {
    code: String,
    created: Instant,
    tries: u8,
}

#[derive(Default)]
struct Peer {
    code: Option<ActiveCode>,
    failures: VecDeque<Instant>,
    announced: Option<Instant>,
}

#[derive(Default)]
pub struct Pairing {
    peers: HashMap<IpAddr, Peer>,
    failures: VecDeque<Instant>,
}

impl Pairing {
    /// The code to show on the PC for the browser at `ip`: a new one, or the one still waiting for it.
    pub fn request(&mut self, ip: IpAddr, now: Instant) -> Result<Requested, PairError> {
        let ip = ip.to_canonical();
        self.tidy(now);
        self.check_lock(ip, now)?;
        let live = self.peers.values().filter(|p| p.code.is_some()).count();
        if let Some(peer) = self.peers.get_mut(&ip) {
            let since_announced = peer.announced.map(|t| now.duration_since(t));
            let may_announce = since_announced.is_none_or(|d| d >= ANNOUNCE_EVERY);
            if let Some(active) = &peer.code {
                let code = active.code.clone();
                if may_announce {
                    peer.announced = Some(now);
                }
                return Ok(Requested { code, announce: may_announce });
            }
            if let Some(since) = since_announced.filter(|_| !may_announce) {
                return Err(PairError::TooSoon(ANNOUNCE_EVERY - since));
            }
        }
        if live >= LIVE_CODES {
            return Err(PairError::Busy);
        }
        let peer = self.peers.entry(ip).or_default();
        let code = format!("{:06}", rand::random_range(0..1_000_000u32));
        peer.code = Some(ActiveCode { code: code.clone(), created: now, tries: 0 });
        peer.announced = Some(now);
        Ok(Requested { code, announce: true })
    }

    /// Whether `guess` from `ip` is the code waiting for that address; a right guess uses it up.
    pub fn attempt(&mut self, ip: IpAddr, guess: &str, now: Instant) -> Result<(), PairError> {
        let ip = ip.to_canonical();
        self.tidy(now);
        self.check_lock(ip, now)?;
        let others_waiting = self.peers.iter().any(|(&other, p)| other != ip && p.code.is_some());
        let Some(peer) = self.peers.get_mut(&ip).filter(|p| p.code.is_some()) else {
            // A guess at someone else's code (or a page left open past its code's life, if no other code waits,
            // which costs nothing). It could never pair, so it only counts against this address.
            if others_waiting {
                self.peers.entry(ip).or_default().failures.push_back(now);
                self.check_lock(ip, now)?;
            }
            return Err(PairError::NoCode);
        };
        let Some(active) = peer.code.as_mut() else { return Err(PairError::NoCode) };
        if constant_time_eq(guess.trim().as_bytes(), active.code.as_bytes()) {
            peer.code = None;
            return Ok(());
        }
        active.tries += 1;
        let tries_left = TRIES_PER_CODE.saturating_sub(active.tries);
        if tries_left == 0 {
            peer.code = None;
        }
        peer.failures.push_back(now);
        self.failures.push_back(now);
        self.check_lock(ip, now)?;
        Err(PairError::WrongCode { tries_left })
    }

    /// The codes waiting now, by address.
    pub fn pending(&self, now: Instant) -> Vec<PendingWebPairing> {
        let mut pending: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(ip, peer)| {
                let active = peer.code.as_ref()?;
                let left = CODE_LIFETIME.checked_sub(now.saturating_duration_since(active.created))?;
                (!left.is_zero()).then(|| PendingWebPairing {
                    peer_ip: ip.to_string(),
                    code: active.code.clone(),
                    expires_in_secs: left.as_secs().max(1),
                })
            })
            .collect();
        pending.sort_by(|a, b| a.peer_ip.cmp(&b.peer_ip));
        pending
    }

    /// Ends the code waiting for `ip`, if one is; true when there was one. Failures stay counted.
    pub fn cancel(&mut self, ip: IpAddr) -> bool {
        self.peers.get_mut(&ip.to_canonical()).and_then(|peer| peer.code.take()).is_some()
    }

    /// Forgets expired codes, failures older than the window and addresses with nothing left to remember, so that the
    /// map stays as small as the limits above keep it.
    fn tidy(&mut self, now: Instant) {
        let old = |t: &Instant| now.duration_since(*t) >= FAILURE_WINDOW;
        while self.failures.front().is_some_and(old) {
            self.failures.pop_front();
        }
        self.peers.retain(|_, peer| {
            if peer.code.as_ref().is_some_and(|c| now.duration_since(c.created) >= CODE_LIFETIME) {
                peer.code = None;
            }
            while peer.failures.front().is_some_and(old) {
                peer.failures.pop_front();
            }
            peer.code.is_some()
                || !peer.failures.is_empty()
                || peer.announced.is_some_and(|t| now.duration_since(t) < ANNOUNCE_EVERY)
        });
    }

    fn check_lock(&mut self, ip: IpAddr, now: Instant) -> Result<(), PairError> {
        let locked_for = |failures: &VecDeque<Instant>, limit: usize| {
            (failures.len() >= limit)
                .then(|| FAILURE_WINDOW.saturating_sub(now.duration_since(failures[failures.len() - limit])))
        };
        if let Some(wait) = locked_for(&self.failures, FAILURES_IN_ALL) {
            self.peers.values_mut().for_each(|p| p.code = None);
            return Err(PairError::Locked(wait));
        }
        if let Some(peer) = self.peers.get_mut(&ip)
            && let Some(wait) = locked_for(&peer.failures, FAILURES_PER_PEER)
        {
            peer.code = None;
            return Err(PairError::Locked(wait));
        }
        Ok(())
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A paired browser as the control socket shows it: never its token, which the PC does not keep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowserDevice {
    /// The first 16 characters of `hash`.
    pub id: String,
    pub hash: String,
    pub name: String,
    pub paired_at: u64,
}

/// One line of the file: `<hash> <paired at> <name>`; a line with only a hash is a browser paired with no name.
fn parse_client_line(line: &str) -> Option<BrowserDevice> {
    let mut parts = line.trim().splitn(3, ' ');
    let hash = parts.next().filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let paired_at = parts.next().and_then(|t| t.parse().ok()).unwrap_or(0);
    let name = parts.next().map(str::trim).filter(|n| !n.is_empty()).unwrap_or("browser");
    let hash = hash.to_ascii_lowercase();
    Some(BrowserDevice { id: hash[..16].to_string(), hash, name: name.to_string(), paired_at })
}

/// `id_or_hash` names `device`: its whole hash, or the 16-character id. Nothing shorter, so that a prefix cannot name
/// many browsers at once.
pub fn names_client(hash: &str, id_or_hash: &str) -> bool {
    let wanted = id_or_hash.trim().to_ascii_lowercase();
    match wanted.len() {
        64 => wanted == hash,
        16 => hash.starts_with(&wanted),
        _ => false,
    }
}

/// Changes to the file (pairing on the browser server's thread, renaming and removing from the main loop) take turns,
/// so that a rewrite cannot lose a pairing appended meanwhile.
static CLIENTS_FILE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Browsers paired with this PC, by the hash of their token.
pub struct Clients {
    path: PathBuf,
}

impl Clients {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Read from the file every time, so that deleting a line unpairs at once. The server asks `identify`, which says
    /// who as well.
    #[cfg(test)]
    pub fn is_paired(&self, token: &str) -> bool {
        self.identify(token).is_some()
    }

    /// The hash and name of the browser holding `token`, if it is paired; read from the file every time, so that
    /// deleting a line unpairs at once. Every stored hash is compared, in constant time each, so the time taken does
    /// not tell which line matched.
    pub fn identify(&self, token: &str) -> Option<(String, String)> {
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let hash = blake3::hash(token.as_bytes()).to_hex();
        let text = std::fs::read_to_string(&self.path).ok()?;
        let mut found = None;
        for device in text.lines().filter_map(parse_client_line) {
            if constant_time_eq(device.hash.as_bytes(), hash.as_bytes()) && found.is_none() {
                found = Some((device.hash, device.name));
            }
        }
        found
    }

    pub fn list_clients(&self) -> Vec<BrowserDevice> {
        std::fs::read_to_string(&self.path)
            .map(|text| text.lines().filter_map(parse_client_line).collect())
            .unwrap_or_default()
    }

    /// False when no paired browser is named so; an error for a bad name, two browsers with that id, or a failed write.
    pub fn rename_client(&self, id_or_hash: &str, new_name: &str) -> Result<bool> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 48 || trimmed.chars().any(char::is_control) {
            bail!("a name has to be 1 to 48 characters, without control characters");
        }
        let name = clean_name(trimmed);
        self.rewrite(id_or_hash, |device| Some(format!("{} {} {name}", device.hash, device.paired_at)))
    }

    /// False when no paired browser is named so. Its token stops working at once.
    pub fn remove_client(&self, id_or_hash: &str) -> Result<bool> {
        self.rewrite(id_or_hash, |_| None)
    }

    /// Writes the file anew with the one browser named `id_or_hash` replaced by `change` (or left out for `None`), and
    /// every other line as it was.
    fn rewrite(&self, id_or_hash: &str, change: impl Fn(&BrowserDevice) -> Option<String>) -> Result<bool> {
        let _turn = CLIENTS_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        let named = |line: &str| parse_client_line(line).filter(|d| names_client(&d.hash, id_or_hash));
        match text.lines().filter(|line| named(line).is_some()).count() {
            0 => return Ok(false),
            1 => {}
            _ => bail!("more than one paired browser has the id {id_or_hash}; use its whole hash"),
        }
        let mut out = String::with_capacity(text.len());
        for line in text.lines() {
            let replacement = match named(line) {
                Some(device) => change(&device),
                None => Some(line.to_string()),
            };
            if let Some(line) = replacement {
                out.push_str(&line);
                out.push('\n');
            }
        }
        crate::devices::write_private_atomic(&self.path, out.as_bytes())?;
        Ok(true)
    }

    /// Pairs a new browser and returns its token.
    pub fn add(&self, name: &str) -> Result<String> {
        let bytes: [u8; 32] = rand::random();
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let hash = blake3::hash(token.as_bytes()).to_hex();
        let since = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let _turn = CLIENTS_FILE.lock().unwrap_or_else(|e| e.into_inner());
        append_private(&self.path, &format!("{hash} {since} {}\n", clean_name(name)))?;
        Ok(token)
    }
}

/// A browser's own description of itself, as far as it is safe to write into a file of one line per browser.
pub fn clean_name(name: &str) -> String {
    let cleaned: String =
        name.chars().filter(|c| c.is_ascii_alphanumeric() || " ._-()".contains(*c)).take(48).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() { "browser".to_string() } else { cleaned.to_string() }
}

fn append_private(path: &Path, line: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {parent:?}"))?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(path).with_context(|| format!("opening {path:?}"))?;
    f.write_all(line.as_bytes()).with_context(|| format!("writing {path:?}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([192, 168, 5, last])
    }

    fn wrong(code: &str) -> &'static str {
        if code == "000000" { "000001" } else { "000000" }
    }

    #[test]
    fn a_code_pairs_once() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let first = p.request(ip(1), now).unwrap();
        assert_eq!(first.code.len(), 6);
        assert!(first.announce);
        let again = p.request(ip(1), now + ANNOUNCE_EVERY).unwrap();
        assert_eq!(again, Requested { code: first.code.clone(), announce: true }, "asking again shows the same code");
        assert_eq!(p.attempt(ip(1), &format!(" {} ", first.code), now), Ok(()));
        assert_eq!(p.attempt(ip(1), &first.code, now), Err(PairError::NoCode), "used up");
    }

    #[test]
    fn the_same_address_as_ipv4_mapped_ipv6_is_the_same_peer() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let code = p.request(ip(1), now).unwrap().code;
        let mapped: IpAddr = "::ffff:192.168.5.1".parse().unwrap();
        assert_eq!(p.attempt(mapped, &code, now), Ok(()));
    }

    #[test]
    fn codes_expire() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let code = p.request(ip(1), now).unwrap().code;
        assert_eq!(p.attempt(ip(1), &code, now + CODE_LIFETIME), Err(PairError::NoCode));
        assert_eq!(p.attempt(ip(1), &code, now + CODE_LIFETIME), Err(PairError::NoCode), "that cost nothing");
        assert!(p.request(ip(1), now + CODE_LIFETIME).unwrap().announce, "a new code");
    }

    #[test]
    fn another_address_can_neither_use_nor_burn_the_code() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let code = p.request(ip(1), now).unwrap().code;
        assert_eq!(p.attempt(ip(2), &code, now), Err(PairError::NoCode), "the right code from elsewhere");
        for _ in 0..FAILURES_PER_PEER - 2 {
            assert_eq!(p.attempt(ip(2), wrong(&code), now), Err(PairError::NoCode));
        }
        assert!(matches!(p.attempt(ip(2), &code, now), Err(PairError::Locked(_))), "it counts against that address");
        assert!(matches!(p.request(ip(2), now), Err(PairError::Locked(_))));
        assert_eq!(p.attempt(ip(1), wrong(&code), now), Err(PairError::WrongCode { tries_left: TRIES_PER_CODE - 1 }));
        assert_eq!(p.attempt(ip(1), &code, now), Ok(()), "the owner's code and tries were left alone");
    }

    #[test]
    fn wrong_tries_lock_only_that_address() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let code = p.request(ip(1), now).unwrap().code;
        for left in (1..TRIES_PER_CODE).rev() {
            assert_eq!(p.attempt(ip(1), wrong(&code), now), Err(PairError::WrongCode { tries_left: left }));
        }
        assert!(matches!(p.attempt(ip(1), wrong(&code), now), Err(PairError::Locked(_))), "five wrong tries lock");
        assert!(matches!(p.attempt(ip(1), &code, now), Err(PairError::Locked(_))), "and end the code");
        assert!(matches!(p.request(ip(1), now + ANNOUNCE_EVERY), Err(PairError::Locked(_))));

        let other = p.request(ip(2), now).unwrap().code;
        assert_eq!(p.attempt(ip(2), &other, now), Ok(()), "everyone else can still pair");

        let later = now + FAILURE_WINDOW;
        let code = p.request(ip(1), later).unwrap().code;
        assert_eq!(p.attempt(ip(1), &code, later), Ok(()), "the lock lifts after an hour");
    }

    #[test]
    fn many_addresses_together_lock_pairing_for_everyone() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let mut failures = 0;
        let mut last = Ok(());
        for peer in 10..=100 {
            // Each address asks for its own code (none of them sees it) and guesses until it is locked out.
            let t = now + Duration::from_secs(u64::from(peer));
            let Ok(code) = p.request(ip(peer), t) else { break };
            for _ in 0..FAILURES_PER_PEER {
                last = p.attempt(ip(peer), wrong(&code.code), t);
                failures += 1;
                if failures == FAILURES_IN_ALL {
                    break;
                }
            }
            if failures == FAILURES_IN_ALL {
                break;
            }
        }
        assert!(matches!(last, Err(PairError::Locked(_))));
        let t = now + Duration::from_secs(200);
        assert!(matches!(p.request(ip(1), t), Err(PairError::Locked(_))), "the backstop stops everyone");
        assert!(p.request(ip(1), now + FAILURE_WINDOW + Duration::from_secs(200)).is_ok(), "for an hour");
    }

    #[test]
    fn asking_again_announces_at_most_every_thirty_seconds() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let code = p.request(ip(1), now).unwrap().code;
        let quiet = Requested { code: code.clone(), announce: false };
        assert_eq!(p.request(ip(1), now + Duration::from_secs(1)), Ok(quiet.clone()));
        assert_eq!(p.request(ip(1), now + ANNOUNCE_EVERY - Duration::from_millis(1)), Ok(quiet.clone()));
        let t = now + ANNOUNCE_EVERY;
        assert_eq!(p.request(ip(1), t), Ok(Requested { code: code.clone(), announce: true }));
        assert_eq!(p.request(ip(1), t + Duration::from_secs(29)), Ok(quiet), "counted from the last announcement");
    }

    #[test]
    fn a_new_code_waits_for_the_cooldown() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let code = p.request(ip(1), now).unwrap().code;
        assert_eq!(p.attempt(ip(1), &code, now), Ok(()));
        let t = now + Duration::from_secs(10);
        assert_eq!(p.request(ip(1), t), Err(PairError::TooSoon(Duration::from_secs(20))));
        assert!(p.request(ip(1), now + ANNOUNCE_EVERY).unwrap().announce);
    }

    #[test]
    fn only_a_few_codes_wait_at_once() {
        let mut p = Pairing::default();
        let now = Instant::now();
        for peer in 0..LIVE_CODES as u8 {
            assert!(p.request(ip(peer), now).unwrap().announce);
        }
        assert_eq!(p.request(ip(200), now), Err(PairError::Busy));
        assert!(p.request(ip(200), now + CODE_LIFETIME).unwrap().announce, "until the others expire");
    }

    #[test]
    fn forgets_addresses_with_nothing_to_remember() {
        let mut p = Pairing::default();
        let now = Instant::now();
        for peer in 0..LIVE_CODES as u8 {
            p.request(ip(peer), now).unwrap();
        }
        let _ = p.attempt(ip(100), "123456", now);
        let _ = p.request(ip(101), now);
        assert_eq!(p.peers.len(), LIVE_CODES + 1, "the failed guess stays for its hour");
        p.tidy(now + FAILURE_WINDOW);
        assert!(p.peers.is_empty());
    }

    #[test]
    fn tokens_are_stored_hashed_and_checked() {
        let dir = std::env::temp_dir().join(format!("ds-web-auth-{}", std::process::id()));
        let path = dir.join("web-clients");
        let _ = std::fs::remove_file(&path);
        let clients = Clients::new(path.clone());
        let token = clients.add("Living room TV; rm -rf /\n").unwrap();
        assert!(clients.is_paired(&token));
        assert!(!clients.is_paired(&"0".repeat(64)));
        assert!(!clients.is_paired("short"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&token), "only the hash is kept");
        assert_eq!(text.lines().count(), 1);
        assert!(text.ends_with(" Living room TV rm -rf\n"), "{text:?}");
        std::fs::write(&path, "").unwrap();
        assert!(!clients.is_paired(&token), "deleting the line unpairs");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pending_codes_are_listed_and_can_be_cancelled() {
        let mut p = Pairing::default();
        let now = Instant::now();
        assert!(p.pending(now).is_empty());
        let code = p.request(ip(1), now).unwrap().code;
        let later = now + Duration::from_secs(60);
        assert_eq!(
            p.pending(later),
            vec![PendingWebPairing { peer_ip: "192.168.5.1".into(), code: code.clone(), expires_in_secs: 240 }]
        );
        assert!(p.pending(now + CODE_LIFETIME).is_empty(), "expired");
        let mapped: IpAddr = "::ffff:192.168.5.1".parse().unwrap();
        assert!(!p.cancel(ip(2)), "no code for that address");
        assert!(p.cancel(mapped), "the same address in IPv6 form");
        assert!(!p.cancel(ip(1)), "already gone");
        assert_eq!(p.attempt(ip(1), &code, now), Err(PairError::NoCode), "a cancelled code cannot pair");
        assert!(p.pending(now).is_empty());
    }

    fn clients_in(name: &str) -> (PathBuf, Clients) {
        let dir = std::env::temp_dir().join(format!("ds-web-clients-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("web-clients");
        (dir, Clients::new(path))
    }

    #[test]
    fn identifies_lists_renames_and_removes_browsers() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, clients) = clients_in("crud");
        assert!(clients.list_clients().is_empty());
        assert!(!clients.remove_client(&"0".repeat(16)).unwrap(), "no file yet");
        let tv = clients.add("Living room TV").unwrap();
        let laptop = clients.add("Laptop").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.join("web-clients")), 0o600);
        let (tv_hash, tv_name) = clients.identify(&tv).unwrap();
        assert_eq!(tv_name, "Living room TV");
        assert_eq!(tv_hash, blake3::hash(tv.as_bytes()).to_hex().to_string());
        assert!(clients.identify(&"f".repeat(64)).is_none());
        assert!(clients.identify("short").is_none());

        let list = clients.list_clients();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, tv_hash[..16]);
        assert!(list[0].paired_at > 0);
        let json = serde_json::to_string(&list).unwrap();
        assert!(!json.contains(&tv) && !json.contains(&laptop), "tokens are never shown");

        assert!(clients.rename_client(&list[0].id, "Bedroom TV").unwrap());
        assert_eq!(clients.identify(&tv).unwrap().1, "Bedroom TV");
        assert!(clients.rename_client(&list[0].id, "").is_err());
        assert!(clients.rename_client(&list[0].id, "a\nb").is_err());
        assert!(!clients.rename_client("abc", "Too short an id").unwrap(), "only a 16- or 64-character id names one");
        assert!(!clients.rename_client("", "Everyone").unwrap());
        assert_eq!(mode(&dir.join("web-clients")), 0o600, "still private after a rewrite");

        assert!(clients.remove_client(&tv_hash.to_ascii_uppercase()).unwrap(), "the whole hash, any case");
        assert!(!clients.is_paired(&tv), "removing unpairs at once");
        assert!(clients.is_paired(&laptop), "the others stay");
        assert!(!clients.remove_client(&tv_hash).unwrap());
        assert_eq!(clients.list_clients().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_rewrite_keeps_lines_it_does_not_understand() {
        let (dir, clients) = clients_in("keep");
        let tv = clients.add("TV").unwrap();
        let path = dir.join("web-clients");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("# a note someone wrote\n");
        std::fs::write(&path, &text).unwrap();
        let id = clients.list_clients()[0].id.clone();
        assert!(clients.rename_client(&id, "Big TV").unwrap());
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.ends_with(" Big TV\n# a note someone wrote\n"), "{after:?}");
        assert!(clients.is_paired(&tv));
        // Two lines sharing an id are refused rather than both changed.
        let line = after.lines().next().unwrap().to_string();
        std::fs::write(&path, format!("{line}\n{line}\n")).unwrap();
        assert!(clients.remove_client(&id).is_err());
        assert_eq!(clients.list_clients().len(), 2, "nothing changed");
        let _ = std::fs::remove_dir_all(dir);
    }
}
