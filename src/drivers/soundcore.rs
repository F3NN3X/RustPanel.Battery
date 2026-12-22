//! Anker Soundcore Bluetooth headphones and earbuds (Life Q20/Q30/Q35, Space Q45/One/One Pro/A40,
//! Liberty 2/3/4/4 NC/4 Pro/5, Life P3/A3i/Dot/Note, P20i/P30i/P40i/R50i, Sport X10/X20,
//! AeroFit...) over Bluetooth Classic RFCOMM. Reads battery level and charging status directly
//! over the Soundcore control channel (vendor service 0cf12d31-fac3-4553-bd80-d6832e7XXXXX,
//! falling back to Google FastPair {df21fe2c-2515-4fdb-8886-f12c4d67927c} and standard SPP
//! {00001101-0000-1000-8000-00805f9b34fb}). This works even when Windows' Hands-Free AG (HFP)
//! service is disabled for audio quality, and gives charging status plus left/right levels on
//! TWS earbuds. Packet layout (soundcore_protocol.h): 08 EE outbound / 09 FF inbound, LE length,
//! additive checksum; protocol & per-model battery scales verified against OpenSCQ30
//! (Oppzippy/OpenSCQ30) and live captures from soundcore Life Q30 (A3028, firmware 04.33).
//! Only paired devices Windows reports as connected and that either expose a Soundcore vendor
//! RFCOMM service or carry a Soundcore/Anker name are queried; if another app (e.g. OpenSCQ30)
//! holds the RFCOMM channel the device is skipped and Windows' Bluetooth fallback / grace period
//! handles it. A session gate (bt_session_gate.h) keeps at most one session per device every
//! 5 min and reuses the last reading in between; a device that does not answer backs off
//! 5/10/20/30 min and is forgotten when it disconnects.
#![allow(non_snake_case)]  // the C++ struct and field names
#![allow(non_upper_case_globals)]  // the C++ constant names

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW, DIGCF_ALLCLASSES, DIGCF_PRESENT,
    SP_DEVINFO_DATA,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_FriendlyName, DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_GUID, DEVPROP_TYPE_STRING,
};
use windows_sys::Win32::Foundation::DEVPROPKEY;
use windows_sys::Win32::Networking::WinSock::{
    closesocket, connect, ioctlsocket, recv, select, send, socket, WSAGetLastError, WSAStartup,
    FD_SET, FIONBIO, INVALID_SOCKET, SOCKADDR, SOCK_STREAM, SOCKET, TIMEVAL, WSADATA,
    WSAEWOULDBLOCK,
};

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::{now_ms, to_wide, wide_to_string};

// Standard Serial Port Profile: {00001101-0000-1000-8000-00805f9b34fb}
const kSppStandard: GUID = GUID::from_u128(0x00001101_0000_1000_8000_00805f9b34fb);
// Google FastPair Message Stream RFCOMM UUID: {df21fe2c-2515-4fdb-8886-f12c4d67927c}
const kFastPair: GUID = GUID::from_u128(0xdf21fe2c_2515_4fdb_8886_f12c4d67927c);

const kIsConnected: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x83da6326_97a6_4088_9453_a1923f573b29),
    pid: 15,
};
const kBtDeviceAddr: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x2bd67d8b_8beb_48d5_87e0_6cda3428040a),
    pid: 1,
};
const kBtServiceGuid: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x2bd67d8b_8beb_48d5_87e0_6cda3428040a),
    pid: 2,
};

// ws2bth.h keeps these behind windows-sys' Win32_Devices_Bluetooth feature, which the crate does
// not enable; the ABI is declared here like the C++ includes ws2bth.h.
const AF_BTH: u16 = 32;
const BTHPROTO_RFCOMM: i32 = 3;

#[repr(C)]
struct SockAddrBth {
    addressFamily: u16,
    btAddr: u64,
    serviceClassId: GUID,
    port: u32,
}

// ---- the Soundcore packets (soundcore_protocol.h) --------------------------------------------------
// Read-only requests, kept independent of Win32 so captured packets can be checked without the
// earbuds.
//
// Packet layout (little-endian length, 1-byte additive checksum over all preceding bytes):
//   Outbound (host -> device): 08 EE 00 00 00 [cmd0] [cmd1] [lenLo] [lenHi] [body...] [checksum]
//   Inbound  (device -> host): 09 FF 00 00 01 [cmd0] [cmd1] [lenLo] [lenHi] [body...] [checksum]
//   len = 5 (header) + 2 (cmd) + 2 (len) + body.size() + 1 (checksum) = 10 + body.size().
//
// Commands used (read-only):
//   01 03  RequestBatteryLevel     -> [level] (headphones) or [left, right, ...] (TWS, 0xFF = off)
//   01 04  RequestBatteryCharging  -> [charging] or [leftCharging, rightCharging] (1 = charging)
//   01 05  RequestSerialAndFw      -> firmware + serial string containing the 4-digit model code
//   01 01  RequestState            -> fallback when 01 03 is unsupported

type Command = (u8, u8);

const kCmdState: Command = (0x01, 0x01);
const kCmdBatteryLevel: Command = (0x01, 0x03);
const kCmdBatteryCharging: Command = (0x01, 0x04);
const kCmdSerialAndFw: Command = (0x01, 0x05);

#[derive(Clone, Copy)]
struct Scale {
    max_level: i32,     // divisor after adding offset
    level_offset: i32,  // added to raw value before dividing (e.g. 0..9 -> 10%..100%)
    known: bool,        // true when derived from an identified model code
}
impl Default for Scale {
    fn default() -> Self {
        Scale { max_level: 5, level_offset: 0, known: false }
    }
}

struct Packet {
    cmd: Command,
    body: Vec<u8>,
}

struct BatteryStatus {
    dual: bool,
    percent: i32, // single-battery percentage (0..100), or -1 if unknown
    left: i32,    // TWS left percentage (0..100), or -1 if disconnected/unknown
    right: i32,   // TWS right percentage (0..100), or -1 if disconnected/unknown
    charging: bool,
    left_charging: bool,
    right_charging: bool,
}
impl Default for BatteryStatus {
    fn default() -> Self {
        BatteryStatus { dual: false, percent: -1, left: -1, right: -1, charging: false, left_charging: false, right_charging: false }
    }
}

fn Checksum(data: &[u8]) -> u8 {
    let mut sum: u8 = 0;
    for &b in data {
        sum = sum.wrapping_add(b);
    }
    sum
}

fn BuildEmptyRequest(cmd: Command) -> [u8; 10] {
    let mut pkt = [0x08u8, 0xEE, 0x00, 0x00, 0x00, cmd.0, cmd.1, 0x0A, 0x00, 0x00];
    pkt[9] = Checksum(&pkt[..9]);
    pkt
}

// Finds the last valid inbound packet matching `wanted` in `data`.
// Validates header (09 FF 00 00 01), total length, and trailing additive checksum.
fn FindInboundPacket(data: &[u8], wanted: Command, out: &mut Packet) -> bool {
    let mut found = false;
    if data.len() < 10 {
        return false;
    }
    let mut i = 0usize;
    while i + 10 <= data.len() {
        if data[i] != 0x09 || data[i + 1] != 0xFF || data[i + 2] != 0x00 || data[i + 3] != 0x00 || data[i + 4] != 0x01 {
            i += 1;
            continue;
        }
        let total_len = ((data[i + 7] as u16) | ((data[i + 8] as u16) << 8)) as usize;
        if total_len < 10 || total_len > 1024 || i + total_len > data.len() {
            i += 1;
            continue;
        }
        if Checksum(&data[i..i + total_len - 1]) != data[i + total_len - 1] {
            i += 1;
            continue;
        }
        let cmd = (data[i + 5], data[i + 6]);
        if cmd == wanted {
            out.cmd = cmd;
            out.body = data[i + 9..i + total_len - 1].to_vec();
            found = true;
        }
        i += total_len;  // the C++ loop advances totalLen - 1 more via its increment
    }
    found
}

// Maps an Anker Soundcore 4-digit model code (e.g. "3028" for A3028 Life Q30) to its battery scale.
// Models not using the common 0..5 scale (verified from OpenSCQ30):
//   3005 (Q20i variant), 3062 (Space One Pro), 3388, 3876, 3957 (Liberty 5): 0..9 -> 10%..100%
//   3959 (P30i / R50i NC): 0..10 -> 0%..100%
//   3954 (Liberty 4 Pro):  0..100 -> 0%..100%
fn ScaleForModelCode(code: &str) -> Scale {
    if code == "3005" || code == "3062" || code == "3388" || code == "3876" || code == "3957" {
        return Scale { max_level: 10, level_offset: 1, known: true };
    }
    if code == "3959" {
        return Scale { max_level: 10, level_offset: 0, known: true };
    }
    if code == "3954" {
        return Scale { max_level: 100, level_offset: 0, known: true };
    }
    let b = code.as_bytes();
    if b.len() == 4 && b[0] == b'3'
        && b[1].is_ascii_digit() && b[2].is_ascii_digit() && b[3].is_ascii_digit()
    {
        return Scale { max_level: 5, level_offset: 0, known: true };
    }
    Scale::default()
}

// Infers a known non-default scale from the Bluetooth friendly name (lowercase ASCII) when no
// serial/model code is available.
fn ScaleFromNameLower(lower_name: &str) -> Scale {
    if lower_name.contains("space one pro")
        || lower_name.contains("liberty 5")
        || lower_name.contains("aeroclip")
    {
        return Scale { max_level: 10, level_offset: 1, known: true };
    }
    if lower_name.contains("liberty 4 pro") {
        return Scale { max_level: 100, level_offset: 0, known: true };
    }
    if lower_name.contains("p30i") || lower_name.contains("r50i nc") {
        return Scale { max_level: 10, level_offset: 0, known: true };
    }
    Scale::default()
}

// Returns true for known TWS dual-battery model codes (39xx, 3031, 3330, 3388, 3876).
fn IsDualModelCode(code: &str) -> bool {
    let b = code.as_bytes();
    if b.len() != 4 || b[0] != b'3' {
        return false;
    }
    b[1] == b'9' || code == "3031" || code == "3330" || code == "3388" || code == "3876"
}

// Scans a binary payload (01 05 serial response or 01 01 state update) for a 16-char ASCII
// Soundcore serial number beginning with a 4-digit model code ("3xxx" followed by 12 uppercase
// hex/alnum chars). Firmware versions ("XX.YY", or "XX.YYXX.YY" on dual-firmware earbuds) sit
// right before the serial number, so check right after a firmware string first.
fn ExtractModelCode(body: &[u8]) -> String {
    let is_serial_at = |pos: usize| -> bool {
        if pos + 16 > body.len() {
            return false;
        }
        if body[pos] != b'3' || !body[pos + 1].is_ascii_digit() || !body[pos + 2].is_ascii_digit()
            || !body[pos + 3].is_ascii_digit()
        {
            return false;
        }
        (4..16).all(|j| body[pos + j].is_ascii_digit() || body[pos + j].is_ascii_uppercase())
    };
    let is_fw_at = |pos: usize| -> bool {
        pos + 5 <= body.len()
            && body[pos].is_ascii_digit()
            && body[pos + 1].is_ascii_digit()
            && body[pos + 2] == b'.'
            && body[pos + 3].is_ascii_digit()
            && body[pos + 4].is_ascii_digit()
    };
    for i in 0..body.len().saturating_sub(20) + 1 {
        if i + 21 > body.len() {
            break;
        }
        if !is_fw_at(i) {
            continue;
        }
        let mut sn = i + 5;
        if is_fw_at(sn) {
            sn += 5;  // dual firmware: "01.2301.23" + 16-char serial
        }
        if is_serial_at(sn) {
            return String::from_utf8_lossy(&body[sn..sn + 4]).into_owned();
        }
    }
    for i in 0..body.len().saturating_sub(15) + 1 {
        if i + 16 > body.len() {
            break;
        }
        if i > 0 && (body[i - 1].is_ascii_digit() || body[i - 1] == b'.') {
            continue;
        }
        if is_serial_at(i) {
            return String::from_utf8_lossy(&body[i..i + 4]).into_owned();
        }
    }
    String::new()
}

// Converts a raw Soundcore battery byte into 0..100%, or -1 for 0xFF (disconnected earbud) / invalid.
fn RawToPercent(raw: u8, scale: &Scale) -> i32 {
    if raw == 0xFF {
        return -1;
    }
    if scale.known {
        let val = raw as i32 + scale.level_offset;
        if val < 0 || scale.max_level <= 0 {
            return -1;
        }
        (val * 100 / scale.max_level).clamp(0, 100)
    } else {
        // Unknown model fallback: auto-adapt if raw exceeds the common 0..5 range.
        if raw <= 5 {
            raw as i32 * 20
        } else if raw <= 10 {
            raw as i32 * 10
        } else if raw <= 100 {
            raw as i32
        } else {
            -1
        }
    }
}

// Parses a 01 03 (RequestBatteryLevel) response body into `out`.
fn ParseBatteryLevelBody(body: &[u8], scale: &Scale, out: &mut BatteryStatus) -> bool {
    if body.is_empty() {
        return false;
    }
    if body.len() == 1 {
        let pct = RawToPercent(body[0], scale);
        if pct < 0 {
            return false;
        }
        out.dual = false;
        out.percent = pct;
        return true;
    }
    // 2 bytes: [left, right]; 4 bytes: [left, right, newLeft, newRight]
    let left = RawToPercent(body[0], scale);
    let right = RawToPercent(body[1], scale);
    if left < 0 && right < 0 {
        return false;
    }
    out.dual = true;
    out.left = left;
    out.right = right;
    out.percent = if left >= 0 && right >= 0 { left.min(right) } else if left >= 0 { left } else { right };
    true
}

// Applies a 01 04 (RequestBatteryCharging) response body to `out`.
fn ApplyBatteryChargingBody(body: &[u8], out: &mut BatteryStatus) -> bool {
    if body.is_empty() {
        return false;
    }
    if body.len() == 1 {
        out.charging = body[0] == 1;
        return true;
    }
    out.left_charging = body[0] == 1;
    out.right_charging = body[1] == 1;
    out.charging = (out.left >= 0 && out.left_charging) || (out.right >= 0 && out.right_charging);
    true
}

// Fallback parser for a 01 01 (RequestState) response body when 01 03 is not answered.
// Single-battery headphones start with [level, isCharging]; TWS earbuds start with
// [twsConnected, hostDevice, leftLevel, rightLevel, leftCharging, rightCharging].
fn ParseStateUpdateBody(body: &[u8], scale: &Scale, is_dual: bool, out: &mut BatteryStatus) -> bool {
    if is_dual {
        if body.len() < 6 {
            return false;
        }
        let left = RawToPercent(body[2], scale);
        let right = RawToPercent(body[3], scale);
        if left < 0 && right < 0 {
            return false;
        }
        out.dual = true;
        out.left = left;
        out.right = right;
        out.percent = if left >= 0 && right >= 0 { left.min(right) } else if left >= 0 { left } else { right };
        out.left_charging = body[4] == 1;
        out.right_charging = body[5] == 1;
        out.charging = (left >= 0 && out.left_charging) || (right >= 0 && out.right_charging);
        return true;
    }
    if body.len() < 2 {
        return false;
    }
    let pct = RawToPercent(body[0], scale);
    if pct < 0 {
        return false;
    }
    out.dual = false;
    out.percent = pct;
    out.charging = body[1] == 1;
    true
}

// Parses Google FastPair Message Stream packets (Group 0x03, Code 0x03: Battery Updated).
// Payload can be 1 byte (single headphone) or >=2 bytes (TWS left, right, case).
// Bit 7 indicates charging, bits 0-6 indicate percentage (0..100, 0x7F = disconnected).
fn ParseFastPairStream(data: &[u8], out: &mut BatteryStatus) -> bool {
    let mut i = 0usize;
    let mut found = false;
    while i + 4 <= data.len() {
        let grp = data[i];
        let code = data[i + 1];
        let len = ((data[i + 2] as usize) << 8) | data[i + 3] as usize;
        if i + 4 + len > data.len() {
            break;
        }
        let payload = &data[i + 4..i + 4 + len];
        if grp == 0x03 && code == 0x03 {
            if len == 1 {
                let b = payload[0];
                out.charging = b & 0x80 != 0;
                let val = (b & 0x7F) as i32;
                if val <= 100 {
                    out.percent = val;
                    out.dual = false;
                    found = true;
                }
            } else if len >= 2 {
                out.dual = true;
                let b_l = payload[0];
                let b_r = payload[1];
                let p_l = if (b_l & 0x7F) <= 100 { (b_l & 0x7F) as i32 } else { -1 };
                let p_r = if (b_r & 0x7F) <= 100 { (b_r & 0x7F) as i32 } else { -1 };
                out.left = p_l;
                out.left_charging = b_l & 0x80 != 0;
                out.right = p_r;
                out.right_charging = b_r & 0x80 != 0;
                if p_l >= 0 && p_r >= 0 {
                    out.percent = p_l.min(p_r);
                } else if p_l >= 0 {
                    out.percent = p_l;
                } else if p_r >= 0 {
                    out.percent = p_r;
                }
                out.charging = (p_l >= 0 && out.left_charging) || (p_r >= 0 && out.right_charging);
                found = out.percent >= 0;
            }
        }
        i += 4 + len;
    }
    found
}

// ---- the session gate (bt_session_gate.h, ported inside this module) -----------------------------
// At most one session per device every kMinGapMs; a device that does not answer is left alone for
// 5, 10, 20, then 30 min; a device that disconnects is forgotten (GateKeep), so it is asked again
// as soon as it reconnects. Here only the last percent is kept (the levels live in the model
// cache), exactly like the C++ Gate<int>.

const kMinGapMs: u64 = 5 * 60 * 1000;
const kBackoffBaseMs: u64 = 5 * 60 * 1000;
const kBackoffMaxMs: u64 = 30 * 60 * 1000;

struct GateEntry {
    next: u64,
    failures: i32,
    have: bool,
    last: i32,
}

fn gate() -> &'static Mutex<HashMap<u64, GateEntry>> {
    static GATE: OnceLock<Mutex<HashMap<u64, GateEntry>>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// True when a session to `addr` may be opened now; report with GateSucceeded or GateFailed after.
fn GateMayOpen(addr: u64, now: u64) -> bool {
    let g = gate().lock().unwrap();
    match g.get(&addr) {
        None => true,
        Some(e) => now >= e.next,
    }
}

fn GateSucceeded(addr: u64, now: u64, percent: i32) {
    let mut g = gate().lock().unwrap();
    g.entry(addr)
        .or_insert_with(|| GateEntry { next: 0, failures: 0, have: false, last: -1 });
    let e = g.get_mut(&addr).unwrap();
    e.failures = 0;
    e.next = now + kMinGapMs;
    e.have = true;
    e.last = percent;
}

fn GateFailed(addr: u64, now: u64) {
    let mut g = gate().lock().unwrap();
    g.entry(addr)
        .or_insert_with(|| GateEntry { next: 0, failures: 0, have: false, last: -1 });
    let e = g.get_mut(&addr).unwrap();
    let shift = e.failures.min(3) as u32;
    e.failures += 1;
    e.next = now + (kBackoffBaseMs << shift).min(kBackoffMaxMs);
    e.have = false;
}

/// The percent to report while no session may be opened, or None.
fn GateLast(addr: u64) -> Option<i32> {
    let g = gate().lock().unwrap();
    g.get(&addr).filter(|e| e.have).map(|e| e.last)
}

/// Forgets every device that is no longer connected.
fn GateKeep(connected: &[u64]) {
    let mut g = gate().lock().unwrap();
    g.retain(|addr, _| connected.contains(addr));
}

// ---- enumeration ---------------------------------------------------------------------------------

// Soundcore vendor RFCOMM UUID prefix: 0cf12d31-fac3-4553-bd80-d6832e7XXXXX
fn IsSoundcoreVendorUuid(g: &GUID) -> bool {
    g.data1 == 0x0CF12D31
        && g.data2 == 0xFAC3
        && g.data3 == 0x4553
        && g.data4[0] == 0xBD
        && g.data4[1] == 0x80
        && g.data4[2] == 0xD6
        && g.data4[3] == 0x83
        && g.data4[4] == 0x2E
        && (g.data4[5] & 0xF0) == 0x70
}

fn LooksLikeSoundcore(name: &str) -> bool {
    let n = name.to_lowercase();
    const kHints: [&str; 18] = [
        "soundcore", "anker",
        "life q20", "life q30", "life q35", "life tune", "life p3", "life a3", "life dot", "life note",
        "space q45", "space one", "space a40",
        "liberty ", "sport x10", "sport x20", "aerofit", "aeroclip",
    ];
    // The C++ hint list also has "vr p10", "sleep a10", "sleep a20"; keep them here.
    kHints.iter().any(|h| n.contains(h))
        || n.contains("vr p10")
        || n.contains("sleep a10")
        || n.contains("sleep a20")
}

struct SoundcoreDev {
    name: String,
    addrText: String,
    addr: u64,
    services: Vec<GUID>,  // vendor UUIDs first, then FastPair, then standard SPP
}

// First pass: collect Soundcore vendor RFCOMM service GUIDs keyed by Bluetooth address. Second
// pass: find connected BTHENUM\DEV_<addr> nodes that expose one of those or look like Soundcore.
fn FindConnectedSoundcore() -> Vec<SoundcoreDev> {
    let mut out: Vec<SoundcoreDev> = Vec::new();
    unsafe {
        let di = SetupDiGetClassDevsW(std::ptr::null(), to_wide("BTHENUM").as_ptr(), std::ptr::null_mut(),
                                      DIGCF_ALLCLASSES | DIGCF_PRESENT);
        if di == -1 {
            return out;  // INVALID_HANDLE_VALUE (HDEVINFO is isize)
        }
        let mut vendor_services: HashMap<u64, Vec<GUID>> = HashMap::new();
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut i = 0u32;
        while SetupDiEnumDeviceInfo(di, i, &mut dd) != 0 {
            i += 1;
            let mut t: u32 = 0;
            let mut svc: GUID = std::mem::zeroed();
            if SetupDiGetDevicePropertyW(di, &dd, &kBtServiceGuid, &mut t, &mut svc as *mut GUID as *mut u8,
                                         std::mem::size_of::<GUID>() as u32, std::ptr::null_mut(), 0) == 0
                || t != DEVPROP_TYPE_GUID
                || !IsSoundcoreVendorUuid(&svc)
            {
                continue;
            }
            let mut addr_buf = [0u16; 32];
            if SetupDiGetDevicePropertyW(di, &dd, &kBtDeviceAddr, &mut t, addr_buf.as_mut_ptr() as *mut u8,
                                         60, std::ptr::null_mut(), 0) == 0 || t != DEVPROP_TYPE_STRING {
                continue;
            }
            let addr_s = wide_to_string(&addr_buf);
            if let Ok(addr) = u64::from_str_radix(&addr_s, 16) {
                if addr != 0 {
                    vendor_services.entry(addr).or_default().push(svc);
                }
            }
        }
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        i = 0;
        while SetupDiEnumDeviceInfo(di, i, &mut dd) != 0 {
            i += 1;
            let mut inst = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(di, &dd, inst.as_mut_ptr(), 512, std::ptr::null_mut()) == 0 {
                continue;
            }
            // The device node itself: BTHENUM\DEV_<12 hex digits address>\...
            let inst_s = wide_to_string(&inst);
            if !inst_s.as_bytes().get(..12).is_some_and(|p| p.eq_ignore_ascii_case(b"BTHENUM\\DEV_")) {
                continue;
            }
            let hex: String = inst_s[12..].chars().take(12).collect();
            if hex.chars().count() != 12 {
                continue;
            }
            let Ok(addr) = u64::from_str_radix(&hex, 16) else { continue };
            if addr == 0 {
                continue;
            }
            let mut t: u32 = 0;
            let mut conn: u8 = 0;  // DEVPROP_BOOLEAN
            if SetupDiGetDevicePropertyW(di, &dd, &kIsConnected, &mut t, &mut conn, 1,
                                         std::ptr::null_mut(), 0) == 0
                || t != DEVPROP_TYPE_BOOLEAN
                || conn == 0
            {
                continue;  // never page a device that is not connected (it would only time out)
            }
            let mut name = [0u16; 256];
            if SetupDiGetDevicePropertyW(di, &dd, &DEVPKEY_Device_FriendlyName, &mut t,
                                         name.as_mut_ptr() as *mut u8, ((name.len() - 1) * 2) as u32,
                                         std::ptr::null_mut(), 0) == 0 || t != DEVPROP_TYPE_STRING {
                continue;
            }
            let name_s = wide_to_string(&name);
            let vs = vendor_services.get(&addr);
            let has_vendor = vs.is_some_and(|v| !v.is_empty());
            if !has_vendor && !LooksLikeSoundcore(&name_s) {
                continue;
            }
            let mut services = vs.cloned().unwrap_or_default();
            services.push(kFastPair);
            services.push(kSppStandard);
            out.push(SoundcoreDev { name: name_s, addrText: hex, addr, services });
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    out
}

// ---- the RFCOMM session ---------------------------------------------------------------------------

fn StartWinsock() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| unsafe {
        let mut wsa: WSADATA = std::mem::zeroed();
        WSAStartup(0x0202, &mut wsa) == 0  // MAKEWORD(2, 2)
    })
}

// The ws2_32 FD_SET / FD_ISSET macros (windows-sys ships only the fd_set struct).
fn fd_insert(s: SOCKET, set: &mut FD_SET) {
    for i in 0..set.fd_count as usize {
        if set.fd_array[i] == s {
            return;
        }
    }
    if (set.fd_count as usize) < set.fd_array.len() {
        set.fd_array[set.fd_count as usize] = s;
        set.fd_count += 1;
    }
}
fn fd_isset(s: SOCKET, set: &FD_SET) -> bool {
    (0..set.fd_count as usize).any(|i| set.fd_array[i] == s)
}

// Waits until `sock` is readable (read) or connected (write) for at most timeoutMs.
// Returns false on timeout or error.
fn WaitSocket(sock: SOCKET, for_write: bool, timeout_ms: u32) -> bool {
    unsafe {
        let mut fd: FD_SET = std::mem::zeroed();
        let mut errors: FD_SET = std::mem::zeroed();
        fd_insert(sock, &mut fd);
        fd_insert(sock, &mut errors);
        let tv = TIMEVAL {
            tv_sec: (timeout_ms / 1000) as i32,
            tv_usec: ((timeout_ms % 1000) * 1000) as i32,
        };
        let r = select(0,
                       if for_write { std::ptr::null_mut() } else { &mut fd as *mut FD_SET },
                       if for_write { &mut fd as *mut FD_SET } else { std::ptr::null_mut() },
                       &mut errors as *mut FD_SET, &tv);
        r > 0 && fd_isset(sock, &fd) && !fd_isset(sock, &errors)
    }
}

// Sends a 10-byte empty Soundcore command and waits for the matching inbound packet.
fn Exchange(sock: SOCKET, cmd: Command, timeout_ms: u64) -> Option<Packet> {
    let req = BuildEmptyRequest(cmd);
    unsafe {
        if send(sock, req.as_ptr(), req.len() as i32, 0) != req.len() as i32 {
            return None;
        }
    }
    let mut out = Packet { cmd, body: Vec::new() };
    let mut bytes: Vec<u8> = Vec::new();
    let deadline = now_ms() + timeout_ms;
    while bytes.len() < 4096 {
        let now = now_ms();
        if now >= deadline || !WaitSocket(sock, false, (deadline - now) as u32) {
            break;
        }
        unsafe {
            let mut chunk = [0u8; 512];
            let n = recv(sock, chunk.as_mut_ptr(), chunk.len() as i32, 0);
            if n <= 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..n as usize]);
        }
        if FindInboundPacket(&bytes, cmd, &mut out) {
            return Some(out);
        }
    }
    None
}

#[derive(Clone)]
struct CachedModel {
    scale: Scale,
    dual_hint: bool,
    probed: bool,
    last_percent: i32,
    last_charging: bool,
    last_dual: bool,
    last_left: i32,
    last_right: i32,
}
impl Default for CachedModel {
    fn default() -> Self {
        CachedModel {
            scale: Scale::default(), dual_hint: false, probed: false,
            last_percent: -1, last_charging: false, last_dual: false, last_left: -1, last_right: -1,
        }
    }
}

// Per-device model/scale cache; only touched by the single poll worker thread.
fn model_cache() -> &'static Mutex<HashMap<u64, CachedModel>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, CachedModel>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

// Opens one RFCOMM session (`service` is tried per device) and reads the battery: the FastPair
// stream is passively parsed, other services send the read-only queries (serial+fw once per
// device to pin the model scale, then level/charging, with a state fallback).
fn QueryDevice(dev: &SoundcoreDev, service: &GUID, st: &mut BatteryStatus, cache: &mut CachedModel) -> bool {
    if !StartWinsock() {
        return false;
    }
    unsafe {
        let sock = socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM);
        if sock == INVALID_SOCKET {
            return false;
        }
        let mut ok = false;
        let mut nonblocking: u32 = 1;
        ioctlsocket(sock, FIONBIO, &mut nonblocking);
        let mut sa: SockAddrBth = std::mem::zeroed();
        sa.addressFamily = AF_BTH;
        sa.btAddr = dev.addr;
        sa.serviceClassId = *service;  // Windows looks the RFCOMM channel up over SDP
        sa.port = 0;
        if connect(sock, &sa as *const SockAddrBth as *const SOCKADDR,
                   std::mem::size_of::<SockAddrBth>() as i32) == 0
            || (WSAGetLastError() == WSAEWOULDBLOCK && WaitSocket(sock, true, 2500))
        {
            if service.data1 == kFastPair.data1 && service.data2 == kFastPair.data2
                && service.data3 == kFastPair.data3 && service.data4 == kFastPair.data4
            {
                let mut bytes: Vec<u8> = Vec::new();
                let deadline = now_ms() + 3000;
                while now_ms() < deadline {
                    let now = now_ms();
                    if now >= deadline {
                        break;
                    }
                    let wait_ms = ((deadline - now).min(300)) as u32;
                    if !WaitSocket(sock, false, wait_ms) {
                        continue;
                    }
                    let mut chunk = [0u8; 256];
                    let n = recv(sock, chunk.as_mut_ptr(), chunk.len() as i32, 0);
                    if n <= 0 {
                        break;
                    }
                    bytes.extend_from_slice(&chunk[..n as usize]);
                    if ParseFastPairStream(&bytes, st) {
                        ok = true;
                        break;
                    }
                }
            } else {
                if !cache.probed {
                    cache.probed = true;
                    cache.scale = ScaleFromNameLower(&dev.name.to_lowercase());
                    if let Some(sn) = Exchange(sock, kCmdSerialAndFw, 600) {
                        let code = ExtractModelCode(&sn.body);
                        if !code.is_empty() {
                            cache.scale = ScaleForModelCode(&code);
                            cache.dual_hint = IsDualModelCode(&code);
                        }
                    }
                }
                let level_ok = Exchange(sock, kCmdBatteryLevel, 1000)
                    .is_some_and(|p| ParseBatteryLevelBody(&p.body, &cache.scale, st));
                if level_ok {
                    ok = true;
                    if let Some(chg) = Exchange(sock, kCmdBatteryCharging, 800) {
                        ApplyBatteryChargingBody(&chg.body, st);
                    }
                } else {
                    // Fallback for models that only report battery inside the 01 01 state update packet.
                    if let Some(state) = Exchange(sock, kCmdState, 1200) {
                        let code = ExtractModelCode(&state.body);
                        if !code.is_empty() {
                            cache.scale = ScaleForModelCode(&code);
                            cache.dual_hint = IsDualModelCode(&code);
                        }
                        ok = ParseStateUpdateBody(&state.body, &cache.scale, cache.dual_hint, st);
                    }
                }
            }
        }
        closesocket(sock);
        ok
    }
}

// ---- the poll entry point -------------------------------------------------------------------------

fn Pct(v: i32) -> String {
    if v >= 0 {
        format!("{v}%")
    } else {
        "-".into()
    }
}

pub fn poll_soundcore(ctx: &mut PollContext) {
    let list = FindConnectedSoundcore();
    let connected: Vec<u64> = list.iter().map(|d| d.addr).collect();
    GateKeep(&connected);  // the gate is cleared even for an empty list; disconnect/reconnect gets a fresh session
    if list.is_empty() || !StartWinsock() {
        return;
    }
    for d in &list {
        // The per-device cache is read, used and written back around the (blocking) queries.
        let mut cache = model_cache().lock().unwrap().get(&d.addr).cloned().unwrap_or_default();
        let mut st = BatteryStatus::default();
        let mut ok = false;
        let now = now_ms();
        if GateMayOpen(d.addr, now) {
            for svc in &d.services {
                if QueryDevice(d, svc, &mut st, &mut cache) {
                    ok = true;
                    break;
                }
            }
            if ok && st.percent >= 0 {
                GateSucceeded(d.addr, now, st.percent);
            } else {
                GateFailed(d.addr, now);
            }
        }
        if ok && st.percent >= 0 {
            cache.last_percent = st.percent;
            cache.last_charging = st.charging;
            cache.last_dual = st.dual;
            cache.last_left = st.left;
            cache.last_right = st.right;
        } else if cache.last_percent >= 0 {
            // Retain last known battery level if query timed out momentarily while connected
            st.percent = cache.last_percent;
            st.charging = cache.last_charging;
            st.dual = cache.last_dual;
            st.left = cache.last_left;
            st.right = cache.last_right;
            ok = true;
        }
        model_cache().lock().unwrap().insert(d.addr, cache);

        if !ok || st.percent < 0 {
            continue;  // another app may hold the RFCOMM channel; the Windows fallback handles it
        }
        let mut s = DeviceStatus::default();
        s.key = format!("soundcore:{}", d.addrText);
        s.name = d.name.clone();  // matches PollBluetooth's container name so it will not be duplicated
        s.via = "Bluetooth".into();
        s.kind = DeviceKind::Headset;
        s.percent = st.percent;
        s.charging = st.charging;
        if st.dual {
            s.detail = format!("L {}, R {}", Pct(st.left), Pct(st.right));
        }
        s.grace_sec = 1800;  // 30 minutes grace period, matching other Bluetooth headsets
        ctx.out.push(s);
    }
}

// ---- tests (tests/soundcore_protocol_test.cpp) --------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Live capture from soundcore Life Q30 (A3028, firmware 04.33): 1/5 = 20%, not charging.
    fn q30_level() -> Vec<u8> {
        vec![0x09, 0xFF, 0x00, 0x00, 0x01, 0x01, 0x03, 0x0B, 0x00, 0x01, 0x19]
    }
    fn q30_charging() -> Vec<u8> {
        vec![0x09, 0xFF, 0x00, 0x00, 0x01, 0x01, 0x04, 0x0B, 0x00, 0x00, 0x19]
    }
    fn q30_charging_yes() -> Vec<u8> {
        vec![0x09, 0xFF, 0x00, 0x00, 0x01, 0x01, 0x04, 0x0B, 0x00, 0x01, 0x1A]
    }
    // 77 bytes: the length field (0x4D) counts the whole packet and the additive checksum is the
    // last byte, so the packet must be exactly 0x4D bytes for the capture to validate.
    fn q30_state() -> Vec<u8> {
        vec![
            0x09, 0xFF, 0x00, 0x00, 0x01, 0x01, 0x01, 0x4D, 0x00, 0x01, 0x00, 0xFE, 0xFE, 0xB4, 0xB4, 0xB4,
            0xB4, 0xB4, 0xB4, 0xB4, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x02, 0x00, 0x00,
            0x30, 0x34, 0x2E, 0x33, 0x33, 0x33, 0x30, 0x32, 0x38, 0x34, 0x34, 0x30, 0x45, 0x43, 0x43, 0x34,
            0x34, 0x34, 0x37, 0x39, 0x38, 0x00, 0x01, 0x01, 0x01, 0x00, 0x00, 0x01, 0x69,
        ]
    }

    #[test]
    fn soundcore_protocol() {
        // Outbound requests must match OpenSCQ30's verified test vectors byte for byte.
        assert_eq!(BuildEmptyRequest(kCmdState),
                   [0x08, 0xEE, 0x00, 0x00, 0x00, 0x01, 0x01, 0x0A, 0x00, 0x02]);
        assert_eq!(BuildEmptyRequest(kCmdBatteryLevel),
                   [0x08, 0xEE, 0x00, 0x00, 0x00, 0x01, 0x03, 0x0A, 0x00, 0x04]);
        assert_eq!(BuildEmptyRequest(kCmdBatteryCharging),
                   [0x08, 0xEE, 0x00, 0x00, 0x00, 0x01, 0x04, 0x0A, 0x00, 0x05]);
        assert_eq!(BuildEmptyRequest(kCmdSerialAndFw),
                   [0x08, 0xEE, 0x00, 0x00, 0x00, 0x01, 0x05, 0x0A, 0x00, 0x06]);

        let mut pkt = Packet { cmd: kCmdState, body: Vec::new() };
        let mut st = BatteryStatus::default();
        assert!(FindInboundPacket(&q30_level(), kCmdBatteryLevel, &mut pkt));
        assert!(ParseBatteryLevelBody(&pkt.body, &ScaleForModelCode("3028"), &mut st));
        assert!(!st.dual && st.percent == 20 && !st.charging);

        assert!(FindInboundPacket(&q30_charging_yes(), kCmdBatteryCharging, &mut pkt));
        assert!(ApplyBatteryChargingBody(&pkt.body, &mut st));
        assert!(st.charging);

        assert!(FindInboundPacket(&q30_charging(), kCmdBatteryCharging, &mut pkt));
        assert!(ApplyBatteryChargingBody(&pkt.body, &mut st));
        assert!(!st.charging);

        // State update fallback + model code extraction ("3028" from "3028440ECC444798").
        assert!(FindInboundPacket(&q30_state(), kCmdState, &mut pkt));
        assert_eq!(ExtractModelCode(&pkt.body), "3028");
        assert!(!IsDualModelCode("3028"));
        let mut st_state = BatteryStatus::default();
        assert!(ParseStateUpdateBody(&pkt.body, &ScaleForModelCode("3028"), false, &mut st_state));
        assert!(!st_state.dual && st_state.percent == 20 && !st_state.charging);

        // Dual-battery TWS packets (from OpenSCQ30 unit tests): L=3/5 (60%), R=4/5 (80%), L charging.
        let tws_level =
            vec![0x09, 0xFF, 0x00, 0x00, 0x01, 0x01, 0x03, 0x0C, 0x00, 0x03, 0x04, 0x20];
        let tws_chg =
            vec![0x09, 0xFF, 0x00, 0x00, 0x01, 0x01, 0x04, 0x0C, 0x00, 0x01, 0x00, 0x1B];
        let mut tws = BatteryStatus::default();
        assert!(FindInboundPacket(&tws_level, kCmdBatteryLevel, &mut pkt));
        assert!(ParseBatteryLevelBody(&pkt.body, &Scale::default(), &mut tws));
        assert!(tws.dual && tws.left == 60 && tws.right == 80 && tws.percent == 60);
        assert!(FindInboundPacket(&tws_chg, kCmdBatteryCharging, &mut pkt));
        assert!(ApplyBatteryChargingBody(&pkt.body, &mut tws));
        assert!(tws.left_charging && !tws.right_charging && tws.charging);

        // One earbud disconnected (0xFF) reports only the connected earbud.
        let mut one_bud = BatteryStatus::default();
        assert!(ParseBatteryLevelBody(&[0xFF, 0x04], &Scale::default(), &mut one_bud));
        assert!(one_bud.dual && one_bud.left == -1 && one_bud.right == 80 && one_bud.percent == 80);

        // Model-specific scales: Space One Pro (3062, 0..9 -> 10%..100%), P30i (3959, 0..10),
        // Liberty 4 Pro (3954, 0..100).
        assert_eq!(RawToPercent(0, &ScaleForModelCode("3062")), 10);
        assert_eq!(RawToPercent(9, &ScaleForModelCode("3062")), 100);
        assert_eq!(RawToPercent(7, &ScaleForModelCode("3959")), 70);
        assert_eq!(RawToPercent(83, &ScaleForModelCode("3954")), 83);
        assert_eq!(ScaleFromNameLower("soundcore space one pro").level_offset, 1);
        assert_eq!(ScaleFromNameLower("soundcore liberty 4 pro").max_level, 100);

        // FastPair Message Stream battery packets:
        // Single headphone (40%, not charging) after another stream packet: 03 03 00 01 28.
        let fp_single =
            vec![0x03, 0x01, 0x00, 0x03, 0x68, 0x58, 0xCE, 0x03, 0x03, 0x00, 0x01, 0x28];
        let mut fp_st = BatteryStatus::default();
        assert!(ParseFastPairStream(&fp_single, &mut fp_st));
        assert!(!fp_st.dual && fp_st.percent == 40 && !fp_st.charging);

        // Single headphone (75%, charging -> 0x80 | 75 = 0xCB): 03 03 00 01 CB.
        let fp_chg = vec![0x03, 0x03, 0x00, 0x01, 0xCB];
        assert!(ParseFastPairStream(&fp_chg, &mut fp_st));
        assert!(!fp_st.dual && fp_st.percent == 75 && fp_st.charging);

        // Dual TWS earbuds (Left: 80% charging -> 0xD0, Right: 70% not charging -> 0x46,
        // Case: 90% -> 0x5A).
        let fp_tws = vec![0x03, 0x03, 0x00, 0x03, 0xD0, 0x46, 0x5A];
        assert!(ParseFastPairStream(&fp_tws, &mut fp_st));
        assert!(fp_st.dual && fp_st.left == 80 && fp_st.left_charging && fp_st.right == 70
            && !fp_st.right_charging && fp_st.charging && fp_st.percent == 70);

        // Corrupted checksum is rejected.
        let mut bad = q30_level();
        let last = bad.len() - 1;
        bad[last] ^= 0x01;
        assert!(!FindInboundPacket(&bad, kCmdBatteryLevel, &mut pkt));

        // Noise before a valid packet is skipped.
        let mut noisy = vec![0x00_u8, 0x09, 0xFF, 0x12];
        noisy.extend_from_slice(&q30_level());
        assert!(FindInboundPacket(&noisy, kCmdBatteryLevel, &mut pkt));
        assert!(pkt.body.len() == 1 && pkt.body[0] == 0x01);
    }

    // The session gate must invalidate stale data after failure or disconnect.
    #[test]
    fn soundcore_session_gate() {
        let addr: u64 = 0x112233;
        assert!(GateMayOpen(addr, 1000));
        GateSucceeded(addr, 1000, 70);
        assert!(!GateMayOpen(addr, 1001));
        assert_eq!(GateLast(addr), Some(70));
        GateFailed(addr, 1000 + kMinGapMs);
        assert_eq!(GateLast(addr), None);
        GateKeep(&[]);
        assert!(GateMayOpen(addr, 1001));
    }
}
