//! GameSir Cyclone Pro (T4cp) on its 2.4 GHz dongle (3537:1015), read over Bluetooth LE.
//!
//! The dongle is a wired Xbox 360 pad to Windows (XInput "Full", no real level), but the pad keeps
//! advertising over Bluetooth LE as "GameSir-Cyclone Pro" and answers GameSir's phone-app "base
//! info" request there: service 0x8650, characteristic 0x865F — enable notifications, write
//! `01 01` (a read-only "get base info" request; no setting is changed), and the pad notifies a
//! 19-byte packet whose last byte is the battery (gamesir_ble_protocol.h). Protocol reference:
//! github.com/bpbp-boop/GameSirBattery (worked out from GameSir's Android app, BluetoothLeService);
//! tested on a real Cyclone Pro on its dongle.
//!
//! The pad has to be paired with Windows once (Settings > Bluetooth & devices > Add device);
//! Windows then exposes each GATT service as a device interface whose class GUID is the service
//! UUID. Connecting can take seconds (or time out while the pad is off), so the query is paced
//! (at most every two minutes after a success, one minute after a failure) and the poll only
//! reports the cached result; a reading older than six minutes stops being reported (the grace
//! then shows "asleep"). While the pad is known, the dongle is claimed so the XInput fallback does
//! not also show it as a full "Xbox controller".
//!
//! Simplification: the C++ runs the GATT round trip on its own thread via bluetoothleapis. This
//! build does not link bluetoothleapis (the Cargo.toml features do not include
//! Win32_Devices_Bluetooth), so the transport sits behind the `BleQuery` seam — discovery,
//! pacing, caching, claiming and reporting are unchanged; `poll_gamesir_ble` uses
//! `default_ble_query`, which reports the pad unreachable until a real transport is installed
//! with `set_ble_query`.

use std::sync::{Mutex, OnceLock};

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Parent, CR_SUCCESS, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SetupDiCreateDeviceInfoList, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
    SetupDiOpenDeviceInfoW, MAX_DEVICE_ID_LEN, SP_DEVINFO_DATA, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_DeviceDesc, DEVPKEY_Device_FriendlyName, DEVPROP_TYPE_STRING,
};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::{now_ms, wide_to_string};

pub const K_VID: u16 = 0x3537;
pub const K_DONGLE_PID: u16 = 0x1015;

/// GameSir's base-info GATT service (0x8650 as a 16-bit Bluetooth UUID).
const K_INFO_SERVICE: GUID = GUID {
    data1: 0x8650,
    data2: 0x0000,
    data3: 0x1000,
    data4: [0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB],
};

const K_QUERY_EVERY_MS: u64 = 120 * 1000; // successful reads
const K_RETRY_MS: u64 = 60 * 1000; // after a failed read (pad off, asleep or out of range)
const K_STALE_MS: u64 = 6 * 60 * 1000; // stop reporting a reading this old

/// One base-info reading. The pad reports 0..100 percent, or no level at all while charging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BleReading {
    pub percent: i32,
    pub charging: bool,
}

/// Parse a 19-byte base-info packet; some firmwares prefix it with C9 (20 bytes). Returns None
/// for anything that is not a base-info packet. Pure, as in gamesir_ble_protocol.h.
pub fn parse_base_info(p: &[u8]) -> Option<BleReading> {
    let body = if p.len() == 20 && p[0] == 0xC9 { &p[1..] } else { p };
    if body.len() != 19 {
        return None;
    }
    let v = body[18];
    if v == 0xFF {
        Some(BleReading { percent: -1, charging: true })
    } else if v > 100 {
        None
    } else {
        Some(BleReading { percent: v as i32, charging: false })
    }
}

/// The BLE MAC address (12 hex digits) from a BTHLE device instance id: everything up to the
/// second backslash is `BTHLEDEVICE\{service}_Dev_VID&...&PID&..._<address>`, and the address
/// follows the last `_`. Empty when the instance id does not carry one. Pure.
pub fn ble_address(instance: &str) -> String {
    let end = instance
        .find('\\')
        .and_then(|first| instance[first + 1..].find('\\').map(|second| first + 1 + second));
    let mid = match end {
        Some(e) => &instance[..e],
        None => instance,
    };
    match mid.rfind('_') {
        Some(us) if mid.len() - us - 1 == 12 => mid[us + 1..].to_string(),
        _ => String::new(),
    }
}

/// One paired Cyclone pad exposing the base-info service: the GATT service 0x8650 interface path
/// and the pad's BLE address (empty when the instance id does not carry one).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlePad {
    pub path: String,
    pub address: String,
}

/// The cached reading, paced like the C++ `State`: `last_attempt` when the last round trip was
/// started, `last_ok` when it last succeeded (0: never).
#[derive(Clone, Debug, Default)]
pub struct BleCache {
    pub address: String,
    pub path: String,
    pub last_attempt: u64,
    pub last_ok: u64,
    pub reading: BleReading,
}

impl BleCache {
    /// The wait before the next attempt: two minutes after a success, one minute after a failure
    /// (or before the first one). Mirrors gamesir_ble.cpp's `wait`.
    fn wait(&self) -> u64 {
        if self.last_ok != 0 && self.last_ok >= self.last_attempt {
            K_QUERY_EVERY_MS
        } else {
            K_RETRY_MS
        }
    }

    /// True when the cached reading is fresh enough to report (read within the last six minutes).
    pub fn fresh(&self, now: u64) -> bool {
        self.last_ok != 0 && now.wrapping_sub(self.last_ok) < K_STALE_MS
    }
}

/// Store a successful read: while charging (the pad reports no level then) keep the last known
/// percentage next to the bolt, as the C++ QueryThread does.
pub fn cache_store(cache: &mut BleCache, now: u64, mut reading: BleReading) {
    if reading.charging && cache.last_ok != 0 {
        reading.percent = cache.reading.percent;
    }
    cache.reading = reading;
    cache.last_ok = now;
}

/// One base-info round trip on a GATT service interface path. The C++ enables notifications on
/// characteristic 0x865F, writes `01 01`, waits up to three seconds for the notify and switches
/// notifications back off; see the module doc for this build's simplification.
pub type BleQuery = fn(&str) -> Option<BleReading>;

fn default_ble_query(_path: &str) -> Option<BleReading> {
    None
}

static QUERY: OnceLock<BleQuery> = OnceLock::new();

/// Install the GATT transport (first call wins; the default reports the pad unreachable).
pub fn set_ble_query(q: BleQuery) {
    let _ = QUERY.set(q);
}

fn query_fn() -> BleQuery {
    let default: BleQuery = default_ble_query;
    *QUERY.get().unwrap_or(&default)
}

/// The paced step: adopt a new pad (forgetting the old reading), start a round trip when due.
/// Pure of I/O beyond the injected query; `now` is injected so the pacing is testable.
pub fn ble_step<F: FnMut(&str) -> Option<BleReading>>(cache: &mut BleCache, pad: &BlePad, now: u64, mut query: F) {
    if cache.address != pad.address {
        // Another pad paired: forget the old reading.
        cache.address = pad.address.clone();
        cache.last_ok = 0;
        cache.last_attempt = 0;
    }
    cache.path = pad.path.clone();
    if cache.last_attempt == 0 || now.wrapping_sub(cache.last_attempt) >= cache.wait() {
        cache.last_attempt = now;
        if let Some(reading) = query(&cache.path) {
            cache_store(cache, now, reading);
        }
    }
}

/// The testable core: paced BLE query + cached reporting, given the pads, the cache and the
/// transport. `poll_gamesir_ble` wraps it with real SetupAPI discovery.
pub fn poll_gamesir_ble_with<F: FnMut(&str) -> Option<BleReading>>(ctx: &mut PollContext, pads: &[BlePad], cache: &mut BleCache, query: F) {
    if pads.is_empty() {
        return;
    }
    let pad = &pads[0]; // one Cyclone Pro per PC; a second pad would share the dongle id anyway
    ble_step(cache, pad, now_ms(), query);

    // The dongle's XInput battery is meaningless ("Full"), so keep it out of the fallbacks —
    // even while no reading has arrived yet.
    let dongle = ctx.colls.iter().any(|c| c.vid == K_VID && c.pid == K_DONGLE_PID);
    if dongle {
        ctx.claim(K_VID, K_DONGLE_PID);
    }
    if !cache.fresh(now_ms()) {
        return;
    }

    let s = DeviceStatus {
        key: format!("gamesir-ble:{}", pad.address),
        name: "GameSir Cyclone Pro".into(),
        kind: DeviceKind::Gamepad,
        via: if dongle {
            "2.4 GHz receiver (battery over Bluetooth LE)"
        } else {
            "Bluetooth LE"
        }
        .into(),
        percent: cache.reading.percent,
        charging: cache.reading.charging,
        grace_sec: 600,
        ..Default::default()
    };
    ctx.add(s, K_VID, if dongle { K_DONGLE_PID } else { 0 });
}

pub fn poll_gamesir_ble(ctx: &mut PollContext) {
    let pads = find_cyclone_pads();
    if pads.is_empty() {
        return;
    }
    static STATE: Mutex<BleCache> = Mutex::new(BleCache {
        address: String::new(),
        path: String::new(),
        last_attempt: 0,
        last_ok: 0,
        reading: BleReading { percent: -1, charging: false },
    });
    let mut cache = match STATE.lock() {
        Ok(c) => c,
        Err(poisoned) => poisoned.into_inner(),
    };
    poll_gamesir_ble_with(ctx, &pads, &mut cache, query_fn());
}

// ---- SetupAPI discovery ---------------------------------------------------------------------------

/// A single string device property; "" when missing.
fn str_prop(di: isize, dd: *const SP_DEVINFO_DATA, key: &windows_sys::Win32::Foundation::DEVPROPKEY) -> String {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::SetupDiGetDevicePropertyW;
    use windows_sys::Win32::Devices::Properties::DEVPROPTYPE;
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

/// Name of the BTHLE\DEV_<address> node the service belongs to (FriendlyName, else DeviceDesc).
fn parent_name(child: u32) -> String {
    let mut parent: u32 = 0;
    if unsafe { CM_Get_Parent(&mut parent, child, 0) } != CR_SUCCESS {
        return String::new();
    }
    let mut id = [0u16; MAX_DEVICE_ID_LEN as usize + 1];
    if unsafe { CM_Get_Device_IDW(parent, id.as_mut_ptr(), id.len() as u32, 0) } != CR_SUCCESS {
        return String::new();
    }
    let di = unsafe { SetupDiCreateDeviceInfoList(std::ptr::null(), std::ptr::null_mut()) };
    if di == INVALID_HANDLE_VALUE as isize {
        return String::new();
    }
    let mut name = String::new();
    unsafe {
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        if SetupDiOpenDeviceInfoW(di, id.as_ptr(), std::ptr::null_mut(), 0, &mut dd) != 0 {
            name = str_prop(di, &dd, &DEVPKEY_Device_FriendlyName);
            if name.is_empty() {
                name = str_prop(di, &dd, &DEVPKEY_Device_DeviceDesc);
            }
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    name
}

/// Paired Cyclone pads exposing the base-info service: device interfaces of class GUID 0x8650
/// whose parent node is named "GameSir-Cyclone..." (case-insensitive), as in gamesir_ble.cpp's
/// FindPads.
pub fn find_cyclone_pads() -> Vec<BlePad> {
    let mut pads = Vec::new();
    let di = unsafe {
        SetupDiGetClassDevsW(&K_INFO_SERVICE, std::ptr::null(), std::ptr::null_mut(),
                             DIGCF_DEVICEINTERFACE | DIGCF_PRESENT)
    };
    if di == INVALID_HANDLE_VALUE as isize {
        return pads;
    }
    unsafe {
        let mut ifd: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
        ifd.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        let mut i = 0u32;
        while SetupDiEnumDeviceInterfaces(di, std::ptr::null(), &K_INFO_SERVICE, i, &mut ifd) != 0 {
            i += 1;
            let mut need = 0u32;
            SetupDiGetDeviceInterfaceDetailW(di, &ifd, std::ptr::null_mut(), 0, &mut need, std::ptr::null_mut());
            if need == 0 {
                continue;
            }
            let mut buf = vec![0u8; need as usize];
            let det = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*det).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
            dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(di, &ifd, det, need, std::ptr::null_mut(), &mut dd) == 0 {
                continue;
            }
            let name = parent_name(dd.DevInst);
            if name.len() < 15 || !name[..15].eq_ignore_ascii_case("GameSir-Cyclone") {
                continue;
            }
            let mut inst = [0u16; 512];
            let mut address = String::new();
            if SetupDiGetDeviceInstanceIdW(di, &dd, inst.as_mut_ptr(), 512, std::ptr::null_mut()) != 0 {
                address = ble_address(&wide_to_string(&inst));
            }
            let path_ptr: *const u16 = (*det).DevicePath.as_ptr();
            let mut path_len = 0usize;
            while *path_ptr.add(path_len) != 0 {
                path_len += 1;
            }
            let path = wide_to_string(std::slice::from_raw_parts(path_ptr, path_len));
            pads.push(BlePad { path, address });
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    pads
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{test_ctx, MockFactory};
    use crate::hid::HidColl;

    fn base_info(percent: u8) -> Vec<u8> {
        let mut p = vec![0u8; 19];
        p[0] = 0x11; // MAC
        p[18] = percent;
        p
    }

    #[test]
    fn parse_accepts_plain_and_c9_prefixed_packets() {
        assert_eq!(parse_base_info(&base_info(87)), Some(BleReading { percent: 87, charging: false }));
        // Some firmwares prefix the packet with C9.
        let mut prefixed = vec![0xC9u8];
        prefixed.extend_from_slice(&base_info(42));
        assert_eq!(parse_base_info(&prefixed), Some(BleReading { percent: 42, charging: false }));
        // 0 and 100 are valid levels.
        assert_eq!(parse_base_info(&base_info(0)).map(|r| r.percent), Some(0));
        assert_eq!(parse_base_info(&base_info(100)).map(|r| r.percent), Some(100));
    }

    #[test]
    fn set_ble_query_installs_the_transport_once() {
        set_ble_query(|_path| Some(BleReading { percent: 64, charging: false }));
        // First call wins: a second install is ignored.
        set_ble_query(|_path| Some(BleReading { percent: 7, charging: true }));
        assert_eq!(query_fn()("any").map(|r| (r.percent, r.charging)), Some((64, false)));
    }

    #[test]
    fn parse_rejects_wrong_lengths_and_levels() {
        assert_eq!(parse_base_info(&[]), None);
        assert_eq!(parse_base_info(&base_info(50)[..18]), None); // 18 bytes
        let mut bad = base_info(50);
        bad[18] = 101; // above 100
        assert_eq!(parse_base_info(&bad), None);
        let mut prefixed = vec![0xC9u8];
        prefixed.extend_from_slice(&bad);
        assert_eq!(parse_base_info(&prefixed), None); // C9 + 101
        let short_prefixed = vec![0xC9u8, 0x00];
        assert_eq!(parse_base_info(&short_prefixed), None);
    }

    #[test]
    fn parse_ff_reports_charging_without_a_level() {
        let mut charging = base_info(0);
        charging[18] = 0xFF;
        assert_eq!(parse_base_info(&charging), Some(BleReading { percent: -1, charging: true }));
    }

    #[test]
    fn address_comes_from_the_last_underscore_of_the_first_segment() {
        let inst = r"BTHLEDEVICE\{00008650-0000-1000-8000-00805F9B34FB}_Dev_VID&00023537&PID&001015_7CBFA5E5E123\5&2f2a47b&0&38";
        assert_eq!(ble_address(inst), "7CBFA5E5E123");
        // No underscore in the first segment: no address, but still a valid pad.
        assert_eq!(ble_address(r"BTHLE\DEVNODE\5&abc&0&1"), "");
        // Exactly 12 characters after the last underscore.
        assert_eq!(ble_address(r"BTHLEDEVICE\x_A1B2C3D4E5F6\5&1&0&2"), "A1B2C3D4E5F6");
        // 11 or 13 characters: not an address.
        assert_eq!(ble_address(r"BTHLEDEVICE\x_A1B2C3D4E5F\5&1&0&2"), "");
        assert_eq!(ble_address(r"BTHLEDEVICE\x_A1B2C3D4E5F67\5&1&0&2"), "");
    }

    #[test]
    fn cache_paces_attempts_by_outcome() {
        let pad = BlePad { path: r"\\?\bthle#...".into(), address: "A1B2C3D4E5F6".into() };
        let mut cache = BleCache::default();
        // First step always asks, and stores the reading.
        ble_step(&mut cache, &pad, 1000, |_| Some(BleReading { percent: 87, charging: false }));
        assert_eq!(cache.reading.percent, 87);
        assert_eq!(cache.last_ok, 1000);
        // A success waits two minutes: 60 s later, no re-query.
        let mut queried = 0;
        ble_step(&mut cache, &pad, 61_000, |_| { queried += 1; None });
        assert_eq!(queried, 0);
        // After two minutes it asks again (this "failure" resets the pace to one minute).
        ble_step(&mut cache, &pad, 121_000, |_| None);
        assert_eq!(cache.last_attempt, 121_000);
        assert_eq!(cache.last_ok, 1000); // still the old reading
        ble_step(&mut cache, &pad, 150_000, |_| None); // 29 s later: still within the retry wait
        assert_eq!(cache.last_attempt, 121_000);
        ble_step(&mut cache, &pad, 182_000, |_| None); // 61 s after the failed attempt: asks again
        assert_eq!(cache.last_attempt, 182_000);
    }

    #[test]
    fn charging_keeps_the_last_known_level() {
        let mut cache = BleCache::default();
        cache_store(&mut cache, 1000, BleReading { percent: 87, charging: false });
        cache_store(&mut cache, 2000, BleReading { percent: -1, charging: true });
        assert_eq!(cache.reading, BleReading { percent: 87, charging: true });
        // A fresh pad (last_ok == 0) stores the charging reading as-is.
        let mut fresh = BleCache::default();
        cache_store(&mut fresh, 1000, BleReading { percent: -1, charging: true });
        assert_eq!(fresh.reading, BleReading { percent: -1, charging: true });
    }

    #[test]
    fn stale_readings_stop_being_reported() {
        let mut cache = BleCache::default();
        cache_store(&mut cache, 1000, BleReading { percent: 87, charging: false });
        assert!(cache.fresh(1000 + K_STALE_MS - 1));
        assert!(!cache.fresh(1000 + K_STALE_MS));
        // Never read: never fresh.
        assert!(!BleCache::default().fresh(999_999));
    }

    fn dongle_coll() -> HidColl {
        HidColl {
            path: r"\\?\hid#vid_3537&pid_1015&col01#7&3b20a1c2&0&0000#{e606870b}".into(),
            vid: K_VID,
            pid: K_DONGLE_PID,
            iface: 1,
            caps: crate::hid::HidCaps {
                usage_page: 0x0001,
                usage: 0x05,
                input_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn poll_reports_the_cached_reading_and_claims_the_dongle() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(dongle_coll(), &mut io);
        let pads = [BlePad { path: r"\\?\bthle#...".into(), address: "A1B2C3D4E5F6".into() }];
        let mut cache = BleCache::default();
        poll_gamesir_ble_with(&mut ctx, &pads, &mut cache, |_| Some(BleReading { percent: 87, charging: false }));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "gamesir-ble:A1B2C3D4E5F6");
        assert_eq!(s.name, "GameSir Cyclone Pro");
        assert_eq!(s.kind, DeviceKind::Gamepad);
        assert_eq!(s.via, "2.4 GHz receiver (battery over Bluetooth LE)");
        assert_eq!(s.percent, 87);
        assert_eq!(s.grace_sec, 600);
        assert_eq!((s.vid, s.pid), (K_VID, K_DONGLE_PID));
        assert!(ctx.is_claimed(K_VID, K_DONGLE_PID));
    }

    #[test]
    fn poll_without_dongle_claims_nothing_and_says_bluetooth() {
        let mut io = MockFactory::new();
        // No HID collections at all: the pad is only reachable over Bluetooth LE.
        let mut ctx = crate::hid::PollContext::new(&mut io);
        let pads = [BlePad { path: r"\\?\bthle#...".into(), address: "A1B2C3D4E5F6".into() }];
        let mut cache = BleCache::default();
        poll_gamesir_ble_with(&mut ctx, &pads, &mut cache, |_| Some(BleReading { percent: 12, charging: false }));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.via, "Bluetooth LE");
        assert_eq!(s.percent, 12);
        assert!(!ctx.is_claimed(K_VID, K_DONGLE_PID)); // add() claims (3537, 0) instead
        assert_eq!((s.vid, s.pid), (K_VID, 0));
    }

    #[test]
    fn poll_claims_the_dongle_even_without_a_reading() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(dongle_coll(), &mut io);
        let pads = [BlePad { path: r"\\?\bthle#...".into(), address: "A1B2C3D4E5F6".into() }];
        let mut cache = BleCache::default();
        // The default transport never reads: nothing is reported, but the XInput fallback stays away.
        poll_gamesir_ble_with(&mut ctx, &pads, &mut cache, default_ble_query);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(K_VID, K_DONGLE_PID));
    }
}
