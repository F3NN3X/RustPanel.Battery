//! Receivers shared by several vendor families, ported from src/drivers/ajazz_aula_receivers.cpp:
//!  * AJAZZ AJ200 / AJ200P "NL AI" mice (VID 363C) on their 2.4 GHz receivers. Protocol as documented
//!    by OpenMouse mouse-protocol (AGPL-3.0, docs/ajazz-aj200p.md and src/ajazz/aj200p.ts;
//!    hardware-checked there on the ED1C receiver only). Vendor collection FFA0:0002, 128-byte
//!    input and output reports:
//!      request  0B 13 00 ...                13 = read identity and battery
//!      reply    0A|0B 13 LEN 00 <payload>   00 = ok; payload [13] charging, [14] level %,
//!                                           [16] 1 = wireless
//!  * AJAZZ AK820 MAX, AULA F87 Pro V2C and other keyboards on the SONiX 2.4 GHz receiver
//!    0C45:FEFC. Protocol as documented by HaloBattery (MIT, providers/aula.py: recovered from
//!    AULA HUB and confirmed on an F87 Pro V2C on this receiver). Vendor collection FF80:0001,
//!    33-byte reports (report ID 0 + 32 bytes):
//!      request  AA 10 00 ...
//!      reply    55 10 .. ... LL ...     LL (byte 25 of the 32) = level 1..100
//!    No charging state. A keyboard that is off or asleep does not answer; it is then not listed
//!    (the app keeps the last level, dimmed).
//!  * AULA F99 MAX on the shared 05AC:024F 2.4 GHz dongle. The receiver id is the same as the SONiX
//!    keyboards in sonix.rs, but this keyboard answers a different AULA HUB query and ignores the
//!    SONiX `20 01` request. Protocol from MyFinder (Rpbattery, issue #1158, captured on an
//!    F99 MAX: product string "F99 MAX Dongle", interface 3, 33-byte reports, firmware reports
//!    itself as 0C45:800A). Vendor collection FF60:0061, two exchanges:
//!      request  00 AA 10 18 00 00 00 00 ...   reply 55 10 18 00 ... 45 0C 0A 80 ... LL CH ...
//!      request  00 AA 10 18 18 00 00 01 ...   reply 55 10 18 18 18 00 00 01 ...
//!    LL = byte 25 of the 32-byte payload (1..100), CH = byte 26 (1 = charging). The identity bytes
//!    45 0C 0A 80 tell this firmware apart from a SONiX reply. Runs before poll_sonix, which shares
//!    the vendor id, and only for the exact F99 MAX product string so the other dongles on
//!    05AC:024F keep the SONiX driver.
//!  * VGN Dragonfly Turbo mice on their 2.4 GHz receivers (VID 391D, VGN HUB's "kc2" family).
//!    Protocol from MyFinder (Rpbattery, engine/providers/vgn_kc2.py, from VGN HUB's driver), as
//!    ported in VGN HUB. Vendor collection FFC1:0001, numbered 64-byte reports:
//!      request  B3 06 00 ...      device info (read only)
//!      reply    B4 06 ... [20]    bits 0..6 = level %, 0 = asleep. No charging state.
//!    Runs before the VGN client driver, which shares the vendor id. Untested here.
//!
//! The C++ AskHid helper (ask.h) is folded in as [`ask_hid`]: flush, write, then hand each input
//! report that arrives before the deadline to `accept` until it returns true.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, hid_product, HidIo, PollContext};
use crate::win::now_ms;

/// One request / reply exchange (C++ `AskHid`): writes `req` (report ID first) and hands each input
/// report that arrives before the deadline to `accept` until it returns true. False on a failed
/// write or when nothing was accepted in time.
fn ask_hid(d: &mut dyn HidIo, req: &[u8], timeout_ms: u64, mut accept: impl FnMut(&[u8]) -> bool) -> bool {
    d.flush();
    if !d.write(req, 500) { return false; }
    let end = now_ms() + timeout_ms;
    let mut r = Vec::new();
    loop {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 { return false; }
        r.clear();
        if d.read(&mut r, left as u32) < 0 { return false; }
        if accept(&r) { return true; }
    }
}

/// A request of `len` bytes: `head` followed by zeros (C++ `HidFrame`).
fn hid_frame(head: &[u8], len: usize) -> Vec<u8> {
    let mut f = head.to_vec();
    f.resize(len.max(head.len()), 0);
    f
}

// AJAZZ AJ200 / AJ200P "NL AI" mice on their 2.4 GHz receivers (VID 363C, e.g. 363C:ED0A).
pub fn poll_ajazz_aj200p(ctx: &mut PollContext) {
    const VID: u16 = 0x363C;
    const RECEIVERS: [u16; 14] = [0xED00, 0xED05, 0xED08, 0xED0A, 0xED0C, 0xED1C, 0xED1E, 0xED26,
                                  0xFC08, 0xFC0A, 0xFC0C, 0xFC1C, 0xFC1E, 0xFC26];
    for &pid in &RECEIVERS {
        if ctx.is_claimed(VID, pid) { continue; }
        let colls = ctx.find(VID, pid, |c| {
            c.page() == 0xFFA0 && c.usage() == 0x0002 && c.in_len() == 128 && c.out_len() == 128
        });
        if colls.is_empty() { continue; }
        let mut s = DeviceStatus::default();
        s.key = format!("aj200p:{}", hex4(pid));
        s.name = hid_product(&colls[0]);
        if s.name.is_empty() { s.name = "AJAZZ AJ200 mouse".into(); }
        s.kind = DeviceKind::Mouse;
        s.via = "2.4 GHz receiver".into();
        s.grace_sec = 1800;
        s.connected = false;
        for c in &colls {
            let Some(mut d) = ctx.open(c) else { continue };
            let done = ask_hid(d.as_mut(), &[0x0B, 0x13, 0x00], 500, |r| {
                if r.len() < 21 || (r[0] != 0x0A && r[0] != 0x0B) || r[1] != 0x13 || r[2] < 18 || r[3] != 0 {
                    return false;
                }
                if r[18] < 1 || r[18] > 100 { return false; }
                s.percent = r[18] as i32;
                s.charging = r[20] != 1 && r[17] == 1;
                s.connected = true;
                true
            });
            if done { break; }
        }
        ctx.add(s, VID, pid);
    }
}

// SONiX 2.4 GHz receiver 0C45:FEFC (AJAZZ AK820 MAX, AULA F87 Pro V2C and other keyboards).
pub fn poll_sonix_fefc(ctx: &mut PollContext) {
    const VID: u16 = 0x0C45;
    const PID: u16 = 0xFEFC;
    if ctx.is_claimed(VID, PID) { return; }
    let colls = ctx.find(VID, PID, |c| {
        c.page() == 0xFF80 && c.usage() == 0x0001 && c.in_len() == 33 && c.out_len() == 33
    });
    for c in &colls {
        let Some(mut d) = ctx.open(c) else { continue };
        let mut level = -1i32;
        let mut got = false;
        for _ in 0..2 {
            let accept = |r: &[u8]| -> bool {
                if r.len() <= 25 || r[0] != 0x55 || r[1] != 0x10 || r[25] < 1 || r[25] > 100 { return false; }
                level = r[25] as i32;
                true
            };
            if ask_hid(d.as_mut(), &[0x00, 0xAA, 0x10], 750, accept) { got = true; break; }
        }
        if !got { continue; }
        let mut s = DeviceStatus::default();
        s.key = "aula-hub:fefc".into();
        let name = hid_product(c);
        let lower = name.to_lowercase();
        let generic = name.is_empty() || lower.contains("2.4g") || lower.contains("dongle") || lower.contains("receiver");
        s.name = if generic { "Wireless keyboard".into() } else { name };
        s.kind = DeviceKind::Keyboard;
        s.via = "2.4 GHz receiver".into();
        s.percent = level;
        s.grace_sec = 1800;
        ctx.add(s, VID, PID);
        return;
    }
}

// AULA F99 MAX on the shared 05AC:024F 2.4 GHz dongle; runs before poll_sonix.
fn query_aula_f99max(d: &mut dyn HidIo, level: &mut i32, charging: &mut bool) -> bool {
    let got_battery = ask_hid(d, &hid_frame(&[0x00, 0xAA, 0x10, 0x18, 0x00, 0x00, 0x00, 0x00], 33), 750, |r| {
        if r.len() != 32 || r[0] != 0x55 || r[1] != 0x10 || r[2] != 0x18 || r[3] != 0x00 { return false; }
        if r[12] != 0x45 || r[13] != 0x0C || r[14] != 0x0A || r[15] != 0x80 { return false; }
        if r[25] < 1 || r[25] > 100 || r[26] > 1 { return false; }
        *level = r[25] as i32;
        *charging = r[26] == 1;
        true
    });
    if !got_battery { return false; }
    ask_hid(d, &hid_frame(&[0x00, 0xAA, 0x10, 0x18, 0x18, 0x00, 0x00, 0x01], 33), 750, |r| {
        r.len() == 32 && r[0] == 0x55 && r[1] == 0x10 && r[2] == 0x18 && r[3] == 0x18 &&
            r[4] == 0x00 && r[5] == 0x00 && r[6] == 0x01
    })
}

pub fn poll_aula_f99max(ctx: &mut PollContext) {
    const VID: u16 = 0x05AC;
    const PID: u16 = 0x024F;
    if ctx.is_claimed(VID, PID) { return; }
    let colls = ctx.find(VID, PID, |c| {
        c.iface == 3 && c.page() == 0xFF60 && c.usage() == 0x0061 && c.in_len() == 33 && c.out_len() == 33
    });
    for c in &colls {
        let product = hid_product(c);
        if product.to_lowercase() != "f99 max dongle" { continue; }
        let Some(mut d) = ctx.open(c) else { continue };
        let mut level = -1i32;
        let mut charging = false;
        // The keyboard only answers while it is awake on 2.4 GHz; the first request can go unanswered
        // while the link wakes up, so the whole two-frame exchange is retried once.
        if !query_aula_f99max(d.as_mut(), &mut level, &mut charging) &&
           !query_aula_f99max(d.as_mut(), &mut level, &mut charging) { continue; }
        let mut s = DeviceStatus::default();
        s.key = format!("aula-f99max:{}:{}", hex4(VID), hex4(PID));
        s.name = "AULA F99 MAX".into();
        s.kind = DeviceKind::Keyboard;
        s.via = "2.4 GHz receiver".into();
        s.percent = level;
        s.charging = charging;
        s.grace_sec = 1800;
        ctx.add(s, VID, PID);
        return;
    }
}

// VGN Dragonfly Turbo mice on their 2.4 GHz receivers (VID 391D); runs before the VGN client driver.
pub fn poll_vgn_turbo(ctx: &mut PollContext) {
    const VID: u16 = 0x391D;
    const MICE: [(u16, &str); 9] = [
        (0x1A20, "VGN Dragonfly 3 Turbo"),
        (0x1A21, "VGN Dragonfly 3 Turbo+"),
        (0x1A22, "VGN Dragonfly F1 V5 Turbo"),
        (0x1A23, "VGN Dragonfly F1 V5 Turbo+"),
        (0x1A35, "VGN Dragonfly 3 MINI Turbo"),
        (0x1A36, "VGN Dragonfly 3 MINI Turbo+"),
        (0x1A3B, "VGN Dragonfly F1 V5 Air Turbo"),
        (0x1A3C, "VGN Dragonfly F1 V5 Air Turbo+"),
        (0x1A3E, "VGN Dragonfly 3 RT+"),
    ];
    for &(pid, name) in &MICE {
        if ctx.is_claimed(VID, pid) { continue; }
        let colls = ctx.find(VID, pid, |c| {
            c.page() == 0xFFC1 && c.usage() == 0x0001 && c.in_len() == 64 && c.out_len() == 64
        });
        if colls.is_empty() { continue; }
        let Some(mut d) = ctx.open(&colls[0]) else { continue };
        let mut s = DeviceStatus::default();
        s.key = format!("vgn:{}", hex4(pid));
        s.name = name.into();
        s.kind = DeviceKind::Mouse;
        s.via = "2.4 GHz receiver".into();
        s.grace_sec = 1800;
        s.connected = false;
        ask_hid(d.as_mut(), &[0xB3, 0x06], 600, |r| {
            if r.len() < 21 || r[0] != 0xB4 || r[1] != 0x06 { return false; }
            let level = r[20] & 0x7F;
            if level < 1 || level > 100 { return false; }
            s.percent = level as i32;
            s.connected = true;
            true
        });
        ctx.add(s, VID, pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::test_seam::with_product;

    fn coll(vid: u16, pid: u16, page: u16, usage: u16, len: u16, iface: i32) -> HidColl {
        HidColl {
            vid, pid, iface, path: format!("{vid:04X}-{pid:04X}"),
            caps: HidCaps { usage_page: page, usage,
                input_report_byte_length: len, output_report_byte_length: len, ..Default::default() },
            ..Default::default()
        }
    }

    #[test]
    fn aj200p_happy_path() {
        let mut r = vec![0u8; 24];
        r[0] = 0x0B; r[1] = 0x13; r[2] = 20; r[3] = 0; r[17] = 1; r[18] = 66; r[20] = 0;
        let mut io = MockFactory::new().with_reads(vec![r]);
        let mut ctx = test_ctx(coll(0x363C, 0xED0A, 0xFFA0, 0x0002, 128, 1), &mut io);
        poll_ajazz_aj200p(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "aj200p:ED0A");
        assert_eq!(s.name, "AJAZZ AJ200 mouse"); // no product string in the mock
        assert_eq!(s.percent, 66);
        assert!(s.charging); // r[17] == 1 wireless and r[20] != 1
        assert!(s.connected);
        assert!(ctx.is_claimed(0x363C, 0xED0A));
    }

    #[test]
    fn aj200p_silent_receiver_still_claims() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll(0x363C, 0xED00, 0xFFA0, 0x0002, 128, 1), &mut io);
        poll_ajazz_aj200p(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, -1);
        assert!(ctx.is_claimed(0x363C, 0xED00));
    }

    #[test]
    fn sonix_fefc_happy_path() {
        let mut r = vec![0u8; 32];
        r[0] = 0x55; r[1] = 0x10; r[25] = 75;
        let mut io = MockFactory::new().with_reads(vec![r]);
        let mut ctx = test_ctx(coll(0x0C45, 0xFEFC, 0xFF80, 0x0001, 33, 1), &mut io);
        poll_sonix_fefc(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "aula-hub:fefc");
        assert_eq!(s.name, "Wireless keyboard"); // generic: no product string in the mock
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.percent, 75);
        assert!(!s.charging);
        assert_eq!(io.writes()[0], vec![0x00, 0xAA, 0x10]);
    }

    #[test]
    fn sonix_fefc_level_out_of_range_retried_then_silent() {
        let mut bad = vec![0u8; 32];
        bad[0] = 0x55; bad[1] = 0x10; bad[25] = 0; // level 0 is not plausible
        let mut io = MockFactory::new().with_reads(vec![bad.clone(), bad.clone()]);
        let mut ctx = test_ctx(coll(0x0C45, 0xFEFC, 0xFF80, 0x0001, 33, 1), &mut io);
        poll_sonix_fefc(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(0x0C45, 0xFEFC));
        assert_eq!(io.writes().len(), 2, "two attempts");
    }

    #[test]
    fn aula_f99max_two_exchange_happy_path() {
        let mut r1 = vec![0u8; 32];
        r1[0] = 0x55; r1[1] = 0x10; r1[2] = 0x18; r1[3] = 0x00;
        r1[12] = 0x45; r1[13] = 0x0C; r1[14] = 0x0A; r1[15] = 0x80;
        r1[25] = 91; r1[26] = 1;
        let mut r2 = vec![0u8; 32];
        r2[0] = 0x55; r2[1] = 0x10; r2[2] = 0x18; r2[3] = 0x18; r2[4] = 0; r2[5] = 0; r2[6] = 1;
        let mut io = MockFactory::new().with_reads(vec![r1, r2]);
        let mut ctx = test_ctx(coll(0x05AC, 0x024F, 0xFF60, 0x0061, 33, 3), &mut io);
        with_product("F99 MAX Dongle", || poll_aula_f99max(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "aula-f99max:05AC:024F");
        assert_eq!(s.name, "AULA F99 MAX");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.percent, 91);
        assert!(s.charging);
        assert!(ctx.is_claimed(0x05AC, 0x024F));
        let w = io.writes();
        assert_eq!(w.len(), 2);
        assert_eq!(&w[0][0..8], &[0x00, 0xAA, 0x10, 0x18, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(w[0].len(), 33);
        assert_eq!(&w[1][0..8], &[0x00, 0xAA, 0x10, 0x18, 0x18, 0x00, 0x00, 0x01]);
    }

    #[test]
    fn aula_f99max_wrong_product_string_is_left_to_sonix() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll(0x05AC, 0x024F, 0xFF60, 0x0061, 33, 3), &mut io);
        with_product("AJAZZ AK820 MAX 2.4G", || poll_aula_f99max(&mut ctx));
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(0x05AC, 0x024F));
    }

    #[test]
    fn vgn_turbo_happy_path() {
        let mut r = vec![0u8; 24];
        r[0] = 0xB4; r[1] = 0x06; r[20] = 0x80 | 54; // bit 7 set, level 54
        let mut io = MockFactory::new().with_reads(vec![r]);
        let mut ctx = test_ctx(coll(0x391D, 0x1A20, 0xFFC1, 0x0001, 64, 1), &mut io);
        poll_vgn_turbo(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "vgn:1A20");
        assert_eq!(s.name, "VGN Dragonfly 3 Turbo");
        assert_eq!(s.percent, 54);
        assert!(s.connected);
        assert!(!s.charging); // no charging state in this protocol
    }

    #[test]
    fn vgn_turbo_asleep_still_listed_and_claimed() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll(0x391D, 0x1A3E, 0xFFC1, 0x0001, 64, 1), &mut io);
        poll_vgn_turbo(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, -1);
        assert!(ctx.is_claimed(0x391D, 0x1A3E));
    }
}