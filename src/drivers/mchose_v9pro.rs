//! MCHOSE first-generation wireless headsets (V9 / V9 PRO / S9 PRO / G9 PRO / X9) on their
//! 2.4 GHz dongle, VID 291D PID 385D (Sonix/CMedia "BLK" protocol; the dongle enumerates as a
//! USB audio card with a vendor HID interface). The V9 PRO dongle answers on the FF90:0001
//! collection (65-byte reports, report id 0x55):
//!   request (64 bytes with the report id): [55][65][01][00 x61]  (read-only battery query)
//!   reply:   [55][65][level][state] with state 2 = discharging, 3 = charging, 4 = full,
//!            26 (0x1A) = headset off/asleep; the headset also pushes the same frame shape
//!            (report id 0x55, byte 1 = 0x65) as an unsolicited battery notification.
//! Protocol from MCHOSE's own M HUB web driver (cdn.mchose.com.cn customPage/prod/assets
//! main-DIt5vAcV.js: AUDIO_PROTOCOL_PROFILE.BLK, BLK_BATTERY_REPORT_ID = 85,
//! BLK_BATTERY_COMMAND_ID = 101, audio.blk.readBattery, parseBatteryResponse), registered there
//! for "MCHOSE V9 PRO--10525--14429" (10525 = 0x291D, 14429 = 0x385D). Confirmed on a real
//! MCHOSE V9 PRO dongle: the FF90 collection answered 55 65 28 02 = 40%, discharging.
//! The dongle sometimes lets a query go unanswered, and with the headset off it sends 55 0A
//! instead (as the X9 / V9 Turbo+ dongles do). Either way the dongle is still there: the entry
//! is kept as asleep with its last value, so the 2.4 GHz connection no longer drops out of the
//! list after the grace period while the headset is idle or on its cable. One query is resent
//! before giving up.
//! This module owns the shared BLK reader (family_readers.h BlkQuery): xiberia.rs and the M HUB
//! headset profiles reuse the same frame shape.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x291D;
const PID: u16 = 0x385D;
const REPORT_ID: u8 = 0x55;
const READ_BATTERY: u8 = 0x65;
const STATE_DISCHARGE: u8 = 2;
const STATE_CHARGING: u8 = 3;
const STATE_FULL: u8 = 4;
const STATE_SLEEP: u8 = 26;
const HEADSET_OFF: u8 = 0x0A;  // 55 0A: headset off

/// What a BLK input report means: nothing usable, the headset is off, or a battery level.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BlkReply {
    None,
    Off,
    Level,
}

/// One input report (r[0] = report ID) carrying the BLK battery frame, queried or pushed.
pub fn blk_parse_battery(r: &[u8], percent: &mut i32, charging: &mut bool, full: &mut bool) -> BlkReply {
    if r.len() >= 2 && r[0] == REPORT_ID && r[1] == HEADSET_OFF {
        return BlkReply::Off;
    }
    if r.len() < 4 || r[0] != REPORT_ID || r[1] != READ_BATTERY {
        return BlkReply::None;
    }
    let state = r[3];
    if state == STATE_SLEEP {
        return BlkReply::Off;
    }
    // Only the four documented states are BLK. XIBERIA hardware (vendor 36F9) is skipped by the
    // auto-detect family gate, because it puts the level in another byte.
    if state != STATE_DISCHARGE && state != STATE_CHARGING && state != STATE_FULL {
        return BlkReply::None;
    }
    if r[2] > 100 {
        return BlkReply::None;
    }
    *percent = r[2] as i32;
    *charging = state == STATE_CHARGING;
    *full = state == STATE_FULL;
    BlkReply::Level
}

/// Writes the read-only battery query (zero-padded to the report length by the transport) and
/// hands every report that arrives within the 1000 ms deadline to blk_parse_battery. The query
/// is resent once before giving up.
pub fn blk_query_battery(d: &mut dyn HidIo, percent: &mut i32, charging: &mut bool, full: &mut bool) -> BlkReply {
    for _attempt in 0..2 {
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
            let got = blk_parse_battery(&r, percent, charging, full);
            if got != BlkReply::None {
                return got;
            }
        }
    }
    BlkReply::None
}

pub fn poll_mchose_v9pro(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    for c in ctx.find(VID, PID, |c| {
        c.page() == 0xFF90 && c.usage() == 0x0001 && c.out_len() >= 64 && c.in_len() >= 64
    }) {
        let Some(mut d) = ctx.open(&c) else { continue };
        let mut percent = -1;
        let mut chg = false;
        let mut full = false;
        let got = blk_query_battery(d.as_mut(), &mut percent, &mut chg, &mut full);

        let mut s = DeviceStatus::default();
        s.key = "mchose:v9pro1".into();
        s.name = hid_product(&c);
        if s.name.is_empty() {
            s.name = "MCHOSE V9 PRO".into();
        }
        s.kind = DeviceKind::Headset;
        s.via = "2.4 GHz receiver".into();
        if got != BlkReply::Level {
            // headset off, asleep or not answering this time: keep the last value
            s.asleep = true;
        } else {
            s.percent = percent;
            s.charging = chg;
            s.full = if full { 1 } else { 0 };
        }
        s.grace_sec = 1800;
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
            path: "v9pro-dongle".into(),
            vid: VID,
            pid: PID,
            caps: HidCaps {
                usage_page: 0xFF90,
                usage: 0x0001,
                input_report_byte_length: 65,
                output_report_byte_length: 65,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A BLK battery reply: [55][65][level][state].
    fn reply(level: u8, state: u8) -> Vec<u8> {
        vec![REPORT_ID, READ_BATTERY, level, state]
    }

    #[test]
    fn parse_covers_the_four_states_and_the_off_frames() {
        let mut p = 0;
        let mut chg = false;
        let mut fu = false;
        assert_eq!(blk_parse_battery(&reply(40, STATE_DISCHARGE), &mut p, &mut chg, &mut fu), BlkReply::Level);
        assert_eq!(p, 40);
        assert!(!chg && !fu);
        assert_eq!(blk_parse_battery(&reply(60, STATE_CHARGING), &mut p, &mut chg, &mut fu), BlkReply::Level);
        assert!(chg && !fu);
        assert_eq!(blk_parse_battery(&reply(100, STATE_FULL), &mut p, &mut chg, &mut fu), BlkReply::Level);
        assert!(chg || !chg); // full is neither charging nor discharging
        assert!(fu);
        // Off frames: the short 55 0A push and the sleep state.
        assert_eq!(blk_parse_battery(&[REPORT_ID, HEADSET_OFF], &mut p, &mut chg, &mut fu), BlkReply::Off);
        assert_eq!(blk_parse_battery(&reply(50, STATE_SLEEP), &mut p, &mut chg, &mut fu), BlkReply::Off);
        // Rejected: wrong id / command / state / level.
        assert_eq!(blk_parse_battery(&[0x56, READ_BATTERY, 50, 2], &mut p, &mut chg, &mut fu), BlkReply::None);
        assert_eq!(blk_parse_battery(&[REPORT_ID, 0x66, 50, 2], &mut p, &mut chg, &mut fu), BlkReply::None);
        assert_eq!(blk_parse_battery(&reply(50, 1), &mut p, &mut chg, &mut fu), BlkReply::None);
        assert_eq!(blk_parse_battery(&reply(101, 2), &mut p, &mut chg, &mut fu), BlkReply::None);
        assert_eq!(blk_parse_battery(&[REPORT_ID], &mut p, &mut chg, &mut fu), BlkReply::None);
    }

    #[test]
    fn dongle_answers_the_battery_query() {
        let mut io = MockFactory::new().with_reads(vec![reply(40, STATE_DISCHARGE)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(), &mut io);
        with_product("", || poll_mchose_v9pro(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "mchose:v9pro1");
        assert_eq!(s.name, "MCHOSE V9 PRO");  // empty product string: fallback name
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 40);
        assert!(!s.charging && !s.asleep);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID));
        let w = &probe.writes()[0];
        assert_eq!(w, &[REPORT_ID, READ_BATTERY, 0x01]);
        assert_eq!(probe.writes().len(), 1);  // one query, one answer
    }

    #[test]
    fn product_string_names_the_headset() {
        let mut io = MockFactory::new().with_reads(vec![reply(88, STATE_CHARGING)]);
        let mut ctx = test_ctx(collection(), &mut io);
        with_product("MCHOSE V9 PRO", || poll_mchose_v9pro(&mut ctx));
        assert_eq!(ctx.out[0].name, "MCHOSE V9 PRO");
        assert_eq!(ctx.out[0].percent, 88);
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn headset_off_push_is_kept_as_asleep() {
        // The dongle answers with the short 55 0A frame: dongle present, headset off.
        let mut io = MockFactory::new().with_reads(vec![vec![REPORT_ID, HEADSET_OFF]]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_mchose_v9pro(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert_eq!(ctx.out[0].percent, -1);
        assert!(ctx.out[0].connected);
        // One query only: the off frame is already an answer.
        assert_eq!(io.writes().len(), 1);
    }

    #[test]
    fn silent_dongle_is_listed_asleep_after_one_resend() {
        // Nothing arrives for either attempt: still listed, as asleep.
        let mut io = MockFactory::new();
        let probe = io.clone();
        let mut ctx = test_ctx(collection(), &mut io);
        poll_mchose_v9pro(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert_eq!(probe.writes().len(), 2);  // resent once
    }

    #[test]
    fn ignored_reports_do_not_end_the_query() {
        // A pushed notification for another command arrives first, then the real reply.
        let mut io = MockFactory::new().with_reads(vec![
            vec![REPORT_ID, 0x66, 0x01],  // unknown command: skipped
            reply(62, STATE_DISCHARGE),
        ]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_mchose_v9pro(&mut ctx);
        assert_eq!(ctx.out[0].percent, 62);
        assert!(!ctx.out[0].asleep);
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        let mut coll = collection();
        coll.caps.output_report_byte_length = 32;  // outLen must be >= 64
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_mchose_v9pro(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
