//! Sony Bluetooth headphones and earbuds (WH-1000XM3 / XM4 / XM5, WF-1000XM3 / XM4 / XM5,
//! WH-CH720N, LinkBuds, ULT Wear, ...) over Bluetooth Classic RFCOMM. Windows shows no battery
//! level for most of them, so they are asked over the RFCOMM service the Sony Headphones Connect
//! app uses, with read-only requests (protocol info and battery level):
//!   service {96cc203e-5068-46ad-b32d-e316f5e069ba}  (most models)
//!   service {956c7b26-d49a-4ba8-b03f-b17d393cb6e2}  (newer firmware / models)
//! Service UUIDs from Gadgetbridge (SonyHeadphonesCoordinator / SonyHeadphonesIoThread). Frame
//! format in sony_headphones_protocol.h: 3E [type][seq][len BE32][payload][checksum] 3C with
//! 3C/3D/3E escaped and an additive checksum. Only paired devices Windows reports as connected
//! whose Bluetooth profile nodes carry Sony's vendor id (BTHENUM ..._VID&0002054C_...) are tried;
//! if the phone app holds the channel on the same headphones they are skipped. A session gate
//! (bt_session_gate.h) keeps at most one session per device every 5 min and reuses the last
//! reading in between; a device that does not answer backs off 5/10/20/30 min and is forgotten
//! when it disconnects.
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

// {96cc203e-5068-46ad-b32d-e316f5e069ba} and {956c7b26-d49a-4ba8-b03f-b17d393cb6e2}
const kMdrV1: GUID = GUID::from_u128(0x96cc203e_5068_46ad_b32d_e316f5e069ba);
const kMdrV2: GUID = GUID::from_u128(0x956c7b26_d49a_4ba8_b03f_b17d393cb6e2);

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

// ---- the Sony "MDR" frames (sony_headphones_protocol.h) ------------------------------------------
// Read-only frames, kept independent of Win32 so captured frames can be checked without the
// headphones.
//
// Frame:   3E [type][seq][len: 4 bytes big-endian][payload...][checksum] 3C
//   checksum = sum of type, seq, len and payload bytes, low 8 bits
//   inside the frame 3C / 3D / 3E are escaped as 3D followed by (byte & 0xEF)
// Types:   0x01 ACK (no payload, seq = 1 - acknowledged seq), 0x0C command / reply.

const kStart: u8 = 0x3E;
const kEnd: u8 = 0x3C;
const kEscape: u8 = 0x3D;
const kTypeAck: u8 = 0x01;
const kTypeCommand: u8 = 0x0C;
const kBatterySingle: u8 = 0x00;
const kBatteryDual: u8 = 0x01;
const kBatteryCase: u8 = 0x0A;
const kBatteryCasePlain: u8 = 0x02;  // v2 CRADLE_BATTERY (without threshold)
const kBatterySingleV2: u8 = 0x08;   // v2 BATTERY_WITH_THRESHOLD
const kBatteryDualV2: u8 = 0x09;     // v2 LR_BATTERY_WITH_THRESHOLD; 0x01 is LEFT_RIGHT_BATTERY
const kSupportFuncRequest: u8 = 0x06;
const kSupportFuncReply: u8 = 0x07;
const kBatteryRequestV1: u8 = 0x10;
const kBatteryReplyV1: u8 = 0x11;
const kBatteryRequestV2: u8 = 0x22;
const kBatteryReplyV2: u8 = 0x23;

struct Message {
    type_: u8,
    seq: u8,
    payload: Vec<u8>,
}

fn Encode(type_: u8, seq: u8, payload: &[u8]) -> Vec<u8> {
    let mut raw = vec![type_, seq];
    let n = payload.len() as u32;
    raw.extend_from_slice(&[(n >> 24) as u8, (n >> 16) as u8, (n >> 8) as u8, n as u8]);
    raw.extend_from_slice(payload);
    let mut sum: u8 = 0;
    for &b in &raw {
        sum = sum.wrapping_add(b);
    }
    raw.push(sum);
    let mut out = vec![kStart];
    for &b in &raw {
        if b == kStart || b == kEnd || b == kEscape {
            out.push(kEscape);
            out.push(b & 0xEF);
        } else {
            out.push(b);
        }
    }
    out.push(kEnd);
    out
}

// Takes the first complete, valid frame out of `buf` (dropping anything before it).
// Returns false when no complete frame is buffered yet.
fn TakeMessage(buf: &mut Vec<u8>, msg: &mut Message) -> bool {
    loop {
        let mut start = 0;
        while start < buf.len() && buf[start] != kStart {
            start += 1;
        }
        if start > 0 {
            buf.drain(..start);
        }
        if buf.is_empty() {
            return false;
        }
        let mut end = 1;
        while end < buf.len() && buf[end] != kEnd && buf[end] != kStart {
            end += 1;
        }
        if end >= buf.len() {
            return false;  // frame not complete yet
        }
        if buf[end] == kStart {
            // truncated frame: resync on the next start byte
            buf.drain(..end);
            continue;
        }
        let mut raw: Vec<u8> = Vec::new();
        let mut bad = false;
        let mut i = 1;
        while i < end {
            if buf[i] == kEscape {
                i += 1;
                if i >= end {
                    bad = true;
                    break;
                }
                raw.push(buf[i] | 0x10);
            } else {
                raw.push(buf[i]);
            }
            i += 1;
        }
        buf.drain(..end + 1);
        if bad || raw.len() < 7 {
            continue;
        }
        let n = ((raw[2] as u32) << 24) | ((raw[3] as u32) << 16) | ((raw[4] as u32) << 8) | raw[5] as u32;
        if n as usize != raw.len() - 7 {
            continue;
        }
        let mut sum: u8 = 0;
        for &b in &raw[..raw.len() - 1] {
            sum = sum.wrapping_add(b);
        }
        if sum != raw[raw.len() - 1] {
            continue;
        }
        msg.type_ = raw[0];
        msg.seq = raw[1];
        msg.payload = raw[6..raw.len() - 1].to_vec();
        return true;
    }
}

struct Battery {
    level: i32, // headphones, or the lower earbud
    left: i32,
    right: i32,
    case_level: i32,
    charging: bool,
    left_charging: bool,
    right_charging: bool,
    dual: bool,
}
impl Default for Battery {
    fn default() -> Self {
        Battery { level: -1, left: -1, right: -1, case_level: -1, charging: false, left_charging: false, right_charging: false, dual: false }
    }
}

struct BatteryCaps {
    known: bool,     // true when RET_SUPPORT_FUNCTION listed a battery function
    has_single: bool,
    single_type: u8,
    has_dual: bool,
    dual_type: u8,
    has_case: bool,
    case_type: u8,
}
impl Default for BatteryCaps {
    fn default() -> Self {
        BatteryCaps {
            known: false, has_single: false, single_type: kBatterySingle,
            has_dual: false, dual_type: kBatteryDual, has_case: false, case_type: kBatteryCase,
        }
    }
}

// Parses v2 Table-1 RET_SUPPORT_FUNCTION: [0x07, 0x00, n, (funcType, priority) * n].
// Determines whether the device reports single headphones battery or dual (L/R) earbuds + case.
fn ParseSupportFunctions(p: &[u8], caps: &mut BatteryCaps) -> bool {
    if p.len() < 3 || p[0] != kSupportFuncReply || p[1] != 0x00 {
        return false;
    }
    let n = p[2] as usize;
    if p.len() < 3 + 2 * n {
        return false;
    }
    *caps = BatteryCaps::default();
    for i in 0..n {
        match p[3 + 2 * i] {
            0x20 => { caps.has_single = true; caps.single_type = kBatterySingle; }
            0x28 => { caps.has_single = true; caps.single_type = kBatterySingleV2; }
            0x21 => { caps.has_dual = true; caps.dual_type = kBatteryDual; }
            0x29 => { caps.has_dual = true; caps.dual_type = kBatteryDualV2; }
            0x22 => { caps.has_case = true; caps.case_type = kBatteryCasePlain; }
            0x2A => { caps.has_case = true; caps.case_type = kBatteryCase; }
            _ => {}
        }
    }
    caps.known = caps.has_single || caps.has_dual;
    true
}

fn Level(v: u8) -> i32 {
    if v <= 100 {
        v as i32
    } else {
        -1
    }
}

// Applies a battery reply (payload starting with 0x11, or 0x23 / 0x25 in protocol v2) to `b`.
// Returns false for other payloads.
fn ParseBattery(p: &[u8], b: &mut Battery) -> bool {
    if p.len() < 4 {
        return false;
    }
    if p[0] == kBatteryReplyV2 || p[0] == 0x25 {
        let mut q = p.to_vec();
        q[0] = kBatteryReplyV1;
        if q[1] == kBatterySingleV2 {
            q[1] = kBatterySingle;
        } else if q[1] == kBatteryDualV2 {
            q[1] = kBatteryDual;
        } else if q[1] == kBatteryCasePlain {
            q[1] = kBatteryCase;
        }
        return ParseBattery(&q, b);
    }
    if p[0] != kBatteryReplyV1 {
        return false;
    }
    if p[1] == kBatterySingle {
        b.level = Level(p[2]);
        b.charging = p[3] == 1;
        return b.level >= 0;
    }
    if p[1] == kBatteryDual && p.len() >= 6 {
        b.dual = true;
        b.left = if p[2] >= 1 { Level(p[2]) } else { -1 };
        b.right = if p[4] >= 1 { Level(p[4]) } else { -1 };
        b.left_charging = p[3] == 1;
        b.right_charging = p[5] == 1;
        b.charging = b.left_charging || b.right_charging;
        if b.left >= 0 && b.right >= 0 {
            b.level = b.left.min(b.right);
        } else {
            b.level = if b.left >= 0 { b.left } else { b.right };
        }
        return b.level >= 0;
    }
    if p[1] == kBatteryCase {
        b.case_level = if p[2] >= 1 { Level(p[2]) } else { -1 };
        return true;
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

struct Headphones {
    name: String,
    addrText: String,
    addr: u64,
}

// Pass 1 collects the addresses on profile nodes with Sony's Bluetooth SIG vendor id; pass 2
// keeps the connected device nodes whose 12-hex address is one of those.
fn FindConnectedSony() -> Vec<Headphones> {
    let mut out: Vec<Headphones> = Vec::new();
    unsafe {
        let di = SetupDiGetClassDevsW(std::ptr::null(), to_wide("BTHENUM").as_ptr(), std::ptr::null_mut(),
                                      DIGCF_ALLCLASSES | DIGCF_PRESENT);
        if di == -1 {
            return out;  // INVALID_HANDLE_VALUE (HDEVINFO is isize)
        }
        // Profile nodes look like BTHENUM\{uuid}_VID&0002054C_PID&0D58\...&88C9E8390284_C00000000:
        // collect the addresses of every node with Sony's Bluetooth SIG vendor id (0x054C).
        let mut sony: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut inst;
        let mut i = 0u32;
        while SetupDiEnumDeviceInfo(di, i, &mut dd) != 0 {
            i += 1;
            inst = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(di, &dd, inst.as_mut_ptr(), 512, std::ptr::null_mut()) == 0 {
                continue;
            }
            let id = wide_to_string(&inst).to_uppercase();
            // Vendor id source 2 (USB) on most models, 1 (Bluetooth SIG) on others such as WF-C510.
            if !id.contains("_VID&0002054C_") && !id.contains("_VID&0001054C_") {
                continue;
            }
            if let Some(tail) = id.rfind("_C00000000") {
                if tail >= 12 {
                    sony.insert(id[tail - 12..tail].to_string());
                }
            }
        }
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        i = 0;
        while SetupDiEnumDeviceInfo(di, i, &mut dd) != 0 {
            i += 1;
            inst = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(di, &dd, inst.as_mut_ptr(), 512, std::ptr::null_mut()) == 0 {
                continue;
            }
            // The device node itself: BTHENUM\DEV_<12 hex digits address>\...
            let inst_s = wide_to_string(&inst);
            if !inst_s.as_bytes().get(..12).is_some_and(|p| p.eq_ignore_ascii_case(b"BTHENUM\\DEV_")) {
                continue;
            }
            let hex = inst_s[12..].chars().take(12).collect::<String>().to_uppercase();
            if hex.chars().count() != 12 || !sony.contains(&hex) {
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
            out.push(Headphones { name: name_s, addrText: hex, addr });
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    out
}

// ---- the MDR session ------------------------------------------------------------------------------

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

fn SendAll(sock: SOCKET, data: &[u8]) -> bool {
    let mut off = 0;
    while off < data.len() {
        if !WaitSocket(sock, true, 1000) {
            return false;
        }
        unsafe {
            let n = send(sock, data[off..].as_ptr(), (data.len() - off) as i32, 0);
            if n <= 0 {
                return false;
            }
            off += n as usize;
        }
    }
    true
}

// One RFCOMM connection: sends commands and picks the matching reply out of the byte stream.
struct Session {
    sock: SOCKET,
    deadline: u64,
    seq: u8,
    buf: Vec<u8>,
}

impl Session {
    fn new(sock: SOCKET) -> Session {
        Session { sock, deadline: now_ms() + 4000, seq: 0, buf: Vec::new() }
    }

    // Sends a command and waits for the reply whose first byte is `replyId` (or the time limit).
    // When `match_sub_type` is true and `payload` has a sub-type byte at [1], requires
    // `reply[1] == payload[1]`.
    fn Ask(&mut self, payload: &[u8], reply_id: u8, timeout_ms: u32, match_sub_type: bool) -> Option<Message> {
        if !SendAll(self.sock, &Encode(kTypeCommand, self.seq, payload)) {
            return None;
        }
        let mut until = now_ms() + timeout_ms as u64;
        if until > self.deadline {
            until = self.deadline;
        }
        loop {
            let mut m = Message { type_: 0, seq: 0, payload: Vec::new() };
            if !self.Next(&mut m, until) {
                return None;
            }
            if m.type_ == kTypeAck {
                self.seq = m.seq;  // the next command uses the sequence number the headphones expect
                continue;
            }
            if m.type_ != kTypeCommand {
                continue;
            }
            if !SendAll(self.sock, &Encode(kTypeAck, 1u8.wrapping_sub(m.seq), &[])) {
                return None;
            }
            if !m.payload.is_empty()
                && m.payload[0] == reply_id
                && (!match_sub_type || payload.len() < 2 || (m.payload.len() >= 2 && m.payload[1] == payload[1]))
            {
                return Some(m);
            }
        }
    }

    fn Next(&mut self, m: &mut Message, until: u64) -> bool {
        loop {
            if TakeMessage(&mut self.buf, m) {
                return true;
            }
            let now = now_ms();
            if now >= until || self.buf.len() > 8192 || !WaitSocket(self.sock, false, (until - now) as u32) {
                return false;
            }
            unsafe {
                let mut chunk = [0u8; 512];
                let n = recv(self.sock, chunk.as_mut_ptr(), chunk.len() as i32, 0);
                if n <= 0 {
                    return false;
                }
                self.buf.extend_from_slice(&chunk[..n as usize]);
            }
        }
    }
}

// Opens the MDR session on `service` and reads the battery: protocol info first (a 4-byte answer
// means protocol v1, 8 bytes means v2), then single / dual / case battery requests as the model
// needs (v2 also queries the Table-1 supported functions so over-ear headphones are never probed
// with dual-earbud requests, which can return bogus bytes).
fn ReadBattery(addr: u64, service: &GUID, prefer_single: bool, b: &mut Battery) -> bool {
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
        sa.port = 0;
        if connect(sock, &sa as *const SockAddrBth as *const SOCKADDR,
                   std::mem::size_of::<SockAddrBth>() as i32) == 0
            || (WSAGetLastError() == WSAEWOULDBLOCK && WaitSocket(sock, true, 4000))
        {
            let mut ses = Session::new(sock);
            let v2 = ses.Ask(&[0x00, 0x00], 0x01, 1200, false).is_some_and(|m| m.payload.len() >= 8);
            let req = if v2 { kBatteryRequestV2 } else { kBatteryRequestV1 };
            let rep = if v2 { kBatteryReplyV2 } else { kBatteryReplyV1 };
            let single = |ses: &mut Session, type_: u8| -> Option<Battery> {
                let mut tmp = Battery::default();
                let m = ses.Ask(&[req, type_], rep, 1200, true)?;
                if !ParseBattery(&m.payload, &mut tmp) || tmp.dual {
                    return None;
                }
                Some(tmp)
            };
            let dual = |ses: &mut Session, type_: u8, case_type: u8| -> Option<Battery> {
                let mut tmp = Battery::default();
                let m = ses.Ask(&[req, type_], rep, 1200, true)?;
                if !ParseBattery(&m.payload, &mut tmp) || !tmp.dual {
                    return None;
                }
                if case_type != 0xFF {
                    if let Some(m) = ses.Ask(&[req, case_type], rep, 800, true) {
                        ParseBattery(&m.payload, &mut tmp);
                    }
                }
                if tmp.level < 0 {
                    return None;
                }
                Some(tmp)
            };
            if v2 {
                let mut caps = BatteryCaps::default();
                if let Some(m) = ses.Ask(&[kSupportFuncRequest, 0x00], kSupportFuncReply, 1200, true) {
                    ParseSupportFunctions(&m.payload, &mut caps);
                }
                if caps.known {
                    if caps.has_dual {
                        if let Some(x) = dual(&mut ses, caps.dual_type, if caps.has_case { caps.case_type } else { 0xFF }) {
                            *b = x;
                            ok = true;
                        }
                    } else if caps.has_single {
                        let reading = single(&mut ses, caps.single_type).or_else(|| {
                            if caps.single_type != kBatterySingle {
                                single(&mut ses, kBatterySingle)
                            } else {
                                None
                            }
                        });
                        if let Some(x) = reading {
                            *b = x;
                            ok = true;
                        }
                    }
                } else if prefer_single {
                    let reading = single(&mut ses, kBatterySingle)
                        .or_else(|| single(&mut ses, kBatterySingleV2))
                        .or_else(|| dual(&mut ses, kBatteryDual, kBatteryCase))
                        .or_else(|| dual(&mut ses, kBatteryDualV2, kBatteryCase));
                    if let Some(x) = reading {
                        *b = x;
                        ok = true;
                    }
                } else {
                    let reading = dual(&mut ses, kBatteryDual, kBatteryCase)
                        .or_else(|| dual(&mut ses, kBatteryDualV2, kBatteryCase))
                        .or_else(|| single(&mut ses, kBatterySingle))
                        .or_else(|| single(&mut ses, kBatterySingleV2));
                    if let Some(x) = reading {
                        *b = x;
                        ok = true;
                    }
                }
            } else if let Some(x) = single(&mut ses, kBatterySingle) {
                *b = x;
                ok = true;
            } else if let Some(x) = dual(&mut ses, kBatteryDual, kBatteryCase) {
                *b = x;
                ok = true;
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

pub fn poll_sony_headphones(ctx: &mut PollContext) {
    let list = FindConnectedSony();
    let connected: Vec<u64> = list.iter().map(|h| h.addr).collect();
    GateKeep(&connected);  // the gate is cleared even for an empty list; disconnect/reconnect gets a fresh session
    if list.is_empty() || !StartWinsock() {
        return;
    }
    for h in &list {
        let now = now_ms();
        if !GateMayOpen(h.addr, now) {
            if let Some(last) = GateLast(h.addr) {
                ctx.out.push(last);
            }
            continue;
        }
        let mut b = Battery::default();
        let upper_name = h.name.to_uppercase();
        let prefer_single = upper_name.contains("WH-") || upper_name.contains("ULT");
        if !ReadBattery(h.addr, &kMdrV1, prefer_single, &mut b)
            && !ReadBattery(h.addr, &kMdrV2, prefer_single, &mut b)
        {
            GateFailed(h.addr, now);
            continue;  // the phone app may hold the channel; skip gracefully
        }
        let mut s = DeviceStatus::default();
        s.key = format!("sonymdr:{}", h.addrText);
        s.name = h.name.clone();  // the same name the Bluetooth fallback uses, so it skips these headphones
        s.via = "Bluetooth".into();
        s.kind = DeviceKind::Headset;
        s.percent = b.level;
        s.charging = b.charging;
        if b.dual {
            s.detail = format!("L {}, R {}", Pct(b.left), Pct(b.right));
            if b.case_level >= 0 {
                s.detail += &format!(", case {}", Pct(b.case_level));
            }
            if b.left >= 0 {
                s.batteries.push(crate::devices::BatteryCell {
                    name: "Left".into(), percent: b.left, charging: b.left_charging,
                });
            }
            if b.right >= 0 {
                s.batteries.push(crate::devices::BatteryCell {
                    name: "Right".into(), percent: b.right, charging: b.right_charging,
                });
            }
            if b.case_level >= 0 {
                s.batteries.push(crate::devices::BatteryCell {
                    name: "Case".into(), percent: b.case_level, charging: false,
                });
            }
        }
        s.grace_sec = 180;  // a busy link (Headphones Connect open on a phone) should not make them flicker
        GateSucceeded(h.addr, now, &s);
        ctx.out.push(s);
    }
}

// ---- tests (tests/sony_headphones_protocol_test.cpp) --------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sony_headphones_protocol() {
        // Battery request for headphones (Gadgetbridge's encoding of 0C 00 / payload 10 00).
        let req = Encode(kTypeCommand, 0, &[0x10, 0x00]);
        assert_eq!(req, vec![0x3E, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x02, 0x10, 0x00, 0x1E, 0x3C]);

        // An ACK with seq 1: 01 01 00000000, checksum 02.
        let ack = Encode(kTypeAck, 1, &[]);
        assert_eq!(ack, vec![0x3E, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x3C]);

        // Bytes 3C / 3D / 3E inside the frame are escaped and come back unchanged.
        let tricky = Encode(kTypeCommand, 1, &[0x11, 0x00, 0x3C, 0x01]);
        for i in 1..tricky.len() - 1 {
            assert_ne!(tricky[i], 0x3C);
            assert_ne!(tricky[i], 0x3E);
        }
        let mut buf = vec![0x00_u8, 0x42];  // leading noise is skipped
        buf.extend_from_slice(&ack);
        buf.extend_from_slice(&tricky);
        let mut m = Message { type_: 0, seq: 0, payload: Vec::new() };
        assert!(TakeMessage(&mut buf, &mut m));
        assert!(m.type_ == kTypeAck && m.seq == 1 && m.payload.is_empty());
        assert!(TakeMessage(&mut buf, &mut m));
        assert!(m.type_ == kTypeCommand && m.seq == 1);
        let mut b = Battery::default();
        assert!(ParseBattery(&m.payload, &mut b) && b.level == 60 && b.charging && !b.dual);
        assert!(buf.is_empty() && !TakeMessage(&mut buf, &mut m));

        // A frame split across reads is only taken once complete.
        let mut half: Vec<u8> = req[..5].to_vec();
        assert!(!TakeMessage(&mut half, &mut m));
        half.extend_from_slice(&req[5..]);
        assert!(TakeMessage(&mut half, &mut m) && m.payload == vec![0x10u8, 0x00]);

        // A bad checksum is dropped.
        let mut corrupt = req;
        let last = corrupt.len() - 2;
        corrupt[last] ^= 1;
        assert!(!TakeMessage(&mut corrupt, &mut m));

        // Earbuds: the lower earbud wins; a 0 level means that earbud is not connected.
        let mut e = Battery::default();
        assert!(ParseBattery(&[0x11, 0x01, 80, 0, 70, 1], &mut e) && e.dual && e.level == 70 && e.charging);
        let mut one = Battery::default();
        assert!(ParseBattery(&[0x11, 0x01, 0, 0, 55, 0], &mut one) && one.left == -1 && one.level == 55);
        assert!(ParseBattery(&[0x11, 0x0A, 40, 0], &mut e) && e.case_level == 40 && e.level == 70);
        assert!(!ParseBattery(&[0x01, 0x00, 0x00, 0x00], &mut e));

        // Protocol v2 battery replies (including *_WITH_THRESHOLD 0x08 / 0x09 / 0x0A and plain case 0x02).
        let mut v2s = Battery::default();
        assert!(ParseBattery(&[0x23, 0x08, 91, 0, 20], &mut v2s) && !v2s.dual && v2s.level == 91 && !v2s.charging);
        let mut v2d = Battery::default();
        assert!(ParseBattery(&[0x23, 0x09, 95, 0, 88, 1, 20, 20], &mut v2d) && v2d.dual && v2d.left == 95
            && v2d.right == 88 && v2d.level == 88 && v2d.right_charging && !v2d.left_charging);
        assert!(ParseBattery(&[0x23, 0x02, 65, 0], &mut v2d) && v2d.case_level == 65);

        // Protocol v2 RET_SUPPORT_FUNCTION parsing: WH-1000XM5 (single) vs WF-1000XM5 (dual + case).
        let mut wh_caps = BatteryCaps::default();
        assert!(ParseSupportFunctions(&[0x07, 0x00, 3, 0x12, 1, 0x28, 2, 0x61, 3], &mut wh_caps));
        assert!(wh_caps.known && wh_caps.has_single && wh_caps.single_type == kBatterySingleV2 && !wh_caps.has_dual);
        let mut wf_caps = BatteryCaps::default();
        assert!(ParseSupportFunctions(&[0x07, 0x00, 2, 0x29, 1, 0x2A, 2], &mut wf_caps));
        assert!(wf_caps.known && wf_caps.has_dual && wf_caps.dual_type == kBatteryDualV2 && wf_caps.has_case
            && wf_caps.case_type == kBatteryCase);
        let mut bad_caps = BatteryCaps::default();
        assert!(!ParseSupportFunctions(&[0x07, 0x00, 5, 0x20, 1], &mut bad_caps));
    }

    // The session gate must invalidate stale data after failure or disconnect.
    #[test]
    fn sony_session_gate() {
        let addr: u64 = 0x88C9E8390284;
        let mut s = DeviceStatus::default();
        s.key = "sonymdr:88C9E8390284".into();
        s.percent = 88;
        assert!(GateMayOpen(addr, 1000));
        GateSucceeded(addr, 1000, &s);
        assert!(!GateMayOpen(addr, 1001));
        assert_eq!(GateLast(addr).map(|s| s.percent), Some(88));
        GateFailed(addr, 1000 + kMinGapMs);
        assert!(GateLast(addr).is_none());
        GateKeep(&[]);
        assert!(GateMayOpen(addr, 1001));
    }
}
