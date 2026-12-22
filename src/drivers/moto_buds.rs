//! Motorola Moto Buds (Buds / Buds+ / Buds Bass family) over Bluetooth Classic RFCOMM.
//! Windows does not expose their three battery levels, but the official Moto Buds app asks opcode
//! 0x0005 and receives [left, right, case]: 0xFF = unknown, bit 7 = charging, low 7 bits = percent.
//! The buds answer on a classic Bluetooth serial (RFCOMM) service with the app's UUID (two
//! generations are probed: fc9d9fe0-... and 00009fe0-4899-11ee-be56-0242ac120002), each frame
//! inside a "HEAD" <len LE16> <frame> <CRC-32 LE> "TAIL" envelope; the frame is
//! <opcode BE16> 80 00 <payload length LE16> <seq LE16> <payload>. Protocol facts from
//! Juanipis/motobuds, ThisWasAryan/MotoBudsDesktopUtility and StudioKeys/Quietbar (all MIT).
//! The buds also offer a vendor GATT service; only the RFCOMM path is used, and only the battery
//! query is ever sent (nothing goes to the OTA services). Only paired devices Windows reports as
//! connected are tried, matched on the vendor service GUID or a name containing "moto buds"
//! ("Buds Pro / Sound by Bose" is a different device and is not matched); if another app holds the
//! RFCOMM channel they are skipped. A session gate (bt_session_gate.h) keeps at most one session
//! per device every 5 min and reuses the last reading in between; a device that does not answer
//! backs off 5/10/20/30 min and is forgotten when it disconnects.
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

// DEVPKEY_Device_IsConnected ({83da6326-...}, 15), DEVPKEY_DevExt_BtDeviceAddr (...3428040a, 1),
// DEVPKEY_DevExt_BtServiceGuid (...3428040a, 2) — the property keys the C++ declares in devpkey.h.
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

// fc9d9fe0-4899-11ee-be56-0242ac120002 and 00009fe0-4899-11ee-be56-0242ac120002
const kServices: [GUID; 2] = [
    GUID::from_u128(0xfc9d9fe0_4899_11ee_be56_0242ac120002),
    GUID::from_u128(0x00009fe0_4899_11ee_be56_0242ac120002),
];

fn IsMotoService(g: &GUID) -> bool {
    // windows-sys' GUID has no PartialEq here; compare the fields directly.
    kServices.iter().any(|s| {
        s.data1 == g.data1 && s.data2 == g.data2 && s.data3 == g.data3 && s.data4 == g.data4
    })
}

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

// ---- the Moto Buds battery protocol (framing per moto_buds.cpp; no protocol header in C++) ------

fn Crc32(v: &[u8]) -> u32 {
    let mut c: u32 = 0xFFFF_FFFF;
    for &b in v {
        c ^= b as u32;
        for _ in 0..8 {
            c = (c >> 1) ^ (0xEDB88320 & (0u32.wrapping_sub(c & 1)));
        }
    }
    !c
}

/// The battery query: HEAD <len LE16> <frame> <CRC-32 LE> TAIL, frame = opcode 0005, 80 00,
/// payload length 0, <seq LE16>, no payload.
fn Request(seq: u16) -> Vec<u8> {
    let frame = [0x00u8, 0x05, 0x80, 0x00, 0x00, 0x00, seq as u8, (seq >> 8) as u8];
    let mut v = vec![b'H', b'E', b'A', b'D', frame.len() as u8, (frame.len() >> 8) as u8];
    v.extend_from_slice(&frame);
    let crc = Crc32(&v);
    for i in 0..4 {
        v.push((crc >> (8 * i)) as u8);  // crc LE32
    }
    v.extend_from_slice(b"TAIL");
    v
}

struct Battery {
    left: i32,
    right: i32,
    case_level: i32,
    left_chg: bool,
    right_chg: bool,
    case_chg: bool,
}
impl Default for Battery {
    fn default() -> Self {
        Battery { left: -1, right: -1, case_level: -1, left_chg: false, right_chg: false, case_chg: false }
    }
}

fn Level(b: u8, level: &mut i32, charging: &mut bool) {
    if b == 0xFF {
        return;
    }
    *level = ((b & 0x7F) as i32).min(100);
    *charging = b & 0x80 != 0;
}

// The battery answer (opcode 0005 or the 0009 notification) among the complete envelopes in stream.
fn FindBattery(stream: &[u8], out: &mut Battery) -> bool {
    let n = stream.len();
    let mut i = 0usize;
    while i + 4 <= n {
        if !(stream[i] == b'H' && stream[i + 1] == b'E' && stream[i + 2] == b'A' && stream[i + 3] == b'D') {
            i += 1;
            continue;
        }
        if i + 6 > n {
            return false;
        }
        let len = ((stream[i + 4] as u16) | ((stream[i + 5] as u16) << 8)) as usize;
        if i + 14 + len > n {
            return false;
        }
        let tail = i + 10 + len;
        if !(stream[tail] == b'T' && stream[tail + 1] == b'A' && stream[tail + 2] == b'I' && stream[tail + 3] == b'L') {
            i += 1;
            continue;
        }
        let f = &stream[i + 6..];
        if len >= 8 {
            let op = ((f[0] as u16) << 8) | f[1] as u16;
            let plen = ((f[4] as u16) | ((f[5] as u16) << 8)) as usize;
            if (op == 5 || op == 9) && plen >= 3 && 8 + plen <= len {
                let mut b = Battery::default();
                Level(f[8], &mut b.left, &mut b.left_chg);
                Level(f[9], &mut b.right, &mut b.right_chg);
                Level(f[10], &mut b.case_level, &mut b.case_chg);
                if b.left >= 0 || b.right >= 0 || b.case_level >= 0 {
                    *out = b;
                    return true;
                }
            }
        }
        i += 14 + len;
    }
    false
}

// ---- the session gate (bt_session_gate.h, ported inside this module) -----------------------------
// At most one session per device every kMinGapMs; the last DeviceStatus is reused in between; a
// device that does not answer is left alone for 5, 10, 20, then 30 min; a device that disconnects
// is forgotten (GateKeep), so it is asked again as soon as it reconnects.

const kMinGapMs: u64 = 5 * 60 * 1000;
const kBackoffBaseMs: u64 = 5 * 60 * 1000;
const kBackoffMaxMs: u64 = 30 * 60 * 1000;

struct GateEntry {
    next: u64,
    failures: i32,
    have: bool,
    last: DeviceStatus,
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

fn GateSucceeded(addr: u64, now: u64, s: &DeviceStatus) {
    let mut g = gate().lock().unwrap();
    g.entry(addr)
        .or_insert_with(|| GateEntry { next: 0, failures: 0, have: false, last: DeviceStatus::default() });
    let e = g.get_mut(&addr).unwrap();
    e.failures = 0;
    e.next = now + kMinGapMs;
    e.have = true;
    e.last = s.clone();
}

fn GateFailed(addr: u64, now: u64) {
    let mut g = gate().lock().unwrap();
    g.entry(addr)
        .or_insert_with(|| GateEntry { next: 0, failures: 0, have: false, last: DeviceStatus::default() });
    let e = g.get_mut(&addr).unwrap();
    let shift = e.failures.min(3) as u32;
    e.failures += 1;
    e.next = now + (kBackoffBaseMs << shift).min(kBackoffMaxMs);
    e.have = false;
}

/// The status to report while no session may be opened, or None.
fn GateLast(addr: u64) -> Option<DeviceStatus> {
    let g = gate().lock().unwrap();
    g.get(&addr).filter(|e| e.have).map(|e| e.last.clone())
}

/// Forgets every device that is no longer connected.
fn GateKeep(connected: &[u64]) {
    let mut g = gate().lock().unwrap();
    g.retain(|addr, _| connected.contains(addr));
}

// ---- enumeration ---------------------------------------------------------------------------------

struct Buds {
    name: String,
    addrText: String,
    addr: u64,
}

// Pass 1 collects the addresses whose device node carries one of the Moto service GUIDs; pass 2
// keeps the connected BTHENUM nodes that have one of those GUIDs or are named "moto buds".
fn FindConnectedBuds() -> Vec<Buds> {
    let mut out: Vec<Buds> = Vec::new();
    unsafe {
        let di = SetupDiGetClassDevsW(std::ptr::null(), to_wide("BTHENUM").as_ptr(), std::ptr::null_mut(),
                                      DIGCF_ALLCLASSES | DIGCF_PRESENT);
        if di == -1 {
            return out;  // INVALID_HANDLE_VALUE (HDEVINFO is isize)
        }
        let mut with_service: std::collections::HashSet<u64> = std::collections::HashSet::new();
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
                || !IsMotoService(&svc)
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
                    with_service.insert(addr);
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
            // _wcsnicmp, so case-insensitive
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
            let lower = name_s.to_lowercase();
            let named = lower.contains("moto buds") && !lower.contains("bose");
            if !with_service.contains(&addr) && !named {
                continue;
            }
            out.push(Buds { name: name_s, addrText: hex, addr });
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    out
}

// ---- the RFCOMM session ----------------------------------------------------------------------------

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

static SEQ: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(1);

// Opens the RFCOMM session for `service`, sends the read-only battery query and waits for the
// answer: 2500 ms to connect, 1000 ms to send, then a 2000 ms receive deadline.
fn Ask(addr: u64, service: &GUID, out: &mut Battery) -> bool {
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
        sa.btAddr = addr;
        sa.serviceClassId = *service;  // Windows looks the RFCOMM channel up over SDP
        if connect(sock, &sa as *const SockAddrBth as *const SOCKADDR,
                   std::mem::size_of::<SockAddrBth>() as i32) == 0
            || (WSAGetLastError() == WSAEWOULDBLOCK && WaitSocket(sock, true, 2500))
        {
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let req = Request(seq);
            if WaitSocket(sock, true, 1000) {
                let n = send(sock, req.as_ptr(), req.len() as i32, 0);
                if n == req.len() as i32 {
                    let mut bytes: Vec<u8> = Vec::new();
                    let deadline = now_ms() + 2000;
                    while !ok && bytes.len() < 8192 {
                        let now = now_ms();
                        if now >= deadline {
                            break;
                        }
                        if !WaitSocket(sock, false, (deadline - now) as u32) {
                            break;
                        }
                        let mut chunk = [0u8; 512];
                        let n = recv(sock, chunk.as_mut_ptr(), chunk.len() as i32, 0);
                        if n <= 0 {
                            break;
                        }
                        bytes.extend_from_slice(&chunk[..n as usize]);
                        ok = FindBattery(&bytes, out);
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

pub fn poll_moto_buds(ctx: &mut PollContext) {
    let list = FindConnectedBuds();
    let connected: Vec<u64> = list.iter().map(|b| b.addr).collect();
    GateKeep(&connected);  // the gate is cleared even for an empty list; disconnect/reconnect gets a fresh session
    if list.is_empty() || !StartWinsock() {
        return;
    }
    for b in &list {
        let now = now_ms();
        if !GateMayOpen(b.addr, now) {
            if let Some(last) = GateLast(b.addr) {
                ctx.out.push(last);
            }
            continue;
        }
        let mut bat = Battery::default();
        let mut ok = false;
        for svc in &kServices {
            if Ask(b.addr, svc, &mut bat) {
                ok = true;
                break;
            }
        }
        if !ok {
            GateFailed(b.addr, now);
            continue;  // another app may hold the RFCOMM channel; skip gracefully
        }
        let mut s = DeviceStatus::default();
        s.key = format!("moto:{}", b.addrText);
        s.name = b.name.clone();  // the same name the Bluetooth fallback uses, so it skips these earbuds
        s.via = "Bluetooth".into();
        s.kind = DeviceKind::Headset;
        // The tray shows the lower of the two earbuds; the tooltip lists all three parts.
        if bat.left >= 0 && bat.right >= 0 {
            s.percent = bat.left.min(bat.right);
        } else {
            s.percent = if bat.left >= 0 { bat.left } else { bat.right };
        }
        s.charging = (bat.left >= 0 && bat.left_chg) || (bat.right >= 0 && bat.right_chg);
        s.detail = format!("L {}, R {}", Pct(bat.left), Pct(bat.right));
        if bat.case_level >= 0 {
            s.detail += &format!(", case {}", Pct(bat.case_level));
        }
        if bat.left >= 0 {
            s.batteries.push(crate::devices::BatteryCell {
                name: "Left".into(), percent: bat.left, charging: bat.left_chg,
            });
        }
        if bat.right >= 0 {
            s.batteries.push(crate::devices::BatteryCell {
                name: "Right".into(), percent: bat.right, charging: bat.right_chg,
            });
        }
        if bat.case_level >= 0 {
            s.batteries.push(crate::devices::BatteryCell {
                name: "Case".into(), percent: bat.case_level, charging: bat.case_chg,
            });
        }
        s.grace_sec = 180;
        GateSucceeded(b.addr, now, &s);
        ctx.out.push(s);
    }
}

// ---- tests (no C++ test file exists; these build the C++ framing helpers' own vectors) ----------

#[cfg(test)]
mod tests {
    use super::*;

    // Wraps a frame in the HEAD <len LE16> <frame> <CRC-32 LE> TAIL envelope.
    fn Envelope(frame: &[u8]) -> Vec<u8> {
        let mut v = vec![b'H', b'E', b'A', b'D', frame.len() as u8, (frame.len() >> 8) as u8];
        v.extend_from_slice(frame);
        let crc = Crc32(&v);
        for i in 0..4 {
            v.push((crc >> (8 * i)) as u8);
        }
        v.extend_from_slice(b"TAIL");
        v
    }

    // A reply frame: opcode, 80 00, <plen LE16>, <seq LE16>, then [left, right, case].
    fn Reply(op: u16, seq: u16, levels: [u8; 3]) -> Vec<u8> {
        let mut f = vec![(op >> 8) as u8, op as u8, 0x80, 0x00, 3, 0, seq as u8, (seq >> 8) as u8];
        f.extend_from_slice(&levels);
        f
    }

    #[test]
    fn moto_buds_protocol() {
        // Standard CRC-32 check value.
        assert_eq!(Crc32(b"123456789"), 0xCBF43926);
        // The request: HEAD, len 8, opcode 0005, 80 00, no payload, seq 1 LE, crc, TAIL.
        let req = Request(1);
        assert_eq!(&req[..6], b"HEAD\x08\x00");
        assert_eq!(&req[6..14], &[0x00, 0x05, 0x80, 0x00, 0x00, 0x00, 0x01, 0x00]);
        assert_eq!(&req[req.len() - 4..], b"TAIL");
        // the CRC covers HEAD + len + frame; the 4 CRC bytes and TAIL are excluded
        let crc = Crc32(&req[..req.len() - 8]);
        assert_eq!((req[req.len() - 8] as u32) | (req[req.len() - 7] as u32) << 8
                       | (req[req.len() - 6] as u32) << 16 | (req[req.len() - 5] as u32) << 24,
                   crc);

        // left 85, right 80 charging (0xD0), case unknown (0xFF).
        let stream = Envelope(&Reply(5, 1, [0x55, 0xD0, 0xFF]));
        let mut b = Battery::default();
        assert!(FindBattery(&stream, &mut b));
        assert_eq!((b.left, b.right, b.case_level), (85, 80, -1));
        assert!(!b.left_chg && b.right_chg && !b.case_chg);

        // a level above 100 (0xFE = 126) caps at 100 and the charging bit is read; the 0009
        // notification parses the same.
        let stream = Envelope(&Reply(9, 2, [0xFF, 0xFE, 0x81]));
        assert!(FindBattery(&stream, &mut b));
        assert_eq!((b.left, b.right, b.case_level), (-1, 100, 1));
        assert!(b.right_chg && b.case_chg && !b.left_chg);

        // A level outside the earbud range still parses; only 0xFF means unknown.
        let stream = Envelope(&Reply(5, 3, [0x0A, 0x14, 0x1E]));
        assert!(FindBattery(&stream, &mut b));
        assert_eq!((b.left, b.right, b.case_level), (10, 20, 30));

        // Partial stream is not a battery; leading noise before HEAD is skipped.
        let mut partial = b"junk".to_vec();
        partial.extend_from_slice(&Envelope(&Reply(5, 4, [0x55, 0x55, 0x55]))[..10]);
        assert!(!FindBattery(&partial, &mut b));
        let mut noisy = vec![0x00_u8];
        noisy.extend_from_slice(&Envelope(&Reply(5, 5, [0x32, 0x64, 0xE4])));
        assert!(FindBattery(&noisy, &mut b));
        assert_eq!((b.left, b.right, b.case_level), (50, 100, 100));

        // An all-unknown reply carries no battery at all.
        let stream = Envelope(&Reply(5, 6, [0xFF, 0xFF, 0xFF]));
        assert!(!FindBattery(&stream, &mut b));
    }

    // The session gate must invalidate stale data after failure or disconnect.
    #[test]
    fn moto_session_gate() {
        let addr: u64 = 0xABCDEF;
        let mut s = DeviceStatus::default();
        s.key = "moto:ABCDEF".into();
        s.percent = 70;
        assert!(GateMayOpen(addr, 1000));
        GateSucceeded(addr, 1000, &s);
        assert!(!GateMayOpen(addr, 1001));
        assert_eq!(GateLast(addr).map(|s| s.percent), Some(70));
        GateFailed(addr, 1000 + kMinGapMs);
        assert!(GateLast(addr).is_none());
        GateKeep(&[]);
        assert!(GateMayOpen(addr, 1001));
    }
}
