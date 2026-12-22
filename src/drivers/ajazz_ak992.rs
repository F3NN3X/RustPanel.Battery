//! AJAZZ AK992 on the Telink 2.4 GHz receiver (320F:50C3). EVision's read-only battery query is
//! documented in https://github.com/HeyOkay/HaloBattery/blob/main/docs/protocols.md and verified on
//! this receiver. Numbered report 04 echoes the little-endian request ID and command 1A, then reports
//! the percentage and charging state at bytes 8 and 9 (including the report ID).
//! Port of src/drivers/ajazz_ak992.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x320F;
const PID: u16 = 0x50C3;
const REPORT: u8 = 0x04;
const BATTERY_COMMAND: u8 = 0x1A;
const REPORT_SIZE: usize = 64;

/// True when `r` is the status reply echoing the request ID (low, high).
fn parse_reply(r: &[u8], lo: u8, hi: u8) -> Option<(i32, bool)> {
    if r.len() < 10 || r[0] != REPORT || r[1] != lo || r[2] != hi || r[3] != BATTERY_COMMAND ||
        r[5] != 0 || r[6] != 0 || r[8] > 100 || r[9] > 2 {
        return None;
    }
    Some((r[8] as i32, r[9] != 0))
}

fn read_battery(d: &mut dyn HidIo, status: &mut DeviceStatus) -> bool {
    let sequence = now_ms() as u16;
    let lo = sequence as u8;
    let hi = (sequence >> 8) as u8;
    d.flush();
    if !d.write(&[REPORT, lo, hi, BATTERY_COMMAND], 300) { return false; }

    let end = now_ms() + 600;
    let mut reply = Vec::new();
    while now_ms() < end {
        let left = (end - now_ms()) as u32;
        if d.read(&mut reply, left) < 0 { return false; }
        if let Some((percent, charging)) = parse_reply(&reply, lo, hi) {
            status.percent = percent;
            status.charging = charging;
            return true;
        }
    }
    false
}

pub fn poll_ajazz_ak992(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) { return; }
    for c in ctx.find(VID, PID, |c| {
        c.iface == 1 && c.page() == 0xFF1C && c.usage() == 0x0092 &&
            c.in_len() as usize == REPORT_SIZE && c.out_len() as usize == REPORT_SIZE && c.feat_len() == 0
    }) {
        let Some(mut d) = ctx.open(&c) else { continue };
        let mut status = DeviceStatus::default();
        if !read_battery(d.as_mut(), &mut status) { continue; }
        status.key = "ajazz-ak992:320F:50C3".into();
        status.name = "AJAZZ AK992".into();
        status.kind = DeviceKind::Keyboard;
        status.via = "2.4 GHz receiver".into();
        status.grace_sec = 1800;
        ctx.add(status, VID, PID);
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl, HidFactory, HidIo};
    use std::cell::RefCell;
    use std::rc::Rc;

    fn coll() -> HidColl {
        HidColl {
            vid: VID, pid: PID, iface: 1, path: "ak992".into(),
            caps: HidCaps { usage_page: 0xFF1C, usage: 0x0092,
                input_report_byte_length: REPORT_SIZE as u16, output_report_byte_length: REPORT_SIZE as u16,
                ..Default::default() },
            ..Default::default()
        }
    }

    #[test]
    fn parse_reply_checks_echo_and_ranges() {
        let mut r = vec![0u8; 12];
        r[0] = REPORT; r[1] = 0x34; r[2] = 0x12; r[3] = BATTERY_COMMAND; r[8] = 66; r[9] = 2;
        assert_eq!(parse_reply(&r, 0x34, 0x12), Some((66, true)));
        assert_eq!(parse_reply(&r, 0x35, 0x12), None, "wrong echoed request id");
        assert_eq!(parse_reply(&r, 0x34, 0x13), None, "wrong echoed high byte");
        let mut bad = r.clone(); bad[3] = 0x1B;
        assert_eq!(parse_reply(&bad, 0x34, 0x12), None, "wrong command");
        let mut bad = r.clone(); bad[5] = 1;
        assert_eq!(parse_reply(&bad, 0x34, 0x12), None, "byte 5 must be 0");
        let mut bad = r.clone(); bad[8] = 101;
        assert_eq!(parse_reply(&bad, 0x34, 0x12), None, "percent out of range");
        let mut bad = r.clone(); bad[9] = 3;
        assert_eq!(parse_reply(&bad, 0x34, 0x12), None, "charging state out of range");
        assert_eq!(parse_reply(&r[..9], 0x34, 0x12), None, "short buffer");
    }

    // The request ID echoes the poll clock, so the transport must echo the write back into the
    // reply; hid::mock cannot synthesise that.
    struct Echo { sh: Rc<RefCell<(u8, u8, u8)>> }

    impl HidIo for Echo {
        fn write(&mut self, data: &[u8], _timeout_ms: u32) -> bool {
            *self.sh.borrow_mut() = (data[0], data[1], data[2]);
            true
        }
        fn read(&mut self, buf: &mut Vec<u8>, _timeout_ms: u32) -> i32 {
            let (id, lo, hi) = *self.sh.borrow();
            let mut r = vec![0u8; 12];
            r[0] = id; r[1] = lo; r[2] = hi; r[3] = BATTERY_COMMAND; r[8] = 77; r[9] = 1;
            buf.clear(); buf.extend_from_slice(&r);
            r.len() as i32
        }
        fn set_output_and_read(&mut self, _d: &[u8], _b: &mut Vec<u8>, _t: u32) -> i32 { -1 }
        fn flush(&mut self) {}
        fn set_feature(&mut self, _d: &[u8]) -> bool { true }
        fn get_feature(&mut self, _id: u8, _out: &mut Vec<u8>) -> bool { false }
        fn get_input_report(&mut self, _id: u8, _out: &mut Vec<u8>) -> bool { false }
    }

    struct EchoFactory { sh: Rc<RefCell<(u8, u8, u8)>> }

    impl HidFactory for EchoFactory {
        fn open(&mut self, _c: &HidColl) -> Option<Box<dyn HidIo>> {
            Some(Box::new(Echo { sh: self.sh.clone() }))
        }
        fn open_read_only(&mut self, c: &HidColl) -> Option<Box<dyn HidIo>> { self.open(c) }
        fn open_feature_only(&mut self, c: &HidColl) -> Option<Box<dyn HidIo>> { self.open(c) }
    }

    #[test]
    fn happy_path_echoes_request_id() {
        let mut io = EchoFactory { sh: Rc::new(RefCell::new((0, 0, 0))) };
        let mut ctx = PollContext::new(&mut io);
        ctx.colls.push(coll());
        poll_ajazz_ak992(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "ajazz-ak992:320F:50C3");
        assert_eq!(s.name, "AJAZZ AK992");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.percent, 77);
        assert!(s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID));
    }
}