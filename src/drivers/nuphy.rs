//! NuPhy WH80 over USB (19F5:A011), hardware-tested.
//! Source: https://drive.nuphy.io/static/js/main.b3fb29e0.js, NuPhyIO SDK
//! getBatteryState(0): GetFunc (05), offset 0020, one byte. Only this GET is sent.
//! Unnumbered 64-byte reports on usage 0001:0000, interface 1:
//!   55 05 00 21 01 20 00 00 ... -> AA 05 00 checksum 01 20 00 00 value ...
//! Checksum is the low byte of the sum of bytes 4..63. Value: bit 7 charging,
//! bits 0..6 percentage (WH80 reports in 10% steps). Bluetooth/receiver untested.
//! Port of src/drivers/nuphy.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidColl, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x19F5;
const PID: u16 = 0xA011;

/// The NuPhyIO getBatteryState query: unnumbered report, GetFunc 05, offset 0020, one byte.
pub fn battery_query() -> Vec<u8> {
    vec![0, 0x55, 0x05, 0, 0x21, 1, 0x20, 0, 0]
}

/// Decodes one battery reply (as delivered, leading 0 report id stripped).
pub fn parse_battery_reply(r: &[u8]) -> Option<(i32, bool)> {
    if r.len() != 64 || r[0] != 0xAA || r[1] != 0x05 || r[2] != 0 || r[4] != 1 ||
        r[5] != 0x20 || r[6] != 0 || r[7] != 0 {
        return None;
    }
    let sum: u16 = r[4..].iter().map(|&b| b as u16).sum();
    if (sum & 0xFF) as u8 != r[3] || (r[8] & 0x7F) > 100 {
        return None;
    }
    Some(((r[8] & 0x7F) as i32, (r[8] & 0x80) != 0))
}

pub fn poll_nuphy(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    for c in ctx.find(VID, PID, |c: &HidColl| {
        c.iface == 1 && c.page() == 1 && c.usage() == 0 && c.in_len() == 65 && c.out_len() == 65
    }) {
        let Some(mut d) = ctx.open(&c) else { continue };
        d.flush();
        if !d.write(&battery_query(), 400) {
            continue;
        }
        let end = now_ms() + 400;
        loop {
            let left = (end as i64 - now_ms() as i64) as i32;
            if left <= 0 {
                break;
            }
            let mut r = Vec::new();
            if d.read(&mut r, left as u32) < 0 {
                break;
            }
            let Some((percent, charging)) = parse_battery_reply(&r) else { continue };
            let mut s = DeviceStatus::default();
            s.key = "nuphy:WH80".into();
            s.name = "NuPhy WH80".into();
            s.kind = DeviceKind::Keyboard;
            s.via = "USB cable".into();
            s.percent = percent;
            s.charging = charging;
            ctx.add(s, VID, PID);
            return;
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
            vid: VID, pid: PID, iface: 1, path: "nuphy-wh80".into(),
            caps: HidCaps { usage_page: 1, usage: 0,
                input_report_byte_length: 65, output_report_byte_length: 65, ..Default::default() },
            ..Default::default()
        }
    }

    /// A 64-byte battery reply (leading 0 report id stripped) with the value byte set.
    fn reply(value: u8) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0xAA;
        r[1] = 0x05;
        r[2] = 0;
        r[4] = 1;
        r[5] = 0x20;
        r[6] = 0;
        r[7] = 0;
        r[8] = value;
        let sum: u16 = r[4..].iter().map(|&b| b as u16).sum();
        r[3] = (sum & 0xFF) as u8;
        r
    }

    #[test]
    fn query_and_reply_parsing() {
        assert_eq!(&battery_query()[..6], &[0, 0x55, 0x05, 0, 0x21, 1], "GetFunc 05 at offset 0020");
        assert_eq!(parse_battery_reply(&reply(0x2C)).unwrap(), (44, false), "WH80 reports in 10% steps");
        assert_eq!(parse_battery_reply(&reply(0xAC)).unwrap(), (44, true), "bit 7 charging");
        assert!(parse_battery_reply(&reply(0xFF)).is_none(), "percent above 100");
        let mut bad = reply(0x2C);
        bad[3] ^= 0xFF; // break the checksum
        assert!(parse_battery_reply(&bad).is_none());
        assert!(parse_battery_reply(&reply(0x2C)[..8]).is_none(), "short buffer");
    }

    #[test]
    fn happy_path() {
        let mut io = MockFactory::new().with_reads(vec![reply(0x5C)]); // 92%
        let mut ctx = test_ctx(coll(), &mut io);
        poll_nuphy(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "nuphy:WH80");
        assert_eq!(s.name, "NuPhy WH80");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.via, "USB cable");
        assert_eq!(s.percent, 92);
        assert!(!s.charging);
        assert!(ctx.is_claimed(VID, PID));
        assert_eq!(&io.writes()[0][..5], &[0, 0x55, 0x05, 0, 0x21]);
    }

    #[test]
    fn charging_over_usb() {
        let mut io = MockFactory::new().with_reads(vec![reply(0xDC)]); // 92%, charging
        let mut ctx = test_ctx(coll(), &mut io);
        poll_nuphy(&mut ctx);
        assert_eq!(ctx.out[0].percent, 92);
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn silent_keyboard_lists_nothing() {
        let mut io = MockFactory::new(); // no replies
        let mut ctx = test_ctx(coll(), &mut io);
        poll_nuphy(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID));
    }

    #[test]
    fn wrong_collection_is_left_alone() {
        let mut c = coll();
        c.caps.usage_page = 0xFF1C; // driver wants 0001:0000
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(c, &mut io);
        poll_nuphy(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID));
    }
}