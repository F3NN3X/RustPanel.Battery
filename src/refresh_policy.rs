//! When to poll again after sign-in, a resume or a device arrival, while battery
//! levels are often not readable yet. Plain logic so it can be tested without
//! Windows.
//!
//! Port of `src/refresh_policy.h` (C++ Rpbattery). The C++ `DeviceStatus` inputs
//! become a small [`PollRow`] view so this module stays independent of `devices.rs`.

/// Sign-in: a receiver can enumerate before its wireless link is up, and many
/// drivers leave a device that does not answer out of the results, so there is
/// nothing to wait for. Always poll at these times.
pub const K_STARTUP_DELAYS_MS: [u64; 3] = [3000, 7000, 15000];
/// Resume and arrivals: poll again after these delays until the devices waited
/// for report a level.
pub const K_FOLLOW_UP_DELAYS_MS: [u64; 4] = [3000, 5000, 10000, 15000];
/// Device events end a wait early. After this many in one step the step counts
/// as used anyway.
pub const K_MAX_EVENT_WAKES_PER_STEP: u32 = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Idle,
    Startup,
    Resume,
    Arrival,
}

/// The bit of a `DeviceStatus` the policy needs: identity, link state and level.
pub struct PollRow<'a> {
    pub key: &'a str,
    pub connected: bool,
    pub asleep: bool,
    pub percent: i32,
}

impl<'a> PollRow<'a> {
    /// Connected and awake, but no level yet (the link or the device's report is
    /// not ready).
    pub fn pending(&self) -> bool {
        self.connected && !self.asleep && self.percent < 0
    }
}

/// After a resume: every device that was awake before is back (with a level, or
/// reported asleep).
pub fn resume_done(rows: &[PollRow<'_>], awake_before: &[String]) -> bool {
    let mut back: Vec<&str> = Vec::new();
    for s in rows {
        if s.pending() {
            return false;
        }
        if s.connected {
            back.push(s.key);
        }
    }
    awake_before.iter().all(|key| back.contains(&key.as_str()))
}

/// After an arrival: a device that had no level before has one now.
pub fn arrival_done(rows: &[PollRow<'_>], ready_before: &[String]) -> bool {
    let mut fresh = false;
    for s in rows {
        if s.pending() {
            return false;
        }
        if s.connected && s.percent >= 0 && !ready_before.contains(&s.key.to_string()) {
            fresh = true;
        }
    }
    fresh
}

/// The wait-again policy between polls after sign-in, resume or arrival.
#[derive(Debug, Default)]
pub struct Monitor {
    mode: Mode,
    step: usize,
    event_wakes: u32,
    keys: Vec<String>,
}

impl Monitor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_startup(&mut self) {
        self.begin(Mode::Startup, Vec::new());
    }

    /// `awake_before`: keys of the devices that were connected and awake before
    /// the sleep.
    pub fn begin_resume(&mut self, awake_before: Vec<String>) {
        self.begin(Mode::Resume, awake_before);
    }

    /// `ready_before`: keys of the devices that already had a level. A startup
    /// or resume check in progress already polls often enough and is kept.
    pub fn begin_arrival(&mut self, ready_before: Vec<String>) {
        if matches!(self.mode, Mode::Startup | Mode::Resume) {
            return;
        }
        self.begin(Mode::Arrival, ready_before);
    }

    pub fn current(&self) -> Mode {
        self.mode
    }

    /// After each poll: how long to wait before the next one.
    pub fn delay_after_poll(&mut self, results: &[PollRow<'_>], poll_interval_ms: u64) -> u64 {
        if self.mode == Mode::Idle {
            return poll_interval_ms;
        }
        let done = (self.mode == Mode::Resume && resume_done(results, &self.keys))
            || (self.mode == Mode::Arrival && arrival_done(results, &self.keys));
        let startup = self.mode == Mode::Startup;
        let steps = if startup {
            K_STARTUP_DELAYS_MS.len()
        } else {
            K_FOLLOW_UP_DELAYS_MS.len()
        };
        if done || self.step >= steps {
            self.begin(Mode::Idle, Vec::new());
            return poll_interval_ms;
        }
        let delay = if startup {
            K_STARTUP_DELAYS_MS[self.step]
        } else {
            K_FOLLOW_UP_DELAYS_MS[self.step]
        };
        delay.min(poll_interval_ms)
    }

    /// When the wait after a poll ends: timed out, or early because a device
    /// event asked for a refresh.
    pub fn on_wait_finished(&mut self, timed_out: bool) {
        if self.mode == Mode::Idle {
            return;
        }
        if timed_out || {
            self.event_wakes += 1;
            self.event_wakes >= K_MAX_EVENT_WAKES_PER_STEP
        } {
            self.step += 1;
            self.event_wakes = 0;
        }
    }

    fn begin(&mut self, mode: Mode, keys: Vec<String>) {
        self.mode = mode;
        self.step = 0;
        self.event_wakes = 0;
        self.keys = keys;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(key: &str, connected: bool, asleep: bool, percent: i32) -> PollRow<'_> {
        PollRow { key, connected, asleep, percent }
    }

    fn keys(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn pending_means_connected_awake_but_levelless() {
        assert!(row("k", true, false, -1).pending());
        assert!(!row("k", false, false, -1).pending()); // not connected
        assert!(!row("k", true, true, -1).pending()); // asleep
        assert!(!row("k", true, false, 40).pending()); // has a level
    }

    #[test]
    fn resume_waits_for_every_wake_device() {
        let before = keys(&["a", "b"]);
        let both = vec![row("a", true, false, 50), row("b", true, false, 60)];
        assert!(resume_done(&both, &before));
        let asleep_ok = vec![row("a", true, false, 50), row("b", true, true, -1)];
        assert!(resume_done(&asleep_ok, &before)); // back asleep counts as back
        let missing = vec![row("a", true, false, 50)];
        assert!(!resume_done(&missing, &before));
        let pending = vec![row("a", true, false, 50), row("b", true, false, -1)];
        assert!(!resume_done(&pending, &before)); // level not ready yet
    }

    #[test]
    fn arrival_needs_a_new_level() {
        let before = keys(&["a"]);
        let fresh = vec![row("a", true, false, 50), row("n", true, false, 80)];
        assert!(arrival_done(&fresh, &before)); // "n" has no level... now it does
        let nothing_new = vec![row("a", true, false, 50)];
        assert!(!arrival_done(&nothing_new, &before));
        let with_pending = vec![row("a", true, false, -1), row("n", true, false, 80)];
        assert!(!arrival_done(&with_pending, &before));
    }

    #[test]
    fn idle_returns_the_chosen_interval() {
        let mut m = Monitor::new();
        assert_eq!(m.current(), Mode::Idle);
        assert_eq!(m.delay_after_poll(&[], 60_000), 60_000);
    }

    #[test]
    fn startup_steps_then_idle() {
        let mut m = Monitor::new();
        m.begin_startup();
        assert_eq!(m.current(), Mode::Startup);
        assert_eq!(m.delay_after_poll(&[], 60_000), 3000);
        m.on_wait_finished(true);
        assert_eq!(m.delay_after_poll(&[], 60_000), 7000);
        m.on_wait_finished(true);
        assert_eq!(m.delay_after_poll(&[], 60_000), 15_000);
        m.on_wait_finished(true); // steps exhausted -> back to idle
        assert_eq!(m.delay_after_poll(&[], 60_000), 60_000);
        assert_eq!(m.current(), Mode::Idle);
    }

    #[test]
    fn startup_delay_is_capped_by_the_interval() {
        let mut m = Monitor::new();
        m.begin_startup();
        assert_eq!(m.delay_after_poll(&[], 5000), 3000);
        m.on_wait_finished(true);
        assert_eq!(m.delay_after_poll(&[], 5000), 5000); // 7000 capped to 5000
    }

    #[test]
    fn resume_ends_early_when_all_devices_are_back() {
        let mut m = Monitor::new();
        m.begin_resume(keys(&["a", "b"]));
        // One poll with a pending device: not done, short first delay.
        let waiting = vec![row("a", true, false, -1), row("b", true, false, 40)];
        assert_eq!(m.delay_after_poll(&waiting, 60_000), 3000);
        m.on_wait_finished(false); // event wake, not a timeout: step not used
        assert_eq!(m.delay_after_poll(&waiting, 60_000), 3000);
        m.on_wait_finished(false);
        assert_eq!(m.delay_after_poll(&waiting, 60_000), 3000);
        m.on_wait_finished(false); // 4th event wake: the step counts as used
        // Now all devices report levels: done even without a step timeout.
        let done = vec![row("a", true, false, 50), row("b", true, false, 60)];
        assert_eq!(m.delay_after_poll(&done, 60_000), 60_000);
        assert_eq!(m.current(), Mode::Idle);
    }

    #[test]
    fn arrival_is_kept_during_startup() {
        let mut m = Monitor::new();
        m.begin_startup();
        m.begin_arrival(keys(&["x"])); // ignored: startup in progress
        assert_eq!(m.current(), Mode::Startup);
    }

    #[test]
    fn arrival_steps_then_idle() {
        let mut m = Monitor::new();
        m.begin_arrival(Vec::new());
        assert_eq!(m.current(), Mode::Arrival);
        let rows = vec![row("n", true, false, -1)];
        for expected in K_FOLLOW_UP_DELAYS_MS {
            assert_eq!(m.delay_after_poll(&rows, 60_000), expected);
            m.on_wait_finished(true);
        }
        assert_eq!(m.delay_after_poll(&rows, 60_000), 60_000); // steps exhausted
        assert_eq!(m.current(), Mode::Idle);
    }

    #[test]
    fn event_wakes_do_not_stall_forever() {
        // Only event wakes (never a timeout): after 4 wakes the step advances,
        // so after 16 wakes the 4 follow-up steps are used up.
        let mut m = Monitor::new();
        m.begin_arrival(Vec::new());
        let rows = vec![row("n", true, false, -1)];
        for _ in 0..16 {
            m.delay_after_poll(&rows, 60_000);
            m.on_wait_finished(false);
        }
        assert_eq!(m.delay_after_poll(&rows, 60_000), 60_000);
    }
}