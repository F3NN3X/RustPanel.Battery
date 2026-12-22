//! Nothing / CMF wireless earbuds (Nothing Ear (3a), Ear (a), Ear (2), Ear, CMF Buds, ...) over
//! Bluetooth Classic RFCOMM. Windows does not expose a battery level for them over Classic
//! Bluetooth, so they are queried over their NT Link RFCOMM service
//! ({aeac4a03-dff5-498f-843a-34487cf133eb}) using the read-only 0xC007 battery command: the frame
//! is 55 60 01 [cmd LE16] [payload len] 00 [seq] [payload...] [CRC-16/MODBUS LE], and the reply
//! payload is N pairs (id, status) with id 0x02 left / 0x03 right / 0x04 case, status bit 7
//! charging and bits 0..6 percent (protocol in nothing_ear_protocol.h; community reverse-
//! engineered, see radiance-project/ear-web, Vadim-Karpenko/ear-tray, pedrordgs/nothing-ear).
//! Only paired devices Windows reports as connected whose name looks like Nothing/CMF earbuds
//! ("nothing" + "ear"/"buds", or "ear (", "ear 3a", "cmf buds") are tried; if another app holds
//! the RFCOMM channel the earbuds are skipped. A session gate (bt_session_gate.h) keeps at most
//! one session per device every 5 min and reuses the last reading in between; a device that does
//! not answer backs off 5/10/20/30 min and is forgotten when it disconnects.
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
    closesocket, connect, ioctlsocket, recv, select, send, socket, WSAGetLastError, WSAStartup,
    FD_SET, FIONBIO, INVALID_SOCKET, SOCKADDR, SOCK_STREAM, SOCKET, TIMEVAL, WSADATA,
    WSAEWOULDBLOCK,
};

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::{now_ms, to_wide, wide_to_string};

// {aeac4a03-dff5-498f-843a-34487cf133eb} Nothing NT Link serial service.
const kNtLink: GUID = GUID::from_u128(0xaeac4a03_dff5_498f_843a_34487cf133eb);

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

// ---- the Nothing/CMF Ear status frames (nothing_ear_protocol.h) ----------------------------------
// Read-only frames, kept independent of Win32 so captured frames can be checked without the
// earbuds.
//
// Frame:  55 60 01 [cmd lo][cmd hi] [payload len] 00 [seq] [payload...] [crc lo][crc hi];
//   crc = CRC-16/MODBUS (init 0xFFFF, reflected poly 0xA001) over the first 8+len bytes, stored LE;
//   query = cmd 0xC007, payload len 0 (read-only battery request);
//   reply = cmd 0xC007 (or 0xE001 push): payload[0] = device count N, then N pairs (id, status);
//           id: 0x02 left, 0x03 right, 0x04 case; status: bit 7 charging, bits 0..6 percent.

const kCmdBattery: u16 = 0xC007;
const kCmdBatteryPush: u16 = 0xE001;

struct Status {
    left: i32,
    right: i32,
    case_level: i32,
    left_charging: bool,
    right_charging: bool,
    case_charging: bool,
}
impl Default for Status {
    fn default() -> Self {
        Status { left: -1, right: -1, case_level: -1, left_charging: false, right_charging: false, case_charging: false }
    }
}

fn Crc16Modbus(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xA001 } else { crc >> 1 };
        }
    }
    crc
}

fn BuildBatteryQuery(seq: u8) -> [u8; 10] {
    let mut f = [0x55u8, 0x60, 0x01, 0x07, 0xC0, 0x00, 0x00, seq, 0x00, 0x00];
    let crc = Crc16Modbus(&f[..8]);
    f[8] = (crc & 0xFF) as u8;
    f[9] = (crc >> 8) as u8;
    f
}

// Finds the first valid battery reply (cmd 0xC007 or the 0xE001 push) in the byte stream.
fn FindStatus(data: &[u8], out: &mut Status) -> bool {
    let size = data.len();
    let mut i = 0usize;
    while i + 10 <= size {
        if data[i] != 0x55 || data[i + 1] != 0x60 || data[i + 2] != 0x01 {
            i += 1;
            continue;
        }
        let plen = data[i + 5] as usize;
        let total = 8 + plen + 2;
        if i + total > size {
            i += 1;
            continue;  // still arriving
        }
        let crc = (data[i + 8 + plen] as u16) | ((data[i + 9 + plen] as u16) << 8);
        if Crc16Modbus(&data[i..i + 8 + plen]) != crc {
            i += 1;
            continue;
        }
        let cmd = (data[i + 3] as u16) | ((data[i + 4] as u16) << 8);
        if cmd != kCmdBattery && cmd != kCmdBatteryPush {
            i += total - 1;
            continue;
        }
        let p = &data[i + 8..];
        if plen < 1 {
            i += 1;
            continue;
        }
        let count = p[0] as usize;
        if 1 + count * 2 > plen {
            i += 1;
            continue;
        }
        let mut s = Status::default();
        let mut any = false;
        for k in 0..count {
            let id = p[1 + k * 2];
            let st = p[2 + k * 2];
            let pct = (st & 0x7F) as i32;
            let chg = st & 0x80 != 0;
            if pct > 100 {
                continue;  // percent outside 0..=100: this part is not reported
            }
            if id == 0x02 {
                s.left = pct;
                s.left_charging = chg;
                any = true;
            } else if id == 0x03 {
                s.right = pct;
                s.right_charging = chg;
                any = true;
            } else if id == 0x04 {
                s.case_level = pct;
                s.case_charging = chg;
                any = true;
            }
        }
        if any {
            *out = s;
            return true;
        }
        i += total - 1;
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

struct Earbuds {
    name: String,
    addrText: String,
    addr: u64,
}

fn LooksLikeNothingEar(name: &str) -> bool {
    let n = name.to_lowercase();
    if n.contains("nothing") && (n.contains("ear") || n.contains("buds")) {
        return true;
    }
    n.contains("ear (") || n.contains("ear 3a") || n.contains("cmf buds")
}

// The device node itself: BTHENUM\DEV_<12 hex digits address>\..., connected only.
fn FindConnectedEarbuds() -> Vec<Earbuds> {
    let mut out: Vec<Earbuds> = Vec::new();
    unsafe {
        let di = SetupDiGetClassDevsW(std::ptr::null(), to_wide("BTHENUM").as_ptr(), std::ptr::null_mut(),
                                      DIGCF_ALLCLASSES | DIGCF_PRESENT);
        if di == -1 {
            return out;  // INVALID_HANDLE_VALUE (HDEVINFO is isize)
        }
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut i = 0u32;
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
            if !LooksLikeNothingEar(&name_s) {
                continue;
            }
            out.push(Earbuds { name: name_s, addrText: hex, addr });
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    out
}

// ---- the NT Link RFCOMM session -------------------------------------------------------------------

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

// Opens the NT Link session, sends the read-only battery query and waits for the answer: up to
// 3000 ms to connect, then a 2000 ms receive deadline.
fn ReadStatus(addr: u64, st: &mut Status) -> bool {
    if !StartWinsock() {
        return false;
    }
    unsafe {
        let sock = socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM);
        if sock == INVALID_SOCKET {
            return false;
        }
        let mut found = false;
        let mut nonblocking: u32 = 1;
        ioctlsocket(sock, FIONBIO, &mut nonblocking);
        let mut sa: SockAddrBth = std::mem::zeroed();
        sa.addressFamily = AF_BTH;
        sa.btAddr = addr;
        sa.serviceClassId = kNtLink;
        sa.port = 0;
        if connect(sock, &sa as *const SockAddrBth as *const SOCKADDR,
                   std::mem::size_of::<SockAddrBth>() as i32) == 0
            || (WSAGetLastError() == WSAEWOULDBLOCK && WaitSocket(sock, true, 3000))
        {
            let query = BuildBatteryQuery(1);
            let n = send(sock, query.as_ptr(), query.len() as i32, 0);
            if n == query.len() as i32 {
                let mut bytes: Vec<u8> = Vec::new();
                let deadline = now_ms() + 2000;
                while !found && bytes.len() < 4096 {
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
                    found = FindStatus(&bytes, st);
                }
            }
        }
        closesocket(sock);
        found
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

pub fn poll_nothing_ear(ctx: &mut PollContext) {
    let list = FindConnectedEarbuds();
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
        let mut st = Status::default();
        if !ReadStatus(b.addr, &mut st) {
            GateFailed(b.addr, now);
            continue;  // another app may hold the RFCOMM channel; skip gracefully
        }
        let mut s = DeviceStatus::default();
        s.key = format!("nothingear:{}", b.addrText);
        s.name = b.name.clone();
        s.via = "Bluetooth".into();
        s.kind = DeviceKind::Headset;
        // The tray shows the lower of the two earbuds; the tooltip lists all three parts.
        if st.left >= 0 && st.right >= 0 {
            s.percent = st.left.min(st.right);
        } else {
            s.percent = if st.left >= 0 { st.left } else { st.right };
        }
        s.charging = st.left_charging || st.right_charging;
        s.detail = format!("L {}, R {}", Pct(st.left), Pct(st.right));
        if st.case_level >= 0 {
            s.detail += &format!(", case {}", Pct(st.case_level));
        }
        // A part at 100 while the charging bit is set reports as charging (PR #3946).
        if st.left >= 0 {
            s.batteries.push(crate::devices::BatteryCell {
                name: "Left".into(), percent: st.left, charging: st.left >= 100 && st.left_charging,
            });
        }
        if st.right >= 0 {
            s.batteries.push(crate::devices::BatteryCell {
                name: "Right".into(), percent: st.right, charging: st.right >= 100 && st.right_charging,
            });
        }
        if st.case_level >= 0 {
            s.batteries.push(crate::devices::BatteryCell {
                name: "Case".into(), percent: st.case_level,
                charging: st.case_level >= 100 && st.case_charging,
            });
        }
        s.grace_sec = 180;
        GateSucceeded(b.addr, now, &s);
        ctx.out.push(s);
    }
}

// ---- tests (tests/nothing_ear_protocol_test.cpp) -------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Builds a frame the way the C++ test helper does.
    fn Frame(cmd: u16, payload: &[u8], seq: u8) -> Vec<u8> {
        let mut f = vec![
            0x55, 0x60, 0x01, (cmd & 0xFF) as u8, (cmd >> 8) as u8, payload.len() as u8, 0x00, seq,
        ];
        f.extend_from_slice(payload);
        let crc = Crc16Modbus(&f);
        f.push((crc & 0xFF) as u8);
        f.push((crc >> 8) as u8);
        f
    }

    #[test]
    fn nothing_ear_protocol() {
        // CRC-16/MODBUS check value.
        assert_eq!(Crc16Modbus(b"123456789"), 0x4B37);
        // The query: 55 60 01 07 C0, no payload, seq 1, crc LE over the first 8 bytes.
        let q = BuildBatteryQuery(1);
        assert_eq!(q.len(), 10);
        assert!(q[0] == 0x55 && q[1] == 0x60 && q[2] == 0x01);
        assert!(q[3] == 0x07 && q[4] == 0xC0);
        let crc = Crc16Modbus(&q[..8]);
        assert_eq!(q[8] as u16 | (q[9] as u16) << 8, crc);

        // 3 parts: left 85% (not charging), right 100% (charging), case 60% (not charging).
        let reply = Frame(kCmdBattery, &[0x03, 0x02, 85, 0x03, (0x80 | 100) as u8, 0x04, 60], 1);
        let mut st = Status::default();
        assert!(FindStatus(&reply, &mut st));
        assert_eq!((st.left, st.right, st.case_level), (85, 100, 60));
        assert!(!st.left_charging && st.right_charging && !st.case_charging);

        // Leading noise is skipped; the push command 0xE001 parses the same.
        let mut stream = vec![0x11_u8, 0x22];
        stream.extend_from_slice(&Frame(kCmdBatteryPush, &[0x01, 0x02, 0x2A], 2));
        assert!(FindStatus(&stream, &mut st));
        assert_eq!((st.left, st.right, st.case_level), (42, -1, -1));
        assert!(!st.left_charging);

        // A percent outside 0..=100 makes the part not reported; a part at exactly 100 is kept.
        let reply = Frame(kCmdBattery, &[0x02, 0x02, 0x7F, 0x04, 100], 3);
        let mut st = Status::default();
        assert!(FindStatus(&reply, &mut st));
        assert_eq!((st.left, st.case_level), (-1, 100));
        let reply = Frame(kCmdBattery, &[0x01, 0x03, 100], 4);
        assert!(FindStatus(&reply, &mut st));
        assert_eq!(st.right, 100);
        assert!(!st.right_charging);

        // An incomplete frame (still arriving) is not a battery; a wrong crc is skipped.
        let mut partial = b"junk".to_vec();
        partial.extend_from_slice(&Frame(kCmdBattery, &[0x01, 0x02, 0x32], 5)[..9]);
        assert!(!FindStatus(&partial, &mut st));
        let mut bad = Frame(kCmdBattery, &[0x01, 0x02, 0x32], 6);
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(!FindStatus(&bad, &mut st));
    }

    // The name matcher accepts the Nothing/CMF families and rejects other headphones.
    #[test]
    fn nothing_ear_name_match() {
        for good in [
            "Nothing Ear (open)", "NOTHING EAR (3a)", "Ear (a)", "ear 3a", "CMF Buds Pro 2",
        ] {
            assert!(LooksLikeNothingEar(good), "{good}");
        }
        for bad in ["Sony WH-1000XM5", "Jabra Ear 3", "Bose QC Buds", "Nothing Phone (3)"] {
            assert!(!LooksLikeNothingEar(bad), "{bad}");
        }
    }

    // The session gate must invalidate stale data after failure or disconnect.
    #[test]
    fn nothing_session_gate() {
        let addr: u64 = 0x998877;
        let mut s = DeviceStatus::default();
        s.key = "nothingear:998877".into();
        s.percent = 55;
        assert!(GateMayOpen(addr, 1000));
        GateSucceeded(addr, 1000, &s);
        assert!(!GateMayOpen(addr, 1001));
        assert_eq!(GateLast(addr).map(|s| s.percent), Some(55));
        GateFailed(addr, 1000 + kMinGapMs);
        assert!(GateLast(addr).is_none());
        GateKeep(&[]);
        assert!(GateMayOpen(addr, 1001));
    }
}
