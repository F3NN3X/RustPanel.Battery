//! Logitech G435 on its Jieli LIGHTSPEED receiver (4C4A:4155), which has no readable battery
//! level (Rpbattery PR #632). The headset's real level is only known over Bluetooth (Windows
//! keeps the Hands-Free battery level of the paired G435); that reading is the reference, and
//! while the headset is in use over the receiver the estimate drops by a discharge rate learned
//! from successive Bluetooth readings (g435_estimate.h).
//!
//! No HID I/O: the driver watches the receiver's presence, reads the paired headset's Bluetooth
//! state through SetupAPI device properties (the same nodes poll_bluetooth reads), and reports
//! the estimate as "~XX%" — kept out of the history and low-battery alerts — or, before the first
//! Bluetooth calibration, a note to connect over Bluetooth once.
//!
//! Simplifications versus the C++ driver: the learned state lives in memory (the C++ persists it
//! to HKCU\Software\Rpbattery\G435 so it survives restarts), and the "in use over the receiver"
//! check treats "not connected over Bluetooth" as in use (the C++ samples the G435's USB audio
//! endpoints through WASAPI, which this build does not link).

use std::cell::RefCell;

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_ALLCLASSES, DIGCF_PRESENT, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW, SP_DEVINFO_DATA,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_ContainerId, DEVPKEY_Device_FriendlyName, DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_BYTE,
    DEVPROP_TYPE_GUID, DEVPROP_TYPE_STRING, DEVPROPTYPE,
};
use windows_sys::Win32::Foundation::{DEVPROPKEY, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Com::StringFromGUID2;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::{now_ms, to_wide, wide_to_string};

const K_VID: u16 = 0x4C4A;
const K_PID: u16 = 0x4155;

// DEVPKEY_Device_BatteryLevel {104EA319-6EE2-4701-BD47-8DDBF425BBE5}, 2 (DEVPROP_TYPE_BYTE, 0..100)
const K_BATTERY_LEVEL: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID {
        data1: 0x104EA319, data2: 0x6EE2, data3: 0x4701,
        data4: [0xBD, 0x47, 0x8D, 0xDB, 0xF4, 0x25, 0xBB, 0xE5],
    },
    pid: 2,
};
// DEVPKEY_Device_IsConnected {83DA6326-97A6-4088-9453-A1923F573B29}, 15 (DEVPROP_TYPE_BOOLEAN)
const K_IS_CONNECTED: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID {
        data1: 0x83DA6326, data2: 0x97A6, data3: 0x4088,
        data4: [0x94, 0x53, 0xA1, 0x92, 0x3F, 0x57, 0x3B, 0x29],
    },
    pid: 15,
};

// ---- the estimate (g435_estimate.h) -----------------------------------------------------------------

const MAX_STEP_SEC: u64 = 300; // a longer gap between polls is not counted as use
const MIN_LEARN_SEC: u64 = 30 * 60; // use needed between two readings to learn a rate
const MIN_RATE_MILLI: i32 = 1000;
const MAX_RATE_MILLI: i32 = 50000; // 1 .. 50 % per hour, in thousandths

/// The learned state: the last Bluetooth reading, the use accumulated over the receiver since
/// then, and the smoothed drain rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EstimateState {
    pub last_real: i32,   // last Bluetooth reading, 0..100 (-1: never calibrated)
    pub usage_sec: u64,   // use over the receiver since that reading
    pub last_tick: u64,   // seconds; when usage was last accumulated
    pub rate_milli: i32,  // learned drain, thousandths of a percent per hour (0: not yet)
}

impl Default for EstimateState {
    fn default() -> Self {
        // -1 marks "never calibrated", the C++ State's default (lastReal = -1).
        Self { last_real: -1, usage_sec: 0, last_tick: 0, rate_milli: 0 }
    }
}

/// A Bluetooth reading. Returns true when the state changed.
pub fn record_reading(st: &mut EstimateState, pct: i32) -> bool {
    if pct < 0 || pct > 100 || pct == st.last_real {
        return false;
    }
    if st.last_real >= 0 && pct < st.last_real && st.usage_sec >= MIN_LEARN_SEC {
        let rate = (((st.last_real - pct) as f64) * 1000.0 * 3600.0 / (st.usage_sec as f64)) as i32;
        let rate = rate.clamp(MIN_RATE_MILLI, MAX_RATE_MILLI);
        // Smooth over readings.
        st.rate_milli = if st.rate_milli != 0 {
            (st.rate_milli * 7 + rate * 3) / 10
        } else {
            rate
        };
    }
    st.last_real = pct;
    st.usage_sec = 0;
    true
}

/// Called on every poll; counts the time since the last call as use only when `in_use`.
pub fn accumulate(st: &mut EstimateState, in_use: bool, now_sec: u64) -> bool {
    let mut changed = false;
    if in_use && st.last_tick != 0 && now_sec > st.last_tick {
        st.usage_sec += (now_sec - st.last_tick).min(MAX_STEP_SEC);
        changed = true;
    }
    if st.last_tick != now_sec {
        st.last_tick = now_sec;
        changed = true;
    }
    changed
}

/// The estimate to show: -1 before the first Bluetooth reading, else 1..100.
pub fn estimate(st: &EstimateState) -> i32 {
    if st.last_real < 0 {
        return -1;
    }
    if st.rate_milli == 0 {
        return st.last_real; // one reading: shown as the reference
    }
    let drop = ((st.usage_sec as f64) / 3600.0 * (st.rate_milli as f64) / 1000.0) as i32;
    (st.last_real - drop).clamp(1, 100)
}

/// "g435" as a whole word, so no other device is taken for the headset.
pub fn is_g435_name(name: &str) -> bool {
    let low = name.to_lowercase();
    let b: Vec<char> = low.chars().collect();
    let mut pos = 0;
    while let Some(found) = low[pos..].find("g435") {
        let at = pos + found;
        let left = at == 0 || !b[at - 1].is_alphanumeric();
        let right = at + 4 >= b.len() || !b[at + 4].is_alphanumeric();
        if left && right {
            return true;
        }
        pos = at + 4;
    }
    false
}

// ---- the paired headset's Bluetooth state -------------------------------------------------------------

/// The paired G435's Bluetooth state, from the BTHENUM nodes of its device container.
#[derive(Clone, Copy, Debug, Default)]
struct Bluetooth {
    connected: bool,
    percent: i32, // -1: unknown
}

struct Container {
    g435: bool,
    connected: bool,
    hfp: i32,
    other: i32,
}

impl Default for Container {
    fn default() -> Self {
        Self { g435: false, connected: false, hfp: -1, other: -1 }
    }
}

fn str_prop(di: isize, dd: *const SP_DEVINFO_DATA, key: &DEVPROPKEY) -> String {
    let mut t: DEVPROPTYPE = 0;
    let mut buf = [0u16; 256];
    unsafe {
        if SetupDiGetDevicePropertyW(di, dd, key, &mut t, buf.as_mut_ptr() as *mut u8,
                                     (buf.len() * 2 - 2) as u32, std::ptr::null_mut(), 0) != 0
            && t == DEVPROP_TYPE_STRING
        {
            return wide_to_string(&buf);
        }
    }
    String::new()
}

fn query_bluetooth() -> Bluetooth {
    let mut out = Bluetooth { connected: false, percent: -1 };
    let di = unsafe {
        SetupDiGetClassDevsW(std::ptr::null(), to_wide("BTHENUM").as_ptr(), std::ptr::null_mut(),
                             DIGCF_ALLCLASSES | DIGCF_PRESENT)
    };
    if di == INVALID_HANDLE_VALUE as isize {
        return out;
    }
    let mut containers: std::collections::BTreeMap<String, Container> = std::collections::BTreeMap::new();
    unsafe {
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut i = 0u32;
        while SetupDiEnumDeviceInfo(di, i, &mut dd) != 0 {
            i += 1;
            let mut inst = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(di, &dd, inst.as_mut_ptr(), 512, std::ptr::null_mut()) == 0 {
                continue;
            }
            let inst = wide_to_string(&inst);
            let mut t: DEVPROPTYPE = 0;
            let mut g: GUID = std::mem::zeroed();
            if SetupDiGetDevicePropertyW(di, &dd, &DEVPKEY_Device_ContainerId, &mut t,
                                         &mut g as *mut GUID as *mut u8,
                                         std::mem::size_of::<GUID>() as u32,
                                         std::ptr::null_mut(), 0) == 0
                || t != DEVPROP_TYPE_GUID
            {
                continue;
            }
            let mut cid = [0u16; 64];
            StringFromGUID2(&g, cid.as_mut_ptr(), 64);
            let cid = wide_to_string(&cid);
            let low = inst.to_lowercase();
            {
                let c = containers.entry(cid).or_default();
                if !str_prop(di, &dd, &DEVPKEY_Device_FriendlyName).is_empty() {
                    let name = str_prop(di, &dd, &DEVPKEY_Device_FriendlyName);
                    if is_g435_name(&name) {
                        c.g435 = true;
                    }
                }
                if low.starts_with("bthenum\\dev_") {
                    let mut conn: u32 = 0;
                    if SetupDiGetDevicePropertyW(di, &dd, &K_IS_CONNECTED, &mut t,
                                                 &mut conn as *mut u32 as *mut u8, 4,
                                                 std::ptr::null_mut(), 0) != 0
                        && t == DEVPROP_TYPE_BOOLEAN
                    {
                        c.connected = conn != 0;
                    }
                }
                let mut pct: u8 = 0xFF;
                if SetupDiGetDevicePropertyW(di, &dd, &K_BATTERY_LEVEL, &mut t,
                                             &mut pct as *mut u8, 1, std::ptr::null_mut(), 0) != 0
                    && t == DEVPROP_TYPE_BYTE
                    && pct <= 100
                {
                    // The Hands-Free Audio Gateway node ({0000111E-...}) carries the headset's own report.
                    if low.contains("{0000111e-0000-1000-8000-00805f9b34fb}") {
                        c.hfp = pct as i32;
                    } else if c.other < 0 {
                        c.other = pct as i32;
                    }
                }
            }
            dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    for c in containers.values() {
        if !c.g435 {
            continue;
        }
        let b = Bluetooth { connected: c.connected, percent: if c.hfp >= 0 { c.hfp } else { c.other } };
        if b.connected || out.percent < 0 {
            out = b;
        }
        if b.connected {
            break;
        }
    }
    out
}

// ---- the poll -----------------------------------------------------------------------------------------

thread_local! {
    /// In-memory learned state (the C++ persists it to the registry; see the module doc).
    static STATE: RefCell<EstimateState> = RefCell::new(EstimateState::default());
}

pub fn poll_logitech_g435_jieli(ctx: &mut PollContext) {
    if ctx.is_claimed(K_VID, K_PID) {
        return;
    }
    let present = ctx.colls.iter().any(|c| c.vid == K_VID && c.pid == K_PID);
    if !present {
        return;
    }
    ctx.claim(K_VID, K_PID);

    let mut st = STATE.with(|s| s.borrow().clone());
    let mut dirty = false;
    let bt = query_bluetooth();
    if bt.percent >= 0 {
        dirty |= record_reading(&mut st, bt.percent);
    }
    let now = now_ms() / 1000;
    // Simplification: "in use over the receiver" is "not connected over Bluetooth" (the C++
    // samples the USB audio endpoints; see the module doc).
    let in_use = !bt.connected;
    dirty |= accumulate(&mut st, in_use, now);
    if dirty {
        STATE.with(|s| *s.borrow_mut() = st);
    }
    if bt.connected || !in_use {
        // On Bluetooth (reported there), or off / idle behind the receiver.
        return;
    }

    let pct = estimate(&st);
    let mut s = DeviceStatus {
        key: "g435:jieli".into(),
        name: "Logitech G435".into(),
        kind: DeviceKind::Headset,
        via: "LIGHTSPEED".into(),
        vid: 0x046D, // shown as the Logitech headset, though the receiver is Jieli's
        ..Default::default()
    };
    if pct >= 0 {
        // An estimate, not a reading: shown as "~XX%" and kept out of the history and
        // low-battery alerts.
        s.level_text = format!("~{}%", pct);
        s.detail = if st.rate_milli != 0 {
            format!("Estimated from use since the last Bluetooth reading ({}%)", st.last_real)
        } else {
            "Last Bluetooth reading".into()
        };
    } else {
        s.note = "Connect the headset over Bluetooth once to calibrate the estimate".into();
    }
    ctx.out.push(s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{test_ctx, MockFactory};
    use crate::hid::{HidCaps, HidColl};

    fn receiver_coll() -> HidColl {
        HidColl {
            path: r"\\?\hid#vid_4c4a&pid_4155&col01#7&3b20a1c2&0&0000#{e606870b}".into(),
            vid: K_VID,
            pid: K_PID,
            iface: 1,
            caps: HidCaps {
                usage_page: 0x0001,
                usage: 0x0002,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn first_reading_calibrates_without_learning_a_rate() {
        let mut st = EstimateState::default();
        assert!(record_reading(&mut st, 80));
        assert_eq!(st.last_real, 80);
        assert_eq!(st.usage_sec, 0);
        assert_eq!(st.rate_milli, 0);
        // The same level again changes nothing.
        assert!(!record_reading(&mut st, 80));
        // Out-of-range readings are ignored.
        assert!(!record_reading(&mut st, -1));
        assert!(!record_reading(&mut st, 101));
    }

    #[test]
    fn a_rate_is_learned_only_after_enough_use() {
        let mut st = EstimateState::default();
        record_reading(&mut st, 80);
        // 30 minutes of use, in poll-sized steps.
        let mut t = 1000;
        accumulate(&mut st, true, t); // first call only stamps last_tick
        for _ in 0..6 {
            t += 300;
            accumulate(&mut st, true, t);
        }
        assert_eq!(st.usage_sec, 1800); // = MIN_LEARN_SEC
        // A drop of 30 points over 30 min = 60 %/h, clamped to the 50 %/h ceiling.
        assert!(record_reading(&mut st, 50));
        assert_eq!(st.rate_milli, MAX_RATE_MILLI);
        assert_eq!(st.usage_sec, 0);
        // The next learning smooths over the first: (50000*7 + new*3)/10.
        let mut t2 = t;
        for _ in 0..6 {
            t2 += 300;
            accumulate(&mut st, true, t2);
        }
        assert!(record_reading(&mut st, 20)); // 30 points in 30 min again -> 60000 -> clamp 50000
        assert_eq!(st.rate_milli, (50000 * 7 + 50000 * 3) / 10);
        // A rise does not learn a rate.
        let mut st2 = EstimateState::default();
        record_reading(&mut st2, 50);
        let mut t3 = 0;
        for _ in 0..6 {
            t3 += 300;
            accumulate(&mut st2, true, t3);
        }
        assert!(record_reading(&mut st2, 90));
        assert_eq!(st2.rate_milli, 0);
    }

    #[test]
    fn accumulate_caps_each_step_and_ignores_idle_time() {
        let mut st = EstimateState::default();
        st.last_real = 80;
        assert!(accumulate(&mut st, true, 5000)); // first call only stamps the tick, no use yet
        assert_eq!(st.usage_sec, 0);
        assert!(accumulate(&mut st, true, 5000 + 3600)); // an hour away: capped at 300 s
        assert_eq!(st.usage_sec, MAX_STEP_SEC);
        // Idle time counts as no use, but the tick is still stamped.
        assert!(accumulate(&mut st, false, 5000 + 3600 + 60));
        assert_eq!(st.usage_sec, MAX_STEP_SEC);
        // The same tick again: nothing at all changed.
        assert!(!accumulate(&mut st, true, 5000 + 3600 + 60));
        assert_eq!(st.usage_sec, MAX_STEP_SEC);
    }

    #[test]
    fn estimate_falls_with_learned_use() {
        // Before the first Bluetooth reading: unknown.
        assert_eq!(estimate(&EstimateState::default()), -1);
        // One reading, no rate: shown as the reference.
        let st = EstimateState { last_real: 80, ..Default::default() };
        assert_eq!(estimate(&st), 80);
        // 10 %/h over an hour: 80 - 10.
        let st = EstimateState { last_real: 80, usage_sec: 3600, rate_milli: 10_000, ..Default::default() };
        assert_eq!(estimate(&st), 70);
        // Clamped at the floor.
        let st = EstimateState { last_real: 5, usage_sec: 36_000, rate_milli: 50_000, ..Default::default() };
        assert_eq!(estimate(&st), 1);
    }

    #[test]
    fn g435_matches_whole_word_only() {
        assert!(is_g435_name("Logitech G435"));
        assert!(is_g435_name("G435 Wireless Headset"));
        assert!(is_g435_name("headphones (g435)"));
        assert!(!is_g435_name("myG435x")); // not whole-word
        assert!(!is_g435_name("G4350")); // digit follows
        assert!(!is_g435_name("Soundbar X"));
    }

    #[test]
    fn poll_claims_the_receiver_and_reports_the_estimate() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(receiver_coll(), &mut io);
        poll_logitech_g435_jieli(&mut ctx);
        // Fresh state and no paired G435 over Bluetooth: the note asks for one calibration.
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "g435:jieli");
        assert_eq!(s.name, "Logitech G435");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "LIGHTSPEED");
        assert_eq!(s.vid, 0x046D); // shown as Logitech though the receiver is 4C4A
        assert_eq!(s.pid, 0);
        assert_eq!(s.percent, -1);
        assert_eq!(s.note, "Connect the headset over Bluetooth once to calibrate the estimate");
        assert!(ctx.is_claimed(K_VID, K_PID));
        // A second poll with the same receiver claims nothing new and stays quiet about HID.
        let mut ctx2 = test_ctx(receiver_coll(), &mut io);
        poll_logitech_g435_jieli(&mut ctx2);
        assert_eq!(ctx2.out.len(), 1);
    }

    #[test]
    fn poll_without_the_receiver_is_quiet() {
        let mut io = MockFactory::new();
        let mut ctx = crate::hid::PollContext::new(&mut io);
        poll_logitech_g435_jieli(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(K_VID, K_PID));
    }
}
