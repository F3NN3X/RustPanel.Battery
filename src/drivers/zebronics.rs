//! Zebronics / other Compx-based wireless mice on the 2.4 GHz receiver 3554:FC0A.
//!
//! The receiver exposes a mouse interface with a vendor collection FF02:0002 carrying a 7-byte
//! feature report, id 06. A GET_FEATURE request is read-only and returns e.g.:
//!     06 00 02 00 DB 64 14 80
//!     06 00 02 00 DC 64 14 80
//! byte 0 = report id, byte 4 = rolling counter (increments per query), byte 5 = battery percent
//! (0x64 = 100). Bytes 1,2,3,6,7 stayed constant across captures, including with the battery
//! removed (the receiver answers from cached state). The mouse is battery-only, so no charging
//! flag.
//!
//! Source: local USB capture on a Zebronics wireless mouse with receiver 3554:FC0A. The same VID
//! is shared by other Compx/Redragon receivers, but this PID and report shape are specific to it.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, PollContext};

const VID: u16 = 0x3554;
const PID: u16 = 0xFC0A;
const REPORT: u8 = 0x06;

fn is_vendor_collection(c: &crate::hid::HidColl) -> bool {
    c.page() == 0xFF02 && c.usage() == 0x0002 && c.feat_len() >= 8
}

fn looks_like_reply(r: &[u8]) -> bool {
    r.len() >= 8 && r[0] == REPORT && r[1] == 0x00 && r[2] == 0x02
}

pub fn poll_zebronics(ctx: &mut PollContext) {
    for (vid, pid) in ctx.products(VID) {
        if pid != PID {
            continue;
        }
        for c in ctx.find(vid, pid, is_vendor_collection) {
            let Some(mut d) = ctx.open_feature_only(&c) else { continue };
            let mut r = Vec::new();
            if !d.get_feature(REPORT, &mut r) || !looks_like_reply(&r) {
                continue;
            }
            let pct = r[5] as i32;
            if pct < 0 || pct > 100 {
                continue;
            }
            let mut s = DeviceStatus::default();
            s.key = ctx.stable_key(format!("zebronics:{}:{}", hex4(vid), hex4(pid)));
            s.name = "Zebronics wireless mouse".into();
            s.via = "2.4 GHz receiver".into();
            s.kind = DeviceKind::Mouse;
            s.percent = pct;
            s.grace_sec = 1800;
            ctx.add(s, vid, pid);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection() -> HidColl {
        HidColl {
            path: "zebronics-fc0a".into(),
            vid: VID,
            pid: PID,
            caps: HidCaps {
                usage_page: 0xFF02,
                usage: 0x0002,
                feature_report_byte_length: 8,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A GET_FEATURE reply: 06 00 02 00 <counter> <percent> 14 80 (byte 3 is constant,
    /// byte 4 the rolling counter, byte 5 the battery percent).
    fn reply(counter: u8, pct: u8) -> Vec<u8> {
        vec![REPORT, 0x00, 0x02, 0x00, counter, pct, 0x14, 0x80]
    }

    #[test]
    fn feature_reply_is_listed() {
        let mut io = MockFactory::new().with_feature_reads(vec![reply(0xDB, 0x64)]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_zebronics(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "zebronics:3554:FC0A");
        assert_eq!(s.name, "Zebronics wireless mouse");
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.percent, 100); // 0x64
        assert!(!s.charging); // battery-only: no charging flag
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID));
    }

    #[test]
    fn rolling_counter_is_ignored() {
        // Byte 4 increments per query; only byte 5 matters.
        let mut io = MockFactory::new().with_feature_reads(vec![reply(0xDC, 50)]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_zebronics(&mut ctx);
        assert_eq!(ctx.out[0].percent, 50);
    }

    #[test]
    fn impossible_percent_is_skipped() {
        let mut io = MockFactory::new().with_feature_reads(vec![reply(0xDB, 101)]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_zebronics(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID));
    }

    #[test]
    fn other_report_shapes_are_skipped() {
        // Wrong report id / usage bytes: not a Zebronics answer.
        let mut io = MockFactory::new().with_feature_reads(vec![vec![0x05, 0x00, 0x02, 0x00, 0x64, 0x64, 0x14, 0x80]]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_zebronics(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn short_feature_report_is_not_opened() {
        let mut coll = collection();
        coll.caps.feature_report_byte_length = 7; // must be >= 8
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_zebronics(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }

    #[test]
    fn failed_open_is_skipped() {
        let mut io = MockFactory::new().with_open_ok(false);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_zebronics(&mut ctx);
        assert!(ctx.out.is_empty());
    }
}
