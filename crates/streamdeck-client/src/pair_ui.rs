//! The controller-first PC picker: paired PCs to connect to, PCs on the network to pair with, an address typed in on
//! an on-screen keypad, and the six-digit code the PC shows.
//!
//! `PairUiState` is the whole screen as plain data: inputs go in, `PickCommand`s come out, and results of the
//! network work it asked for come back through `on_*`. It is tested without SDL. `run_host_picker` draws it, maps
//! gamepad, touch, mouse and keyboard onto it, and runs the commands on worker threads so the screen never waits on
//! the network.

use crate::font::{FontCache, measure_text};
use crate::hosts::{HostStore, SavedHost, now_unix};
use crate::launcher::format_last_played;
use crate::net::{self, DiscoveredHost, PairConfirmOutcome, PairInitOutcome, PendingClientPair};
use crate::pointer::normalize_wheel_y;
use crate::theme::{self, Icon, PillStyle, UiScale};
use crate::ui::{SdlApp, read_merged_controllers};
use anyhow::Result;
use streamdeck_proto::packet::{PairChallengeStatus, buttons};
use streamdeck_proto::pairing::PIN_LEN;
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::{Mod, Scancode};
use sdl2::mouse::{MouseButton, MouseWheelDirection};
use sdl2::pixels::Color;
use sdl2::rect::Rect;
use sdl2::render::Canvas;
use sdl2::video::Window;
use std::net::SocketAddr;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The on-screen keypad for an address: digits, letters and the punctuation of IPv4, IPv6 and host names.
pub const MANUAL_KEYS: &[&[&str]] = &[
    &["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"],
    &["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"],
    &["k", "l", "m", "n", "o", "p", "q", "r", "s", "t"],
    &["u", "v", "w", "x", "y", "z", ".", ":", "-", "[", "]"],
    &["Del", "Clear", "Connect"],
];
/// The code keypad, three across.
pub const PIN_KEYS: [&str; 12] = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "Del", "0", "Pair"];
const PIN_KEY_DEL: usize = 9;
const PIN_KEY_PAIR: usize = 11;
/// Longest address typed in: an IPv6 address with brackets and port fits easily.
pub const MAX_MANUAL_LEN: usize = 64;
/// How long a scan of the network listens.
const SCAN_FOR: Duration = Duration::from_millis(1200);
/// The network is scanned again this often while the list is shown.
const RESCAN_EVERY: Duration = Duration::from_secs(10);
const PROBE_FOR: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Browse,
    Manual,
    Pin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedButton {
    Connect,
    RePair,
    Remove,
}

/// What is focused on the list of PCs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseFocus {
    Saved(usize, SavedButton),
    Found(usize),
    ScanAgain,
    Manual,
}

/// What a line of status says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    Warning,
    Error,
}

/// Everything a player can do, whatever they do it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiInput {
    Up,
    Down,
    Left,
    Right,
    /// A, Space, a tap: the focused thing.
    Accept,
    /// Enter on a keyboard: submit what was typed.
    Submit,
    /// B, Esc.
    Back,
    /// X: scan again on the list, delete a character on a keypad.
    Secondary,
    /// Y: type an address on the list, a new code on the code screen.
    Tertiary,
    Char(char),
    Backspace,
    /// LB, Shift+Tab.
    PrevSection,
    /// RB, Tab.
    NextSection,
}

/// Network work the screen asks for. `seq` ties an answer to the request, so a late answer to something given up is
/// dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickCommand {
    Scan,
    Probe { seq: u64, text: String },
    PairInit { seq: u64, addr: SocketAddr, host_name: String },
    PairConfirm { seq: u64, pin: String },
    /// Forget the exchange waiting for a code.
    CancelPair,
    /// Connect to a paired PC, adding the endpoints it was just seen at.
    Connect { host_id: String, endpoints: Vec<SocketAddr> },
    Remove { host_id: String },
    /// Leave without choosing: back to the PC in use.
    Return,
    Quit,
}

/// What `pair_init` brought back, without its secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitReport {
    Challenge { host_name: String },
    Refused { status: PairChallengeStatus, retry_after_secs: u32 },
}

/// What `pair_confirm` brought back, without the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmReport {
    Paired,
    WrongCode { tries_left: u8 },
    NoCode,
    Locked { retry_after_secs: u32 },
    Failed { message: String },
}

/// A tappable thing on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    SavedConnect(usize),
    SavedRePair(usize),
    SavedRemove(usize),
    Found(usize),
    ScanAgain,
    Manual,
    ManualKey(usize, usize),
    PinKey(usize),
    NewCode,
    Cancel,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManualState {
    pub text: String,
    pub focus: (usize, usize),
    pub error: Option<String>,
    pub busy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinState {
    pub host_name: String,
    pub addr: SocketAddr,
    pub digits: String,
    pub focus: usize,
    /// The PC shows a code and is waiting for it.
    pub ready: bool,
    /// Waiting for the PC.
    pub busy: bool,
    pub status: (String, Tone),
}

/// The PC picker as plain data.
#[derive(Debug, Clone)]
pub struct PairUiState {
    pub view: View,
    pub saved: Vec<SavedHost>,
    /// PCs on the network that are not paired yet.
    pub found: Vec<DiscoveredHost>,
    /// Paired PCs seen on the network just now: host id, address, round trip.
    pub online: Vec<(String, SocketAddr, Duration)>,
    pub scanning: bool,
    pub focus: BrowseFocus,
    /// A paired PC whose Remove was pressed once: pressing it again removes it.
    pub confirm_remove: Option<String>,
    pub manual: ManualState,
    pub pin: Option<PinState>,
    pub status: Option<(String, Tone)>,
    /// Whether Back on the list returns to a PC in use (otherwise it quits).
    pub can_return: bool,
    seq: u64,
    /// The request whose answer is awaited.
    awaiting: Option<u64>,
}

/// Why `text` is not an address worth trying, or it trimmed and lowercased.
pub fn validate_manual_address(text: &str) -> Result<String, String> {
    let t = text.trim().to_ascii_lowercase();
    if t.is_empty() {
        return Err("Type the PC's IP address or name".into());
    }
    if t.len() > MAX_MANUAL_LEN {
        return Err("That address is too long".into());
    }
    if let Some(bad) = t.chars().find(|c| !(c.is_ascii_alphanumeric() || ".:-[]".contains(*c))) {
        return Err(format!("'{bad}' cannot be part of an address"));
    }
    let opens = t.matches('[').count();
    let closes = t.matches(']').count();
    if opens != closes || opens > 1 || (opens == 1 && (!t.starts_with('[') || t.find(']') < t.find('['))) {
        return Err("Write an IPv6 address as [address] or [address]:port".into());
    }
    Ok(t)
}

/// What the PC's refusal means for the player.
fn refusal_text(status: PairChallengeStatus, retry_after_secs: u32) -> String {
    let wait = if retry_after_secs >= 90 {
        format!("{} min", retry_after_secs.div_ceil(60))
    } else {
        format!("{} s", retry_after_secs.max(1))
    };
    match status {
        PairChallengeStatus::Ok => "The PC shows a code".into(),
        PairChallengeStatus::Locked => format!("Too many wrong codes. Try again in {wait}."),
        PairChallengeStatus::TooSoon => format!("Asked too soon. Try again in {wait}."),
        PairChallengeStatus::Busy => "Another device is pairing with this PC. Try again shortly.".into(),
        PairChallengeStatus::Disabled => "Pairing is off on this PC. Turn on discovery in StreamDeck there.".into(),
        PairChallengeStatus::BadRequest => "The PC refused this device's name.".into(),
    }
}

impl PairUiState {
    pub fn new(saved: Vec<SavedHost>, can_return: bool) -> Self {
        let focus = if saved.is_empty() { BrowseFocus::ScanAgain } else { BrowseFocus::Saved(0, SavedButton::Connect) };
        Self {
            view: View::Browse,
            saved,
            found: Vec::new(),
            online: Vec::new(),
            scanning: false,
            focus,
            confirm_remove: None,
            manual: ManualState::default(),
            pin: None,
            status: None,
            can_return,
            seq: 0,
            awaiting: None,
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.awaiting = Some(self.seq);
        self.seq
    }

    /// Whether `seq` is the answer awaited; it no longer is afterwards.
    fn take_answer(&mut self, seq: u64) -> bool {
        if self.awaiting == Some(seq) {
            self.awaiting = None;
            true
        } else {
            false
        }
    }

    /// Starts a scan, unless one is under way.
    pub fn start_scan(&mut self) -> Option<PickCommand> {
        if self.scanning {
            return None;
        }
        self.scanning = true;
        Some(PickCommand::Scan)
    }

    /// The paired PCs changed (one was removed).
    pub fn set_saved(&mut self, saved: Vec<SavedHost>) {
        self.saved = saved;
        self.confirm_remove = None;
        if let BrowseFocus::Saved(i, SavedButton::Remove) = self.focus {
            self.focus = if self.saved.is_empty() {
                BrowseFocus::ScanAgain
            } else {
                BrowseFocus::Saved(i.min(self.saved.len() - 1), SavedButton::Connect)
            };
        } else {
            self.clamp_focus();
        }
    }

    /// Publish replies while the other probes run. Keep the previous rows until the scan ends,
    /// so they don't disappear and reappear every time the picker refreshes.
    fn on_discovered(&mut self, host: DiscoveredHost) {
        if self.saved.iter().any(|s| s.host_id.eq_ignore_ascii_case(&host.host_id_hex)) {
            if let Some((_, addr, rtt)) = self.online.iter_mut().find(|(id, _, _)| *id == host.host_id_hex) {
                if host.rtt < *rtt {
                    *addr = host.addr;
                    *rtt = host.rtt;
                }
            } else {
                self.online.push((host.host_id_hex, host.addr, host.rtt));
            }
        } else {
            net::merge_discovered(&mut self.found, host);
        }
    }

    /// The scan finished. Remove old PCs that didn't answer, retaining focus by host identity.
    pub fn on_scan(&mut self, hosts: Vec<DiscoveredHost>) {
        self.scanning = false;
        let focused = match self.focus {
            BrowseFocus::Found(i) => self.found.get(i).map(|h| h.host_id),
            _ => None,
        };
        self.online.clear();
        self.found.clear();
        for host in hosts {
            self.on_discovered(host);
        }
        if let Some(i) = focused.and_then(|id| self.found.iter().position(|h| h.host_id == id)) {
            self.focus = BrowseFocus::Found(i);
        }
        self.clamp_focus();
    }

    /// The browse rows, top to bottom: one per paired PC, one per PC found, then the actions.
    fn rows(&self) -> usize {
        self.saved.len() + self.found.len() + 1
    }

    fn row_of(&self, focus: BrowseFocus) -> usize {
        match focus {
            BrowseFocus::Saved(i, _) => i,
            BrowseFocus::Found(i) => self.saved.len() + i,
            BrowseFocus::ScanAgain | BrowseFocus::Manual => self.saved.len() + self.found.len(),
        }
    }

    /// The focus on `row`, keeping the column where it can.
    fn focus_on_row(&self, row: usize) -> BrowseFocus {
        let saved_button = match self.focus {
            BrowseFocus::Saved(_, b) => b,
            _ => SavedButton::Connect,
        };
        if row < self.saved.len() {
            BrowseFocus::Saved(row, saved_button)
        } else if row < self.saved.len() + self.found.len() {
            BrowseFocus::Found(row - self.saved.len())
        } else if self.focus == BrowseFocus::Manual {
            BrowseFocus::Manual
        } else {
            BrowseFocus::ScanAgain
        }
    }

    fn clamp_focus(&mut self) {
        let row = self.row_of(self.focus).min(self.rows() - 1);
        self.focus = self.focus_on_row(row);
    }

    /// Feeds one input; returns the work it asks for.
    pub fn input(&mut self, input: UiInput) -> Vec<PickCommand> {
        match self.view {
            View::Browse => self.browse_input(input),
            View::Manual => self.manual_input(input),
            View::Pin => self.pin_input(input),
        }
    }

    fn browse_input(&mut self, input: UiInput) -> Vec<PickCommand> {
        if !matches!(input, UiInput::Accept | UiInput::Submit) {
            self.confirm_remove = None;
        }
        let row = self.row_of(self.focus);
        let last = self.rows() - 1;
        match input {
            UiInput::Up => self.focus = self.focus_on_row(row.saturating_sub(1)),
            UiInput::Down => self.focus = self.focus_on_row((row + 1).min(last)),
            UiInput::Left | UiInput::Right => {
                let right = input == UiInput::Right;
                self.focus = match self.focus {
                    BrowseFocus::Saved(i, b) => {
                        let next = match (b, right) {
                            (SavedButton::Connect, true) => SavedButton::RePair,
                            (SavedButton::RePair, true) => SavedButton::Remove,
                            (SavedButton::Remove, true) => SavedButton::Remove,
                            (SavedButton::Remove, false) => SavedButton::RePair,
                            (SavedButton::RePair, false) => SavedButton::Connect,
                            (SavedButton::Connect, false) => SavedButton::Connect,
                        };
                        BrowseFocus::Saved(i, next)
                    }
                    BrowseFocus::ScanAgain | BrowseFocus::Manual => {
                        if right { BrowseFocus::Manual } else { BrowseFocus::ScanAgain }
                    }
                    other => other,
                };
            }
            UiInput::PrevSection | UiInput::NextSection => {
                // The starts of the sections: paired PCs, PCs found, actions.
                let mut starts = Vec::new();
                if !self.saved.is_empty() {
                    starts.push(0);
                }
                if !self.found.is_empty() {
                    starts.push(self.saved.len());
                }
                starts.push(last);
                let target = if input == UiInput::NextSection {
                    starts.iter().copied().find(|&s| s > row).unwrap_or(last)
                } else {
                    starts.iter().copied().rev().find(|&s| s < row).unwrap_or(0)
                };
                self.focus = self.focus_on_row(target);
            }
            UiInput::Accept | UiInput::Submit => return self.browse_accept(),
            UiInput::Back => return vec![if self.can_return { PickCommand::Return } else { PickCommand::Quit }],
            UiInput::Secondary => return self.start_scan().into_iter().collect(),
            UiInput::Tertiary => self.open_manual(),
            UiInput::Char(_) | UiInput::Backspace => {}
        }
        Vec::new()
    }

    fn browse_accept(&mut self) -> Vec<PickCommand> {
        match self.focus {
            BrowseFocus::Saved(i, SavedButton::Connect) => {
                self.confirm_remove = None;
                let Some(host) = self.saved.get(i) else { return Vec::new() };
                let endpoints = self
                    .online
                    .iter()
                    .filter(|(id, _, _)| id.eq_ignore_ascii_case(&host.host_id))
                    .map(|(_, addr, _)| *addr)
                    .collect();
                vec![PickCommand::Connect { host_id: host.host_id.clone(), endpoints }]
            }
            BrowseFocus::Saved(i, SavedButton::RePair) => {
                self.confirm_remove = None;
                let Some(host) = self.saved.get(i) else { return Vec::new() };
                let addr = self
                    .online
                    .iter()
                    .find(|(id, _, _)| id.eq_ignore_ascii_case(&host.host_id))
                    .map(|(_, addr, _)| *addr)
                    .or_else(|| host.endpoint_addrs().into_iter().next());
                let Some(addr) = addr else {
                    self.open_manual();
                    self.manual.error = Some("No saved address for this PC. Enter its IP address to re-pair.".into());
                    return Vec::new();
                };
                vec![self.begin_pairing(addr, host.host_name.clone())]
            }
            BrowseFocus::Saved(i, SavedButton::Remove) => {
                let Some(host) = self.saved.get(i) else { return Vec::new() };
                if self.confirm_remove.as_deref() == Some(host.host_id.as_str()) {
                    self.confirm_remove = None;
                    vec![PickCommand::Remove { host_id: host.host_id.clone() }]
                } else {
                    self.confirm_remove = Some(host.host_id.clone());
                    Vec::new()
                }
            }
            BrowseFocus::Found(i) => {
                let Some(h) = self.found.get(i) else { return Vec::new() };
                let (addr, name) = (h.addr, h.host_name.clone());
                vec![self.begin_pairing(addr, name)]
            }
            BrowseFocus::ScanAgain => self.start_scan().into_iter().collect(),
            BrowseFocus::Manual => {
                self.open_manual();
                Vec::new()
            }
        }
    }

    fn open_manual(&mut self) {
        self.view = View::Manual;
        self.manual.error = None;
        self.manual.busy = false;
        self.manual.focus = (0, 0);
    }

    /// Opens the code screen for the PC at `addr` and asks it for a code.
    fn begin_pairing(&mut self, addr: SocketAddr, host_name: String) -> PickCommand {
        let seq = self.next_seq();
        self.view = View::Pin;
        self.pin = Some(PinState {
            status: (format!("Asking {host_name} for a code…"), Tone::Info),
            host_name: host_name.clone(),
            addr,
            digits: String::new(),
            focus: 0,
            ready: false,
            busy: true,
        });
        PickCommand::PairInit { seq, addr, host_name }
    }

    fn manual_input(&mut self, input: UiInput) -> Vec<PickCommand> {
        let m = &mut self.manual;
        let (row, col) = m.focus;
        let row_len = |r: usize| MANUAL_KEYS.get(r).map_or(1, |keys| keys.len());
        match input {
            UiInput::Up | UiInput::Down => {
                let r = if input == UiInput::Up { row.saturating_sub(1) } else { (row + 1).min(MANUAL_KEYS.len() - 1) };
                // Keep roughly the same place across rows of different lengths.
                let c = (col * row_len(r) + row_len(row) / 2) / row_len(row).max(1);
                m.focus = (r, c.min(row_len(r) - 1));
            }
            UiInput::Left => m.focus = (row, col.saturating_sub(1)),
            UiInput::Right => m.focus = (row, (col + 1).min(row_len(row) - 1)),
            UiInput::NextSection => m.focus = (MANUAL_KEYS.len() - 1, 2),
            UiInput::PrevSection | UiInput::Secondary | UiInput::Backspace => {
                m.text.pop();
                m.error = None;
            }
            UiInput::Char(c) => {
                let c = c.to_ascii_lowercase();
                if (c.is_ascii_alphanumeric() || ".:-[]".contains(c)) && m.text.len() < MAX_MANUAL_LEN {
                    m.text.push(c);
                    m.error = None;
                }
            }
            UiInput::Accept => {
                let key = MANUAL_KEYS.get(row).and_then(|keys| keys.get(col)).copied().unwrap_or("");
                match key {
                    "Del" => {
                        m.text.pop();
                    }
                    "Clear" => m.text.clear(),
                    "Connect" => return self.submit_manual(),
                    k => {
                        if m.text.len() < MAX_MANUAL_LEN {
                            m.text.push_str(k);
                        }
                    }
                }
                self.manual.error = None;
            }
            UiInput::Submit => return self.submit_manual(),
            UiInput::Back => {
                // Whatever was being probed no longer matters.
                self.awaiting = None;
                self.manual.busy = false;
                self.view = View::Browse;
            }
            UiInput::Tertiary => {}
        }
        Vec::new()
    }

    fn submit_manual(&mut self) -> Vec<PickCommand> {
        if self.manual.busy {
            return Vec::new();
        }
        match validate_manual_address(&self.manual.text) {
            Ok(text) => {
                let seq = self.next_seq();
                self.manual.busy = true;
                self.manual.error = None;
                vec![PickCommand::Probe { seq, text }]
            }
            Err(e) => {
                self.manual.error = Some(e);
                Vec::new()
            }
        }
    }

    /// The probe of a typed-in address answered (or did not).
    pub fn on_probe(&mut self, seq: u64, result: Result<DiscoveredHost, String>) -> Vec<PickCommand> {
        if !self.take_answer(seq) || self.view != View::Manual {
            return Vec::new();
        }
        self.manual.busy = false;
        match result {
            Ok(h) => {
                if let Some(saved) = self.saved.iter().find(|s| s.host_id.eq_ignore_ascii_case(&h.host_id_hex)) {
                    let mut endpoints = vec![h.addr];
                    endpoints.extend(h.endpoints.iter().copied());
                    return vec![PickCommand::Connect { host_id: saved.host_id.clone(), endpoints }];
                }
                vec![self.begin_pairing(h.addr, h.host_name)]
            }
            Err(e) => {
                self.manual.error = Some(e);
                Vec::new()
            }
        }
    }

    fn pin_input(&mut self, input: UiInput) -> Vec<PickCommand> {
        let Some(pin) = self.pin.as_mut() else {
            self.view = View::Browse;
            return Vec::new();
        };
        let (row, col) = (pin.focus / 3, pin.focus % 3);
        match input {
            UiInput::Up => pin.focus = row.saturating_sub(1) * 3 + col,
            UiInput::Down => pin.focus = (row + 1).min(3) * 3 + col,
            UiInput::Left => pin.focus = row * 3 + col.saturating_sub(1),
            UiInput::Right => pin.focus = row * 3 + (col + 1).min(2),
            UiInput::NextSection => pin.focus = PIN_KEY_PAIR,
            UiInput::PrevSection | UiInput::Secondary | UiInput::Backspace => {
                pin.digits.pop();
            }
            UiInput::Char(c) => {
                if c.is_ascii_digit() && pin.digits.len() < PIN_LEN && pin.ready && !pin.busy {
                    pin.digits.push(c);
                    if pin.digits.len() == PIN_LEN {
                        pin.focus = PIN_KEY_PAIR;
                    }
                }
            }
            UiInput::Accept => match pin.focus {
                PIN_KEY_DEL => {
                    pin.digits.pop();
                }
                PIN_KEY_PAIR => return self.submit_pin(),
                k => {
                    if let Some(d) = PIN_KEYS.get(k).and_then(|s| s.chars().next()) {
                        return self.pin_input(UiInput::Char(d));
                    }
                }
            },
            UiInput::Submit => return self.submit_pin(),
            UiInput::Tertiary => {
                if pin.busy {
                    return Vec::new();
                }
                let (addr, name) = (pin.addr, pin.host_name.clone());
                return vec![PickCommand::CancelPair, self.begin_pairing(addr, name)];
            }
            UiInput::Back => {
                self.awaiting = None;
                self.pin = None;
                self.view = View::Browse;
                return vec![PickCommand::CancelPair];
            }
        }
        Vec::new()
    }

    fn submit_pin(&mut self) -> Vec<PickCommand> {
        let Some(pin) = self.pin.as_mut() else { return Vec::new() };
        if pin.busy {
            return Vec::new();
        }
        if !pin.ready {
            pin.status = ("No code is waiting. Press Y for a new code.".into(), Tone::Warning);
            return Vec::new();
        }
        if pin.digits.len() != PIN_LEN {
            pin.status = (format!("Enter all {PIN_LEN} digits"), Tone::Warning);
            return Vec::new();
        }
        pin.busy = true;
        pin.status = ("Checking the code…".into(), Tone::Info);
        let digits = pin.digits.clone();
        let seq = self.next_seq();
        vec![PickCommand::PairConfirm { seq, pin: digits }]
    }

    /// The PC answered the request for a code.
    pub fn on_pair_init(&mut self, seq: u64, result: Result<InitReport, String>) {
        if !self.take_answer(seq) {
            return;
        }
        let Some(pin) = self.pin.as_mut() else { return };
        pin.busy = false;
        match result {
            Ok(InitReport::Challenge { host_name }) => {
                pin.host_name = host_name;
                pin.ready = true;
                pin.digits.clear();
                pin.focus = 0;
                pin.status = ("Enter the 6-digit code shown in StreamDeck on your PC".into(), Tone::Info);
            }
            Ok(InitReport::Refused { status, retry_after_secs }) => {
                pin.ready = false;
                pin.status = (refusal_text(status, retry_after_secs), Tone::Warning);
            }
            Err(e) => {
                pin.ready = false;
                pin.status = (format!("Could not reach {}: {e}", pin.host_name), Tone::Error);
            }
        }
    }

    /// The PC answered the code.
    pub fn on_pair_confirm(&mut self, seq: u64, result: Result<ConfirmReport, String>) {
        if !self.take_answer(seq) {
            return;
        }
        let Some(pin) = self.pin.as_mut() else { return };
        pin.busy = false;
        pin.status = match result {
            Ok(ConfirmReport::Paired) => ("Paired! Connecting…".into(), Tone::Success),
            Ok(ConfirmReport::WrongCode { tries_left }) => {
                pin.digits.clear();
                pin.focus = 0;
                let tries = if tries_left == 1 { "1 try".to_string() } else { format!("{tries_left} tries") };
                (format!("That code didn't match. {tries} left."), Tone::Warning)
            }
            Ok(ConfirmReport::NoCode) => {
                pin.ready = false;
                ("This code expired. Press Y for a new code.".into(), Tone::Warning)
            }
            Ok(ConfirmReport::Locked { retry_after_secs }) => {
                pin.ready = false;
                (refusal_text(PairChallengeStatus::Locked, retry_after_secs), Tone::Error)
            }
            Ok(ConfirmReport::Failed { message }) => {
                let message = if message.is_empty() { "Pairing failed".to_string() } else { message };
                (format!("{message}. Press Y to try again."), Tone::Error)
            }
            Err(e) => (format!("No answer from the PC: {e}"), Tone::Warning),
        };
    }

    /// A tap or click on `target`: focuses it and does what it does.
    pub fn tap(&mut self, target: Target) -> Vec<PickCommand> {
        match (self.view, target) {
            (View::Browse, Target::SavedConnect(i)) => self.focus = BrowseFocus::Saved(i, SavedButton::Connect),
            (View::Browse, Target::SavedRePair(i)) => self.focus = BrowseFocus::Saved(i, SavedButton::RePair),
            (View::Browse, Target::SavedRemove(i)) => self.focus = BrowseFocus::Saved(i, SavedButton::Remove),
            (View::Browse, Target::Found(i)) => self.focus = BrowseFocus::Found(i),
            (View::Browse, Target::ScanAgain) => self.focus = BrowseFocus::ScanAgain,
            (View::Browse, Target::Manual) => self.focus = BrowseFocus::Manual,
            (View::Manual, Target::ManualKey(r, c)) => self.manual.focus = (r, c),
            (View::Manual, Target::Cancel) | (View::Pin, Target::Cancel) => return self.input(UiInput::Back),
            (View::Pin, Target::PinKey(k)) => {
                if let Some(pin) = self.pin.as_mut() {
                    pin.focus = k.min(PIN_KEYS.len() - 1);
                }
            }
            (View::Pin, Target::NewCode) => return self.input(UiInput::Tertiary),
            _ => return Vec::new(),
        }
        self.input(UiInput::Accept)
    }
}

// ============================================================================
// Layout: where everything goes, shared by drawing and hit-testing.
// ============================================================================

/// Height of the title bar.
fn header_h(h: i32, scale: UiScale) -> i32 {
    scale.safe_margin_y + scale.px(if h < scale.px(600) { 64 } else { 84 })
}

fn content_column(w: i32, scale: UiScale) -> (i32, i32) {
    let cw = (w - 2 * scale.safe_margin_x - scale.px(48)).clamp(1, scale.px(820).max(1));
    ((w - cw) / 2, cw)
}

const FOOTER_H: i32 = 44;

fn footer_y(h: i32, scale: UiScale) -> i32 {
    h - scale.safe_margin_y - scale.px(FOOTER_H)
}

fn keypad_scale(w: i32, h: i32, mut scale: UiScale) -> UiScale {
    // Keep the full keypad visible in short windows and within TV overscan margins.
    scale.scale = scale.scale
        .min((w - 2 * scale.safe_margin_x) as f32 / 340.0)
        .min((h - 2 * scale.safe_margin_y) as f32 / 464.0)
        .max(0.15);
    scale
}

/// The list of PCs, in content coordinates (before scrolling). `titles` are section headings at their top edge.
#[derive(Debug, Clone)]
pub struct BrowseLayout {
    pub items: Vec<(Target, Rect)>,
    pub titles: Vec<(i32, &'static str)>,
    /// The "searching" / "nothing found" placeholder card, if shown.
    pub placeholder: Option<Rect>,
    pub content_bottom: i32,
    pub viewport: (i32, i32),
}

const SAVED_CARD_H: i32 = 84;
const FOUND_CARD_H: i32 = 72;
const CARD_GAP: i32 = 12;
const SECTION_TITLE_H: i32 = 34;
const BUTTON_H: i32 = 40;

fn stacked_card(width: i32, scale: UiScale) -> bool {
    width < scale.px(480)
}

fn saved_card_h(width: i32, scale: UiScale) -> i32 {
    scale.px(if stacked_card(width, scale) { 126 } else { SAVED_CARD_H })
}

fn saved_buttons(card: Rect, scale: UiScale) -> (Rect, Rect, Rect) {
    let width = card.width() as i32;
    let gap = scale.px(8);
    let pad = scale.px(16);
    let button_h = scale.u32_px(BUTTON_H as u32);
    let stacked = stacked_card(width, scale);
    let (cw, pw, rw) = if stacked {
        let third = ((width - 2 * (pad + gap)) / 3).max(1);
        (third, third, third)
    } else if width < scale.px(600) {
        (scale.px(86), scale.px(78), scale.px(76))
    } else {
        (scale.px(112), scale.px(96), scale.px(96))
    };
    let y = if stacked { card.bottom() - pad - button_h as i32 }
        else { card.y() + (card.height() as i32 - button_h as i32) / 2 };
    let remove = Rect::new(card.right() - pad - rw, y, rw as u32, button_h);
    let repair = Rect::new(remove.x() - gap - pw, y, pw as u32, button_h);
    let connect = Rect::new(repair.x() - gap - cw, y, cw as u32, button_h);
    (connect, repair, remove)
}

fn browse_layout(w: i32, h: i32, state: &PairUiState, scale: UiScale) -> BrowseLayout {
    let px = |n| scale.px(n);
    let (x, cw) = content_column(w, scale);
    let top = header_h(h, scale);
    let mut y = top + px(12);
    let mut items = Vec::new();
    let mut titles = Vec::new();
    if !state.saved.is_empty() {
        titles.push((y, "Your Paired PCs"));
        y += px(SECTION_TITLE_H);
        let card_h = saved_card_h(cw, scale);
        for i in 0..state.saved.len() {
            let card = Rect::new(x, y, cw as u32, card_h as u32);
            let (connect, repair, remove) = saved_buttons(card, scale);
            items.push((Target::SavedConnect(i), connect));
            items.push((Target::SavedRePair(i), repair));
            items.push((Target::SavedRemove(i), remove));
            y += card_h + px(CARD_GAP);
        }
        y += px(8);
    }
    titles.push((y, "Available PCs on Your Network"));
    y += px(SECTION_TITLE_H);
    let found_h = px(FOUND_CARD_H);
    let mut placeholder = None;
    if state.found.is_empty() {
        placeholder = Some(Rect::new(x, y, cw as u32, found_h as u32));
        y += found_h + px(CARD_GAP);
    }
    for i in 0..state.found.len() {
        items.push((Target::Found(i), Rect::new(x, y, cw as u32, found_h as u32)));
        y += found_h + px(CARD_GAP);
    }
    y += px(6);
    let half = (cw - px(12)) / 2;
    items.push((Target::ScanAgain, Rect::new(x, y, half.max(1) as u32, scale.u32_px(44))));
    items.push((Target::Manual, Rect::new(x + half + px(12), y, (cw - half - px(12)).max(1) as u32, scale.u32_px(44))));
    y += px(44 + 16);
    BrowseLayout { items, titles, placeholder, content_bottom: y, viewport: (top, footer_y(h, scale).max(top + 1)) }
}

/// The rect of what `focus` points at on the list.
pub fn focus_rect(layout: &BrowseLayout, focus: BrowseFocus) -> Option<Rect> {
    let target = match focus {
        BrowseFocus::Saved(i, SavedButton::Connect) => Target::SavedConnect(i),
        BrowseFocus::Saved(i, SavedButton::RePair) => Target::SavedRePair(i),
        BrowseFocus::Saved(i, SavedButton::Remove) => Target::SavedRemove(i),
        BrowseFocus::Found(i) => Target::Found(i),
        BrowseFocus::ScanAgain => Target::ScanAgain,
        BrowseFocus::Manual => Target::Manual,
    };
    layout.items.iter().find(|(t, _)| *t == target).map(|(_, r)| *r)
}

/// The scroll offset that keeps `rect` (content coordinates) inside the viewport, moving as little as possible.
pub fn scroll_to_show(rect: Rect, viewport: (i32, i32), scroll: i32, content_bottom: i32) -> i32 {
    let (top, bottom) = viewport;
    let max_scroll = (content_bottom - bottom).max(0);
    let card_top = rect.y() - 40;
    let card_bottom = rect.bottom() + 16;
    let s = if card_top - scroll < top {
        card_top - top
    } else if card_bottom - scroll > bottom {
        card_bottom - bottom
    } else {
        scroll
    };
    s.clamp(0, max_scroll)
}

/// The address screen: the input box, then the keypad rows.
#[derive(Debug, Clone)]
pub struct ManualLayout {
    pub title_y: i32,
    pub input: Rect,
    pub keys: Vec<(Target, Rect)>,
    pub error_y: i32,
}

fn manual_layout(w: i32, h: i32, scale: UiScale) -> ManualLayout {
    let px = |n| scale.px(n);
    let (x, cw) = content_column(w, scale);
    let top = header_h(h, scale);
    let title_y = top + px(8);
    let input = Rect::new(x, title_y + px(36), cw as u32, scale.u32_px(52));
    let error_y = input.bottom() + px(6);
    let keys_top = error_y + px(28);
    let gap = px(8);
    let rows = MANUAL_KEYS.len() as i32;
    let key_h = ((footer_y(h, scale) - px(8) - keys_top) / rows - gap).clamp(1, px(60).max(1));
    let widest = MANUAL_KEYS.iter().map(|r| r.len()).max().unwrap_or(1) as i32;
    let key_w = ((cw - gap * (widest - 1)) / widest).clamp(1, px(72).max(1));
    let mut keys = Vec::new();
    for (r, row) in MANUAL_KEYS.iter().enumerate() {
        let y = keys_top + r as i32 * (key_h + gap);
        let n = row.len() as i32;
        // The last row holds three wide keys across the column; the others are centered at one width.
        let this_w = if r == MANUAL_KEYS.len() - 1 { (cw - gap * (n - 1)) / n } else { key_w };
        let row_w = n * this_w + (n - 1) * gap;
        let x0 = x + (cw - row_w) / 2;
        for c in 0..row.len() {
            let kx = x0 + c as i32 * (this_w + gap);
            keys.push((Target::ManualKey(r, c), Rect::new(kx, y, this_w.max(1) as u32, key_h as u32)));
        }
    }
    ManualLayout { title_y, input, keys, error_y }
}

/// The code screen: a card with the title, six digit boxes, a 3 x 4 keypad, a status line and two pills.
#[derive(Debug, Clone)]
pub struct PinLayout {
    pub card: Rect,
    pub title_y: i32,
    pub subtitle_y: i32,
    pub boxes: Vec<Rect>,
    pub keys: Vec<(Target, Rect)>,
    pub status_y: i32,
    pub new_code: Rect,
    pub cancel: Rect,
}

/// Top of the room the code card has: under the title bar, which small windows leave out on this screen.
fn pin_top(h: i32, scale: UiScale) -> i32 {
    if h - 2 * scale.safe_margin_y < scale.px(650) { scale.safe_margin_y } else { header_h(h, scale) }
}

fn pin_layout(w: i32, h: i32, scale: UiScale) -> PinLayout {
    let px = |n| scale.px(n);
    let card_w = (w - 2 * scale.safe_margin_x - px(32)).clamp(1, px(520).max(1));
    let top = pin_top(h, scale);
    let bottom = footer_y(h, scale);
    let room = bottom - top - px(16);
    let compact = room < px(560);
    let pad = px(24);
    let inner_w = (card_w - 2 * pad).max(1);
    let box_gap = px(10);
    let box_s = ((inner_w - 5 * box_gap) / 6).clamp(1, px(if compact { 46 } else { 58 }).max(1));
    let key_gap = px(8);
    let key_w = ((inner_w - 2 * key_gap) / 3).max(1);
    let fixed = 2 * pad + px(30) + px(40) + box_s + px(16) + 4 * key_gap + px(2) + px(34) + px(40);
    let key_h = ((room - fixed) / 4).clamp(1, px(54).max(1));
    let card_h = fixed + 4 * key_h;
    let card = Rect::new((w - card_w) / 2, top + ((bottom - top - card_h) / 2).max(0), card_w as u32, card_h as u32);
    let x = card.x() + pad;
    let title_y = card.y() + pad;
    let subtitle_y = title_y + px(30);
    let boxes_y = subtitle_y + px(40);
    let boxes_w = 6 * box_s + 5 * box_gap;
    let bx = x + (inner_w - boxes_w) / 2;
    let boxes = (0..6).map(|i| Rect::new(bx + i * (box_s + box_gap), boxes_y, box_s as u32, box_s as u32)).collect();
    let keys_y = boxes_y + box_s + px(16);
    let keys = (0..12)
        .map(|k| {
            let (r, c) = (k as i32 / 3, k as i32 % 3);
            let rect = Rect::new(x + c * (key_w + key_gap), keys_y + r * (key_h + key_gap), key_w as u32, key_h as u32);
            (Target::PinKey(k), rect)
        })
        .collect();
    let status_y = keys_y + 4 * (key_h + key_gap) + px(2);
    let pills_y = status_y + px(34);
    let half = (inner_w - px(12)) / 2;
    PinLayout {
        card, title_y, subtitle_y, boxes, keys, status_y,
        new_code: Rect::new(x, pills_y, half.max(1) as u32, scale.u32_px(40)),
        cancel: Rect::new(x + half + px(12), pills_y, (inner_w - half - px(12)).max(1) as u32, scale.u32_px(40)),
    }
}

/// What is under (`x`, `y`) in the current view (canvas pixels), given the list's scroll offset.
fn target_at(state: &PairUiState, w: i32, h: i32, x: i32, y: i32, scroll: i32, scale: UiScale) -> Option<Target> {
    let hit = |items: &[(Target, Rect)], dy: i32| {
        items.iter().find(|(_, r)| Rect::new(r.x(), r.y() - dy, r.width(), r.height()).contains_point((x, y))).map(|(t, _)| *t)
    };
    match state.view {
        View::Browse => {
            let l = browse_layout(w, h, state, scale);
            if y < l.viewport.0 || y >= l.viewport.1 {
                return None;
            }
            hit(&l.items, scroll)
        }
        View::Manual => hit(&manual_layout(w, h, scale).keys, 0),
        View::Pin => {
            let l = pin_layout(w, h, scale);
            if l.new_code.contains_point((x, y)) {
                return Some(Target::NewCode);
            }
            if l.cancel.contains_point((x, y)) {
                return Some(Target::Cancel);
            }
            hit(&l.keys, 0)
        }
    }
}

// ============================================================================
// SDL2: drawing and the event loop.
// ============================================================================

/// Where the picker ends up.
#[derive(Debug)]
pub enum HostPickOutcome {
    Connect(SavedHost),
    /// Back to what was showing before (only offered when `can_return`).
    Back,
    Quit,
}

enum WorkerMsg {
    Found(DiscoveredHost),
    ScanDone(Vec<DiscoveredHost>),
    Probe(u64, Result<DiscoveredHost, String>),
    Init(u64, Result<PairInitOutcome, String>),
    Confirm(u64, Box<PendingClientPair>, Result<PairConfirmOutcome, String>),
}

fn tone_color(tone: Tone) -> Color {
    match tone {
        Tone::Info => theme::TEXT_SECONDARY,
        Tone::Success => theme::ACCENT_EMERALD,
        Tone::Warning => theme::ACCENT_AMBER,
        Tone::Error => theme::ACCENT_CORAL,
    }
}

/// A rounded button with a centered label; accent-filled when `primary`, ringed when focused.
#[allow(clippy::too_many_arguments)]
fn draw_button(
    canvas: &mut Canvas<Window>,
    fonts: &mut FontCache<'_>,
    rect: Rect,
    label: &str,
    px: u16,
    primary: Option<Color>,
    focused: bool,
    scale: UiScale,
) {
    let radius = (rect.height() as i32 / 2).min(scale.px(14));
    if focused {
        theme::draw_focus_ring(canvas, rect, radius);
    }
    let (fill, ink) = match primary {
        Some(c) => (c, theme::BG_BASE),
        None => (Color::RGBA(38, 48, 68, 235), theme::TEXT_PRIMARY),
    };
    let fill = if focused && primary.is_none() { Color::RGBA(56, 70, 98, 245) } else { fill };
    theme::fill_rounded_rect(canvas, rect, radius, fill);
    if primary.is_none() {
        theme::draw_rounded_rect(canvas, rect, radius, theme::BORDER_CONTROL);
    }
    fonts.draw_text_centered(canvas, rect, label, scale.font_px(px), true, ink);
}

fn draw_header(canvas: &mut Canvas<Window>, fonts: &mut FontCache<'_>, w: i32, h: i32, title: &str, scale: UiScale) {
    let px = |n| scale.px(n);
    let hh = header_h(h, scale);
    let mid = (hh + scale.safe_margin_y) / 2;
    theme::fill_vertical_gradient(canvas, Rect::new(0, 0, w as u32, hh as u32), theme::BG_SURFACE, theme::BG_BASE);
    canvas.set_draw_color(theme::BORDER_SUBTLE);
    let _ = canvas.fill_rect(Rect::new(0, hh - 1, w as u32, 1));
    let left = scale.safe_margin_x;
    theme::fill_rounded_rect(canvas, Rect::new(left + px(24), mid - px(14), scale.u32_px(6), scale.u32_px(28)), px(3), theme::ACCENT_SKY);
    let brand_px = scale.font_px(if h < px(600) { 22 } else { 26 });
    let (_, bh) = measure_text("StreamDeck", brand_px, true);
    let bw = fonts.draw_text(canvas, left + px(40), mid - bh / 2, "StreamDeck", brand_px, true, theme::TEXT_PRIMARY);
    let title_px = scale.font_px(17);
    let (_, th) = measure_text(title, title_px, false);
    let tx = left + px(56) + bw;
    fonts.draw_text_truncated(canvas, tx, mid - th / 2 + px(2), title, title_px, false, w - tx - left - px(24), theme::TEXT_SECONDARY);
}

fn draw_footer(canvas: &mut Canvas<Window>, fonts: &mut FontCache<'_>, w: i32, h: i32, hints: &[(&str, &str)], scale: UiScale) {
    let y = footer_y(h, scale);
    canvas.set_draw_color(Color::RGBA(10, 14, 22, 245));
    let _ = canvas.fill_rect(Rect::new(0, y, w as u32, (h - y).max(1) as u32));
    canvas.set_draw_color(theme::BORDER_SUBTLE);
    let _ = canvas.fill_rect(Rect::new(0, y, w as u32, 1));
    let mut x = scale.safe_margin_x + scale.px(24);
    for (key, label) in hints {
        let hw = theme::key_hint_width_scaled(key, label, scale);
        if x + hw > w - scale.safe_margin_x - scale.px(16) {
            break;
        }
        x += theme::draw_key_hint_scaled(canvas, fonts, x, y + scale.px(FOOTER_H - 22) / 2, key, label, scale) + scale.px(22);
    }
}

/// A small three-dot activity indicator; `phase` advances it.
fn draw_spinner(canvas: &mut Canvas<Window>, x: i32, y: i32, phase: f32, scale: UiScale) {
    for i in 0..3 {
        let t = ((phase * 3.0 - i as f32).rem_euclid(3.0) / 3.0 * std::f32::consts::TAU).cos() * 0.5 + 0.5;
        let a = (90.0 + 165.0 * t) as u8;
        theme::fill_circle(canvas, x + i * scale.px(12), y, scale.px(4), theme::with_alpha(theme::ACCENT_SKY, a));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_browse(
    canvas: &mut Canvas<Window>,
    fonts: &mut FontCache<'_>,
    icons: &mut theme::IconCache<'_>,
    state: &PairUiState,
    w: i32,
    h: i32,
    scroll: i32,
    hovered: Option<Target>,
    phase: f32,
    scale: UiScale,
) {
    let px = |n| scale.px(n);
    let l = browse_layout(w, h, state, scale);
    let (vt, vb) = l.viewport;
    canvas.set_clip_rect(Some(Rect::new(0, vt, w as u32, (vb - vt).max(1) as u32)));
    let now = now_unix();
    let shift = |r: Rect| Rect::new(r.x(), r.y() - scroll, r.width(), r.height());
    let focus = focus_rect(&l, state.focus).map(shift);
    for &(ty, title) in &l.titles {
        fonts.draw_text(canvas, content_column(w, scale).0, ty - scroll + px(6), title, scale.font_px(17), true, theme::TEXT_SECONDARY);
    }
    let (cx, cw) = content_column(w, scale);
    for (i, host) in state.saved.iter().enumerate() {
        let Some(&(_, connect)) = l.items.iter().find(|(t, _)| *t == Target::SavedConnect(i)) else { continue };
        let ch = saved_card_h(cw, scale);
        let stacked = stacked_card(cw, scale);
        let button_offset = if stacked { ch - px(16) - px(BUTTON_H) } else { (ch - px(BUTTON_H)) / 2 };
        let card = shift(Rect::new(cx, connect.y() - button_offset, cw as u32, ch as u32));
        let (connect, repair, remove) = saved_buttons(card, scale);
        let card_focused = matches!(state.focus, BrowseFocus::Saved(f, _) if f == i);
        theme::draw_shadow(canvas, card, px(18), 120);
        theme::fill_rounded_rect(canvas, card, px(18), if card_focused { theme::BG_ELEVATED } else { theme::BG_SURFACE });
        theme::draw_rounded_rect(canvas, card, px(18), if card_focused { theme::with_alpha(theme::BORDER_FOCUS, 120) } else { theme::BORDER_SUBTLE });
        let icon_c = (card.x() + px(44), card.y() + px(SAVED_CARD_H) / 2);
        theme::fill_circle(canvas, icon_c.0, icon_c.1, px(24), Color::RGBA(56, 189, 248, 38));
        theme::draw_icon(canvas, icons, Icon::Monitor, icon_c.0, icon_c.1, px(24), theme::ACCENT_SKY);
        let text_x = card.x() + px(82);
        let edge = if stacked { card.right() } else { connect.x() };
        let text_w = edge - px(14) - text_x;
        fonts.draw_text_truncated(canvas, text_x, card.y() + px(16), &host.host_name, scale.font_px(20), true, text_w, theme::TEXT_PRIMARY);
        let online = state.online.iter().find(|(id, _, _)| id.eq_ignore_ascii_case(&host.host_id));
        let (detail, color) = match online {
            Some((_, _, rtt)) => (format!("Online · {:.0} ms", rtt.as_secs_f64() * 1000.0), theme::ACCENT_EMERALD),
            None if host.last_connected_at > 0 => {
                (format!("Last connected {}", format_last_played(host.last_connected_at, now).to_lowercase()), theme::TEXT_MUTED)
            }
            None => ("Paired".to_string(), theme::TEXT_MUTED),
        };
        if online.is_some() {
            theme::fill_circle(canvas, text_x + px(4), card.y() + px(56), px(4), theme::ACCENT_EMERALD);
            fonts.draw_text_truncated(canvas, text_x + px(14), card.y() + px(46), &detail, scale.font_px(14), false, text_w - px(14), color);
        } else {
            fonts.draw_text_truncated(canvas, text_x, card.y() + px(46), &detail, scale.font_px(14), false, text_w, color);
        }
        let confirming = state.confirm_remove.as_deref() == Some(host.host_id.as_str());
        let f_connect = state.focus == BrowseFocus::Saved(i, SavedButton::Connect);
        let f_repair = state.focus == BrowseFocus::Saved(i, SavedButton::RePair);
        let f_remove = state.focus == BrowseFocus::Saved(i, SavedButton::Remove);
        draw_button(canvas, fonts, connect, "Connect", 15, Some(theme::ACCENT_SKY), f_connect || hovered == Some(Target::SavedConnect(i)), scale);
        draw_button(canvas, fonts, repair, "Re-pair", 15, None, f_repair || hovered == Some(Target::SavedRePair(i)), scale);
        let (rlabel, rfill) = if confirming { ("Sure?", Some(theme::ACCENT_CORAL)) } else { ("Remove", None) };
        draw_button(canvas, fonts, remove, rlabel, 15, rfill, f_remove || hovered == Some(Target::SavedRemove(i)), scale);
    }
    if let Some(p) = l.placeholder {
        let p = shift(p);
        theme::fill_rounded_rect(canvas, p, px(18), Color::RGBA(14, 19, 29, 160));
        theme::draw_rounded_rect(canvas, p, px(18), theme::BORDER_SUBTLE);
        let text = if state.scanning { "Looking for StreamDeck PCs on your network…" } else { "No other PCs found. Make sure StreamDeck runs on the PC, or enter its address." };
        if state.scanning {
            draw_spinner(canvas, p.x() + px(28), p.center().y(), phase, scale);
        }
        let (_, th) = measure_text(text, scale.font_px(15), false);
        fonts.draw_text_truncated(canvas, p.x() + px(70), p.y() + (p.height() as i32 - th) / 2, text, scale.font_px(15), false, p.width() as i32 - px(90), theme::TEXT_MUTED);
    }
    for (i, h_found) in state.found.iter().enumerate() {
        let Some(&(_, r)) = l.items.iter().find(|(t, _)| *t == Target::Found(i)) else { continue };
        let card = shift(r);
        let focused = state.focus == BrowseFocus::Found(i);
        if focused || hovered == Some(Target::Found(i)) {
            theme::draw_focus_ring(canvas, card, px(18));
        }
        theme::fill_rounded_rect(canvas, card, px(18), if focused { theme::BG_ELEVATED } else { theme::BG_SURFACE });
        theme::draw_rounded_rect(canvas, card, px(18), theme::BORDER_SUBTLE);
        let icon_c = (card.x() + px(40), card.center().y());
        theme::draw_icon(canvas, icons, Icon::Wifi, icon_c.0, icon_c.1, px(24), theme::ACCENT_VIOLET);
        let pill_w = theme::pill_width_scaled("Pair", false, scale) + px(20);
        let pill = Rect::new(card.right() - px(16) - pill_w, card.y() + (px(FOUND_CARD_H) - px(34)) / 2, pill_w as u32, scale.u32_px(34));
        let text_x = card.x() + px(76);
        let text_w = pill.x() - px(12) - text_x;
        fonts.draw_text_truncated(canvas, text_x, card.y() + px(12), &h_found.host_name, scale.font_px(19), true, text_w, theme::TEXT_PRIMARY);
        let mut detail = format!("{} · {:.0} ms", h_found.addr.ip(), h_found.rtt.as_secs_f64() * 1000.0);
        if h_found.is_streaming() {
            detail.push_str(" · streaming now");
        }
        if !h_found.pairing_available() {
            detail.push_str(" · pairing off");
        }
        fonts.draw_text_truncated(canvas, text_x, card.y() + px(40), &detail, scale.font_px(14), false, text_w, theme::TEXT_MUTED);
        theme::draw_pill_scaled(canvas, fonts, pill, "Pair", theme::ACCENT_VIOLET, false, PillStyle::Active, false, scale);
    }
    for (target, label, icon) in [(Target::ScanAgain, "Scan Again", Icon::Refresh), (Target::Manual, "Enter Address", Icon::Plus)] {
        let Some(&(_, r)) = l.items.iter().find(|(t, _)| *t == target) else { continue };
        let r = shift(r);
        let focused = focus == Some(r) || hovered == Some(target);
        if focused {
            theme::draw_focus_ring(canvas, r, px(22));
        }
        theme::fill_rounded_rect(canvas, r, px(22), if focused { Color::RGBA(56, 70, 98, 245) } else { Color::RGBA(28, 36, 52, 225) });
        theme::draw_rounded_rect(canvas, r, px(22), theme::BORDER_CONTROL);
        let label = if target == Target::ScanAgain && state.scanning { "Scanning…" } else { label };
        let lw = measure_text(label, scale.font_px(16), true).0 + px(30);
        let lx = r.x() + (r.width() as i32 - lw) / 2;
        theme::draw_icon(canvas, icons, icon, lx + px(10), r.y() + px(22), px(18), theme::TEXT_PRIMARY);
        let (_, th) = measure_text(label, scale.font_px(16), true);
        fonts.draw_text_truncated(canvas, lx + px(30), r.y() + (r.height() as i32 - th) / 2, label, scale.font_px(16), true, r.width() as i32 - px(40), theme::TEXT_PRIMARY);
    }
    canvas.set_clip_rect(None);
}

#[allow(clippy::too_many_arguments)]
fn draw_manual(canvas: &mut Canvas<Window>, fonts: &mut FontCache<'_>, state: &PairUiState, w: i32, h: i32, hovered: Option<Target>, phase: f32, scale: UiScale) {
    let px = |n| scale.px(n);
    let l = manual_layout(w, h, scale);
    let m = &state.manual;
    fonts.draw_text(canvas, l.input.x(), l.title_y, "Enter your PC's address", scale.font_px(22), true, theme::TEXT_PRIMARY);
    let hint = "IP or name, e.g. 192.168.1.20 or [fd7a::1]:47998 · Ctrl+V to paste";
    let hint_x = l.input.x() + measure_text("Enter your PC's address", scale.font_px(22), true).0 + px(16);
    fonts.draw_text_truncated(canvas, hint_x, l.title_y + px(6), hint, scale.font_px(14), false, l.input.right() - hint_x, theme::TEXT_MUTED);
    theme::fill_rounded_rect(canvas, l.input, px(14), theme::BG_SURFACE);
    theme::draw_rounded_rect(canvas, l.input, px(14), theme::with_alpha(theme::BORDER_FOCUS, 150));
    let shown = if m.text.is_empty() { "192.168.1.20" } else { m.text.as_str() };
    let ink = if m.text.is_empty() { theme::TEXT_MUTED } else { theme::TEXT_PRIMARY };
    let (_, th) = measure_text(shown, scale.font_px(22), false);
    let max_w = l.input.width() as i32 - px(40);
    // Long input scrolls: the end, where typing happens, stays in view.
    let mut visible = shown.to_string();
    while measure_text(&visible, scale.font_px(22), false).0 > max_w && !visible.is_empty() {
        visible.remove(0);
    }
    let tw = fonts.draw_text(canvas, l.input.x() + px(18), l.input.y() + (l.input.height() as i32 - th) / 2, &visible, scale.font_px(22), false, ink);
    if !m.busy && (phase * 2.0).fract() < 0.6 {
        let cx = if m.text.is_empty() { l.input.x() + px(18) } else { l.input.x() + px(18) + tw + px(2) };
        canvas.set_draw_color(theme::ACCENT_SKY);
        let _ = canvas.fill_rect(Rect::new(cx, l.input.y() + px(13), scale.u32_px(2), scale.u32_px(26)));
    }
    if m.busy {
        draw_spinner(canvas, l.input.right() - px(52), l.input.y() + px(26), phase, scale);
        fonts.draw_text(canvas, l.input.x(), l.error_y, "Looking for StreamDeck at that address…", scale.font_px(15), false, theme::TEXT_SECONDARY);
    } else if let Some(err) = &m.error {
        fonts.draw_text_truncated(canvas, l.input.x(), l.error_y, err, scale.font_px(15), false, l.input.width() as i32, theme::ACCENT_AMBER);
    }
    for &(target, rect) in &l.keys {
        let Target::ManualKey(r, c) = target else { continue };
        let label = MANUAL_KEYS.get(r).and_then(|row| row.get(c)).copied().unwrap_or("");
        let focused = m.focus == (r, c) || hovered == Some(target);
        let primary = (label == "Connect").then_some(theme::ACCENT_SKY);
        let key_font = if label.len() > 1 { 15 } else { 19 };
        draw_button(canvas, fonts, rect, label, key_font, primary, focused, scale);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pin(
    canvas: &mut Canvas<Window>,
    fonts: &mut FontCache<'_>,
    icons: &mut theme::IconCache<'_>,
    pin: &PinState,
    w: i32,
    h: i32,
    hovered: Option<Target>,
    phase: f32,
    scale: UiScale,
) {
    let px = |n| scale.px(n);
    let l = pin_layout(w, h, scale);
    theme::draw_shadow(canvas, l.card, px(24), 160);
    theme::fill_rounded_rect(canvas, l.card, px(24), theme::BG_GLASS);
    theme::draw_rounded_rect(canvas, l.card, px(24), theme::BORDER_SUBTLE);
    let inner = Rect::new(l.card.x() + px(24), 0, l.card.width().saturating_sub(scale.u32_px(48)), 1);
    // The title, with a lock before it: the code never leaves this device, only proof of it does.
    let title = format!("Sync with {}", pin.host_name);
    let title_w = measure_text(&title, scale.font_px(24), true).0.min(inner.width() as i32 - px(30));
    let title_x = inner.x() + (inner.width() as i32 - title_w - px(30)) / 2;
    theme::draw_icon(canvas, icons, Icon::Lock, title_x + px(10), l.title_y + px(15), px(20), theme::ACCENT_SKY);
    fonts.draw_text_truncated(canvas, title_x + px(30), l.title_y, &title, scale.font_px(24), true, inner.width() as i32 - px(30), theme::TEXT_PRIMARY);
    fonts.draw_text_centered(
        canvas,
        Rect::new(inner.x(), l.subtitle_y, inner.width(), scale.u32_px(24)),
        "Enter the 6-digit code shown in StreamDeck on your PC",
        scale.font_px(15),
        false,
        theme::TEXT_SECONDARY,
    );
    let active = pin.digits.len().min(PIN_LEN - 1);
    for (i, b) in l.boxes.iter().enumerate() {
        let is_active = pin.ready && !pin.busy && i == active && pin.digits.len() < PIN_LEN;
        if is_active {
            theme::draw_rounded_stroke(
                canvas,
                Rect::new(b.x() - px(3), b.y() - px(3), b.width() + scale.u32_px(6), b.height() + scale.u32_px(6)),
                px(15),
                4.0 * scale.scale,
                theme::with_alpha(theme::ACCENT_SKY, 42),
            );
        }
        theme::fill_rounded_rect(canvas, *b, px(12), theme::BG_SURFACE);
        if is_active {
            theme::draw_rounded_stroke(canvas, *b, px(12), 2.0, theme::ACCENT_SKY);
        } else {
            theme::draw_rounded_rect(canvas, *b, px(12), theme::BORDER_CONTROL);
        }
        if let Some(d) = pin.digits.get(i..i + 1) {
            fonts.draw_text_centered(canvas, *b, d, (b.height() as f32 * 0.55) as u16, true, theme::TEXT_PRIMARY);
        }
    }
    for &(target, rect) in &l.keys {
        let Target::PinKey(k) = target else { continue };
        let label = PIN_KEYS[k];
        let focused = pin.focus == k || hovered == Some(target);
        if k == PIN_KEY_PAIR && pin.digits.len() < PIN_LEN {
            let radius = (rect.height() as i32 / 2).min(px(14));
            if focused {
                theme::draw_focus_ring(canvas, rect, radius);
            }
            theme::fill_rounded_rect(canvas, rect, radius, Color::RGB(30, 38, 54));
            theme::draw_rounded_rect(canvas, rect, radius, theme::BORDER_SUBTLE);
            fonts.draw_text_centered(canvas, rect, label, scale.font_px(16), true, theme::TEXT_MUTED);
        } else {
            let primary = (k == PIN_KEY_PAIR).then_some(theme::ACCENT_EMERALD);
            draw_button(canvas, fonts, rect, label, if label.len() > 1 { 16 } else { 22 }, primary, focused, scale);
        }
    }
    let (msg, tone) = &pin.status;
    if pin.busy {
        let sw = measure_text(msg, scale.font_px(15), false).0.min(inner.width() as i32 - px(50));
        let sx = inner.x() + (inner.width() as i32 - sw - px(44)) / 2;
        draw_spinner(canvas, sx, l.status_y + px(11), phase, scale);
        fonts.draw_text_truncated(canvas, sx + px(44), l.status_y, msg, scale.font_px(15), false, inner.width() as i32 - px(50), tone_color(*tone));
    } else if *tone == Tone::Success {
        let sw = measure_text(msg, scale.font_px(15), false).0.min(inner.width() as i32 - px(50));
        let sx = inner.x() + (inner.width() as i32 - sw - px(26)) / 2;
        theme::draw_icon(canvas, icons, Icon::Check, sx + px(9), l.status_y + px(11), px(18), tone_color(*tone));
        fonts.draw_text_truncated(canvas, sx + px(26), l.status_y, msg, scale.font_px(15), false, inner.width() as i32 - px(50), tone_color(*tone));
    } else {
        fonts.draw_text_centered(canvas, Rect::new(inner.x(), l.status_y, inner.width(), scale.u32_px(22)), msg, scale.font_px(15), false, tone_color(*tone));
    }
    draw_button(canvas, fonts, l.new_code, "New Code", 15, None, hovered == Some(Target::NewCode), scale);
    draw_button(canvas, fonts, l.cancel, "Cancel", 15, None, hovered == Some(Target::Cancel), scale);
}

#[allow(clippy::too_many_arguments)]
fn draw_picker(
    canvas: &mut Canvas<Window>,
    fonts: &mut FontCache<'_>,
    icons: &mut theme::IconCache<'_>,
    state: &PairUiState,
    scroll: i32,
    hovered: Option<Target>,
    phase: f32,
    gamepad_hints: bool,
    scale: UiScale,
) {
    let (w, h) = canvas.output_size().map(|(w, h)| (w as i32, h as i32)).unwrap_or((1280, 800));
    let px = |n| scale.px(n);
    theme::fill_vertical_gradient(canvas, Rect::new(0, 0, w as u32, h as u32), Color::RGB(10, 15, 26), theme::BG_BASE);
    let title = match state.view {
        View::Browse => "Choose a PC to stream from",
        View::Manual => "Connect by address",
        View::Pin => "Pair this device",
    };
    match state.view {
        View::Browse => draw_browse(canvas, fonts, icons, state, w, h, scroll, hovered, phase, scale),
        View::Manual => draw_manual(canvas, fonts, state, w, h, hovered, phase, scale),
        View::Pin => {
            if let Some(pin) = &state.pin {
                draw_pin(canvas, fonts, icons, pin, w, h, hovered, phase, scale);
            }
        }
    }
    if state.view != View::Pin || pin_top(h, scale) > scale.safe_margin_y {
        draw_header(canvas, fonts, w, h, title, scale);
    }
    let back = if state.can_return { "Back" } else { "Quit" };
    let hints: Vec<(&str, &str)> = match (state.view, gamepad_hints) {
        (View::Browse, true) => vec![("A", "Select"), ("X", "Scan Again"), ("Y", "Enter Address"), ("B", back)],
        (View::Browse, false) => vec![("Enter", "Select"), ("R", "Scan Again"), ("M", "Enter Address"), ("Esc", back)],
        (View::Manual, true) => vec![("A", "Type"), ("X", "Delete"), ("RB", "Connect"), ("B", "Back")],
        (View::Manual, false) => vec![("Enter", "Connect"), ("Backspace", "Delete"), ("Ctrl+V", "Paste"), ("Esc", "Back")],
        (View::Pin, true) => vec![("A", "Type"), ("X", "Delete"), ("Y", "New Code"), ("B", "Cancel")],
        (View::Pin, false) => vec![("Enter", "Pair"), ("Backspace", "Delete"), ("F2", "New Code"), ("Esc", "Cancel")],
    };
    draw_footer(canvas, fonts, w, h, &hints, scale);
    if let Some((msg, tone)) = &state.status
        && state.view == View::Browse
    {
        let pw = theme::pill_width_scaled(msg, true, scale).min(w - 2 * scale.safe_margin_x - px(40)).max(1);
        let rect = Rect::new((w - pw) / 2, footer_y(h, scale) - px(50), pw as u32, scale.u32_px(theme::PILL_H as u32));
        theme::draw_pill_scaled(canvas, fonts, rect, msg, tone_color(*tone), true, PillStyle::Glass, false, scale);
    }
}

/// Runs `job` on a worker thread that reports to `tx`; a thread that cannot start is reported at once.
fn spawn_worker(tx: &mpsc::Sender<WorkerMsg>, name: &str, job: impl FnOnce() -> WorkerMsg + Send + 'static, on_fail: WorkerMsg) {
    let thread_tx = tx.clone();
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(move || {
        let _ = thread_tx.send(job());
    }) {
        log::warn!("Could not start {name}: {e}");
        let _ = tx.send(on_fail);
    }
}

/// Shows the picker until a PC is chosen or the player quits. With `can_return` (something to go back to), Back
/// returns `HostPickOutcome::Back`; otherwise it quits. Pairing results go into `store`.
pub fn run_host_picker(app: &mut SdlApp, store: &mut HostStore, can_return: bool) -> Result<HostPickOutcome> {
    let mut state = PairUiState::new(store.list(), can_return);
    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    let device_name = net::detect_device_name();
    let device_kind = net::detect_device_kind();
    let port = net::default_port();
    let mut pending: Option<Box<PendingClientPair>> = None;
    let mut last_scan: Option<Instant> = None;
    let mut scans_pending = 0;
    let mut scan_hosts = Vec::new();
    let mut scroll = 0i32;
    let mut hovered: Option<Target> = None;
    let mut pointer: Option<(i32, i32)> = None;
    let started = Instant::now();
    let text_input = app.sdl.video().ok().map(|v| v.text_input());
    let mut typing = false;

    // Buttons still held from the screen before (View, A) must be let go before they count here.
    let mut last_buttons = read_merged_controllers(&app.controllers).map_or(0, |g| g.buttons);
    let mut held_dir: Option<UiInput> = None;
    let mut dir_since = Instant::now();
    let mut dir_last = Instant::now();
    let mut dirty = true;

    let texture_creator = app.canvas.texture_creator();
    let mut fonts = FontCache::new(&texture_creator);
    let mut icons = theme::IconCache::new(&texture_creator);
    let mut last_input_gamepad = !app.controllers.is_empty();

    let outcome = 'outer: loop {
        let mut commands: Vec<PickCommand> = Vec::new();
        if state.view == View::Browse && !state.scanning && last_scan.is_none_or(|t| t.elapsed() >= RESCAN_EVERY) {
            commands.extend(state.start_scan());
        }

        // Answers from the workers.
        while let Ok(msg) = rx.try_recv() {
            dirty = true;
            match msg {
                WorkerMsg::Found(host) => state.on_discovered(host),
                WorkerMsg::ScanDone(hosts) => {
                    // Include any extra endpoints seen after the first reply from each PC.
                    for host in hosts {
                        net::merge_discovered(&mut scan_hosts, host);
                    }
                    scans_pending -= 1;
                    if scans_pending == 0 {
                        last_scan = Some(Instant::now());
                        scan_hosts.sort_by_key(|host| host.rtt);
                        state.on_scan(std::mem::take(&mut scan_hosts));
                    }
                }
                WorkerMsg::Probe(seq, result) => commands.extend(state.on_probe(seq, result)),
                WorkerMsg::Init(seq, result) => {
                    let report = match result {
                        Ok(PairInitOutcome::Challenge(p)) => {
                            let name = p.host_name.clone();
                            if state.awaiting == Some(seq) {
                                pending = Some(Box::new(p));
                            }
                            Ok(InitReport::Challenge { host_name: name })
                        }
                        Ok(PairInitOutcome::Refused { status, retry_after_secs, message }) => {
                            log::info!("Pairing refused ({status:?}, retry in {retry_after_secs} s): {message}");
                            Ok(InitReport::Refused { status, retry_after_secs })
                        }
                        Err(e) => Err(e),
                    };
                    state.on_pair_init(seq, report);
                }
                WorkerMsg::Confirm(seq, p, result) => {
                    let fresh = state.awaiting == Some(seq);
                    let report = match result {
                        Ok(PairConfirmOutcome::Paired { bundle, responder }) if fresh => {
                            log::info!("Paired with {} as device {}", bundle.host_name, bundle.device_id);
                            let host = match store.upsert_from_bundle(&bundle, responder, now_unix()) {
                                Ok(host) => host,
                                Err(e) => {
                                    log::error!("Paired, but the pairing was not saved ({e:#}); it lasts this session only");
                                    HostStore::host_from_bundle(&bundle, responder, now_unix())
                                }
                            };
                            state.on_pair_confirm(seq, Ok(ConfirmReport::Paired));
                            break 'outer HostPickOutcome::Connect(host);
                        }
                        Ok(PairConfirmOutcome::Paired { .. }) => Ok(ConfirmReport::Paired),
                        Ok(PairConfirmOutcome::WrongCode { tries_left }) => Ok(ConfirmReport::WrongCode { tries_left }),
                        Ok(PairConfirmOutcome::NoCode) => Ok(ConfirmReport::NoCode),
                        Ok(PairConfirmOutcome::Locked { retry_after_secs }) => Ok(ConfirmReport::Locked { retry_after_secs }),
                        Ok(PairConfirmOutcome::Failed { message }) => Ok(ConfirmReport::Failed { message }),
                        Err(e) => Err(e),
                    };
                    if fresh {
                        // The same exchange takes another code until the PC says otherwise.
                        pending = Some(p);
                    }
                    state.on_pair_confirm(seq, report);
                }
            }
        }

        let (w, h) = app.canvas.output_size().map(|(w, h)| (w as i32, h as i32)).unwrap_or((1280, 800));
        let ui_scale = app.ui_scale(w as u32, h as u32);
        let scale_for = |view| if view == View::Browse { ui_scale } else { keypad_scale(w, h, ui_scale) };
        let logical = app.canvas.window().size();
        let to_canvas = |x: i32, y: i32| {
            let (lw, lh) = (logical.0.max(1) as f64, logical.1.max(1) as f64);
            ((f64::from(x) * f64::from(w) / lw).round() as i32, (f64::from(y) * f64::from(h) / lh).round() as i32)
        };

        // Keyboard, mouse and touch.
        let events: Vec<Event> = app.event_pump.poll_iter().collect();
        let mut inputs: Vec<UiInput> = Vec::new();
        for ev in events {
            dirty = true;
            match ev {
                Event::Quit { .. } => break 'outer HostPickOutcome::Quit,
                Event::ControllerDeviceAdded { .. } | Event::ControllerDeviceRemoved { .. } => {
                    app.handle_controller_hotplug(&ev);
                }
                Event::KeyDown { scancode: Some(sc), keymod, repeat, .. } => {
                    last_input_gamepad = false;
                    if should_ignore_key_repeat(sc, repeat) {
                        continue;
                    }
                    let ctrl = keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD);
                    let shift = keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD);
                    let browse = state.view == View::Browse;
                    match sc {
                        Scancode::Q if ctrl && shift => break 'outer HostPickOutcome::Quit,
                        Scancode::Up => inputs.push(UiInput::Up),
                        Scancode::Down => inputs.push(UiInput::Down),
                        Scancode::Left => inputs.push(UiInput::Left),
                        Scancode::Right => inputs.push(UiInput::Right),
                        Scancode::Return | Scancode::KpEnter => inputs.push(UiInput::Submit),
                        Scancode::Space if browse => inputs.push(UiInput::Accept),
                        Scancode::Escape => inputs.push(UiInput::Back),
                        Scancode::Backspace => inputs.push(UiInput::Backspace),
                        Scancode::Tab if shift => inputs.push(UiInput::PrevSection),
                        Scancode::Tab => inputs.push(UiInput::NextSection),
                        Scancode::X | Scancode::R | Scancode::F5 if browse => inputs.push(UiInput::Secondary),
                        Scancode::Y | Scancode::M if browse => inputs.push(UiInput::Tertiary),
                        Scancode::F2 if state.view == View::Pin => inputs.push(UiInput::Tertiary),
                        Scancode::V if ctrl && !browse => {
                            if let Ok(text) = app.canvas.window().subsystem().clipboard().clipboard_text() {
                                inputs.extend(paste_inputs(state.view, &text));
                            }
                        }
                        _ => {}
                    }
                }
                Event::TextInput { text, .. } if state.view != View::Browse => {
                    inputs.extend(text.chars().map(UiInput::Char));
                }
                Event::MouseWheel { y, direction, .. } if state.view == View::Browse => {
                    let dy = normalize_wheel_y(y, direction == MouseWheelDirection::Flipped);
                    let l = browse_layout(w, h, &state, ui_scale);
                    let max = (l.content_bottom - l.viewport.1).max(0);
                    scroll = (scroll - i32::from(dy) * 60).clamp(0, max);
                }
                Event::MouseMotion { x, y, .. } => {
                    pointer = Some(to_canvas(x, y));
                }
                Event::MouseButtonUp { mouse_btn: MouseButton::Left, x, y, .. } => {
                    let (x, y) = to_canvas(x, y);
                    pointer = Some((x, y));
                    if let Some(t) = target_at(&state, w, h, x, y, scroll, scale_for(state.view)) {
                        commands.extend(state.tap(t));
                    }
                }
                Event::Window { win_event: WindowEvent::Leave | WindowEvent::FocusLost, .. } => pointer = None,
                _ => {}
            }
        }

        // The gamepad: presses on the way down, directions with hold-to-repeat.
        if let Some(gp) = read_merged_controllers(&app.controllers) {
            let chord = buttons::LB | buttons::RB | buttons::START | buttons::BACK;
            if gp.buttons & chord == chord {
                break 'outer HostPickOutcome::Quit;
            }
            let pressed = gp.buttons & !last_buttons;
            if gp.buttons != last_buttons {
                if gp.buttons != 0 {
                    last_input_gamepad = true;
                }
                dirty = true;
            }
            last_buttons = gp.buttons;
            for (bit, input) in [
                (buttons::A, UiInput::Accept),
                (buttons::B, UiInput::Back),
                (buttons::X, UiInput::Secondary),
                (buttons::Y, UiInput::Tertiary),
                (buttons::LB, UiInput::PrevSection),
                (buttons::RB, UiInput::NextSection),
            ] {
                if pressed & bit != 0 && gp.buttons & (buttons::LB | buttons::RB) != (buttons::LB | buttons::RB) {
                    inputs.push(input);
                }
            }
            const DEADZONE: i16 = 14_000;
            let dir = if gp.buttons & buttons::DPAD_UP != 0 || gp.ly < -DEADZONE {
                Some(UiInput::Up)
            } else if gp.buttons & buttons::DPAD_DOWN != 0 || gp.ly > DEADZONE {
                Some(UiInput::Down)
            } else if gp.buttons & buttons::DPAD_LEFT != 0 || gp.lx < -DEADZONE {
                Some(UiInput::Left)
            } else if gp.buttons & buttons::DPAD_RIGHT != 0 || gp.lx > DEADZONE {
                Some(UiInput::Right)
            } else {
                None
            };
            let now = Instant::now();
            match (dir, held_dir) {
                (Some(d), Some(old)) if d == old => {
                    last_input_gamepad = true;
                    if now.duration_since(dir_since) >= Duration::from_millis(280)
                        && now.duration_since(dir_last) >= Duration::from_millis(110)
                    {
                        inputs.push(d);
                        dir_last = now;
                    }
                }
                (Some(d), _) => {
                    last_input_gamepad = true;
                    inputs.push(d);
                    held_dir = Some(d);
                    dir_since = now;
                    dir_last = now;
                }
                (None, _) => held_dir = None,
            }
        }

        for input in inputs {
            commands.extend(state.input(input));
        }

        // Run what the screen asked for.
        for cmd in commands {
            dirty = true;
            match cmd {
                PickCommand::Scan => {
                    let saved_eps: Vec<SocketAddr> = state
                        .saved
                        .iter()
                        .flat_map(SavedHost::endpoint_addrs)
                        .take(24)
                        .collect();
                    let publish = {
                        let tx = tx.clone();
                        move |host: &DiscoveredHost| {
                            let _ = tx.send(WorkerMsg::Found(host.clone()));
                        }
                    };
                    scans_pending = 3;
                    let lan = publish.clone();
                    spawn_worker(&tx, "ds-discover", move || {
                        WorkerMsg::ScanDone(net::discover_lan_hosts(port, SCAN_FOR, lan))
                    }, WorkerMsg::ScanDone(Vec::new()));
                    let saved = publish.clone();
                    spawn_worker(&tx, "ds-saved", move || {
                        WorkerMsg::ScanDone(net::probe_saved_hosts(&saved_eps, Duration::from_millis(700), saved))
                    }, WorkerMsg::ScanDone(Vec::new()));
                    spawn_worker(&tx, "ds-tailscale", move || {
                        let peers = net::tailscale_peer_addrs(port);
                        WorkerMsg::ScanDone(net::probe_saved_hosts(&peers, SCAN_FOR, publish))
                    }, WorkerMsg::ScanDone(Vec::new()));
                }
                PickCommand::Probe { seq, text } => spawn_worker(
                    &tx,
                    "ds-probe",
                    move || {
                        let addrs = net::resolve_endpoints(std::slice::from_ref(&text), port);
                        if addrs.is_empty() {
                            return WorkerMsg::Probe(seq, Err(format!("Could not find '{text}'")));
                        }
                        if let Some(found) = addrs.iter().find_map(|&a| net::probe_direct_host(a, PROBE_FOR)) {
                            return WorkerMsg::Probe(seq, Ok(found));
                        }
                        let msg = if addrs.iter().any(|&a| net::ping_probe_alive(a, Duration::from_millis(450))) {
                            format!(
                                "PC at {text} responded, but discovery/pairing is unavailable on this path (enable Discoverable or connect via LAN/Tailscale/ZeroTier)."
                            )
                        } else {
                            format!(
                                "No StreamDeck PC answered at {text}. Check that StreamDeck Host is running, VPN/ZeroTier/Tailscale is connected, and UDP port {port} is allowed."
                            )
                        };
                        WorkerMsg::Probe(seq, Err(msg))
                    },
                    WorkerMsg::Probe(seq, Err("Could not start the search".into())),
                ),
                PickCommand::PairInit { seq, addr, .. } => {
                    pending = None;
                    let name = device_name.clone();
                    spawn_worker(
                        &tx,
                        "ds-pair-init",
                        move || WorkerMsg::Init(seq, net::pair_init(addr, &name, device_kind).map_err(|e| format!("{e:#}"))),
                        WorkerMsg::Init(seq, Err("Could not start pairing".into())),
                    );
                }
                PickCommand::PairConfirm { seq, pin } => match pending.take() {
                    Some(p) => {
                        let thread_tx = tx.clone();
                        let spawned = std::thread::Builder::new().name("ds-pair-confirm".into()).spawn(move || {
                            let result = net::pair_confirm(&p, &pin).map_err(|e| format!("{e:#}"));
                            let _ = thread_tx.send(WorkerMsg::Confirm(seq, p, result));
                        });
                        if let Err(e) = spawned {
                            // The exchange went with the thread that never started; a new code is needed.
                            log::warn!("Could not start ds-pair-confirm: {e}");
                            state.on_pair_confirm(seq, Ok(ConfirmReport::NoCode));
                        }
                    }
                    None => state.on_pair_confirm(seq, Ok(ConfirmReport::NoCode)),
                },
                PickCommand::CancelPair => pending = None,
                PickCommand::Connect { host_id, endpoints } => {
                    if let Err(e) = store.merge_endpoints(&host_id, &endpoints) {
                        log::warn!("New endpoints for {host_id} not saved: {e:#}");
                    }
                    if let Some(host) = store.get(&host_id) {
                        break 'outer HostPickOutcome::Connect(host.clone());
                    }
                }
                PickCommand::Remove { host_id } => {
                    let name = store.get(&host_id).map(|h| h.host_name.clone()).unwrap_or_default();
                    state.status = Some(match store.remove(&host_id) {
                        Ok(_) => (format!("Removed {name}. Pair again anytime."), Tone::Info),
                        Err(e) => {
                            log::warn!("Could not remove {host_id}: {e:#}");
                            ("Could not update the list of paired PCs".into(), Tone::Error)
                        }
                    });
                    state.set_saved(store.list());
                }
                PickCommand::Return => break 'outer HostPickOutcome::Back,
                PickCommand::Quit => break 'outer HostPickOutcome::Quit,
            }
        }

        // Typing is on only where there is something to type.
        let wants_text = state.view != View::Browse;
        if wants_text != typing {
            if let Some(ti) = &text_input {
                if wants_text { ti.start() } else { ti.stop() }
            }
            typing = wants_text;
        }

        // Keep the focused item in view, and follow the pointer.
        if state.view == View::Browse {
            let l = browse_layout(w, h, &state, ui_scale);
            if let Some(r) = focus_rect(&l, state.focus) {
                let s = scroll_to_show(r, l.viewport, scroll, l.content_bottom);
                if s != scroll {
                    scroll = s;
                    dirty = true;
                }
            }
        }
        let hover = pointer.and_then(|(x, y)| target_at(&state, w, h, x, y, scroll, scale_for(state.view)));
        if hover != hovered {
            hovered = hover;
            dirty = true;
        }

        let animating = state.scanning || state.manual.busy || state.pin.as_ref().is_some_and(|p| p.busy) || state.view == View::Manual;
        if !dirty && !animating {
            std::thread::sleep(Duration::from_millis(25));
            continue;
        }
        dirty = false;
        draw_picker(
            &mut app.canvas,
            &mut fonts,
            &mut icons,
            &state,
            scroll,
            hovered,
            started.elapsed().as_secs_f32(),
            last_input_gamepad,
            scale_for(state.view),
        );
        app.canvas.present();
        std::thread::sleep(Duration::from_millis(16));
    };
    if typing && let Some(ti) = &text_input {
        ti.stop();
    }
    Ok(outcome)
}

/// Key repeats are allowed only for directional navigation and Backspace so holding an
/// activation, removal, or mode-switch key never triggers unintended repeated actions.
fn should_ignore_key_repeat(sc: Scancode, repeat: bool) -> bool {
    repeat
        && !matches!(
            sc,
            Scancode::Up
                | Scancode::Down
                | Scancode::Left
                | Scancode::Right
                | Scancode::Backspace
        )
}

/// Filters pasted clipboard text for the active text entry view so accidental newlines or junk never sneak in.
fn paste_inputs(view: View, text: &str) -> Vec<UiInput> {
    match view {
        View::Browse => Vec::new(),
        View::Manual => text
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || ".:-[]".contains(*c))
            .take(MAX_MANUAL_LEN)
            .map(UiInput::Char)
            .collect(),
        View::Pin => text
            .chars()
            .filter(char::is_ascii_digit)
            .take(PIN_LEN)
            .map(UiInput::Char)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(id: &str, name: &str) -> SavedHost {
        SavedHost {
            host_id: id.into(),
            host_name: name.into(),
            device_id: "d".into(),
            device_key: "k".into(),
            endpoints: vec!["10.0.0.2:47998".into()],
            last_connected_at: 1,
            preferred_width: None,
            preferred_height: None,
            preferred_fps: None,
            preferred_codec: None,
            quality_chosen: false,
            codec_chosen: false,
        }
    }

    fn found(id: u8, name: &str) -> DiscoveredHost {
        DiscoveredHost {
            host_id: [id; 16],
            host_id_hex: net::host_id_hex(&[id; 16]),
            host_name: name.into(),
            addr: SocketAddr::from(([192, 168, 1, id], 47998)),
            udp_port: 47998,
            web_port: 8443,
            flags: streamdeck_proto::packet::DISCOVER_FLAG_PAIRING_AVAILABLE,
            endpoints: vec![],
            rtt: Duration::from_millis(3),
        }
    }

    fn pair_init_seq(cmds: &[PickCommand]) -> u64 {
        cmds.iter()
            .find_map(|c| match c {
                PickCommand::PairInit { seq, .. } => Some(*seq),
                _ => None,
            })
            .expect("a PairInit")
    }

    #[test]
    fn partial_scan_shows_replies_without_ending_scan_or_duplicating_hosts() {
        let mut state = PairUiState::new(vec![saved(&"aa".repeat(16), "Den PC")], false);
        state.start_scan();
        let slow = found(0xAA, "Den PC");
        let mut fast = slow.clone();
        fast.rtt = Duration::from_millis(1);
        state.on_discovered(slow);
        state.on_discovered(fast.clone());
        state.on_discovered(found(2, "Office"));
        state.on_discovered(found(2, "Office"));
        assert_eq!(state.online, [(fast.host_id_hex.clone(), fast.addr, fast.rtt)]);
        assert_eq!(state.found.len(), 1);
        assert!(state.scanning);
        assert_eq!(state.start_scan(), None);
        state.focus = BrowseFocus::Found(0);
        state.on_scan(vec![fast, found(3, "Laptop"), found(2, "Office")]);
        assert_eq!(state.focus, BrowseFocus::Found(1));
        assert!(!state.scanning);
    }

    #[test]
    fn browsing_moves_between_paired_found_and_actions() {
        let mut s = PairUiState::new(vec![saved(&"aa".repeat(16), "Den PC")], false);
        assert_eq!(s.focus, BrowseFocus::Saved(0, SavedButton::Connect));
        assert_eq!(s.start_scan(), Some(PickCommand::Scan));
        assert_eq!(s.start_scan(), None, "one scan at a time");
        // A paired PC that answers shows as online; the others can be paired.
        s.on_scan(vec![found(0xAA, "Den PC"), found(2, "Office"), found(3, "Laptop")]);
        assert_eq!(s.found.len(), 2);
        assert_eq!(s.online.len(), 1);
        s.input(UiInput::Right);
        assert_eq!(s.focus, BrowseFocus::Saved(0, SavedButton::RePair));
        s.input(UiInput::Right);
        assert_eq!(s.focus, BrowseFocus::Saved(0, SavedButton::Remove));
        s.input(UiInput::Down);
        assert_eq!(s.focus, BrowseFocus::Found(0));
        s.input(UiInput::NextSection);
        assert_eq!(s.focus, BrowseFocus::ScanAgain);
        s.input(UiInput::Right);
        assert_eq!(s.focus, BrowseFocus::Manual);
        s.input(UiInput::Down);
        assert_eq!(s.focus, BrowseFocus::Manual, "the last row stays");
        s.input(UiInput::PrevSection);
        assert_eq!(s.focus, BrowseFocus::Found(0));
        s.input(UiInput::PrevSection);
        assert!(matches!(s.focus, BrowseFocus::Saved(0, _)));
        // Connect hands over where the PC was just seen.
        s.input(UiInput::Left);
        s.input(UiInput::Left);
        let cmds = s.input(UiInput::Accept);
        assert_eq!(cmds, vec![PickCommand::Connect { host_id: "aa".repeat(16), endpoints: vec![found(0xAA, "").addr] }]);
        // B quits from the first screen, returns when a PC is in use.
        assert_eq!(s.input(UiInput::Back), vec![PickCommand::Quit]);
        s.can_return = true;
        assert_eq!(s.input(UiInput::Back), vec![PickCommand::Return]);
        // Losing PCs from the list keeps the focus on something that exists.
        s.focus = BrowseFocus::Found(1);
        s.on_scan(vec![]);
        assert_eq!(s.focus, BrowseFocus::ScanAgain);
    }

    #[test]
    fn removing_a_paired_pc_needs_a_second_press() {
        let mut s = PairUiState::new(vec![saved("a", "Den PC"), saved("b", "Office")], true);
        s.input(UiInput::Right);
        assert_eq!(s.focus, BrowseFocus::Saved(0, SavedButton::RePair));
        s.input(UiInput::Right);
        assert_eq!(s.focus, BrowseFocus::Saved(0, SavedButton::Remove));
        assert!(s.input(UiInput::Accept).is_empty());
        assert_eq!(s.confirm_remove.as_deref(), Some("a"));
        // Moving away forgets the first press.
        s.input(UiInput::Down);
        s.input(UiInput::Up);
        assert_eq!(s.confirm_remove, None);
        assert!(s.input(UiInput::Accept).is_empty());
        assert_eq!(s.input(UiInput::Accept), vec![PickCommand::Remove { host_id: "a".into() }]);
        s.set_saved(vec![saved("b", "Office")]);
        assert_eq!(s.confirm_remove, None);
        assert_eq!(s.focus, BrowseFocus::Saved(0, SavedButton::Connect));
        // A fresh press after removal targets Connect on PC #2, not Remove.
        assert_eq!(s.input(UiInput::Accept), vec![PickCommand::Connect { host_id: "b".into(), endpoints: vec![] }]);
    }

    #[test]
    fn removing_the_only_saved_pc_moves_focus_to_scan_again() {
        let mut s = PairUiState::new(vec![saved("a", "Den PC")], true);
        s.on_scan(vec![found(2, "Office")]);
        s.input(UiInput::Right);
        s.input(UiInput::Right);
        assert_eq!(s.focus, BrowseFocus::Saved(0, SavedButton::Remove));
        assert!(s.input(UiInput::Accept).is_empty());
        assert_eq!(s.confirm_remove.as_deref(), Some("a"));
        assert_eq!(s.input(UiInput::Accept), vec![PickCommand::Remove { host_id: "a".into() }]);
        assert_eq!(s.confirm_remove, None);
        s.set_saved(vec![]);
        assert_eq!(s.confirm_remove, None);
        assert_eq!(s.focus, BrowseFocus::ScanAgain);
    }

    #[test]
    fn key_repeat_is_ignored_except_for_navigation_and_backspace() {
        let ignored_on_repeat = [
            Scancode::Return,
            Scancode::KpEnter,
            Scancode::Space,
            Scancode::Escape,
            Scancode::Tab,
            Scancode::X,
            Scancode::R,
            Scancode::F5,
            Scancode::Y,
            Scancode::M,
            Scancode::F2,
        ];
        for sc in ignored_on_repeat {
            assert!(!should_ignore_key_repeat(sc, false), "{sc:?} fresh press should work");
            assert!(should_ignore_key_repeat(sc, true), "{sc:?} repeat should be ignored");
        }
        let allowed_on_repeat = [
            Scancode::Up,
            Scancode::Down,
            Scancode::Left,
            Scancode::Right,
            Scancode::Backspace,
        ];
        for sc in allowed_on_repeat {
            assert!(!should_ignore_key_repeat(sc, false), "{sc:?} fresh press should work");
            assert!(!should_ignore_key_repeat(sc, true), "{sc:?} repeat should be allowed");
        }
    }

    #[test]
    fn a_typed_address_is_edited_validated_and_probed() {
        let mut s = PairUiState::new(vec![], false);
        assert_eq!(s.focus, BrowseFocus::ScanAgain);
        s.input(UiInput::Tertiary);
        assert_eq!(s.view, View::Manual);
        for c in "192.168.1.2!".chars() {
            s.input(UiInput::Char(c));
        }
        assert_eq!(s.manual.text, "192.168.1.2", "characters an address never has are ignored");
        s.input(UiInput::Backspace);
        s.input(UiInput::Char('0'));
        assert_eq!(s.manual.text, "192.168.1.0");
        // The on-screen keypad types the focused key: right twice from "1" is "3".
        s.input(UiInput::Right);
        s.input(UiInput::Right);
        s.input(UiInput::Accept);
        assert_eq!(s.manual.text, "192.168.1.03");
        s.input(UiInput::Secondary);
        assert_eq!(s.manual.text, "192.168.1.0");
        // Down to the letters, then to the last row; the keys clamp into the shorter row.
        for _ in 0..4 {
            s.input(UiInput::Down);
        }
        assert_eq!(s.manual.focus.0, MANUAL_KEYS.len() - 1);
        assert!(s.manual.focus.1 < 3);
        s.input(UiInput::NextSection);
        assert_eq!(s.manual.focus, (4, 2));
        let cmds = s.input(UiInput::Accept);
        let PickCommand::Probe { seq, text } = &cmds[0] else { panic!("{cmds:?}") };
        assert_eq!(text, "192.168.1.0");
        assert!(s.manual.busy);
        assert!(s.input(UiInput::Submit).is_empty(), "one probe at a time");
        // Nobody there: the error shows and the field stays.
        assert!(s.on_probe(*seq, Err("No StreamDeck PC answered".into())).is_empty());
        assert_eq!(s.manual.error.as_deref(), Some("No StreamDeck PC answered"));
        // An empty field is not probed.
        s.manual.focus = (4, 1);
        s.input(UiInput::Accept);
        assert_eq!(s.manual.text, "");
        assert!(s.input(UiInput::Submit).is_empty());
        assert!(s.manual.error.is_some());
        // A PC answers: the code screen opens and asks it for a code.
        for c in "[fd7a::1]:47998".chars() {
            s.input(UiInput::Char(c));
        }
        let cmds = s.input(UiInput::Submit);
        let PickCommand::Probe { seq, .. } = cmds[0] else { panic!() };
        let cmds = s.on_probe(seq, Ok(found(4, "Studio")));
        assert_eq!(s.view, View::Pin);
        assert!(matches!(&cmds[0], PickCommand::PairInit { host_name, .. } if host_name == "Studio"));
    }

    #[test]
    fn typed_addresses_are_checked_before_anything_is_sent() {
        assert_eq!(validate_manual_address("  192.168.1.20 ").unwrap(), "192.168.1.20");
        assert_eq!(validate_manual_address("Gaming-PC.local").unwrap(), "gaming-pc.local");
        assert_eq!(validate_manual_address("[fd7a:115c::1]:47998").unwrap(), "[fd7a:115c::1]:47998");
        assert!(validate_manual_address("").is_err());
        assert!(validate_manual_address("a b").is_err());
        assert!(validate_manual_address("]::1[").is_err());
        assert!(validate_manual_address("[::1").is_err());
        assert!(validate_manual_address(&"1".repeat(MAX_MANUAL_LEN + 1)).is_err());
    }

    #[test]
    fn the_code_screen_takes_six_digits_and_reports_each_answer() {
        let mut s = PairUiState::new(vec![], false);
        s.on_scan(vec![found(5, "Den PC")]);
        s.focus = BrowseFocus::Found(0);
        let cmds = s.input(UiInput::Accept);
        let seq = pair_init_seq(&cmds);
        assert_eq!(s.view, View::Pin);
        // Digits before the PC shows a code are not taken.
        s.input(UiInput::Char('1'));
        assert_eq!(s.pin.as_ref().unwrap().digits, "");
        s.on_pair_init(seq, Ok(InitReport::Challenge { host_name: "Den PC".into() }));
        assert!(s.pin.as_ref().unwrap().ready);
        for c in "12a3".chars() {
            s.input(UiInput::Char(c));
        }
        assert_eq!(s.pin.as_ref().unwrap().digits, "123");
        s.input(UiInput::Backspace);
        // Keypad: focus starts on "1"; down twice and right once is "8".
        s.input(UiInput::Down);
        s.input(UiInput::Down);
        s.input(UiInput::Right);
        s.input(UiInput::Accept);
        assert_eq!(s.pin.as_ref().unwrap().digits, "128");
        // Too few digits: no request.
        assert!(s.input(UiInput::Submit).is_empty());
        assert_eq!(s.pin.as_ref().unwrap().status.1, Tone::Warning);
        for c in "4567".chars() {
            s.input(UiInput::Char(c));
        }
        let pin = s.pin.as_ref().unwrap();
        assert_eq!((pin.digits.as_str(), pin.focus), ("128456", PIN_KEY_PAIR), "a seventh digit is dropped, Pair focused");
        let cmds = s.input(UiInput::Accept);
        let [PickCommand::PairConfirm { seq, pin }] = cmds.as_slice() else { panic!("{cmds:?}") };
        assert_eq!(pin, "128456");
        assert!(s.input(UiInput::Submit).is_empty(), "one answer at a time");
        // Wrong: the boxes empty and the tries left show.
        s.on_pair_confirm(*seq, Ok(ConfirmReport::WrongCode { tries_left: 4 }));
        let p = s.pin.as_ref().unwrap();
        assert_eq!(p.digits, "");
        assert!(p.status.0.contains("4 tries left"), "{}", p.status.0);
        // A stale answer changes nothing.
        s.on_pair_confirm(*seq, Ok(ConfirmReport::Paired));
        assert_eq!(s.pin.as_ref().unwrap().status.1, Tone::Warning);
        // Right: success.
        for c in "654321".chars() {
            s.input(UiInput::Char(c));
        }
        let cmds = s.input(UiInput::Submit);
        let [PickCommand::PairConfirm { seq, .. }] = cmds.as_slice() else { panic!() };
        s.on_pair_confirm(*seq, Ok(ConfirmReport::Paired));
        assert_eq!(s.pin.as_ref().unwrap().status.1, Tone::Success);
    }

    #[test]
    fn an_expired_or_locked_code_offers_a_new_one_and_cancel_goes_back() {
        let mut s = PairUiState::new(vec![], true);
        s.on_scan(vec![found(6, "Den PC")]);
        s.focus = BrowseFocus::Found(0);
        let seq = pair_init_seq(&s.input(UiInput::Accept));
        s.on_pair_init(seq, Ok(InitReport::Refused { status: PairChallengeStatus::Locked, retry_after_secs: 300 }));
        let p = s.pin.as_ref().unwrap();
        assert!(!p.ready && p.status.0.contains("5 min"), "{:?}", p.status);
        assert!(s.input(UiInput::Submit).is_empty(), "no code to confirm");
        // New Code asks again, forgetting the old exchange first.
        let cmds = s.input(UiInput::Tertiary);
        assert_eq!(cmds[0], PickCommand::CancelPair);
        let seq = pair_init_seq(&cmds);
        s.on_pair_init(seq, Ok(InitReport::Challenge { host_name: "Den PC".into() }));
        for c in "111111".chars() {
            s.input(UiInput::Char(c));
        }
        let cmds = s.input(UiInput::Submit);
        let [PickCommand::PairConfirm { seq, .. }] = cmds.as_slice() else { panic!() };
        s.on_pair_confirm(*seq, Ok(ConfirmReport::NoCode));
        assert!(!s.pin.as_ref().unwrap().ready);
        assert!(s.pin.as_ref().unwrap().status.0.contains("new code"));
        // An unreachable PC says so.
        let seq = pair_init_seq(&s.input(UiInput::Tertiary));
        s.on_pair_init(seq, Err("the PC at 192.168.1.6:47998 did not answer".into()));
        assert_eq!(s.pin.as_ref().unwrap().status.1, Tone::Error);
        // Cancel: back to the list, the exchange forgotten, later answers ignored.
        let seq = pair_init_seq(&s.input(UiInput::Tertiary));
        assert_eq!(s.input(UiInput::Back), vec![PickCommand::CancelPair]);
        assert_eq!((s.view, s.pin.is_none()), (View::Browse, true));
        s.on_pair_init(seq, Ok(InitReport::Challenge { host_name: "x".into() }));
        assert!(s.pin.is_none());
    }

    #[test]
    fn taps_land_on_what_is_drawn_at_every_size() {
        let mut s = PairUiState::new(vec![saved("a", "Den PC"), saved("b", "Office")], false);
        s.on_scan(vec![found(2, "Laptop"), found(3, "Studio")]);
        for (w, h) in [(320, 240), (640, 480), (800, 600), (1280, 800), (1920, 1080), (3840, 2160)] {
            for mode in [theme::UiMode::Auto, theme::UiMode::Desktop, theme::UiMode::Handheld, theme::UiMode::Tv] {
                let scale = UiScale::compute(w as u32, h as u32, mode);
                // The list: every item's center hits it (scrolled into view first), and items never overlap.
                let l = browse_layout(w, h, &s, scale);
                for (i, (t, r)) in l.items.iter().enumerate() {
                    assert!(r.x() >= 0 && r.right() <= w, "{t:?} leaves {w}x{h}");
                    for (u, q) in &l.items[i + 1..] {
                        assert!(!r.has_intersection(*q), "{t:?} overlaps {u:?} at {w}x{h}");
                    }
                    let scroll = scroll_to_show(*r, l.viewport, 0, l.content_bottom);
                    let c = r.center();
                    assert_eq!(target_at(&s, w, h, c.x(), c.y() - scroll, scroll, scale), Some(*t), "{t:?} at {w}x{h}");
                }
                let scale = keypad_scale(w, h, scale);
                // The keypads fit the window and do not overlap.
                for (view, keys) in [(View::Manual, manual_layout(w, h, scale).keys), (View::Pin, pin_layout(w, h, scale).keys)] {
                    for (i, (t, r)) in keys.iter().enumerate() {
                        assert!(r.x() >= 0 && r.right() <= w && r.y() >= 0 && r.bottom() <= footer_y(h, scale), "{t:?} leaves {w}x{h}");
                        for (u, q) in &keys[i + 1..] {
                            assert!(!r.has_intersection(*q), "{t:?} overlaps {u:?}");
                        }
                        let mut st = s.clone();
                        st.view = view;
                        assert_eq!(target_at(&st, w, h, r.center().x(), r.center().y(), 0, scale), Some(*t));
                    }
                }
                let p = pin_layout(w, h, scale);
                assert!(p.card.y() >= pin_top(h, scale) && p.card.bottom() <= footer_y(h, scale), "code card leaves {w}x{h}: {:?}", p.card);
                assert!(p.cancel.bottom() <= p.card.bottom() && p.boxes.iter().all(|b| b.right() <= p.card.right()));
                let m = manual_layout(w, h, scale);
                assert!(m.input.bottom() < m.keys[0].1.y());
            }
        }
        // A tap on Found starts pairing, like A does.
        let mut st = s.clone();
        assert!(matches!(st.tap(Target::Found(1)).as_slice(), [PickCommand::PairInit { host_name, .. }] if host_name == "Studio"));
        assert_eq!(st.tap(Target::Cancel), vec![PickCommand::CancelPair]);
        assert_eq!(st.view, View::Browse);
        // A tap on another screen's target does nothing.
        assert!(st.tap(Target::PinKey(3)).is_empty());
    }

    #[test]
    fn paste_inputs_filters_manual_addresses_and_pins() {
        let chars = |v: Vec<UiInput>| -> String {
            v.into_iter()
                .filter_map(|i| match i {
                    UiInput::Char(c) => Some(c),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(chars(paste_inputs(View::Manual, "  10.51.2.48:47998\r\n")), "10.51.2.48:47998");
        assert_eq!(chars(paste_inputs(View::Manual, " [fd7a::1]:47998!@# ")), "[fd7a::1]:47998");
        assert_eq!(chars(paste_inputs(View::Manual, &"a".repeat(100))).len(), MAX_MANUAL_LEN);
        assert_eq!(chars(paste_inputs(View::Pin, " 123 456\n")), "123456");
        assert_eq!(chars(paste_inputs(View::Pin, "ab98-76-54321")), "987654");
        assert!(paste_inputs(View::Browse, "123456").is_empty());
    }
}
