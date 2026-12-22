//! SteelSeries Arctis Nova Elite (base station 1038:2244), without SteelSeries GG. A different
//! exchange from the Nova 7 / Nova Pro family in steelseries.rs, so it lives here and that driver
//! stays as it is. Ported from HaloBattery (github.com/HeyOkay/HaloBattery,
//! providers/steelseries_elite.py, MIT; the level and charging were confirmed there against
//! SteelSeries GG on a real station), from elegos/Linux-Arctis-Manager and
//! loteran/Arctis-Sound-Manager (nova_elite.yaml, made from a USB capture of SteelSeries GG).
//!   request: 64-byte output report 01 B0 00 ... to an interface-3 vendor collection (FFC0 first)
//!   direct reply 01 B0: [6] headset level, [14] power (01 headset off, 02 on the cable),
//!                       [15] charging (02)
//!   or pushed frames 07 B7 <level> <spare> <charging 02> and 07 B5 <?> <bt> <power>, on either
//!   collection.
//! Only the status request is sent.
//!
//! The same file also carries the Nova Pro Omni (1038:2290 / 2270): the same 01 B0 status block
//! on the FFC0:0001 collection, read differently: [6] headset level (99 = full), [14] 08 = headset
//! linked, [15] 01 = off, 02 = charging. From Linux-Arctis-Manager. Untested.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, PollContext};
use crate::win::now_ms;

const K_VID: u16 = 0x1038;
const K_ELITE: u16 = 0x2244;
const K_OMNI_PIDS: [u16; 2] = [0x2290, 0x2270];

/// The 64-byte status request: 01 B0 then zeros.
fn status_request() -> Vec<u8> {
    let mut req = vec![0u8; 64];
    req[0] = 0x01;
    req[1] = 0xB0;
    req
}

/// Collection rank for the sort: FFC0 first, then other vendor pages, then everything else.
fn page_rank(c: &HidColl) -> u8 {
    if c.page() == 0xFFC0 {
        0
    } else if c.page() >= 0xFF00 {
        1
    } else {
        2
    }
}

pub fn poll_steelseries_elite(ctx: &mut PollContext) {
    if ctx.is_claimed(K_VID, K_ELITE) {
        return;
    }
    let mut colls = ctx.find(K_VID, K_ELITE, |c| c.iface == 3 && (c.in_len() > 0 || c.out_len() > 0));
    if colls.is_empty() {
        return;
    }
    // FFC0 first, then other vendor pages (the station splits interface 3 into two collections).
    colls.sort_by_key(page_rank); // stable: keeps the enumeration order within a rank

    let mut handles: Vec<(HidColl, Box<dyn crate::hid::HidIo>)> = Vec::new();
    for c in &colls {
        if let Some(mut d) = ctx.open(c) {
            d.flush();
            handles.push((c.clone(), d));
        }
    }
    // A collection without report 01 out refuses the write; try the next one.
    let mut sent = false;
    for (c, d) in handles.iter_mut() {
        if c.page() >= 0xFF00 && c.out_len() > 0 && d.write(&status_request(), 500) {
            sent = true;
            break;
        }
    }
    if !sent {
        return;
    }
    let mut level = -1i32;
    let mut power = -1i32;
    let mut charging = false;
    let end = now_ms() as i64 + 1000;
    let mut r = Vec::new();
    while end - now_ms() as i64 > 0 && (level < 0 || power < 0) {
        for (_, d) in handles.iter_mut() {
            let n = d.read(&mut r, 30);
            if n < 5 {
                continue;
            }
            if r[0] == 0x01 && r[1] == 0xB0 && n > 15 {
                // the direct reply
                if r[6] <= 100 {
                    level = r[6] as i32;
                }
                charging = r[15] == 0x02;
                power = r[14] as i32;
            } else if r[0] == 0x07 && r[1] == 0xB7 && r[2] <= 100 {
                level = r[2] as i32;
                charging = r[4] == 0x02;
            } else if r[0] == 0x07 && r[1] == 0xB5 {
                power = r[4] as i32;
            }
        }
        if power == 0x01 {
            break; // headset off
        }
    }
    if power == 0x01 || level < 0 {
        return;
    }
    let s = DeviceStatus {
        key: "steelseries:2244".into(),
        name: "SteelSeries Arctis Nova Elite".into(),
        kind: DeviceKind::Headset,
        via: "Base station".into(),
        percent: level,
        charging: charging || power == 0x02,
        ..Default::default()
    };
    ctx.add(s, K_VID, K_ELITE);
}

pub fn poll_steelseries_omni(ctx: &mut PollContext) {
    for &pid in &K_OMNI_PIDS {
        if ctx.is_claimed(K_VID, pid) {
            continue;
        }
        for c in ctx.find(K_VID, pid, |c| c.page() == 0xFFC0 && c.usage() == 0x0001 && c.out_len() > 0) {
            let Some(mut d) = ctx.open(&c) else { continue };
            d.flush();
            if !d.write(&status_request(), 500) {
                continue;
            }
            let mut r = Vec::new();
            let mut got = false;
            let end = now_ms() as i64 + 1000;
            loop {
                let left = end - now_ms() as i64;
                if left <= 0 || d.read(&mut r, left as u32) < 0 {
                    break;
                }
                if r.len() >= 17 && r[0] == 0x01 && r[1] == 0xB0 {
                    got = true;
                    break;
                }
            }
            if !got {
                continue;
            }
            let mut s = DeviceStatus {
                key: format!("steelseries:{}", hex4(pid)),
                name: "SteelSeries Arctis Nova Pro Omni".into(),
                kind: DeviceKind::Headset,
                via: "Base station".into(),
                connected: r[14] == 0x08 && r[15] != 0x01,
                charging: r[15] == 0x02,
                ..Default::default()
            };
            if s.connected {
                s.percent = if r[6] >= 99 { 100 } else { r[6] as i32 };
            }
            ctx.add(s, K_VID, pid);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::MockFactory;
    use crate::hid::HidColl;

    fn coll(pid: u16, page: u16, usage: u16) -> HidColl {
        HidColl {
            path: format!("\\\\?\\hid#vid_1038&pid_{pid:04X}&col03#7&4d1&0&0003#{{...}}"),
            vid: K_VID,
            pid,
            iface: 3,
            caps: crate::hid::HidCaps {
                usage_page: page,
                usage,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn elite_direct_reply_decodes() {
        let mut reply = vec![0u8; 16];
        reply[0] = 0x01;
        reply[1] = 0xB0;
        reply[6] = 80;
        reply[14] = 0x02; // on the cable
        reply[15] = 0x02; // charging
        let mut io = MockFactory::new()
            .with_expected_writes(vec![status_request()])
            .with_reads(vec![reply]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x2244, 0xFFC0, 0x0001), &mut io);
        poll_steelseries_elite(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "steelseries:2244");
        assert_eq!(ctx.out[0].percent, 80);
        assert!(ctx.out[0].charging);
        assert_eq!(ctx.out[0].via, "Base station");
    }

    #[test]
    fn elite_pushed_frames_decode() {
        // No direct reply: the station pushes 07 B7 (level, charging) and 07 B5 (power).
        let mut b7 = vec![0u8; 5];
        b7[0] = 0x07;
        b7[1] = 0xB7;
        b7[2] = 55;
        b7[4] = 0x02;
        let mut b5 = vec![0u8; 5];
        b5[0] = 0x07;
        b5[1] = 0xB5;
        b5[4] = 0x02;
        let mut io = MockFactory::new()
            .with_expected_writes(vec![status_request()])
            .with_reads(vec![b7, b5]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x2244, 0xFFC1, 0x0002), &mut io);
        poll_steelseries_elite(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 55);
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn headset_off_reports_nothing() {
        let mut reply = vec![0u8; 16];
        reply[0] = 0x01;
        reply[1] = 0xB0;
        reply[14] = 0x01; // headset off
        let mut io = MockFactory::new()
            .with_expected_writes(vec![status_request()])
            .with_reads(vec![reply]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x2244, 0xFFC0, 0x0001), &mut io);
        poll_steelseries_elite(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn elite_no_reply_reports_nothing() {
        let mut io = MockFactory::new().with_expected_writes(vec![status_request()]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x2244, 0xFFC0, 0x0001), &mut io);
        poll_steelseries_elite(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn omni_linked_and_charging() {
        let mut reply = vec![0u8; 17];
        reply[0] = 0x01;
        reply[1] = 0xB0;
        reply[6] = 99; // full
        reply[14] = 0x08; // linked
        reply[15] = 0x02; // charging
        let mut io = MockFactory::new()
            .with_expected_writes(vec![status_request()])
            .with_reads(vec![reply]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x2290, 0xFFC0, 0x0001), &mut io);
        poll_steelseries_omni(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "steelseries:2290");
        assert!(ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, 100); // 99 reads as full
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn omni_unlinked_has_no_level() {
        let mut reply = vec![0u8; 17];
        reply[0] = 0x01;
        reply[1] = 0xB0;
        reply[6] = 40;
        reply[14] = 0x00; // not linked
        reply[15] = 0x00;
        let mut io = MockFactory::new()
            .with_expected_writes(vec![status_request()])
            .with_reads(vec![reply]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x2270, 0xFFC0, 0x0001), &mut io);
        poll_steelseries_omni(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn omni_wrong_header_is_ignored() {
        let mut io = MockFactory::new()
            .with_expected_writes(vec![status_request()])
            .with_reads(vec![vec![0x02, 0xB0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x2290, 0xFFC0, 0x0001), &mut io);
        poll_steelseries_omni(&mut ctx);
        assert!(ctx.out.is_empty());
    }
}
