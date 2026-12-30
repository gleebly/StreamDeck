//! Monitors-off streaming: when the captured monitor goes away (switched off at its power button), no other monitor
//! is left and something streams (the Deck, or a browser), the Deck gets a KWin virtual output of the host's own
//! instead, and KWin moves the windows onto it. When any monitor is back for `BACK_AFTER`, the Deck sees a monitor
//! again and the virtual output goes, so KWin moves the windows back. While any monitor is connected nothing changes:
//! no virtual output, and the main display stays.
//!
//! `Fallback::step` decides, from what is captured and which outputs KWin lists; `carry_out` does it, with the steps
//! that touch the desktop passed in so that tests stand in for them. `OutputWatch` lists KWin's outputs on a thread of
//! its own, so the main loop never waits for KWin.

use crate::kwin_capture::{CaptureTarget, KwinCapture, OutputList};
use anyhow::{Context, Result, bail};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// KWin names the virtual output after this: `Virtual-StreamDeck` (seen with KWin 6.8).
pub const VIRTUAL_OUTPUT: &str = "StreamDeck";
const IDLE_DROP_AFTER: Duration = Duration::from_secs(30);

/// Captures are opened at most this often, as the reopen after a closed stream always was.
pub const REOPEN_EVERY: Duration = Duration::from_secs(2);
/// A monitor has to be back this long before the Deck leaves the virtual output: a waking monitor may come and go.
pub const BACK_AFTER: Duration = Duration::from_secs(2);
/// Between two moves from one monitor to another that is preferred (`Action::ToPreferred`), at least this long: a
/// main monitor that keeps coming and going does not drag the Deck along each time.
pub const MONITOR_SWITCH_GAP: Duration = Duration::from_secs(5);
/// After moves to the preferred monitor that failed (it is listed but does not open, or KWin opened another), the
/// next one waits this long: 5, 10, 30, then every 60 s, until the output list changes. Each try holds the main loop
/// up and restarts the Deck's encoder.
pub const PREFERRED_BACKOFF: [Duration; 4] =
    [Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(30), Duration::from_secs(60)];
/// After KWin could not make a virtual output, the next try waits this long.
pub const VIRTUAL_RETRY: Duration = Duration::from_secs(10);
/// A closed capture waits this long for an output list taken after it closed, to tell standby (still listed) from a
/// monitor switched off (gone).
const FRESH_WAIT: Duration = Duration::from_millis(1500);
/// An output list older than this (KWin stopped answering) tells nothing any more.
const STALE: Duration = Duration::from_secs(5);
/// How often `OutputWatch` asks KWin, and the least time between two lists when asked to hurry.
const WATCH_EVERY: Duration = Duration::from_secs(1);
const WATCH_MIN_GAP: Duration = Duration::from_millis(100);
const WATCH_STOP_WAIT: Duration = Duration::from_secs(1);
/// `kscreen-doctor` answers in well under a second; a hung one must not hold the host up for longer than this.
const KSCREEN_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether `name` is a virtual output of ours: KWin calls it `Virtual-` and the name asked for. Never a monitor, also
/// while one that is closing is still listed.
pub fn is_ours(name: &str) -> bool {
    name.strip_prefix("Virtual-") == Some(VIRTUAL_OUTPUT)
}

/// What the Deck's capture shows now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Showing<'a> {
    /// A monitor, by its output name; `closed` once KWin ended the stream.
    Monitor { name: &'a str, closed: bool },
    /// Our virtual output.
    Virtual { name: &'a str, closed: bool },
    /// No capture: the virtual output was dropped with no monitor to go back to.
    Nothing,
}

impl Showing<'_> {
    pub fn closed(&self) -> bool {
        match *self {
            Showing::Monitor { closed, .. } | Showing::Virtual { closed, .. } => closed,
            Showing::Nothing => true,
        }
    }
}

/// What `Fallback::step` sees.
#[derive(Debug, Clone, Copy)]
pub struct View<'a> {
    /// KWin's latest output list and when it was taken (our own virtual output may be in it). `None`: unknown, and
    /// then the host never goes virtual.
    pub outputs: Option<(Instant, &'a [String])>,
    /// KWin's output order from the same list, main output first (may be empty).
    pub order: &'a [String],
    /// `--monitor`: the monitor the Deck should show whenever it is listed.
    pub pinned: Option<&'a str>,
    pub showing: Showing<'a>,
    /// `virtual_display=on`: keep streaming when the monitors are off.
    pub fallback_on: bool,
    /// The Deck or a browser is streaming: only then is a virtual output worth making.
    pub streaming: bool,
}

/// What to do about the Deck's capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Stay,
    /// Open the monitor again (`--monitor`, or the main one): after standby, or onto another monitor that is left.
    ReopenMonitor,
    /// Make the virtual output and show it.
    GoVirtual,
    /// A monitor is back (or the fallback was turned off): show it, then let the virtual output go.
    BackToMonitor,
    /// Release the virtual output after idle expiry, closure or disabling fallback.
    DropVirtual,
    /// The Deck shows a monitor, but not the one it should (`--monitor` if listed, else KWin's main one), which has
    /// been listed for `BACK_AFTER`: show that one, by its name, then let the other capture go.
    ToPreferred(String),
}

/// The decisions, with their clocks. Time comes in from the caller, so tests choose it.
#[derive(Debug, Default)]
pub struct Fallback {
    idle_since: Option<Instant>,
    /// Since when the capture is closed.
    closed_since: Option<Instant>,
    /// The last time a capture was opened (or tried).
    last_open: Option<Instant>,
    /// Since when a monitor is back while the virtual output is shown.
    back_since: Option<Instant>,
    /// The last time KWin could not make the virtual output (or closed it right after).
    virtual_failed: Option<Instant>,
    /// When the virtual output was last made.
    virtual_made: Option<Instant>,
    /// The monitor the Deck should show instead of the one it shows, and since when it is so.
    preferred_since: Option<(String, Instant)>,
    /// The last move to a preferred monitor.
    last_switch: Option<Instant>,
    /// Moves to the preferred monitor that failed in a row, since the output list last changed.
    preferred_failures: usize,
    /// The last fresh output list (names, then order), to tell when it changes.
    seen_list: Option<(Vec<String>, Vec<String>)>,
}

pub fn rollback_virtual(created_for_session: bool, browser_streaming: bool) -> bool {
    created_for_session && !browser_streaming
}

impl Fallback {
    pub fn step(&mut self, now: Instant, view: &View) -> Action {
        let elapsed = |since: Instant| now.saturating_duration_since(since);
        if view.streaming || !matches!(view.showing, Showing::Virtual { closed: false, .. }) {
            self.idle_since = None;
        }
        if !view.showing.closed() {
            self.closed_since = None;
        } else if self.closed_since.is_none() {
            self.closed_since = Some(now);
            // KWin closing a virtual output soon after making it counts as not making it: retried at the slow rate.
            let soon = self.virtual_made.is_some_and(|t| elapsed(t) < VIRTUAL_RETRY);
            if soon && matches!(view.showing, Showing::Virtual { .. }) {
                self.virtual_failed = Some(now);
            }
        }
        let ours = match view.showing {
            Showing::Virtual { name, .. } => Some(name),
            _ => None,
        };
        // The monitors KWin lists: everything but virtual outputs of ours. `None`: unknown.
        let physical: Option<Vec<&str>> = match view.outputs {
            Some((at, _)) if self.closed_since.is_some_and(|c| at < c && elapsed(c) < FRESH_WAIT) => {
                // Closed: no monitor is shown, so none is waiting to be preferred either.
                self.preferred_since = None;
                return Action::Stay;
            }
            Some((at, names)) if elapsed(at) < STALE => {
                Some(names.iter().map(String::as_str).filter(|&n| !is_ours(n) && Some(n) != ours).collect())
            }
            _ => None,
        };
        if let Some((at, names)) = view.outputs
            && elapsed(at) < STALE
            && self.seen_list.as_ref().is_none_or(|(n, o)| n != names || o != view.order)
        {
            // Another list: a preferred monitor that would not open may now.
            self.seen_list = Some((names.to_vec(), view.order.to_vec()));
            self.preferred_failures = 0;
        }
        // Any monitor at all, pinned or not: while there is one, the virtual output stays away.
        let any_monitor = physical.as_ref().map(|names| !names.is_empty());
        // Monitors are tried every `REOPEN_EVERY`; the virtual output on its own clock, so a Deck that connects with
        // the monitors off gets it at once.
        let open_due = self.last_open.is_none_or(|t| elapsed(t) >= REOPEN_EVERY);
        let virtual_due = self.virtual_failed.is_none_or(|t| elapsed(t) >= VIRTUAL_RETRY);
        let go_virtual = view.fallback_on && view.streaming && any_monitor == Some(false) && virtual_due;

        // The monitor the Deck should show: the pinned one if listed, else KWin's main one.
        let preferred = physical.as_ref().and_then(|names| {
            view.pinned
                .filter(|p| names.contains(p))
                .or_else(|| view.order.iter().map(String::as_str).find(|n| names.contains(n)))
        });
        let showing_other = match view.showing {
            Showing::Monitor { name, closed: false } => preferred.filter(|&p| p != name),
            _ => None,
        };
        match (showing_other, &self.preferred_since) {
            (Some(p), Some((q, _))) if p == q => {}
            (Some(p), _) => self.preferred_since = Some((p.to_owned(), now)),
            (None, _) => self.preferred_since = None,
        }

        match view.showing {
            Showing::Monitor { name, closed } => {
                self.back_since = None;
                let gone = physical.as_ref().is_some_and(|names| !names.contains(&name));
                if gone && go_virtual {
                    return Action::GoVirtual;
                }
                if !open_due {
                    return Action::Stay;
                }
                if !gone && closed {
                    // Standby or a mode change: the output is still there, so it is the one to reopen.
                    return Action::ReopenMonitor;
                }
                if !gone {
                    // Shown, but another is preferred (the main monitor back after a wake): once that has been so
                    // for `BACK_AFTER`, and not sooner than `MONITOR_SWITCH_GAP` after the last such move (longer
                    // after moves that failed).
                    let wait = match self.preferred_failures {
                        0 => MONITOR_SWITCH_GAP,
                        n => PREFERRED_BACKOFF[(n - 1).min(PREFERRED_BACKOFF.len() - 1)],
                    };
                    let gap = self.last_switch.is_none_or(|t| elapsed(t) >= wait);
                    return match &self.preferred_since {
                        Some((p, since)) if elapsed(*since) >= BACK_AFTER && gap => Action::ToPreferred(p.clone()),
                        _ => Action::Stay,
                    };
                }
                if any_monitor == Some(true) || closed {
                    // Another monitor (the pinned one if listed, else the main one), or retries as before.
                    Action::ReopenMonitor
                } else {
                    // Gone, nothing to go to: KWin ends the stream next, and the reopen retries from then.
                    Action::Stay
                }
            }
            Showing::Virtual { closed, .. } => {
                if !closed && !view.streaming && elapsed(*self.idle_since.get_or_insert(now)) >= IDLE_DROP_AFTER {
                    self.idle_since = None;
                    return Action::DropVirtual;
                }
                if !view.fallback_on {
                    self.back_since = None;
                    return match any_monitor {
                        Some(true) if open_due => Action::BackToMonitor,
                        Some(true) => Action::Stay,
                        _ => Action::DropVirtual,
                    };
                }
                if any_monitor == Some(true) {
                    let back = *self.back_since.get_or_insert(now);
                    return if elapsed(back) >= BACK_AFTER && open_due { Action::BackToMonitor } else { Action::Stay };
                }
                self.back_since = None;
                if !closed {
                    Action::Stay
                } else if go_virtual {
                    Action::GoVirtual
                } else if !view.streaming {
                    // KWin closed it and nobody watches: let it go.
                    Action::DropVirtual
                } else if any_monitor.is_none() && open_due {
                    // No list: as without the fallback, try the monitor.
                    Action::ReopenMonitor
                } else {
                    Action::Stay
                }
            }
            Showing::Nothing => {
                self.back_since = None;
                if go_virtual {
                    Action::GoVirtual
                } else if open_due {
                    Action::ReopenMonitor
                } else {
                    Action::Stay
                }
            }
        }
    }

    /// The caller carried `action` out (`ok`) or failed to.
    pub fn done(&mut self, action: &Action, ok: bool, now: Instant) {
        if ok && !matches!(action, Action::Stay) {
            self.idle_since = None;
        }
        match action {
            Action::Stay | Action::DropVirtual => return,
            Action::GoVirtual if ok => (self.virtual_failed, self.virtual_made) = (None, Some(now)),
            Action::GoVirtual => self.virtual_failed = Some(now),
            // A failure waits for the monitor to be back for another `BACK_AFTER`.
            Action::BackToMonitor => self.back_since = None,
            Action::ReopenMonitor => {}
            Action::ToPreferred(_) => {
                (self.preferred_since, self.last_switch) = (None, Some(now));
                self.preferred_failures = if ok { 0 } else { self.preferred_failures + 1 };
            }
        }
        self.last_open = Some(now);
    }
}

/// What switching needs to know of the Deck's capture.
pub trait DeckCapture {
    fn output_name(&self) -> &str;
    /// The capture made its own virtual output.
    fn is_virtual(&self) -> bool;
}

impl DeckCapture for KwinCapture {
    fn output_name(&self) -> &str {
        &self.output_name
    }
    fn is_virtual(&self) -> bool {
        self.virtual_output
    }
}

/// What became of the Deck's capture.
#[derive(Debug, PartialEq, Eq)]
pub enum Change<C> {
    /// Show this one; dropping the old one closes it (and a virtual output with it).
    Replace(C),
    /// No capture any more.
    Drop,
}

/// Carries out `action`. The new capture is open before the caller drops the old one, so a failure leaves streaming
/// as it was. `main_output` gives KWin's main output now; the virtual output is made main only when KWin did not.
pub fn carry_out<C: DeckCapture>(
    action: &Action,
    current: Option<&C>,
    pinned: Option<&str>,
    virtual_size: (u32, u32),
    open: impl FnOnce(&CaptureTarget) -> Result<C>,
    main_output: impl FnOnce() -> Option<String>,
    set_primary: impl FnOnce(&str) -> Result<()>,
) -> Result<Option<Change<C>>> {
    match action {
        Action::Stay => Ok(None),
        Action::DropVirtual => Ok(Some(Change::Drop)),
        Action::ReopenMonitor | Action::BackToMonitor => {
            // Our virtual output may still be KWin's main one until it closes: never pick it.
            let leaving = current.filter(|c| c.is_virtual()).map(|c| c.output_name().to_owned());
            let target = CaptureTarget::Monitor { name: pinned.map(str::to_owned), except: leaving };
            Ok(Some(Change::Replace(open(&target).context("the monitor capture did not open")?)))
        }
        Action::ToPreferred(preferred) => {
            // By its name: KWin's main output, or a virtual output of ours still listed, is never taken instead.
            let leaving = current.filter(|c| c.is_virtual()).map(|c| c.output_name().to_owned());
            let target = CaptureTarget::Monitor { name: Some(preferred.clone()), except: leaving };
            let capture = open(&target).with_context(|| format!("{preferred} did not open"))?;
            if capture.output_name() != preferred {
                // Dropped here, so the old capture stays.
                bail!("KWin opened {} instead of {preferred}", capture.output_name());
            }
            Ok(Some(Change::Replace(capture)))
        }
        Action::GoVirtual => {
            let (width, height) = virtual_size;
            let target = CaptureTarget::Virtual { name: VIRTUAL_OUTPUT.into(), width, height };
            let capture = open(&target).context("KWin did not make the virtual display")?;
            let name = capture.output_name();
            match main_output() {
                Some(main) if main == name => log::info!("{name} is the main display"),
                main => match set_primary(name) {
                    Ok(()) => log::info!("Making {name} the main display (it was {main:?})"),
                    Err(e) => log::warn!("Could not make {name} the main display: {e:#}"),
                },
            }
            Ok(Some(Change::Replace(capture)))
        }
    }
}

/// How the Deck's KWin capture starts.
#[derive(Debug, PartialEq, Eq)]
pub enum Start<C> {
    Capture(C),
    /// KWin answers but has no monitor: no capture yet. The main loop tries the monitor every `REOPEN_EVERY`, and
    /// makes the virtual output only once something streams.
    NoMonitor,
}

/// At start: the monitor, as always. When that fails because KWin lists no monitor (all switched off), the host
/// still captures through KWin, just not yet; only a KWin that does not answer is an error (the caller may then try
/// the portal).
pub fn open_at_start<C: DeckCapture>(
    pinned: Option<&str>,
    open: impl FnOnce(&CaptureTarget) -> Result<C>,
    outputs: impl FnOnce() -> Option<Vec<String>>,
) -> Result<Start<C>> {
    match open(&CaptureTarget::Monitor { name: pinned.map(str::to_owned), except: None }) {
        Ok(capture) => Ok(Start::Capture(capture)),
        Err(e) if outputs().is_some_and(|names| !monitor_listed(&names, "")) => {
            log::info!("No monitor to capture yet ({e:#}); trying again every {} s", REOPEN_EVERY.as_secs());
            Ok(Start::NoMonitor)
        }
        Err(e) => Err(e),
    }
}

/// Whether `names` holds a monitor: any output but `virtual_name` and virtual outputs of ours.
pub fn monitor_listed(names: &[String], virtual_name: &str) -> bool {
    names.iter().any(|n| !is_ours(n) && n != virtual_name)
}

/// For `streamdeck-ctl.sh`: whether the fallback can act in this run and whether it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// This run does not capture through KWin itself (portal, PipeWire node, test pattern).
    Unavailable,
    /// A monitor is shown.
    Ready,
    /// The virtual output is shown.
    Active,
}

/// An output list and when it was taken.
pub type Listed = (Instant, OutputList);

/// Lists KWin's outputs once a second on a thread of its own, sooner when asked (`refresh`).
pub struct OutputWatch {
    latest: Arc<Mutex<Option<Listed>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl OutputWatch {
    /// `list` gives KWin's outputs, or `None` when KWin does not answer (the list is then unknown).
    pub fn start(list: impl Fn() -> Option<OutputList> + Send + 'static) -> Result<Self> {
        let latest = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (latest_bg, stop_bg) = (Arc::clone(&latest), Arc::clone(&stop));
        let thread = std::thread::Builder::new()
            .name("ds-outputs".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    // Stamped before asking, so a list never looks newer than it is.
                    let at = Instant::now();
                    // A failed list keeps the last good one, whose age then tells how much it is worth.
                    if let Some(listed) = list() {
                        *latest_bg.lock().unwrap_or_else(|p| p.into_inner()) = Some((at, listed));
                    }
                    std::thread::park_timeout(WATCH_EVERY);
                    if let Some(rest) = WATCH_MIN_GAP.checked_sub(at.elapsed()) {
                        std::thread::sleep(rest);
                    }
                }
            })
            .context("could not start the output watch")?;
        Ok(Self { latest, stop, thread: Some(thread) })
    }

    /// The latest list and when it was taken.
    pub fn latest(&self) -> Option<Listed> {
        self.latest.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Lists again now rather than within the second.
    pub fn refresh(&self) {
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }
}

impl Drop for OutputWatch {
    /// Waits a moment for the thread; one stuck in a KWin that does not answer is left behind rather than holding up
    /// the host's shutdown.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let start = Instant::now();
            while !thread.is_finished() && start.elapsed() < WATCH_STOP_WAIT {
                std::thread::sleep(Duration::from_millis(10));
            }
            if !thread.is_finished() {
                log::warn!("The output watch is still waiting for KWin; leaving it behind");
            } else if thread.join().is_err() {
                log::error!("Output watch thread panicked");
            }
        }
    }
}

/// Remember KWin's physical primary while it is still visible, before opening the virtual stream.
/// Keep this state across virtual retries and failed restores.
#[derive(Default)]
pub struct PrimaryState {
    saved: Option<String>,
    active: Option<Arc<AtomicBool>>,
    serial: Arc<Mutex<()>>,
}

pub struct PrimarySwitch {
    output: String,
    closed: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    serial: Arc<Mutex<()>>,
}

impl PrimaryState {
    pub fn remember_physical(&mut self, main: Option<&str>) {
        if self.active.is_none()
            && let Some(name) = main.filter(|n| !n.is_empty() && !is_ours(n) && *n != VIRTUAL_OUTPUT)
        {
            self.saved = Some(name.to_owned());
        }
    }

    /// Hand the returned job to the background worker after opening a virtual capture.
    pub fn begin(&mut self, capture: &KwinCapture) -> Option<PrimarySwitch> {
        capture.virtual_output.then(|| self.job(&capture.output_name, capture.close_token()))
    }

    fn job(&mut self, output: &str, closed: Arc<AtomicBool>) -> PrimarySwitch {
        let cancelled = Arc::new(AtomicBool::new(false));
        if let Some(old) = self.active.replace(cancelled.clone()) {
            old.store(true, Ordering::Release);
        }
        PrimarySwitch { output: output.to_owned(), closed, cancelled, serial: self.serial.clone() }
    }

    /// Run off the main loop. A switch already in progress must finish before restoration.
    pub fn restore(&mut self, set_primary: impl FnOnce(&str) -> Result<()>) -> Result<()> {
        if let Some(active) = &self.active {
            active.store(true, Ordering::Release);
            let _guard = self.serial.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(name) = self.saved.as_deref() {
                set_primary(name)?;
                self.saved = None;
            }
            self.active = None;
        }
        Ok(())
    }
}

impl PrimarySwitch {
    /// Check lifetime after any slow monitor query, immediately before invoking kscreen-doctor.
    pub fn run(self, set_primary: impl FnOnce(&str) -> Result<()>) -> Result<()> {
        let _guard = self.serial.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::Acquire) || self.cancelled.load(Ordering::Acquire) {
            return Ok(());
        }
        set_primary(&self.output)
    }
}

/// Makes `output` KDE's main display: `kscreen-doctor output.<name>.priority.1`, given five seconds.
pub fn kscreen_make_primary(output: &str) -> Result<()> {
    let mut child = Command::new("kscreen-doctor")
        .arg(format!("output.{output}.priority.1"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run kscreen-doctor")?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().context("waiting for kscreen-doctor")? {
            if status.success() {
                return Ok(());
            }
            let mut said = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                // It has exited: the pipe ends, so this read does not wait.
                let _ = stderr.read_to_string(&mut said);
            }
            bail!("kscreen-doctor {status}: {}", said.trim());
        }
        if start.elapsed() >= KSCREEN_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("kscreen-doctor did not finish in {} s", KSCREEN_TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIRT: &str = "Virtual-StreamDeck";

    #[test]
    fn primary_restoration_retries_and_consumes_saved_name_once() {
        let mut state = PrimaryState::default();
        state.remember_physical(Some("DP-2"));
        state.remember_physical(None);
        let job = state.job(VIRT, Arc::new(AtomicBool::new(false)));
        state.remember_physical(Some(VIRT));
        let mut calls = Vec::new();
        job.run(|name| { calls.push(name.to_owned()); Ok(()) }).unwrap();
        assert!(state.restore(|_| anyhow::bail!("monitor still waking")).is_err());
        state.restore(|name| { calls.push(name.to_owned()); Ok(()) }).unwrap();
        state.restore(never_primary).unwrap();
        assert_eq!(calls, [VIRT, "DP-2"]);
    }

    #[test]
    fn delayed_primary_worker_skips_closed_or_replaced_capture() {
        let mut state = PrimaryState::default();
        let closed = Arc::new(AtomicBool::new(false));
        let job = state.job(VIRT, closed.clone());
        closed.store(true, Ordering::Release);
        job.run(never_primary).unwrap();
        let stale = state.job(VIRT, Arc::new(AtomicBool::new(false)));
        let latest = state.job(VIRT, Arc::new(AtomicBool::new(false)));
        stale.run(never_primary).unwrap();
        state.restore(never_primary).unwrap();
        latest.run(never_primary).unwrap();
    }

    /// Drives a `Fallback` the way the main loop does, with a clock of its own.
    struct Sim {
        fallback: Fallback,
        t0: Instant,
        now: Duration,
        outputs: Option<Vec<String>>,
        /// When the list was taken, relative to `t0`.
        listed_at: Duration,
        fallback_on: bool,
        streaming: bool,
        pinned: Option<&'static str>,
    }

    impl Sim {
        fn new(outputs: &[&str]) -> Self {
            Sim {
                fallback: Fallback::default(),
                t0: Instant::now(),
                now: Duration::ZERO,
                outputs: Some(outputs.iter().map(|s| s.to_string()).collect()),
                listed_at: Duration::ZERO,
                fallback_on: true,
                streaming: true,
                pinned: None,
            }
        }
        /// Moves the clock on; the watch lists the outputs at that moment, in KWin's order (main first).
        fn at(&mut self, ms: u64, outputs: &[&str]) -> &mut Self {
            self.now = Duration::from_millis(ms);
            self.listed_at = self.now;
            self.outputs = Some(outputs.iter().map(|s| s.to_string()).collect());
            self
        }
        fn step(&mut self, showing: Showing) -> Action {
            let now = self.t0 + self.now;
            let listed = self.t0 + self.listed_at;
            let view = View {
                outputs: self.outputs.as_deref().map(|o| (listed, o)),
                order: self.outputs.as_deref().unwrap_or_default(),
                pinned: self.pinned,
                showing,
                fallback_on: self.fallback_on,
                streaming: self.streaming,
            };
            self.fallback.step(now, &view)
        }
        fn done(&mut self, action: Action, ok: bool) {
            self.fallback.done(&action, ok, self.t0 + self.now);
        }
    }

    fn monitor(name: &str, closed: bool) -> Showing<'_> {
        Showing::Monitor { name, closed }
    }
    fn virt(closed: bool) -> Showing<'static> {
        Showing::Virtual { name: VIRT, closed }
    }

    #[test]
    fn a_monitor_that_stays_on_is_left_alone() {
        let mut sim = Sim::new(&["DP-2", "HDMI-A-1"]);
        for ms in [0, 500, 5000, 60_000] {
            assert_eq!(sim.at(ms, &["DP-2", "HDMI-A-1"]).step(monitor("DP-2", false)), Action::Stay);
        }
    }

    #[test]
    fn the_monitor_switched_off_brings_the_virtual_display() {
        let mut sim = Sim::new(&["DP-2"]);
        assert_eq!(sim.at(0, &["DP-2"]).step(monitor("DP-2", false)), Action::Stay);
        // The stream closes; the list from before the close does not tell yet whether the monitor is gone.
        sim.now = Duration::from_millis(1000);
        assert_eq!(sim.step(monitor("DP-2", true)), Action::Stay);
        assert_eq!(sim.at(1100, &[]).step(monitor("DP-2", true)), Action::GoVirtual);
        sim.done(Action::GoVirtual, true);
        // Showing the virtual output, which is now listed: it is no monitor, so the Deck stays on it.
        assert_eq!(sim.at(1200, &[VIRT]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(9000, &[VIRT]).step(virt(false)), Action::Stay);
    }

    #[test]
    fn a_monitor_removed_while_its_stream_still_runs_counts_as_off() {
        let mut sim = Sim::new(&["DP-2"]);
        assert_eq!(sim.at(1000, &[]).step(monitor("DP-2", false)), Action::GoVirtual);
    }

    #[test]
    fn standby_reopens_the_same_monitor_and_never_goes_virtual() {
        let mut sim = Sim::new(&["DP-2"]);
        // Closed, still listed, with a list taken after the close: standby.
        sim.now = Duration::from_millis(1000);
        assert_eq!(sim.step(monitor("DP-2", true)), Action::Stay, "waits for a list from after the close");
        assert_eq!(sim.at(1050, &["DP-2"]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, false);
        // A failed reopen is tried again every 2 s, as before.
        assert_eq!(sim.at(2000, &["DP-2"]).step(monitor("DP-2", true)), Action::Stay);
        assert_eq!(sim.at(3050, &["DP-2"]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        // Without any list (KWin does not answer it), a closed stream is reopened as before, never made virtual.
        let mut sim = Sim { outputs: None, ..Sim::new(&[]) };
        assert_eq!(sim.step(monitor("DP-2", true)), Action::ReopenMonitor);
        let mut sim = Sim { outputs: None, ..Sim::new(&[]) };
        assert_eq!(sim.step(Showing::Nothing), Action::ReopenMonitor);
    }

    #[test]
    fn a_stale_list_is_used_once_the_wait_is_over() {
        let mut sim = Sim::new(&["DP-2"]);
        sim.now = Duration::from_millis(100);
        assert_eq!(sim.step(monitor("DP-2", true)), Action::Stay);
        sim.now = Duration::from_millis(1700);
        assert_eq!(sim.step(monitor("DP-2", true)), Action::ReopenMonitor);
    }

    #[test]
    fn another_monitor_left_is_shown_instead() {
        let mut sim = Sim::new(&["DP-2", "HDMI-A-1"]);
        assert_eq!(sim.at(1000, &["HDMI-A-1"]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        // Even before the stream closes.
        let mut sim = Sim::new(&["DP-2", "HDMI-A-1"]);
        assert_eq!(sim.at(1000, &["HDMI-A-1"]).step(monitor("DP-2", false)), Action::ReopenMonitor);
    }

    #[test]
    fn any_monitor_left_keeps_the_virtual_display_away_also_when_another_is_pinned() {
        // With `--monitor DP-2` pinned (the capture shows it whenever it is listed), any monitor still counts.
        let mut sim = Sim::new(&["DP-2", "HDMI-A-1"]);
        // The pinned DP-2 is gone, HDMI-A-1 is on: the Deck gets HDMI-A-1 (the main one), never a virtual output.
        assert_eq!(sim.at(1000, &["HDMI-A-1"]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, true);
        assert_eq!(sim.at(5000, &["HDMI-A-1"]).step(monitor("HDMI-A-1", false)), Action::Stay);
        // Only with every monitor gone.
        assert_eq!(sim.at(6000, &[]).step(monitor("HDMI-A-1", true)), Action::GoVirtual);
        sim.done(Action::GoVirtual, true);
        // Any monitor back for 2 s brings the Deck back, pinned or not (the pinned one is shown if listed).
        assert_eq!(sim.at(20_000, &[VIRT, "HDMI-A-1"]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(22_000, &[VIRT, "HDMI-A-1"]).step(virt(false)), Action::BackToMonitor);
    }

    #[test]
    fn reconnect_cancels_idle_drop() {
        let mut sim = Sim::new(&[VIRT]);
        sim.streaming = false;
        assert_eq!(sim.step(virt(false)), Action::Stay);
        sim.streaming = true;
        assert_eq!(sim.at(20_000, &[VIRT]).step(virt(false)), Action::Stay);
        sim.streaming = false;
        assert_eq!(sim.at(31_000, &[VIRT]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(61_000, &[VIRT]).step(virt(false)), Action::DropVirtual);
    }

    #[test]
    fn remaining_browser_keeps_virtual_alive() {
        let mut sim = Sim::new(&[VIRT]);
        for (ms, native, browser) in [(0, true, true), (1, false, true), (60_000, false, true)] {
            sim.streaming = native || browser;
            assert_eq!(sim.at(ms, &[VIRT]).step(virt(false)), Action::Stay);
        }
    }

    #[test]
    fn only_rollback_new_unshared_outputs() {
        assert!(rollback_virtual(true, false));
        assert!(!rollback_virtual(true, true));
        assert!(!rollback_virtual(false, false));
        assert!(!rollback_virtual(false, true));
    }

    #[test]
    fn nobody_streaming_means_no_virtual_display() {
        let mut sim = Sim::new(&["DP-2"]);
        sim.streaming = false;
        assert_eq!(sim.at(1000, &[]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, false);
        assert_eq!(sim.at(3000, &[]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, false);
        // The Deck connects, right after a failed reopen: it is made at once, before the Deck's encoder starts.
        sim.streaming = true;
        assert_eq!(sim.at(3500, &[]).step(monitor("DP-2", true)), Action::GoVirtual);
        sim.done(Action::GoVirtual, true);
        sim.streaming = false;
        assert_eq!(sim.at(9000, &[VIRT]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(38_999, &[VIRT]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(39_000, &[VIRT]).step(virt(false)), Action::DropVirtual);
        // Closed by KWin with nobody watching: let go, not made again.
        let mut sim = Sim::new(&[VIRT]);
        sim.streaming = false;
        assert_eq!(sim.at(30_000, &[]).step(virt(true)), Action::DropVirtual);
    }

    #[test]
    fn a_virtual_display_kwin_closes_right_away_is_made_again_only_slowly() {
        let mut sim = Sim::new(&[]);
        assert_eq!(sim.at(0, &[]).step(Showing::Nothing), Action::GoVirtual);
        sim.done(Action::GoVirtual, true);
        assert_eq!(sim.at(500, &[VIRT]).step(virt(false)), Action::Stay);
        // Closed 3 s after it was made: the next one waits 10 s, as after a failure.
        assert_eq!(sim.at(3000, &[]).step(virt(true)), Action::Stay);
        assert_eq!(sim.at(8000, &[]).step(virt(true)), Action::Stay);
        assert_eq!(sim.at(13_000, &[]).step(virt(true)), Action::GoVirtual);
        sim.done(Action::GoVirtual, true);
        // One that lived longer than that is made again at once.
        assert_eq!(sim.at(13_100, &[VIRT]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(40_000, &[]).step(virt(true)), Action::GoVirtual);
    }

    #[test]
    fn an_old_or_missing_list_never_brings_the_virtual_display() {
        let mut sim = Sim::new(&[]);
        // The last list, with no monitor in it, is from before the close: wait for a newer one.
        sim.now = Duration::from_secs(6);
        assert_eq!(sim.step(monitor("DP-2", true)), Action::Stay);
        // None comes (KWin stopped answering): the 7.6 s old list tells nothing, so the monitor is tried as before.
        sim.now = Duration::from_millis(7600);
        assert_eq!(sim.step(monitor("DP-2", true)), Action::ReopenMonitor);
        // A closed virtual output with no list: the monitor is tried, no new virtual output is made.
        let mut sim = Sim { outputs: None, ..Sim::new(&[]) };
        assert_eq!(sim.step(virt(true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, false);
        sim.now = Duration::from_secs(1);
        assert_eq!(sim.step(virt(true)), Action::Stay);
    }

    #[test]
    fn our_closing_virtual_output_is_never_taken_for_a_monitor() {
        assert!(is_ours("Virtual-StreamDeck"));
        assert!(!is_ours("Virtual-StreamDeckTest") && !is_ours("DP-2") && !is_ours("Virtual-1") && !is_ours(""));
        // The Deck went back to DP-2, which is then switched off while the old virtual output is still listed.
        let mut sim = Sim::new(&["DP-2", VIRT]);
        assert_eq!(sim.at(1000, &[VIRT]).step(monitor("DP-2", false)), Action::GoVirtual);
    }

    /// Over many made-up situations: never a virtual output while a monitor is listed, and never without a list.
    #[test]
    fn never_virtual_while_a_monitor_is_listed() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let names = ["DP-2", "HDMI-A-1", VIRT, "Virtual-StreamDeck"];
        let t0 = Instant::now();
        let mut went_virtual = 0;
        let mut moved = 0;
        for _ in 0..200 {
            let mut fallback = Fallback::default();
            let mut ms = 0;
            let mut last_move: Option<u64> = None;
            // The monitor the Deck should show instead of the shown one, and since when (ms), worked out here.
            let mut preferred_since: Option<(String, u64)> = None;
            for _ in 0..100 {
                ms += next(3000);
                let now = t0 + Duration::from_millis(ms);
                let listed: Vec<String> =
                    names.iter().filter(|_| next(3) == 0).map(|n| n.to_string()).collect();
                let listed_at = t0 + Duration::from_millis(ms.saturating_sub(next(7000)));
                let has_list = next(5) != 0;
                let showing = match next(3) {
                    0 => Showing::Monitor { name: names[next(2) as usize], closed: next(2) == 0 },
                    1 => Showing::Virtual { name: VIRT, closed: next(2) == 0 },
                    _ => Showing::Nothing,
                };
                let mut order = listed.clone();
                let turn = next(order.len().max(1) as u64) as usize;
                order.rotate_left(turn);
                let view = View {
                    outputs: has_list.then_some((listed_at, listed.as_slice())),
                    order: &order,
                    pinned: [None, Some("DP-2"), Some("HDMI-A-1")][next(3) as usize],
                    showing,
                    fallback_on: next(4) != 0,
                    streaming: next(4) != 0,
                };
                // The pinned monitor if listed, else the first listed in KWin's order, from a list under 5 s old,
                // while another monitor is shown and open.
                let fresh = has_list && now.duration_since(listed_at) < Duration::from_secs(5);
                let monitors: Vec<&str> = listed.iter().map(String::as_str).filter(|n| !is_ours(n)).collect();
                let preferred = view
                    .pinned
                    .filter(|p| monitors.contains(p))
                    .or_else(|| order.iter().map(String::as_str).find(|n| monitors.contains(n)));
                let other = match view.showing {
                    Showing::Monitor { name, closed: false } if fresh => preferred.filter(|&p| p != name),
                    _ => None,
                };
                preferred_since = match (other, preferred_since.take()) {
                    (Some(p), Some((q, since))) if p == q => Some((q, since)),
                    (Some(p), _) => Some((p.to_owned(), ms)),
                    (None, _) => None,
                };
                let action = fallback.step(now, &view);
                if let Action::ToPreferred(target) = &action {
                    moved += 1;
                    // Only away from a monitor that is shown and still listed, and at most once per gap.
                    let Showing::Monitor { name, closed: false } = view.showing else { panic!("{view:?}") };
                    assert!(listed.iter().any(|n| n == name), "{view:?}");
                    let gap = MONITOR_SWITCH_GAP.as_millis() as u64;
                    let since = last_move.map(|t| ms - t);
                    assert!(since.is_none_or(|since| since >= gap), "moved again after {since:?} ms");
                    last_move = Some(ms);
                    // To the preferred monitor, which is another one, listed, and has been preferred for 2 s.
                    let tracked = preferred_since.take();
                    let (p, since) = tracked.unwrap_or_else(|| panic!("{target} not preferred: {view:?}"));
                    assert_eq!(target, &p, "{view:?}");
                    assert!(target != name && listed.contains(target), "{view:?}");
                    assert!(ms - since >= BACK_AFTER.as_millis() as u64, "preferred for {} ms: {view:?}", ms - since);
                }
                if action == Action::GoVirtual {
                    went_virtual += 1;
                    assert!(has_list, "virtual without a list: {view:?}");
                    assert!(listed.iter().all(|n| is_ours(n)), "virtual with a monitor listed: {view:?}");
                    assert!(view.fallback_on && view.streaming, "{view:?}");
                }
                fallback.done(&action, next(2) == 0, now);
            }
        }
        assert!(went_virtual > 0, "the made-up situations never called for a virtual output");
        assert!(moved > 0, "the made-up situations never called for a move to the preferred monitor");
    }

    /// Seen live: on waking, DP-2 (the main monitor) came back a moment after HDMI-A-1, and the Deck stayed on
    /// HDMI-A-1.
    #[test]
    fn after_a_wake_the_deck_goes_back_to_the_main_monitor() {
        let mut sim = Sim::new(&["DP-2", "HDMI-A-1"]);
        assert_eq!(sim.at(0, &["DP-2", "HDMI-A-1"]).step(monitor("DP-2", false)), Action::Stay);
        // DP-2 drops while relinking: HDMI-A-1 is all there is.
        assert_eq!(sim.at(34_000, &["HDMI-A-1"]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, true);
        assert_eq!(sim.at(34_100, &["HDMI-A-1"]).step(monitor("HDMI-A-1", false)), Action::Stay);
        // DP-2 is back as the main monitor: after 2 s the Deck shows it again.
        assert_eq!(sim.at(36_000, &["DP-2", "HDMI-A-1"]).step(monitor("HDMI-A-1", false)), Action::Stay);
        assert_eq!(sim.at(37_999, &["DP-2", "HDMI-A-1"]).step(monitor("HDMI-A-1", false)), Action::Stay);
        let to_dp2 = Action::ToPreferred("DP-2".into());
        assert_eq!(sim.at(38_000, &["DP-2", "HDMI-A-1"]).step(monitor("HDMI-A-1", false)), to_dp2);
        sim.done(Action::ToPreferred("DP-2".into()), true);
        assert_eq!(sim.at(39_000, &["DP-2", "HDMI-A-1"]).step(monitor("DP-2", false)), Action::Stay);
        assert_eq!(sim.at(90_000, &["DP-2", "HDMI-A-1"]).step(monitor("DP-2", false)), Action::Stay);
    }

    #[test]
    fn a_flickering_main_monitor_does_not_drag_the_deck_along() {
        let mut sim = Sim::new(&["HDMI-A-1"]);
        let on_hdmi = monitor("HDMI-A-1", false);
        // Back for less than 2 s each time: the Deck stays.
        for (ms, back) in [(1000, true), (2500, true), (2900, false), (3500, true), (5400, false), (6000, true)] {
            let outputs: &[&str] = if back { &["DP-2", "HDMI-A-1"] } else { &["HDMI-A-1"] };
            assert_eq!(sim.at(ms, outputs).step(on_hdmi), Action::Stay, "at {ms} ms");
        }
        assert_eq!(sim.at(8000, &["DP-2", "HDMI-A-1"]).step(on_hdmi), Action::ToPreferred("DP-2".into()));
        sim.done(Action::ToPreferred("DP-2".into()), true);
        // DP-2 goes again: the Deck follows to what is left, but the next move back waits for the 5 s gap.
        assert_eq!(sim.at(10_000, &["HDMI-A-1"]).step(monitor("DP-2", false)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, true);
        assert_eq!(sim.at(10_500, &["DP-2", "HDMI-A-1"]).step(on_hdmi), Action::Stay);
        assert_eq!(sim.at(12_500, &["DP-2", "HDMI-A-1"]).step(on_hdmi), Action::Stay, "2 s back, but within 5 s");
        assert_eq!(sim.at(13_000, &["DP-2", "HDMI-A-1"]).step(on_hdmi), Action::ToPreferred("DP-2".into()));
    }

    #[test]
    fn a_pinned_monitor_is_the_one_to_go_back_to() {
        // `--monitor HDMI-A-1`: shown while listed, even with DP-2 the main one.
        let mut sim = Sim::new(&["DP-2", "HDMI-A-1"]);
        sim.pinned = Some("HDMI-A-1");
        assert_eq!(sim.at(0, &["DP-2", "HDMI-A-1"]).step(monitor("HDMI-A-1", false)), Action::Stay);
        assert_eq!(sim.at(9000, &["DP-2", "HDMI-A-1"]).step(monitor("HDMI-A-1", false)), Action::Stay);
        // HDMI-A-1 drops: the Deck takes DP-2, and goes back to HDMI-A-1 2 s after it is listed again.
        assert_eq!(sim.at(10_000, &["DP-2"]).step(monitor("HDMI-A-1", true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, true);
        assert_eq!(sim.at(11_000, &["DP-2", "HDMI-A-1"]).step(monitor("DP-2", false)), Action::Stay);
        let to_hdmi = Action::ToPreferred("HDMI-A-1".into());
        assert_eq!(sim.at(13_000, &["DP-2", "HDMI-A-1"]).step(monitor("DP-2", false)), to_hdmi);
        // A pinned monitor that is not listed leaves the Deck on the main one.
        let mut sim = Sim::new(&["DP-2"]);
        sim.pinned = Some("HDMI-A-1");
        assert_eq!(sim.at(0, &["DP-2"]).step(monitor("DP-2", false)), Action::Stay);
        assert_eq!(sim.at(9000, &["DP-2"]).step(monitor("DP-2", false)), Action::Stay);
    }

    /// The main monitor is listed but will not open (still link-training): the tries thin out, and start over
    /// once the output list changes.
    #[test]
    fn a_preferred_monitor_that_will_not_open_is_tried_less_and_less() {
        let mut sim = Sim::new(&["DP-2", "HDMI-A-1"]);
        let on_hdmi = monitor("HDMI-A-1", false);
        let to_dp2 = Action::ToPreferred("DP-2".into());
        let both: &[&str] = &["DP-2", "HDMI-A-1"];
        assert_eq!(sim.at(0, both).step(on_hdmi), Action::Stay);
        let mut at = 2000;
        assert_eq!(sim.at(at, both).step(on_hdmi), to_dp2);
        sim.done(to_dp2.clone(), false);
        for wait in [5000, 10_000, 30_000, 60_000, 60_000] {
            // Stepped every 100 ms in the host; here once in a while, so that the 2 s it is preferred is over.
            assert_eq!(sim.at(at + 100, both).step(on_hdmi), Action::Stay);
            assert_eq!(sim.at(at + wait - 1, both).step(on_hdmi), Action::Stay, "{wait} ms after {at}");
            assert_eq!(sim.at(at + wait, both).step(on_hdmi), to_dp2, "{wait} ms after {at}");
            sim.done(to_dp2.clone(), false);
            at += wait;
        }
        // DP-2 drops and comes back: another list, so the count starts over: 5 s after the last try (and once
        // preferred for 2 s), then 5 s, then 10 s.
        assert_eq!(sim.at(at + 1000, &["HDMI-A-1"]).step(on_hdmi), Action::Stay);
        assert_eq!(sim.at(at + 3000, both).step(on_hdmi), Action::Stay);
        assert_eq!(sim.at(at + 5000, both).step(on_hdmi), to_dp2);
        sim.done(to_dp2.clone(), false);
        assert_eq!(sim.at(at + 5100, both).step(on_hdmi), Action::Stay);
        assert_eq!(sim.at(at + 9999, both).step(on_hdmi), Action::Stay);
        assert_eq!(sim.at(at + 10_000, both).step(on_hdmi), to_dp2);
        sim.done(to_dp2.clone(), false);
        assert_eq!(sim.at(at + 10_100, both).step(on_hdmi), Action::Stay);
        assert_eq!(sim.at(at + 19_999, both).step(on_hdmi), Action::Stay);
        assert_eq!(sim.at(at + 20_000, both).step(on_hdmi), to_dp2);
        // A move that worked: the next one only waits the usual 5 s.
        sim.done(to_dp2, true);
        let on_dp2 = monitor("DP-2", false);
        let to_hdmi = Action::ToPreferred("HDMI-A-1".into());
        assert_eq!(sim.at(at + 21_000, &["HDMI-A-1", "DP-2"]).step(on_dp2), Action::Stay);
        assert_eq!(sim.at(at + 24_999, &["HDMI-A-1", "DP-2"]).step(on_dp2), Action::Stay);
        assert_eq!(sim.at(at + 25_000, &["HDMI-A-1", "DP-2"]).step(on_dp2), to_hdmi);
    }

    #[test]
    fn a_monitor_back_for_two_seconds_takes_over_again() {
        let mut sim = Sim::new(&[VIRT]);
        assert_eq!(sim.at(10_000, &[VIRT, "DP-2"]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(11_000, &[VIRT, "DP-2"]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(11_999, &[VIRT, "DP-2"]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(12_000, &[VIRT, "DP-2"]).step(virt(false)), Action::BackToMonitor);
        sim.done(Action::BackToMonitor, true);
        // The Deck shows DP-2 again, and the virtual output is still listed for a moment: nothing more to do.
        assert_eq!(sim.at(12_100, &[VIRT, "DP-2"]).step(monitor("DP-2", false)), Action::Stay);
        assert_eq!(sim.at(13_000, &["DP-2"]).step(monitor("DP-2", false)), Action::Stay);
    }

    #[test]
    fn a_flickering_monitor_does_not_take_the_deck_back() {
        let mut sim = Sim::new(&[VIRT]);
        for (ms, listed) in [(1000, true), (2500, true), (2900, false), (3500, true), (5000, true), (5400, false)] {
            let outputs: &[&str] = if listed { &[VIRT, "DP-2"] } else { &[VIRT] };
            assert_eq!(sim.at(ms, outputs).step(virt(false)), Action::Stay, "at {ms} ms");
        }
        // Back for good: 2 s after it came back the last time.
        assert_eq!(sim.at(6000, &[VIRT, "DP-2"]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(8000, &[VIRT, "DP-2"]).step(virt(false)), Action::BackToMonitor);
    }

    #[test]
    fn a_failed_return_waits_for_another_two_seconds() {
        let mut sim = Sim::new(&[VIRT, "DP-2"]);
        assert_eq!(sim.at(0, &[VIRT, "DP-2"]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(2000, &[VIRT, "DP-2"]).step(virt(false)), Action::BackToMonitor);
        sim.done(Action::BackToMonitor, false);
        assert_eq!(sim.at(3000, &[VIRT, "DP-2"]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(4999, &[VIRT, "DP-2"]).step(virt(false)), Action::Stay);
        assert_eq!(sim.at(5000, &[VIRT, "DP-2"]).step(virt(false)), Action::BackToMonitor);
    }

    #[test]
    fn with_the_fallback_off_the_host_never_goes_virtual() {
        let mut sim = Sim::new(&["DP-2"]);
        sim.fallback_on = false;
        assert_eq!(sim.at(1000, &[]).step(monitor("DP-2", false)), Action::Stay);
        assert_eq!(sim.at(1100, &[]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, false);
        assert_eq!(sim.at(3100, &[]).step(monitor("DP-2", true)), Action::ReopenMonitor);
    }

    #[test]
    fn turned_off_while_in_use_it_goes_back_or_lets_go() {
        // A monitor is there: back to it at once, no 2 s wait.
        let mut sim = Sim::new(&[VIRT, "DP-2"]);
        sim.fallback_on = false;
        assert_eq!(sim.at(0, &[VIRT, "DP-2"]).step(virt(false)), Action::BackToMonitor);
        // None is: the virtual output goes, and the host then tries the monitor as it always did.
        let mut sim = Sim::new(&[VIRT]);
        sim.fallback_on = false;
        assert_eq!(sim.at(0, &[VIRT]).step(virt(false)), Action::DropVirtual);
        sim.done(Action::DropVirtual, true);
        assert_eq!(sim.at(100, &[VIRT]).step(Showing::Nothing), Action::ReopenMonitor);
    }

    #[test]
    fn turned_on_with_a_monitor_changes_nothing() {
        let mut sim = Sim::new(&["DP-2"]);
        sim.fallback_on = false;
        assert_eq!(sim.at(0, &["DP-2"]).step(monitor("DP-2", false)), Action::Stay);
        sim.fallback_on = true;
        assert_eq!(sim.at(100, &["DP-2"]).step(monitor("DP-2", false)), Action::Stay);
    }

    #[test]
    fn a_virtual_display_kwin_cannot_make_is_tried_again_later() {
        let mut sim = Sim::new(&["DP-2"]);
        assert_eq!(sim.at(1000, &[]).step(monitor("DP-2", true)), Action::GoVirtual);
        sim.done(Action::GoVirtual, false);
        // Meanwhile the monitor is tried every 2 s, as before; the virtual output again after 10 s.
        assert_eq!(sim.at(2000, &[]).step(monitor("DP-2", true)), Action::Stay);
        assert_eq!(sim.at(3000, &[]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, false);
        assert_eq!(sim.at(5000, &[]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, false);
        assert_eq!(sim.at(10_999, &[]).step(monitor("DP-2", true)), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, false);
        assert_eq!(sim.at(13_000, &[]).step(monitor("DP-2", true)), Action::GoVirtual);
        // A virtual output KWin closed is made again, rate-limited the same way.
        let mut sim = Sim::new(&[]);
        assert_eq!(sim.at(0, &[]).step(virt(true)), Action::GoVirtual);
        sim.done(Action::GoVirtual, false);
        assert_eq!(sim.at(5000, &[]).step(virt(true)), Action::Stay);
        assert_eq!(sim.at(10_000, &[]).step(virt(true)), Action::GoVirtual);
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Fake {
        name: String,
        virt: bool,
    }

    impl DeckCapture for Fake {
        fn output_name(&self) -> &str {
            &self.name
        }
        fn is_virtual(&self) -> bool {
            self.virt
        }
    }

    fn opens(asked: &mut Vec<CaptureTarget>) -> impl FnMut(&CaptureTarget) -> Result<Fake> + '_ {
        |t: &CaptureTarget| {
            asked.push(t.clone());
            Ok(match t {
                CaptureTarget::Virtual { .. } => Fake { name: VIRT.into(), virt: true },
                CaptureTarget::Monitor { name, .. } => {
                    Fake { name: name.clone().unwrap_or("DP-2".into()), virt: false }
                }
                CaptureTarget::Window { title, .. } => Fake { name: title.clone(), virt: false },
            })
        }
    }

    fn never_main() -> Option<String> {
        panic!("nobody asked for the main output")
    }
    fn never_primary(_: &str) -> Result<()> {
        panic!("nothing to make main")
    }

    #[test]
    fn going_virtual_makes_it_main_only_when_kwin_did_not() {
        let mut asked = Vec::new();
        let kwin_did = || Some(VIRT.to_owned());
        let open = opens(&mut asked);
        let done = carry_out(&Action::GoVirtual, None::<&Fake>, None, (1280, 800), open, kwin_did, never_primary);
        assert_eq!(done.unwrap(), Some(Change::Replace(Fake { name: VIRT.into(), virt: true })));
        assert_eq!(asked, [CaptureTarget::Virtual { name: "StreamDeck".into(), width: 1280, height: 800 }]);

        let mut made_main = Vec::new();
        let set_primary = |o: &str| {
            made_main.push(o.to_owned());
            Err(anyhow::anyhow!("kscreen-doctor exit status: 1"))
        };
        let current = Fake { name: "DP-2".into(), virt: false };
        let main = || Some("HDMI-A-1".into());
        let open = opens(&mut asked);
        let done = carry_out(&Action::GoVirtual, Some(&current), None, (1920, 1080), open, main, set_primary);
        let made_it = matches!(done, Ok(Some(Change::Replace(Fake { virt: true, .. }))));
        assert!(made_it, "a failed kscreen-doctor is no failure");
        assert_eq!(made_main, [VIRT]);
    }

    #[test]
    fn going_back_never_picks_our_virtual_output() {
        let mut asked = Vec::new();
        let current = Fake { name: VIRT.into(), virt: true };
        let open = opens(&mut asked);
        let pinned = Some("DP-2");
        let (back, size) = (Action::BackToMonitor, (1280, 800));
        let done = carry_out(&back, Some(&current), pinned, size, open, never_main, never_primary);
        assert_eq!(done.unwrap(), Some(Change::Replace(Fake { name: "DP-2".into(), virt: false })));
        assert_eq!(asked, [CaptureTarget::Monitor { name: Some("DP-2".into()), except: Some(VIRT.into()) }]);
        asked.clear();
        let current = Fake { name: "DP-2".into(), virt: false };
        let open = opens(&mut asked);
        carry_out(&Action::ReopenMonitor, Some(&current), None, (1280, 800), open, never_main, never_primary).unwrap();
        assert_eq!(asked, [CaptureTarget::Monitor { name: None, except: None }]);
    }

    #[test]
    fn the_preferred_monitor_is_opened_by_its_name() {
        // Our virtual output may still be listed (and KWin's main output): asking by name never takes it.
        let mut asked = Vec::new();
        let current = Fake { name: "HDMI-A-1".into(), virt: false };
        let to_dp2 = Action::ToPreferred("DP-2".into());
        let done = carry_out(&to_dp2, Some(&current), None, (1280, 800), opens(&mut asked), never_main, never_primary);
        assert_eq!(done.unwrap(), Some(Change::Replace(Fake { name: "DP-2".into(), virt: false })));
        assert_eq!(asked, [CaptureTarget::Monitor { name: Some("DP-2".into()), except: None }]);
        // Also with another one pinned (it is the pinned one when listed; this one was worked out by `step`).
        asked.clear();
        let pinned = Some("HDMI-A-1");
        carry_out(&to_dp2, Some(&current), pinned, (1280, 800), opens(&mut asked), never_main, never_primary).unwrap();
        assert_eq!(asked, [CaptureTarget::Monitor { name: Some("DP-2".into()), except: None }]);
    }

    #[test]
    fn kwin_opening_another_monitor_is_a_failed_move() {
        // KWin falls back to its main output when the asked one is not there: that capture goes, the old one stays.
        struct Counted<'a>(Fake, &'a AtomicBool);
        impl DeckCapture for Counted<'_> {
            fn output_name(&self) -> &str {
                &self.0.name
            }
            fn is_virtual(&self) -> bool {
                false
            }
        }
        impl Drop for Counted<'_> {
            fn drop(&mut self) {
                self.1.store(true, Ordering::Relaxed);
            }
        }
        let dropped = AtomicBool::new(false);
        let current = Counted(Fake { name: "HDMI-A-1".into(), virt: false }, &AtomicBool::new(false));
        let opens_main = |_: &CaptureTarget| Ok(Counted(Fake { name: VIRT.into(), virt: false }, &dropped));
        let to_dp2 = Action::ToPreferred("DP-2".into());
        let e = carry_out(&to_dp2, Some(&current), None, (1280, 800), opens_main, never_main, never_primary);
        assert_eq!(format!("{:#}", e.err().unwrap()), "KWin opened Virtual-StreamDeck instead of DP-2");
        assert!(dropped.load(Ordering::Relaxed), "the wrong capture is closed");
        let fails = |_: &CaptureTarget| -> Result<Fake> { Err(anyhow::anyhow!("no such output")) };
        let e = carry_out(&to_dp2, None::<&Fake>, None, (1280, 800), fails, never_main, never_primary);
        assert_eq!(format!("{:#}", e.unwrap_err()), "DP-2 did not open: no such output");
    }

    #[test]
    fn a_failed_open_changes_nothing() {
        let fails = |_: &CaptureTarget| -> Result<Fake> { Err(anyhow::anyhow!("protocol version 1")) };
        let e = carry_out(&Action::GoVirtual, None::<&Fake>, None, (1280, 800), fails, never_main, never_primary);
        assert_eq!(format!("{:#}", e.unwrap_err()), "KWin did not make the virtual display: protocol version 1");
        let e = carry_out(&Action::BackToMonitor, None::<&Fake>, None, (1280, 800), fails, never_main, never_primary);
        assert!(e.is_err());
        let never = |_: &CaptureTarget| -> Result<Fake> { panic!("nothing to open") };
        let stay = carry_out(&Action::Stay, None::<&Fake>, None, (1280, 800), never, never_main, never_primary);
        assert_eq!(stay.unwrap(), None);
        let drop = carry_out(&Action::DropVirtual, None::<&Fake>, None, (1280, 800), never, never_main, never_primary);
        assert_eq!(drop.unwrap(), Some(Change::Drop));
    }

    #[test]
    fn at_start_no_monitor_means_no_capture_yet_and_no_virtual_display() {
        fn monitor_fails(asked: &mut Vec<CaptureTarget>) -> impl FnOnce(&CaptureTarget) -> Result<Fake> + '_ {
            |t: &CaptureTarget| {
                asked.push(t.clone());
                Err(anyhow::anyhow!("No Wayland outputs found"))
            }
        }
        // KWin answers with no monitor: no capture yet, and nothing is made (only the monitor was asked for).
        let mut asked = Vec::new();
        assert_eq!(open_at_start(None, monitor_fails(&mut asked), || Some(vec![])).unwrap(), Start::NoMonitor);
        assert_eq!(asked, [CaptureTarget::Monitor { name: None, except: None }]);
        let ours = || Some(vec![VIRT.to_string()]);
        assert_eq!(open_at_start(Some("DP-2"), monitor_fails(&mut Vec::new()), ours).unwrap(), Start::NoMonitor);

        // A monitor that opens is used.
        let mut asked = Vec::new();
        let no_list = || -> Option<Vec<String>> { panic!("no need to list") };
        let started = open_at_start(Some("HDMI-A-1"), opens(&mut asked), no_list).unwrap();
        assert_eq!(started, Start::Capture(Fake { name: "HDMI-A-1".into(), virt: false }));
        // A monitor listed but not opened, or KWin not answering: the error, for the caller (portal, or none).
        for outputs in [Some(vec!["DP-2".to_string()]), None] {
            let e = open_at_start(None, monitor_fails(&mut Vec::new()), || outputs).unwrap_err();
            assert_eq!(format!("{e:#}"), "No Wayland outputs found");
        }
    }

    #[test]
    fn a_monitor_is_any_output_but_ours() {
        let list = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert!(!monitor_listed(&list(&[]), VIRT));
        assert!(!monitor_listed(&list(&[VIRT]), ""));
        assert!(!monitor_listed(&list(&["Virtual-Other"]), "Virtual-Other"));
        assert!(monitor_listed(&list(&[VIRT, "DP-2"]), VIRT));
        assert!(monitor_listed(&list(&["Virtual-1"]), VIRT), "another program's virtual output is no output of ours");
    }

    /// From no capture at start, the monitor is tried every 2 s and taken as soon as it is back.
    #[test]
    fn from_no_capture_the_monitor_is_tried_every_two_seconds() {
        let mut sim = Sim::new(&[]);
        sim.streaming = false;
        assert_eq!(sim.at(0, &[]).step(Showing::Nothing), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, false);
        assert_eq!(sim.at(1000, &[]).step(Showing::Nothing), Action::Stay);
        assert_eq!(sim.at(2000, &[]).step(Showing::Nothing), Action::ReopenMonitor);
        sim.done(Action::ReopenMonitor, false);
        assert_eq!(sim.at(4000, &["DP-2"]).step(Showing::Nothing), Action::ReopenMonitor);
    }

    #[test]
    fn the_watch_lists_the_outputs_and_stops() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let watch = OutputWatch::start(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            Some(OutputList { names: vec!["DP-2".to_string()], order: vec!["DP-2".to_string()] })
        })
        .unwrap();
        let start = Instant::now();
        while watch.latest().is_none() {
            assert!(start.elapsed() < Duration::from_secs(2), "no list");
            std::thread::sleep(Duration::from_millis(5));
        }
        let (at, list) = watch.latest().unwrap();
        assert_eq!((list.names, list.order), (vec!["DP-2".to_string()], vec!["DP-2".to_string()]));
        assert!(at.elapsed() < Duration::from_secs(2));
        // Asked to hurry, it lists again well within its second.
        let before = calls.load(Ordering::Relaxed);
        watch.refresh();
        let start = Instant::now();
        while calls.load(Ordering::Relaxed) == before {
            assert!(start.elapsed() < Duration::from_millis(800), "refresh did not list again");
            std::thread::sleep(Duration::from_millis(5));
        }
        let start = Instant::now();
        drop(watch);
        assert!(start.elapsed() < Duration::from_millis(500), "the watch did not stop at once");

        // KWin not answering: the list is unknown. A list that fails after a good one keeps the good one.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let watch = OutputWatch::start(move || match counter.fetch_add(1, Ordering::Relaxed) {
            1 => Some(OutputList { names: vec!["DP-2".to_string()], order: vec![] }),
            _ => None,
        })
        .unwrap();
        let start = Instant::now();
        while calls.load(Ordering::Relaxed) < 1 {
            assert!(start.elapsed() < Duration::from_secs(2), "the watch never asked");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(watch.latest(), None, "a failed first list is no list");
        while calls.load(Ordering::Relaxed) < 3 {
            assert!(start.elapsed() < Duration::from_secs(2), "the watch stopped asking");
            watch.refresh();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(watch.latest().map(|(_, list)| list.names), Some(vec!["DP-2".to_string()]));
    }
}
