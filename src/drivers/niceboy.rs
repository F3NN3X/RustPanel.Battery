//! Niceboy MW400 wireless mouse on its 2.4 GHz "Wireless Receiver" (248A:FA02).
//! Protocol from the Niceboy MW400 configuration app (Niceboy MW400.exe, WillGetBatteryThread
//! and the RefreshBatteryStatus slot), its "Threadread bat" debug output, and replies read from
//! an MW400:
//!  * Collection: interface 0, the vendor collection with report 05 (usage 0001:0000, 33 bytes
//!    in and out).
//!  * Request (interrupt OUT): [05][24][FA][48][00 ...]. The app sends it about every 27 s.
//!  * Reply (input report 05): [05][xx][FA][48][lo][hi][charging][...]; the app only accepts
//!    [3] = 48. raw = lo | hi << 8, millivolts = raw * 990 / 240. lo, hi and charging all 0:
//!    mouse not linked.
//!  * Percent: the app's own table in 10% steps (>= 4200 mV 100%, 4100 90%, 4000 80%,
//!    3900 70%, 3800 60%, 3700 50%, 3500 40%, 3400 30%, 3200 20%, else 10%).
//!    Example: 05 49 FA 48 EA 03 00 = raw 1002 = 4133 mV = 90%, not charging.
//! The 248A vendor id is shared by other Telink receivers (Machenike, Delux, Darmoshark, Ajazz),
//! so only this exact product id is matched.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x248A;
const PID: u16 = 0xFA02;
const REPORT: u8 = 0x05;
const REPLY_TIMEOUT_MS: u64 = 500;

fn is_vendor_collection(c: &crate::hid::HidColl) -> bool {
    c.iface == 0 && c.page() == 0x0001 && c.usage() == 0x0000 && c.in_len() == 33 && c.out_len() == 33
}

/// The app's own mV -> percent table in 10% steps.
fn percent_from_millivolts(mv: i32) -> i32 {
    const MV: [i32; 9] = [4200, 4100, 4000, 3900, 3800, 3700, 3500, 3400, 3200];
    const PCT: [i32; 9] = [100, 90, 80, 70, 60, 50, 40, 30, 20];
    for i in 0..MV.len() {
        if mv >= MV[i] {
            return PCT[i];
        }
    }
    10
}

fn is_battery_reply(r: &[u8]) -> bool {
    r.len() >= 7 && r[0] == REPORT && r[2] == 0xFA && r[3] == 0x48
}

pub fn poll_niceboy(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    for c in ctx.find(VID, PID, is_vendor_collection) {
        let Some(mut d) = ctx.open(&c) else { continue };
        d.flush();
        let mut r = Vec::new();
        if !d.write(&[REPORT, 0x24, 0xFA, 0x48], 500) {
            continue;
        }
        // Wait for the battery reply until one absolute deadline, skipping any other report-05
        // traffic.
        let end = now_ms() + REPLY_TIMEOUT_MS;
        let mut ok = false;
        while (end as i64 - now_ms() as i64) > 0 {
            let left = (end as i64 - now_ms() as i64) as u32;
            if d.read(&mut r, left) < 0 {
                break;
            }
            if is_battery_reply(&r) {
                ok = true;
                break;
            }
        }
        if !ok {
            continue;
        }
        let mut s = DeviceStatus::default();
        s.key = format!("niceboy:{}", hex4(PID));
        s.name = "Niceboy MW400".into();
        s.kind = DeviceKind::Mouse;
        s.via = "2.4 GHz receiver".into();
        s.grace_sec = 1800;
        if (r[4] | r[5] | r[6]) == 0 {
            // receiver answered, mouse asleep or off: keep the last level
            s.asleep = true;
        } else {
            s.millivolts = ((r[4] as i32) | ((r[5] as i32) << 8)) * 990 / 240;
            s.percent = percent_from_millivolts(s.millivolts);
            s.charging = r[6] != 0;
        }
        ctx.add(s, VID, PID);
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection() -> HidColl {
        HidColl {
            path: "niceboy-rx".into(),
            vid: VID,
            pid: PID,
            caps: HidCaps {
                usage_page: 0x0001,
                usage: 0x0000,
                input_report_byte_length: 33,
                output_report_byte_length: 33,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A battery reply: [05][xx][FA][48][lo][hi][charging][...].
    fn reply(raw: u16, charging: u8) -> Vec<u8> {
        vec![REPORT, 0x49, 0xFA, 0x48, (raw & 0xFF) as u8, (raw >> 8) as u8, charging, 0x00]
    }

    #[test]
    fn percent_table_matches_the_app() {
        assert_eq!(percent_from_millivolts(4200), 100);
        assert_eq!(percent_from_millivolts(4133), 90);  // the documented example
        assert_eq!(percent_from_millivolts(3750), 50);
        assert_eq!(percent_from_millivolts(3200), 20);
        assert_eq!(percent_from_millivolts(3199), 10);
        assert_eq!(percent_from_millivolts(0), 10);
    }

    #[test]
    fn reads_level_voltage_and_charging() {
        // 05 49 FA 48 EA 03 00 = raw 1002 = 4133 mV = 90%, not charging (the app's example).
        let mut io = MockFactory::new().with_reads(vec![reply(1002, 0)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(), &mut io);
        poll_niceboy(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "niceboy:FA02");
        assert_eq!(s.name, "Niceboy MW400");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.millivolts, 4133);
        assert_eq!(s.percent, 90);
        assert!(!s.charging && !s.asleep);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID));
        let w = &probe.writes()[0];
        assert_eq!(w, &[REPORT, 0x24, 0xFA, 0x48]);
    }

    #[test]
    fn charging_flag_is_read_from_byte_6() {
        let mut io = MockFactory::new().with_reads(vec![reply(4300, 1)]);  // 100%, charging
        let mut ctx = test_ctx(collection(), &mut io);
        poll_niceboy(&mut ctx);
        assert_eq!(ctx.out[0].percent, 100);
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn unlinked_mouse_is_listed_asleep() {
        // lo, hi and charging all zero: receiver answered, mouse asleep or off.
        let mut io = MockFactory::new().with_reads(vec![reply(0, 0)]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_niceboy(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert_eq!(ctx.out[0].percent, -1);
        assert!(ctx.out[0].connected);
    }

    #[test]
    fn other_report_05_traffic_is_skipped() {
        // A non-battery report 05 frame arrives first; the loop keeps waiting.
        let mut io = MockFactory::new().with_reads(vec![
            vec![REPORT, 0x01, 0x00, 0x00, 0x00],  // not a battery reply
            reply(960, 0),                         // raw 960 = 3960 mV = 70%
        ]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_niceboy(&mut ctx);
        assert_eq!(ctx.out[0].percent, 70);
    }

    #[test]
    fn silent_receiver_is_not_listed() {
        let mut io = MockFactory::new();  // no reply at all
        let mut ctx = test_ctx(collection(), &mut io);
        poll_niceboy(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID));
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        let mut coll = collection();
        coll.caps.input_report_byte_length = 64;  // in/out must be 33
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_niceboy(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
