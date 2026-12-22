//! Logitech G735 headset on its LIGHTSPEED dongle (046D:0AD8). The dongle has no classic HID++
//! collections (no 7/20-byte FF00/FF43 reports); the headset is reached through the vendor
//! collection FF03:0001, report F2 (271 bytes in and out), which wraps Centurion-style HID++ 2.0
//! messages:
//!   request  F2 01 05 1E FA 82 40 CE 00 00 00 20 00 00 00 00 | idx  fn<<4|sw  params...
//!   reply    F2 00 00 0C 1E 82 40 00 00 F2 00 len 00 00 00 00 | idx  fn<<4|sw  data...
//!   error    ...                                              | FF   idx  fn<<4|sw  code
//! Root (index 0) getFeature(0x0104 CenturionBatterySoc) gives the battery feature index (2 on
//! the tested unit, version 3); its function 0 returns [level %][next level %][charging state],
//! charging state 1 or 2 = charging (same layout as HeadsetControl's Centurion parser). Error 5 =
//! no such feature. Source: USB-level capture of G HUB 2026.11 talking to the headset (G HUB
//! showed 40 %, the reply said 41), then reproduced with these two read-only requests only. Our
//! software id 0xB keeps replies apart from G HUB (0xD) and other apps (0xF). Both requests
//! share one deadline.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const K_VID: u16 = 0x046D;
const K_PID: u16 = 0x0AD8;
const K_REPORT: u8 = 0xF2;
const K_SW_ID: u8 = 0x0B;
const K_PAYLOAD: usize = 16; // offset of the HID++ message inside the report
const K_DEADLINE_MS: i64 = 1000;
const K_HEADER: [u8; K_PAYLOAD] = [
    0xF2, 0x01, 0x05, 0x1E, 0xFA, 0x82, 0x40, 0xCE, 0x00, 0x00, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00,
];

/// One HID++ call inside the F2 wrapper. 1 = reply (data after idx and fn|sw in `data`),
/// 0 = HID++ error, -1 = no answer before `end`.
fn call(
    d: &mut dyn HidIo,
    end: i64,
    idx: u8,
    func: u8,
    params: &[u8],
    data: &mut Vec<u8>,
) -> i32 {
    let mut req = K_HEADER.to_vec();
    let fnsw = ((func << 4) | K_SW_ID) as u8;
    req.push(idx);
    req.push(fnsw);
    req.extend_from_slice(params);
    d.flush();
    if !d.write(&req, 250) {
        return -1;
    }
    let mut r = Vec::new();
    loop {
        let left = end - now_ms() as i64;
        if left <= 0 {
            return -1;
        }
        let n = d.read(&mut r, left as u32);
        if n < 0 {
            return -1;
        }
        if n < K_PAYLOAD as i32 + 4 || r[0] != K_REPORT || r[1] != 0x00 {
            continue;
        }
        let m = &r[K_PAYLOAD..];
        if m[0] == idx && m[1] == fnsw {
            data.clear();
            data.extend_from_slice(&r[K_PAYLOAD + 2..n as usize]);
            return 1;
        }
        if m[0] == 0xFF && m[1] == idx && m[2] == fnsw {
            return 0;
        }
    }
}

fn is_g735_collection(c: &HidColl) -> bool {
    c.page() == 0xFF03 && c.usage() == 0x0001 && c.in_len() == 271 && c.out_len() == 271
}

pub fn poll_logitech_g735(ctx: &mut PollContext) {
    if ctx.is_claimed(K_VID, K_PID) {
        return;
    }
    let colls = ctx.find(K_VID, K_PID, is_g735_collection);
    if colls.is_empty() {
        return;
    }
    let Some(mut d) = ctx.open(&colls[0]) else { return };

    let mut s = DeviceStatus {
        key: format!("g735:{}", hex4(K_PID)),
        name: "Logitech G735".into(),
        kind: DeviceKind::Headset,
        via: "2.4 GHz receiver".into(),
        ..Default::default()
    };

    let end = now_ms() as i64 + K_DEADLINE_MS;
    let mut p = Vec::new();
    // Root getFeature(0x0104); the dongle answers for an absent headset with an error or not at all.
    let idx = if call(d.as_mut(), end, 0x00, 0, &[0x01, 0x04], &mut p) == 1 && !p.is_empty() {
        p[0]
    } else {
        0
    };
    if idx != 0 && call(d.as_mut(), end, idx, 0, &[], &mut p) == 1 && !p.is_empty() && p[0] <= 100 {
        s.percent = p[0] as i32;
        s.charging = p.len() >= 3 && (p[2] == 1 || p[2] == 2);
    } else {
        s.connected = false; // headset off or out of range
    }
    ctx.add(s, K_VID, K_PID);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::MockFactory;
    use crate::hid::HidColl;

    fn coll() -> HidColl {
        HidColl {
            path: r"\\?\hid#vid_046d&pid_0ad8&col01#7&5c1&0&0001#{...}".into(),
            vid: K_VID,
            pid: K_PID,
            iface: 1,
            caps: crate::hid::HidCaps {
                usage_page: 0xFF03,
                usage: 0x0001,
                input_report_byte_length: 271,
                output_report_byte_length: 271,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// An F2-wrapped HID++ reply: wrapper header, then idx fn|sw data... (long report, like the
    /// real 271-byte one the driver receives).
    fn reply(idx: u8, func: u8, data: &[u8]) -> Vec<u8> {
        let mut r = vec![0u8; (K_PAYLOAD + 2 + data.len()).max(20)];
        r[0] = 0xF2;
        r[1] = 0x00;
        r[K_PAYLOAD] = idx;
        r[K_PAYLOAD + 1] = (func << 4) | K_SW_ID;
        r[K_PAYLOAD + 2..K_PAYLOAD + 2 + data.len()].copy_from_slice(data);
        r
    }

    /// An F2-wrapped HID++ error reply.
    fn error(idx: u8, func: u8, code: u8) -> Vec<u8> {
        let mut r = vec![0u8; 20];
        r[0] = 0xF2;
        r[1] = 0x00;
        r[K_PAYLOAD] = 0xFF;
        r[K_PAYLOAD + 1] = idx;
        r[K_PAYLOAD + 2] = (func << 4) | K_SW_ID;
        r[K_PAYLOAD + 3] = code;
        r
    }

    #[test]
    fn full_exchange_reports_level_and_charging() {
        let fnsw = |f: u8| (f << 4) | K_SW_ID;
        let mut io = MockFactory::new()
            .with_expected_writes(vec![
                {
                    let mut req = K_HEADER.to_vec();
                    req.push(0x00);
                    req.push(fnsw(0));
                    req.extend_from_slice(&[0x01, 0x04]);
                    req
                },
                {
                    let mut req = K_HEADER.to_vec();
                    req.push(0x02);
                    req.push(fnsw(0));
                    req
                },
            ])
            .with_reads(vec![reply(0x00, 0, &[0x02]), reply(0x02, 0, &[41, 40, 1])]);
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        poll_logitech_g735(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "g735:0AD8");
        assert_eq!(ctx.out[0].percent, 41);
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn error_reply_means_headset_off() {
        let fnsw = (0 << 4) | K_SW_ID;
        let mut io = MockFactory::new()
            .with_expected_writes(vec![{
                let mut req = K_HEADER.to_vec();
                req.push(0x00);
                req.push(fnsw);
                req.extend_from_slice(&[0x01, 0x04]);
                req
            }])
            .with_reads(vec![error(0x00, 0, 5)]); // error 5: no such feature
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        poll_logitech_g735(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn no_answer_means_headset_off() {
        let fnsw = (0 << 4) | K_SW_ID;
        let mut io = MockFactory::new().with_expected_writes(vec![{
            let mut req = K_HEADER.to_vec();
            req.push(0x00);
            req.push(fnsw);
            req.extend_from_slice(&[0x01, 0x04]);
            req
        }]);
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        poll_logitech_g735(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
    }
}
