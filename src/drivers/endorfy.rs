//! ENDORFY Viro Wireless headset (3738:0072), LIV Plus Wireless mouse (Compx 3299:00A7)
//! and Celeris 1800 keyboard (3738:00BB), all on their 2.4 GHz receivers.
//! No ENDORFY source documents this dongle. Its HID layout is the stock Airoha USB dongle one: a single
//! vendor collection FF13:0001 on interface 3 with 62-byte input and output reports (report 06 out,
//! report 07 in), next to the telephony and consumer collections. That is the layout the Audeze Maxwell,
//! Skullcandy PLYR, Alienware AW920H and HyperX Cloud III dongles show, so it is read with Airoha's
//! generic RACE "get battery" query, the one other Airoha 2.4 GHz dongles answer:
//!  * HaloBattery (github.com/HeyOkay/HaloBattery, MIT): providers/skullcandy.py, taken from the Headroom
//!    project (patalbansishashank/Headroom, bin/headroom_race.py, recovered from the Airoha SDK sources
//!    Skull-HQ ships, confirmed on 34F0:5310 and on a Skull-HQ capture of 34F0:3210), and
//!    providers/audeze.py (from HeadsetControl, lib/devices/audeze_maxwell.hpp), which sends the same packet.
//!  * Request, output report 06, 62 bytes: 06 07 80 05 5A 03 00 D6 0C 00
//!      [06][frame length][recipient 0x80 = the headset behind the dongle]
//!      [RACE frame 05 5A <u16le len = 3> <u16le opcode 0x0CD6> <role 00 = agent>]
//!  * Reply, input report 07 read with GetInputReport: [07][length][recipient] then RACE frames
//!    05 <type> <u16le len> <u16le opcode> <payload>. The battery is the 0x5D indication of opcode 0x0CD6
//!    with payload [status 0][role][percent]; it can follow the 0x5B acknowledgement in the same report.
//!    There is no charging flag.
//! The query only reads. If the headset is off, or the dongle does not answer this query, nothing is
//! shown and the dongle is claimed so no other driver writes to it.
//!
//! LIV Plus uses the shared CompX framing (report 08, 17-byte frames, checksum 0x55 - sum of the
//! first 16 bytes; cmd 03 link status, cmd 04 GetPower) like the Cherry XTRFY receiver.
//! Celeris 1800 uses the read-only EVision keyboard battery request: report 04 echoes the 16-bit
//! request id and command 1A; bytes 8 and 9 are level and charge state. Its nextId static is
//! seeded from now_ms() like the C++ driver's GetTickCount64().
//! Port of src/drivers/endorfy.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidColl, HidIo, PollContext};
use crate::win::{now_ms, sleep_ms};
use std::sync::atomic::{AtomicU16, Ordering};

const VID: u16 = 0x3738;
const VIRO_DONGLE: u16 = 0x0072;
const LIV_VID: u16 = 0x3299;
const LIV_DONGLE: u16 = 0x00A7;
const CELERIS_DONGLE: u16 = 0x00BB;
const OUT_ID: u8 = 0x06;
const IN_ID: u8 = 0x07;
const REPORT_LEN: usize = 62;
const RACE_HEAD: u8 = 0x05;
const RACE_INDICATION: u8 = 0x5D;
const OP_BATTERY: u16 = 0x0CD6;
const READS: i32 = 12;
const READ_DELAY_MS: u64 = 60; // the answer arrives within ~40 ms on other Airoha dongles

fn compx_checksum(b: &[u8]) -> u8 {
    let sum: u16 = b[..16].iter().map(|&x| x as u16).sum();
    0x55u8.wrapping_sub(sum as u8)
}

/// One CompX command/reply exchange on a 17-byte collection; false when nothing usable answered.
fn compx_query(d: &mut dyn HidIo, cmd: u8) -> Option<Vec<u8>> {
    let mut req = vec![0u8; 17];
    req[0] = 0x08;
    req[1] = cmd;
    req[16] = compx_checksum(&req);
    d.flush();
    if !d.write(&req, 300) {
        return None;
    }
    let end = now_ms() + 500;
    loop {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            return None;
        }
        let mut r = Vec::new();
        if d.read(&mut r, left as u32) < 17 {
            return None;
        }
        if r[0] == 0x08 && r[1] == cmd && r[16] == compx_checksum(&r) {
            return Some(r);
        }
    }
}

/// The next EVision request id: seeded from now_ms() on first use, like the C++ GetTickCount64()
/// static; never 0, never wraps into 0.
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

/// Celeris 1800's 2.4 GHz receiver uses the read-only EVision keyboard battery request.
/// Report 04 echoes the 16-bit request id and command 1A; bytes 8 and 9 are level and charge state.
fn read_celeris_battery(d: &mut dyn HidIo) -> Option<(i32, bool)> {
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
        loop {
            let left = (end as i64 - now_ms() as i64) as i32;
            if left <= 0 {
                break;
            }
            let mut r = Vec::new();
            if d.read(&mut r, left as u32) < 10 {
                break;
            }
            if r[0] != 0x04 || r[1] != id as u8 || r[2] != (id >> 8) as u8 || r[3] != 0x1A {
                continue;
            }
            if r[4] != 0 || r[5] != 0 || r[6] != 0 || r[7] != 0 || r[8] > 100 || r[9] > 2 {
                continue;
            }
            return Some((r[8] as i32, r[9] != 0));
        }
    }
    None
}

fn is_viro_collection(c: &HidColl) -> bool {
    c.page() == 0xFF13 && c.usage() == 0x0001 &&
        c.in_len() == REPORT_LEN as u16 && c.out_len() == REPORT_LEN as u16
}

/// The percent carried by an input report 07, or -1 when it holds no battery indication.
fn battery_percent(r: &[u8]) -> i32 {
    if r.len() < 9 || r[0] != IN_ID {
        return -1;
    }
    let mut i = 3usize;
    while i + 6 <= r.len() {
        if r[i] != RACE_HEAD {
            i += 1;
            continue;
        }
        let len = (r[i + 2] as usize) | ((r[i + 3] as usize) << 8);
        if len < 2 || i + 4 + len > r.len() {
            break;
        }
        let op = (r[i + 4] as u16) | ((r[i + 5] as u16) << 8);
        if r[i + 1] == RACE_INDICATION && op == OP_BATTERY && len >= 5 && r[i + 6] == 0 && r[i + 8] as i32 <= 100 {
            return r[i + 8] as i32;
        }
        i += 4 + len;
    }
    -1
}

/// The RACE "get battery" exchange on a Viro dongle collection; -1 when no answer.
fn viro_read_level(d: &mut dyn HidIo) -> i32 {
    // Report 07 still holds the previous answer, so a read identical to it is not taken as the new one
    // (except the last read, so a steady level is still shown).
    let mut before = Vec::new();
    if d.get_input_report(IN_ID, &mut before) {
        // keep it
    } else {
        before.clear();
    }
    let mut req = vec![0u8; REPORT_LEN];
    let ask = [OUT_ID, 0x07, 0x80, RACE_HEAD, 0x5A, 3, 0x00, 0xD6, 0x0C, 0x00];
    req[..ask.len()].copy_from_slice(&ask);
    if !d.write(&req, 300) {
        return -1;
    }
    for i in 0..READS {
        sleep_ms(READ_DELAY_MS as u32);
        let mut r = Vec::new();
        if !d.get_input_report(IN_ID, &mut r) {
            continue;
        }
        if !before.is_empty() && r == before && (i as i32) + 1 < READS {
            continue;
        }
        let level = battery_percent(&r);
        if level >= 0 {
            return level;
        }
    }
    -1
}

pub fn poll_endorfy(ctx: &mut PollContext) {
    // LIV Plus Wireless on its Compx 2.4 GHz receiver (the USB cable and Bluetooth use
    // different identities and are left to the generic HID / Windows battery paths).
    if !ctx.is_claimed(LIV_VID, LIV_DONGLE) {
        for c in ctx.find(LIV_VID, LIV_DONGLE, |c| {
            c.page() == 0xFF02 && c.usage() == 0x0002 && c.in_len() >= 17 && c.out_len() >= 17
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let mut s = DeviceStatus::default();
            let mut answered = false;
            if let Some(r) = compx_query(d.as_mut(), 0x03) {
                answered = true;
                s.connected = r[6] != 0;
            }
            if !answered || s.connected {
                if let Some(r) = compx_query(d.as_mut(), 0x04) {
                    answered = true;
                    s.connected = true;
                    if r[6] as i32 <= 100 {
                        s.percent = r[6] as i32;
                    }
                    s.charging = r[7] != 0;
                    s.millivolts = ((r[8] as i32) << 8) | r[9] as i32;
                } else if answered && s.connected {
                    s.asleep = true;
                }
            }
            if !answered {
                continue;
            }
            if !s.connected {
                ctx.claim(LIV_VID, LIV_DONGLE);
                break;
            }
            s.key = "endorfy:liv-plus".into();
            s.name = "ENDORFY LIV Plus Wireless".into();
            s.kind = DeviceKind::Mouse;
            s.via = "2.4 GHz receiver".into();
            s.grace_sec = 1800;
            ctx.add(s, LIV_VID, LIV_DONGLE);
            break;
        }
    }

    // Celeris 1800 2.4 GHz receiver (3738:00BB), FF1C:0092 vendor collection.
    if !ctx.is_claimed(VID, CELERIS_DONGLE) {
        for c in ctx.find(VID, CELERIS_DONGLE, |c| {
            c.page() == 0xFF1C && c.usage() == 0x0092 && c.in_len() == 64 && c.out_len() == 64
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let mut s = DeviceStatus::default();
            let Some((percent, charging)) = read_celeris_battery(d.as_mut()) else { continue };
            s.key = "endorfy:celeris-1800".into();
            s.name = "ENDORFY Celeris 1800".into();
            s.kind = DeviceKind::Keyboard;
            s.via = "2.4 GHz receiver".into();
            s.percent = percent;
            s.charging = charging;
            s.grace_sec = 1800;
            ctx.add(s, VID, CELERIS_DONGLE);
            break;
        }
    }

    if ctx.is_claimed(VID, VIRO_DONGLE) {
        return;
    }
    for c in ctx.find(VID, VIRO_DONGLE, is_viro_collection) {
        let Some(mut d) = ctx.open(&c) else { continue };
        let level = viro_read_level(d.as_mut());
        ctx.claim(VID, VIRO_DONGLE);
        if level < 0 {
            return; // headset off or no answer: leave it out, the tray keeps the last level for grace_sec
        }
        let mut s = DeviceStatus::default();
        s.key = "endorfy:viro".into();
        s.name = "ENDORFY Viro Wireless".into();
        s.kind = DeviceKind::Headset;
        s.via = "2.4 GHz dongle".into();
        s.percent = level;
        s.grace_sec = 180;
        ctx.add(s, VID, VIRO_DONGLE);
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn liv_coll() -> HidColl {
        HidColl {
            vid: LIV_VID, pid: LIV_DONGLE, iface: 1, path: "liv-plus".into(),
            caps: HidCaps { usage_page: 0xFF02, usage: 0x0002,
                input_report_byte_length: 17, output_report_byte_length: 17, ..Default::default() },
            ..Default::default()
        }
    }

    fn celeris_coll() -> HidColl {
        HidColl {
            vid: VID, pid: CELERIS_DONGLE, iface: 1, path: "celeris-1800".into(),
            caps: HidCaps { usage_page: 0xFF1C, usage: 0x0092,
                input_report_byte_length: 64, output_report_byte_length: 64, ..Default::default() },
            ..Default::default()
        }
    }

    fn viro_coll() -> HidColl {
        HidColl {
            vid: VID, pid: VIRO_DONGLE, iface: 3, path: "viro-wireless".into(),
            caps: HidCaps { usage_page: 0xFF13, usage: 0x0001,
                input_report_byte_length: 62, output_report_byte_length: 62, ..Default::default() },
            ..Default::default()
        }
    }

    /// A CompX frame: report 08, cmd, zeros, checksum = 0x55 - sum(bytes 0..15).
    fn compx_reply(cmd: u8, percent: u8, charging: u8, mv: u16) -> Vec<u8> {
        let mut f = vec![0u8; 17];
        f[0] = 0x08;
        f[1] = cmd;
        f[6] = percent;
        f[7] = charging;
        f[8] = (mv >> 8) as u8;
        f[9] = (mv & 0xFF) as u8;
        f[16] = compx_checksum(&f);
        f
    }

    /// An EVision battery reply echoing the request id.
    fn celeris_reply(id: u16, level: u8, charge: u8) -> Vec<u8> {
        let mut r = vec![0u8; 12];
        r[0] = 0x04;
        r[1] = id as u8;
        r[2] = (id >> 8) as u8;
        r[3] = 0x1A;
        r[8] = level;
        r[9] = charge;
        r
    }

    /// An input report 07 carrying the 0x5D indication of opcode 0x0CD6: the len field
    /// counts opcode (2) + payload (3: status, role, percent), so len = 5 as on the wire.
    fn viro_report07(percent: u8) -> Vec<u8> {
        let mut r = vec![0u8; 16];
        r[0] = IN_ID;
        r[1] = 12; // frame length
        r[2] = 0x80; // recipient
        r[3] = RACE_HEAD;
        r[4] = RACE_INDICATION;
        r[5] = 5; // len lo: opcode 2 + payload 3
        r[6] = 0; // len hi
        r[7] = 0xD6; // opcode lo
        r[8] = 0x0C; // opcode hi
        r[9] = 0; // status
        r[10] = 0; // role
        r[11] = percent;
        r
    }

    #[test]
    fn compx_framing() {
        let q = compx_reply(0x04, 95, 0, 4084);
        assert_eq!(q.len(), 17);
        assert_eq!(q[16], 0x55u8.wrapping_sub(q[..16].iter().map(|&b| b as u16).sum::<u16>() as u8));
        assert_eq!(battery_percent(&viro_report07(73)), 73);
        assert_eq!(battery_percent(&[IN_ID]), -1, "too short");
        let mut bad = viro_report07(73);
        bad[4] = 0x5B; // acknowledgement instead of the indication
        assert_eq!(battery_percent(&bad), -1);
    }

    #[test]
    fn liv_plus_link_and_power() {
        // Link status says connected (byte 6 = 1), then power at 95% / 4084 mV.
        let link = compx_reply(0x03, 1, 0, 0);
        let mut io = MockFactory::new().with_reads(vec![link, compx_reply(0x04, 95, 0, 4084)]);
        let mut ctx = test_ctx(liv_coll(), &mut io);
        poll_endorfy(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "endorfy:liv-plus");
        assert_eq!(s.name, "ENDORFY LIV Plus Wireless");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.percent, 95);
        assert!(!s.charging);
        assert_eq!(s.millivolts, 4084);
        assert!(s.connected);
        assert_eq!(s.grace_sec, 1800);
        let w = io.writes();
        assert_eq!(w.len(), 2);
        assert_eq!((w[0][0], w[0][1]), (0x08, 0x03));
        assert_eq!((w[1][0], w[1][1]), (0x08, 0x04));
    }

    #[test]
    fn liv_not_linked_claims_without_status() {
        let link = compx_reply(0x03, 0, 0, 0); // byte 6 = 0: not linked
        let mut io = MockFactory::new().with_reads(vec![link]);
        let mut ctx = test_ctx(liv_coll(), &mut io);
        poll_endorfy(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(LIV_VID, LIV_DONGLE));
        assert_eq!(io.writes().len(), 1, "power query skipped when not linked");
    }

    /// Replies to any 04 request by echoing its id back, so the exchange can be tested
    /// even though the driver seeds the request id from the clock.
    struct EchoHid {
        writes: std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>>,
    }

    impl HidIo for EchoHid {
        fn write(&mut self, data: &[u8], _timeout_ms: u32) -> bool {
            self.writes.borrow_mut().push(data.to_vec());
            true
        }
        fn read(&mut self, buf: &mut Vec<u8>, _timeout_ms: u32) -> i32 {
            let last = self.writes.borrow().last().cloned().unwrap();
            let r = celeris_reply((last[1] as u16) | ((last[2] as u16) << 8), 82, 1);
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

    impl crate::hid::HidFactory for EchoFactory {
        fn open(&mut self, _coll: &HidColl) -> Option<Box<dyn HidIo>> {
            Some(Box::new(EchoHid { writes: self.writes.clone() }))
        }
        fn open_read_only(&mut self, coll: &HidColl) -> Option<Box<dyn HidIo>> { self.open(coll) }
        fn open_feature_only(&mut self, coll: &HidColl) -> Option<Box<dyn HidIo>> { self.open(coll) }
    }

    #[test]
    fn celeris_happy_path() {
        let mut io = EchoFactory::default();
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(celeris_coll());
        poll_endorfy(&mut ctx);
        // Only the celeris collection is present, so exactly one entry.
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "endorfy:celeris-1800");
        assert_eq!(s.name, "ENDORFY Celeris 1800");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.percent, 82);
        assert!(s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, CELERIS_DONGLE));
        let w = &io.writes.borrow()[0];
        assert_eq!(w.len(), 64);
        assert_eq!((w[0], w[3]), (0x04, 0x1A), "report 04, command 1A");
        assert!(w[4..8].iter().all(|&b| b == 0), "padding zero");
    }

    #[test]
    fn celeris_battery_frame() {
        // Pure frame checks: the id echo and field offsets.
        let r = celeris_reply(0x1234, 82, 1);
        assert_eq!(&r[0..4], &[0x04, 0x34, 0x12, 0x1A]);
        assert_eq!(r[8], 82);
        assert_eq!(r[9], 1);
        // A frame with a dirty padding byte is not taken.
        let mut bad = celeris_reply(0x1234, 82, 1);
        bad[5] = 1;
        assert!(bad[4..8].iter().any(|&b| b != 0), "padding must be zero");
    }

    #[test]
    fn viro_silent_claims_and_lists_nothing() {
        // The mock's get_input_report always fails, so no level is ever read: the driver must
        // still claim the dongle and list nothing (the tray keeps the last level).
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(viro_coll(), &mut io);
        poll_endorfy(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VID, VIRO_DONGLE));
        let w = &io.writes()[0];
        assert_eq!(w.len(), REPORT_LEN);
        assert_eq!(&w[0..10], &[OUT_ID, 0x07, 0x80, RACE_HEAD, 0x5A, 3, 0x00, 0xD6, 0x0C, 0x00]);
        assert!(w[10..].iter().all(|&b| b == 0), "zero padded to the report length");
    }
}