//! HUAWEI FreeBuds 6 earbuds (read-only Bluetooth Classic RFCOMM battery query).
//! Windows shows no battery level for them, so the buds are asked directly over the standard
//! SPP service {00001101-0000-1000-8000-00805f9b34fb}: a 14-byte query is sent and the answer
//! carries the left, right and case levels plus their charging state (frame format inlined below,
//! from huawei_freebuds_protocol.h; protocol reference https://mmk.pw/en/posts/freebuds-4i-proto/,
//! battery query and response format verified on HUAWEI FreeBuds 6).
//! Only paired devices that Windows reports as connected and whose name is exactly
//! "huawei freebuds 6" / "freebuds 6" (case-insensitive) are tried. If another app holds the
//! RFCOMM channel, the earbuds are skipped. A session gate (bt_session_gate.h) keeps at most one
//! session per device every 5 min and reuses the last reading in between; a device that does not
//! answer backs off 5/10/20/30 min and is forgotten when it disconnects.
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
    DEVPKEY_Device_FriendlyName, DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_STRING,
};
use windows_sys::Win32::Foundation::DEVPROPKEY;
use windows_sys::Win32::Networking::WinSock::{
    closesocket, connect, getsockopt, ioctlsocket, recv, select, send, socket, WSAGetLastError,
    WSAStartup, FD_SET, FIONBIO, INVALID_SOCKET, SOCKADDR, SOCK_STREAM, SOCKET, SOL_SOCKET,
    SO_ERROR, TIMEVAL, WSADATA, WSAEWOULDBLOCK,
};

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::{now_ms, to_wide, wide_to_string};

// {00001101-0000-1000-8000-00805f9b34fb} standard Serial Port Profile
const kSpp: GUID = GUID::from_u128(0x00001101_0000_1000_8000_00805f9b34fb);

// DEVPKEY_Device_IsConnected ({83da6326-97a6-4088-9453-a1923f573b29}, pid 15)
const kIsConnected: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x83da6326_97a6_4088_9453_a1923f573b29),
    pid: 15,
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

// ---- Huawei FreeBuds 6 battery frames (huawei_freebuds_protocol.h) ------------------------------
// Read-only MDN/SPP frames, kept independent of Win32 so captured frames can be checked without
// the earbuds.
//
// Frame: 5a [size BE16] 00 01 [type/len TLV...] [crc BE16], total = size + 5;
//   crc = CRC-16/CCITT (poly 0x1021, init 0) over everything but the two crc bytes;
//   TLV type 2, len 3: left, right, case levels (0 outside 1..=100 = not reported);
//   TLV type 3, len 3: charging flags (1 = charging).
// Query: 5a 00 09 00 01 08 01 00 02 00 03 00 + crc BE16 (14 bytes).

#[derive(Clone, Copy, Debug, PartialEq)]
struct Battery {
    level: [i32; 3],    // left, right, case; -1 = not reported / not connected
    charging: [bool; 3],
}
impl Default for Battery {
    fn default() -> Self {
        Battery { level: [-1, -1, -1], charging: [false, false, false] }
    }
}

fn Matches(name: &str) -> bool {
    let n = name.to_lowercase();
    n == "huawei freebuds 6" || n == "freebuds 6"
}

fn Crc(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

fn Query() -> [u8; 14] {
    let mut q = [0x5a_u8, 0, 9, 0, 1, 8, 1, 0, 2, 0, 3, 0, 0, 0];
    let crc = Crc(&q[..12]);
    q[12] = (crc >> 8) as u8;
    q[13] = crc as u8;
    q
}

fn ParseFrame(p: &[u8], out: &mut Battery) -> bool {
    let n = p.len();
    if n < 8 || p[0] != 0x5a || p[3] != 0 || p[4] != 1 || (p[5] != 8 && p[5] != 0x27) { return false; }
    if (((p[1] as u32) << 8 | p[2] as u32) + 5) as usize != n { return false; }
    let crc = ((p[n - 2] as u16) << 8) | p[n - 1] as u16;
    if Crc(&p[..n - 2]) != crc { return false; }
    let mut b = Battery::default();
    let mut split = false;
    let mut i = 6;
    while i < n - 2 {
        if n - 2 - i < 2 { return false; }
        let typ = p[i]; i += 1;
        let len = p[i] as usize; i += 1;
        if len > n - 2 - i { return false; }
        if typ == 2 && len == 3 {
            split = true;
            for j in 0..3 {
                b.level[j] = if p[i + j] >= 1 && p[i + j] <= 100 { p[i + j] as i32 } else { -1 };
            }
        }
        if typ == 3 && len == 3 {
            for j in 0..3 { b.charging[j] = p[i + j] == 1; }
        }
        i += len;
    }
    if !split || (b.level[0] < 0 && b.level[1] < 0 && b.level[2] < 0) { return false; }
    *out = b;
    true
}

// Scans a received byte stream for a battery frame. Returns true on the first valid one.
fn FindBattery(p: &[u8], out: &mut Battery) -> bool {
    let n = p.len();
    let mut i = 0;
    while i + 8 <= n {
        if p[i] != 0x5a { i += 1; continue; }
        let size = (((p[i + 1] as u32) << 8 | p[i + 2] as u32) + 5) as usize;
        if size < 8 || size > 4096 || size > n - i { i += 1; continue; }
        if ParseFrame(&p[i..i + size], out) { return true; }
        i += 1;
    }
    false
}

// ---- the session gate (bt_session_gate.h, ported inside this module) -----------------------------
// At most one session per device every kMinGapMs; the last reading is reused in between; a device
// that does not answer is left alone for 5, 10, 20, then 30 min; a device that disconnects is
// forgotten (GateKeep), so it is asked again as soon as it reconnects.

const kMinGapMs: u64 = 5 * 60 * 1000;
const kBackoffBaseMs: u64 = 5 * 60 * 1000;
const kBackoffMaxMs: u64 = 30 * 60 * 1000;

struct GateEntry {
    next: u64,
    failures: i32,
    have: bool,
    last: Battery,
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

fn GateSucceeded(addr: u64, now: u64, b: &Battery) {
    let mut g = gate().lock().unwrap();
    g.entry(addr).or_insert(GateEntry { next: 0, failures: 0, have: false, last: Battery::default() });
    let e = g.get_mut(&addr).unwrap();
    e.failures = 0;
    e.next = now + kMinGapMs;
    e.have = true;
    e.last = *b;
}

fn GateFailed(addr: u64, now: u64) {
    let mut g = gate().lock().unwrap();
    g.entry(addr).or_insert(GateEntry { next: 0, failures: 0, have: false, last: Battery::default() });
    let e = g.get_mut(&addr).unwrap();
    let shift = e.failures.min(3) as u32;
    e.failures += 1;
    e.next = now + (kBackoffBaseMs << shift).min(kBackoffMaxMs);
    e.have = false;
}

/// The reading to report while no session may be opened, or None.
fn GateLast(addr: u64) -> Option<Battery> {
    let g = gate().lock().unwrap();
    g.get(&addr).filter(|e| e.have).map(|e| e.last)
}

/// Forgets every device that is no longer connected.
fn GateKeep(connected: &[u64]) {
    let mut g = gate().lock().unwrap();
    g.retain(|addr, _| connected.contains(addr));
}

// ---- enumeration ---------------------------------------------------------------------------------

struct Buds { name: String, addrText: String, addr: u64 }

// The device node itself: BTHENUM\DEV_<12 hex digits address>\..., connected only.
fn FindConnectedBuds() -> Vec<Buds> {
    let mut out: Vec<Buds> = Vec::new();
    unsafe {
        let di = SetupDiGetClassDevsW(std::ptr::null(), to_wide("BTHENUM").as_ptr(), std::ptr::null_mut(),
                                      DIGCF_ALLCLASSES | DIGCF_PRESENT);
        if di == -1 { return out; }  // INVALID_HANDLE_VALUE (HDEVINFO is isize)
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut i = 0u32;
        while SetupDiEnumDeviceInfo(di, i, &mut dd) != 0 {
            i += 1;
            let mut inst = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(di, &dd, inst.as_mut_ptr(), 512, std::ptr::null_mut()) == 0 { continue; }
            // _wcsnicmp, so case-insensitive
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
                continue;  // never page a device that is not connected (it would only time out)
            }
            let mut name = [0u16; 256];
            if SetupDiGetDevicePropertyW(di, &dd, &DEVPKEY_Device_FriendlyName, &mut t,
                                         name.as_mut_ptr() as *mut u8, ((name.len() - 1) * 2) as u32,
                                         std::ptr::null_mut(), 0) == 0
                || t != DEVPROP_TYPE_STRING {
                continue;
            }
            let name_s = wide_to_string(&name);
            if !Matches(&name_s) { continue; }
            out.push(Buds { name: name_s, addrText: hex, addr });
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    out
}

// ---- the SPP session ------------------------------------------------------------------------------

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
        if set.fd_array[i] == s { return; }
    }
    if (set.fd_count as usize) < set.fd_array.len() {
        set.fd_array[set.fd_count as usize] = s;
        set.fd_count += 1;
    }
}
fn fd_isset(s: SOCKET, set: &FD_SET) -> bool {
    (0..set.fd_count as usize).any(|i| set.fd_array[i] == s)
}

// Waits until `sock` is readable (read) or connected (write) before `deadline`.
// Returns false on timeout or error.
fn Ready(sock: SOCKET, write: bool, deadline: u64) -> bool {
    let now = now_ms();
    if now >= deadline { return false; }
    let remain = deadline - now;
    unsafe {
        let mut fd: FD_SET = std::mem::zeroed();
        let mut errors: FD_SET = std::mem::zeroed();
        fd_insert(sock, &mut fd);
        fd_insert(sock, &mut errors);
        let tv = TIMEVAL { tv_sec: (remain / 1000) as i32, tv_usec: ((remain % 1000) * 1000) as i32 };
        let r = select(0,
                       if write { std::ptr::null_mut() } else { &mut fd as *mut FD_SET },
                       if write { &mut fd as *mut FD_SET } else { std::ptr::null_mut() },
                       &mut errors as *mut FD_SET, &tv);
        r > 0 && fd_isset(sock, &fd) && !fd_isset(sock, &errors)
    }
}

// Opens the SPP session, sends the read-only battery query and waits for the answer.
// A single deadline covers connect, send and receive (excluding Windows SDP resolution).
fn Ask(addr: u64, out: &mut Battery) -> bool {
    if !StartWinsock() { return false; }
    unsafe {
        let sock = socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM);
        if sock == INVALID_SOCKET { return false; }
        let mut ok = false;
        let mut nonblocking: u32 = 1;
        if ioctlsocket(sock, FIONBIO, &mut nonblocking) == 0 {
            let deadline = now_ms() + 3500;
            let mut sa: SockAddrBth = std::mem::zeroed();
            sa.addressFamily = AF_BTH;
            sa.btAddr = addr;
            sa.serviceClassId = kSpp;  // Windows looks the RFCOMM channel up over SDP
            let conn_ok = connect(sock, &sa as *const SockAddrBth as *const SOCKADDR,
                                  std::mem::size_of::<SockAddrBth>() as i32) == 0
                || (WSAGetLastError() == WSAEWOULDBLOCK && Ready(sock, true, deadline)
                    // a non-blocking connect that "succeeded" may still fail asynchronously
                    && {
                        let mut err: i32 = 0;
                        let mut len: i32 = std::mem::size_of::<i32>() as i32;
                        getsockopt(sock, SOL_SOCKET, SO_ERROR, &mut err as *mut i32 as *mut u8, &mut len) == 0
                            && err == 0
                    });
            if conn_ok {
                let query = Query();
                let mut sent: usize = 0;
                while sent < query.len() && Ready(sock, true, deadline) {
                    let n = send(sock, query.as_ptr(), (query.len() - sent) as i32, 0);
                    if n > 0 { sent += n as usize; }
                    else if n < 0 && WSAGetLastError() == WSAEWOULDBLOCK { continue; }
                    else { break; }
                }
                if sent == query.len() {
                    let mut bytes: Vec<u8> = Vec::new();
                    while bytes.len() < 4096 && Ready(sock, false, deadline) {
                        let mut chunk = [0u8; 512];
                        let n = recv(sock, chunk.as_mut_ptr(), chunk.len() as i32, 0);
                        if n < 0 && WSAGetLastError() == WSAEWOULDBLOCK { continue; }
                        if n <= 0 { break; }
                        bytes.extend_from_slice(&chunk[..n as usize]);
                        if FindBattery(&bytes, out) { ok = true; break; }
                    }
                }
            }
        }
        closesocket(sock);
        ok
    }
}

// ---- the poll entry point -------------------------------------------------------------------------

fn Pct(v: i32) -> String { if v >= 0 { format!("{v}%") } else { "-".into() } }

fn StatusFrom(name: &str, addrText: &str, b: &Battery) -> DeviceStatus {
    let mut s = DeviceStatus::default();
    s.key = format!("huawei:{addrText}");
    s.name = name.to_string();  // the same name the Bluetooth fallback uses, so it skips these earbuds
    s.via = "Bluetooth".into();
    s.kind = DeviceKind::Headset;
    // The tray shows the lower of the two earbuds; the tooltip lists all three parts.
    if b.level[0] >= 0 && b.level[1] >= 0 {
        s.percent = b.level[0].min(b.level[1]);
    } else {
        s.percent = if b.level[0] >= 0 { b.level[0] } else { b.level[1] };
    }
    s.charging = (b.level[0] >= 0 && b.charging[0]) || (b.level[1] >= 0 && b.charging[1]);
    let names = ["Left", "Right", "Case"];
    let labels = ["L ", "R ", "case "];
    for i in 0..3 {
        if b.level[i] < 0 { continue; }
        s.batteries.push(crate::devices::BatteryCell {
            name: names[i].into(), percent: b.level[i], charging: b.charging[i],
        });
        if !s.detail.is_empty() { s.detail += ", "; }
        s.detail += labels[i];
        s.detail += &Pct(b.level[i]);
        if b.charging[i] { s.detail += " \u{26a1}"; }
    }
    s.grace_sec = 180;  // a busy link (phone app open) should not make them flicker
    s
}

pub fn poll_huawei_freebuds(ctx: &mut PollContext) {
    let list = FindConnectedBuds();
    let connected: Vec<u64> = list.iter().map(|b| b.addr).collect();
    GateKeep(&connected);  // the gate is cleared even for an empty list; disconnect/reconnect gets a fresh session
    if list.is_empty() || !StartWinsock() { return; }
    for b in &list {
        let now = now_ms();
        if !GateMayOpen(b.addr, now) {
            if let Some(last) = GateLast(b.addr) {
                ctx.out.push(StatusFrom(&b.name, &b.addrText, &last));
            }
            continue;
        }
        let mut battery = Battery::default();
        if !Ask(b.addr, &mut battery) {
            GateFailed(b.addr, now);
            continue;  // another app may hold the RFCOMM channel; skip gracefully
        }
        GateSucceeded(b.addr, now, &battery);
        ctx.out.push(StatusFrom(&b.name, &b.addrText, &battery));
    }
}

// ---- tests (tests/huawei_freebuds_protocol_test.cpp) ---------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Builds a frame the way the C++ test helper does: TLV type 2 (levels) then type 3 (charging).
    fn Frame(command: u8, left: i32, right: i32, case: i32) -> Vec<u8> {
        let mut p = vec![
            0x5a, 0, 13, 0, 1, command, 2, 3,
            left as u8, right as u8, case as u8, 3, 3, 0, 1, 1, 0, 0,
        ];
        let n = p.len();
        let crc = Crc(&p[..n - 2]);
        p[n - 2] = (crc >> 8) as u8;
        p[n - 1] = crc as u8;
        p
    }

    #[test]
    fn huawei_freebuds_protocol() {
        // CRC-16/CCITT (XMODEM) check value.
        let known = b"123456789";
        assert_eq!(Crc(known), 0x31c3);
        // The query is well formed and carries its own crc.
        let query = Query();
        assert_eq!(query.len(), 14);
        assert_eq!(query[2], 9);
        assert_eq!(query[5], 8);
        assert_eq!(Crc(&query[..12]) as u32, ((query[12] as u16) << 8 | query[13] as u16) as u32);
        // Exact name match only.
        assert!(Matches("HUAWEI FreeBuds 6") && Matches("FreeBuds 6"));
        assert!(!Matches("HUAWEI FreeBuds 6i") && !Matches("FreeBuds Pro 6"));
        assert!(!Matches("HUAWEI FreeBuds 6 SE") && !Matches("FreeBuds 6 - Work"));
        assert!(!Matches("My FreeBuds 6") && !Matches("HUAWEI FreeBuds 5"));

        let mut b = Battery::default();
        let frame = Frame(8, 90, 80, 65);
        assert!(FindBattery(&frame, &mut b));
        assert_eq!(b.level, [90, 80, 65]);
        assert!(!b.charging[0] && b.charging[1] && b.charging[2]);
        assert!(!FindBattery(&frame[..frame.len() - 1], &mut b));  // still arriving
        let mut bad = frame.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(!FindBattery(&bad, &mut b));

        // Levels outside 1..=100 mean "not reported"; the frame is still valid when one part answers.
        let frame = Frame(0x27, 0, 255, 100);
        let mut stream = vec![0x99_u8, 0x5a, 0xff, 0xff];
        stream.extend_from_slice(&frame);
        assert!(FindBattery(&stream, &mut b));
        assert_eq!(b.level, [-1, -1, 100]);
        let frame = Frame(8, 90, 80, 0);
        assert!(FindBattery(&frame, &mut b));
        assert_eq!(b.level[2], -1);
        assert_eq!(b.level[0], 90);
        let frame = Frame(8, 0, 0, 0);
        assert!(!FindBattery(&frame, &mut b));  // no part reports a level
        let frame = Frame(8, 90, 80, 101);
        assert!(FindBattery(&frame, &mut b) && b.level[2] == -1);
        let frame = Frame(9, 90, 80, 65);
        assert!(!FindBattery(&frame, &mut b));  // unsupported frame type
        // Malformed TLV length with a valid crc.
        let mut frame = Frame(8, 90, 80, 65);
        frame[7] = 4;
        let n = frame.len();
        let crc = Crc(&frame[..n - 2]);
        frame[n - 2] = (crc >> 8) as u8;
        frame[n - 1] = crc as u8;
        assert!(!FindBattery(&frame, &mut b));
    }

    // The session gate must invalidate stale data after failure or disconnect.
    #[test]
    fn huawei_session_gate() {
        let addr: u64 = 0x123456;
        let b = Battery { level: [80, 80, 60], charging: [false, false, false] };
        assert!(GateMayOpen(addr, 1000));
        GateSucceeded(addr, 1000, &b);
        assert!(!GateMayOpen(addr, 1001));
        assert_eq!(GateLast(addr), Some(b));
        GateFailed(addr, 1000 + kMinGapMs);
        assert_eq!(GateLast(addr), None);
        GateKeep(&[]);
        assert!(GateMayOpen(addr, 1001));
    }
}