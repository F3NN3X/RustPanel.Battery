//! BEITONG (Betop) KP20 / BTP-KP20 (20BC:5128) and KP40D / BTP-KP40D (20BC:515C) controllers on
//! their 2.4 GHz receivers, XInput mode, plus BTP-KP70A on its "BTP-KP70A XINPUT DONGLE" (20BC:5130,
//! the same request and reply but in plain text, no cipher; while the dongle starts up it shows as
//! 20DD:5130, which does not answer and is left alone).
//! XInput reports the receiver as a wired pad, so the battery is read from the vendor collection
//! (usage page 00FF, usage 0003, 64-byte reports with report ID 02) using the same "get base info"
//! request BEITONG iControl sends when its home page shows the battery.
//!
//! Every byte after the report ID is scrambled in both directions with a fixed nibble cipher:
//!   enc(x) = S[x >> 4] << 4 | ((x & 0x0F) ^ 0x08),  S = 0 A 6 F 1 C 2 9 E 3 7 D 4 B 5 8
//! Zero padding after the payload is sent as plain zeros.
//!   Request (plain): 02 15                       -> on the wire: 02 AD 00 00 ...
//!   Reply   (plain): 02 15 <battery 0..100> 00 <charge state>
//! The KP40D page (kp40d.js, DONGLE_PID 0x515c) sends the same request with the same report ID and
//! config channel and parses the reply the same way, except it keeps only the low nibble of the
//! charge state byte.
//! The receiver answers without iControl's config mode, so no ping or mode change is needed.
//! Other frames on the same collection (02 25 key state, 02 21 sync) only appear while iControl is
//! open and are skipped.
//! Protocol: reverse engineered from BEITONG iControl 1.0.5 (kp20.js, kp40d.js) and USB traffic of a
//! BTP-KP20 receiver; the cipher was confirmed against 32,000+ decoded bytes with no mismatch.
//! The KP40D receiver has not been tested on real hardware.
//! Port of src/drivers/beitong.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x20BC;
const REPORT_ID: u8 = 0x02;
const GET_BASE_INFO: u8 = 0x15; // command 5 (status), sub-command 1 (base info)

const KP20_DONGLE: u16 = 0x5128;
const KP40D_DONGLE: u16 = 0x515C;
const KP70_DONGLE: u16 = 0x5130;

const NIBBLE: [u8; 16] = [0x0, 0xA, 0x6, 0xF, 0x1, 0xC, 0x2, 0x9, 0xE, 0x3, 0x7, 0xD, 0x4, 0xB, 0x5, 0x8];

fn enc(x: u8) -> u8 {
    (NIBBLE[(x >> 4) as usize] << 4) | ((x & 0x0F) ^ 0x08)
}

fn dec(x: u8) -> u8 {
    let mut hi = 0u8;
    for i in 0..16u8 {
        if NIBBLE[i as usize] == (x >> 4) {
            hi = i;
        }
    }
    (hi << 4) | ((x & 0x0F) ^ 0x08)
}

fn receiver_name(pid: u16) -> Option<&'static str> {
    match pid {
        KP20_DONGLE => Some("BEITONG KP20"),
        KP40D_DONGLE => Some("BEITONG KP40D"),
        KP70_DONGLE => Some("BEITONG KP70"),
        _ => None,
    }
}

pub fn poll_beitong(ctx: &mut PollContext) {
    for (vid, pid) in ctx.products(VID) {
        let Some(name) = receiver_name(pid) else { continue };
        for c in ctx.find(vid, pid, |c| {
            c.page() == 0x00FF && c.usage() == 0x0003 && c.out_len() >= 3 && c.in_len() >= 5
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let plain = pid == KP70_DONGLE;
            d.flush();
            if !d.write(&[REPORT_ID, if plain { GET_BASE_INFO } else { enc(GET_BASE_INFO) }], 500) {
                continue;
            }
            let mut r = Vec::new();
            let mut found = false;
            let end = now_ms() + 800;
            while !found && now_ms() < end {
                if d.read(&mut r, 200) < 5 {
                    continue;
                }
                let dec1 = if plain { r[1] } else { dec(r[1]) };
                found = r[0] == REPORT_ID && dec1 == GET_BASE_INFO &&
                    // not our request read back
                    (!plain || r[2..].iter().any(|&b| b != 0));
            }
            if !found {
                continue;
            }
            let level = if plain { r[2] } else { dec(r[2]) } as i32;
            if level > 100 {
                continue;
            }
            let mut s = DeviceStatus::default();
            s.key = format!("beitong:{}", hex4(pid));
            s.name = name.into();
            s.kind = DeviceKind::Gamepad;
            s.via = "2.4 GHz receiver".into();
            s.percent = level;
            let mut charge = if plain { r[4] } else { dec(r[4]) };
            if pid == KP40D_DONGLE || plain {
                charge &= 0x0F; // kp40d.js masks the state to its low nibble
            }
            s.charging = charge == 1;
            ctx.add(s, vid, pid);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn coll(pid: u16) -> HidColl {
        HidColl {
            vid: VID, pid, iface: 2, path: format!("beitong-{pid:04X}"),
            caps: HidCaps { usage_page: 0x00FF, usage: 0x0003,
                input_report_byte_length: 64, output_report_byte_length: 64, ..Default::default() },
            ..Default::default()
        }
    }

    /// A scrambled reply: every byte after the report ID runs through enc.
    fn scrambled_reply(cmd: u8, level: u8, charge: u8) -> Vec<u8> {
        vec![REPORT_ID, enc(cmd), enc(level), enc(0), enc(charge), enc(0)]
    }

    #[test]
    fn cipher_round_trips() {
        for x in 0..=255u8 {
            assert_eq!(dec(enc(x)), x, "cipher round trip for {x:#04x}");
        }
        // The documented example: plain 15 -> on the wire AD.
        assert_eq!(enc(GET_BASE_INFO), 0xAD);
    }

    #[test]
    fn kp20_happy_path() {
        let mut io = MockFactory::new().with_reads(vec![scrambled_reply(GET_BASE_INFO, 75, 1)]);
        let mut ctx = test_ctx(coll(KP20_DONGLE), &mut io);
        poll_beitong(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "beitong:5128");
        assert_eq!(s.name, "BEITONG KP20");
        assert_eq!(s.kind, DeviceKind::Gamepad);
        assert_eq!(s.percent, 75);
        assert!(s.charging);
        assert!(ctx.is_claimed(VID, KP20_DONGLE));
        assert_eq!(io.writes()[0], vec![REPORT_ID, enc(GET_BASE_INFO)], "scrambled request");
    }

    #[test]
    fn kp70_is_plain_text() {
        // Plain reply, and at least one non-zero byte after the command (not our request read back).
        let mut io = MockFactory::new().with_reads(vec![vec![REPORT_ID, GET_BASE_INFO, 42, 0, 1, 0]]);
        let mut ctx = test_ctx(coll(KP70_DONGLE), &mut io);
        poll_beitong(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].name, "BEITONG KP70");
        assert_eq!(ctx.out[0].percent, 42);
        assert!(ctx.out[0].charging);
        assert_eq!(io.writes()[0], vec![REPORT_ID, GET_BASE_INFO], "plain request");
    }

    #[test]
    fn kp40d_keeps_only_the_low_nibble_of_the_charge_state() {
        // Charge state 0x11: the high nibble is ignored, 1 = charging.
        let mut io = MockFactory::new().with_reads(vec![scrambled_reply(GET_BASE_INFO, 60, 0x11)]);
        let mut ctx = test_ctx(coll(KP40D_DONGLE), &mut io);
        poll_beitong(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].name, "BEITONG KP40D");
        assert_eq!(ctx.out[0].percent, 60);
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn level_out_of_range_is_skipped() {
        let mut io = MockFactory::new().with_reads(vec![scrambled_reply(GET_BASE_INFO, 101, 0)]);
        let mut ctx = test_ctx(coll(KP20_DONGLE), &mut io);
        poll_beitong(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, KP20_DONGLE));
    }

    #[test]
    fn our_request_read_back_is_skipped() {
        // KP70: a reply that is just the request echoed back (all zeros after the command).
        let mut io = MockFactory::new().with_reads(vec![vec![REPORT_ID, GET_BASE_INFO, 0, 0, 0, 0]]);
        let mut ctx = test_ctx(coll(KP70_DONGLE), &mut io);
        poll_beitong(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn wrong_report_id_is_skipped() {
        let mut r = scrambled_reply(GET_BASE_INFO, 75, 0);
        r[0] = 0x03; // wrong report id
        let mut io = MockFactory::new().with_reads(vec![r]);
        let mut ctx = test_ctx(coll(KP20_DONGLE), &mut io);
        poll_beitong(&mut ctx);
        assert!(ctx.out.is_empty());
    }
}