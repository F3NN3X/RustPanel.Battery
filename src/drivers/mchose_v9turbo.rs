//! MCHOSE V9 Turbo family headsets on their 2.4 GHz dongle (VID 3837): V9 Turbo+ (0x600A,
//! tested), V9 Turbo Headset (0x6009) and V9 Turbo (0x600D), all untested except the Turbo+.
//!
//! These are the "bare" profile from M HUB: report id 0x55 with the command frame starting at
//! byte 1, without the MC header (0xAA start, version, length, checksum) that the V9 Pro 2
//! (3837:6011) and the R9 (3837:6013) use, so they cannot share the M HUB headset driver. The
//! framing is the one the first-generation 291D:385D dongles use (see mchose_v9pro.rs), on a
//! different vendor id and collection:
//!   request: [55][65][01][00 x61]  (read-only battery query, 64 bytes with the report id)
//!   reply:   [55][65][level][state] with state 2 = discharging, 3 = charging, 4 = full,
//!            26 (0x1A) = headset off or asleep. The headset also pushes the same frame shape
//!            (report id 0x55, byte 1 = 0x65) as an unsolicited battery notification.
//! Protocol from MCHOSE's own M HUB web driver (cdn.mchose.com.cn customPage bundle,
//! audio.v9Turbo.readBattery, parseBatteryResponse), which registers this profile for the family
//! keys NAME$$$VID$$$PID-decimal: V9 TURBO+ = 3837:600A, V9 TURBO HEADSET = 3837:6009,
//! V9 TURBO = 3837:600D. Reported on a real V9 Turbo+ dongle: the headset answers on both the
//! FF90:0001 and the FF82:0001 collection (64-byte input and output reports), charging shown
//! as state 3. The dock is a separate product (3837:6008, "V9 Turbo" in the product string)
//! and is not matched here.
//! True for the vendor collections that answer the battery query: FF90:0001 and FF82:0001, both
//! with 64-byte input and output reports. The interface's FF21:0001 (2-byte reports) and the
//! 64-byte feature-only FF22:0001 collection do not carry it.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::drivers::mchose_v9pro::BlkReply;  // same frame shape, shared reply enum
use crate::hid::{hid_product, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x3837;
const PID_V9_TURBO_PLUS: u16 = 0x600A;
const PID_V9_TURBO_HEADSET: u16 = 0x6009;
const PID_V9_TURBO: u16 = 0x600D;
const REPORT_ID: u8 = 0x55;
const READ_BATTERY: u8 = 0x65;
const STATE_DISCHARGE: u8 = 2;
const STATE_CHARGING: u8 = 3;
const STATE_FULL: u8 = 4;
const STATE_SLEEP: u8 = 26;

fn is_battery_collection(c: &crate::hid::HidColl) -> bool {
    (c.page() == 0xFF90 || c.page() == 0xFF82)
        && c.usage() == 0x0001
        && c.out_len() >= 64
        && c.in_len() >= 64
}

/// One input report (r[0] = report ID) carrying the battery frame, either the reply or a pushed
/// one. Unlike the V9 PRO parse, any state other than "sleep" counts as a level.
fn parse_battery(r: &[u8], percent: &mut i32, charging: &mut bool, full: &mut bool) -> BlkReply {
    if r.len() < 4 || r[0] != REPORT_ID || r[1] != READ_BATTERY {
        return BlkReply::None;
    }
    let state = r[3];
    if state == STATE_SLEEP {
        return BlkReply::Off;
    }
    *percent = r[2] as i32;
    *charging = state == STATE_CHARGING;
    *full = state == STATE_FULL;
    if *percent <= 100 {
        BlkReply::Level
    } else {
        BlkReply::None
    }
}

/// Single attempt: write the query, then hand every report that arrives within the 1000 ms
/// deadline to parse_battery.
fn query_battery(d: &mut dyn HidIo, percent: &mut i32, charging: &mut bool, full: &mut bool) -> BlkReply {
    d.flush();
    if !d.write(&[REPORT_ID, READ_BATTERY, 0x01], 500) {
        return BlkReply::None;
    }
    let end = now_ms() + 1000;
    let mut r = Vec::new();
    while (end as i64 - now_ms() as i64) > 0 {
        let left = (end as i64 - now_ms() as i64) as u32;
        if d.read(&mut r, left) < 0 {
            break;
        }
        let got = parse_battery(&r, percent, charging, full);
        if got != BlkReply::None {
            return got;
        }
    }
    BlkReply::None
}

pub fn poll_mchose_v9turbo(ctx: &mut PollContext) {
    for pid in [PID_V9_TURBO_PLUS, PID_V9_TURBO_HEADSET, PID_V9_TURBO] {
        if ctx.is_claimed(VID, pid) {
            continue;
        }
        for c in ctx.find(VID, pid, is_battery_collection) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let mut percent = -1;
            let mut chg = false;
            let mut full = false;
            let got = query_battery(d.as_mut(), &mut percent, &mut chg, &mut full);
            if got == BlkReply::None {
                continue;  // this collection does not carry the query: try the next one
            }

            let mut s = DeviceStatus::default();
            s.key = format!("mchose:{}", crate::hid::hex4(pid));
            s.name = hid_product(&c);
            if s.name.is_empty() {
                s.name = if pid == PID_V9_TURBO_PLUS {
                    "MCHOSE V9 Turbo+".into()
                } else {
                    "MCHOSE V9 Turbo".into()
                };
            }
            s.kind = DeviceKind::Headset;
            s.via = "2.4 GHz receiver".into();
            if got == BlkReply::Off {
                // the dongle answered, the headset is off or asleep: keep the last value
                s.asleep = true;
            } else {
                s.percent = percent;
                s.charging = chg;
                s.full = if full { 1 } else { 0 };
            }
            s.grace_sec = 1800;
            ctx.add(s, VID, pid);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection(pid: u16, page: u16) -> HidColl {
        HidColl {
            path: format!("v9turbo-{pid:04X}"),
            vid: VID,
            pid,
            caps: HidCaps {
                usage_page: page,
                usage: 0x0001,
                input_report_byte_length: 65,
                output_report_byte_length: 65,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A battery reply: [55][65][level][state].
    fn reply(level: u8, state: u8) -> Vec<u8> {
        vec![REPORT_ID, READ_BATTERY, level, state]
    }

    #[test]
    fn parse_treats_any_active_state_as_a_level() {
        let mut p = 0;
        let mut chg = false;
        let mut fu = false;
        // Unlike the V9 PRO parse, unknown states (here 7) still count as a level.
        assert_eq!(parse_battery(&reply(40, 7), &mut p, &mut chg, &mut fu), BlkReply::Level);
        assert_eq!(p, 40);
        assert!(!chg && !fu);
        assert_eq!(parse_battery(&reply(60, STATE_CHARGING), &mut p, &mut chg, &mut fu), BlkReply::Level);
        assert!(chg);
        assert_eq!(parse_battery(&reply(100, STATE_FULL), &mut p, &mut chg, &mut fu), BlkReply::Level);
        assert!(fu);
        assert_eq!(parse_battery(&reply(50, STATE_SLEEP), &mut p, &mut chg, &mut fu), BlkReply::Off);
        assert_eq!(parse_battery(&reply(101, STATE_DISCHARGE), &mut p, &mut chg, &mut fu), BlkReply::None);
        assert_eq!(parse_battery(&[REPORT_ID, 0x66, 50, 2], &mut p, &mut chg, &mut fu), BlkReply::None);
        // No short 55 0A case on this profile: the frame must be the full battery one.
        assert_eq!(parse_battery(&[REPORT_ID, HEADSET_OFF_SHORT], &mut p, &mut chg, &mut fu), BlkReply::None);
    }

    const HEADSET_OFF_SHORT: u8 = 0x0A;

    #[test]
    fn turbo_plus_answers_on_ff90() {
        let mut io = MockFactory::new().with_reads(vec![reply(75, STATE_CHARGING)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(PID_V9_TURBO_PLUS, 0xFF90), &mut io);
        poll_mchose_v9turbo(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "mchose:600A");
        assert_eq!(s.name, "MCHOSE V9 Turbo+");  // empty product string: fallback name
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 75);
        assert!(s.charging && !s.asleep);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID_V9_TURBO_PLUS));
        let w = &probe.writes()[0];
        assert_eq!(w, &[REPORT_ID, READ_BATTERY, 0x01]);
        assert_eq!(probe.writes().len(), 1);  // single attempt
    }

    #[test]
    fn ff82_collection_also_answers() {
        let mut io = MockFactory::new().with_reads(vec![reply(50, STATE_DISCHARGE)]);
        let mut ctx = test_ctx(collection(PID_V9_TURBO, 0xFF82), &mut io);
        poll_mchose_v9turbo(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "mchose:600D");
        assert_eq!(ctx.out[0].name, "MCHOSE V9 Turbo");
        assert_eq!(ctx.out[0].percent, 50);
    }

    #[test]
    fn sleep_state_keeps_the_entry_as_asleep() {
        let mut io = MockFactory::new().with_reads(vec![reply(0, STATE_SLEEP)]);
        let mut ctx = test_ctx(collection(PID_V9_TURBO_HEADSET, 0xFF90), &mut io);
        poll_mchose_v9turbo(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "mchose:6009");
        assert!(ctx.out[0].asleep);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn silent_dongle_is_not_listed() {
        // Nothing arrives: the collection does not carry the query, so nothing is reported.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(PID_V9_TURBO_PLUS, 0xFF90), &mut io);
        poll_mchose_v9turbo(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID_V9_TURBO_PLUS));
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        // FF21:0001 with 2-byte reports does not carry the query.
        let mut coll = collection(PID_V9_TURBO_PLUS, 0xFF21);
        coll.caps.input_report_byte_length = 2;
        coll.caps.output_report_byte_length = 2;
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_mchose_v9turbo(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }

    #[test]
    fn first_answering_collection_wins() {
        // Two collections for one pid: the first that answers is used, the second is not opened.
        let mut io = MockFactory::new().with_reads(vec![reply(62, STATE_DISCHARGE)]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls.push(collection(PID_V9_TURBO_PLUS, 0xFF82));
        ctx.colls.push(collection(PID_V9_TURBO_PLUS, 0xFF90));
        poll_mchose_v9turbo(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 62);
        assert_eq!(io.opens(), 1);
    }
}
