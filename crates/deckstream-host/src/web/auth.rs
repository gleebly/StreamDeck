//! Who may use the browser stream: anyone with a token from pairing. Pairing takes a six-digit code that the PC
//! shows (a desktop notification, which the Deck's stream shows too) and the browser has to type in.
//!
//! A code lives five minutes and takes five tries; after ten wrong tries within an hour pairing stops for the rest of
//! that hour. With at most ten guesses an hour, finding a code by chance takes an attacker on the LAN some ten
//! thousand hours. Tokens are stored as BLAKE3 hashes, one paired browser per line; deleting a line (or the file)
//! unpairs.

use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);
const TRIES_PER_CODE: u8 = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(60 * 60);
const FAILURES_PER_WINDOW: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairError {
    /// No code is waiting: the browser has to ask for one first.
    NoCode,
    WrongCode {
        tries_left: u8,
    },
    /// Too many wrong tries lately; pairing opens again after this long.
    Locked(Duration),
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
        }
    }
}

struct ActiveCode {
    code: String,
    created: Instant,
    tries: u8,
}

#[derive(Default)]
pub struct Pairing {
    code: Option<ActiveCode>,
    failures: VecDeque<Instant>,
}

impl Pairing {
    /// The code to show on the PC: a new one, or the one still waiting (asking again shows it again).
    pub fn request(&mut self, now: Instant) -> Result<String, PairError> {
        self.check_lock(now)?;
        if let Some(active) = &self.code
            && now.duration_since(active.created) < CODE_LIFETIME
            && active.tries < TRIES_PER_CODE
        {
            return Ok(active.code.clone());
        }
        let code = format!("{:06}", rand::random_range(0..1_000_000u32));
        self.code = Some(ActiveCode { code: code.clone(), created: now, tries: 0 });
        Ok(code)
    }

    /// Whether `guess` is the code waiting; a right guess uses it up.
    pub fn attempt(&mut self, guess: &str, now: Instant) -> Result<(), PairError> {
        self.check_lock(now)?;
        let Some(active) = self.code.as_mut().filter(|a| now.duration_since(a.created) < CODE_LIFETIME) else {
            self.code = None;
            return Err(PairError::NoCode);
        };
        if constant_time_eq(guess.trim().as_bytes(), active.code.as_bytes()) {
            self.code = None;
            return Ok(());
        }
        active.tries += 1;
        let tries_left = TRIES_PER_CODE.saturating_sub(active.tries);
        if tries_left == 0 {
            self.code = None;
        }
        self.failures.push_back(now);
        self.check_lock(now)?;
        Err(PairError::WrongCode { tries_left })
    }

    fn check_lock(&mut self, now: Instant) -> Result<(), PairError> {
        while self.failures.front().is_some_and(|&t| now.duration_since(t) >= FAILURE_WINDOW) {
            self.failures.pop_front();
        }
        if self.failures.len() >= FAILURES_PER_WINDOW {
            self.code = None;
            let oldest = self.failures[self.failures.len() - FAILURES_PER_WINDOW];
            return Err(PairError::Locked(FAILURE_WINDOW.saturating_sub(now.duration_since(oldest))));
        }
        Ok(())
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Browsers paired with this PC, by the hash of their token.
pub struct Clients {
    path: PathBuf,
}

impl Clients {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Read from the file every time, so that deleting a line unpairs at once.
    pub fn is_paired(&self, token: &str) -> bool {
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let hash = blake3::hash(token.as_bytes()).to_hex();
        std::fs::read_to_string(&self.path).is_ok_and(|text| {
            text.lines()
                .filter_map(|line| line.split_whitespace().next())
                .any(|stored| constant_time_eq(stored.as_bytes(), hash.as_bytes()))
        })
    }

    /// Pairs a new browser and returns its token.
    pub fn add(&self, name: &str) -> Result<String> {
        let bytes: [u8; 32] = rand::random();
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let hash = blake3::hash(token.as_bytes()).to_hex();
        let since = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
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

    #[test]
    fn a_code_pairs_once() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let code = p.request(now).unwrap();
        assert_eq!(code.len(), 6);
        assert_eq!(p.request(now).unwrap(), code, "asking again shows the same code");
        assert_eq!(p.attempt(&format!(" {code} "), now), Ok(()));
        assert_eq!(p.attempt(&code, now), Err(PairError::NoCode), "used up");
    }

    #[test]
    fn codes_expire() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let code = p.request(now).unwrap();
        assert_eq!(p.attempt(&code, now + CODE_LIFETIME), Err(PairError::NoCode));
    }

    #[test]
    fn wrong_tries_use_up_the_code_then_lock_pairing() {
        let mut p = Pairing::default();
        let now = Instant::now();
        let code = p.request(now).unwrap();
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for left in (1..TRIES_PER_CODE).rev() {
            assert_eq!(p.attempt(wrong, now), Err(PairError::WrongCode { tries_left: left }));
        }
        assert_eq!(p.attempt(wrong, now), Err(PairError::WrongCode { tries_left: 0 }));
        assert_eq!(p.attempt(&code, now), Err(PairError::NoCode), "five wrong tries end the code");

        let code = p.request(now).unwrap();
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for _ in 0..TRIES_PER_CODE - 1 {
            assert!(matches!(p.attempt(wrong, now), Err(PairError::WrongCode { .. })));
        }
        assert!(matches!(p.attempt(wrong, now), Err(PairError::Locked(_))), "ten wrong tries lock");
        assert!(matches!(p.request(now), Err(PairError::Locked(_))));
        assert!(p.request(now + FAILURE_WINDOW).is_ok(), "the lock lifts after an hour");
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
}
