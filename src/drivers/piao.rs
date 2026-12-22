//! IPI PIAO / PIAO-2.4G wireless mouse (and its wired siblings) on vendor 372E:
//!  * 372E:1014  PIAO-2.4G wireless receiver (product "IPI_PIAO", wireless),
//!  * 372E:1015 / 1028 / 1056  IPI PIAO wired.
//! The protocol is the same feature-report family as EWEADN's "beiying" SDK that eweadn.rs
//! implements, confirmed both by capture on real hardware and by IPI's official web driver at
//! https://shan.ipigame.cn/devices (app-Cn5AWPhI.js device table): product_name "IPI_PIAO",
//! vendor_id 14126 (0x372E), product_id 4116 (0x1014), report_id_tx 3, send_payload_length 63,
//! type_protocol "ms_pix_v1", type_channel "feature_report", type_connection "wireless".
//! Requests are 64-byte feature reports, report id 3, usage page FF00 / usage 1:
//!   request  [03][sum][50][00][00][cmd][sub][00 ...]  sum = sum of bytes 1..63 & 0xFF
//!   reply    [03][50][status][len][00][cmd_echo][sub_echo][data ...]
//!            status 0 = OK, 2 = mouse asleep/link idle. Unlike EWEADN (where byte 5 is the
//!            sub), PIAO echoes the command at byte 5 and the sub at byte 6, so the battery
//!            value starts at byte 7.
//!   47 00 (checkWirelessOnline): data[0] != 0 means the receiver link is alive.
//!   4F 81 (getBasics): data[0] bit 7 = charging, bits 0-6 = battery percent. Confirmed after
//!   the vendor's 2026-11 firmware update: raw 0xE4 (228) is shown by the official driver as
//!   "100% + charging", i.e. 0x80 flag + 100 percent. While the mouse sleeps this answers
//!   status=2 with no data.
//! Only these read commands are sent; nothing is written to the mouse configuration.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidIo, PollContext};
use crate::win::sleep_ms;

const VID: u16 = 0x372E;
const REPORT_ID: u8 = 0x03;
const LEN: usize = 64;

/// True when `pid` is one of the PIAO ids; `wireless` set for the 1014 receiver.
fn is_piao(pid: u16, wireless: &mut bool) -> bool {
    match pid {
        0x1014 => { *wireless = true; true }   // PIAO-2.4G receiver
        0x1015 | 0x1028 | 0x1056 => { *wireless = false; true }  // wired
        _ => false,
    }
}

/// Build the 64-byte request frame and fill `data` from the accepted reply. PIAO's radio wakes
/// on any feature query; a sleeping mouse needs a few frames before it answers getBasics, so
/// retry a bit longer and poke the link command in between.
fn query(d: &mut dyn HidIo, cmd: u8, sub: u8, data: &mut Vec<u8>) -> bool {
    let mut req = vec![0u8; LEN];
    req[0] = REPORT_ID;
    req[2] = 0x50;  // CMD_TYPE
    req[5] = cmd;
    req[6] = sub;
    let sum: u8 = req[1..].iter().map(|&b| b as u16).sum::<u16>() as u8;
    req[1] = sum;
    if !d.set_feature(&req) { return false; }
    for attempt in 0..6 {
        if attempt == 3 && cmd == 0x4F {
            // Poke the link to wake the mouse.
            let mut wake = vec![0u8; LEN];
            wake[0] = REPORT_ID;
            wake[2] = 0x50;
            wake[5] = 0x47;
            wake[6] = 0x00;
            let s2: u8 = wake[1..].iter().map(|&b| b as u16).sum::<u16>() as u8;
            wake[1] = s2;
            let _ = d.set_feature(&wake);
        }
        sleep_ms(120);
        let mut reply = Vec::new();
        if !d.get_feature(REPORT_ID, &mut reply) || reply.len() < 8 { continue; }
        if reply[0] != REPORT_ID { continue; }
        if reply[2] != 0 || reply[4] != 0 { continue; }
        // PIAO uses two reply layouts, both seen on real hardware / in IPI's web driver:
        //   link/status frame (47 00): [03][50][00][len][00][cmd][sub][data ...]
        //   value frame   (4F 81):     [03][50][00][len][00][sub ...][data ...]
        // EWEADN echoes the full sub at byte 5. Accept whichever lines up. The 47 00 link frame
        // echoes only the command at byte 5 (byte 6 is a counter), so accept byte 5 == cmd on
        // its own; data follows at byte 7.
        let offset = if reply[5] == cmd {
            7
        } else if reply[5] == sub || reply[5] == (sub & 0x0F) || reply[5] == (sub & 0x7F) {
            6  // sub echoed (possibly low byte)
        } else {
            0
        };
        if offset == 0 { continue; }
        let len = reply[3] as usize;
        if len == 0 || offset + len > reply.len() { continue; }
        data.clear();
        data.extend_from_slice(&reply[offset..offset + len]);
        return true;
    }
    false
}

pub fn poll_piao(ctx: &mut PollContext) {
    for (vid, pid) in ctx.products(VID) {
        let mut wireless = false;
        if !is_piao(pid, &mut wireless) { continue; }  // other 372E products have their own drivers
        for c in ctx.find(vid, pid, |c| c.page() == 0xFF00 && c.usage() == 1 && c.feat_len() == LEN as u16) {
            let Some(mut d) = ctx.open_feature_only(&c) else { continue };
            let mut s = DeviceStatus::default();
            s.key = format!("piao:{}:{}", hex4(vid), hex4(pid));
            s.name = "IPI PIAO wireless mouse".into();
            s.kind = DeviceKind::Mouse;
            s.via = if wireless { "2.4 GHz receiver" } else { "USB cable" }.into();
            s.grace_sec = 600;
            let mut data = Vec::new();
            if wireless {
                if !query(d.as_mut(), 0x47, 0x00, &mut data) { continue; }
                if data.is_empty() || data[0] == 0 {  // mouse off or asleep
                    s.connected = false;
                    ctx.add(s, vid, pid);
                    break;
                }
            }
            if !query(d.as_mut(), 0x4F, 0x81, &mut data) || data.is_empty() {
                // Receiver is linked but the mouse is asleep (getBasics answers status=2).
                // Keep the device visible as asleep so it is recognised and its last level can
                // be retained.
                s.percent = -1;
                s.asleep = true;
                ctx.add(s, vid, pid);
                break;
            }
            // Vendor firmware update confirmed the decode: bit 7 = charging, bits 0-6 = percent.
            // Raw 0xE4 => 100% + charging (official driver shows exactly that).
            let level = (data[0] & 0x7F) as i32;
            if level > 100 { continue; }
            s.percent = level;
            s.charging = (data[0] & 0x80) != 0;
            s.full = if s.charging && level >= 100 { 1 } else { 0 };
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
            path: format!("piao-{pid:04X}"),
            vid: VID,
            pid,
            caps: HidCaps {
                usage_page: 0xFF00,
                usage: 1,
                feature_report_byte_length: LEN as u16,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A PIAO reply: [03][50][status][len][00][echo][data ...]. The echo byte decides the data
    /// offset: a cmd echo (0x47) frames data at byte 7, a sub echo (0x81) at byte 6.
    fn reply(status: u8, echo: u8, data: &[u8]) -> Vec<u8> {
        let mut r = vec![0u8; 16];
        r[0] = REPORT_ID;
        r[1] = 0x50;
        r[2] = status;
        r[3] = data.len() as u8;
        r[5] = echo;
        let start = if echo == 0x47 { 7 } else { 6 };
        r[start..start + data.len()].copy_from_slice(data);
        r
    }

    #[test]
    fn wireless_receiver_checks_link_then_reads() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0, 0x47, &[0x01]),   // 47 00 link frame, cmd echoed at byte 5
            reply(0, 0x81, &[0x80 | 73]),  // value frame: 73% + charging
        ]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0x1014), &mut io);
        poll_piao(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "piao:372E:1014");
        assert_eq!(s.name, "IPI PIAO wireless mouse");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 73);
        assert!(s.charging && s.grace_sec == 600 && s.full == 0);
        assert!(ctx.is_claimed(VID, 0x1014));
        let writes = probe.writes();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0][5], 0x47);
        assert_eq!(writes[0][6], 0x00);
        assert_eq!(writes[1][5], 0x4F);
        assert_eq!(writes[1][6], 0x81);
        for w in &writes {
            assert_eq!(w.len(), LEN);
            assert_eq!(w[0], REPORT_ID);
            assert_eq!(w[1], w[2..].iter().map(|&b| b as u16).sum::<u16>() as u8);
        }
    }

    #[test]
    fn wired_siblings_skip_the_link_check() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0, 0x81, &[50]),  // no 0x80 flag: 50%, not charging
        ]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0x1056), &mut io);
        poll_piao(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].via, "USB cable");
        assert_eq!(ctx.out[0].percent, 50);
        assert!(!ctx.out[0].charging);
        // Only the getBasics frame: wired models are never asked about the link.
        assert_eq!(probe.writes().len(), 1);
        assert_eq!(probe.writes()[0][5], 0x4F);
    }

    #[test]
    fn sleeping_mouse_stays_visible_asleep() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0, 0x47, &[0x01]),  // link alive ...
            // ... but getBasics answers with no data (status 2, asleep):
            {
                let mut r = vec![0u8; 16];
                r[0] = REPORT_ID;
                r[1] = 0x50;
                r[2] = 2;
                r[3] = 0;  // len 0
                r[5] = 0x81;
                r
            },
        ]);
        let mut ctx = test_ctx(collection(0x1014), &mut io);
        poll_piao(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.percent, -1);
        assert!(s.asleep && s.connected);
    }

    #[test]
    fn off_receiver_is_listed_disconnected() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0, 0x47, &[0x00]),  // link dead
        ]);
        let mut ctx = test_ctx(collection(0x1014), &mut io);
        poll_piao(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
    }

    #[test]
    fn value_frame_with_sub_echo_at_byte_5_is_accepted() {
        // The value layout accepts the sub echoed at byte 5 (data then starts at byte 6).
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0, 0x81, &[88]),
        ]);
        let mut ctx = test_ctx(collection(0x1015), &mut io);
        poll_piao(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 88);
        assert_eq!(ctx.out[0].via, "USB cable");
    }

    #[test]
    fn full_charge_sets_the_full_flag() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            reply(0, 0x81, &[0xE4]),  // raw 228 = 0x80 flag + 100 percent
        ]);
        let mut ctx = test_ctx(collection(0x1015), &mut io);
        poll_piao(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 100);
        assert!(ctx.out[0].charging);
        assert_eq!(ctx.out[0].full, 1);
    }

    #[test]
    fn other_372e_products_are_not_piao() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(0x2000), &mut io);
        poll_piao(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}