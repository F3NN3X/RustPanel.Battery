//! What is known about each device between checks: the last level of one that
//! sleeps, and for how long one that stopped answering is still shown.

use std::collections::BTreeMap;

use crate::config::Ignored;
use crate::devices::{DeviceKind, DeviceStatus};

/// One device as it is reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub via: String,
    /// None until the device has reported a level.
    pub percent: Option<i32>,
    /// The level in words, from devices that report no number.
    pub level: String,
    pub detail: String,
    pub connected: bool,
    pub charging: bool,
    pub asleep: bool,
    pub low: bool,
}

struct Known {
    status: DeviceStatus,
    percent: Option<i32>,
    seen_ms: u64,
}

#[derive(Default)]
pub struct Tracker {
    /// By the driver's key for the device.
    known: BTreeMap<String, Known>,
}

impl Tracker {
    /// Takes the results of one check, made at `now_ms`.
    pub fn update(&mut self, results: Vec<DeviceStatus>, now_ms: u64) {
        let mut before = std::mem::take(&mut self.known);
        for status in results.into_iter().filter(|s| !s.unsupported) {
            let last = before.remove(&status.key).and_then(|k| k.percent);
            let percent = (status.percent >= 0)
                .then(|| status.percent.min(100))
                .or(last);
            self.known.insert(
                status.key.clone(),
                Known {
                    status,
                    percent,
                    seen_ms: now_ms,
                },
            );
        }
        // Some receivers drop a sleeping device from the link: it stays, as asleep, for its grace time.
        for (key, mut known) in before {
            let s = &mut known.status;
            let grace_ms = u64::try_from(s.grace_sec).unwrap_or(0) * 1000;
            let kept =
                s.show_last_battery_offline || now_ms.saturating_sub(known.seen_ms) < grace_ms;
            if s.connected && kept {
                s.asleep = true;
                self.known.entry(key).or_insert(known);
            }
        }
    }

    pub fn devices(&self, low_percent: i32, ignored: &Ignored) -> Vec<Device> {
        self.known
            .iter()
            // One that is no longer opened would otherwise stay for its grace time.
            .filter(|(_, k)| !ignored.usb.contains(&(k.status.vid, k.status.pid)))
            .map(|(key, known)| {
                let s = &known.status;
                Device {
                    id: device_id(key),
                    name: s.name.clone(),
                    kind: kind_word(s.kind),
                    via: s.via.clone(),
                    percent: known.percent,
                    level: s.level_text.clone(),
                    detail: s.detail.clone(),
                    connected: s.connected,
                    charging: s.charging,
                    asleep: s.asleep,
                    low: !s.charging && known.percent.is_some_and(|p| p <= low_percent),
                }
            })
            .filter(|d| !ignored.ids.contains(&d.id))
            .collect()
    }
}

/// Stable across restarts, and safe in a Data API key: FNV-1a of the driver's key.
fn device_id(key: &str) -> String {
    let hash = key.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    format!("dev-{hash:08x}")
}

fn kind_word(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::Mouse => "mouse",
        DeviceKind::Headset => "headset",
        DeviceKind::Keyboard => "keyboard",
        DeviceKind::Gamepad => "controller",
        DeviceKind::Microphone => "microphone",
        DeviceKind::Phone => "phone",
        DeviceKind::Other => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(percent: i32) -> DeviceStatus {
        DeviceStatus {
            key: "logi:1".into(),
            name: "Mouse".into(),
            kind: DeviceKind::Mouse,
            percent,
            grace_sec: 60,
            ..Default::default()
        }
    }

    fn only(tracker: &Tracker) -> Device {
        let mut devices = tracker.devices(15, &Ignored::default());
        assert_eq!(devices.len(), 1);
        devices.remove(0)
    }

    #[test]
    fn a_level_that_was_never_read_is_unknown_and_not_low() {
        let mut t = Tracker::default();
        t.update(vec![mouse(-1)], 0);
        let d = only(&t);
        assert_eq!((d.percent, d.low), (None, false));
    }

    #[test]
    fn a_device_that_answers_without_a_level_keeps_its_last_one() {
        let mut t = Tracker::default();
        t.update(vec![mouse(12)], 0);
        t.update(
            vec![DeviceStatus {
                asleep: true,
                ..mouse(-1)
            }],
            1000,
        );
        let d = only(&t);
        assert_eq!((d.percent, d.asleep, d.low), (Some(12), true, true));
    }

    #[test]
    fn a_device_that_stops_answering_is_asleep_for_its_grace_time_and_then_gone() {
        let mut t = Tracker::default();
        t.update(vec![mouse(80)], 0);
        t.update(vec![], 30_000);
        let d = only(&t);
        assert_eq!((d.percent, d.asleep), (Some(80), true));
        // The time runs from the last answer, not from the last check.
        t.update(vec![], 60_000);
        assert!(t.devices(15, &Ignored::default()).is_empty());
    }

    #[test]
    fn a_device_that_was_switched_off_has_no_grace_time() {
        let mut t = Tracker::default();
        t.update(
            vec![DeviceStatus {
                connected: false,
                ..mouse(80)
            }],
            0,
        );
        t.update(vec![], 1000);
        assert!(t.devices(15, &Ignored::default()).is_empty());
    }

    #[test]
    fn a_charging_device_is_not_low_and_an_unsupported_one_is_left_out() {
        let mut t = Tracker::default();
        let unsupported = DeviceStatus {
            key: "x".into(),
            unsupported: true,
            ..mouse(-1)
        };
        t.update(
            vec![
                DeviceStatus {
                    charging: true,
                    ..mouse(5)
                },
                unsupported,
            ],
            0,
        );
        assert!(!only(&t).low);
    }

    #[test]
    fn an_ignored_device_goes_at_once() {
        let mut t = Tracker::default();
        let status = DeviceStatus {
            vid: 0x046D,
            pid: 0xC547,
            ..mouse(80)
        };
        t.update(vec![status], 0);
        let hidden = Ignored {
            ids: vec![device_id("logi:1")],
            ..Default::default()
        };
        let not_opened = Ignored {
            usb: vec![(0x046D, 0xC547)],
            ..Default::default()
        };
        assert!(t.devices(15, &not_opened).is_empty());
        assert!(t.devices(15, &hidden).is_empty());
    }

    /// Layouts name these ids, so they must never change.
    #[test]
    fn device_ids_are_fnv_1a() {
        assert_eq!(device_id(""), "dev-811c9dc5");
        assert_eq!(device_id("a"), "dev-e40c292c");
    }
}
