//! Headsets whose 2.4 GHz dongle answers the "55 65" battery read on the vendor collection
//! FF90:0001 (report 55, 64 bytes each way). Port of src/drivers/hub_5565_headsets.cpp.
//!
//!   * MCHOSE X9 (3837:6045) and V9 Turbo+ (3837:600A). Protocol from HeadsetControl
//!     (GPL-3.0, lib/devices/mchose_x9.hpp, from a USB capture of M HUB); the V9 Turbo+ answered
//!     55 65 64 02 (100 %, matching M HUB) in HaloBattery (MIT) issue #193 / PR #215.
//!   * ATK N9 V2 Ultimate / PRO / Ultra (373B:1262 / 12D4 / 12D6). Protocol from BrimDeck
//!     (Brands/AtkHeadsets.cs, after Voltide's MIT provider, checked there on an Ultimate
//!     dongle).
//!   * VXE V1 (10D6:0016) and Havit H2039BG (10D6:B011), experimental. Both dongles show the
//!     same vendor collection (FF90:0001, 64/64, next to FF82:0001 64/64) as the ATK N9 V2
//!     (VXE is ATK's brand), but other Actions 10D6 dongles with that collection (10D6:4801 /
//!     4802) accept 55 65 and never reply, so these two are only listed once a valid 55 xx
//!     reply comes back; silence adds and claims nothing.
//!   * Dark Project HS5 V2 (10D6:B011, USB product string "DP-HS-1015"). On hardware, the same
//!     request returned 55 65 01 LL (e.g. 55 65 01 1C at 28%); the third byte echoes the request
//!     and the fourth is the level. No charging flag was observed. The receiver stays
//!     enumerated when the headset is off and stops answering the battery query.
//!
//!   request  55 65 01
//!   reply    55 65 LL SS      LL = level %, SS = 02 on battery, 03 charging, 04 full,
//!                             1A headset gone
//!            55 0A ...        headset off
//! Only this read is sent.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidColl, HidIo, PollContext};
use crate::win::now_ms;

struct Model {
    vid: u16,
    pid: u16,
    key: &'static str,
    name: &'static str,
    needs_reply: bool, // list only after a valid reply (unconfirmed dongles)
}

const MODELS: [Model; 7] = [
    Model { vid: 0x3837, pid: 0x6045, key: "mchose:x9", name: "MCHOSE X9", needs_reply: false },
    Model { vid: 0x3837, pid: 0x600A, key: "mchose:v9turbo", name: "MCHOSE V9 Turbo+", needs_reply: false },
    Model { vid: 0x373B, pid: 0x1262, key: "atkn9:1262", name: "ATK N9 V2 Ultimate", needs_reply: false },
    Model { vid: 0x373B, pid: 0x12D4, key: "atkn9:12d4", name: "ATK N9 V2 PRO", needs_reply: false },
    Model { vid: 0x373B, pid: 0x12D6, key: "atkn9:12d6", name: "ATK N9 V2 Ultra", needs_reply: false },
    Model { vid: 0x10D6, pid: 0x0016, key: "vxe:v1", name: "VXE V1", needs_reply: true },
    Model { vid: 0x10D6, pid: 0xB011, key: "havit:h2039bg", name: "Havit H2039BG", needs_reply: true },
];

fn is_battery_collection(c: &HidColl) -> bool {
    c.page() == 0xFF90 && c.usage() == 0x0001 && c.in_len() == 64 && c.out_len() == 64
}

/// One request / reply exchange: writes `req` (report ID first) and hands each input report that
/// arrives before the deadline to `accept` until it returns true (local port of drivers/ask.h
/// AskHid; the shared helper is not touched by this port). False on a failed write or when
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

/// One 55 xx reply. True ends the exchange; the headset-off / headset-gone shapes end it with
/// connected still false (the receiver stays enumerated).
fn accept_reply(s: &mut DeviceStatus, dark_project: bool, r: &[u8]) -> bool {
    if r.len() < 2 || r[0] != 0x55 {
        return false;
    }
    if r[1] == 0x0A {
        return true; // headset off
    }
    if r[1] != 0x65 || r.len() < 4 {
        return false;
    }
    if dark_project {
        // 55 65 01 LL: the third byte echoes the request, the fourth is the level
        if r.len() != 64 || r[2] != 0x01 || r[3] < 1 || r[3] > 100 {
            return false;
        }
        s.connected = true;
        s.percent = r[3] as i32;
        return true;
    }
    let (level, state) = (r[2], r[3]);
    if state == 0x1A {
        return true; // headset gone
    }
    if state == 0x04 {
        s.connected = true;
        s.full = 1;
        s.percent = if level <= 100 && level > 0 { level as i32 } else { 100 };
        return true;
    }
    if (state == 0x02 || state == 0x03) && level <= 100 {
        s.connected = true;
        s.percent = level as i32;
        s.charging = state == 0x03;
        return true;
    }
    false
}

pub fn poll_hub_5565_headsets(ctx: &mut PollContext) {
    for m in &MODELS {
        if ctx.is_claimed(m.vid, m.pid) {
            continue;
        }
        let mut colls = ctx.find(m.vid, m.pid, is_battery_collection);
        if colls.is_empty() {
            continue;
        }
        let mut dark_project = false;
        if m.vid == 0x10D6 && m.pid == 0xB011 {
            if colls.iter().any(|c| hid_product(c) == "DP-HS-1015") {
                dark_project = true;
                colls.retain(|c| hid_product(c) == "DP-HS-1015");
            }
        }
        let mut s = DeviceStatus {
            key: m.key.into(),
            name: if dark_project { "Dark Project HS5 V2" } else { m.name }.into(),
            kind: DeviceKind::Headset,
            via: "2.4 GHz receiver".into(),
            grace_sec: 600,
            connected: false, // the receiver stays enumerated when the headset is off
            show_last_battery_offline: dark_project,
            ..Default::default()
        };
        let mut answered = false;
        for c in &colls {
            let Some(mut d) = ctx.open(c) else { continue };
            let timeout = if dark_project { 1000 } else { 1500 };
            answered = ask_hid(d.as_mut(), &[0x55, 0x65, 0x01], timeout, |r| {
                accept_reply(&mut s, dark_project, r)
            });
            if answered {
                break;
            }
        }
        if m.needs_reply && !answered && !dark_project {
            continue; // unconfirmed dongle: silence adds and claims nothing
        }
        ctx.add(s, m.vid, m.pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, test_seam, HidCaps};

    fn collection(vid: u16, pid: u16) -> HidColl {
        HidColl {
            vid,
            pid,
            iface: 0,
            path: "hub-5565-dongle".into(),
            caps: HidCaps {
                usage_page: 0xFF90,
                usage: 0x0001,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// 55 65 LL SS battery reply, zero padded to 64.
    fn battery(level: u8, state: u8) -> Vec<u8> {
        let mut r = vec![0x55, 0x65, level, state];
        r.resize(64, 0);
        r
    }

    #[test]
    fn mchose_x9_driver_test() {
        let mut io = MockFactory::new()
            .with_reads(vec![battery(72, 0x03)]) // 72 %, charging
            .with_expected_writes(vec![vec![0x55, 0x65, 0x01]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x3837, 0x6045)];
        poll_hub_5565_headsets(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "mchose:x9");
        assert_eq!(s.name, "MCHOSE X9");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 72);
        assert!(s.charging);
        assert!(s.connected);
        assert_eq!(s.grace_sec, 600);
        assert!(ctx.is_claimed(0x3837, 0x6045));
    }

    #[test]
    fn headset_off_reply_keeps_disconnected() {
        // 55 0A: the headset is off but the dongle answered — listed, not connected
        let mut io = MockFactory::new()
            .with_reads(vec![vec![0x55, 0x0A]])
            .with_expected_writes(vec![vec![0x55, 0x65, 0x01]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x3837, 0x600A)];
        poll_hub_5565_headsets(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn full_state_reports_full() {
        let mut io = MockFactory::new()
            .with_reads(vec![battery(0x64, 0x04)]) // 100 %, full
            .with_expected_writes(vec![vec![0x55, 0x65, 0x01]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x373B, 0x1262)];
        poll_hub_5565_headsets(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "atkn9:1262");
        assert_eq!(ctx.out[0].percent, 100);
        assert_eq!(ctx.out[0].full, 1);
        assert!(!ctx.out[0].charging);
    }

    #[test]
    fn needs_reply_dongle_listed_only_after_valid_reply() {
        // valid reply: listed
        let mut io = MockFactory::new()
            .with_reads(vec![battery(50, 0x02)])
            .with_expected_writes(vec![vec![0x55, 0x65, 0x01]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x10D6, 0x0016)];
        poll_hub_5565_headsets(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "vxe:v1");
        assert_eq!(ctx.out[0].percent, 50);
        assert!(!ctx.out[0].charging); // 02 = on battery
    }

    #[test]
    fn needs_reply_dongle_silence_claims_nothing() {
        // silence: the unconfirmed dongle adds and claims nothing
        let mut io = MockFactory::new().with_expected_writes(vec![vec![0x55, 0x65, 0x01]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x10D6, 0x0016)];
        poll_hub_5565_headsets(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.claimed.is_empty());
    }

    #[test]
    fn dark_project_hs5_v2_shape() {
        // 10D6:B011 with product string DP-HS-1015: exactly-64 reply 55 65 01 LL
        let mut reply = vec![0x55, 0x65, 0x01, 0x1C]; // 28 %
        reply.resize(64, 0);
        let mut io = MockFactory::new()
            .with_reads(vec![reply])
            .with_expected_writes(vec![vec![0x55, 0x65, 0x01]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x10D6, 0xB011)];
        test_seam::with_product("DP-HS-1015", || poll_hub_5565_headsets(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.name, "Dark Project HS5 V2");
        assert_eq!(s.percent, 28);
        assert!(s.connected);
        assert!(s.show_last_battery_offline); // the receiver stays enumerated when the headset is off
        assert!(!s.charging); // no charging flag was observed
        // a wrong-shaped reply (level byte not the echo 01) would not be accepted
        let mut bad = vec![0x55, 0x65, 0x02, 0x1C];
        bad.resize(64, 0);
        assert!(!accept_reply(&mut DeviceStatus::default(), true, &bad));
    }
}