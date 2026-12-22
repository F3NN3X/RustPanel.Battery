//! Keyboards on the shared "Wireless 2.4G Dongle" 36B0:3002, and PMO Hub keyboards on their USB
//! cable. The dongle passes the keyboard's raw HID channel through on interface 1, usage page
//! FF60 / usage 61, 33-byte input and output reports (report id 0 + 32 bytes). The cable exposes
//! the same collection with 65-byte reports. Two firmware families answer on it:
//!
//! 1. PMO Hub firmware (PMO / WOBKEY Wave 75 RGB, Aurora 80, PMO P75, PMO 80). Frames are
//!    `[00] AA <cmd> <offset lo> <offset hi> <len> 00 00 ...` and replies echo `AA <cmd>
//!    <offset>`, with 55 (OK) or 0F (error) at payload byte 7. A session is needed around the
//!    read:
//!      START_COMM   AA 10 00 00 <len>   len = payload - 8 (0x18 on the dongle, 0x38 on the cable)
//!                   dongle reply ... 55 00 B0 36 09 30: the paired keyboard is 36B0:3009 (LE)
//!      GET_BATTERY  AA 30 00 00 18      reply ... 55 <percent> (without START it answers 0F)
//!      STOP_COMM    AA 11 00 00 <len>   reply ... 55
//!    The byte after the percent is read as a charging flag by pmohub.cn, but it stayed 00 on a
//!    charging Wave 75, so it is not used. When the keyboard is on its cable, the dongle times
//!    out. Sources: somebody2506's reverse engineering of pmohub.cn in issue 343, tested on a PMO
//!    Wave 75 RGB on the dongle and on the cable (78%, same as the Bluetooth reading), and
//!    pmohub.cn's own web driver (protocol 1: REPORT_ID 170, CMD_START_COMM 16, CMD_STOP_COMM 17,
//!    CMD_GET_BATTERY_STATUS 48 read with length 24, battery at reply byte 8, SUCCESS_FLAG 85,
//!    FAILURE_FLAG 15; its device list has the cable PIDs 3009 WAVE 75, 3004 Aurora 80, 302B PMO
//!    P75, 3012 PMO 80, all protocol 1 on FF60:0061, with 3002 as their 2.4G dongle). Untested
//!    on the Aurora 80, PMO P75 and PMO 80.
//!
//! 2. VIA firmware (URX Core75 "URX Core75 Wireless", EVO80 "EVO80 2.4G", issue 1406). The
//!    battery is VIA custom value 7 on channel 0, read with VIA's read-only custom-get command
//!    0x08:
//!      request [00] 08 00 07 00 ...       report id 0, custom get, channel 0, value 7
//!      reply        08 00 07 <level> ...  echoed header, level in percent (no charging state)
//!    A firmware without that value answers FF (VIA "unhandled"), which is ignored. Source:
//!    HaloBattery (github.com/HeyOkay/HaloBattery, providers/urx.py and docs/protocols.md, "URX
//!    Core75 (2.4 GHz)"), taken from URX HUB's web driver and confirmed on a real Core75 on this
//!    dongle (HaloBattery issue 245). Untested on the EVO80.
//!
//! Which firmware is behind the dongle is not visible from its descriptors (both report the
//! generic "Wireless 2.4G Dongle" or similar), so the dongle tries the likely protocol first (VIA
//! when the product string names a URX board, PMO Hub otherwise), then the other, and from then
//! on only asks the one that answered. A dongle that answers neither is retried with a growing
//! back-off instead of on every poll. Both protocols only read; each firmware ignores the other's
//! frames (VIA answers FF "unhandled", the PMO firmware does not answer).
//! Port of src/drivers/via_dongle.cpp.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, hid_product, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x36B0;
const DONGLE: u16 = 0x3002;

/// pmohub.cn's device list (protocol 1, usage page FF60 / usage 61, dongle 36B0:3002): the
/// keyboard's own (cable) product id; also what the dongle reports as paired.
const PMO_BOARDS: [(u16, &str); 4] = [
    (0x3009, "WAVE 75"),
    (0x3004, "Aurora 80"),
    (0x302B, "PMO P75"),
    (0x3012, "PMO 80"),
];

fn pmo_name(pid: u16) -> Option<&'static str> {
    PMO_BOARDS.iter().find(|&&(p, _)| p == pid).map(|&(_, n)| n)
}

/// The raw HID channel: interface 1, FF60:0061, equal in/out lengths of 33 (dongle) or 65 (cable).
fn is_raw_hid(c: &HidColl) -> bool {
    c.iface == 1 && c.page() == 0xFF60 && c.usage() == 0x0061 && c.in_len() == c.out_len()
        && (c.out_len() == 33 || c.out_len() == 65)
}

/// Sends one request (500 ms write, the HidDev default) and waits for the reply that starts with
/// `echo`. Returns the reply payload (report id stripped), or an empty vector on timeout.
fn ask(d: &mut dyn HidIo, req: &[u8], echo: &[u8], ms: u64) -> Vec<u8> {
    d.flush();
    if !d.write(req, 500) {
        return Vec::new();
    }
    let end = now_ms() + ms;
    loop {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            return Vec::new();
        }
        let mut r = Vec::new();
        let n = d.read(&mut r, left as u32);
        if n < 0 {
            return Vec::new(); // the mock reports silence as -1; the real read blocks until data
        }
        if (n as usize) < echo.len() + 6 || !r.starts_with(echo) {
            continue; // e.g. a status push
        }
        r.truncate(n as usize);
        return r;
    }
}

// --- PMO Hub ---------------------------------------------------------------------------------

/// `[00] AA <cmd> <offset lo> <offset hi> <len>` zero-filled to the report length.
fn pmo_frame(out_len: u16, cmd: u8, len: u8) -> Vec<u8> {
    let mut f = vec![0u8; out_len as usize]; // [0] = report id 0
    f[1] = 0xAA;
    f[2] = cmd;
    f[3] = 0x00; // offset lo
    f[4] = 0x00; // offset hi
    f[5] = len;
    f
}

fn pmo_ok(r: &[u8]) -> bool {
    r.len() > 8 && r[7] == 0x55
}

/// Returns the percent (0..100) or -1. `paired` gets the keyboard pid from the START reply
/// (dongle): the reply carries `... 55 00 B0 36 <pid lo> <pid hi>` when 36B0 is paired.
fn pmo_query(d: &mut dyn HidIo, out_len: u16, paired: Option<&mut u16>) -> i32 {
    let payload = out_len as usize - 1; // 32 or 64
    let len = (payload - 8) as u8; // 0x18 or 0x38, as pmohub.cn uses
    let mut start = ask(d, &pmo_frame(out_len, 0x10, len), &[0xAA, 0x10, 0x00, 0x00], 600);
    if start.is_empty() {
        start = ask(d, &pmo_frame(out_len, 0x10, len), &[0xAA, 0x10, 0x00, 0x00], 600); // link waking up
    }
    if !pmo_ok(&start) {
        // Close the session anyway in case the START was taken; don't wait when nothing answers.
        if start.is_empty() {
            let _ = d.write(&pmo_frame(out_len, 0x11, len), 500);
        } else {
            ask(d, &pmo_frame(out_len, 0x11, len), &[0xAA, 0x11, 0x00, 0x00], 300);
        }
        return -1;
    }
    if let Some(paired) = paired {
        if start.len() > 12 && ((start[9] as u16) | ((start[10] as u16) << 8)) == VID {
            *paired = (start[11] as u16) | ((start[12] as u16) << 8);
        }
    }

    let bat = ask(d, &pmo_frame(out_len, 0x30, 0x18), &[0xAA, 0x30, 0x00, 0x00], 600);
    let level = if pmo_ok(&bat) && bat[8] <= 100 { bat[8] as i32 } else { -1 };

    ask(d, &pmo_frame(out_len, 0x11, len), &[0xAA, 0x11, 0x00, 0x00], 600); // always end the session
    level
}

// --- VIA -------------------------------------------------------------------------------------

/// Returns the level (1..100), or -1 when the keyboard did not answer with one.
fn via_query(d: &mut dyn HidIo, out_len: u16) -> i32 {
    let mut req = vec![0u8; out_len as usize]; // [0] = report id 0
    req[1] = 0x08; // VIA id_custom_get_value
    req[2] = 0x00; // channel 0 (keyboard-specific values)
    req[3] = 0x07; // value 7: battery level
    for _attempt in 0..2 {
        // the first request can be missed while the link wakes up
        let r = ask(d, &req, &[0x08, 0x00, 0x07], 600);
        if !r.is_empty() {
            return if (1..=100).contains(&r[3]) { r[3] as i32 } else { -1 };
        }
    }
    -1
}

/// "EVO80 2.4G" -> "EVO80", "URX Core75 Wireless" -> "URX Core75"; the generic dongle name -> fallback.
fn via_name(c: &HidColl) -> String {
    let mut name = hid_product(c);
    if name.contains("Dongle") {
        return "Wireless keyboard".to_string();
    }
    for suffix in [" 2.4G", " Wireless"] {
        if name.len() > suffix.len() && name.ends_with(suffix) {
            name.truncate(name.len() - suffix.len());
        }
    }
    if name.is_empty() { "Wireless keyboard".to_string() } else { name }
}

// --- per-product state across polls ---------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Proto {
    #[default]
    Unknown,
    Pmo,
    Via,
}

#[derive(Default)]
struct State {
    proto: Proto,
    misses: u32,   // consecutive polls without an answer
    next_try: u64, // skip polling until then (ms)
    paired: u16,   // PMO keyboard pid seen behind the dongle
}

/// Keyed by pid (the keyboard's cable pid, or the dongle pid); erased on unplug, so a device that
/// comes back starts fresh.
static STATE: LazyLock<Mutex<HashMap<u16, State>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn missed(st: &mut State) {
    st.misses += 1;
    // A known protocol that stops answering most likely means a sleeping keyboard (or one moved to
    // its cable): retry soon. After several misses, forget it in case another keyboard was paired.
    if st.misses >= 6 {
        st.proto = Proto::Unknown;
    }
    let sec = if st.proto != Proto::Unknown {
        20
    } else {
        300u64.min(30u64 << (st.misses - 1).min(4))
    };
    st.next_try = now_ms() + sec * 1000;
}

fn answered(st: &mut State, p: Proto) {
    st.proto = p;
    st.misses = 0;
    st.next_try = 0;
}

fn make(key_pid: u16, name: &str, via: &str, level: i32) -> DeviceStatus {
    let mut s = DeviceStatus::default();
    // dongle and cable share the keyboard's pid
    s.key = format!("via:{}:{}", hex4(VID), hex4(key_pid));
    s.name = name.to_string();
    s.kind = DeviceKind::Keyboard;
    s.via = via.to_string();
    s.percent = level;
    s.grace_sec = 1800; // keep the last value if a sleeping keyboard stops answering
    s
}

// PMO Hub keyboard on its USB cable. Returns true when one answered.
fn poll_cable(ctx: &mut PollContext, pid: u16) -> bool {
    if ctx.is_claimed(VID, pid) {
        return false;
    }
    let colls = ctx.find(VID, pid, is_raw_hid);
    if colls.is_empty() {
        STATE.lock().unwrap_or_else(|e| e.into_inner()).remove(&pid); // unplugged: start fresh when it comes back
        return false;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = state.entry(pid).or_insert_with(State::default);
    if now_ms() < st.next_try {
        return false;
    }
    for c in &colls {
        let Some(mut device) = ctx.open(c) else { continue };
        let level = pmo_query(device.as_mut(), c.out_len(), None);
        if level < 0 {
            continue;
        }
        answered(st, Proto::Pmo);
        ctx.add(make(pid, pmo_name(pid).unwrap_or("Wireless keyboard"), "USB cable", level), VID, pid);
        return true;
    }
    missed(st);
    false
}

fn poll_dongle(ctx: &mut PollContext, cable_answered: bool) {
    if ctx.is_claimed(VID, DONGLE) {
        return;
    }
    let colls = ctx.find(VID, DONGLE, |c| is_raw_hid(c) && c.out_len() == 33);
    if colls.is_empty() {
        STATE.lock().unwrap_or_else(|e| e.into_inner()).remove(&DONGLE);
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = state.entry(DONGLE).or_insert_with(State::default);
    // A PMO keyboard on its cable leaves the dongle unanswered (START_COMM times out); skip it.
    if cable_answered && st.proto != Proto::Via {
        drop(state);
        ctx.claim(VID, DONGLE);
        return;
    }
    if now_ms() < st.next_try {
        return;
    }
    let c = &colls[0];
    let mut device = match ctx.open(c) {
        Some(d) => d,
        None => return,
    };
    // The dongle tries the likely protocol first (VIA when the product string names a URX board,
    // PMO Hub otherwise), then the other, and from then on only asks the one that answered.
    let mut order = [Proto::Pmo, Proto::Via];
    if st.proto == Proto::Via || (st.proto == Proto::Unknown && hid_product(c).contains("URX")) {
        order.swap(0, 1);
    }
    let tries = if st.proto == Proto::Unknown { 2 } else { 1 }; // once known, only ask the one that answered
    for i in 0..tries {
        if order[i] == Proto::Pmo {
            let mut paired = 0u16;
            let level = pmo_query(device.as_mut(), c.out_len(), Some(&mut paired));
            if level < 0 {
                continue;
            }
            if paired != 0 {
                st.paired = paired;
            }
            answered(st, Proto::Pmo);
            let key_pid = if st.paired != 0 { st.paired } else { DONGLE };
            let name = pmo_name(key_pid).unwrap_or("Wireless keyboard");
            ctx.add(make(key_pid, name, "2.4 GHz receiver", level), VID, DONGLE);
            return;
        }
        let level = via_query(device.as_mut(), c.out_len());
        if level < 0 {
            continue;
        }
        answered(st, Proto::Via);
        let name = via_name(c);
        ctx.add(make(DONGLE, &name, "2.4 GHz receiver", level), VID, DONGLE);
        return;
    }
    missed(st);
}

pub fn poll_via_dongle(ctx: &mut PollContext) {
    let mut cable = false;
    for (pid, _) in PMO_BOARDS {
        cable |= poll_cable(ctx, pid);
    }
    poll_dongle(ctx, cable);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, test_seam::with_product, HidCaps, HidFactory};

    /// Serializes the poll-loop tests: they share the module's session state (STATE), like the
    /// C++ global map they port.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn raw_hid(pid: u16, out_len: u16) -> HidColl {
        HidColl {
            path: format!("hid#via#{pid:04X}"),
            vid: VID,
            pid,
            iface: 1,
            caps: HidCaps {
                usage_page: 0xFF60,
                usage: 0x0061,
                input_report_byte_length: out_len,
                output_report_byte_length: out_len,
                feature_report_byte_length: 0,
            },
            ..Default::default()
        }
    }

    /// A full zero-filled PMO reply report: the real device answers with the whole report, and
    /// Ask() rejects anything shorter than the echo plus six bytes.
    fn pmo_reply(out_len: u16, cmd: u8, ok: u8, extra: &[u8]) -> Vec<u8> {
        let mut r = vec![0xAA, cmd, 0x00, 0x00, 0x00, 0x00, 0x00, ok];
        r.extend_from_slice(extra);
        r.resize(out_len as usize, 0);
        r
    }

    // ---- frames and helpers ----------------------------------------------------------------------

    #[test]
    fn pmo_frame_layout() {
        // [00] AA <cmd> <offset lo> <offset hi> <len> zero-filled to the report length
        let f = pmo_frame(33, 0x30, 0x18);
        assert_eq!(f.len(), 33);
        assert_eq!(&f[..6], &[0x00, 0xAA, 0x30, 0x00, 0x00, 0x18]);
        assert!(f[6..].iter().all(|&b| b == 0));
        // the cable uses the 0x38 length
        assert_eq!(pmo_frame(65, 0x10, 0x38)[5], 0x38);
    }

    #[test]
    fn raw_hid_channel_only() {
        assert!(is_raw_hid(&raw_hid(0x3009, 65)));
        assert!(is_raw_hid(&raw_hid(0x3002, 33)));
        // wrong interface, page or length
        let mut bad = raw_hid(0x3009, 65);
        bad.iface = 0;
        assert!(!is_raw_hid(&bad));
        let mut bad = raw_hid(0x3009, 64);
        bad.caps.usage_page = 0xFF60;
        bad.caps.input_report_byte_length = 64;
        assert!(!is_raw_hid(&bad));
    }

    #[test]
    fn via_name_strips_firmware_suffixes() {
        let c = raw_hid(0x3002, 33);
        assert_eq!(with_product("EVO80 2.4G", || via_name(&c)), "EVO80");
        assert_eq!(with_product("URX Core75 Wireless", || via_name(&c)), "URX Core75");
        assert_eq!(with_product("Wireless 2.4G Dongle", || via_name(&c)), "Wireless keyboard");
        assert_eq!(with_product("", || via_name(&c)), "Wireless keyboard");
    }

    // ---- PMO query ------------------------------------------------------------------------------

    fn via_dongle_io(reads: Vec<Vec<u8>>) -> MockFactory {
        MockFactory::new().with_reads(reads)
    }

    #[test]
    fn pmo_query_session_and_level() {
        let mut io = via_dongle_io(vec![
            pmo_reply(65, 0x10, 0x55, &[0x00]), // START ok, no paired pid
            pmo_reply(65, 0x30, 0x55, &[78, 0x00]), // GET_BATTERY: 78%
        ]);
        let mut d = io.open(&raw_hid(0x3009, 65)).expect("mock open");
        let mut paired = 0u16;
        assert_eq!(pmo_query(d.as_mut(), 65, Some(&mut paired)), 78);
        assert_eq!(paired, 0, "the cable replies carry no paired pid");
        let w = io.writes();
        assert_eq!(w.len(), 3, "START, GET_BATTERY, STOP_COMM");
        assert_eq!(&w[0][..6], &[0x00, 0xAA, 0x10, 0x00, 0x00, 0x38]);
        assert_eq!(&w[1][..6], &[0x00, 0xAA, 0x30, 0x00, 0x00, 0x18]);
        assert_eq!(&w[2][..6], &[0x00, 0xAA, 0x11, 0x00, 0x00, 0x38]);
    }

    #[test]
    fn pmo_query_silence_closes_the_session() {
        let mut io = MockFactory::new();
        let mut d = io.open(&raw_hid(0x3002, 33)).expect("mock open");
        assert_eq!(pmo_query(d.as_mut(), 33, None), -1);
        let w = io.writes();
        assert_eq!(w.len(), 3, "two STARTs (link waking up), then STOP without waiting");
        assert_eq!(&w[0][..3], &[0x00, 0xAA, 0x10]);
        assert_eq!(&w[2][..3], &[0x00, 0xAA, 0x11]);
    }

    #[test]
    fn pmo_query_paired_pid_from_start_reply() {
        // dongle reply ... 55 00 B0 36 09 30: the paired keyboard is 36B0:3009 (LE)
        let mut io = MockFactory::new().with_reads(vec![
            pmo_reply(65, 0x10, 0x55, &[0x00, 0xB0, 0x36, 0x09, 0x30]),
            pmo_reply(65, 0x30, 0x55, &[64, 0x00]),
        ]);
        let mut d = io.open(&raw_hid(0x3002, 33)).expect("mock open");
        let mut paired = 0u16;
        assert_eq!(pmo_query(d.as_mut(), 33, Some(&mut paired)), 64);
        assert_eq!(paired, 0x3009);
    }

    // ---- VIA query ------------------------------------------------------------------------------

    #[test]
    fn via_query_level_and_ff() {
        let mut io = MockFactory::new().with_reads(vec![vec![0x08, 0x00, 0x07, 75, 0, 0, 0, 0, 0, 0]]);
        let mut d = io.open(&raw_hid(0x3002, 33)).expect("mock open");
        assert_eq!(via_query(d.as_mut(), 33), 75);
        let w = &io.writes()[0];
        assert_eq!(w.len(), 33);
        assert_eq!(&w[..4], &[0x00, 0x08, 0x00, 0x07]);
        // VIA "unhandled" (FF) answers once and is rejected: no retry after a real reply
        let mut io = MockFactory::new().with_reads(vec![vec![0x08, 0x00, 0x07, 0xFF, 0, 0, 0, 0, 0, 0]]);
        let mut d = io.open(&raw_hid(0x3002, 33)).expect("mock open");
        assert_eq!(via_query(d.as_mut(), 33), -1);
        assert_eq!(io.writes().len(), 1, "a firmware reply ends the query, FF included");
    }

    // ---- poll loops ------------------------------------------------------------------------------

    #[test]
    fn pmo_cable_keyboard_on_usb() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        STATE.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let mut io = MockFactory::new().with_reads(vec![
            pmo_reply(65, 0x10, 0x55, &[0x00]),
            pmo_reply(65, 0x30, 0x55, &[78, 0x00]),
        ]);
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(raw_hid(0x3009, 65)); // WAVE 75 on its cable
        poll_via_dongle(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "via:36B0:3009");
        assert_eq!(s.name, "WAVE 75");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.via, "USB cable");
        assert_eq!(s.percent, 78);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, 0x3009));
    }

    #[test]
    fn cable_answered_skips_the_dongle() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        STATE.lock().unwrap_or_else(|e| e.into_inner()).clear();
        // The keyboard is on its cable: the dongle times out on START_COMM, so it is claimed
        // without a query instead of showing a stale or empty entry.
        let mut io = MockFactory::new().with_reads(vec![
            pmo_reply(65, 0x10, 0x55, &[0x00]),
            pmo_reply(65, 0x30, 0x55, &[78, 0x00]),
        ]);
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(raw_hid(0x3004, 65)); // Aurora 80 on its cable
        ctx.colls.push(raw_hid(0x3002, 33)); // and the dongle it came with
        poll_via_dongle(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "via:36B0:3004");
        assert!(ctx.is_claimed(VID, DONGLE), "dongle claimed without a query");
        assert_eq!(io.writes().len(), 3, "only the cable's START/GET/STOP went out");
        assert!(io.writes().iter().all(|w| w[1] == 0xAA), "no VIA frame: the dongle was never queried");
    }

    #[test]
    fn dongle_pmo_paired_keyboard() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        STATE.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let mut io = MockFactory::new().with_reads(vec![
            pmo_reply(65, 0x10, 0x55, &[0x00, 0xB0, 0x36, 0x09, 0x30]), // paired: 36B0:3009
            pmo_reply(65, 0x30, 0x55, &[64, 0x00]),
        ]);
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(raw_hid(0x3002, 33)); // the dongle itself
        with_product("Wireless 2.4G Dongle", || poll_via_dongle(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "via:36B0:3009", "the paired keyboard's pid, not the dongle's");
        assert_eq!(s.name, "WAVE 75");
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 64);
        assert!(ctx.is_claimed(VID, DONGLE));
    }

    #[test]
    fn dongle_urx_tries_via_first() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        STATE.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let mut io = MockFactory::new().with_reads(vec![vec![0x08, 0x00, 0x07, 75, 0, 0, 0, 0, 0, 0]]);
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(raw_hid(0x3002, 33));
        with_product("URX Core75 Wireless", || poll_via_dongle(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "via:36B0:3002", "the dongle keeps its own pid when nothing is paired");
        assert_eq!(s.name, "URX Core75", "the product string minus the suffix");
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 75);
        // VIA goes first: the first write is the custom-get request, no PMO frame
        let w = &io.writes()[0];
        assert_eq!(&w[..4], &[0x00, 0x08, 0x00, 0x07]);
        assert_eq!(io.writes().len(), 1, "the first protocol that answers ends the query");
    }

    #[test]
    fn dongle_unanswered_backs_off() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        STATE.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let mut io = MockFactory::new();
        let probe = io.clone(); // shares the mock state; ctx borrows io
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(raw_hid(0x3002, 33));
        with_product("Wireless 2.4G Dongle", || poll_via_dongle(&mut ctx));
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, DONGLE), "a silent dongle stays unclaimed");
        let writes_after_first = probe.writes().len();
        assert!(writes_after_first >= 4, "both protocols were tried");
        // second poll within the back-off window: no new query
        poll_via_dongle(&mut ctx);
        assert_eq!(probe.writes().len(), writes_after_first, "back-off skips the second poll");
        // and the state was erased when the dongle is gone
        ctx.colls.clear();
        poll_via_dongle(&mut ctx);
        assert!(STATE.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }
}
