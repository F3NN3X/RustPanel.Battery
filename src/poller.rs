//! The thread that checks the devices. A check can take seconds, and the first
//! one with HeadsetControl up to 30 s, so it never runs on the SDK's thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::devices::{DeviceStatus, poll_all_devices};
use crate::refresh_policy::{Monitor, PollRow};
use crate::watcher;

/// A device that was just plugged in needs a moment before it answers.
const ARRIVAL_DELAY: Duration = Duration::from_millis(2500);
const RESUME_DELAY: Duration = Duration::from_secs(5);
/// Rust Panel ends the process 3 s after it asked for that.
const STOP_WAIT: Duration = Duration::from_millis(2500);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub interval: Duration,
    pub ignored: Vec<(u16, u16)>,
}

#[derive(Debug)]
pub enum Wake {
    DevicesChanged,
    Resumed,
    CheckNow,
    Settings(Settings),
    Stop,
}

pub struct Poller {
    wake: Sender<Wake>,
    results: Receiver<Vec<DeviceStatus>>,
    checking: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Poller {
    pub fn start(settings: Settings) -> std::io::Result<Poller> {
        let (wake, wakes) = mpsc::channel();
        let (results_tx, results) = mpsc::channel();
        let checking = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&checking);
        let thread = std::thread::Builder::new()
            .name("battery-poll".into())
            .spawn(move || run(settings, &wakes, &results_tx, &flag))?;
        watcher::start(wake.clone());
        Ok(Poller {
            wake,
            results,
            checking,
            thread: Some(thread),
        })
    }

    pub fn send(&self, wake: Wake) {
        // A thread that ended is noticed in `latest`.
        let _ = self.wake.send(wake);
    }

    pub fn is_checking(&self) -> bool {
        self.checking.load(Ordering::Relaxed)
    }

    /// The results since the last call, oldest first. `Err` when the thread has ended.
    pub fn latest(&self) -> Result<Vec<Vec<DeviceStatus>>, &'static str> {
        let mut all = Vec::new();
        loop {
            match self.results.try_recv() {
                Ok(results) => all.push(results),
                Err(TryRecvError::Empty) => return Ok(all),
                Err(TryRecvError::Disconnected) => return Err("the battery check thread ended"),
            }
        }
    }
}

/// Lets a check that is running finish, so that no device is left halfway through an exchange.
impl Drop for Poller {
    fn drop(&mut self) {
        self.send(Wake::Stop);
        let deadline = Instant::now() + STOP_WAIT;
        while self.thread.as_ref().is_some_and(|t| !t.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn run(
    mut settings: Settings,
    wakes: &Receiver<Wake>,
    results: &Sender<Vec<DeviceStatus>>,
    checking: &AtomicBool,
) {
    let mut monitor = Monitor::new();
    monitor.begin_startup();
    loop {
        checking.store(true, Ordering::Relaxed);
        let found = poll_all_devices(&settings.ignored);
        checking.store(false, Ordering::Relaxed);

        let rows: Vec<PollRow> = found
            .iter()
            .filter(|s| !s.unsupported)
            .map(|s| PollRow {
                key: &s.key,
                connected: s.connected,
                asleep: s.asleep,
                percent: s.percent,
            })
            .collect();
        let interval_ms = u64::try_from(settings.interval.as_millis()).unwrap_or(u64::MAX);
        let delay = Duration::from_millis(monitor.delay_after_poll(&rows, interval_ms));
        let keys = |wanted: fn(&PollRow) -> bool| -> Vec<String> {
            rows.iter()
                .filter(|r| wanted(r))
                .map(|r| r.key.to_string())
                .collect()
        };
        let awake = keys(|r| r.connected && !r.asleep);
        let ready = keys(|r| r.connected && r.percent >= 0);
        if results.send(found).is_err() {
            return;
        }
        match wait(wakes, delay, &mut settings) {
            Waited::Stop => return,
            Waited::TimedOut => monitor.on_wait_finished(true),
            Waited::Asked => monitor.on_wait_finished(false),
            Waited::DevicesChanged => {
                monitor.on_wait_finished(false);
                monitor.begin_arrival(ready);
            }
            Waited::Resumed => monitor.begin_resume(awake),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waited {
    TimedOut,
    Asked,
    DevicesChanged,
    Resumed,
    Stop,
}

/// Waits until the next check is due, and says why it is.
fn wait(wakes: &Receiver<Wake>, delay: Duration, settings: &mut Settings) -> Waited {
    let mut due = Instant::now() + delay;
    let mut why = Waited::TimedOut;
    loop {
        match wakes.recv_timeout(due.saturating_duration_since(Instant::now())) {
            Err(RecvTimeoutError::Timeout) => return why,
            Err(RecvTimeoutError::Disconnected) | Ok(Wake::Stop) => return Waited::Stop,
            Ok(Wake::CheckNow) => return Waited::Asked,
            Ok(Wake::Settings(new)) => {
                if *settings != new {
                    *settings = new;
                    return Waited::Asked;
                }
            }
            // One plugged-in device is many events: the first one sets the time.
            Ok(Wake::DevicesChanged) => {
                if why == Waited::TimedOut {
                    why = Waited::DevicesChanged;
                    due = due.min(Instant::now() + ARRIVAL_DELAY);
                }
            }
            Ok(Wake::Resumed) => {
                why = Waited::Resumed;
                due = Instant::now() + RESUME_DELAY;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(seconds: u64) -> Settings {
        Settings {
            interval: Duration::from_secs(seconds),
            ignored: vec![],
        }
    }

    fn waited(wakes: Vec<Wake>, delay_ms: u64) -> (Waited, Settings) {
        let (tx, rx) = mpsc::channel();
        for wake in wakes {
            tx.send(wake).unwrap();
        }
        let mut s = settings(60);
        let why = wait(&rx, Duration::from_millis(delay_ms), &mut s);
        (why, s)
    }

    #[test]
    fn the_wait_ends_on_time_or_when_asked() {
        assert_eq!(waited(vec![], 10).0, Waited::TimedOut);
        assert_eq!(waited(vec![Wake::CheckNow], 60_000).0, Waited::Asked);
        assert_eq!(waited(vec![Wake::Stop], 60_000).0, Waited::Stop);
    }

    #[test]
    fn a_device_event_does_not_put_off_a_check_that_is_due_sooner() {
        let started = Instant::now();
        let events = vec![Wake::DevicesChanged, Wake::DevicesChanged];
        assert_eq!(waited(events, 10).0, Waited::DevicesChanged);
        assert!(started.elapsed() < ARRIVAL_DELAY);
    }

    #[test]
    fn only_changed_settings_ask_for_a_check() {
        let (why, s) = waited(vec![Wake::Settings(settings(60))], 10);
        assert_eq!((why, s), (Waited::TimedOut, settings(60)));
        let (why, s) = waited(vec![Wake::Settings(settings(90))], 60_000);
        assert_eq!((why, s), (Waited::Asked, settings(90)));
    }
}
