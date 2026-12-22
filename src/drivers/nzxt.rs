//! NZXT Lift Elite Wireless on its dongle (1E71:2101) or USB cable (1E71:2129), without NZXT CAM.
//! Ported from HaloBattery (github.com/HeyOkay/HaloBattery, providers/nzxt.py, MIT; confirmed there on the
//! reporter's mouse), which decoded it from USB captures of NZXT CAM 4.76.5.
//! 64-byte reports on the vendor collection FFCA:0001. 4E is the report id, so the request is 64 bytes in
//! all (HaloBattery writes exactly these 64); a 65-byte [00][4E ...] buffer is cut to 64 bytes with report id
//! 00, which the mouse rejects (as in HaloBattery issue #148). Only an unnumbered 65-byte collection gets 00.
//!   request: 4E 02 81 00 B0 00 ...   (02 = the mouse, 81 = read a property, B0 = telemetry)
//!   reply:   4E 02 97 ...; bytes 17-18 = percent (little endian), bytes 8-9 = cell mV (big endian),
//!            byte 22 bit 0 = on the charging cable. The dongle first acks with 4E E5, which is skipped.
//! Only this read is sent. While NZXT CAM is open the dongle stops answering; the last value is kept.
//! Port of src/drivers/nzxt.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidIo, PollContext};

const VID: u16 = 0x1E71;
const RECEIVER: u16 = 0x2101;
const CABLE: u16 = 0x2129;

/// Decodes one telemetry reply (as delivered, leading 0 report id stripped).
/// Returns false when `r` is not a usable 4E 02 97 telemetry frame.
fn parse_telemetry(r: &[u8]) -> Option<(i32, i32, bool)> {
    if r.len() < 27 || r[0] != 0x4E {
        return None;
    }
    if r[1] == 0xE5 {
        return None; // the dongle's acknowledgement
    }
    if r[1] != 0x02 || r[2] != 0x97 {
        return None;
    }
    let level = (r[17] as i32) | ((r[18] as i32) << 8);
    if level > 100 {
        return None; // not a percentage: refuse rather than show it
    }
    Some((level, ((r[8] as i32) << 8) | r[9] as i32, (r[22] & 0x01) != 0))
}

/// One request/reply exchange: ten 150 ms reads; false when the mouse (or NZXT CAM) stays silent.
fn read_telemetry(d: &mut dyn HidIo, out_len: u16) -> Option<(i32, i32, bool)> {
    d.flush();
    let mut req = vec![0u8; if out_len == 65 { 65 } else { 64 }];
    if out_len == 65 {
        req[0] = 0x00; // unnumbered collection: report id 0 first
        req[1] = 0x4E;
        req[2] = 0x02;
        req[3] = 0x81;
        req[4] = 0xB0;
    } else {
        req[0] = 0x4E;
        req[1] = 0x02;
        req[2] = 0x81;
        req[3] = 0x00;
        req[4] = 0xB0;
    }
    if !d.write(&req, 200) {
        return None;
    }
    let mut r = Vec::new();
    for _ in 0..10 {
        if d.read(&mut r, 150) < 0 {
            return None;
        }
        if let Some(v) = parse_telemetry(&r) {
            return Some(v);
        }
    }
    None
}

pub fn poll_nzxt(ctx: &mut PollContext) {
    // One entry for the mouse on both ids; the cable reading wins when both answer (it is the one charging).
    let mut any = false;
    let mut have = false;
    let mut percent = -1i32;
    let mut mv = 0i32;
    let mut charging = false;
    // Cable first: when both answer, the cable reading wins (it is the one charging).
    for pid in [CABLE, RECEIVER] {
        if ctx.is_claimed(VID, pid) {
            continue;
        }
        let colls = ctx.find(VID, pid, |c| c.page() == 0xFFCA && c.usage() == 0x0001);
        if colls.is_empty() {
            continue;
        }
        any = true;
        ctx.claim(VID, pid);
        for c in &colls {
            if have {
                continue; // the first answering transport wins (cable first: it is the one charging)
            }
            let Some(mut d) = ctx.open(&c) else { continue };
            if let Some((p, v, ch)) = read_telemetry(d.as_mut(), c.out_len()) {
                percent = p;
                mv = v;
                charging = ch;
                have = true;
            }
        }
    }
    if !any {
        return;
    }
    let mut s = DeviceStatus::default();
    s.key = "nzxt:2101".into();
    s.name = "NZXT Lift Elite".into();
    s.kind = DeviceKind::Mouse;
    s.via = "2.4 GHz receiver".into();
    s.grace_sec = 1800;
    if have {
        s.percent = percent;
        s.charging = charging;
        if mv >= 3000 && mv <= 4500 {
            s.millivolts = mv;
        }
    } else {
        s.asleep = true; // mouse off, or NZXT CAM holds the dongle: keep the last value
    }
    ctx.out.push(s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn coll(pid: u16) -> HidColl {
        HidColl {
            vid: VID, pid, iface: 1, path: format!("nzxt-lift-{pid:04X}"),
            caps: HidCaps { usage_page: 0xFFCA, usage: 0x0001,
                input_report_byte_length: 64, output_report_byte_length: 64, ..Default::default() },
            ..Default::default()
        }
    }

    /// A 27-byte telemetry reply: percent LE at 17-18, mV BE at 8-9, cable bit at 22.
    fn telemetry(percent: i32, mv: i32, charging: bool) -> Vec<u8> {
        let mut r = vec![0u8; 27];
        r[0] = 0x4E;
        r[1] = 0x02;
        r[2] = 0x97;
        r[8] = (mv >> 8) as u8;
        r[9] = (mv & 0xFF) as u8;
        r[17] = (percent & 0xFF) as u8;
        r[18] = ((percent >> 8) & 0xFF) as u8;
        if charging {
            r[22] |= 0x01;
        }
        r
    }

    #[test]
    fn telemetry_parsing() {
        assert_eq!(parse_telemetry(&telemetry(85, 4100, false)).unwrap(), (85, 4100, false));
        assert_eq!(parse_telemetry(&telemetry(100, 4350, true)).unwrap(), (100, 4350, true));
        // The dongle's acknowledgement is skipped, not parsed.
        assert!(parse_telemetry(&[0x4E, 0xE5]).is_none());
        assert!(parse_telemetry(&telemetry(101, 4100, false)).is_none(), "not a percentage");
        assert!(parse_telemetry(&telemetry(85, 4100, false)[..26]).is_none(), "short buffer");
    }

    #[test]
    fn cable_reading_wins() {
        // Both the cable (2129) and the dongle (2101) are present; the cable answers first.
        let mut io = MockFactory::new().with_reads(vec![telemetry(64, 4000, true)]);
        let mut ctx = test_ctx(coll(CABLE), &mut io);
        ctx.colls.push(coll(RECEIVER));
        poll_nzxt(&mut ctx);
        // One entry for the mouse; the dongle is claimed but does not add a second.
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "nzxt:2101");
        assert_eq!(s.name, "NZXT Lift Elite");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.percent, 64);
        assert!(s.charging);
        assert_eq!(s.millivolts, 4000);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, CABLE));
        assert!(ctx.is_claimed(VID, RECEIVER));
        let w = &io.writes()[0];
        assert_eq!(&w[0..5], &[0x4E, 0x02, 0x81, 0x00, 0xB0]);
        assert_eq!(w.len(), 64, "64-byte report, 4E as the id");
    }

    #[test]
    fn receiver_only() {
        let mut io = MockFactory::new().with_reads(vec![telemetry(42, 3900, false)]);
        let mut ctx = test_ctx(coll(RECEIVER), &mut io);
        poll_nzxt(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 42);
        assert!(!ctx.out[0].charging);
        assert!(ctx.is_claimed(VID, RECEIVER));
    }

    #[test]
    fn implausible_millivolts_are_dropped() {
        // 2000 mV is below the plausible cell range: the level is kept, the mV is not shown.
        let mut io = MockFactory::new().with_reads(vec![telemetry(50, 2000, false)]);
        let mut ctx = test_ctx(coll(RECEIVER), &mut io);
        poll_nzxt(&mut ctx);
        assert_eq!(ctx.out[0].percent, 50);
        assert_eq!(ctx.out[0].millivolts, 0);
    }

    #[test]
    fn silent_dongle_lists_asleep() {
        let mut io = MockFactory::new(); // the mouse is off, or NZXT CAM holds the dongle
        let mut ctx = test_ctx(coll(RECEIVER), &mut io);
        poll_nzxt(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert_eq!(ctx.out[0].percent, -1);
        assert!(ctx.is_claimed(VID, RECEIVER));
    }

    #[test]
    fn no_nzxt_hardware_lists_nothing() {
        let mut c = coll(RECEIVER);
        c.caps.usage_page = 0x0001; // not the FFCA vendor collection
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(c, &mut io);
        poll_nzxt(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, RECEIVER));
    }
}