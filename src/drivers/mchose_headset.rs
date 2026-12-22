//! MCHOSE wireless headsets on the "MC" protocol (VID 3837). Currently supports the MCHOSE
//! V9 Pro 2 (2.4 GHz dongle 3837:6011) on vendor collection FF07:0222 (report ID 0x55,
//! 63-byte input/output reports). The MCHOSE R9 (3837:6013) uses the same protocol in M HUB but
//! is not enabled here because it is untested. Port of src/drivers/mchose_headset.cpp.
//!
//! Protocol from MCHOSE's own M HUB driver (cdn.mchose.com.cn customPage bundle: buildMCFrame,
//! createReadBatteryCommand, parseBatteryResponse; MC_HEADSET_REPORT_ID = 85), verified on a
//! V9 Pro 2:
//!   Frame (after the report ID): [0] AA start, [1] 01 version, [2] flags (1 = XOR checksum),
//!   [3] length (sub-command + body), [4..5] message type (00 01 request/response, 00 04
//!   notify), [6] sub-command, [7..] body, then one checksum byte (0 when flags is 0).
//!   Read battery: [55][AA 01 00 01 00 01 0B 00 ...] (read-only). The reply, and the headset's
//!   own battery notification (sub-command 0x22), carry body[0] = 0 when the headset is off or
//!   asleep, otherwise body[1] = charging (bit 7) | percent (bits 0..6).
//! A 1000 ms reply window covers both the query reply and the headset's own notification; with
//! the headset off the entry is listed as asleep so the last value is kept. Grace 1800 s.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x3837;
const V9_PRO_2_PID: u16 = 0x6011;
const REPORT_ID: u8 = 0x55;
const START: u8 = 0xAA;
const VERSION: u8 = 0x01;
const READ_BATTERY: u8 = 0x0B;
const NOTIFY_BATTERY: u8 = 0x22;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reply {
    None,
    Off,
    Level,
}

fn is_battery_collection(c: &HidColl) -> bool {
    c.page() == 0xFF07 && c.usage() == 0x0222 && c.out_len() >= 64 && c.in_len() >= 64
}

/// Checks one input report (r[0] = report ID) for an MC battery reply or battery notification.
fn parse_battery(r: &[u8], percent: &mut i32, charging: &mut bool) -> Reply {
    if r.len() < 9 || r[0] != REPORT_ID {
        return Reply::None;
    }
    let f = &r[1..];
    let n = r.len() - 1;
    if f[0] != START || f[1] != VERSION || f[4] != 0x00 {
        return Reply::None;
    }
    let reply = f[5] == 0x01 && f[6] == READ_BATTERY;
    let notify = f[5] == 0x04 && f[6] == NOTIFY_BATTERY;
    if !reply && !notify {
        return Reply::None;
    }
    let len = f[3] as usize; // sub-command + body
    if len < 3 || 6 + len >= n {
        return Reply::None;
    }
    let mut check = 0u8;
    if f[2] == 1 {
        check = f[2] ^ f[3] ^ f[4] ^ f[5];
        for &b in &f[6..6 + len] {
            check ^= b;
        }
    }
    if f[6 + len] != check {
        return Reply::None;
    }
    let body = &f[7..];
    if body[0] == 0 {
        return Reply::Off;
    }
    *percent = (body[1] & 0x7F) as i32;
    *charging = (body[1] & 0x80) != 0;
    if *percent <= 100 {
        Reply::Level
    } else {
        Reply::None
    }
}

/// Flush, write the read-only request frame, then read within a 1000 ms window: the reply, or
/// the headset's own battery notification, whichever comes first.
fn query_v9pro2(d: &mut dyn HidIo, percent: &mut i32, charging: &mut bool) -> Reply {
    d.flush();
    // Request frame: start, version, flags 0, length 1, type 00 01, sub-command, checksum 0.
    if !d.write(
        &[REPORT_ID, START, VERSION, 0x00, 0x01, 0x00, 0x01, READ_BATTERY, 0x00],
        500,
    ) {
        return Reply::None;
    }
    let end = now_ms() + 1000;
    let mut r = Vec::new();
    loop {
        let left = end.saturating_sub(now_ms());
        if left == 0 {
            break;
        }
        if d.read(&mut r, left as u32) < 0 {
            break;
        }
        let got = parse_battery(&r, percent, charging);
        if got != Reply::None {
            return got;
        }
    }
    Reply::None
}

pub fn poll_mchose_headset(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, V9_PRO_2_PID) {
        return;
    }
    for c in ctx.find(VID, V9_PRO_2_PID, is_battery_collection) {
        let Some(mut d) = ctx.open(&c) else { continue };
        let mut pct = -1;
        let mut chg = false;
        let got = query_v9pro2(d.as_mut(), &mut pct, &mut chg);
        if got == Reply::None {
            continue;
        }
        let product = hid_product(&c);
        let s = DeviceStatus {
            key: "mchose:v9pro2".into(),
            name: if product.is_empty() { "MCHOSE V9 Pro 2".into() } else { product },
            kind: DeviceKind::Headset,
            via: "2.4 GHz receiver".into(),
            asleep: got == Reply::Off, // the dongle answered, the headset is off or asleep: keep the last value
            percent: if got == Reply::Off { -1 } else { pct },
            charging: chg,
            grace_sec: 1800,
            ..Default::default()
        };
        ctx.add(s, VID, V9_PRO_2_PID);
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, test_seam, HidCaps};

    fn collection() -> HidColl {
        HidColl {
            vid: VID,
            pid: V9_PRO_2_PID,
            iface: 0,
            path: "mchose-v9pro2-dongle".into(),
            caps: HidCaps {
                usage_page: 0xFF07,
                usage: 0x0222,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// MC battery frame after the report ID: start, version, flags, length, type 00 01/04,
    /// sub-command, body, checksum. Padded so the report is at least 11 bytes.
    fn mc_frame(sub_type: u8, sub_cmd: u8, body: &[u8]) -> Vec<u8> {
        let len = (1 + body.len()) as u8; // sub-command + body
        // flags 0: plain additive/XOR checksum byte is 0 (as the driver writes it)
        let mut f = vec![REPORT_ID, START, VERSION, 0x00, len, 0x00, sub_type, sub_cmd];
        f.extend_from_slice(body);
        f.push(0x00); // checksum byte
        f.resize(11, 0);
        f
    }

    #[test]
    fn parse_battery_accepts_reply_and_notify() {
        let mut pct = -1;
        let mut chg = false;
        // query reply: 80 %, charging (bit 7 set)
        let r = mc_frame(0x01, READ_BATTERY, &[0x01, 0xD0]);
        assert_eq!(parse_battery(&r, &mut pct, &mut chg), Reply::Level);
        assert_eq!(pct, 80);
        assert!(chg);
        // the headset's own notification shape is accepted the same way
        let r = mc_frame(0x04, NOTIFY_BATTERY, &[0x01, 0x32]); // 50 %, not charging
        assert_eq!(parse_battery(&r, &mut pct, &mut chg), Reply::Level);
        assert_eq!(pct, 50);
        assert!(!chg);
        // headset off or asleep: body[0] = 0
        let r = mc_frame(0x04, NOTIFY_BATTERY, &[0x00, 0x00]);
        assert_eq!(parse_battery(&r, &mut pct, &mut chg), Reply::Off);
    }

    #[test]
    fn parse_battery_rejects_bad_frames() {
        let mut pct = -1;
        let mut chg = false;
        // wrong start byte
        let mut r = mc_frame(0x01, READ_BATTERY, &[0x01, 0x32]);
        r[1] = 0xAB;
        assert_eq!(parse_battery(&r, &mut pct, &mut chg), Reply::None);
        // broken checksum (flags 0 expects 0)
        let mut r = mc_frame(0x01, READ_BATTERY, &[0x01, 0x32]);
        r[10] = 0x01;
        assert_eq!(parse_battery(&r, &mut pct, &mut chg), Reply::None);
        // percent above 100
        let r = mc_frame(0x01, READ_BATTERY, &[0x01, 0xFF]); // 0x7F = 127
        assert_eq!(parse_battery(&r, &mut pct, &mut chg), Reply::None);
        // XOR-checksummed frame with the wrong checksum byte
        let mut r = mc_frame(0x01, READ_BATTERY, &[0x01, 0x32]);
        r[3] = 0x01; // flags 1: XOR checksum, but the checksum byte is still 0
        assert_eq!(parse_battery(&r, &mut pct, &mut chg), Reply::None);
    }

    #[test]
    fn parse_battery_xor_checksum() {
        let mut pct = -1;
        let mut chg = false;
        // flags 1: checksum = f[2]^f[3]^f[4]^f[5]^f[6..6+len] = 01^03^00^01^0B^01^32
        let mut r = mc_frame(0x01, READ_BATTERY, &[0x01, 0x32]);
        r[3] = 0x01; // flags = 1
        let check = r[3] ^ r[4] ^ r[5] ^ r[6] ^ r[7] ^ r[8] ^ r[9];
        r[10] = check;
        assert_eq!(parse_battery(&r, &mut pct, &mut chg), Reply::Level);
        assert_eq!(pct, 50);
        assert!(!chg);
    }

    #[test]
    fn mchose_headset_driver_test() {
        let mut io = MockFactory::new()
            .with_reads(vec![mc_frame(0x01, READ_BATTERY, &[0x01, 0x80 | 40])]) // 40 %, charging
            .with_expected_writes(vec![vec![
                REPORT_ID, START, VERSION, 0x00, 0x01, 0x00, 0x01, READ_BATTERY, 0x00,
            ]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        // no product string from the seam: the fallback name is used
        test_seam::with_product("", || poll_mchose_headset(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "mchose:v9pro2");
        assert_eq!(s.name, "MCHOSE V9 Pro 2");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 40);
        assert!(s.charging);
        assert!(!s.asleep);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, V9_PRO_2_PID));
    }

    #[test]
    fn mchose_headset_off_reports_asleep() {
        let mut io = MockFactory::new()
            .with_reads(vec![mc_frame(0x04, NOTIFY_BATTERY, &[0x00, 0x00])])
            .with_expected_writes(vec![vec![
                REPORT_ID, START, VERSION, 0x00, 0x01, 0x00, 0x01, READ_BATTERY, 0x00,
            ]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        test_seam::with_product("MCHOSE V9 Pro 2 Wireless", || poll_mchose_headset(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert!(s.asleep); // keep the last value
        assert_eq!(s.percent, -1);
        assert!(!s.charging);
        assert_eq!(s.name, "MCHOSE V9 Pro 2 Wireless"); // the product string names the headset
    }
}