//! BigBigWon Armor X Pro (PR #145).
//!  On its 2.4G dongle the controller poses as a wired Xbox pad (045E:0B12), so Windows only ever
//!  reports "Full". It also keeps a Bluetooth LE link open for the phone app, and that link carries
//!  the real level in the standard Battery Level characteristic (0x2A19). The controller is not
//!  paired with Windows: pairing would add a second gamepad in games and lock out the phone.
//!  The C++ driver runs a background BLE watcher (ble_adverts) that connects about once a minute and
//!  reads one byte (ReadLeBatteryLevel in marshall.cpp); this port keeps that seam: the BLE batch
//!  calls [`record_le_battery`] with each raw 0x2A19 reading, and the poll below reports the latest
//!  cached one. The Trend logic from armorx_trend.h is folded in here: the controller sends no
//!  charging flag, so charging is guessed from a sustained rise of the median-smoothed level.
//!  The controller's LED stays the ground truth (solid red = charging, green = full).
//! Port of src/drivers/armorx.cpp + armorx_trend.h.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::now_ms;

const DONGLE_VID: u16 = 0x045E;
const DONGLE_PID: u16 = 0x0B12;
pub const STALE_MS: u64 = 10 * 60 * 1000; // a reading older than this is not reported

/// Median-smooths raw readings and guesses the charging state from a sustained rise.
/// Kept independent of Win32 so it can be tested without the controller.
#[derive(Default)]
pub struct Trend {
    raw: std::collections::VecDeque<i32>,
    smooth: std::collections::VecDeque<i32>,
}

impl Trend {
    const SMOOTH_WINDOW: usize = 5; // median over the last N raw readings
    const TREND_WINDOW: usize = 4;  // smoothed readings compared to judge the trend
    const RISE_TO_CHARGE: i32 = 2;  // smoothed % must rise this much over TREND_WINDOW
    const FULL: i32 = 99;           // at or above this, never "charging"

    /// Adds one raw reading; returns the smoothed level and sets `charging`.
    pub fn add(&mut self, percent: i32, charging: &mut bool) -> i32 {
        self.raw.push_back(percent);
        if self.raw.len() > Self::SMOOTH_WINDOW {
            self.raw.pop_front();
        }
        let mut v: Vec<i32> = self.raw.iter().copied().collect();
        v.sort_unstable();
        let n = v.len();
        let level = if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2] + 1) / 2 };
        self.smooth.push_back(level);
        if self.smooth.len() > Self::TREND_WINDOW {
            self.smooth.pop_front();
        }
        *charging = level < Self::FULL
            && self.smooth.len() == Self::TREND_WINDOW
            && self.smooth[self.smooth.len() - 1] - self.smooth[0] >= Self::RISE_TO_CHARGE;
        level
    }
}

/// The latest cached BLE reading; None until the controller has been heard from.
#[derive(Default)]
struct Cache {
    heard: bool,
    percent: i32,
    charging: bool,
    last_ok: u64,
}

/// Shared BLE-read cache: [`record_le_battery`] (the BLE batch's seam) feeds it, [`poll_armorx`]
/// reports the latest reading. One static, so the record and the poll see the same state.
static CACHE: std::sync::Mutex<Option<(Cache, Trend)>> = std::sync::Mutex::new(None);

fn poll_armorx_with(ctx: &mut PollContext, cache: &mut Cache) {
    // The 2.4 GHz dongle must be plugged in (a real Xbox Series pad on USB shares this id, which
    // only costs a scan).
    if ctx.find(DONGLE_VID, DONGLE_PID, |_| true).is_empty() {
        return; // no Bluetooth scan for everyone else
    }
    if !cache.heard {
        return;
    }
    // The dongle's "Full" is never real. 0B12 is also a real Xbox Series pad, so it is only hidden
    // once an Armor X has been heard.
    ctx.claim(DONGLE_VID, DONGLE_PID);
    if cache.last_ok == 0 || now_ms().saturating_sub(cache.last_ok) >= STALE_MS {
        return;
    }
    let mut s = DeviceStatus::default();
    s.key = "armorx".into(); // one entry even if the controller's address changes
    s.name = "Armor X Pro".into();
    s.via = "Bluetooth".into();
    s.kind = DeviceKind::Gamepad;
    s.grace_sec = 1800; // its Bluetooth side is very weak (about -100 dBm), so reads drop out often
    s.percent = cache.percent;
    s.charging = cache.charging;
    ctx.out.push(s);
}

/// Records one raw 0x2A19 reading from the controller (the BLE batch's job: connect about once a
/// minute, read, close; the poll reports the latest reading). Median-smooths it and caches the
/// result; the charging guess comes from the trend, not from the reading.
#[allow(dead_code)] // seam for the BLE batch (not ported here); exercised by the tests below
pub fn record_le_battery(raw: i32) {
    let Ok(mut guard) = CACHE.lock() else { return };
    let entry = guard.get_or_insert_with(Default::default);
    let (cache, trend) = entry;
    let mut charging = false;
    cache.percent = trend.add(raw, &mut charging);
    cache.charging = charging;
    cache.heard = true;
    cache.last_ok = now_ms();
}

pub fn poll_armorx(ctx: &mut PollContext) {
    let Ok(mut guard) = CACHE.lock() else { return };
    let entry = guard.get_or_insert_with(Default::default);
    poll_armorx_with(ctx, &mut entry.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn dongle() -> HidColl {
        HidColl {
            vid: DONGLE_VID, pid: DONGLE_PID, iface: 1, path: "xbox-dongle".into(),
            caps: HidCaps::default(),
            ..Default::default()
        }
    }

    #[test]
    fn trend_smooths_jitter_with_a_median() {
        let mut t = Trend::default();
        let mut chg = false;
        // Four steady readings then a drop: the median rides out the jitter.
        for &p in &[80, 80, 81, 79] {
            assert_eq!(t.add(p, &mut chg), 80);
        }
        assert!(!chg, "steady level is not charging");
        assert_eq!(t.add(10, &mut chg), 80, "median of 80 80 81 79 10");
        assert!(!chg);
    }

    #[test]
    fn trend_charging_needs_a_sustained_rise() {
        let mut t = Trend::default();
        let mut chg = false;
        assert_eq!(t.add(50, &mut chg), 50);
        assert!(!chg, "one reading is not enough");
        assert_eq!(t.add(52, &mut chg), 51); // median of 50 52
        assert!(!chg);
        assert_eq!(t.add(54, &mut chg), 52); // median of 50 52 54
        assert!(!chg, "rise of 2 over 3 smoothed readings is below the window");
        assert_eq!(t.add(56, &mut chg), 53); // smooth 50 51 52 53: window full, rise 3
        assert!(chg, "sustained rise: charging");
    }

    #[test]
    fn trend_never_charges_at_full() {
        let mut t = Trend::default();
        let mut chg = false;
        for &p in &[99, 99, 99, 99, 99] {
            assert_eq!(t.add(p, &mut chg), 99);
            assert!(!chg, "at or above 99 is never charging");
        }
    }

    #[test]
    fn poll_reports_cached_reading_when_dongle_present() {
        let mut cache = Cache { heard: true, percent: 66, charging: true, last_ok: now_ms() };
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(dongle(), &mut io);
        poll_armorx_with(&mut ctx, &mut cache);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "armorx");
        assert_eq!(s.name, "Armor X Pro");
        assert_eq!(s.via, "Bluetooth");
        assert_eq!(s.kind, DeviceKind::Gamepad);
        assert_eq!(s.percent, 66);
        assert!(s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(DONGLE_VID, DONGLE_PID), "the fake Xbox dongle is hidden");
    }

    #[test]
    fn no_dongle_no_scan() {
        let mut cache = Cache { heard: true, percent: 66, charging: false, last_ok: now_ms() };
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(dongle(), &mut io);
        ctx.colls.clear(); // no 045E:0B12 present
        poll_armorx_with(&mut ctx, &mut cache);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(DONGLE_VID, DONGLE_PID));
    }

    #[test]
    fn stale_reading_is_not_reported() {
        let mut cache = Cache { heard: true, percent: 66, charging: false,
                                 last_ok: now_ms().saturating_sub(STALE_MS + 1) };
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(dongle(), &mut io);
        poll_armorx_with(&mut ctx, &mut cache);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(DONGLE_VID, DONGLE_PID), "still claimed: the controller was heard from");
    }

    #[test]
    fn record_le_battery_feeds_the_poll() {
        // The seam: the BLE batch records raw readings, the poll reports the latest cached one.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(dongle(), &mut io);
        record_le_battery(70);
        poll_armorx(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "armorx");
        assert_eq!(s.percent, 70);
        assert!(!s.charging, "one reading is not a sustained rise");
    }
}