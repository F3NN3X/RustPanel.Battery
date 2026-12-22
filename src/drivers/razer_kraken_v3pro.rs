//! Razer Kraken V3 Pro headset over its HyperSpeed dongle (1532:052C).
//!
//! Not the Razer HID protocol: the dongle's HID interface has media keys only; its settings
//! channel is the USB CDC serial port (interface 4, "USB Serial Device (COMn)"). Protocol as
//! documented by razer-peripherals-protocol (github.com/immortalbob/razer-peripherals-protocol,
//! razer-kraken-v3-pro.md, from USB captures of Synapse, observed on Windows with the inbox
//! usbser driver) and OmaKraken (MIT, github.com/Dankestrick/OmaKraken). HCI-style frames at
//! 9600 8N1:
//!
//!   request  01 F3 FF 18 02 20 24 00 ... 00            28 bytes: vendor command FFF3, read (20), command 24
//!   reply    04 0E 1C 01 F3 FF 00 02 20 24 V0 V1 V2 V3  31 bytes; V0 bit 2 = charging, V3 = level % (10 % steps)
//!   events   04 FF 01 E8 / E9                          headset link up / down
//!
//! A headset that is off gives no reply at all. Only this read is sent. The port can have one
//! owner only, so nothing is opened while Razer Synapse runs (it would lose the headset
//! otherwise). Ported from razer_kraken_v3pro.cpp.
#![allow(non_snake_case)]  // the DCB and PROCESSENTRY32W keep the winbase.h / tlhelp32.h member names

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiOpenDevRegKey, DICS_FLAG_GLOBAL, DIGCF_PRESENT, DIREG_DEV,
    GUID_DEVCLASS_PORTS, SP_DEVINFO_DATA,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, OPEN_EXISTING};
use windows_sys::Win32::System::Registry::{RegCloseKey, RegQueryValueExW, KEY_READ, REG_SZ};

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::{now_ms, to_wide, wide_to_string};

const VID: u16 = 0x1532;
const PID: u16 = 0x052C;

// ---- Razer Synapse process check (tlhelp32.h; windows-sys gates ToolHelp behind a feature the
// crate does not enable, so the three functions are declared as kernel32 exports) ---------------------

const TH32CS_SNAPPROCESS: u32 = 0x00000002;

#[repr(C)]
struct ProcessEntry32W {
    dwSize: u32,
    cntUsage: u32,
    th32ProcessID: u32,
    th32DefaultHeapID: usize, // ULONG_PTR
    th32ModuleID: u32,
    th32ParentProcessID: u32,
    pcPriClassBase: i32,
    dwFlags: u32,
    szExeFile: [u16; 260], // MAX_PATH, wide
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, processId: u32) -> HANDLE;
    fn Process32FirstW(snapshot: HANDLE, entry: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(snapshot: HANDLE, entry: *mut ProcessEntry32W) -> i32;
}

/// True while Razer Synapse (or anything whose process name starts with "razer synapse") runs.
/// A snapshot failure counts as running: better to skip than to steal the port (the C++
/// `SynapseRunning`).
fn SynapseRunning() -> bool {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE { return true; }
        let mut e: ProcessEntry32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<ProcessEntry32W>() as u32;
        let mut found = false;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            let n = wide_to_string(&e.szExeFile).to_lowercase();
            if n.starts_with("razer synapse") { found = true; break; }
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
        found
    }
}

// ---- the dongle's virtual COM ports --------------------------------------------------------------------

/// COM port names of the present VID_1532&PID_052C devices (the C++ `FindPorts`).
fn FindPorts() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    unsafe {
        let di = SetupDiGetClassDevsW(&GUID_DEVCLASS_PORTS, std::ptr::null(), std::ptr::null_mut(),
                                      DIGCF_PRESENT);
        if di == -1 { return out; }  // INVALID_HANDLE_VALUE (HDEVINFO is isize)
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut i = 0u32;
        while SetupDiEnumDeviceInfo(di, i, &mut dd) != 0 {
            i += 1;
            let mut inst = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(di, &dd, inst.as_mut_ptr(), 512, std::ptr::null_mut()) == 0 {
                continue;
            }
            let id = wide_to_string(&inst);
            if !id.to_uppercase().contains("VID_1532&PID_052C") { continue; }
            let k = SetupDiOpenDevRegKey(di, &dd, DICS_FLAG_GLOBAL, 0, DIREG_DEV, KEY_READ);
            if k == INVALID_HANDLE_VALUE { continue; }
            let mut name = [0u16; 32];
            let mut sz: u32 = (name.len() * 2 - 2) as u32;  // sizeof(name) - sizeof(wchar_t)
            let mut ty: u32 = 0;
            let port_name = to_wide("PortName");
            if RegQueryValueExW(k, port_name.as_ptr(), std::ptr::null(), &mut ty,
                                name.as_mut_ptr() as *mut u8, &mut sz) == ERROR_SUCCESS && ty == REG_SZ {
                out.push(wide_to_string(&name));
            }
            RegCloseKey(k);
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    out
}

// ---- pure status-frame search (the C++ `FindStatus`, unit-testable) ------------------------------------

/// Finds the 31-byte status reply inside the byte stream (frames may share reads or follow
/// unsolicited events). HCI frame: [0x04][opcode lo/hi][length][params...]; the reply has opcode
/// 0x1C0E, vendor F3 FF, read 20, command 24, and V3 (params[9]) a plausible level. Returns
/// (level %, charging) of the first matching frame.
fn FindStatus(buf: &[u8]) -> Option<(i32, bool)> {
    let mut i = 0usize;
    while i < buf.len() {
        if buf[i] != 0x04 { i += 1; continue; }
        if i + 2 >= buf.len() { return None; }
        let end = i + 3 + buf[i + 2] as usize;
        if end > buf.len() { return None; }
        let p = &buf[i..end];
        if end - i >= 14 && p[1] == 0x0E && p[2] == 0x1C && p[3] == 0x01 && p[4] == 0xF3
            && p[5] == 0xFF && p[7] == 0x02 && p[8] == 0x20 && p[9] == 0x24 && p[13] <= 100 {
            return Some((p[13] as i32, (p[10] & 0x04) != 0));
        }
        i = end;
    }
    None
}

// ---- the serial query (the C++ poll body) ----------------------------------------------------------------
// windows-sys gates the comm functions behind its Win32_Devices_Communication feature, which the
// crate does not enable; the ABI is declared here exactly as winbase.h / winbasep.h define it
// (same shapes as atk_serial.rs).

#[repr(C)]
struct DCB {
    DCBlength: u32,
    BaudRate: u32,
    f: u32,  // the fBinary..fDummy2 bitfield union of winbase.h (bits below)
    wReserved: u16,
    XonLim: u16,
    XoffLim: u16,
    ByteSize: u8,
    Parity: u8,
    StopBits: u8,
    XonChar: i8,
    XoffChar: i8,
    ErrorChar: i8,
    EofChar: i8,
    EvtChar: i8,
    wReserved1: u16,
}

#[repr(C)]
struct COMMTIMEOUTS {
    ReadIntervalTimeout: u32,
    ReadTotalTimeoutMultiplier: u32,
    ReadTotalTimeoutConstant: u32,
    WriteTotalTimeoutMultiplier: u32,
    WriteTotalTimeoutConstant: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCommState(h: HANDLE, dcb: *mut DCB) -> i32;
    fn SetCommState(h: HANDLE, dcb: *const DCB) -> i32;
    fn SetCommTimeouts(h: HANDLE, timeouts: *const COMMTIMEOUTS) -> i32;
    fn PurgeComm(h: HANDLE, flags: u32) -> i32;
}

// DCB flag bits (winbase.h bitfields packed into DCB.f)
const F_BINARY: u32 = 1;                // bit 0: fBinary
const F_DTR_CONTROL: u32 = 0b11 << 4;   // bits 4-5: fDtrControl (2 bits)
const F_RTS_CONTROL: u32 = 0b11 << 12;  // bits 12-13: fRtsControl (2 bits)
const DTR_CONTROL_ENABLE: u32 = 1;
const RTS_CONTROL_ENABLE: u32 = 1;
const CBR_9600: u32 = 9600;
const NOPARITY: u8 = 0;
const ONESTOPBIT: u8 = 0;
const PURGE_RXCLEAR: u32 = 8;
const PURGE_TXCLEAR: u32 = 4;

/// 28-byte request: vendor command FFF3, read (20), command 24, zero-filled.
const REQUEST: [u8; 28] = {
    let mut r = [0u8; 28];
    r[0] = 0x01;
    r[1] = 0xF3;
    r[2] = 0xFF;
    r[3] = 0x18;
    r[4] = 0x02;
    r[5] = 0x20;
    r[6] = 0x24;
    r
};

/// Opens the port at 9600 8N1 and writes the request (false on failure).
fn QueryPort(port: &str) -> Option<(i32, bool)> {
    unsafe {
        let path = to_wide(&format!("\\\\.\\{port}"));
        let h = CreateFileW(path.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, std::ptr::null(),
                            OPEN_EXISTING, 0, std::ptr::null_mut());
        if h == INVALID_HANDLE_VALUE { return None; }
        let mut dcb: DCB = std::mem::zeroed();
        dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
        GetCommState(h, &mut dcb);
        dcb.BaudRate = CBR_9600;
        dcb.ByteSize = 8;
        dcb.Parity = NOPARITY;
        dcb.StopBits = ONESTOPBIT;
        // fBinary = TRUE; fOutxCtsFlow = fOutxDsrFlow = FALSE; fDtrControl = DTR_CONTROL_ENABLE;
        // fRtsControl = RTS_CONTROL_ENABLE; fOutX = fInX = FALSE
        dcb.f = (dcb.f & !(F_DTR_CONTROL | F_RTS_CONTROL))
                | F_BINARY
                | (DTR_CONTROL_ENABLE << 4)
                | (RTS_CONTROL_ENABLE << 12);
        let mut to: COMMTIMEOUTS = std::mem::zeroed();
        to.ReadIntervalTimeout = 50;
        to.ReadTotalTimeoutConstant = 200;
        to.WriteTotalTimeoutConstant = 300;
        if SetCommState(h, &dcb) == 0 || SetCommTimeouts(h, &to) == 0 {
            CloseHandle(h);
            return None;
        }
        PurgeComm(h, PURGE_RXCLEAR | PURGE_TXCLEAR);
        let mut n: u32 = 0;
        if WriteFile(h, REQUEST.as_ptr(), REQUEST.len() as u32, &mut n, std::ptr::null_mut()) == 0
            || n != REQUEST.len() as u32 {
            CloseHandle(h);
            return None;
        }
        let mut buf: Vec<u8> = Vec::new();
        let end = now_ms() + 700;
        let mut found = None;
        while found.is_none() && (end as i64 - now_ms() as i64) > 0 && buf.len() < 4096 {
            let mut chunk = [0u8; 128];
            let mut n: u32 = 0;
            if ReadFile(h, chunk.as_mut_ptr(), chunk.len() as u32, &mut n, std::ptr::null_mut()) == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n as usize]);
            found = FindStatus(&buf);
        }
        CloseHandle(h);
        found
    }
}

pub fn poll_razer_kraken_v3pro(ctx: &mut PollContext) {
    // The dongle's HID interface shows it is plugged in; only then are serial ports looked up.
    if ctx.is_claimed(VID, PID) || SynapseRunning() { return; }
    for port in FindPorts() {
        // A headset that is off gives no reply at all (still a status entry: connected = false).
        let (percent, charging) = QueryPort(&port).unwrap_or((-1, false));
        let mut s = DeviceStatus::default();
        s.key = "razer:kraken-v3-pro".into();
        s.name = "Razer Kraken V3 Pro".into();
        s.kind = DeviceKind::Headset;
        s.via = "2.4 GHz receiver".into();
        s.grace_sec = 300;
        s.percent = percent;
        s.charging = charging;
        s.connected = percent >= 0;
        ctx.add(s, VID, PID);
        return;  // one dongle: the first port that opened is it
    }
}

// ---- tests (mirroring the frame checks of the C++ protocol) -----------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 31-byte reply frame: opcode 0x1C0E, vendor F3 FF, read 20, command 24, V0..V3.
    fn reply(level: u8, charging: bool) -> Vec<u8> {
        let v0 = if charging { 0x04 } else { 0x00 };
        vec![0x04, 0x0E, 0x1C, 0x01, 0xF3, 0xFF, 0x00, 0x02, 0x20, 0x24, v0, 0x00, 0x00, level,
             0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
             0x00, 0x00, 0x00]
    }

    #[test]
    fn status_reply() {
        let r = reply(80, false);
        assert_eq!(r.len(), 31);
        assert_eq!(FindStatus(&r), Some((80, false)));
        assert_eq!(FindStatus(&reply(40, true)), Some((40, true)));
    }

    #[test]
    fn reply_after_events() {
        // The headset pushes link up/down events first; the finder skips over them.
        let mut buf: Vec<u8> = vec![0x04, 0x01, 0x04, 0xE8, 0x00, 0x00, 0x00];
        buf.extend_from_slice(&reply(60, false));
        assert_eq!(FindStatus(&buf), Some((60, false)));
    }

    #[test]
    fn no_reply_is_none() {
        assert_eq!(FindStatus(&[]), None);
        assert_eq!(FindStatus(&[0x04, 0x01, 0x04, 0xE9, 0x00, 0x00, 0x00]), None);
    }

    #[test]
    fn truncated_frame_is_none() {
        let mut r = reply(80, false);
        r.truncate(20); // frame promises 31 bytes but only 20 arrived
        assert_eq!(FindStatus(&r), None);
    }

    #[test]
    fn implausible_level_is_not_status() {
        let mut r = reply(0, false);
        r[13] = 200; // V3 = 200 % > 100: not a battery reply
        assert_eq!(FindStatus(&r), None);
    }

    #[test]
    fn level_zero_is_valid() {
        assert_eq!(FindStatus(&reply(0, true)), Some((0, true)));
    }
}