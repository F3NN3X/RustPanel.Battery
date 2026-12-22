//! NuPhy Halo96 V2 with custom battery firmware (19F5:3247). Protocol and hardware evidence
//! are in docs/nuphy-halo96-v2.md. The stock receiver forwards the reports.
//!
//! The custom firmware broadcasts the level as a burst of Consumer Control reports: a 0x07
//! prefix entering the digit state (optionally preceded by a 0x0F start marker within 500 ms,
//! which flags charging), two digits (usages 0x08..0x0E high nibble, 0x10..0x1F low nibble)
//! and a release (usage 0). This port
//! keeps the BatteryFrame state machine from nuphy_protocol.h exactly, but drains the reports
//! per poll instead of running a background thread (the Rust HidIo seam is not Send): each
//! poll opens the receiver read-only and consumes whatever reports are queued, so the burst
//! timing is preserved across polls and the normal poll never waits for the next 15-second
//! broadcast. A sample older than 35 s (the firmware sends a frame about every 15 s) is
//! dropped, as in the C++ kSampleLifetimeMs.
//!
//! Other NuPhy models share this receiver VID/PID, so only collections whose product string
//! is "NuPhy Halo96 V2 Dongle" are reported. Per-path receivers survive across polls (the
//! module static map replaces the C++ map of Receiver objects) and are pruned when the
//! dongle goes away.
//! Port of src/drivers/nuphy_halo96.cpp + nuphy_protocol.h.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidColl, HidIo, PollContext};
use crate::win::now_ms;
use std::collections::BTreeMap;
use std::sync::Mutex;

const VENDOR: u16 = 0x19F5;
const PRODUCT: u16 = 0x3247;
const SAMPLE_LIFETIME_MS: u64 = 35000; // Firmware sends a frame about every 15 seconds.

/// One decoded broadcast; percent -1 means no usable frame (the C++ default).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BatterySample {
    pub percent: i32,
    pub charging: bool,
}

impl Default for BatterySample {
    fn default() -> Self {
        Self { percent: -1, charging: false }
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Default)]
enum Next {
    #[default]
    Start,
    ChargingStart,
    High,
    Low,
    Release,
}

/// The custom Halo96 V2 firmware state machine, ported verbatim from nuphy_protocol.h.
#[derive(Default)]
pub struct BatteryFrame {
    next: Next,
    started_ms: u64,
    percent: i32,
    charging: bool,
}

impl BatteryFrame {
    /// Feeds one report; returns the completed sample (percent -1 when the report is noise
    /// or an incomplete frame) and `now_ms` is the receive time.
    pub fn consume(&mut self, report: &[u8], now_ms: u64) -> BatterySample {
        if report.len() < 3 || report[0] != 0x03 {
            return BatterySample::default();
        }
        let usage = (report[1] as u16) | ((report[2] as u16) << 8);
        if usage == 0x0F {
            self.next = Next::ChargingStart;
            self.started_ms = now_ms;
        } else if usage == 0x07 {
            self.charging = self.next == Next::ChargingStart && now_ms.saturating_sub(self.started_ms) <= 500;
            self.next = Next::High;
            self.started_ms = now_ms;
        } else if now_ms.saturating_sub(self.started_ms) > 500 {
            self.next = Next::Start;
        } else if self.next == Next::High && (0x08..=0x0E).contains(&usage) {
            self.percent = ((usage - 0x08) as i32) << 4;
            self.next = Next::Low;
        } else if self.next == Next::Low && (0x10..=0x1F).contains(&usage) {
            self.percent |= (usage - 0x10) as i32;
            self.next = Next::Release;
        } else {
            let valid = self.next == Next::Release && usage == 0 && self.percent <= 100;
            self.next = Next::Start;
            return if valid {
                BatterySample { percent: self.percent, charging: self.charging }
            } else {
                BatterySample::default()
            };
        }
        BatterySample::default()
    }
}

/// Per-receiver state kept across polls: the frame machine and the latest sample.
#[derive(Default)]
struct ReceiverState {
    frame: BatteryFrame,
    sample: BatterySample,
    received_ms: u64,
}

fn receivers() -> &'static Mutex<BTreeMap<String, ReceiverState>> {
    static RECEIVERS: Mutex<BTreeMap<String, ReceiverState>> = Mutex::new(BTreeMap::new());
    &RECEIVERS
}

/// Drains whatever reports the receiver has queued into the frame machine and refreshes
/// the cached sample when a complete frame arrived.
fn drain(d: &mut dyn HidIo, state: &mut ReceiverState) {
    let mut report = Vec::new();
    for _ in 0..64 {
        // A read timeout ends the burst; the state machine keeps its partial frame.
        if d.read(&mut report, 10) < 0 {
            return;
        }
        let now = now_ms();
        let sample = state.frame.consume(&report, now);
        if sample.percent >= 0 {
            state.sample = sample;
            state.received_ms = now;
        }
    }
}

pub fn poll_nuphy_halo96(ctx: &mut PollContext) {
    let mut present: Vec<String> = Vec::new();
    for c in ctx.find(VENDOR, PRODUCT, |c: &HidColl| {
        c.iface == 1 && c.page() == 0x000c && c.usage() == 0x0001 && c.in_len() == 3
    }) {
        // Other NuPhy models share this receiver VID/PID.
        if hid_product(&c) != "NuPhy Halo96 V2 Dongle" {
            continue;
        }
        present.push(c.path.clone());
        // Drain the queued reports and read the cached sample under one lock hold, so a
        // concurrent poll cannot prune this receiver's state between the two steps.
        if let Some(mut d) = ctx.open_read_only(&c) {
            if let Ok(mut map) = receivers().lock() {
                let state = map.entry(c.path.clone()).or_default();
                drain(d.as_mut(), state);
                let now = now_ms();
                if state.sample.percent >= 0
                    && now.saturating_sub(state.received_ms) <= SAMPLE_LIFETIME_MS
                {
                    let mut status = DeviceStatus::default();
                    status.key = format!("nuphy:{}", c.path);
                    status.name = "NuPhy Halo96 V2".into();
                    status.via = "2.4 GHz receiver".into();
                    status.kind = DeviceKind::Keyboard;
                    status.percent = state.sample.percent;
                    status.charging = state.sample.charging;
                    ctx.add(status, VENDOR, PRODUCT);
                }
            }
        }
    }
    // Prune receivers whose dongle went away.
    if let Ok(mut map) = receivers().lock() {
        map.retain(|path, _| present.iter().any(|p| p == path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::test_seam::with_product;

    fn coll_at(path: &str) -> HidColl {
        HidColl {
            vid: VENDOR, pid: PRODUCT, iface: 1, path: path.into(),
            caps: HidCaps { usage_page: 0x000c, usage: 0x0001,
                input_report_byte_length: 3, ..Default::default() },
            ..Default::default()
        }
    }

    /// One Consumer Control report: [03][usage lo][usage hi].
    fn usage_report(usage: u16) -> Vec<u8> {
        vec![0x03, usage as u8, (usage >> 8) as u8]
    }

    /// The burst for `percent` (0..100 in 1% steps): 0x07 enters the digit state; with the
    /// charging flag a 0x0F start marker precedes the prefix within the 500 ms window.
    fn burst(percent: u8, charging: bool) -> Vec<Vec<u8>> {
        let mut r = Vec::new();
        if charging {
            r.push(usage_report(0x0F)); // start (charging) marker
        }
        r.push(usage_report(0x07)); // prefix entering the digit state
        r.push(usage_report(0x08 + (percent >> 4) as u16)); // high digit
        r.push(usage_report(0x10 + (percent & 0x0F) as u16)); // low digit
        r.push(usage_report(0x00)); // release
        r
    }

    #[test]
    fn frame_machine_without_charging() {
        let mut f = BatteryFrame::default();
        let t = 1000u64;
        assert_eq!(f.consume(&usage_report(0x07), t), BatterySample::default(), "prefix, no sample yet");
        assert_eq!(f.consume(&usage_report(0x0B), t), BatterySample::default(), "high digit 3 -> 48");
        assert_eq!(f.consume(&usage_report(0x1A), t), BatterySample::default(), "low digit 10 -> 58%");
        let s = f.consume(&usage_report(0x00), t);
        assert_eq!(s.percent, 58);
        assert!(!s.charging, "no 0x0F before the prefix: not charging");
        assert_eq!(f.consume(&usage_report(0x00), t).percent, -1, "a second release is noise");
    }

    #[test]
    fn frame_machine_charging_prefix() {
        let mut f = BatteryFrame::default();
        let t = 1000u64;
        f.consume(&usage_report(0x0F), t);
        f.consume(&usage_report(0x07), t + 100); // within 500 ms
        f.consume(&usage_report(0x09), t + 200); // high digit 1 -> 16
        f.consume(&usage_report(0x1E), t + 300); // low digit 14 -> 30
        let s = f.consume(&usage_report(0x00), t + 400);
        assert_eq!(s.percent, 30);
        assert!(s.charging, "the 0x07 prefix after 0x0F marked it charging");
    }

    #[test]
    fn frame_machine_times_out_between_reports() {
        let mut f = BatteryFrame::default();
        let t = 1000u64;
        f.consume(&usage_report(0x0F), t);
        // More than 500 ms later: the frame restarts, so the digits are lost.
        assert_eq!(f.consume(&usage_report(0x08 + 5), t + 600), BatterySample::default());
        assert_eq!(f.consume(&usage_report(0x10 + 8), t + 700).percent, -1);
    }

    #[test]
    fn happy_path_full_burst() {
        let mut io = MockFactory::new().with_reads(burst(88, true));
        let mut ctx = test_ctx(coll_at("halo96-dongle"), &mut io);
        with_product("NuPhy Halo96 V2 Dongle", || poll_nuphy_halo96(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "nuphy:halo96-dongle");
        assert_eq!(s.name, "NuPhy Halo96 V2");
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.percent, 88);
        assert!(s.charging);
        assert!(ctx.is_claimed(VENDOR, PRODUCT));
    }

    #[test]
    fn incomplete_frame_reports_nothing() {
        let mut io = MockFactory::new().with_reads(vec![usage_report(0x0F)]); // start only
        let mut ctx = test_ctx(coll_at("halo96-partial"), &mut io);
        with_product("NuPhy Halo96 V2 Dongle", || poll_nuphy_halo96(&mut ctx));
        assert!(ctx.out.is_empty(), "incomplete frame: nothing reported yet");
        assert!(!ctx.is_claimed(VENDOR, PRODUCT), "no valid sample: receiver not claimed");
    }

    #[test]
    fn other_nuphy_models_on_the_same_receiver_are_left_alone() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll_at("halo96-other"), &mut io);
        with_product("NuPhy Field75 HE Dongle", || poll_nuphy_halo96(&mut ctx));
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VENDOR, PRODUCT));
    }

    #[test]
    fn wrong_report_size_is_left_alone() {
        let mut c = coll_at("halo96-wrong-size");
        c.caps.input_report_byte_length = 8; // driver wants 3-byte Consumer Control reports
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(c, &mut io);
        with_product("NuPhy Halo96 V2 Dongle", || poll_nuphy_halo96(&mut ctx));
        assert!(ctx.out.is_empty());
    }
}