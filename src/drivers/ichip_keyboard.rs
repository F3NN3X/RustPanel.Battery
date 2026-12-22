//! I-CHIP wireless keyboards on the 056D:C077 receiver (protocol confirmed on a Yunzii B87 and
//! matched to the MageGee Light87 receiver). The 056D:C077 I-CHIP dongle caches the keyboard's
//! last reported battery level.
//! Vendor collection: interface 1, usage page FF00, usage 0001, 64-byte in/out reports, no
//! feature reports. Read-only query, report id 0A, command 05:
//!   request: [0A][05][00 ...] (64 bytes)
//!   reply:   [0A][05] ... [14] percent (1..100) [15] voltage in 10 mV units [00 ...]
//! A reply that does not echo the report id and command, or carries an out-of-range percent, is
//! ignored until the 500 ms deadline.
//! Protocol: github.com/jordan-lee-code/yunzii-applet (battery_reader.py).

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x056D;
const PID: u16 = 0xC077;
const REPORT_ID: u8 = 0x0A;
const BATTERY_COMMAND: u8 = 0x05;
const REPORT_LEN: usize = 64;
const BATTERY_OFFSET: usize = 14;
const VOLTAGE_OFFSET: usize = 15;
const REPLY_TIMEOUT_MS: u64 = 500;

/// The keyboard's own product string, or the generic name when it has none (or says "receiver",
/// which is the dongle rather than the keyboard).
fn display_name(c: &crate::hid::HidColl) -> String {
    let name = hid_product(c);
    if name.is_empty() || name.to_lowercase().contains("receiver") {
        "I-CHIP wireless keyboard".into()
    } else {
        name
    }
}

fn read_battery(d: &mut dyn HidIo, percent: &mut i32, millivolts: &mut i32) -> bool {
    d.flush();
    let mut request = vec![0u8; REPORT_LEN];
    request[0] = REPORT_ID;
    request[1] = BATTERY_COMMAND;
    if !d.write(&request, 500) { return false; }
    let deadline = now_ms() + REPLY_TIMEOUT_MS;
    let mut reply = Vec::new();
    while (deadline as i64 - now_ms() as i64) > 0 {
        let remaining = (deadline as i64 - now_ms() as i64) as i32;
        if d.read(&mut reply, remaining as u32) < 0 { return false; }
        if reply.len() <= VOLTAGE_OFFSET || reply[0] != REPORT_ID || reply[1] != BATTERY_COMMAND {
            continue;
        }
        if reply[BATTERY_OFFSET] < 1 || reply[BATTERY_OFFSET] > 100 { continue; }
        *percent = reply[BATTERY_OFFSET] as i32;
        *millivolts = reply[VOLTAGE_OFFSET] as i32 * 100;
        return true;
    }
    false
}

pub fn poll_ichip_keyboard(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) { return; }
    for c in ctx.find(VID, PID, |c| {
        c.iface == 1 && c.page() == 0xFF00 && c.usage() == 0x0001
            && c.in_len() as usize == REPORT_LEN && c.out_len() as usize == REPORT_LEN
            && c.feat_len() == 0
    }) {
        let mut percent = -1;
        let mut millivolts = 0;
        let Some(mut d) = ctx.open(&c) else { continue };
        if !read_battery(d.as_mut(), &mut percent, &mut millivolts) { continue; }

        let mut s = DeviceStatus::default();
        s.key = "ichip:056D:C077".into();
        s.name = display_name(&c);
        s.kind = DeviceKind::Keyboard;
        s.via = "2.4 GHz receiver".into();
        s.percent = percent;
        s.millivolts = millivolts;
        ctx.add(s, VID, PID);
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::test_seam::with_product;
    use crate::hid::{HidCaps, HidColl};

    fn collection() -> HidColl {
        HidColl {
            path: "ichip".into(),
            vid: VID,
            pid: PID,
            iface: 1,
            caps: HidCaps {
                usage_page: 0xFF00,
                usage: 0x0001,
                input_report_byte_length: REPORT_LEN as u16,
                output_report_byte_length: REPORT_LEN as u16,
                feature_report_byte_length: 0,
            },
            ..Default::default()
        }
    }

    /// A 64-byte reply with the percent at [14] and the voltage in 10 mV units at [15].
    fn reply(percent: u8, volt10: u8) -> Vec<u8> {
        let mut r = vec![0u8; REPORT_LEN];
        r[0] = REPORT_ID;
        r[1] = BATTERY_COMMAND;
        r[BATTERY_OFFSET] = percent;
        r[VOLTAGE_OFFSET] = volt10;
        r
    }

    #[test]
    fn reads_level_and_voltage() {
        let mut io = MockFactory::new().with_reads(vec![reply(85, 41)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(), &mut io);
        with_product("Yunzii B87", || poll_ichip_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "ichip:056D:C077");
        assert_eq!(s.name, "Yunzii B87");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 85);
        assert_eq!(s.millivolts, 4100);
        assert!(ctx.is_claimed(VID, PID));
        let w = &probe.writes()[0];
        assert_eq!(w.len(), REPORT_LEN);
        assert_eq!(w[0], REPORT_ID);
        assert_eq!(w[1], BATTERY_COMMAND);
        assert!(w[2..].iter().all(|&b| b == 0));
    }

    #[test]
    fn generic_name_without_a_product_string() {
        let mut io = MockFactory::new().with_reads(vec![reply(50, 40)]);
        let mut ctx = test_ctx(collection(), &mut io);
        with_product("", || poll_ichip_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].name, "I-CHIP wireless keyboard");
    }

    #[test]
    fn dongle_product_string_gets_the_generic_name() {
        let mut io = MockFactory::new().with_reads(vec![reply(50, 40)]);
        let mut ctx = test_ctx(collection(), &mut io);
        with_product("2.4G Receiver", || poll_ichip_keyboard(&mut ctx));
        assert_eq!(ctx.out[0].name, "I-CHIP wireless keyboard");
    }

    #[test]
    fn out_of_range_percent_is_retried_then_skipped() {
        // Percent 0 and 101 fail the range gate; the third reply (88) is accepted.
        let mut io = MockFactory::new().with_reads(vec![
            reply(0, 40),
            reply(101, 40),
            reply(88, 42),
        ]);
        let mut ctx = test_ctx(collection(), &mut io);
        with_product("MageGee Light87", || poll_ichip_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 88);
        assert_eq!(ctx.out[0].millivolts, 4200);
    }

    #[test]
    fn wrong_report_or_command_is_ignored() {
        let mut io = MockFactory::new().with_reads(vec![{
            let mut r = reply(85, 41);
            r[1] = 0x06;  // wrong command: never accepted
            r
        }]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_ichip_keyboard(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID));
    }

    #[test]
    fn short_reply_is_ignored() {
        let mut io = MockFactory::new().with_reads(vec![vec![REPORT_ID, BATTERY_COMMAND, 0x00]]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_ichip_keyboard(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        let mut coll = collection();
        coll.caps.feature_report_byte_length = 64;  // featLen must be 0
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_ichip_keyboard(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}