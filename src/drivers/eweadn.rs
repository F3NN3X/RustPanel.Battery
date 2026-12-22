//! EWEADN (前行者) S7 / S9 series mice on EWEADN's own vendor id 372E, plus the Royal Kludge M3
//! and MACHENIKE L9 X1 on the same BeiYing protocol:
//!  * 372E:1026 / 1033 / 103D / 1055  "Gaming 2.4G" receiver shared by the S9 Pro / Ultra /
//!    Max / Ultra+ (103D also used by S7 Max / Pro / Ultra),
//!  * 372E:1029 / 1027 / 105E / 108D  the same mice on their USB cables,
//!  * 372E:1019 / 102A  RK M3 on its 2.4 GHz dongle / USB cable,
//!  * 372E:101F / 1020 / 104F  MACHENIKE L9 X1 8K on its receiver / cables.
//! Requests are 64-byte feature reports with report id 3 (usage page FF00, interface 2), read
//! back with GetFeature about 100 ms later (receiveDelay 100, up to 3 reads):
//!   request  [03][sum][50][len][sn][cmd][sub][00 ...]  sum = sum of bytes 1..63 & 0xFF
//!   reply    [03][50][ack][len][sn][data ...]          ack 0 = OK, data starts at byte 6
//!   47 00 (checkWirelessOnline): data[0] = 1 when the mouse is linked to the receiver.
//!   4F 81 (getBasics): data[0] bit 7 = charging, bits 0-6 = battery percent.
//! The RK / MACHENIKE variant sends sequence number 2 in byte 4 (EWEADN sends 0), waits 200 ms
//! on the first read and accepts the reply only when byte 5 is 1; the reply echoes the sequence
//! number in byte 4. Only these two read commands are sent; nothing is written to the mouse's
//! settings. Hardware-tested on an S9 Pro 8K receiver (372E:1026, firmware v1052): 4F 81
//! returned 5D (93%).
//! Protocol: EWEADN's official web driver (new-hub.eweadn.cn, main.*.js device table with
//! solutionRovider "beiying", hidReportId 3; sdk-mouse-beiying / vendor-bytech chunks), RK's web
//! driver (drive.rkgaming.com, assets/index-*.js, protocolType BeiYing) and BrimDeck
//! (Brands/Eweadn.cs) for the MACHENIKE ids.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidIo, PollContext};
use crate::win::sleep_ms;

const VID: u16 = 0x372E;
const REPORT_ID: u8 = 0x03;

struct Model {
    pid: u16,
    name: &'static str,
    via: &'static str,
    /// Ask 47 00 first (receivers that report whether the mouse is linked).
    link_check: bool,
    /// RK's variant: sequence number 2, reply byte 5 must be 1, "rk:" / "machenike:" key.
    rk: bool,
}

const MODELS: [Model; 13] = [
    Model { pid: 0x1026, name: "EWEADN wireless mouse", via: "2.4 GHz receiver", link_check: true, rk: false },
    Model { pid: 0x1033, name: "EWEADN wireless mouse", via: "2.4 GHz receiver", link_check: true, rk: false },
    Model { pid: 0x103D, name: "EWEADN wireless mouse", via: "2.4 GHz receiver", link_check: true, rk: false },
    Model { pid: 0x1055, name: "EWEADN wireless mouse", via: "2.4 GHz receiver", link_check: true, rk: false },
    Model { pid: 0x1027, name: "EWEADN S9 Ultra", via: "USB cable", link_check: false, rk: false },
    Model { pid: 0x1029, name: "EWEADN S9 Pro", via: "USB cable", link_check: false, rk: false },
    Model { pid: 0x105E, name: "EWEADN S9 Max", via: "USB cable", link_check: false, rk: false },
    Model { pid: 0x108D, name: "EWEADN S9 Ultra+", via: "USB cable", link_check: false, rk: false },
    Model { pid: 0x1019, name: "RK M3", via: "2.4 GHz receiver", link_check: false, rk: true },
    Model { pid: 0x102A, name: "RK M3", via: "USB cable", link_check: false, rk: true },
    // MACHENIKE L9 X1 8K: the RK variant (sequence number 2) on its receiver 101F and cables
    // 1020 / 104F (BrimDeck, Brands/Eweadn.cs). Untested here.
    Model { pid: 0x101F, name: "MACHENIKE L9 X1", via: "2.4 GHz receiver", link_check: false, rk: true },
    Model { pid: 0x1020, name: "MACHENIKE L9 X1", via: "USB cable", link_check: false, rk: true },
    Model { pid: 0x104F, name: "MACHENIKE L9 X1", via: "USB cable", link_check: false, rk: true },
];

fn find_model(pid: u16) -> Option<&'static Model> {
    MODELS.iter().find(|m| m.pid == pid)
}

/// Build the 64-byte request frame (report id, checksum, CMD_TYPE 0x50, sn, cmd, sub) and fill
/// `data` from the accepted reply.
fn query(d: &mut dyn HidIo, m: &Model, cmd: u8, sub: u8, data: &mut Vec<u8>) -> bool {
    let sn: u8 = if m.rk { 0x02 } else { 0x00 };
    let mut req = vec![0u8; 64];
    req[0] = REPORT_ID;
    req[2] = 0x50;  // CMD_TYPE
    req[4] = sn;
    req[5] = cmd;
    req[6] = sub;
    let sum: u8 = req[1..].iter().map(|&b| b as u16).sum::<u16>() as u8;
    req[1] = sum;
    if !d.set_feature(&req) { return false; }
    for attempt in 0..3 {
        // RK waits 200 ms on the first read; an earlier read can return the previous reply.
        sleep_ms(if m.rk && attempt == 0 { 200 } else { 100 });
        let mut reply = Vec::new();
        if !d.get_feature(REPORT_ID, &mut reply) || reply.len() < 8 || reply[0] != REPORT_ID { continue; }
        if reply[2] != 0 || reply[4] != sn { continue; }  // ack must be 0, reply to this request
        if m.rk && reply[5] != 1 { continue; }            // RK: the mouse did not answer
        let len = reply[3] as usize;
        if len == 0 || 6 + len > reply.len() { continue; }
        data.clear();
        data.extend_from_slice(&reply[6..6 + len]);
        return true;
    }
    false
}

pub fn poll_eweadn(ctx: &mut PollContext) {
    for (vid, pid) in ctx.products(VID) {
        let Some(m) = find_model(pid) else { continue };  // other 372E products are not this protocol
        for c in ctx.find(vid, pid, |c| c.page() == 0xFF00 && c.usage() == 1 && c.feat_len() == 64) {
            let Some(mut d) = ctx.open_feature_only(&c) else { continue };
            let mut s = DeviceStatus::default();
            s.key = if m.rk {
                let brand = if pid == 0x1019 || pid == 0x102A { "rk" } else { "machenike" };
                ctx.stable_key(format!("{}:{}", brand, hex4(pid)))
            } else {
                // EWEADN keeps its saved keys.
                format!("eweadn:{}", c.path)
            };
            s.name = m.name.into();
            s.kind = DeviceKind::Mouse;
            s.via = m.via.into();
            s.grace_sec = 600;
            let mut data = Vec::new();
            if m.link_check {
                if !query(d.as_mut(), m, 0x47, 0x00, &mut data) { continue; }
                if data[0] != 1 {  // receiver present, mouse off or out of range
                    s.connected = false;
                    ctx.add(s, vid, pid);
                    break;
                }
            }
            if !query(d.as_mut(), m, 0x4F, 0x81, &mut data) { continue; }
            let level = (data[0] & 0x7F) as i32;
            if level > 100 { continue; }
            s.percent = level;
            s.charging = (data[0] & 0x80) != 0;
            ctx.add(s, vid, pid);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection(pid: u16) -> HidColl {
        HidColl {
            path: format!("eweadn-{pid:04X}"),
            vid: VID,
            pid,
            caps: HidCaps {
                usage_page: 0xFF00,
                usage: 1,
                feature_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// An accepted reply frame: [03][50][ack][len][sn][data ...].
    fn reply(sn: u8, b5: u8, data: &[u8]) -> Vec<u8> {
        let mut r = vec![0u8; 16];
        r[0] = REPORT_ID;
        r[1] = 0x50;
        r[2] = 0;
        r[3] = data.len() as u8;
        r[4] = sn;
        r[5] = b5;
        r[6..6 + data.len()].copy_from_slice(data);
        r
    }

    #[test]
    fn eweadn_receiver_checks_link_then_reads() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0x00, 0x00, &[0x01]),          // 47 00: linked
            reply(0x00, 0x00, &[0xBE]),          // 4F 81: 62% + charging (0x80 | 62)
        ]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0x1026), &mut io);
        poll_eweadn(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "eweadn:eweadn-1026");  // EWEADN keeps path-based keys
        assert_eq!(s.name, "EWEADN wireless mouse");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 62);
        assert!(s.charging && s.grace_sec == 600);
        assert!(ctx.is_claimed(VID, 0x1026));
        // Two feature writes: 47 00 then 4F 81, both with the right frame layout.
        let writes = probe.writes();
        assert_eq!(writes.len(), 2);
        for (w, (cmd, sub)) in writes.iter().zip([(0x47u8, 0x00u8), (0x4Fu8, 0x81u8)]) {
            assert_eq!(w.len(), 64);
            assert_eq!(w[0], REPORT_ID);
            assert_eq!(w[1], (w[2..].iter().map(|&b| b as u16).sum::<u16>() as u8));
            assert_eq!(w[2], 0x50);
            assert_eq!(w[4], 0x00);  // EWEADN sn 0
            assert_eq!(w[5], cmd);
            assert_eq!(w[6], sub);
            assert!(w[7..].iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn rk_variant_uses_sequence_2_and_stable_key() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0x02, 0x01, &[0x5A]),  // RK: byte 5 must be 1; 90%, not charging
        ]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0x1019), &mut io);
        poll_eweadn(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "rk:1019");  // no link check for the RK variant
        assert_eq!(s.name, "RK M3");
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 90);
        assert!(!s.charging);
        let w = &probe.writes()[0];
        assert_eq!(w[4], 0x02);  // RK sequence number
        assert_eq!(w[5], 0x4F);
        assert_eq!(w[6], 0x81);
    }

    #[test]
    fn machenike_cable_uses_machenike_key() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0x02, 0x01, &[0x80 | 100]),  // 100% + charging
        ]);
        let mut ctx = test_ctx(collection(0x104F), &mut io);
        poll_eweadn(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "machenike:104F");
        assert_eq!(ctx.out[0].name, "MACHENIKE L9 X1");
        assert_eq!(ctx.out[0].via, "USB cable");
        assert_eq!(ctx.out[0].percent, 100);
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn unlinked_receiver_is_listed_disconnected() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0x00, 0x00, &[0x00]),  // 47 00: not linked
        ]);
        let mut ctx = test_ctx(collection(0x1026), &mut io);
        poll_eweadn(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn stale_or_foreign_reply_is_retried_and_then_skipped() {
        // Replies that fail the gates (wrong sn, byte 5 != 1 for RK, len 0) are never accepted,
        // so after 3 attempts per command the device is simply not reported.
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0x01, 0x00, &[0x01]),  // wrong sn (EWEADN expects 0)
            reply(0x00, 0x00, &[]),      // len 0
            reply(0x00, 0x00, &[0x01]),  // ok link ...
            reply(0x00, 0x00, &[0xFF]),  // 255% is rejected
        ]);
        let mut ctx = test_ctx(collection(0x1026), &mut io);
        poll_eweadn(&mut ctx);
        // First query burns the two bad replies plus the good one; the second query's 255 fails,
        // so nothing is reported.
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, 0x1026));
    }

    #[test]
    fn other_372e_products_are_not_this_protocol() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(0x9999), &mut io);
        poll_eweadn(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}