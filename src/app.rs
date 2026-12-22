//! The plugin's state: the settings, the poll thread and what it found.

use std::time::Duration;

use anyhow::Result;
use rust_panel_plugin_sdk::ConfigValue;

use crate::config::Config;
use crate::devices::stopped_drivers;
use crate::entries::same_description;
use crate::poller::{Poller, Settings, Wake};
use crate::tracker::{Device, Tracker};
use crate::win::now_ms;

/// A check that takes this many ticks hangs. Ticks, because time the PC slept does not count.
const HUNG_TICKS: u32 = 180;

#[derive(Default)]
pub struct App {
    config: Config,
    /// Started by the first tick: by then the saved settings are in, so an ignored device is never opened.
    poller: Option<Poller>,
    tracker: Tracker,
    devices: Vec<Device>,
    checked: bool,
    checking_ticks: u32,
    dirty: bool,
}

impl App {
    /// Takes the results of the checks since the last tick. `Err` when checking has stopped for good.
    pub fn tick(&mut self) -> Result<()> {
        let poller = match &self.poller {
            Some(poller) => poller,
            None => self.poller.insert(Poller::start(self.settings())?),
        };
        let found = poller.latest().map_err(anyhow::Error::msg)?;
        self.checking_ticks = if poller.is_checking() && found.is_empty() {
            self.checking_ticks + 1
        } else {
            0
        };
        anyhow::ensure!(self.checking_ticks < HUNG_TICKS, "a battery check hangs");
        if !found.is_empty() {
            for results in found {
                self.tracker.update(results, now_ms());
            }
            self.checked = true;
            self.refresh();
        }
        Ok(())
    }

    pub fn devices(&self) -> &[Device] {
        &self.devices
    }

    pub fn status(&self) -> String {
        let stopped = stopped_drivers();
        if !stopped.is_empty() {
            format!("Drivers stopped after an error: {}", stopped.join(", "))
        } else if !self.checked {
            "Checking devices".into()
        } else if self.devices.is_empty() {
            "No devices with a battery found".into()
        } else {
            "Running".into()
        }
    }

    pub fn set_config(&mut self, key: &str, value: &ConfigValue) -> Result<()> {
        self.config.set(key, value)?;
        if let Some(poller) = &self.poller {
            poller.send(Wake::Settings(self.settings()));
        }
        self.refresh();
        Ok(())
    }

    pub fn check_now(&self) {
        if let Some(poller) = &self.poller {
            poller.send(Wake::CheckNow);
        }
    }

    /// True once after the devices, or a name, changed.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    fn settings(&self) -> Settings {
        Settings {
            interval: Duration::from_secs(self.config.poll_seconds.into()),
            ignored: self.config.ignored.usb.clone(),
        }
    }

    fn refresh(&mut self) {
        let devices = self
            .tracker
            .devices(self.config.low_percent, &self.config.ignored);
        self.dirty |= !same_description(&self.devices, &devices);
        self.devices = devices;
    }
}
