//! Apple AirPods / Beats over the Apple Accessory Protocol (AAP).
//!
//! Windows shows no battery level for AirPods over plain Bluetooth (they report it through
//! Apple-specific HFP commands), but an AAP kernel L2CAP bridge driver -- NTPodsAAP, PodPilotAap
//! or MagicAAP -- exposes the L2CAP socket (PSM 0x1001) as a device interface, and the earbuds
//! then push true 1%-granular battery notifications:
//!   [04 00 04 00] [04 00] [count] { [type] [01] [level 0..100] [status] [01] } * count
//!   type 0x01 single battery, 0x02 right bud, 0x04 left bud, 0x08 case;
//!   status 0x01 / 0x05 = charging, 0x04 = disconnected, 0xFF = slot absent.
//! Protocol details from librepods ("AAP Definitions"), arctumn/ntpods, kylianxdev/Earlo and
//! FIocker/aap-head-tracker; ported from airpods_protocol.h / airpods_aap.cpp.
//!
//! Each connected Apple device gets one background session thread (15 s retry backoff) that
//! handshakes and then caches the latest reading; every poll reports that cache. When the BLE
//! driver (poll_airpods) already listed the device, the AAP reading upgrades that entry in
//! place; otherwise a new "airpods_aap:<mac>" entry is pushed (via "Bluetooth").
#![allow(non_snake_case)]  // the C++ struct member names
#![allow(non_upper_case_globals)]  // the C++ constant names

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
    SetupDiGetDevicePropertyW, DIGCF_ALLCLASSES, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVINFO_DATA, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_FriendlyName, DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_STRING,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_SEM_TIMEOUT, ERROR_TIMEOUT, GetLastError,
    WAIT_OBJECT_0, WAIT_TIMEOUT, DEVPROPKEY, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, WaitForMultipleObjects, WaitForSingleObject,
};
use crate::devices::{BatteryCell, DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::{now_ms, to_wide, wide_to_string};

// DEVPKEY_Device_IsConnected ({83da6326-97a6-4088-9453-a1923f573b29}, pid 15)
const kIsConnected: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x83da6326_97a6_4088_9453_a1923f573b29),
    pid: 15,
};

// ---- AAP protocol (airpods_protocol.h) ----------------------------------------------------------

const kPsm: u16 = 0x1001;
const kHeader: [u8; 4] = [0x04, 0x00, 0x04, 0x00];
const kHandshake: [u8; 16] = [
    0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x02, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
const kHostCapabilities: [u8; 14] = [
    0x04, 0x00, 0x04, 0x00, 0x4D, 0x00, 0xFF, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
const kRequestNotifications: [u8; 10] = [
    0x04, 0x00, 0x04, 0x00, 0x0F, 0x00, 0xFF, 0xFF, 0xFF, 0xFF,
];

/// One AAP battery notification (C++ `AirPodsAap::BatteryReading`).
#[derive(Clone, Copy)]
struct BatteryReading {
    single_model: bool,
    single: i32,
    left: i32,
    right: i32,
    box_: i32,  // the case (C++ `box`)
    single_charging: bool,
    left_charging: bool,
    right_charging: bool,
    box_charging: bool,
}

impl BatteryReading {
    fn new() -> Self {
        BatteryReading {
            single_model: false, single: -1, left: -1, right: -1, box_: -1,
            single_charging: false, left_charging: false, right_charging: false, box_charging: false,
        }
    }
    fn has_any(&self) -> bool {
        self.single >= 0 || self.left >= 0 || self.right >= 0 || self.box_ >= 0
    }
}

/// Parses an AAP battery notification frame (see the module doc for the layout).
fn ParseBatteryPacket(data: &[u8]) -> Option<BatteryReading> {
    if data.len() < 7 || data[..4] != kHeader { return None; }
    if data[4] != 0x04 || data[5] != 0x00 { return None; }
    let count = data[6] as usize;
    if count < 1 || count > 4 || data.len() < 7 + count * 5 { return None; }

    let mut parsed = BatteryReading::new();
    for i in 0..count {
        let off = 7 + i * 5;
        let type_ = data[off];
        let raw_level = data[off + 2];
        let raw_status = data[off + 3];
        // 0x04 = disconnected, 0xFF = slot absent/unknown, (0x00, 0) = uninitialized sentinel.
        if raw_status == 0x04 || raw_level == 0xFF || raw_level > 100
            || (raw_status == 0x00 && raw_level == 0) { continue; }
        // 0x01 = charging, 0x05 = charging in case.
        let charging = raw_status == 0x01 || raw_status == 0x05;
        match type_ {
            0x01 => { parsed.single_model = true; parsed.single = raw_level as i32; parsed.single_charging = charging; }
            0x02 => { parsed.right = raw_level as i32; parsed.right_charging = charging; }
            0x04 => { parsed.left = raw_level as i32; parsed.left_charging = charging; }
            0x08 => { parsed.box_ = raw_level as i32; parsed.box_charging = charging; }
            _ => {}
        }
    }
    if !parsed.has_any() { return None; }
    Some(parsed)
}

/// Merges newly reported components into `dst`, preserving previously known components that were
/// omitted or disconnected in the latest partial packet (such as the closed case).
fn MergeBattery(dst: &mut BatteryReading, src: &BatteryReading) {
    if src.single_model { dst.single_model = true; }
    if src.single >= 0 { dst.single = src.single; dst.single_charging = src.single_charging; }
    if src.left >= 0 { dst.left = src.left; dst.left_charging = src.left_charging; }
    if src.right >= 0 { dst.right = src.right; dst.right_charging = src.right_charging; }
    if src.box_ >= 0 { dst.box_ = src.box_; dst.box_charging = src.box_charging; }
}

/// Extracts and merges all complete AAP battery packets from a byte stream buffer (used by the
/// stream-oriented MagicAAP bridge). Keeps incomplete trailing packets/prefixes in `buf`.
fn ExtractBatteryPackets(buf: &mut Vec<u8>, merged: &mut BatteryReading) -> bool {
    const kMaxBufferBytes: usize = 4096;
    let mut updated = false;
    let mut cursor = 0usize;
    let mut wait_more = false;

    while cursor + 4 <= buf.len() {
        let rel = (0..=buf.len().saturating_sub(4))
            .find(|&i| buf[cursor + i..cursor + i + 4] == kHeader);
        let Some(rel) = rel else { break };
        let pos = cursor + rel;
        if pos + 7 > buf.len() {
            buf.drain(..pos);
            wait_more = true;
            break;
        }
        if buf[pos + 4] == 0x04 && buf[pos + 5] == 0x00 {
            let count = buf[pos + 6] as usize;
            if (1..=4).contains(&count) {
                let pkt_len = 7 + count * 5;
                if pos + pkt_len > buf.len() {
                    buf.drain(..pos);
                    wait_more = true;
                    break;
                }
                if let Some(parsed) = ParseBatteryPacket(&buf[pos..pos + pkt_len]) {
                    MergeBattery(merged, &parsed);
                    updated = true;
                }
                cursor = pos + pkt_len;
                continue;
            }
        }
        cursor = pos + 4;
    }

    if !wait_more {
        // keep up to 3 trailing bytes that could be the start of the next header
        let mut keep = 0usize;
        for k in (1..=3).rev() {
            let n = buf.len();
            if n >= k && buf[n - k..] == kHeader[..k] { keep = k; break; }
        }
        if keep > 0 { buf.drain(..buf.len() - keep); } else { buf.clear(); }
    }

    if buf.len() > kMaxBufferBytes {
        let n = buf.len();
        buf.drain(..n - 3);
    }
    updated
}

// ---- AAP bridge interface discovery (airpods_aap.cpp) -------------------------------------------

// CTL_CODE(DeviceType, Function, METHOD_BUFFERED, Access): (dev << 16) | (access << 14) | (func << 2) | method
const fn CtlCode(dev: u32, func: u32, access: u32) -> u32 {
    (dev << 16) | (access << 14) | (func << 2)
}

// Device interface GUIDs exposed by Windows AAP L2CAP kernel bridge drivers.
const kGuidNtPodsAap: GUID = GUID::from_u128(0xC0FFEE00_1337_4A5B_9E6F_A1B2C3D4E5F6);   // NTPodsAAP
const kGuidPodPilotAap: GUID = GUID::from_u128(0x1E9FA4AC_DD4C_4D83_A2A0_A5767809CCBA);  // PodPilotAap
const kGuidMagicAap: GUID = GUID::from_u128(0x9EEC98BB_3C54_45D4_A843_7900C4635E08);     // MagicAAP

// NTPodsAAP IOCTL contract (windows/drivers/aap/NTPodsAAP.h), device type 0x8000, any access.
const kNtPodsConnect: u32 = CtlCode(0x8000, 0x800, 0);
const kNtPodsDisconnect: u32 = CtlCode(0x8000, 0x801, 0);
const kNtPodsSend: u32 = CtlCode(0x8000, 0x802, 0);
const kNtPodsReceive: u32 = CtlCode(0x8000, 0x803, 0);
const kNtPodsGetStatus: u32 = CtlCode(0x8000, 0x804, 0);

// PodPilotAap IOCTL contract (driver/PodPilotAap/Public.h), FILE_DEVICE_UNKNOWN (0x00000006),
// METHOD_BUFFERED: access 1 = read, 2 = write, 3 = read + write.
const kPodPilotGetInfo: u32 = CtlCode(0x0006, 0x800, 1);
const kPodPilotConnect: u32 = CtlCode(0x0006, 0x801, 3);
const kPodPilotDisconnect: u32 = CtlCode(0x0006, 0x802, 3);
const kPodPilotSend: u32 = CtlCode(0x0006, 0x803, 2);
const kPodPilotReceive: u32 = CtlCode(0x0006, 0x804, 1);

const kRetryBackoffMs: u64 = 15 * 1000;

const BK_NTPODS: u8 = 0;
const BK_PODPILOT: u8 = 1;
const BK_MAGICAAP: u8 = 2;

#[derive(Clone)]
struct InterfaceEntry {
    kind: u8,
    name: &'static str,
    path: String,
    path_mac: u64,
}

/// Extracts a 12-hex-digit Bluetooth MAC token outside `{...}` GUID blocks (C++
/// `ExtractMacFromPath`). Returns 0 when the path carries no MAC.
fn ExtractMacFromPath(path: &str) -> u64 {
    let flush = |token: &str| -> u64 {
        if token.len() == 12 && token.chars().all(|c| c.is_ascii_hexdigit()) {
            match u64::from_str_radix(token, 16) {
                Ok(v) if v != 0 => v,
                _ => 0,
            }
        } else {
            0
        }
    };
    let mut token = String::new();
    let mut in_braces = false;
    for ch in path.chars() {
        if ch == '{' {
            let m = flush(&token);
            token.clear();
            in_braces = true;
            if m != 0 { return m; }
            continue;
        }
        if ch == '}' { in_braces = false; token.clear(); continue; }
        if in_braces { continue; }
        if matches!(ch, '#' | '&' | '_' | '\\' | '/') {
            let m = flush(&token);
            token.clear();
            if m != 0 { return m; }
        } else {
            token.push(ch);
        }
    }
    flush(&token)
}

unsafe fn EnumerateInterfaceGuid(guid: &GUID, kind: u8, name: &'static str, out: &mut Vec<InterfaceEntry>) {
    let di = SetupDiGetClassDevsW(guid, std::ptr::null(), std::ptr::null_mut(),
                                  DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
    if di == -1 { return; }  // INVALID_HANDLE_VALUE (HDEVINFO is isize)
    let mut ifd: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
    ifd.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
    let mut i = 0u32;
    while SetupDiEnumDeviceInterfaces(di, std::ptr::null_mut(), guid, i, &mut ifd) != 0 {
        i += 1;
        let mut req = 0u32;
        SetupDiGetDeviceInterfaceDetailW(di, &ifd, std::ptr::null_mut(), 0, &mut req, std::ptr::null_mut());
        if (req as usize) < std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() { continue; }
        let mut buf = vec![0u8; req as usize];
        let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        if SetupDiGetDeviceInterfaceDetailW(di, &ifd, detail, req, std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
            let p = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
            let mut len = 0usize;
            while *p.add(len) != 0 { len += 1; }
            let path = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
            let path_mac = ExtractMacFromPath(&path);
            out.push(InterfaceEntry { kind, name, path, path_mac });
        }
    }
    SetupDiDestroyDeviceInfoList(di);
}

fn EnumerateAllInterfaces() -> Vec<InterfaceEntry> {
    let mut out = Vec::new();
    unsafe {
        EnumerateInterfaceGuid(&kGuidNtPodsAap, BK_NTPODS, "NTPodsAAP", &mut out);
        EnumerateInterfaceGuid(&kGuidPodPilotAap, BK_PODPILOT, "PodPilotAap", &mut out);
        EnumerateInterfaceGuid(&kGuidMagicAap, BK_MAGICAAP, "MagicAAP", &mut out);
    }
    out
}

fn FindMatchingInterfaces(bt_addr: u64) -> Vec<InterfaceEntry> {
    let all = EnumerateAllInterfaces();
    let mut matched = Vec::new();
    for e in &all {
        // Match on the MAC in the interface path, or -- when the path carries none -- when this
        // backend is the only one installed (it can only belong to this device).
        let solo = e.path_mac == 0 && all.iter().filter(|o| o.kind == e.kind).count() == 1;
        if e.path_mac == bt_addr || solo { matched.push(e.clone()); }
    }
    matched
}

// ---- AAP sessions --------------------------------------------------------------------------------

struct Session {
    running: bool,
    starting: bool,
    last_attempt: u64,
    connected: bool,
    battery: BatteryReading,
    backend: String,
    status: String,
}

impl Session {
    fn new() -> Self {
        Session { running: false, starting: false, last_attempt: 0, connected: false,
                  battery: BatteryReading::new(), backend: String::new(), status: String::new() }
    }
}

static SESSIONS: Mutex<BTreeMap<u64, Session>> = Mutex::new(BTreeMap::new());

fn RecordBattery(addr: u64, backend: &str, parsed: &BatteryReading) {
    if let Ok(mut g) = SESSIONS.lock() {
        if let Some(s) = g.get_mut(&addr) {
            MergeBattery(&mut s.battery, parsed);
            s.connected = true;
            s.backend = backend.to_string();
            s.starting = false;
            s.status = "connected".into();
        }
    }
}

fn SetSessionConnected(addr: u64, backend: &str, connected: bool, status: &str) {
    if let Ok(mut g) = SESSIONS.lock() {
        if let Some(s) = g.get_mut(&addr) {
            s.connected = connected;
            if !backend.is_empty() { s.backend = backend.to_string(); }
            s.status = status.to_string();
        }
    }
}

unsafe fn WaitStop(stop_evt: HANDLE, ms: u32) -> bool {
    WaitForSingleObject(stop_evt, ms) == WAIT_OBJECT_0
}

/// Runs one overlapped device-IOCTL to completion (or until the stop event / timeout fires).
unsafe fn OverlappedIoctlSync(h: HANDLE, code: u32, in_buf: *const u8, in_len: u32,
                              out_buf: *mut u8, out_len: u32, stop_evt: HANDLE, timeout_ms: u32)
                              -> Option<u32> {
    let io_evt = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
    if io_evt == std::ptr::null_mut() { return None; }
    let mut ov: OVERLAPPED = std::mem::zeroed();
    ov.hEvent = io_evt;
    let mut br = 0u32;
    let ok = DeviceIoControl(h, code, in_buf as *const c_void, in_len,
                             out_buf as *mut c_void, out_len, &mut br, &mut ov);
    let mut done = false;
    if ok != 0 {
        done = GetOverlappedResult(h, &mut ov, &mut br, 0) != 0;
    } else if GetLastError() == ERROR_IO_PENDING {
        let waits = [stop_evt, io_evt];
        let w = WaitForMultipleObjects(2, waits.as_ptr(), 0, timeout_ms);
        if w == WAIT_OBJECT_0 + 1 {
            done = GetOverlappedResult(h, &mut ov, &mut br, 0) != 0;
        } else {
            CancelIoEx(h, &mut ov);
            GetOverlappedResult(h, &mut ov, &mut br, 1);
        }
    }
    CloseHandle(io_evt);
    if done { Some(br) } else { None }
}

/// Same for one overlapped WriteFile; returns the written byte count.
unsafe fn OverlappedWriteSync(h: HANDLE, data: *const u8, len: u32, stop_evt: HANDLE, timeout_ms: u32)
                              -> Option<u32> {
    let io_evt = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
    if io_evt == std::ptr::null_mut() { return None; }
    let mut ov: OVERLAPPED = std::mem::zeroed();
    ov.hEvent = io_evt;
    let mut written = 0u32;
    let ok = WriteFile(h, data, len, &mut written, &mut ov);
    let mut done = false;
    if ok != 0 {
        done = GetOverlappedResult(h, &mut ov, &mut written, 0) != 0 && written == len;
    } else if GetLastError() == ERROR_IO_PENDING {
        let waits = [stop_evt, io_evt];
        let w = WaitForMultipleObjects(2, waits.as_ptr(), 0, timeout_ms);
        if w == WAIT_OBJECT_0 + 1 {
            done = GetOverlappedResult(h, &mut ov, &mut written, 0) != 0 && written == len;
        } else {
            CancelIoEx(h, &mut ov);
            GetOverlappedResult(h, &mut ov, &mut written, 1);
        }
    }
    CloseHandle(io_evt);
    if done { Some(written) } else { None }
}

/// The AAP handshake every backend sends after connecting: hello, host capabilities,
/// "send me the notifications", 150 ms apart (airpods_aap.cpp SendHandshakeSequence).
unsafe fn SendHandshakeSequence(mut send_fn: impl FnMut(*const u8, u32) -> bool, stop_evt: HANDLE) -> bool {
    send_fn(kHandshake.as_ptr(), kHandshake.len() as u32)
        && !WaitStop(stop_evt, 150)
        && send_fn(kHostCapabilities.as_ptr(), kHostCapabilities.len() as u32)
        && !WaitStop(stop_evt, 150)
        && send_fn(kRequestNotifications.as_ptr(), kRequestNotifications.len() as u32)
}

/// NTPodsAAP: synchronous buffered IOCTLs; the connect input is the 8-byte little-endian BT
/// address plus the 2-byte little-endian PSM. Receive uses a 4-byte timeout input; on a timeout
/// it checks the link state (2 = still connected) before giving up.
unsafe fn RunNtPodsSession(addr: u64, iface: &InterfaceEntry, stop_evt: HANDLE) -> bool {
    let wide = to_wide(&iface.path);
    let h = CreateFileW(wide.as_ptr(), windows_sys::Win32::Foundation::GENERIC_READ
        | windows_sys::Win32::Foundation::GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut());
    if h == INVALID_HANDLE_VALUE {
        SetSessionConnected(addr, iface.name, false, "open failed");
        return false;
    }

    let mut conn_in = [0u8; 10];
    for i in 0..8 { conn_in[i] = ((addr >> (i * 8)) & 0xFF) as u8; }
    conn_in[8] = (kPsm & 0xFF) as u8;
    conn_in[9] = (kPsm >> 8) as u8;
    let mut conn_out = [0u8; 8];
    let mut br = 0u32;
    if DeviceIoControl(h, kNtPodsConnect, conn_in.as_ptr() as *const c_void, conn_in.len() as u32,
                       conn_out.as_mut_ptr() as *mut c_void, conn_out.len() as u32, &mut br,
                       std::ptr::null_mut()) == 0 || br < 8 {
        SetSessionConnected(addr, iface.name, false, "connect ioctl failed");
        CloseHandle(h);
        return false;
    }
    let conn_success = u32::from_le_bytes([conn_out[0], conn_out[1], conn_out[2], conn_out[3]]);
    if conn_success == 0 {
        SetSessionConnected(addr, iface.name, false, "connect refused");
        CloseHandle(h);
        return false;
    }

    let send = |data: *const u8, len: u32| -> bool {
        let mut sbr = 0u32;
        DeviceIoControl(h, kNtPodsSend, data as *const c_void, len, std::ptr::null_mut(), 0,
                        &mut sbr, std::ptr::null_mut()) != 0
    };
    if !SendHandshakeSequence(send, stop_evt) {
        SetSessionConnected(addr, iface.name, false, "handshake failed");
        DeviceIoControl(h, kNtPodsDisconnect, std::ptr::null(), 0, std::ptr::null_mut(), 0,
                        &mut br, std::ptr::null_mut());
        CloseHandle(h);
        return WaitStop(stop_evt, 0);
    }
    SetSessionConnected(addr, iface.name, true, "handshaked");

    let mut recv_buf = [0u8; 1024];
    let timeout_ms: u32 = 1000;
    loop {
        if WaitStop(stop_evt, 0) { break; }
        let mut n = 0u32;
        let ok = DeviceIoControl(h, kNtPodsReceive, &timeout_ms as *const u32 as *const c_void, 4,
                                 recv_buf.as_mut_ptr() as *mut c_void, recv_buf.len() as u32,
                                 &mut n, std::ptr::null_mut());
        if ok != 0 {
            if n > 0 {
                if let Some(parsed) = ParseBatteryPacket(&recv_buf[..n as usize]) {
                    RecordBattery(addr, iface.name, &parsed);
                }
            }
            continue;
        }
        let err = GetLastError();
        if err == ERROR_SEM_TIMEOUT || err == ERROR_TIMEOUT || err == WAIT_TIMEOUT {
            let mut st = [0u8; 32];
            let mut st_bytes = 0u32;
            if DeviceIoControl(h, kNtPodsGetStatus, std::ptr::null(), 0,
                               st.as_mut_ptr() as *mut c_void, st.len() as u32, &mut st_bytes,
                               std::ptr::null_mut()) != 0 && st_bytes >= 4 {
                let state = u32::from_le_bytes([st[0], st[1], st[2], st[3]]);
                if state != 2 { break; }
                continue;
            }
        }
        break;
    }

    SetSessionConnected(addr, iface.name, false, "disconnected");
    let mut dbr = 0u32;
    DeviceIoControl(h, kNtPodsDisconnect, std::ptr::null(), 0, std::ptr::null_mut(), 0,
                    &mut dbr, std::ptr::null_mut());
    CloseHandle(h);
    true
}

/// PodPilotAap: overlapped IOCTLs (FILE_FLAG_OVERLAPPED). GetInfo first checks the driver is not
/// already attached to another device, then Connect + handshake + overlapped Receive.
unsafe fn RunPodPilotSession(addr: u64, iface: &InterfaceEntry, stop_evt: HANDLE) -> bool {
    let wide = to_wide(&iface.path);
    let h = CreateFileW(wide.as_ptr(), windows_sys::Win32::Foundation::GENERIC_READ
        | windows_sys::Win32::Foundation::GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING,
        FILE_FLAG_OVERLAPPED, std::ptr::null_mut());
    if h == INVALID_HANDLE_VALUE {
        SetSessionConnected(addr, iface.name, false, "open failed");
        return false;
    }

    let mut info = [0u8; 24];
    if let Some(br) = OverlappedIoctlSync(h, kPodPilotGetInfo, std::ptr::null(), 0,
                                          info.as_mut_ptr(), info.len() as u32, stop_evt, 1500) {
        if br >= 16 {
            let dev_addr = u64::from_le_bytes(info[8..16].try_into().unwrap());
            if dev_addr != 0 && dev_addr != addr {
                CloseHandle(h);
                return false;  // the driver serves another device
            }
        }
    }

    if OverlappedIoctlSync(h, kPodPilotConnect, std::ptr::null(), 0, std::ptr::null_mut(), 0,
                           stop_evt, 5000).is_none() {
        SetSessionConnected(addr, iface.name, false, "connect failed");
        CloseHandle(h);
        return false;
    }

    let send = |data: *const u8, len: u32| -> bool {
        OverlappedIoctlSync(h, kPodPilotSend, data, len, std::ptr::null_mut(), 0, stop_evt, 2000).is_some()
    };
    if !SendHandshakeSequence(send, stop_evt) {
        SetSessionConnected(addr, iface.name, false, "handshake failed");
        OverlappedIoctlSync(h, kPodPilotDisconnect, std::ptr::null(), 0, std::ptr::null_mut(), 0,
                            stop_evt, 1000);
        CloseHandle(h);
        return WaitStop(stop_evt, 0);
    }
    SetSessionConnected(addr, iface.name, true, "handshaked");

    let mut recv_buf = [0u8; 1024];
    loop {
        if WaitStop(stop_evt, 0) { break; }
        let io_evt = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if io_evt == std::ptr::null_mut() { break; }
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = io_evt;
        let mut n = 0u32;
        let mut has_data = false;
        let ok = DeviceIoControl(h, kPodPilotReceive, std::ptr::null(), 0,
                                 recv_buf.as_mut_ptr() as *mut c_void, recv_buf.len() as u32,
                                 &mut n, &mut ov);
        if ok != 0 {
            has_data = GetOverlappedResult(h, &mut ov, &mut n, 0) != 0;
        } else if GetLastError() == ERROR_IO_PENDING {
            loop {
                let waits = [stop_evt, io_evt];
                let w = WaitForMultipleObjects(2, waits.as_ptr(), 0, 1000);
                if w == WAIT_OBJECT_0 + 1 {
                    has_data = GetOverlappedResult(h, &mut ov, &mut n, 0) != 0;
                    break;
                }
                if w == WAIT_TIMEOUT { continue; }
                CancelIoEx(h, &mut ov);
                GetOverlappedResult(h, &mut ov, &mut n, 1);
                break;  // stop signalled: leaving the receive loop either way
            }
        } else {
            CloseHandle(io_evt);
            break;
        }
        CloseHandle(io_evt);
        if !has_data { break; }
        if n > 0 {
            if let Some(parsed) = ParseBatteryPacket(&recv_buf[..n as usize]) {
                RecordBattery(addr, iface.name, &parsed);
            }
        }
    }

    SetSessionConnected(addr, iface.name, false, "disconnected");
    OverlappedIoctlSync(h, kPodPilotDisconnect, std::ptr::null(), 0, std::ptr::null_mut(), 0,
                        stop_evt, 1000);
    CloseHandle(h);
    true
}

/// MagicAAP: plain overlapped WriteFile / ReadFile; the stream goes through
/// ExtractBatteryPackets (battery notifications share the channel with other AAP traffic).
unsafe fn RunMagicAapSession(addr: u64, iface: &InterfaceEntry, stop_evt: HANDLE) -> bool {
    let wide = to_wide(&iface.path);
    let h = CreateFileW(wide.as_ptr(), windows_sys::Win32::Foundation::GENERIC_READ
        | windows_sys::Win32::Foundation::GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING,
        FILE_FLAG_OVERLAPPED, std::ptr::null_mut());
    if h == INVALID_HANDLE_VALUE {
        SetSessionConnected(addr, iface.name, false, "open failed");
        return false;
    }

    let send = |data: *const u8, len: u32| -> bool {
        OverlappedWriteSync(h, data, len, stop_evt, 2000).is_some()
    };
    if !SendHandshakeSequence(send, stop_evt) {
        SetSessionConnected(addr, iface.name, false, "handshake failed");
        CloseHandle(h);
        return WaitStop(stop_evt, 0);
    }
    SetSessionConnected(addr, iface.name, true, "handshaked");

    let mut recv_buf = [0u8; 2048];
    let mut stream: Vec<u8> = Vec::new();
    loop {
        if WaitStop(stop_evt, 0) { break; }
        let io_evt = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if io_evt == std::ptr::null_mut() { break; }
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = io_evt;
        let mut n = 0u32;
        let mut has_data = false;
        let ok = ReadFile(h, recv_buf.as_mut_ptr(), recv_buf.len() as u32,
                          &mut n, &mut ov);
        if ok != 0 {
            has_data = GetOverlappedResult(h, &mut ov, &mut n, 0) != 0;
        } else if GetLastError() == ERROR_IO_PENDING {
            loop {
                let waits = [stop_evt, io_evt];
                let w = WaitForMultipleObjects(2, waits.as_ptr(), 0, 1000);
                if w == WAIT_OBJECT_0 + 1 {
                    has_data = GetOverlappedResult(h, &mut ov, &mut n, 0) != 0;
                    break;
                }
                if w == WAIT_TIMEOUT { continue; }
                CancelIoEx(h, &mut ov);
                GetOverlappedResult(h, &mut ov, &mut n, 1);
                break;  // stop signalled
            }
        } else {
            CloseHandle(io_evt);
            break;
        }
        CloseHandle(io_evt);
        if !has_data { break; }
        if n > 0 {
            stream.extend_from_slice(&recv_buf[..n as usize]);
            let mut delta = BatteryReading::new();
            if ExtractBatteryPackets(&mut stream, &mut delta) {
                RecordBattery(addr, iface.name, &delta);
            }
        }
    }

    SetSessionConnected(addr, iface.name, false, "disconnected");
    CloseHandle(h);
    true
}

/// A Win32 handle that may be moved into the session thread: the handle value is a plain
/// process-wide object reference, and the session thread owns this event exclusively.
struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}

/// The background thread behind EnsureSession: tries each candidate bridge until one connects,
/// then keeps the AAP session alive, reporting readings into SESSIONS.
unsafe fn SessionThreadProc(addr: u64, stop: SendHandle, candidates: Vec<InterfaceEntry>) {
    let stop_evt = stop.0;
    for iface in &candidates {
        if WaitStop(stop_evt, 0) { break; }
        let handled = match iface.kind {
            BK_NTPODS => RunNtPodsSession(addr, iface, stop_evt),
            BK_PODPILOT => RunPodPilotSession(addr, iface, stop_evt),
            _ => RunMagicAapSession(addr, iface, stop_evt),
        };
        if handled { break; }
    }
    CloseHandle(stop_evt);
    if let Ok(mut g) = SESSIONS.lock() {
        if let Some(s) = g.get_mut(&addr) {
            s.running = false;
            s.starting = false;
            s.connected = false;
            s.last_attempt = now_ms();
        }
    }
}

/// Starts an AAP session for a connected Apple BT device if none is running and the 15 s retry
/// backoff has passed. The session thread reports into SESSIONS; poll reads the cache.
fn EnsureSession(addr: u64) {
    if addr == 0 { return; }
    let now = now_ms();
    let candidates = {
        let g = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        match g.get(&addr) {
            Some(s) if s.running || now.saturating_sub(s.last_attempt) < kRetryBackoffMs => return,
            _ => {}
        }
        drop(g);
        FindMatchingInterfaces(addr)
    };
    if candidates.is_empty() { return; }

    let stop_evt = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if stop_evt == std::ptr::null_mut() { return; }
    {
        let mut g = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g.get(&addr) {
            if s.running || now.saturating_sub(s.last_attempt) < kRetryBackoffMs {
                unsafe { CloseHandle(stop_evt); }
                return;
            }
        }
        let s = g.entry(addr).or_insert_with(Session::new);
        s.running = true;
        s.starting = true;
        s.last_attempt = now;
        s.connected = false;
        s.status = "starting".into();
    }
    let stop = SendHandle(stop_evt);
    let _ = std::thread::Builder::new()
        .name(format!("aap-{addr:012X}"))
        .spawn(move || unsafe { SessionThreadProc(addr, stop, candidates) });
}

// ---- the poll entry ------------------------------------------------------------------------------

struct AppleDevice { name: String, addr: u64 }

fn FormatMac(addr: u64) -> String { format!("{:012X}", addr & 0xFFFFFFFF_FFFF_FFFF) }

fn Pct(v: i32) -> String { if v < 0 { "?".into() } else { format!("{v}%") } }

/// Connected Apple audio devices over Classic Bluetooth (BTHENUM\DEV_ device nodes that Windows
/// reports as connected), the devices an AAP session can attach to.
fn FindConnectedApple() -> Vec<AppleDevice> {
    let mut out: Vec<AppleDevice> = Vec::new();
    unsafe {
        let di = SetupDiGetClassDevsW(std::ptr::null(), to_wide("BTHENUM").as_ptr(),
                                      std::ptr::null_mut(), DIGCF_ALLCLASSES | DIGCF_PRESENT);
        if di == -1 { return out; }  // INVALID_HANDLE_VALUE (HDEVINFO is isize)
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut i = 0u32;
        while SetupDiEnumDeviceInfo(di, i, &mut dd) != 0 {
            i += 1;
            let mut inst = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(di, &dd, inst.as_mut_ptr(), 512,
                                           std::ptr::null_mut()) == 0 { continue; }
            // The device node itself: BTHENUM\DEV_<12 hex digits address>\...
            let inst_s = wide_to_string(&inst);
            let bytes = inst_s.as_bytes();
            if bytes.len() < 12 || !bytes[..12].eq_ignore_ascii_case(b"BTHENUM\\DEV_") { continue; }
            let hex: String = inst_s[12..].chars().take(12).collect();
            if hex.chars().count() != 12 { continue; }
            let Ok(addr) = u64::from_str_radix(&hex, 16) else { continue };
            if addr == 0 { continue; }

            let mut t: u32 = 0;
            let mut conn: u8 = 0;  // DEVPROP_BOOLEAN
            if SetupDiGetDevicePropertyW(di, &dd, &kIsConnected, &mut t, &mut conn, 1,
                                         std::ptr::null_mut(), 0) == 0
                || t != DEVPROP_TYPE_BOOLEAN || conn == 0 {
                continue;  // never open a session for a device that is not connected
            }
            let mut name = [0u16; 256];
            if SetupDiGetDevicePropertyW(di, &dd, &DEVPKEY_Device_FriendlyName, &mut t,
                                         name.as_mut_ptr() as *mut u8,
                                         ((name.len() - 1) * 2) as u32, std::ptr::null_mut(), 0) == 0
                || t != DEVPROP_TYPE_STRING {
                continue;
            }
            let name_s = wide_to_string(&name);
            let lower = name_s.to_lowercase();
            if !lower.contains("airpods") && !lower.contains("beats") && !lower.contains("powertek") {
                continue;  // only Apple / Beats audio devices speak AAP
            }
            out.push(AppleDevice { name: name_s, addr });
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    out
}

pub fn poll_airpods_aap(ctx: &mut PollContext) {
    let devices = FindConnectedApple();
    if devices.is_empty() { return; }
    for d in &devices { EnsureSession(d.addr); }

    for d in &devices {
        // Report the cached reading; while a session is still handshaking there is nothing to show.
        let snap = {
            let g = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
            g.get(&d.addr)
                .filter(|s| s.connected && s.battery.has_any())
                .map(|s| (s.backend.clone(), s.battery))
        };
        let Some((backend, b)) = snap else { continue };

        let mut st = DeviceStatus::default();
        st.name = d.name.clone();
        st.kind = DeviceKind::Headset;
        if b.single_model {
            st.percent = b.single;
            st.charging = b.single_charging;
            st.detail = format!("{} {}", Pct(b.single), backend);
        } else {
            // Prefer the lower discharging bud (the one in use); only show charging when every
            // online bud is charging -- the same rule the BLE AirPods driver applies.
            let mut dis_lo: i32 = -1;
            let mut chg_lo: i32 = -1;
            if b.left >= 0 {
                let dst = if b.left_charging { &mut chg_lo } else { &mut dis_lo };
                if *dst < 0 || b.left < *dst { *dst = b.left; }
            }
            if b.right >= 0 {
                let dst = if b.right_charging { &mut chg_lo } else { &mut dis_lo };
                if *dst < 0 || b.right < *dst { *dst = b.right; }
            }
            if dis_lo >= 0 {
                st.percent = dis_lo;
            } else if chg_lo >= 0 {
                st.percent = chg_lo;
                st.charging = true;
            } else {
                st.percent = b.box_;
                st.charging = b.box_charging;
            }
            let bolt = |on: bool| if on { "\u{26A1}" } else { "" };
            st.detail = format!("L {}{}  R {}{}  case {}{}  ({})",
                                Pct(b.left), bolt(b.left_charging), Pct(b.right), bolt(b.right_charging),
                                Pct(b.box_), bolt(b.box_charging), backend);
            if b.left >= 0 { st.batteries.push(BatteryCell { name: "Left".into(), percent: b.left, charging: b.left_charging }); }
            if b.right >= 0 { st.batteries.push(BatteryCell { name: "Right".into(), percent: b.right, charging: b.right_charging }); }
            if b.box_ >= 0 { st.batteries.push(BatteryCell { name: "Case".into(), percent: b.box_, charging: b.box_charging }); }
        }
        st.via = "Bluetooth".into();
        st.grace_sec = 300;

        // Upgrade the BLE driver's entry in place when it already listed this device ...
        if let Some(slot) = ctx.out.iter_mut().find(|o| {
            o.key.starts_with("airpods:") && o.name.eq_ignore_ascii_case(d.name.trim())
        }) {
            slot.percent = st.percent;
            slot.charging = st.charging;
            slot.detail = st.detail;
            slot.batteries = st.batteries;
            continue;
        }
        // ... otherwise push a separate AAP entry (never colliding with "airpods:<pid>:<name>").
        st.key = format!("airpods_aap:{}", FormatMac(d.addr));
        ctx.out.push(st);
    }
}

// ---- tests (tests/airpods_protocol_test.cpp, AAP parts) -------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_battery_packets() {
        // 1%-granular discharging (AirPods Max style).
        let max_discharging: Vec<u8> = vec![
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01,
            0x01, 0x01, 0x49, 0x02, 0x01  // 73%, discharging (0x02)
        ];
        let r = ParseBatteryPacket(&max_discharging).unwrap();
        assert!(r.single_model);
        assert_eq!(r.single, 73);
        assert!(!r.single_charging);
        assert_eq!((r.left, r.right, r.box_), (-1, -1, -1));

        // Full 100%, charging (0x01).
        let max_charging: Vec<u8> = vec![
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01,
            0x01, 0x01, 0x64, 0x01, 0x01  // 100%, charging
        ];
        let r = ParseBatteryPacket(&max_charging).unwrap();
        assert!(r.single_model && r.single == 100 && r.single_charging);
    }

    #[test]
    fn dual_bud_plus_case() {
        // AirPods Pro: 0x02 discharging, 0x05 charging in case, 0x01 charging.
        let pro: Vec<u8> = vec![
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03,
            0x02, 0x01, 0x5B, 0x02, 0x01,  // Right 91%, discharging
            0x04, 0x01, 0x4E, 0x05, 0x01,  // Left 78%, charging in case
            0x08, 0x01, 0x2A, 0x01, 0x01   // Case 42%, charging
        ];
        let r = ParseBatteryPacket(&pro).unwrap();
        assert!(!r.single_model);
        assert_eq!(r.right, 91);
        assert!(!r.right_charging);
        assert_eq!(r.left, 78);
        assert!(r.left_charging);
        assert_eq!(r.box_, 42);
        assert!(r.box_charging);
    }

    #[test]
    fn sentinels_do_not_overwrite() {
        let mut state = BatteryReading::new();
        let full: Vec<u8> = vec![
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03,
            0x02, 0x01, 0x53, 0x02, 0x01,  // Right 83%
            0x04, 0x01, 0x55, 0x02, 0x01,  // Left 85%
            0x08, 0x01, 0x3D, 0x02, 0x01   // Case 61%
        ];
        MergeBattery(&mut state, &ParseBatteryPacket(&full).unwrap());
        assert_eq!((state.left, state.right, state.box_), (85, 83, 61));

        // Lid closed: case disconnected (0x04) with level 0, right updates, left slot 0xFF unknown.
        let partial: Vec<u8> = vec![
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03,
            0x02, 0x01, 0x52, 0x02, 0x01,  // Right 82%
            0x04, 0x01, 0xFF, 0x02, 0x01,  // Left 0xFF (unknown)
            0x08, 0x01, 0x00, 0x04, 0x01   // Case disconnected (0x04)
        ];
        MergeBattery(&mut state, &ParseBatteryPacket(&partial).unwrap());
        assert_eq!(state.right, 82);
        assert_eq!(state.left, 85);   // preserved
        assert_eq!(state.box_, 61);   // preserved

        // All disconnected or (0x00, 0) sentinel fails cleanly.
        let all_disconnected: Vec<u8> = vec![
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x02,
            0x04, 0x01, 0x00, 0x04, 0x01,
            0x08, 0x01, 0x00, 0x00, 0x01
        ];
        assert!(ParseBatteryPacket(&all_disconnected).is_none());
    }

    #[test]
    fn malformed_packets_rejected() {
        let wrong_opcode: Vec<u8> = vec![0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x01, 0x01, 0x01, 0x50, 0x02, 0x01];
        assert!(ParseBatteryPacket(&wrong_opcode).is_none());
        let truncated: Vec<u8> = vec![0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01, 0x01, 0x01, 0x50, 0x02];
        assert!(ParseBatteryPacket(&truncated).is_none());
        let zero_count: Vec<u8> = vec![0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x00];
        assert!(ParseBatteryPacket(&zero_count).is_none());
        let count_five: Vec<u8> = vec![
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x05,
            0x01, 0x01, 0x50, 0x02, 0x01, 0x02, 0x01, 0x50, 0x02, 0x01,
            0x04, 0x01, 0x50, 0x02, 0x01, 0x08, 0x01, 0x50, 0x02, 0x01,
            0x01, 0x01, 0x50, 0x02, 0x01
        ];
        assert!(ParseBatteryPacket(&count_five).is_none());
        let over_100: Vec<u8> = vec![0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01, 0x01, 0x01, 0x65, 0x02, 0x01];
        assert!(ParseBatteryPacket(&over_100).is_none());
    }

    #[test]
    fn stream_extraction() {
        let mut stream: Vec<u8> = Vec::new();
        let mut merged = BatteryReading::new();

        // Chunk 1: ear detection packet + first half of a battery packet (header split).
        let chunk1: Vec<u8> = vec![
            0x99, 0x88,  // noise
            0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x01,  // ear detection
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x02,        // battery header (count=2)
            0x04, 0x01, 0x43                                 // partial left=67%
        ];
        stream.extend_from_slice(&chunk1);
        assert!(!ExtractBatteryPackets(&mut stream, &mut merged));
        assert_eq!(stream.len(), 10);  // incomplete battery frame retained

        // Chunk 2: rest of the frame + a newer single-battery frame + trailing partial prefix.
        let chunk2: Vec<u8> = vec![
            0x02, 0x01, 0x02, 0x01, 0x44, 0x01, 0x01,        // completes left=67% dis, right=68% chg
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01,
            0x04, 0x01, 0x42, 0x02, 0x01,                    // newer left=66% dis
            0x04, 0x00                                       // partial header prefix for next chunk
        ];
        stream.extend_from_slice(&chunk2);
        assert!(ExtractBatteryPackets(&mut stream, &mut merged));
        assert_eq!(merged.left, 66);
        assert!(!merged.left_charging);
        assert_eq!(merged.right, 68);
        assert!(merged.right_charging);
        assert_eq!(stream, vec![0x04, 0x00]);

        // Garbage buffer over 4096 bytes stays bounded.
        let mut junk = vec![0xAA; 5000];
        let mut junk_out = BatteryReading::new();
        assert!(!ExtractBatteryPackets(&mut junk, &mut junk_out));
        assert!(junk.is_empty());
    }

    #[test]
    fn mac_from_interface_path() {
        assert_eq!(ExtractMacFromPath(r"\\?\NTPods#AAP#8CB85D4C0F98#5&1a2b&0"),
                   0x8CB85D4C0F98);
        assert_eq!(ExtractMacFromPath(r"\\?\podpilot\{C0FFEE00-1337}\dev_A1B2C3D4E5F6"),
                   0xA1B2C3D4E5F6);
        // No MAC token: 0 (the caller then relies on the single-backend rule).
        assert_eq!(ExtractMacFromPath(r"\\?\magic\aap\device"), 0);
        // A 12-hex token inside braces does not count.
        assert_eq!(ExtractMacFromPath(r"\\?\x\{A1B2C3D4E5F6}\y"), 0);
    }
}