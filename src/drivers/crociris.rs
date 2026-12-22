//! CROCIRIS X7 series wireless mice through their 8K receiver (36F9:AA20, "X7 Receiver 8K").
//! CROCIRIS is XIBERIA's mouse brand; the X7 and X7 Ultra Max ship with this receiver.
//!
//! Protocol read from the vendor's own WebHID driver (hub.crociris.com, its index-*.js bundle: the
//! "LE" codec with encodeMouseFrame/parseMouseFrame) and confirmed on hardware, showing 97% while
//! the mouse was linked through its receiver:
//!   vendor collection FF0A:0001, report id 0, 64 bytes of report data (65 with the leading id byte)
//!   request: AA <cmd> <len> 00 <payload...>   zero padded to the report length
//!   reply:   55 <cmd> <len> 00 <payload...>
//!   cmd 0x12 = GetDeviceStatus, empty payload, read-only
//!   reply payload[0] = charging (1 = yes), payload[1] = battery percent, payload[2] = full,
//!   payload[3] & 0x0F = link mode (1 = the mouse is linked through this receiver)
//! While the mouse sleeps the receiver keeps answering, but reports 0 for the level. A powered mouse
//! is never at 0%, so 0 is treated as a missing reading: the last value is kept, dimmed, until a
//! plausible level arrives. (Before this check the taskbar showed 0% for a mouse that still worked.)
//! The last plausible reading is kept in a module static, as the C++ driver's statics did.
//! Port of src/drivers/crociris.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x36F9;
const RECEIVER: u16 = 0xAA20;
const REQUEST_HEADER: u8 = 0xAA;
const REPLY_HEADER: u8 = 0x55;
const GET_DEVICE_STATUS: u8 = 0x12;
const POLL_BUDGET_MS: u64 = 1000;

/// Decodes one GetDeviceStatus reply (leading 0 report id stripped by the transport):
/// [55][12][len][00][charging][percent][full]... false when `r` is not a plausible one.
fn parse_reply(r: &[u8]) -> Option<(i32, bool, bool)> {
    if r.len() < 6 || r[0] != REPLY_HEADER || r[1] != GET_DEVICE_STATUS {
        return None;
    }
    let len = r[2];
    if len < 2 || r.len() < 4 + len as usize {
        return None;
    }
    // Symptom: the taskbar showed 0% for a mouse that still worked. Cause: while the mouse
    // sleeps the receiver answers 0 for the level. A mouse in use is never at 0% (it would have
    // shut down already), so skip that reading and keep the last one, dimmed, instead of 0.
    if r[4] > 1 || r[5] == 0 || r[5] > 100 {
        return None; // charging flag or level not plausible
    }
    Some((r[5] as i32, r[4] == 1, len > 2 && r[6] == 1))
}

/// The last plausible reading, kept across polls so a sleeping mouse is not shown at 0%.
fn last_reading() -> (i32, bool) {
    use std::sync::Mutex;
    static LAST: Mutex<(i32, bool)> = Mutex::new((-1, false));
    let Ok(g) = LAST.lock() else { return (-1, false) };
    *g
}

fn save_reading(percent: i32, charging: bool) {
    use std::sync::Mutex;
    static LAST: Mutex<(i32, bool)> = Mutex::new((-1, false));
    if let Ok(mut g) = LAST.lock() {
        *g = (percent, charging);
    }
}

/// One request/reply exchange; false when the receiver did not answer plausibly in time.
fn read_battery(d: &mut dyn HidIo, out_len: usize) -> Option<(i32, bool, bool)> {
    d.flush();
    let mut req = vec![0u8; out_len];
    req[0] = 0x00; // unnumbered report: the buffer still starts with the id byte
    req[1] = REQUEST_HEADER;
    req[2] = GET_DEVICE_STATUS;
    req[3] = 0x00; // payload length
    req[4] = 0x00;
    if !d.write(&req, 200) {
        return None;
    }
    let end = now_ms() + POLL_BUDGET_MS;
    let mut r = Vec::new();
    while now_ms() < end {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            return None;
        }
        if d.read(&mut r, left as u32) < 6 {
            continue;
        }
        if let Some(v) = parse_reply(&r) {
            return Some(v);
        }
    }
    None
}

pub fn poll_crociris(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, RECEIVER) {
        return;
    }
    // The mouse sleeps on its own schedule; keep the last reading for the next poll.
    for c in ctx.find(VID, RECEIVER, |c: &HidColl| {
        c.page() == 0xFF0A && c.usage() == 0x0001 && c.in_len() >= 6 && c.out_len() >= 5
    }) {
        let Some(mut d) = ctx.open(&c) else { continue };
        let (mut percent, mut charging) = last_reading();
        let mut full = false;
        let answered = match read_battery(d.as_mut(), c.out_len() as usize) {
            Some((p, ch, fu)) => {
                percent = p;
                charging = ch;
                full = fu;
                if p >= 0 {
                    save_reading(p, ch);
                }
                true
            }
            None => false,
        };
        let mut s = DeviceStatus::default();
        s.key = "crociris:x7".into();
        s.name = hid_product(&c);
        if s.name.is_empty() {
            s.name = "CROCIRIS X7".into();
        }
        s.kind = DeviceKind::Mouse;
        s.via = "2.4 GHz receiver".into();
        s.percent = percent;
        s.charging = charging;
        s.full = full as i32;
        s.asleep = !answered;
        s.grace_sec = 1800;
        ctx.add(s, VID, RECEIVER);
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn coll() -> HidColl {
        HidColl {
            vid: VID, pid: RECEIVER, iface: 1, path: "x7-receiver".into(),
            caps: HidCaps { usage_page: 0xFF0A, usage: 0x0001,
                input_report_byte_length: 65, output_report_byte_length: 65, ..Default::default() },
            ..Default::default()
        }
    }

    /// A status reply as the transport delivers it (leading 0 report id stripped):
    /// [55][12][len][00][charging][percent][full]...
    fn reply(charging: u8, percent: u8, full: u8) -> Vec<u8> {
        let mut r = vec![0u8; 8];
        r[0] = REPLY_HEADER;
        r[1] = GET_DEVICE_STATUS;
        r[2] = 4; // payload length: charging, percent, full, link mode
        r[4] = charging;
        r[5] = percent;
        r[6] = full;
        r
    }

    #[test]
    fn parse_replies() {
        assert_eq!(parse_reply(&reply(0, 97, 0)).unwrap(), (97, false, false));
        assert_eq!(parse_reply(&reply(1, 50, 1)).unwrap(), (50, true, true));
        assert!(parse_reply(&reply(2, 50, 0)).is_none(), "bad charging flag");
        assert!(parse_reply(&reply(0, 0, 0)).is_none(), "0 is a sleeping receiver, not a level");
        assert!(parse_reply(&reply(0, 101, 0)).is_none(), "percent out of range");
        assert!(parse_reply(&[REPLY_HEADER, 0x13, 4, 0, 1, 50]).is_none(), "wrong command");
        assert!(parse_reply(&[REPLY_HEADER, GET_DEVICE_STATUS, 4, 0, 0, 50]).is_none(), "short buffer");
    }

    #[test]
    fn happy_path() {
        let mut io = MockFactory::new().with_reads(vec![reply(1, 97, 0)]);
        let mut ctx = test_ctx(coll(), &mut io);
        // With a product string the receiver's own name is used.
        crate::hid::test_seam::with_product("X7 Receiver 8K", || poll_crociris(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "crociris:x7");
        assert_eq!(s.name, "X7 Receiver 8K", "the receiver's own product string");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.percent, 97);
        assert!(s.charging);
        assert!(!s.asleep);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, RECEIVER));
        let w = &io.writes()[0];
        assert_eq!((w[0], w[1], w[2], w[3]), (0x00, REQUEST_HEADER, GET_DEVICE_STATUS, 0));
        assert!(w[4..].iter().all(|&b| b == 0), "zero padded to the report length");
    }

    #[test]
    fn silent_receiver_keeps_last_value() {
        let mut io = MockFactory::new(); // no replies
        let mut ctx = test_ctx(coll(), &mut io);
        poll_crociris(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert!(s.asleep);
        assert_eq!(s.percent, -1, "nothing plausible heard yet: no level");
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, RECEIVER));
    }

    #[test]
    fn wrong_report_sizes_are_left_to_other_drivers() {
        let mut c = coll();
        c.caps.input_report_byte_length = 5;
        c.caps.output_report_byte_length = 4;
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(c, &mut io);
        poll_crociris(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, RECEIVER));
    }
}