//! Auto-detect pass: reads devices no vendor driver knows when one of their HID collections has
//! exactly the layout of a protocol family that several vendors share. It runs after every vendor
//! driver and the generic fallbacks, and uses each family's battery reader from the driver that owns
//! the protocol (port of src/drivers/autodetect.cpp + autodetect_policy.h).
//!
//! Families (exact collection layout -> query):
//!   Compx          FF02:0002, 17-byte in/out   -> report 08 link + battery, checksummed (kysona.cpp)
//!   Raigor         FFB5:0001, 8-byte in/out    -> report B5 status page (raigor.cpp)
//!   Nordic status  FFA0:0001, feature only     -> feature 05 command 15 (sprime.cpp, Ninjutso)
//!   BLK            FF90:0001, 64/65-byte in/out, no feature -> report 55 command 65 (mchose_v9pro.cpp,
//!                  aula_headset.cpp)
//!   Airoha RACE    FF13:0001, 62-byte in/out  -> RACE get battery (endorfy.cpp, AKG, Audeze, Turtle Beach)
//!   EVision        FF1C:0092, 64-byte in/out  -> report 04 type 1A battery with echoed id (endorfy.cpp,
//!                  ATK, VGN, Redragon, Ajazz, AULA keyboards)
//!   XIBERIA        FF90/FF82:0001, 64-byte in/out, VID 36F9 only -> 55 65 00, then 55 10 01 (headset_chips.cpp)
//!   NuPhy          0001:0000, 65-byte in/out, VID 19F5 only -> report 0 55 05 00 21 01 20 (nuphy.cpp)
//!   Launcher       FF0A:0001, 65-byte in/out    -> Darmoshark frame 41 00 81 01, Keychron 4K fallback
//!   CBMouse        FF02:0000, 33-byte in/out    -> report 0 30 00 01, then 0 10 (aula.cpp)
//!   ATK Holtek     FF10:0001, 65/65, feature 9  -> feature 0 command 82 GetConfigData (atk_bitmouse.cpp)
//!   ICARUS         FFB2:0001, 64-byte in/out    -> SetOutputAndRead 06 05 (pressplay_icarus.cpp)
//!   Sinowealth     FF00:0001 iface 1, feature 8 only -> feature 05 commands 80/90 (sinowealth_receiver.cpp)
//!   ATK BitMouse   FF05:0001, 64-byte in/out    -> report 08 command 07 level, 0F charging (atk_bitmouse.cpp)
//!   Semico         FF02:0002 iface 0, 65-byte in/out -> report 0 AA 55 CC 33 0E status (semico.cpp)
//!   Telink         008C:0001, 33/33 in/out, 1001-byte feature -> feature 51 command 06 (machenike.cpp,
//!                  Keychron 1K, Darmoshark)
//!   YJX mouse      FF01:0010, 65-byte in/out   -> report 0 55 30 A5 frame (mchose_g3.cpp, AJAZZ AJ139,
//!                  VGN Yongjiaxin)
//!   DriverCore     FFFF:0000, 65-byte feature only -> feature 0 command 83 (lamzu.cpp, Glorious, WLMouse,
//!                  Arbiter, Hitscan, G-Wolves; Rongyuan's FFFF:0002 is a different protocol)
//!
//! Every query is a read, but a device of another protocol could still take a foreign frame badly,
//! so the pass is narrow on purpose:
//!   * only products no driver claimed and no other entry shows (Bluetooth, a second id);
//!   * only exact layouts, never "a vendor page of at least N bytes";
//!   * never a product whose name says bootloader or firmware updater (autodetect_policy.h);
//!   * never a product a driver already looked up this poll (PollContext::looked_up);
//!   * Compx and Semico skip products their vendor's software assigns to another protocol
//!     (kysona_not_compx.h, ported locally below);
//!   * a product that never answered is asked less and less often, and one that answered a family
//!     is asked with that family only (Memory, kept in memory for the session).
//!
//! Off by default: the pass sends family queries to devices no driver knows, so the user turns it on
//! with `set_auto_detect_enabled`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Mutex;

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiCreateDeviceInfoList, SetupDiDestroyDeviceInfoList, SetupDiGetDeviceInterfaceDetailW,
    SetupDiGetDevicePropertyW, SetupDiOpenDeviceInterfaceW, SP_DEVINFO_DATA,
    SP_DEVICE_INTERFACE_DATA,
};
use windows_sys::Win32::Devices::Properties::{DEVPKEY_Device_ContainerId, DEVPROP_TYPE_GUID, DEVPROPTYPE};
use windows_sys::Win32::System::Com::StringFromGUID2;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, hid_product, kind_from_collections, HidColl, HidIo, PollContext};
use crate::win::{now_ms, sleep_ms, to_wide, wide_to_string};

use crate::drivers::{mchose_v9pro, mchose_v9pro::BlkReply, nuphy, pressplay_icarus, raigor, semico, shared};

// ---- autodetect_policy.h: rules that need no hardware ------------------------------------------------

/// Products that never get a family query: known to misbehave on a foreign frame, or a whole vendor
/// whose devices other drivers already handle carefully (autodetect_policy.h NeverProbe).
fn never_probe(vid: u16, pid: u16) -> bool {
    if vid == 0x054C || vid == 0x045E || vid == 0x057E {
        return true;
    }
    matches!(
        (vid, pid),
        (0x0ECB, 0x20D9) | (0x03F0, 0x0D93) | (0x3554, 0xFA09) | (0x3554, 0xFB40) | (0x1915, 0xAC0B)
    )
}

/// A bootloader or firmware updater must never get a battery query: a frame meant for the running
/// firmware can mean "erase" or "jump" to a loader there.
fn looks_like_bootloader(name: &str) -> bool {
    let lower = name.to_lowercase();
    for part in ["boot", "dfu", "firmware", "upgrade", "updater"] {
        if lower.contains(part) {
            return true;
        }
    }
    // Short words only as whole words: "isp" is also inside "display".
    for word in ["isp", "ota"] {
        let bytes = lower.as_bytes();
        let wb = word.as_bytes();
        let mut from = 0;
        while let Some(pos) = lower[from..].find(word) {
            let at = from + pos;
            let left = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
            let right = at + wb.len() >= bytes.len() || !bytes[at + wb.len()].is_ascii_alphanumeric();
            if left && right {
                return true;
            }
            from = at + wb.len();
        }
    }
    false
}

/// One family's query on one product, e.g. "compx:3738:00B0" (autodetect_policy.h Key).
fn family_key(family: &str, vid: u16, pid: u16) -> String {
    format!("{family}:{:04X}:{:04X}", vid, pid)
}

/// What the pass has learned this session. Confirmations are kept so an app restart within the
/// session remembers a device's family; misses ramp the same way (the next two polls, then 5, 10
/// and 20 minutes); after that, one that never answered is asked once an hour and one that answered
/// without a level every 20 minutes, for the rest of the session. A product that disappears and
/// comes back (replug) keeps its misses and back-off; only its pacing resets.
struct Memory {
    entries: BTreeMap<String, Entry>,
}

struct Entry {
    confirmed: bool,
    misses: u32,
    next_try: u64,
    last_ask: u64,
}

impl Default for Memory {
    fn default() -> Self {
        Self { entries: BTreeMap::new() }
    }
}

impl Memory {
    fn should_try(&self, key: &str, now: u64) -> bool {
        match self.entries.get(key) {
            None => true,
            Some(e) => e.confirmed || now >= e.next_try,
        }
    }

    /// True when this family was asked less than `interval` seconds ago (per-family pacing).
    fn asked_recently(&self, key: &str, now: u64, interval: u64) -> bool {
        matches!(&self.entries.get(key), Some(e) if e.last_ask != 0 && now - e.last_ask < interval)
    }

    fn confirmed(&self, key: &str) -> bool {
        matches!(&self.entries.get(key), Some(e) if e.confirmed)
    }

    fn record(&mut self, key: &str, answered: bool, now: u64, keep_trying: bool) {
        let entry = self.entries.entry(key.to_string()).or_insert_with(|| Entry {
            confirmed: false,
            misses: 0,
            next_try: 0,
            last_ask: 0,
        });
        entry.last_ask = now;
        if entry.confirmed {
            return; // known to speak this family, maybe only silent right now
        }
        if answered {
            *entry = Entry { confirmed: true, misses: 0, next_try: 0, last_ask: now };
        } else {
            entry.misses += 1;
            // After the sixth miss an unpinned device is asked once an hour: every frame can wake
            // it (issue #191), and one that never answered is probably not this family's, but a
            // device that was merely off at start must still be found. A product that answered
            // levellessly stays with its family and is asked every 20 minutes.
            let step = if keep_trying { entry.misses.min(5) } else { entry.misses };
            entry.next_try = now
                + if !keep_trying && entry.misses >= 6 {
                    3600
                } else {
                    Self::delay_after_misses(step)
                };
        }
    }

    /// An absent product keeps its misses and back-off, so a device that resets on a foreign frame
    /// cannot restart the cycle; only its pacing (last_ask) resets.
    fn reset_ask_time_for_absent(&mut self, present: &BTreeSet<(u16, u16)>) {
        for (key, entry) in &mut self.entries {
            let Some((vid, pid)) = key_ids(key) else { continue };
            if !present.contains(&(vid, pid)) {
                entry.last_ask = 0; // replugged: ask again right away
            }
        }
    }

    fn delay_after_misses(misses: u32) -> u64 {
        if misses <= 2 {
            0
        } else {
            300u64 << (misses - 3).min(4) // third miss: 5 minutes, then 10, 20
        }
    }
}

/// Parses the ":VID:PID" hex suffix of a family key.
fn key_ids(key: &str) -> Option<(u16, u16)> {
    let pid_colon = key.rfind(':')?;
    let vid_colon = key[..pid_colon].rfind(':')?;
    let vid = u16::from_str_radix(&key[vid_colon + 1..pid_colon], 16).ok()?;
    let pid = u16::from_str_radix(&key[pid_colon + 1..], 16).ok()?;
    Some((vid, pid))
}

/// Container id ("{...}") of the physical device an HID interface belongs to, or "" if unknown.
/// Same SetupAPI chain as generic.rs container_of: CM_Get_Device_Interface_PropertyW is missing
/// from older MinGW import libraries.
fn container_of(path: &str) -> String {
    let di = unsafe { SetupDiCreateDeviceInfoList(std::ptr::null(), std::ptr::null_mut()) };
    if di == -1 {
        return String::new(); // INVALID_HANDLE_VALUE
    }
    let mut result = String::new();
    unsafe {
        let mut ifd: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
        ifd.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut t: DEVPROPTYPE = 0;
        let mut g: GUID = std::mem::zeroed();
        let wide = to_wide(path);
        if SetupDiOpenDeviceInterfaceW(di, wide.as_ptr(), 0, &mut ifd) != 0
            && SetupDiGetDeviceInterfaceDetailW(di, &ifd, std::ptr::null_mut(), 0,
                                                std::ptr::null_mut(), &mut dd) == 0
            && dd.DevInst != 0
            && SetupDiGetDevicePropertyW(di, &dd, &DEVPKEY_Device_ContainerId, &mut t,
                                         &mut g as *mut GUID as *mut u8,
                                         std::mem::size_of::<GUID>() as u32,
                                         std::ptr::null_mut(), 0) != 0
            && t == DEVPROP_TYPE_GUID
        {
            let mut buf = [0u16; 64];
            StringFromGUID2(&g, buf.as_mut_ptr(), 64);
            result = wide_to_string(&buf);
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    result
}

/// Physical-device key for the skip rules: the SetupAPI container id when known, the interface
/// path itself otherwise (mock/test paths carry no container). Same as unsupported.rs.
fn container_key(path: &str) -> String {
    let c = container_of(path);
    if c.is_empty() { path.to_string() } else { c }
}

// ---- kysona_not_compx.h: products the vendor software assigns to another protocol (sorted) ------------
//
// Most entries come from the vendor's own device list, which names a protocol per product id:
//   33E4: G-Wolves HUB (XVI models = DriverCore), 3710: Pulsar HUB (keyboards),
//   373B: ATK HUB (BITMOUSE, HECHI, HOLTEK, TTGK, BOLUTEK, KTMICRO) and VGN HUB (weisheng),
//   3770: Hitscan Control (XVI SDK = DriverCore). PollKysona's own skips are listed here too,
//   so the Compx and Semico families skip them as well.
const NOT_COMPX: [u32; 191] = [
    0x33E4_0017, 0x33E4_2708, 0x33E4_2717, 0x33E4_3508, 0x33E4_3517, 0x33E4_3608, 0x33E4_3617,
    0x33E4_3708, 0x33E4_3717, 0x33E4_3808, 0x33E4_3817, 0x33E4_3908, 0x33E4_3917, 0x33E4_5308,
    0x33E4_5317, 0x33E4_5403, 0x33E4_5404, 0x33E4_5407, 0x33E4_5408, 0x33E4_5417, 0x33E4_5608,
    0x33E4_5617, 0x33E4_5703, 0x33E4_5704, 0x33E4_5707, 0x33E4_5708, 0x33E4_5717, 0x33E4_5803,
    0x33E4_5804, 0x33E4_5807, 0x33E4_5808, 0x33E4_5817, 0x33E4_5903, 0x33E4_5904, 0x33E4_5907,
    0x33E4_5908, 0x33E4_5917, 0x33E4_6808, 0x33E4_6817, 0x33E4_7203, 0x33E4_7204, 0x33E4_7704,
    0x33E4_7708, 0x33E4_7713, 0x33E4_7717, 0x33E4_7904, 0x33E4_7908, 0x33E4_7913, 0x33E4_7917,
    0x33E4_FFFF, 0x3554_FA09, 0x35BB_A009, 0x35BB_A209, 0x3710_2402, 0x3710_2403, 0x3710_2404,
    0x3710_2407, 0x3710_2408, 0x3710_2502, 0x3710_2503, 0x3710_2504, 0x3710_2506, 0x3710_2507,
    0x3710_8601, 0x3710_F003, 0x373B_1028, 0x373B_1029, 0x373B_10D8, 0x373B_10EC, 0x373B_10F0,
    0x373B_10F1, 0x373B_112D, 0x373B_1147, 0x373B_1148, 0x373B_1154, 0x373B_1155, 0x373B_1178,
    0x373B_1196, 0x373B_11CA, 0x373B_11CB, 0x373B_11DB, 0x373B_11DC, 0x373B_1203, 0x373B_1204,
    0x373B_120C, 0x373B_1211, 0x373B_1213, 0x373B_1214, 0x373B_1215, 0x373B_1216, 0x373B_1222,
    0x373B_1223, 0x373B_1224, 0x373B_123A, 0x373B_124C, 0x373B_124D, 0x373B_124F, 0x373B_1251,
    0x373B_1261, 0x373B_1262, 0x373B_1263, 0x373B_1264, 0x373B_1268, 0x373B_127B, 0x373B_1287,
    0x373B_1288, 0x373B_128F, 0x373B_1290, 0x373B_1291, 0x373B_1299, 0x373B_129A, 0x373B_129E,
    0x373B_129F, 0x373B_12A3, 0x373B_12B1, 0x373B_12CD, 0x373B_12CE, 0x373B_12D0, 0x373B_12D1,
    0x373B_12D2, 0x373B_12D3, 0x373B_12D4, 0x373B_12D5, 0x373B_12D6, 0x373B_12D8, 0x373B_12D9,
    0x373B_12DC, 0x373B_12DE, 0x373B_12E1, 0x373B_12E3, 0x373B_12EA, 0x373B_12EC, 0x373B_12F1,
    0x373B_12F5, 0x373B_1300, 0x373B_1301, 0x373B_1302, 0x373B_1304, 0x373B_1305, 0x373B_1306,
    0x373B_1307, 0x373B_1308, 0x373B_130B, 0x373B_130E, 0x373B_130F, 0x373B_1310, 0x373B_1311,
    0x373B_1312, 0x373B_1314, 0x373B_1315, 0x373B_1324, 0x373B_1331, 0x373B_1332, 0x373B_1337,
    0x373B_1338, 0x373B_133C, 0x373B_133D, 0x373B_133E, 0x373B_133F, 0x373B_1343, 0x373B_1344,
    0x373B_1345, 0x373B_1346, 0x373B_1347, 0x373B_1348, 0x373B_134B, 0x373B_134C, 0x373B_134D,
    0x373B_134E, 0x373B_134F, 0x373B_1350, 0x373B_1357, 0x373B_135B, 0x373B_135C, 0x373B_135D,
    0x373B_135E, 0x373B_1366, 0x373B_1367, 0x373B_1368, 0x373B_1369, 0x373B_1371, 0x373B_1374,
    0x373B_1375, 0x373B_2151, 0x373B_2152, 0x373B_215E, 0x3770_0136, 0x3770_0194, 0x3770_0300,
    0x3770_F101, 0x3770_F301,
];

/// The vendor's own software assigns this product to another protocol (kysona::IsNotCompx): Compx
/// and Semico skip it. Sorted table + binary search, exactly as in the C++ header.
fn is_not_compx(vid: u16, pid: u16) -> bool {
    let key = ((vid as u32) << 16) | pid as u32;
    NOT_COMPX.binary_search(&key).is_ok()
}

// ---- the family readers -------------------------------------------------------------------------------
//
// Each reader gets an open device handle (opened per the family's feature flag below) and fills a
// fresh DeviceStatus; it returns false when nothing usable answered. The frames are the ones the
// owning driver was verified against (kysona.rs, atk_bitmouse.rs, machenike.rs, endorfy.rs,
// mchose_g3.rs, sprime.rs, arbiter.rs, nuphy.rs, headset_chips.cpp) and the three reader test
// contracts (tests/launcher_reader_test.cpp, tests/cbmouse_reader_test.cpp,
// tests/holtek_reader_test.cpp).

/// Compx: 17-byte report 08, checksum 0x55 - sum(bytes 0..15); cmd 03 link, cmd 04 battery
/// (kysona.rs query). Millivolts are big-endian.
fn compx_checksum(b: &[u8]) -> u8 {
    let sum: u16 = b[..16].iter().map(|&x| x as u16).sum();
    0x55u8.wrapping_sub(sum as u8)
}

fn compx_query(d: &mut dyn HidIo, cmd: u8) -> Option<Vec<u8>> {
    let mut req = vec![0u8; 17];
    req[0] = 0x08;
    req[1] = cmd;
    req[16] = compx_checksum(&req);
    d.flush();
    if !d.write(&req, 500) {
        return None;
    }
    let end = now_ms() + 500;
    let mut r = Vec::new();
    loop {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 || d.read(&mut r, left as u32) < 17 {
            return None;
        }
        if r[0] == 0x08 && r[1] == cmd && r[16] == compx_checksum(&r) {
            return Some(r);
        }
    }
}

fn read_compx(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    let mut answered = false;
    if let Some(r) = compx_query(d, 0x03) {
        answered = true;
        s.connected = r[6] != 0;
    }
    let battery = if !answered || s.connected { compx_query(d, 0x04) } else { None };
    match battery {
        Some(r) => {
            s.connected = true;
            if r[6] <= 100 {
                s.percent = r[6] as i32;
            }
            s.charging = r[7] != 0;
            s.millivolts = ((r[8] as i32) << 8) | r[9] as i32;
            true
        }
        None => {
            // The receiver says online, the mouse did not answer: keep the last value.
            if answered && s.connected {
                s.asleep = true;
            }
            answered
        }
    }
}

/// ATK BitMouse: 64-byte report 08 `[08][checksum][72][02][00][01][cmd][01]`, checksum =
/// sum(bytes 2..64) & 0xFF; reply `[08][72][status][seq][00][cmd][01][value]`, status FF = error
/// (atk_bitmouse.rs query).
fn bitmouse_query(d: &mut dyn HidIo, cmd: u8) -> i32 {
    let mut req = vec![0u8; 64];
    req[0] = 0x08;
    req[2] = 0x72;
    req[3] = 0x02; // request length
    req[5] = 0x01; // target: the mouse
    req[6] = cmd;
    req[7] = 0x01; // expected reply length
    let mut sum: u32 = 0;
    for b in &req[2..] {
        sum += *b as u32;
    }
    req[1] = (sum & 0xFF) as u8;
    d.flush();
    if !d.write(&req, 500) {
        return -1;
    }
    let end = now_ms() + 700;
    let mut r = Vec::new();
    loop {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 || d.read(&mut r, left as u32) < 0 {
            return -1;
        }
        if r.len() < 8 || r[0] != 0x08 || r[1] != 0x72 {
            continue;
        }
        if r[5] != cmd {
            continue; // a reply to another request
        }
        if r[2] == 0xFF {
            return -1;
        }
        return r[7] as i32;
    }
}

fn read_bitmouse(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    let level = bitmouse_query(d, 0x07);
    if level < 1 || level > 100 {
        return false;
    }
    s.percent = level;
    s.charging = bitmouse_query(d, 0x0F) == 1;
    true
}

/// Telink: feature 51 command 06 with the collection's own vendor id at bytes 4..5 LE (the generic
/// reader does not assume machenike's fixed 8A 24); 21-byte reply `[0]=51 [1]=06`, byte 10 low
/// bits = link mode, byte 11 percent, byte 12 charging (machenike.rs query_status).
const TELINK_REQUEST_LEN: u16 = 21;

fn read_telink(d: &mut dyn HidIo, c: &HidColl, s: &mut DeviceStatus) -> bool {
    let vid = c.vid;
    let mut req = vec![0u8; TELINK_REQUEST_LEN as usize];
    req[0] = 0x51;
    req[1] = 0x06;
    if !d.set_feature(&req) {
        return false;
    }
    // Allow the reply to replace the receiver's previous feature response: accept only this
    // command's validated status frame carrying the collection's own vendor id.
    let mut r = Vec::new();
    let deadline = now_ms() + 200;
    loop {
        sleep_ms(10);
        if d.get_feature(0x51, &mut r)
            && r.len() >= 21
            && r[0] == 0x51
            && r[1] == 0x06
            && r[4] == (vid & 0xFF) as u8
            && r[5] == (vid >> 8) as u8
        {
            let connected = (r[10] & 8) != 0;
            if connected && (r[11] > 100 || r[12] > 1) {
                return false;
            }
            s.connected = connected;
            s.percent = if connected { r[11] as i32 } else { -1 };
            s.charging = connected && r[12] == 1;
            return true;
        }
        if now_ms() >= deadline {
            break;
        }
    }
    false
}

/// EVision: report 04 type 1A with a 16-bit echoed id, bytes 4..7 zero, level at 8, charge state
/// at 9 (endorfy.rs read_celeris_battery); two attempts, 200 ms write, 500 ms read deadline.
fn next_evision_id() -> u16 {
    static NEXT_ID: AtomicU16 = AtomicU16::new(0);
    let mut cur = NEXT_ID.load(Ordering::Relaxed);
    if cur == 0 {
        cur = (now_ms() as u16).max(1);
    }
    let next = if cur >= u16::MAX { 1 } else { cur + 1 };
    let _ = NEXT_ID.compare_exchange(cur, next, Ordering::Relaxed, Ordering::Relaxed);
    cur
}

fn read_evision(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    for _attempt in 0..2 {
        let id = next_evision_id();
        let mut req = vec![0u8; 64];
        req[0] = 0x04;
        req[1] = id as u8;
        req[2] = (id >> 8) as u8;
        req[3] = 0x1A;
        d.flush();
        if !d.write(&req, 200) {
            continue;
        }
        let end = now_ms() + 500;
        let mut r = Vec::new();
        loop {
            let left = (end as i64 - now_ms() as i64) as i32;
            if left <= 0 {
                break;
            }
            r.clear();
            if d.read(&mut r, left as u32) < 10 {
                break;
            }
            if r[0] != 0x04 || r[1] != id as u8 || r[2] != (id >> 8) as u8 || r[3] != 0x1A {
                continue;
            }
            if r[4] != 0 || r[5] != 0 || r[6] != 0 || r[7] != 0 || r[8] > 100 || r[9] > 2 {
                continue;
            }
            s.percent = r[8] as i32;
            s.charging = r[9] != 0;
            return true;
        }
    }
    false
}

/// Airoha RACE: 62-byte get-battery ask, 12 reads 60 ms apart, parse the 0x5D/0x0CD6 indication
/// with the level at chunk+8 (endorfy.rs viro_read_level). The mock transport never answers
/// get_input_report, so reads go through read() as the C++ test transport does.
fn race_percent(r: &[u8]) -> i32 {
    if r.len() < 9 || r[0] != 0x07 {
        return -1;
    }
    let mut i = 3usize;
    while i + 6 <= r.len() {
        if r[i] != 0x05 {
            i += 1;
            continue;
        }
        let len = (r[i + 2] as usize) | ((r[i + 3] as usize) << 8);
        if len < 2 || i + 4 + len > r.len() {
            break;
        }
        let op = (r[i + 4] as u16) | ((r[i + 5] as u16) << 8);
        if r[i + 1] == 0x5D && op == 0x0CD6 && len >= 5 && r[i + 6] == 0 && r[i + 8] as i32 <= 100 {
            return r[i + 8] as i32;
        }
        i += 4 + len;
    }
    -1
}

fn read_race(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    // Report 07 still holds the previous answer, so a read identical to it is not taken as the
    // new one (except the last read, so a steady level is still shown). The mock transport never
    // answers get_input_report, so the snapshot stays empty there and the dedup never fires.
    let mut before = Vec::new();
    if !d.get_input_report(0x07, &mut before) {
        before.clear();
    }
    let mut req = vec![0u8; 62];
    req[..10].copy_from_slice(&[0x06, 0x07, 0x80, 0x05, 0x5A, 3, 0x00, 0xD6, 0x0C, 0x00]);
    if !d.write(&req, 300) {
        return false;
    }
    let mut r = Vec::new();
    for i in 0..12 {
        sleep_ms(60);
        r.clear();
        if d.read(&mut r, 60) < 0 {
            continue;
        }
        if !before.is_empty() && r == before && (i as i32) + 1 < 12 {
            continue;
        }
        let level = race_percent(&r);
        if level >= 0 {
            s.percent = level; // RACE carries no charging flag
            return true;
        }
    }
    false
}

/// YJX: 11-byte write (mchose_g3.rs), 1000 ms read loop, reply `[0]=AA [1]=30`, percent byte 8
/// (1..100), charging byte 9.
fn read_yjx(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    d.flush();
    if !d.write(&[0x00, 0x55, 0x30, 0xA5, 0x0B, 0x2E, 0x01, 0x01, 0x01, 0x00, 0x00], 500) {
        return false;
    }
    let mut r = Vec::new();
    let end = now_ms() + 1000;
    while (end as i64 - now_ms() as i64) > 0 {
        let left = (end as i64 - now_ms() as i64) as i32;
        let n = d.read(&mut r, left as u32);
        if n < 0 {
            break;
        }
        if n >= 10 && r[0] == 0xAA && r[1] == 0x30 {
            if r[8] < 1 || r[8] > 100 {
                return false;
            }
            s.percent = r[8] as i32;
            s.charging = r[9] == 1;
            return true;
        }
    }
    false
}

/// Launcher (tests/launcher_reader_test.cpp): 65-byte request `[id=0][cmd][00][81][01]...`,
/// checksum at 64 = 0xA1 - sum(bytes 1..63). Darmoshark reply 41 00 8C 01 with the percent at
/// byte 6; otherwise the Keychron 4K probe (cmd 01, layout tag at bytes 6..7 LE): tag 1234
/// selects the 4K layout (charging byte 5, percent byte 6), the 8K tags 3434/362D end the
/// fallback. A raw 65-byte report carries its 0 report id in front; the 64-byte payload is what
/// the checksum covers, and the checksum is only checked on full frames.
fn launcher_request(cmd: u8) -> Vec<u8> {
    let mut req = vec![0u8; 65];
    req[1] = cmd;
    req[3] = 0x81;
    req[4] = 0x01;
    let sum: u32 = req[1..64].iter().map(|&b| b as u32).sum();
    req[64] = (0xA1u32.wrapping_sub(sum)) as u8;
    req
}

/// One checksummed reply within the deadline; a leading 0 report id is stripped first.
fn launcher_read_frame(d: &mut dyn HidIo, deadline: u64) -> Option<Vec<u8>> {
    let mut r = Vec::new();
    loop {
        let left = (deadline as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            return None;
        }
        r.clear();
        if d.read(&mut r, left as u32) < 0 {
            return None;
        }
        let p: &[u8] = if r.len() >= 65 && r[0] == 0x00 { &r[1..] } else { &r };
        if p.len() >= 64 {
            let sum: u32 = p[..63].iter().map(|&b| b as u32).sum();
            if p[63] != (0xA1u32.wrapping_sub(sum)) as u8 {
                continue;
            }
        }
        return Some(p.to_vec());
    }
}

fn launcher_stage(d: &mut dyn HidIo, cmd: u8, deadline: u64) -> Option<Vec<u8>> {
    d.flush();
    if !d.write(&launcher_request(cmd), 500) {
        return None;
    }
    launcher_read_frame(d, deadline)
}

fn read_launcher(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    let deadline = now_ms() + 500;
    // Stage 1: the Darmoshark NRF layout answers the first 41 request (percent at byte 6,
    // no charging flag in this layout); a broken checksum or a percent above 100 is rejected.
    if let Some(p) = launcher_stage(d, 0x41, deadline) {
        if p.get(2) == Some(&0x8C) && p.get(6).copied().unwrap_or(101) <= 100 {
            s.percent = p[6] as i32;
            return true;
        }
    }
    // Stage 2: the Keychron probe reports its layout tag at bytes 6/7 LE. Only the 4K tag
    // continues; the 8K tags 3434/362D (and any unknown tag) end the fallback without a
    // second 41 request.
    let Some(p) = launcher_stage(d, 0x01, deadline) else { return false };
    let tag = match (p.get(6), p.get(7)) {
        (Some(lo), Some(hi)) => u16::from_le_bytes([*lo, *hi]),
        _ => return false,
    };
    if tag != 0x1234 {
        return false;
    }
    // Stage 3: the 4K battery reply carries charging at byte 5 and the percent at byte 6.
    let Some(p) = launcher_stage(d, 0x41, deadline) else { return false };
    if p.get(6).copied().unwrap_or(101) > 100 {
        return false;
    }
    s.percent = p[6] as i32;
    s.charging = p.get(5) == Some(&1);
    true
}

/// CBMouse (tests/cbmouse_reader_test.cpp): 33-byte writes, SC580 command 0x30 first, the AJAZZ
/// AJ179 command 0x10 second. The 32-byte reply (report id stripped) sums bytes 4..=30 into byte
/// 31; byte 0 echoes the command, byte 1 is the status (0 ok, 1 busy, 2 off, 3 data error), byte
/// 12 the charge state (0 level at 13, 1 charging, 2 full), byte 14 the online flag. A pure zero
/// payload only echoes the command and is rejected; recognized-but-levelless replies stop without
/// the AJ179 fallback, sum mismatches fall through to it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CbmouseReply {
    Level(i32, bool), // accepted: (percent, charging); percent -1 while charging
    Terminal,         // recognized but levelless (busy/off/data error/no link/zero echo): stop
    Unusable,         // short or checksum-mismatched frame: keep waiting, then fall through
}

fn cbmouse_parse(r: &[u8]) -> CbmouseReply {
    if r.len() < 32 {
        return CbmouseReply::Unusable;
    }
    let sum: u32 = r[4..=30].iter().map(|&b| b as u32).sum();
    if r[31] != (sum & 0xFF) as u8 {
        return CbmouseReply::Unusable;
    }
    // An all-zero payload matches the checksum (sum 0 = byte 31) but carries no status.
    if r[1..=30].iter().all(|&b| b == 0) {
        return CbmouseReply::Terminal;
    }
    match r[1] {
        0 => match r[12] {
            0 if r[14] != 0 => {
                if r[13] > 100 {
                    CbmouseReply::Terminal // a level above 100 is not usable
                } else {
                    CbmouseReply::Level(r[13] as i32, false)
                }
            }
            0 => CbmouseReply::Terminal, // no link: the mouse is off, no level
            1 => CbmouseReply::Level(-1, true),
            2 => CbmouseReply::Level(100, false),
            _ => CbmouseReply::Terminal, // an unknown charge state carries no level
        },
        1 => CbmouseReply::Terminal, // busy
        2 => CbmouseReply::Terminal, // off
        3 => CbmouseReply::Terminal, // data error
        _ => CbmouseReply::Unusable, // an unknown status is not the CBMouse frame
    }
}

fn read_cbmouse(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    // SC580: a 33-byte request with the command at byte 1 and 0x01 at byte 3.
    let mut sc580 = vec![0u8; 33];
    sc580[1] = 0x30;
    sc580[3] = 0x01;
    for req in [sc580, vec![0x00u8, 0x10]] {
        // AJ179: a bare 2-byte command.
        d.flush();
        if !d.write(&req, 500) {
            return false;
        }
        let end = now_ms() + 500;
        let mut r = Vec::new();
        while (end as i64 - now_ms() as i64) > 0 {
            let left = (end as i64 - now_ms() as i64) as i32;
            r.clear();
            if d.read(&mut r, left as u32) < 0 {
                break; // silence: fall through to the next command
            }
            match cbmouse_parse(&r) {
                CbmouseReply::Level(pct, chg) => {
                    s.percent = pct;
                    s.charging = chg;
                    return true;
                }
                CbmouseReply::Terminal => return false, // recognized, no level, no fallback
                CbmouseReply::Unusable => {}            // keep waiting for a usable frame
            }
        }
    }
    false
}

/// ATK Holtek (tests/holtek_reader_test.cpp): SetFeature `[00][82]` only (never Write); the
/// 65-byte reply `[0]=82` carries bits 0..6 of byte 8 as the level and bit 7 as charging, byte 9
/// the link state. Non-82 notifications are skipped; Read timeout stays within 700 ms.
fn read_holtek(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    if !d.set_feature(&[0x00, 0x82]) {
        return false;
    }
    let end = now_ms() + 700;
    let mut r = Vec::new();
    while (end as i64 - now_ms() as i64) > 0 {
        let left = ((end as i64 - now_ms() as i64) as u32).min(700);
        r.clear();
        if d.read(&mut r, left) < 0 {
            break;
        }
        if r.len() < 10 || r[0] != 0x82 {
            continue; // a DPI / rate notification the dongle may send before the answer
        }
        let level = r[8] & 0x7F;
        if r[9] == 0 {
            s.asleep = true; // the receiver answered but no mouse is paired or awake
            s.percent = -1;
            return true;
        }
        if level < 1 || level > 100 {
            return false;
        }
        s.percent = level as i32;
        s.charging = r[8] & 0x80 != 0;
        return true;
    }
    false
}

/// XIBERIA (headset_chips.cpp): shape A `{55,65,00,00}` — 64-byte reply `[0..2]=55 65 00`, level
/// at byte 3 (1..100); shape B `{55,10,01}` — reply `[4]=01`, level at byte 7 & 0x7F (<=100),
/// charging unknown so reported as not charging.
fn read_xiberia(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    // Shape A: 55 65 00.
    d.flush();
    if d.write(&[0x55, 0x65, 0x00, 0x00], 200) {
        let end = now_ms() + 500;
        let mut r = Vec::new();
        while (end as i64 - now_ms() as i64) > 0 {
            let left = (end as i64 - now_ms() as i64) as i32;
            r.clear();
            if d.read(&mut r, left as u32) < 4 {
                break;
            }
            if r[0] == 0x55 && r[1] == 0x65 && r[2] == 0x00 && (1..=100).contains(&r[3]) {
                s.percent = r[3] as i32;
                return true;
            }
        }
    }
    // Shape B: 55 10 01.
    d.flush();
    if !d.write(&[0x55, 0x10, 0x01], 200) {
        return false;
    }
    let end = now_ms() + 500;
    let mut r = Vec::new();
    while (end as i64 - now_ms() as i64) > 0 {
        let left = (end as i64 - now_ms() as i64) as i32;
        r.clear();
        if d.read(&mut r, left as u32) < 8 {
            break;
        }
        if r[4] == 0x01 && (r[7] & 0x7F) as i32 <= 100 && r[7] & 0x7F != 0 {
            s.percent = (r[7] & 0x7F) as i32;
            return true;
        }
    }
    false
}

/// Nordic status: feature report 05 command 15 (sprime.rs): 4 attempts 90 ms apart, 15 ms sleep
/// after each set, reply `[0]=05 [1]=15`, percent byte 9 (<=100), charging 10, full 11, online
/// 12. The autodetect pass has no cable, so connected comes from the online flag alone; a valid
/// but disconnected reply keeps trying (the mouse may wake), and a disconnected answer reports
/// percent -1.
fn read_nordic(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    let mut req = vec![0u8; 32];
    req[0] = 0x05;
    req[1] = 0x15;
    req[4] = 0x01;
    let mut r = Vec::new();
    let mut answered = false;
    for attempt in 0..4 {
        if attempt != 0 {
            sleep_ms(90);
        }
        if !d.set_feature(&req) {
            break;
        }
        sleep_ms(15);
        r.clear();
        if !d.get_feature(0x05, &mut r)
            || r.len() < 13
            || r[0] != 0x05
            || r[1] != 0x15
            || r[9] > 100
        {
            continue;
        }
        answered = true;
        let full = r[11] != 0;
        s.connected = r[12] != 0; // receiver present, mouse off or out of range
        s.percent = if !s.connected { -1 } else if full { 100 } else { r[9] as i32 };
        s.charging = s.connected && r[10] != 0 && !full;
        s.full = if full { 1 } else { 0 };
        if s.connected {
            break;
        }
    }
    answered
}

/// DriverCore: feature report 0 command 83 (arbiter.rs): 2 attempts x 3 reads 100/60/60 ms
/// apart, decode with or without the leading report id; status 0xA0 asleep (keep the last
/// value), 0xA1/0xA2 ok with level <= 100 and charging byte == 0x01; connected = percent > 0
/// (0 = a dongle without its mouse).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum DrivercoreReply {
    Battery,
    Asleep,
    None,
}

fn drivercore_decode(r: &[u8], pct: &mut i32, charging: &mut bool) -> DrivercoreReply {
    let (status, chg, level);
    if r.len() >= 9 && r[4] == 0x02 && r[6] == 0x83 {
        status = r[1];
        chg = r[7];
        level = r[8];
    } else if r.len() >= 8 && r[3] == 0x02 && r[5] == 0x83 {
        status = r[0];
        chg = r[6];
        level = r[7];
    } else {
        return DrivercoreReply::None;
    }
    if status == 0xA0 {
        return DrivercoreReply::Asleep;
    }
    if status != 0xA1 && status != 0xA2 {
        return DrivercoreReply::None;
    }
    if level > 100 {
        return DrivercoreReply::None;
    }
    *pct = level as i32;
    *charging = chg == 0x01;
    DrivercoreReply::Battery
}

fn read_drivercore(d: &mut dyn HidIo, s: &mut DeviceStatus) -> bool {
    let mut req = vec![0u8; 65]; // [0] = report id 0
    req[3] = 0x02;
    req[4] = 0x02;
    req[6] = 0x83;
    let mut r = Vec::new();
    for _attempt in 0..2 {
        if !d.set_feature(&req) {
            return false;
        }
        for read in 0..3 {
            sleep_ms(if read == 0 { 100 } else { 60 });
            r.clear();
            if !d.get_feature(0x00, &mut r) {
                return false;
            }
            let mut pct = -1i32;
            let mut charging = false;
            match drivercore_decode(&r, &mut pct, &mut charging) {
                DrivercoreReply::Asleep => {
                    s.asleep = true; // keep the last value
                    return true;
                }
                DrivercoreReply::Battery => {
                    s.connected = pct > 0; // 0 from a dongle = mouse off or out of range
                    s.percent = if s.connected { pct } else { -1 };
                    s.charging = charging;
                    return true;
                }
                DrivercoreReply::None => {}
            }
        }
    }
    false
}

// ---- family table: exact layouts, skip rules and family readers ---------------------------------------

fn is_compx_layout(c: &HidColl) -> bool {
    c.page() == 0xFF02 && c.usage() == 0x0002 && c.in_len() == 17 && c.out_len() == 17
}

fn is_bitmouse_layout(c: &HidColl) -> bool {
    c.page() == 0xFF05 && c.usage() == 0x0001 && c.in_len() == 64 && c.out_len() == 64
}

fn is_semico_layout(c: &HidColl) -> bool {
    c.iface == 0 && c.page() == 0xFF02 && c.usage() == 0x0002 && c.in_len() == 65 && c.out_len() == 65
}

fn is_telink_layout(c: &HidColl) -> bool {
    c.page() == 0x008C && c.usage() == 0x0001 && c.in_len() == 33 && c.out_len() == 33 && c.feat_len() == 1001
}

fn is_sinowealth_layout(c: &HidColl) -> bool {
    c.iface == 1 && c.page() == 0xFF00 && c.usage() == 0x0001
        && c.feat_len() == 8 && c.in_len() == 0 && c.out_len() == 0
}

fn is_evision_layout(c: &HidColl) -> bool {
    c.page() == 0xFF1C && c.usage() == 0x0092 && c.in_len() == 64 && c.out_len() == 64
}

fn is_nuphy_layout(c: &HidColl) -> bool {
    c.vid == 0x19F5 && c.page() == 0x0001 && c.usage() == 0x0000
        && c.in_len() == 65 && c.out_len() == 65 && c.feat_len() == 0
}

fn is_launcher_layout(c: &HidColl) -> bool {
    c.page() == 0xFF0A && c.usage() == 0x0001 && c.in_len() == 65 && c.out_len() == 65
}

fn is_icarus_layout(c: &HidColl) -> bool {
    c.page() == 0xFFB2 && c.usage() == 0x0001 && c.in_len() == 64 && c.out_len() == 64
}

fn is_cbmouse_layout(c: &HidColl) -> bool {
    c.page() == 0xFF02 && c.usage() == 0x0000 && c.in_len() == 33 && c.out_len() == 33
}

fn is_blk_layout(c: &HidColl) -> bool {
    c.page() == 0xFF90 && c.usage() == 0x0001 && c.in_len() == c.out_len()
        && (c.in_len() == 64 || c.in_len() == 65) && c.feat_len() == 0
}

// XIBERIA receivers expose FF90:0001 or FF82:0001 64/64. BLK skips vendor 36F9, so BLK and
// XIBERIA never read each other's hardware when the XIBERIA dongle reports VID 36F9.
fn is_xiberia_layout(c: &HidColl) -> bool {
    c.vid == 0x36F9 && (c.page() == 0xFF90 || c.page() == 0xFF82) && c.usage() == 0x0001
        && c.in_len() == 64 && c.out_len() == 64
}

fn is_race_layout(c: &HidColl) -> bool {
    c.page() == 0xFF13 && c.usage() == 0x0001 && c.in_len() == 62 && c.out_len() == 62
}

fn is_raigor_layout(c: &HidColl) -> bool {
    c.page() == 0xFFB5 && c.usage() == 0x0001 && c.in_len() == 8 && c.out_len() == 8
}

fn is_drivercore_layout(c: &HidColl) -> bool {
    c.page() == 0xFFFF && c.usage() == 0x0000 && c.in_len() == 0 && c.out_len() == 0 && c.feat_len() == 65
}

fn is_nordic_status_layout(c: &HidColl) -> bool {
    c.page() == 0xFFA0 && c.usage() == 0x0001 && c.in_len() == 0 && c.out_len() == 0 && c.feat_len() == 74
}

fn is_yjx_layout(c: &HidColl) -> bool {
    c.page() == 0xFF01 && c.usage() == 0x0010 && c.in_len() == 65 && c.out_len() == 65
}

fn is_holtek_layout(c: &HidColl) -> bool {
    c.page() == 0xFF10 && c.usage() == 0x0001 && c.in_len() == 65 && c.out_len() == 65 && c.feat_len() == 9
}

// Skip rules: vendors that put their own protocol on a shared family layout.

/// Alienware and HyperX put their own protocols on the same Airoha layout (alienware.cpp, hyperx.cpp).
fn race_is_other_vendor(vid: u16, _pid: u16) -> bool {
    vid == 0x413C || vid == 0x03F0 || vid == 0x0951
}

/// Products the vendor's software assigns to another protocol (kysona_not_compx.h).
fn excluded_from_auto_detect(vid: u16, pid: u16) -> bool {
    is_not_compx(vid, pid)
}

/// XIBERIA headsets share FF90:0001 with BLK but answer the same 55 65 frame with the level in
/// another byte, so BLK must never read them. 10D6 dongles either never answer 55 65 (4801/4802)
/// or are already polled by hub_5565_headsets.cpp (0016/B011).
fn blk_skips_other(vid: u16, pid: u16) -> bool {
    vid == 0x36F9 || (vid == 0x10D6 && matches!(pid, 0x4801 | 0x4802 | 0x0016 | 0xB011))
}

/// CHERRY and Akko put a checksum in the EVision frame's id bytes, and the AULA X9 needs a
/// START/END transaction, so the EVision reader never gets their ids.
fn evision_skips_other(vid: u16, pid: u16) -> bool {
    vid == 0x046A || vid == 0x38EE || (vid == 0x320F && pid == 0x22A0)
}

// Family readers with the uniform signature; each opens nothing itself, the poll loop opens with
// the family's access mode. The layout predicate pins the report sizes, so only the protocol differs.

fn fam_compx(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_compx(d, s) }
fn fam_bitmouse(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_bitmouse(d, s) }
fn fam_evision(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_evision(d, s) }
fn fam_launcher(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_launcher(d, s) }
fn fam_cbmouse(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_cbmouse(d, s) }
fn fam_xiberia(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_xiberia(d, s) }
fn fam_race(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_race(d, s) }
fn fam_drivercore(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_drivercore(d, s) }
fn fam_nordic(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_nordic(d, s) }
fn fam_yjx(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_yjx(d, s) }
fn fam_holtek(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool { read_holtek(d, s) }

/// Semico's own reader (semico.rs semico_query), read/write open.
fn fam_semico(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool {
    semico::semico_query(d, s)
}

/// Sinowealth's two read queries (shared.rs), feature-only open.
fn fam_sinowealth(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool {
    let mut percent = -1;
    if !shared::read_sinowealth_status(d, &mut percent) {
        return false;
    }
    s.percent = percent;
    true
}

/// NuPhy's getBatteryState query (nuphy.rs): write, then read until a reply arrives or 400 ms pass.
fn fam_nuphy(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool {
    d.flush();
    if !d.write(&nuphy::battery_query(), 400) {
        return false;
    }
    let end = now_ms() + 400;
    let mut r = Vec::new();
    loop {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            return false;
        }
        r.clear();
        if d.read(&mut r, left as u32) < 0 {
            return false;
        }
        if let Some((percent, charging)) = nuphy::parse_battery_reply(&r) {
            s.percent = percent;
            s.charging = charging;
            return true;
        }
    }
}

/// ICARUS's SetOutputAndRead query (pressplay_icarus.rs).
fn fam_icarus(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool {
    let mut percent = -1;
    if !pressplay_icarus::icarus_query_battery(d, &mut percent) {
        return false;
    }
    s.percent = percent;
    true
}

/// BLK's read-only battery query (mchose_v9pro.rs): Off = the dongle answered, the headset is off
/// or asleep.
fn fam_blk(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool {
    let mut percent = -1;
    let mut charging = false;
    let mut full = false;
    match mchose_v9pro::blk_query_battery(d, &mut percent, &mut charging, &mut full) {
        BlkReply::Off => {
            s.asleep = true;
            true
        }
        BlkReply::Level => {
            s.percent = percent;
            s.charging = charging;
            s.full = if full { 1 } else { 0 };
            true
        }
        BlkReply::None => false,
    }
}

/// Raigor's FFB5 status page (raigor.rs).
fn fam_raigor(d: &mut dyn HidIo, _: &HidColl, s: &mut DeviceStatus) -> bool {
    let mut percent = -1;
    if !raigor::raigor_query_battery(d, &mut percent) {
        return false;
    }
    s.percent = percent;
    true
}

/// One protocol family: the exact layout that identifies it, the reader that queries it, and the
/// vendor's own software that may assign the product to another protocol.
struct FamilySpec {
    label: &'static str,    // tooltip: "Auto-detected (<label> protocol)"
    name: &'static str,     // in the device key
    default_kind: DeviceKind, // when the collections do not tell
    matches: fn(&HidColl) -> bool,
    read: fn(&mut dyn HidIo, &HidColl, &mut DeviceStatus) -> bool,
    vendor_assigns_other: Option<fn(u16, u16) -> bool>,
    feature_only: bool, // zero-access open: enough for feature reports alone
}

/// Order matters where two families share a page and usage; the VID gates keep them apart.
static K_FAMILIES: [FamilySpec; 18] = [
    FamilySpec { label: "Compx", name: "compx", default_kind: DeviceKind::Mouse, matches: is_compx_layout, read: fam_compx, vendor_assigns_other: Some(excluded_from_auto_detect), feature_only: false },
    FamilySpec { label: "ATK BitMouse", name: "bitmouse", default_kind: DeviceKind::Mouse, matches: is_bitmouse_layout, read: fam_bitmouse, vendor_assigns_other: None, feature_only: false },
    FamilySpec { label: "Semico", name: "semico", default_kind: DeviceKind::Keyboard, matches: is_semico_layout, read: fam_semico, vendor_assigns_other: Some(excluded_from_auto_detect), feature_only: false },
    FamilySpec { label: "Telink", name: "telink", default_kind: DeviceKind::Mouse, matches: is_telink_layout, read: read_telink, vendor_assigns_other: None, feature_only: false },
    FamilySpec { label: "Sinowealth", name: "sinowealth", default_kind: DeviceKind::Mouse, matches: is_sinowealth_layout, read: fam_sinowealth, vendor_assigns_other: None, feature_only: true },
    FamilySpec { label: "EVision", name: "evision", default_kind: DeviceKind::Keyboard, matches: is_evision_layout, read: fam_evision, vendor_assigns_other: Some(evision_skips_other), feature_only: false },
    FamilySpec { label: "NuPhy", name: "nuphy", default_kind: DeviceKind::Keyboard, matches: is_nuphy_layout, read: fam_nuphy, vendor_assigns_other: None, feature_only: false },
    FamilySpec { label: "Launcher", name: "launcher", default_kind: DeviceKind::Mouse, matches: is_launcher_layout, read: fam_launcher, vendor_assigns_other: None, feature_only: false },
    FamilySpec { label: "ICARUS", name: "icarus", default_kind: DeviceKind::Mouse, matches: is_icarus_layout, read: fam_icarus, vendor_assigns_other: None, feature_only: false },
    FamilySpec { label: "CBMouse", name: "cbmouse", default_kind: DeviceKind::Mouse, matches: is_cbmouse_layout, read: fam_cbmouse, vendor_assigns_other: None, feature_only: false },
    FamilySpec { label: "BLK", name: "blk", default_kind: DeviceKind::Headset, matches: is_blk_layout, read: fam_blk, vendor_assigns_other: Some(blk_skips_other), feature_only: false },
    FamilySpec { label: "XIBERIA", name: "xiberia", default_kind: DeviceKind::Headset, matches: is_xiberia_layout, read: fam_xiberia, vendor_assigns_other: None, feature_only: false },
    FamilySpec { label: "Airoha RACE", name: "race", default_kind: DeviceKind::Headset, matches: is_race_layout, read: fam_race, vendor_assigns_other: Some(race_is_other_vendor), feature_only: false },
    FamilySpec { label: "Raigor", name: "raigor", default_kind: DeviceKind::Mouse, matches: is_raigor_layout, read: fam_raigor, vendor_assigns_other: None, feature_only: false },
    FamilySpec { label: "DriverCore", name: "drivercore", default_kind: DeviceKind::Mouse, matches: is_drivercore_layout, read: fam_drivercore, vendor_assigns_other: None, feature_only: true },
    FamilySpec { label: "Nordic status", name: "nordic", default_kind: DeviceKind::Mouse, matches: is_nordic_status_layout, read: fam_nordic, vendor_assigns_other: None, feature_only: true },
    FamilySpec { label: "YJX", name: "yjx", default_kind: DeviceKind::Mouse, matches: is_yjx_layout, read: fam_yjx, vendor_assigns_other: None, feature_only: false },
    FamilySpec { label: "ATK Holtek", name: "holtek", default_kind: DeviceKind::Mouse, matches: is_holtek_layout, read: fam_holtek, vendor_assigns_other: None, feature_only: false },
];

/// EVision receivers are asked at most every 10 minutes by atk_keyboard.cpp so a sleeping keyboard
/// is not woken; the same pacing applies here.
fn min_ask_interval_seconds(spec: &FamilySpec) -> u64 {
    if spec.name == "evision" { 600 } else { 0 }
}

static AUTO_DETECT_ENABLED: AtomicBool = AtomicBool::new(false);

/// Off by default: the pass sends family queries to devices no driver knows, so the user turns it
/// on in the menu ("Try to read unknown devices").
pub fn set_auto_detect_enabled(on: bool) {
    AUTO_DETECT_ENABLED.store(on, Ordering::Relaxed);
}

/// What the pass has learned this session (Memory), the last reading per product (so a paced
/// family keeps showing it between asks) and the family each product pinned with a levelless
/// answer. Kept in memory for the session only: the C++ TSV persistence is deliberately dropped.
static MEMORY: Mutex<Memory> = Mutex::new(Memory { entries: BTreeMap::new() });
static LAST_STATUS: Mutex<BTreeMap<(u16, u16), DeviceStatus>> = Mutex::new(BTreeMap::new());
static PINNED: Mutex<BTreeMap<(u16, u16), &'static FamilySpec>> = Mutex::new(BTreeMap::new());

/// True when a driver already queried this product this poll: PollContext::looked_up holds device
/// keys, so match on the ":VID:PID" hex suffix.
fn vendor_looked_up(ctx: &PollContext, vid: u16, pid: u16) -> bool {
    let suffix = format!(":{}:{}", hex4(vid), hex4(pid));
    ctx.looked_up.iter().any(|k| k.ends_with(&suffix))
}

pub fn poll_autodetect(ctx: &mut PollContext) {
    if !AUTO_DETECT_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let now = now_ms() / 1000;
    // A product that vanished and came back (replug): its pacing restarts; misses, back-off and
    // its pinned family stay.
    let present: BTreeSet<(u16, u16)> = ctx.colls.iter().map(|c| (c.vid, c.pid)).collect();
    MEMORY.lock().unwrap().reset_ask_time_for_absent(&present);
    LAST_STATUS.lock().unwrap().retain(|&(vid, pid), _| present.contains(&(vid, pid)));

    // In-memory checks first: most polls have no unclaimed product with a family layout, and then
    // the pass costs no device or container lookup at all.
    let mut candidates: Vec<HidColl> = Vec::new();
    let mut seen: BTreeSet<(u16, u16)> = BTreeSet::new();
    {
        let memory = MEMORY.lock().unwrap();
        for c in &ctx.colls {
            if ctx.is_claimed(c.vid, c.pid)
                || never_probe(c.vid, c.pid)
                || vendor_looked_up(ctx, c.vid, c.pid)
                || !seen.insert((c.vid, c.pid))
            {
                continue;
            }
            for spec in K_FAMILIES.iter() {
                if spec.vendor_assigns_other.is_some_and(|f| f(c.vid, c.pid)) {
                    continue;
                }
                if !memory.should_try(&family_key(spec.name, c.vid, c.pid), now) {
                    continue;
                }
                if !ctx.find(c.vid, c.pid, spec.matches).is_empty() {
                    candidates.push(c.clone());
                    break;
                }
            }
        }
    }
    if candidates.is_empty() {
        return;
    }

    let mut reported: BTreeSet<String> = BTreeSet::new(); // physical devices another entry already shows
    for c in &ctx.colls {
        if ctx.is_claimed(c.vid, c.pid) {
            reported.insert(container_key(&c.path));
        }
    }

    for first in candidates {
        let (vid, pid) = (first.vid, first.pid);
        let container = container_key(&first.path);
        if ctx.bt_containers.contains(&container) || reported.contains(&container) {
            continue;
        }
        let mut name = String::new(); // not every collection carries the product string
        for other in &ctx.colls {
            if name.is_empty() && other.vid == vid && other.pid == pid {
                name = hid_product(other);
            }
        }
        if looks_like_bootloader(&name) {
            continue;
        }

        // The family this product answered before (if any): only that family may probe it now.
        let known: Option<usize> = {
            let memory = MEMORY.lock().unwrap();
            K_FAMILIES.iter().rposition(|spec| {
                memory.confirmed(&family_key(spec.name, vid, pid))
                    && spec.vendor_assigns_other.map_or(true, |f| !f(vid, pid))
            })
        };
        // A levelless answer keeps other families out.
        let pinned_family: Option<&'static FamilySpec> =
            PINNED.lock().unwrap().get(&(vid, pid)).copied();

        // Exact layout only: a vendor page with other report lengths may belong to another
        // protocol, and a wrong frame can keep a device awake (issue #191).
        let mut used: Option<&'static FamilySpec> = None;
        let mut answered_status = DeviceStatus::default();
        for (idx, spec) in K_FAMILIES.iter().enumerate() {
            if known.is_some_and(|k| k != idx) {
                continue;
            }
            if pinned_family.is_some_and(|p| p.name != spec.name) {
                continue;
            }
            if spec.vendor_assigns_other.map_or(false, |f| f(vid, pid)) {
                continue;
            }
            let matching = ctx.find(vid, pid, spec.matches);
            if matching.is_empty() {
                continue;
            }
            let key = family_key(spec.name, vid, pid);
            if !MEMORY.lock().unwrap().should_try(&key, now) {
                continue;
            }
            let interval = min_ask_interval_seconds(spec);
            if interval > 0 && MEMORY.lock().unwrap().asked_recently(&key, now, interval) {
                // Paced family: show the last reading without asking again.
                let cached = LAST_STATUS.lock().unwrap().get(&(vid, pid)).cloned();
                match cached {
                    Some(s) => ctx.add(s, vid, pid), // no dimming between asks
                    None => {
                        if known.is_some() {
                            ctx.claim(vid, pid); // keep the dimmed entry out of the unsupported list
                        }
                    }
                }
                break;
            }

            let mut status = DeviceStatus::default();
            let mut answered = false;
            for collection in &matching {
                let device = if spec.feature_only {
                    ctx.open_feature_only(collection)
                } else {
                    ctx.open(collection)
                };
                if let Some(mut device) = device {
                    answered = (spec.read)(device.as_mut(), collection, &mut status);
                    if answered {
                        break;
                    }
                }
            }
            // Only a real level confirms an unconfirmed family. An echo, a 55 0A and a state-0
            // reply are levelless; something answered, so no other family's frame goes out this poll.
            let levelless =
                !status.connected || status.asleep || status.percent < 1 || status.percent > 100;
            if answered && known.is_none() && levelless {
                LAST_STATUS.lock().unwrap().remove(&(vid, pid));
                PINNED.lock().unwrap().insert((vid, pid), spec);
                // a real device that is off must not be lost
                MEMORY.lock().unwrap().record(&key, false, now, true);
                break;
            }
            MEMORY.lock().unwrap().record(&key, answered, now, pinned_family.is_some());
            if !answered {
                LAST_STATUS.lock().unwrap().remove(&(vid, pid)); // a dead device must not show its last level
                if known.is_some() {
                    ctx.claim(vid, pid); // keep the dimmed entry, keep it out of the unsupported list
                }
            }
            if answered && !status.connected {
                LAST_STATUS.lock().unwrap().remove(&(vid, pid));
                // receiver present, device off: the entry dims for graceSec (kysona.cpp, PR #145)
                ctx.claim(vid, pid);
                answered = false;
            }
            if answered {
                used = Some(spec);
                answered_status = status;
                break;
            }
        }
        let Some(used) = used else { continue };
        let mut status = answered_status;
        status.key = format!("auto:{}:{}:{}", used.name, hex4(vid), hex4(pid));
        let lower = name.to_lowercase();
        let generic_name = name.is_empty() || lower.contains("receiver") || lower.contains("dongle");
        status.name = if generic_name {
            let base = if name.is_empty() { "Wireless device".to_string() } else { name.clone() };
            format!("{base} ({}:{})", hex4(vid), hex4(pid))
        } else {
            name
        };
        status.kind = if used.default_kind == DeviceKind::Mouse {
            kind_from_collections(&ctx.colls, vid, pid)
        } else {
            used.default_kind
        };
        if status.kind == DeviceKind::Other {
            status.kind = used.default_kind;
        }
        status.via = "2.4 GHz receiver".to_string();
        status.detail = format!("Auto-detected ({} protocol)", used.label);
        status.grace_sec = 1800;
        LAST_STATUS.lock().unwrap().insert((vid, pid), status.clone());
        ctx.add(status, vid, pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, test_seam::with_product, HidCaps, HidFactory};

    /// Serializes the poll-loop tests: they share the module's session statics (Memory,
    /// last-status cache, pinned families), like the C++ globals they port.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn coll(vid: u16, pid: u16, page: u16, usage: u16, in_len: u16, out_len: u16, feat_len: u16) -> HidColl {
        HidColl {
            path: format!("hid#test#{vid:04X}#{pid:04X}#{page:04X}"),
            vid,
            pid,
            iface: -1,
            caps: HidCaps {
                usage_page: page,
                usage,
                input_report_byte_length: in_len,
                output_report_byte_length: out_len,
                feature_report_byte_length: feat_len,
            },
            ..Default::default()
        }
    }

    fn dev(coll: &HidColl, io: &mut MockFactory) -> Box<dyn HidIo> {
        io.open(coll).expect("mock open")
    }

    // ---- Compx ---------------------------------------------------------------------------------------

    fn compx_reply(cmd: u8, b6: u8, b7: u8, b8: u8, b9: u8) -> Vec<u8> {
        let mut r = vec![0u8; 17];
        r[0] = 0x08;
        r[1] = cmd;
        r[6] = b6;
        r[7] = b7;
        r[8] = b8;
        r[9] = b9;
        r[16] = compx_checksum(&r);
        r
    }

    #[test]
    fn compx_checksum_is_0x55_minus_the_payload_sum() {
        let r = compx_reply(0x03, 1, 0, 0, 0);
        assert_eq!(r[16], 0x55 - (0x08 + 0x03 + 0x01) as u8);
    }

    #[test]
    fn compx_link_then_battery() {
        let c = coll(0x2BD9, 0x00B0, 0xFF02, 0x0002, 17, 17, 0);
        let mut io = MockFactory::new().with_reads(vec![
            compx_reply(0x03, 1, 0, 0, 0),
            compx_reply(0x04, 72, 1, 0x0F, 0xA0),
        ]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_compx(d.as_mut(), &mut s));
        assert!(s.connected);
        assert_eq!(s.percent, 72);
        assert!(s.charging);
        assert_eq!(s.millivolts, 0x0FA0);
    }

    #[test]
    fn compx_silence_is_not_answered() {
        let c = coll(0x2BD9, 0x00B1, 0xFF02, 0x0002, 17, 17, 0);
        let mut io = MockFactory::new();
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(!read_compx(d.as_mut(), &mut s));
        // link said online but the battery query timed out: keep the last value
        let mut io = MockFactory::new().with_reads(vec![compx_reply(0x03, 1, 0, 0, 0)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_compx(d.as_mut(), &mut s));
        assert!(s.asleep);
    }

    // ---- ATK BitMouse ---------------------------------------------------------------------------------

    fn bitmouse_reply(cmd: u8, value: u8) -> Vec<u8> {
        vec![0x08, 0x72, 0x00, 0x00, 0x00, cmd, 0x01, value]
    }

    #[test]
    fn bitmouse_level_then_charging() {
        let c = coll(0x2BD9, 0x00B2, 0xFF05, 0x0001, 64, 64, 0);
        let mut io = MockFactory::new().with_reads(vec![bitmouse_reply(0x07, 69), bitmouse_reply(0x0F, 1)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_bitmouse(d.as_mut(), &mut s));
        assert_eq!(s.percent, 69);
        assert!(s.charging);
    }

    #[test]
    fn bitmouse_error_status_is_not_answered() {
        let c = coll(0x2BD9, 0x00B3, 0xFF05, 0x0001, 64, 64, 0);
        let mut io = MockFactory::new().with_reads(vec![vec![0x08, 0x72, 0xFF, 0, 0, 0x07, 0x01, 0]]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(!read_bitmouse(d.as_mut(), &mut s));
    }

    // ---- Semico ----------------------------------------------------------------------------------------

    #[test]
    fn semico_status_frame() {
        let c = coll(0x2BD9, 0x00B4, 0xFF02, 0x0002, 65, 65, 0);
        let mut io = MockFactory::new().with_reads(vec![vec![0xAA, 0x55, 0xCC, 0x33, 0x0E, 72, 1]]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(fam_semico(d.as_mut(), &c, &mut s));
        assert!(s.connected);
        assert_eq!(s.percent, 72);
        assert!(!s.asleep);
        assert_eq!(io.writes()[0][1..6], [0xAA, 0x55, 0xCC, 0x33, 0x0E]);
    }

    // ---- Telink ----------------------------------------------------------------------------------------

    fn telink_reply(vid: u16, pct: u8, chg: u8) -> Vec<u8> {
        let mut r = vec![0u8; 21];
        r[0] = 0x51;
        r[1] = 0x06;
        r[4] = (vid & 0xFF) as u8;
        r[5] = (vid >> 8) as u8;
        r[10] = 0x08; // connected
        r[11] = pct;
        r[12] = chg;
        r
    }

    #[test]
    fn telink_status_with_the_collections_own_vid() {
        let c = coll(0x2BD9, 0x00B5, 0x008C, 0x0001, 33, 33, 1001);
        let mut io = MockFactory::new().with_feature_reads(vec![telink_reply(0x2BD9, 63, 0)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_telink(d.as_mut(), &c, &mut s));
        assert!(s.connected);
        assert_eq!(s.percent, 63);
        assert!(!s.charging);
    }

    #[test]
    fn telink_foreign_vid_is_ignored() {
        let c = coll(0x2BD9, 0x00B6, 0x008C, 0x0001, 33, 33, 1001);
        let mut io = MockFactory::new().with_feature_reads(vec![telink_reply(0x1234, 63, 0)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(!read_telink(d.as_mut(), &c, &mut s));
    }

    // ---- Sinowealth ------------------------------------------------------------------------------------

    #[test]
    fn sinowealth_link_then_battery() {
        let c = coll(0x258A, 0x002F, 0xFF00, 0x0001, 0, 0, 8);
        let mut io = MockFactory::new().with_feature_reads(vec![
            vec![5, 0x80, 1, 0, 0, 0, 0, 0],
            vec![5, 0x90, 0x11, 72, 0, 0, 0, 0],
        ]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(fam_sinowealth(d.as_mut(), &c, &mut s));
        assert_eq!(s.percent, 72);
    }

    // ---- EVision ---------------------------------------------------------------------------------------

    /// Replies to any report-04 request by echoing its id back (like endorfy.rs's echo
    /// transport), so the exchange can be tested even though the request id comes from the clock.
    struct EchoHid {
        writes: std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>>,
    }

    fn evision_reply(id: u16, level: u8, charge: u8) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0x04;
        r[1] = id as u8;
        r[2] = (id >> 8) as u8;
        r[3] = 0x1A;
        r[8] = level;
        r[9] = charge;
        r
    }

    impl HidIo for EchoHid {
        fn write(&mut self, data: &[u8], _timeout_ms: u32) -> bool {
            self.writes.borrow_mut().push(data.to_vec());
            true
        }
        fn read(&mut self, buf: &mut Vec<u8>, _timeout_ms: u32) -> i32 {
            let last = self.writes.borrow().last().cloned().unwrap_or_default();
            let id =
                (last.get(1).copied().unwrap_or(0) as u16) | ((last.get(2).copied().unwrap_or(0) as u16) << 8);
            let r = evision_reply(id, 55, 1);
            buf.clear();
            buf.extend_from_slice(&r);
            r.len() as i32
        }
        fn set_output_and_read(&mut self, data: &[u8], buf: &mut Vec<u8>, timeout_ms: u32) -> i32 {
            self.write(data, timeout_ms);
            self.read(buf, timeout_ms)
        }
        fn flush(&mut self) {}
        fn set_feature(&mut self, _data: &[u8]) -> bool { true }
        fn get_feature(&mut self, _report_id: u8, _out: &mut Vec<u8>) -> bool { false }
        fn get_input_report(&mut self, _report_id: u8, _out: &mut Vec<u8>) -> bool { false }
    }

    #[derive(Default)]
    struct EchoFactory {
        writes: std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>>,
    }

    impl HidFactory for EchoFactory {
        fn open(&mut self, _coll: &HidColl) -> Option<Box<dyn HidIo>> {
            Some(Box::new(EchoHid { writes: self.writes.clone() }))
        }
        fn open_read_only(&mut self, coll: &HidColl) -> Option<Box<dyn HidIo>> { self.open(coll) }
        fn open_feature_only(&mut self, coll: &HidColl) -> Option<Box<dyn HidIo>> { self.open(coll) }
    }

    #[test]
    fn evision_echoes_the_request_id() {
        let c = coll(0x3222, 0x0001, 0xFF1C, 0x0092, 64, 64, 0);
        let mut io = EchoFactory::default();
        let mut d = io.open(&c).expect("mock open");
        let mut s = DeviceStatus::default();
        assert!(read_evision(d.as_mut(), &mut s));
        assert_eq!(s.percent, 55);
        assert!(s.charging);
        let w = &io.writes.borrow()[0];
        assert_eq!(w.len(), 64);
        assert_eq!((w[0], w[3]), (0x04, 0x1A), "report 04, command 1A");
    }

    // ---- Airoha RACE ------------------------------------------------------------------------------------

    fn race_frame(level: u8) -> Vec<u8> {
        let mut r = vec![0u8; 62];
        r[0] = 0x07;
        r[3] = 0x05;
        r[4] = 0x5D;
        r[5] = 0x05; // length
        r[7] = 0xD6; // op 0x0CD6
        r[8] = 0x0C;
        r[11] = level;
        r
    }

    #[test]
    fn race_percent_reads_the_indication() {
        assert_eq!(race_percent(&race_frame(74)), 74);
        // wrong subtype, level above 100 and a short frame are not an indication
        let mut wrong = race_frame(74);
        wrong[4] = 0x5C;
        assert_eq!(race_percent(&wrong), -1);
        assert_eq!(race_percent(&race_frame(255)), -1);
        assert_eq!(race_percent(&[0x07, 0x00]), -1);
    }

    #[test]
    fn race_reads_the_level() {
        let c = coll(0x2BD9, 0x00B7, 0xFF13, 0x0001, 62, 62, 0);
        let mut io = MockFactory::new().with_reads(vec![race_frame(74)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(fam_race(d.as_mut(), &c, &mut s));
        assert_eq!(s.percent, 74);
        assert!(!s.charging, "RACE carries no charging flag");
    }

    // ---- Raigor -----------------------------------------------------------------------------------------

    #[test]
    fn raigor_status_page_chunk() {
        let c = coll(0x32C2, 0x0018, 0xFFB5, 0x0001, 8, 8, 0);
        let mut io = MockFactory::new().with_reads(vec![vec![0xB5, 0x05, 0x94, 0x04, 0, 0, 64, 0]]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(fam_raigor(d.as_mut(), &c, &mut s));
        assert_eq!(s.percent, 64);
    }

    // ---- NuPhy ------------------------------------------------------------------------------------------

    #[test]
    fn nuphy_get_battery_state() {
        let c = coll(0x19F5, 0x2620, 0x0001, 0x0000, 65, 65, 0);
        let mut reply = vec![0u8; 64];
        reply[0] = 0xAA;
        reply[1] = 0x05;
        reply[4] = 1;
        reply[5] = 0x20;
        reply[8] = 0xC0; // 64 %, charging
        let sum: u16 = reply[4..].iter().map(|&b| b as u16).sum();
        reply[3] = (sum & 0xFF) as u8;
        let mut io = MockFactory::new().with_reads(vec![reply]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(fam_nuphy(d.as_mut(), &c, &mut s));
        assert_eq!(s.percent, 64);
        assert!(s.charging);
        assert_eq!(io.writes()[0], vec![0, 0x55, 0x05, 0, 0x21, 1, 0x20, 0, 0]);
    }

    // ---- Launcher ---------------------------------------------------------------------------------------

    fn launcher_reply(b2: u8, b5: u8, pct: u8) -> Vec<u8> {
        let mut p = vec![0u8; 64];
        p[0] = 0x41;
        p[1] = 0x00;
        p[2] = b2;
        p[3] = 0x01;
        p[5] = b5;
        p[6] = pct;
        let sum: u32 = p[..63].iter().map(|&b| b as u32).sum();
        p[63] = (0xA1u32.wrapping_sub(sum)) as u8;
        p
    }

    #[test]
    fn launcher_darmoshark_frame() {
        let c = coll(0x2BD9, 0x00B8, 0xFF0A, 0x0001, 65, 65, 0);
        let mut io = MockFactory::new().with_reads(vec![launcher_reply(0x8C, 0, 63)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_launcher(d.as_mut(), &mut s));
        assert_eq!(s.percent, 63);
        assert_eq!(io.writes().len(), 1, "the first frame answers directly");
        let w = &io.writes()[0];
        assert_eq!(w.len(), 65);
        assert_eq!(w[1], 0x41);
        assert_eq!((w[3], w[4]), (0x81, 0x01));
    }

    #[test]
    fn launcher_keychron_4k_fallback() {
        let c = coll(0x2BD9, 0x00B9, 0xFF0A, 0x0001, 65, 65, 0);
        let mut probe = launcher_reply(0x01, 0, 0);
        probe[6] = 0x34; // tag 0x1234 LE
        probe[7] = 0x12;
        let sum: u32 = probe[..63].iter().map(|&b| b as u32).sum();
        probe[63] = (0xA1u32.wrapping_sub(sum)) as u8; // re-checksum after the tag edit
        let mut io = MockFactory::new().with_reads(vec![
            launcher_reply(0x8D, 0, 0), // not the Darmoshark frame
            probe,
            launcher_reply(0x8C, 1, 77),
        ]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_launcher(d.as_mut(), &mut s));
        assert_eq!(s.percent, 77);
        assert!(s.charging);
        assert_eq!(io.writes().len(), 3, "41, probe 01, then 41 again");
    }

    #[test]
    fn launcher_8k_tag_ends_the_fallback() {
        let c = coll(0x2BD9, 0x00BA, 0xFF0A, 0x0001, 65, 65, 0);
        let mut probe = launcher_reply(0x01, 0, 0);
        probe[6] = 0x34; // tag 0x3434 LE
        probe[7] = 0x34;
        let sum: u32 = probe[..63].iter().map(|&b| b as u32).sum();
        probe[63] = (0xA1u32.wrapping_sub(sum)) as u8; // re-checksum after the tag edit
        let mut io = MockFactory::new().with_reads(vec![launcher_reply(0x8D, 0, 0), probe]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(!read_launcher(d.as_mut(), &mut s));
        assert_eq!(io.writes().len(), 2, "no second 41 after an 8K tag");
    }

    #[test]
    fn launcher_raw_65_byte_report() {
        let c = coll(0x2BD9, 0x00BB, 0xFF0A, 0x0001, 65, 65, 0);
        let mut raw = vec![0u8]; // the leading 0 report id the raw transport keeps
        raw.extend_from_slice(&launcher_reply(0x8C, 0, 63));
        let mut io = MockFactory::new().with_reads(vec![raw]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_launcher(d.as_mut(), &mut s));
        assert_eq!(s.percent, 63);
    }

    // ---- CBMouse ----------------------------------------------------------------------------------------

    fn cbmouse_reply(cmd: u8, status: u8, state: u8, level: u8, online: u8) -> Vec<u8> {
        let mut r = vec![0u8; 32];
        r[0] = cmd;
        r[1] = status;
        r[12] = state;
        r[13] = level;
        r[14] = online;
        let sum: u32 = r[4..=30].iter().map(|&b| b as u32).sum();
        r[31] = (sum & 0xFF) as u8;
        r
    }

    #[test]
    fn cbmouse_sc580_level() {
        let c = coll(0x2BD9, 0x00BC, 0xFF02, 0x0000, 33, 33, 0);
        let mut io = MockFactory::new().with_reads(vec![cbmouse_reply(0x30, 0, 0, 72, 1)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_cbmouse(d.as_mut(), &mut s));
        assert_eq!(s.percent, 72);
        assert!(!s.charging);
        assert_eq!(io.writes().len(), 1, "SC580 answered, no AJ179 fallback");
        let w = &io.writes()[0];
        assert_eq!(w.len(), 33);
        assert_eq!((w[1], w[3]), (0x30, 0x01));
    }

    #[test]
    fn cbmouse_zero_echo_is_terminal() {
        let c = coll(0x2BD9, 0x00BD, 0xFF02, 0x0000, 33, 33, 0);
        let mut io = MockFactory::new().with_reads(vec![vec![0u8; 32]]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(!read_cbmouse(d.as_mut(), &mut s));
        assert_eq!(io.writes().len(), 1, "a recognized but levelless reply stops without fallback");
    }

    #[test]
    fn cbmouse_checksum_mismatch_falls_through() {
        let c = coll(0x2BD9, 0x00BE, 0xFF02, 0x0000, 33, 33, 0);
        let mut bad = cbmouse_reply(0x30, 0, 0, 72, 1);
        bad[31] ^= 0xFF;
        let mut io = MockFactory::new().with_reads(vec![bad]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(!read_cbmouse(d.as_mut(), &mut s));
        assert_eq!(io.writes().len(), 2, "SC580 then the AJ179 fallback");
        assert_eq!(io.writes()[1], vec![0x00, 0x10]);
    }

    #[test]
    fn cbmouse_busy_is_terminal() {
        let c = coll(0x2BD9, 0x00BF, 0xFF02, 0x0000, 33, 33, 0);
        let mut io = MockFactory::new().with_reads(vec![cbmouse_reply(0x30, 1, 0, 0, 0)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(!read_cbmouse(d.as_mut(), &mut s));
        assert_eq!(io.writes().len(), 1);
    }

    // ---- ATK Holtek --------------------------------------------------------------------------------------

    fn holtek_reply(level_bits: u8, link: u8) -> Vec<u8> {
        let mut r = vec![0u8; 65];
        r[0] = 0x82;
        r[8] = level_bits;
        r[9] = link;
        r
    }

    #[test]
    fn holtek_feature_82_level_and_charging() {
        let c = coll(0x2BD9, 0x00C0, 0xFF10, 0x0001, 65, 65, 9);
        let mut io = MockFactory::new().with_reads(vec![holtek_reply(0x80 | 45, 1)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_holtek(d.as_mut(), &mut s));
        assert_eq!(s.percent, 45);
        assert!(s.charging);
        assert_eq!(io.writes()[0], vec![0x00, 0x82], "SetFeature only, never Write");
    }

    #[test]
    fn holtek_skips_other_notifications() {
        let c = coll(0x2BD9, 0x00C1, 0xFF10, 0x0001, 65, 65, 9);
        let mut io = MockFactory::new().with_reads(vec![
            {
                let mut r = vec![0u8; 65];
                r[0] = 0x83; // a DPI notification before the answer
                r
            },
            holtek_reply(45, 1),
        ]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_holtek(d.as_mut(), &mut s));
        assert_eq!(s.percent, 45);
    }

    #[test]
    fn holtek_no_link_is_asleep() {
        let c = coll(0x2BD9, 0x00C2, 0xFF10, 0x0001, 65, 65, 9);
        let mut io = MockFactory::new().with_reads(vec![holtek_reply(0, 0)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_holtek(d.as_mut(), &mut s));
        assert!(s.asleep);
        assert_eq!(s.percent, -1);
    }

    // ---- XIBERIA -----------------------------------------------------------------------------------------

    #[test]
    fn xiberia_shape_a_then_shape_b() {
        let c = coll(0x36F9, 0x0001, 0xFF90, 0x0001, 64, 64, 0);
        let mut shape_b = vec![0u8; 8];
        shape_b[4] = 0x01;
        shape_b[7] = 75;
        let mut io = MockFactory::new().with_reads(vec![
            vec![0x55, 0x65], // too short to carry a level: shape A stops, shape B answers
            shape_b,
        ]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_xiberia(d.as_mut(), &mut s));
        assert_eq!(s.percent, 75);
        assert!(!s.charging, "charging unknown for this protocol");
    }

    // ---- Nordic status ------------------------------------------------------------------------------------

    fn nordic_reply(pct: u8, chg: u8, full: u8, online: u8) -> Vec<u8> {
        let mut r = vec![0u8; 13];
        r[0] = 0x05;
        r[1] = 0x15;
        r[9] = pct;
        r[10] = chg;
        r[11] = full;
        r[12] = online;
        r
    }

    #[test]
    fn nordic_connected_status() {
        let c = coll(0x1915, 0xAE8C, 0xFFA0, 0x0001, 0, 0, 74);
        let mut io = MockFactory::new().with_feature_reads(vec![nordic_reply(63, 0, 0, 1)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_nordic(d.as_mut(), &mut s));
        assert!(s.connected);
        assert_eq!(s.percent, 63);
        assert!(!s.charging);
        assert_eq!(s.full, 0);
    }

    #[test]
    fn nordic_full_reports_100() {
        let c = coll(0x1915, 0xAE8D, 0xFFA0, 0x0001, 0, 0, 74);
        let mut io = MockFactory::new().with_feature_reads(vec![nordic_reply(63, 0, 1, 1)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_nordic(d.as_mut(), &mut s));
        assert_eq!(s.percent, 100);
        assert!(!s.charging, "full suppresses the charging flag");
        assert_eq!(s.full, 1);
    }

    #[test]
    fn nordic_disconnected_keeps_trying() {
        let c = coll(0x1915, 0xAE8E, 0xFFA0, 0x0001, 0, 0, 74);
        let mut io = MockFactory::new().with_feature_reads(vec![nordic_reply(63, 0, 0, 0)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_nordic(d.as_mut(), &mut s));
        assert!(!s.connected);
        assert_eq!(s.percent, -1);
    }

    // ---- DriverCore ---------------------------------------------------------------------------------------

    fn drivercore_reply(status: u8, chg: u8, level: u8) -> Vec<u8> {
        let mut r = vec![0u8; 9];
        r[1] = status;
        r[4] = 0x02;
        r[6] = 0x83;
        r[7] = chg;
        r[8] = level;
        r
    }

    #[test]
    fn drivercore_feature_83_battery() {
        let c = coll(0x2BD9, 0x00C3, 0xFFFF, 0x0000, 0, 0, 65);
        let mut io = MockFactory::new().with_feature_reads(vec![drivercore_reply(0xA1, 0x01, 63)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_drivercore(d.as_mut(), &mut s));
        assert!(s.connected);
        assert_eq!(s.percent, 63);
        assert!(s.charging);
    }

    #[test]
    fn drivercore_asleep_keeps_the_last_value() {
        let c = coll(0x2BD9, 0x00C4, 0xFFFF, 0x0000, 0, 0, 65);
        let mut io = MockFactory::new().with_feature_reads(vec![drivercore_reply(0xA0, 0, 0)]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_drivercore(d.as_mut(), &mut s));
        assert!(s.asleep);
    }

    #[test]
    fn drivercore_bad_status_retries() {
        let c = coll(0x2BD9, 0x00C5, 0xFFFF, 0x0000, 0, 0, 65);
        let mut io = MockFactory::new().with_feature_reads(vec![
            drivercore_reply(0x99, 0, 0), // not a recognized status
            drivercore_reply(0xA1, 0, 50),
        ]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_drivercore(d.as_mut(), &mut s));
        assert_eq!(s.percent, 50);
        assert!(!s.charging);
    }

    // ---- YJX ----------------------------------------------------------------------------------------------

    #[test]
    fn yjx_status_frame() {
        let c = coll(0x2BD9, 0x00C6, 0xFF01, 0x0010, 65, 65, 0);
        let mut r = vec![0u8; 10];
        r[0] = 0xAA;
        r[1] = 0x30;
        r[8] = 85;
        r
            .push(0);
        let mut io = MockFactory::new().with_reads(vec![r]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(read_yjx(d.as_mut(), &mut s));
        assert_eq!(s.percent, 85);
        assert!(!s.charging);
    }

    #[test]
    fn yjx_level_zero_is_rejected() {
        let c = coll(0x2BD9, 0x00C7, 0xFF01, 0x0010, 65, 65, 0);
        let mut r = vec![0u8; 10];
        r[0] = 0xAA;
        r[1] = 0x30;
        r[8] = 0;
        let mut io = MockFactory::new().with_reads(vec![r]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(!read_yjx(d.as_mut(), &mut s));
    }

    // ---- ICARUS -------------------------------------------------------------------------------------------

    #[test]
    fn icarus_set_output_and_read() {
        let c = coll(0x2BD9, 0x00C8, 0xFFB2, 0x0001, 64, 64, 0);
        let mut reply = vec![0u8; 14];
        reply[0] = 0x06;
        reply[1] = 0x05;
        reply[2] = 0x26;
        reply[13] = 72;
        let mut io = MockFactory::new().with_reads(vec![reply]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(fam_icarus(d.as_mut(), &c, &mut s));
        assert_eq!(s.percent, 72);
    }

    // ---- BLK ----------------------------------------------------------------------------------------------

    #[test]
    fn blk_level_and_off() {
        let c = coll(0x2BD9, 0x00C9, 0xFF90, 0x0001, 64, 64, 0);
        let mut io = MockFactory::new().with_reads(vec![vec![0x55, 0x65, 40, 2]]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(fam_blk(d.as_mut(), &c, &mut s));
        assert_eq!(s.percent, 40);
        assert!(!s.charging);
        assert_eq!(s.full, 0);

        let mut io = MockFactory::new().with_reads(vec![vec![0x55, 0x0A]]);
        let mut d = dev(&c, &mut io);
        let mut s = DeviceStatus::default();
        assert!(fam_blk(d.as_mut(), &c, &mut s));
        assert!(s.asleep, "55 0A: the dongle answered, the headset is off");
    }

    // ---- the poll loop --------------------------------------------------------------------------------------

    #[test]
    fn autodetect_is_off_until_enabled() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_auto_detect_enabled(false);
        let mut io = MockFactory::new();
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(coll(0x2BD9, 0x00CA, 0xFF02, 0x0002, 17, 17, 0));
        poll_autodetect(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
        set_auto_detect_enabled(true);
    }

    #[test]
    fn autodetect_compx_happy_path() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_auto_detect_enabled(true);
        with_product("Test Mouse", || {
            let mut io = MockFactory::new().with_reads(vec![
                compx_reply(0x03, 1, 0, 0, 0),
                compx_reply(0x04, 72, 1, 0x0F, 0xA0),
            ]);
            let mut ctx = crate::hid::PollContext::new(&mut io);
            ctx.colls.push(coll(0x2BD9, 0x00CB, 0xFF02, 0x0002, 17, 17, 0));
            poll_autodetect(&mut ctx);
            assert_eq!(ctx.out.len(), 1);
            let s = &ctx.out[0];
            assert_eq!(s.key, "auto:compx:2BD9:00CB");
            assert_eq!(s.name, "Test Mouse");
            assert_eq!(s.kind, DeviceKind::Mouse);
            assert_eq!(s.percent, 72);
            assert!(s.charging);
            assert_eq!(s.millivolts, 0x0FA0);
            assert_eq!(s.via, "2.4 GHz receiver");
            assert_eq!(s.detail, "Auto-detected (Compx protocol)");
            assert_eq!(s.grace_sec, 1800);
            assert!(ctx.is_claimed(0x2BD9, 0x00CB));
        });
    }

    #[test]
    fn autodetect_levelless_answer_pins_the_family() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_auto_detect_enabled(true);
        // One product with two family layouts: Compx (FF02:0002 17/17) and CBMouse (FF02:0000 33/33).
        let mut io = MockFactory::new().with_reads(vec![compx_reply(0x03, 0, 0, 0, 0)]);
        let probe = io.clone(); // shares the mock state; ctx borrows io
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(coll(0x2BD9, 0x00CC, 0xFF02, 0x0002, 17, 17, 0));
        ctx.colls.push(coll(0x2BD9, 0x00CC, 0xFF02, 0x0000, 33, 33, 0));
        poll_autodetect(&mut ctx);
        // levelless: nothing shown, nothing claimed, but the family is pinned
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(0x2BD9, 0x00CC));
        // second poll: only Compx may talk to the product, never the CBMouse frame
        probe.push_reads(vec![cbmouse_reply(0x30, 0, 0, 72, 1)]);
        poll_autodetect(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(probe.writes().iter().all(|w| w.len() == 17), "only 17-byte Compx frames went out");
    }

    #[test]
    fn autodetect_paced_family_shows_the_cache() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_auto_detect_enabled(true);
        let mut io = EchoFactory::default();
        let writes = io.writes.clone(); // shares the log; ctx borrows io
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(coll(0x3222, 0x0002, 0xFF1C, 0x0092, 64, 64, 0));
        poll_autodetect(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 55);
        assert_eq!(ctx.out[0].key, "auto:evision:3222:0002");
        assert_eq!(ctx.out[0].kind, DeviceKind::Keyboard);
        let writes_after_first = writes.borrow().len();
        // Second poll within the 10-minute pacing window: a fresh poll cycle (a new context, as
        // every tick gets one) shows the cached reading, and asks nothing.
        let mut io2 = EchoFactory { writes: writes.clone() };
        let mut ctx2 = crate::hid::PollContext::new(&mut io2);
        ctx2.colls.push(coll(0x3222, 0x0002, 0xFF1C, 0x0092, 64, 64, 0));
        poll_autodetect(&mut ctx2);
        assert_eq!(ctx2.out.len(), 1);
        assert_eq!(ctx2.out[0].percent, 55);
        assert_eq!(writes.borrow().len(), writes_after_first, "no query between asks");
    }

    #[test]
    fn autodetect_skips_bootloaders_and_never_probe_vendors() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_auto_detect_enabled(true);
        with_product("Firmware Updater Mouse", || {
            let mut io = MockFactory::new();
            let mut ctx = crate::hid::PollContext::new(&mut io);
            // 0x054C is a never-probe vendor; the other product's name says bootloader/updater.
            ctx.colls.push(coll(0x054C, 0x0001, 0xFF02, 0x0002, 17, 17, 0));
            ctx.colls.push(coll(0x2BD9, 0x00CD, 0xFF02, 0x0002, 17, 17, 0));
            poll_autodetect(&mut ctx);
            assert!(ctx.out.is_empty());
            assert_eq!(io.opens(), 0, "no device is opened for a skipped product");
        });
    }

    #[test]
    fn autodetect_generic_and_empty_names_get_the_vid_pid_suffix() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_auto_detect_enabled(true);
        with_product("2.4G Wireless Dongle", || {
            let mut io = MockFactory::new().with_reads(vec![
                compx_reply(0x03, 1, 0, 0, 0),
                compx_reply(0x04, 80, 0, 0, 0),
            ]);
            let mut ctx = crate::hid::PollContext::new(&mut io);
            ctx.colls.push(coll(0x2BD9, 0x00CE, 0xFF02, 0x0002, 17, 17, 0));
            poll_autodetect(&mut ctx);
            assert_eq!(ctx.out[0].name, "2.4G Wireless Dongle (2BD9:00CE)");
        });
        // no product string at all: "Wireless device (VID:PID)"
        let mut io = MockFactory::new().with_reads(vec![
            compx_reply(0x03, 1, 0, 0, 0),
            compx_reply(0x04, 80, 0, 0, 0),
        ]);
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(coll(0x2BD9, 0x00CF, 0xFF02, 0x0002, 17, 17, 0));
        poll_autodetect(&mut ctx);
        assert_eq!(ctx.out[0].name, "Wireless device (2BD9:00CF)");
    }
}