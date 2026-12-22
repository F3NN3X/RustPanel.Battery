//! HECATE G5 Max headset and MOJHON gamepads. Untested here (the C++ sources were too).
//!
//! HECATE G5 Max Wireless headset on its 2.4 GHz receiver (35BB:A00B) or USB cable (35BB:A211).
//! Protocol captured from HECATE's software by a user and verified on the headset over both
//! connections. Vendor collections FF02:0002 with 64-byte reports:
//!   receiver  D0 35 BB 01 00 ...  ->  D0 35 BB 0A 00 01 LL CH
//!   cable     E0 35 BB 01 00 ...  ->  E0 35 BB 07 00 01 LL CH   LL = level %, CH = charging
//! The cable is asked first; both connections are one headset (key "hecate:g5max"), so a link
//! that is already listed is only claimed, never re-queried. No reply (headset off): the entry
//! stays connected=false — the receiver is still enumerated, so the generic fallback must not
//! report a spurious level. Ask window 800 ms per collection.
//!
//! MOJHON (BIGBIGWON) gamepads on their 2.4 GHz receiver or cable (E2B7:122C, e.g. Storm 2 /
//! "GALE2"). Protocol from VigilWatt (MIT, github.com/evren-oct/vigil-watt,
//! docs/hardware/brands/mojhon.md, from USB captures of the maker's app). Vendor collection
//! FFAB, 64-byte frames (65 with report ID 0):
//!   request  A5 04 04 SS             read register 04; SS = sum of the bytes before it
//!   reply    A5 NN 04 LL CC .. SS    NN = frame length, LL = level %, CC = 01 charging
//! No reply: the pad is off (the receiver stays enumerated) — again listed as connected=false.
//!
//! Port of src/drivers/hecate_mojhon.cpp. The one-shot exchange helper `ask_hid` below is a local
//! re-implementation of the shared drivers/ask.h AskHid (flush, write the request with its report
//! ID first, hand every input report that arrives before the deadline to `accept`), because the
//! shared helpers are not touched by this port.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidColl, HidIo, PollContext};
use crate::win::now_ms;

const HECATE_VID: u16 = 0x35BB;
const MOJHON_VID: u16 = 0xE2B7;
const MOJHON_PID: u16 = 0x122C;

/// One request / reply exchange: writes `req` (report ID first) and hands each input report that
/// arrives before the deadline to `accept` until it returns true. False on a failed write or when
/// nothing was accepted in time.
fn ask_hid(d: &mut dyn HidIo, req: &[u8], timeout_ms: u64, mut accept: impl FnMut(&[u8]) -> bool) -> bool {
    d.flush();
    if !d.write(req, 500) {
        return false;
    }
    let end = now_ms() + timeout_ms;
    let mut r = Vec::new();
    loop {
        let left = end.saturating_sub(now_ms());
        if left == 0 {
            return false;
        }
        if d.read(&mut r, left as u32) < 0 {
            return false;
        }
        if accept(&r) {
            return true;
        }
    }
}

struct Link {
    pid: u16,
    report: u8,
    kind: u8,
    via: &'static str,
}

// The cable is asked first; both connections are one headset.
const HECATE_LINKS: [Link; 2] = [
    Link { pid: 0xA211, report: 0xE0, kind: 0x07, via: "USB cable" },
    Link { pid: 0xA00B, report: 0xD0, kind: 0x0A, via: "2.4 GHz receiver" },
];

fn is_hecate_collection(c: &HidColl) -> bool {
    c.page() == 0xFF02 && c.usage() == 0x0002 && c.in_len() == 64 && c.out_len() == 64
}

fn accept_hecate(s: &mut DeviceStatus, link: &Link, r: &[u8]) -> bool {
    if r.len() < 8
        || r[0] != link.report
        || r[1] != 0x35
        || r[2] != 0xBB
        || r[3] != link.kind
        || r[4] != 0x00
        || r[5] != 0x01
        || r[6] < 1
        || r[6] > 100
    {
        return false;
    }
    s.percent = r[6] as i32;
    s.charging = r[7] != 0;
    s.connected = true;
    true
}

fn poll_hecate_g5(ctx: &mut PollContext) {
    for l in &HECATE_LINKS {
        if ctx.is_claimed(HECATE_VID, l.pid) {
            continue;
        }
        let listed = ctx.out.iter().any(|o| o.key == "hecate:g5max");
        if listed {
            // one headset over two connections: the second one is only claimed
            ctx.claim(HECATE_VID, l.pid);
            continue;
        }
        let colls = ctx.find(HECATE_VID, l.pid, is_hecate_collection);
        if colls.is_empty() {
            continue;
        }
        let mut s = DeviceStatus {
            key: "hecate:g5max".into(),
            name: "HECATE G5 Max".into(),
            kind: DeviceKind::Headset,
            via: l.via.into(),
            grace_sec: 600,
            connected: false, // no reply: the headset is off, the receiver stays enumerated
            ..Default::default()
        };
        for c in &colls {
            let Some(mut d) = ctx.open(c) else { continue };
            if ask_hid(d.as_mut(), &[l.report, 0x35, 0xBB, 0x01], 800, |r| {
                accept_hecate(&mut s, l, r)
            }) {
                break;
            }
        }
        ctx.add(s, HECATE_VID, l.pid);
    }
}

fn is_mojhon_collection(c: &HidColl) -> bool {
    c.page() == 0xFFAB && c.in_len() == 65 && c.out_len() == 65
}

fn accept_mojhon(s: &mut DeviceStatus, r: &[u8]) -> bool {
    if r.len() < 2 {
        return false;
    }
    let len = r[1] as usize;
    if r[0] != 0xA5 || len < 5 || len > r.len() || r[2] != 0x04 || r[3] > 100 {
        return false;
    }
    // SS = sum of the bytes before it
    let sum = r[..len - 1].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    if sum != r[len - 1] {
        return false;
    }
    s.percent = r[3] as i32;
    s.charging = len > 5 && r[4] == 0x01;
    s.connected = true;
    true
}

fn poll_mojhon(ctx: &mut PollContext) {
    if ctx.is_claimed(MOJHON_VID, MOJHON_PID) {
        return;
    }
    let colls = ctx.find(MOJHON_VID, MOJHON_PID, is_mojhon_collection);
    if colls.is_empty() {
        return;
    }
    let Some(mut d) = ctx.open(&colls[0]) else { return };
    let mut s = DeviceStatus {
        key: "mojhon:122c".into(),
        name: "MOJHON gamepad".into(),
        kind: DeviceKind::Gamepad,
        via: "2.4 GHz receiver".into(),
        grace_sec: 300,
        connected: false,
        ..Default::default()
    };
    // A5 04 04 SS with SS = 0xA5 + 0x04 + 0x04, report ID 0 in front
    ask_hid(d.as_mut(), &[0x00, 0xA5, 0x04, 0x04, 0xAD], 800, |r| accept_mojhon(&mut s, r));
    ctx.add(s, MOJHON_VID, MOJHON_PID);
}

/// Entry point: HECATE G5 Max first, then MOJHON (one module per C++ source file).
pub fn poll_hecate_mojhon(ctx: &mut PollContext) {
    poll_hecate_g5(ctx);
    poll_mojhon(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, HidCaps};

    fn hecate_coll(pid: u16) -> HidColl {
        HidColl {
            vid: HECATE_VID,
            pid,
            iface: 0,
            path: "hecate-g5max".into(),
            caps: HidCaps {
                usage_page: 0xFF02,
                usage: 0x0002,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn mojhon_coll() -> HidColl {
        HidColl {
            vid: MOJHON_VID,
            pid: MOJHON_PID,
            iface: 0,
            path: "mojhon-pad".into(),
            caps: HidCaps {
                usage_page: 0xFFAB,
                usage: 0x0001,
                input_report_byte_length: 65,
                output_report_byte_length: 65,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// [report][35][BB][kind][00][01][level][charging]
    fn hecate_reply(report: u8, kind: u8, level: u8, charging: bool) -> Vec<u8> {
        vec![report, 0x35, 0xBB, kind, 0x00, 0x01, level, if charging { 1 } else { 0 }]
    }

    /// MOJHON frame A5 NN 04 LL CC .. SS with a correct checksum.
    fn mojhon_reply(level: u8, charging: bool) -> Vec<u8> {
        let mut f = vec![0xA5, 0x06, 0x04, level, if charging { 0x01 } else { 0x00 }, 0x00];
        let sum = f[..5].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        f[5] = sum;
        f
    }

    #[test]
    fn hecate_g5_cable_driver_test() {
        let mut io = MockFactory::new()
            .with_reads(vec![hecate_reply(0xE0, 0x07, 66, true)])
            .with_expected_writes(vec![[0xE0, 0x35, 0xBB, 0x01].to_vec()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![hecate_coll(0xA211)];
        poll_hecate_mojhon(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "hecate:g5max");
        assert_eq!(s.name, "HECATE G5 Max");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "USB cable"); // the cable is asked first
        assert_eq!(s.percent, 66);
        assert!(s.charging);
        assert!(s.connected);
        assert_eq!(s.grace_sec, 600);
        assert!(ctx.is_claimed(HECATE_VID, 0xA211));
    }

    #[test]
    fn hecate_g5_receiver_when_no_cable() {
        let mut io = MockFactory::new()
            .with_reads(vec![hecate_reply(0xD0, 0x0A, 88, false)])
            .with_expected_writes(vec![[0xD0, 0x35, 0xBB, 0x01].to_vec()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![hecate_coll(0xA00B)];
        poll_hecate_mojhon(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].via, "2.4 GHz receiver");
        assert_eq!(ctx.out[0].percent, 88);
        assert!(!ctx.out[0].charging);
    }

    #[test]
    fn hecate_g5_second_link_claims_without_reading() {
        // both connections enumerated: cable queried, receiver only claimed
        let mut io = MockFactory::new()
            .with_reads(vec![hecate_reply(0xE0, 0x07, 50, false)])
            .with_expected_writes(vec![[0xE0, 0x35, 0xBB, 0x01].to_vec()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![hecate_coll(0xA211), hecate_coll(0xA00B)];
        poll_hecate_mojhon(&mut ctx);
        assert_eq!(ctx.out.len(), 1); // one headset, not two
        assert!(ctx.is_claimed(HECATE_VID, 0xA211));
        assert!(ctx.is_claimed(HECATE_VID, 0xA00B));
        assert_eq!(io.writes().len(), 1); // the receiver was never asked
    }

    #[test]
    fn hecate_g5_no_reply_lists_disconnected() {
        let mut io = MockFactory::new().with_expected_writes(vec![[0xE0, 0x35, 0xBB, 0x01].to_vec()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![hecate_coll(0xA211)];
        poll_hecate_mojhon(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected); // the receiver stays enumerated, headset off
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn mojhon_driver_test() {
        let mut io = MockFactory::new()
            .with_reads(vec![mojhon_reply(76, false)])
            .with_expected_writes(vec![vec![0x00, 0xA5, 0x04, 0x04, 0xAD]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![mojhon_coll()];
        poll_hecate_mojhon(&mut ctx);
        let s = ctx.out.iter().find(|o| o.key == "mojhon:122c").expect("mojhon listed");
        assert_eq!(s.name, "MOJHON gamepad");
        assert_eq!(s.kind, DeviceKind::Gamepad);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 76);
        assert!(!s.charging); // CC = 00
        assert!(s.connected);
        assert_eq!(s.grace_sec, 300);
        assert!(ctx.is_claimed(MOJHON_VID, MOJHON_PID));
    }

    #[test]
    fn mojhon_charging_frame_and_checksum() {
        // A5 06 04 28 01 SS with SS = A5+06+04+28+01 = D8
        let frame = mojhon_reply(40, true);
        assert_eq!(&frame[..], &[0xA5, 0x06, 0x04, 0x28, 0x01, 0xD8]);
        assert!(accept_mojhon(&mut DeviceStatus::default(), &frame));
        // a broken checksum is not accepted
        let mut bad = frame.clone();
        bad[5] = bad[5].wrapping_add(1);
        assert!(!accept_mojhon(&mut DeviceStatus::default(), &bad));
    }

    #[test]
    fn mojhon_no_reply_lists_disconnected() {
        let mut io = MockFactory::new().with_expected_writes(vec![vec![0x00, 0xA5, 0x04, 0x04, 0xAD]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![mojhon_coll()];
        poll_hecate_mojhon(&mut ctx);
        let s = ctx.out.iter().find(|o| o.key == "mojhon:122c").expect("mojhon listed");
        assert!(!s.connected); // the pad is off, the receiver stays enumerated
        assert_eq!(s.percent, -1);
    }
}