//! DEXP GS Flare wireless mouse on its "2.4G Wireless Receiver" (32C2:0027).
//! Protocol from Rpbattery issue #4205 (USBPcap captures of the vendor
//! "DEXP GS Flare" app and the app's own parser), not hardware-tested here:
//!   vendor collection FF0F:0001, 32-byte input / 16-byte output reports, report id 0E.
//!   request: output [0E 20 00 .. 00] (16 bytes)
//!   reply:   input  [0E 20 03 15 45 00 1C 48 b8 b9 ..] (32 bytes)
//!            b8: bit 7 = charging, bits 0..6 = battery percent; b9: bit 7 = mouse linked to the receiver.
//! The receiver also pushes 0E 20 reports on link up / down, which carry the same fields.
//! Read-only: the request only asks for the status report.
//! Port of src/drivers/dexp.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x32C2;
const PID_FLARE: u16 = 0x0027;

/// Decodes one status reply: false when `r` is not a 0E 20 report.
fn parse_status(r: &[u8]) -> Option<(u8, bool)> {
    if r.len() < 10 || r[0] != 0x0E || r[1] != 0x20 {
        return None;
    }
    Some((r[8], (r[9] & 0x80) != 0)) // level byte; bit 7 of b9 = mouse linked
}

/// Sends the status request and waits up to one second for a reply.
fn query_status(d: &mut dyn HidIo) -> Option<(u8, bool)> {
    d.flush();
    let mut req = vec![0u8; 16];
    req[0] = 0x0E;
    req[1] = 0x20;
    if !d.write(&req, 200) {
        return None;
    }
    let end = now_ms() + 1000;
    loop {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            return None;
        }
        let mut r = Vec::new();
        let n = d.read(&mut r, left.min(200) as u32);
        if n < 0 {
            return None; // read timeout: no status report arrived
        }
        if let Some(v) = parse_status(&r) {
            return Some(v);
        }
    }
}

pub fn poll_dexp(ctx: &mut PollContext) {
    for (vid, pid) in ctx.products(VID) {
        if pid != PID_FLARE {
            continue;
        }
        for c in ctx.find(vid, pid, |c: &HidColl| {
            c.page() == 0xFF0F && c.usage() == 0x0001 && c.in_len() == 32 && c.out_len() == 16
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let Some((level, linked)) = query_status(d.as_mut()) else { continue };
            let mut s = DeviceStatus::default();
            s.key = format!("dexp:{}", hex4(pid));
            s.name = "DEXP GS Flare".into();
            s.kind = DeviceKind::Mouse;
            s.via = "2.4 GHz receiver".into();
            s.connected = linked;
            if linked && (level & 0x7F) <= 100 {
                s.percent = (level & 0x7F) as i32;
                s.charging = (level & 0x80) != 0;
            }
            ctx.add(s, vid, pid);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn coll() -> HidColl {
        HidColl {
            vid: VID, pid: PID_FLARE, iface: 1, path: "dexp-gs-flare".into(),
            caps: HidCaps { usage_page: 0xFF0F, usage: 0x0001,
                input_report_byte_length: 32, output_report_byte_length: 16, ..Default::default() },
            ..Default::default()
        }
    }

    /// A 32-byte status reply with the fields at the documented offsets.
    fn status_reply(level: u8, linked: bool) -> Vec<u8> {
        let mut r = vec![0u8; 32];
        r[0] = 0x0E;
        r[1] = 0x20;
        r[8] = level;
        if linked {
            r[9] |= 0x80;
        }
        r
    }

    #[test]
    fn parse_status_replies() {
        assert_eq!(parse_status(&status_reply(0x15, true)).unwrap(), (0x15, true));
        assert_eq!(parse_status(&status_reply(0xB4, false)).unwrap(), (0xB4, false),
                   "bit 7 of the level is charging, not linked");
        assert!(parse_status(&[0x0E, 0x21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none(), "wrong command");
        assert!(parse_status(&[0x0E, 0x20, 0, 0, 0, 0, 0, 0]).is_none(), "short buffer");
    }

    #[test]
    fn happy_path_linked() {
        let mut io = MockFactory::new().with_reads(vec![status_reply(0x55, true)]); // 85%, not charging
        let mut ctx = test_ctx(coll(), &mut io);
        poll_dexp(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "dexp:0027");
        assert_eq!(s.name, "DEXP GS Flare");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.percent, 85);
        assert!(!s.charging);
        assert!(s.connected);
        assert!(ctx.is_claimed(VID, PID_FLARE));
        assert_eq!(&io.writes()[0][0..2], &[0x0E, 0x20]);
    }

    #[test]
    fn charging_flag_from_level_bit7() {
        let mut io = MockFactory::new().with_reads(vec![status_reply(0xB4, true)]); // 52%, charging
        let mut ctx = test_ctx(coll(), &mut io);
        poll_dexp(&mut ctx);
        assert_eq!(ctx.out[0].percent, 52);
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn not_linked_lists_without_level() {
        let mut io = MockFactory::new().with_reads(vec![status_reply(0x00, false)]);
        let mut ctx = test_ctx(coll(), &mut io);
        poll_dexp(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, -1, "no level while the mouse is off the link");
        assert!(ctx.is_claimed(VID, PID_FLARE));
    }

    #[test]
    fn silent_receiver_lists_nothing() {
        let mut io = MockFactory::new(); // read returns -1: no status report
        let mut ctx = test_ctx(coll(), &mut io);
        poll_dexp(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID_FLARE));
    }

    #[test]
    fn other_32c2_products_are_left_alone() {
        let mut c = coll();
        c.pid = 0x0028;
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(c, &mut io);
        poll_dexp(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, 0x0028));
    }
}