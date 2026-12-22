//! ROCCAT headsets and mice on 1E7D vendor collections.
//!
//!  * Syn Max Air headset (1E7D:3A3F) on its 2.4 GHz receiver, a Turtle Beach "Stellar
//!    Wireless" platform sold under the ROCCAT brand (the Stealth 600 / 700 Gen 2 family uses
//!    the same receiver layout). Protocol captured with USBPcap from ROCCAT Swarm (firmware
//!    1.08). The receiver's vendor collection FF00:0001 (interface 0) has 64-byte unnumbered
//!    input and output reports and relays one request to the headset, the same request Swarm
//!    sends every 6 s:
//!      request  8A 07 06 01
//!      reply    8A 83 06 02 LL 00 V1 V1 V2 V2 CC
//!               LL     coarse level 0..5 (what Swarm displays; 6 while charging)
//!               V1 V1  cell voltage in mV, little-endian, 20 mV resolution (50 0F = 3920 mV)
//!               V2 V2  second (filtered) voltage
//!               CC     01 while charging / on the dock
//!    Byte 0 is a tag the headset echoes, so the reply can be told from the unsolicited E0..E6
//!    event reports (mic arm, wheels) the headset pushes on the same collection. No reply within
//!    1.5 s: headset switched off or asleep while the receiver stays enumerated. Percent comes
//!    from a voltage curve measured on one unit over a full discharge under typical load (audio
//!    and RGB on): 14.5 h from 4080 mV to 3660 mV, about 16 h in total, which matches the
//!    manufacturer's rating. While charging the terminal voltage jumps by 200-300 mV within
//!    minutes and says little about the state of charge, so only the device's own level is
//!    shown then. Nothing on the headset is changed; the request is read-only.
//!  * Kone Pro Air mouse: its 2.4 GHz dongle (2C8E, vendor page FF00) and the mouse on its
//!    cable (2C92, FF13 on interface 1), 64-byte unnumbered frames. Request 90 0A; answer
//!    90 0A 04 00 00 LL (level %), 90 0A 03 .. = asleep. Request from eruption
//!    (roccat_kone_pro_air.rs) and OpenMouse mouse-protocol
//!    (docs/roccat-kone-pro-air-testing.md, whose capture matched byte 5 with Swarm's battery
//!    log), not confirmed on hardware.
//!  * Kone XP Air mouse: cable 1E7D:2CB2 (target 0) and dongle 1E7D:2CB6 (target 1), 30-byte
//!    feature report 06 on FF03:FF00 (interface 2). Protocol from konexp
//!    docs/PROTOCOL-XP-AIR.md, confirmed on hardware. The dongle answers 0c to every request
//!    until Swarm's link check ran; Swarm also writes 4e ("software active") afterwards, which
//!    this driver does not send because it is not a read. The XP Air reader (roccat_xp_air_protocol.h)
//!    is folded into this module.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidIo, PollContext};
use crate::win::{now_ms, sleep_ms};

const VID: u16 = 0x1E7D;
const SYN_MAX_AIR: u16 = 0x3A3F;

// ---- Syn Max Air ----------------------------------------------------------------------------------

/// Discharging under load: voltage (mV) -> percent, measured on hardware.
const DISCHARGE: [(i32, i32); 20] = [
    (4080, 100), (4040, 97), (4000, 92), (3960, 86), (3920, 78), (3900, 74), (3880, 70),
    (3840, 66), (3820, 63), (3800, 60), (3780, 53), (3760, 45), (3740, 34), (3720, 26),
    (3700, 20), (3680, 15), (3660, 11), (3640, 7), (3600, 3), (3500, 0),
];

/// The measured discharge curve: piecewise-linear interpolation through the table, clamped at
/// both ends.
pub fn roccat_syn_percent_from_millivolts(mv: i32) -> i32 {
    if mv >= DISCHARGE[0].0 {
        return DISCHARGE[0].1;
    }
    if mv <= DISCHARGE[DISCHARGE.len() - 1].0 {
        return DISCHARGE[DISCHARGE.len() - 1].1;
    }
    for i in 0..DISCHARGE.len() - 1 {
        let (a_mv, a_pct) = DISCHARGE[i];
        let (b_mv, b_pct) = DISCHARGE[i + 1];
        if mv <= a_mv && mv >= b_mv {
            return b_pct + (mv - b_mv) * (a_pct - b_pct) / (a_mv - b_mv);
        }
    }
    0
}

/// Decodes the 8A 83 06 02 ... status reply (hidapi-style buffer, r[0] == 0x8A). False when it
/// is not one.
pub fn roccat_syn_decode(r: &[u8], s: &mut DeviceStatus) -> bool {
    if r.len() < 10 || r[0] != 0x8A || r[1] != 0x83 || r[2] != 0x06 {
        return false;
    }
    let level = r[4] as i32;
    let mv = (r[6] as i32) | ((r[7] as i32) << 8);
    let charging = r.len() > 10 && r[10] == 0x01;
    s.kind = DeviceKind::Headset;
    s.millivolts = mv;
    s.charging = charging;
    s.connected = true;
    if charging {
        // Terminal voltage says little while charging: show the device's own coarse level.
        s.percent = -1;
        s.full = (mv >= 4180) as i32;
        s.level_text = if s.full == 1 { "Full" } else { "Charging" }.into();
    } else {
        s.percent = roccat_syn_percent_from_millivolts(mv);
    }
    s.detail = format!("{mv} mV, level {}/5", level.min(5));
    true
}

/// Sends the status request and waits for the reply with our tag, skipping the headset's event
/// reports.
fn syn_query(d: &mut dyn HidIo, reply: &mut Vec<u8>) -> bool {
    d.flush();
    if !d.write(&[0x00, 0x8A, 0x07, 0x06, 0x01], 500) {
        return false;
    }
    let deadline = now_ms() + 1500;
    loop {
        let now = now_ms();
        if now >= deadline {
            return false;
        }
        let mut r = Vec::new();
        if d.read(&mut r, (deadline - now) as u32) <= 0 {
            return false;
        }
        if !r.is_empty() && r[0] == 0x8A {
            *reply = r;
            return true;
        }
    }
}

fn poll_syn_max_air(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, SYN_MAX_AIR) {
        return;
    }
    let colls = ctx.find(VID, SYN_MAX_AIR, |c| {
        c.page() == 0xFF00 && c.usage() == 0x0001 && c.in_len() >= 64 && c.out_len() >= 64
    });
    if colls.is_empty() {
        return;
    }
    let mut s = DeviceStatus::default();
    s.key = format!("roccat:{}", hex4(SYN_MAX_AIR));
    s.name = "ROCCAT Syn Max Air".into();
    s.kind = DeviceKind::Headset;
    s.via = "2.4 GHz receiver".into();
    s.grace_sec = 60;
    let mut reply = Vec::new();
    if let Some(mut d) = ctx.open(&colls[0]) {
        if syn_query(d.as_mut(), &mut reply) && roccat_syn_decode(&reply, &mut s) {
            ctx.add(s, VID, SYN_MAX_AIR);
            return;
        }
    }
    // Receiver present, headset switched off or asleep (or Swarm holding the collection):
    // hidden until it answers.
    s.connected = false;
    ctx.add(s, VID, SYN_MAX_AIR);
}

// ---- Kone Pro Air ----------------------------------------------------------------------------------

fn poll_kone_pro_air(ctx: &mut PollContext) {
    struct Link {
        pid: u16,
        page: u16,
        iface: i32,
        cable: bool,
    }
    for l in [
        Link { pid: 0x2C8E, page: 0xFF00, iface: -1, cable: false },
        Link { pid: 0x2C92, page: 0xFF13, iface: 1, cable: true },
    ] {
        if ctx.is_claimed(VID, l.pid) {
            continue;
        }
        let colls = ctx.find(VID, l.pid, |c| {
            c.page() == l.page && (l.iface < 0 || c.iface == l.iface)
                && c.in_len() == 65 && c.out_len() == 65
        });
        if colls.is_empty() {
            continue;
        }
        let Some(mut d) = ctx.open(&colls[0]) else { continue };
        let mut s = DeviceStatus::default();
        s.key = "roccat:kone-pro-air".into();
        s.name = "ROCCAT Kone Pro Air".into();
        s.kind = DeviceKind::Mouse;
        s.via = if l.cable { "USB cable" } else { "2.4 GHz receiver" }.into();
        s.grace_sec = 1800;
        s.connected = false;
        d.flush();
        if d.write(&[0x00, 0x90, 0x0A], 500) {
            let end = now_ms() + 600;
            loop {
                let now = now_ms();
                if now >= end {
                    break;
                }
                let mut r = Vec::new();
                if d.read(&mut r, (end - now) as u32) < 0 {
                    break;
                }
                if r.len() >= 6 && r[0] == 0x90 && r[1] == 0x0A && r[2] == 0x04
                    && (1..=100).contains(&r[5])
                {
                    s.percent = r[5] as i32;
                    s.connected = true;
                    s.charging = l.cable;
                    break;
                }
            }
        }
        if !s.connected && l.cable {
            continue;
        }
        // The mouse on its cable beside its dongle is one entry, shown as charging.
        let mut merged = false;
        for o in ctx.out.iter_mut() {
            if o.key == s.key {
                if s.connected {
                    *o = s.clone();
                }
                merged = true;
            }
        }
        if merged {
            ctx.claim(VID, l.pid);
        } else {
            ctx.add(s, VID, l.pid);
        }
    }
}

// ---- Kone XP Air -----------------------------------------------------------------------------------

// Feature report 06 on the vendor collection FF03:FF00 (interface 2):
//   request  06 <target> <cmd> 07 <len=0>
//   reply    06 <target> <cmd> <status> <len> <data...>   (data starts at byte 5)
const XP_AIR_REPORT_ID: u8 = 0x06;
const XP_AIR_CMD_BATTERY: u8 = 0x44;
const XP_AIR_OP_READ: u8 = 0x07;
const XP_AIR_STATUS_OK: u8 = 0x08;

fn xp_air_read(d: &mut dyn HidIo, target: u8, cmd: u8, op: u8, reply: &mut Vec<u8>) -> bool {
    let mut req = vec![0u8; 30];
    req[0] = XP_AIR_REPORT_ID;
    req[1] = target;
    req[2] = cmd;
    req[3] = op;
    req[4] = 0; // no request payload
    d.flush();
    if !d.set_feature(&req) {
        return false;
    }
    sleep_ms(90);
    d.get_feature(XP_AIR_REPORT_ID, reply) && reply.len() >= 5 && reply[0] == XP_AIR_REPORT_ID
}

/// Link check, read-only half of Swarm's open sequence: target 0, command 0, op 04 then 05,
/// each polled until the status leaves 00. Op 05 with status 08 and byte 13 = 01 means the
/// mouse is linked.
fn xp_air_link(d: &mut dyn HidIo) -> bool {
    let mut linked = false;
    for op in [0x04u8, 0x05] {
        let mut reply = Vec::new();
        let mut answered = false;
        for _ in 0..20 {
            if !xp_air_read(d, 0, 0x00, op, &mut reply) {
                return false;
            }
            if reply[3] != 0 {
                answered = true;
                break;
            }
            sleep_ms(50);
        }
        if !answered || reply[3] != XP_AIR_STATUS_OK {
            return false;
        }
        if op == 0x05 {
            linked = reply.len() > 13 && reply[13] == 0x01;
        }
    }
    linked
}

/// Returns true and fills the level when the reply is a valid 0x44 battery answer.
fn parse_battery_reply(reply: &[u8], percent: &mut i32, charging: &mut bool) -> bool {
    if reply.len() < 8 || reply[0] != XP_AIR_REPORT_ID || reply[2] != XP_AIR_CMD_BATTERY
        || reply[3] != XP_AIR_STATUS_OK
    {
        return false; // 00 busy, anything else an error
    }
    let wired = reply[6];
    let level = reply[7];
    if wired > 1 || level > 100 {
        return false;
    }
    *percent = level as i32;
    *charging = wired == 0;
    true
}

fn poll_kone_xp_air(ctx: &mut PollContext) {
    struct Link {
        pid: u16,
        target: u8,
        cable: bool,
    }
    for l in [
        Link { pid: 0x2CB2, target: 0, cable: true },
        Link { pid: 0x2CB6, target: 1, cable: false },
    ] {
        if ctx.is_claimed(VID, l.pid) {
            continue;
        }
        let colls = ctx.find(VID, l.pid, |c| {
            c.iface == 2 && c.page() == 0xFF03 && c.usage() == 0xFF00 && c.feat_len() as usize == 30
        });
        if colls.is_empty() {
            continue;
        }
        let Some(mut d) = ctx
            .open(&colls[0])
            .or_else(|| ctx.open_feature_only(&colls[0]))
        else {
            continue;
        };
        if !l.cable && !xp_air_link(d.as_mut()) {
            continue; // unlinked dongle: every answer is status 0c
        }
        let mut reply = Vec::new();
        if !xp_air_read(d.as_mut(), l.target, XP_AIR_CMD_BATTERY, XP_AIR_OP_READ, &mut reply) {
            continue;
        }
        let mut percent = -1;
        let mut charging = false;
        if !parse_battery_reply(&reply, &mut percent, &mut charging) {
            continue;
        }
        let mut s = DeviceStatus::default();
        s.key = "roccat:kone-xp-air".into();
        s.name = "ROCCAT Kone XP Air".into();
        s.kind = DeviceKind::Mouse;
        s.via = if l.cable { "USB cable" } else { "2.4 GHz receiver" }.into();
        s.percent = percent;
        s.charging = charging || l.cable;
        s.grace_sec = 1800;
        // The mouse on its cable beside its dongle is one entry, shown as charging.
        let mut merged = false;
        for o in ctx.out.iter_mut() {
            if o.key == s.key {
                if l.cable || !o.charging {
                    *o = s.clone();
                }
                merged = true;
            }
        }
        if merged {
            ctx.claim(VID, l.pid);
        } else {
            ctx.add(s, VID, l.pid);
        }
    }
}

pub fn poll_roccat(ctx: &mut PollContext) {
    poll_kone_pro_air(ctx);
    poll_kone_xp_air(ctx);
    poll_syn_max_air(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection(pid: u16, page: u16, usage: u16, iface: i32) -> HidColl {
        HidColl {
            path: format!("roccat-{pid:04X}"),
            vid: VID,
            pid,
            iface,
            caps: HidCaps {
                usage_page: page,
                usage,
                input_report_byte_length: 65,
                output_report_byte_length: 65,
                feature_report_byte_length: 30,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    // ---- Syn Max Air -------------------------------------------------------------------------------

    /// A Syn Max Air status reply: [8A][83][06][02][level][00][V1 lo][V1 hi][V2 lo][V2 hi][CC].
    fn syn_reply(level: u8, mv: u16, charging: u8) -> Vec<u8> {
        vec![
            0x8A, 0x83, 0x06, 0x02, level, 0x00,
            (mv & 0xFF) as u8, (mv >> 8) as u8, 0x50, 0x0F, charging,
        ]
    }

    #[test]
    fn syn_discharge_curve_is_monotonic_and_clamped() {
        assert_eq!(roccat_syn_percent_from_millivolts(4080), 100);
        assert_eq!(roccat_syn_percent_from_millivolts(5000), 100);
        assert_eq!(roccat_syn_percent_from_millivolts(3500), 0);
        assert_eq!(roccat_syn_percent_from_millivolts(3000), 0);
        // Interpolation between table points: 4020 mV is halfway 4040 (97) and 4000 (92).
        assert_eq!(roccat_syn_percent_from_millivolts(4020), 94);
        // The documented example: 50 0F = 3920 mV = 78%.
        assert_eq!(roccat_syn_percent_from_millivolts(3920), 78);
    }

    #[test]
    fn syn_query_decodes_level_voltage_and_charging() {
        let mut io = MockFactory::new().with_reads(vec![syn_reply(3, 3920, 0)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(SYN_MAX_AIR, 0xFF00, 0x0001, 0), &mut io);
        poll_roccat(&mut ctx);
        // The Pro Air and XP Air products are absent from this context.
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "roccat:3A3F");
        assert_eq!(s.name, "ROCCAT Syn Max Air");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.grace_sec, 60);
        assert_eq!(s.percent, 78);
        assert_eq!(s.millivolts, 3920);
        assert!(!s.charging);
        assert_eq!(s.detail, "3920 mV, level 3/5");
        assert!(ctx.is_claimed(VID, SYN_MAX_AIR));
        let w = &probe.writes()[0];
        assert_eq!(w, &[0x00, 0x8A, 0x07, 0x06, 0x01]);
    }

    #[test]
    fn syn_charging_shows_the_coarse_level_not_a_percent() {
        // Terminal voltage says little while charging: percent unknown, level text set.
        let mut io = MockFactory::new().with_reads(vec![syn_reply(6, 4200, 1)]);
        let mut ctx = test_ctx(collection(SYN_MAX_AIR, 0xFF00, 0x0001, 0), &mut io);
        poll_roccat(&mut ctx);
        let s = &ctx.out[0];
        assert!(s.charging);
        assert_eq!(s.percent, -1);
        assert_eq!(s.level_text, "Full"); // 4200 mV >= 4180
        assert_eq!(s.detail, "4200 mV, level 5/5"); // level clamped to 5
    }

    #[test]
    fn syn_skips_event_reports_until_the_tagged_reply() {
        // E0..E6 event pushes arrive first; the query loop stops at the first 0x8A-tagged read,
        // so the events must not carry that tag and the reply must be the valid status frame.
        let mut io = MockFactory::new().with_reads(vec![
            vec![0xE0, 0x01],
            vec![0xE5, 0x02],
            syn_reply(2, 3800, 0), // 60%
        ]);
        let mut ctx = test_ctx(collection(SYN_MAX_AIR, 0xFF00, 0x0001, 0), &mut io);
        poll_roccat(&mut ctx);
        let s = &ctx.out[0];
        assert_eq!(s.percent, 60);
        assert_eq!(s.detail, "3800 mV, level 2/5");
    }

    #[test]
    fn syn_silent_headset_is_listed_disconnected() {
        // Receiver present, no reply: hidden entry with connected = false.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(SYN_MAX_AIR, 0xFF00, 0x0001, 0), &mut io);
        poll_roccat(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].key, "roccat:3A3F");
    }

    // ---- Kone Pro Air ------------------------------------------------------------------------------

    #[test]
    fn kone_pro_air_dongle_answers_the_level() {
        let mut io = MockFactory::new().with_reads(vec![vec![0x90, 0x0A, 0x04, 0x00, 0x00, 72]]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0x2C8E, 0xFF00, 0x0001, 0), &mut io);
        poll_roccat(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "roccat:kone-pro-air");
        assert_eq!(s.name, "ROCCAT Kone Pro Air");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 72);
        assert!(!s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, 0x2C8E));
        let w = &probe.writes()[0];
        assert_eq!(w, &[0x00, 0x90, 0x0A]);
    }

    #[test]
    fn kone_pro_air_asleep_answer_is_listed_disconnected() {
        // 90 0A 03 .. = asleep: no valid level frame arrives, so the dongle is listed but
        // disconnected (only a cable link that never answers is skipped entirely).
        let mut io = MockFactory::new().with_reads(vec![vec![0x90, 0x0A, 0x03]]);
        let mut ctx = test_ctx(collection(0x2C8E, 0xFF00, 0x0001, 0), &mut io);
        poll_roccat(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "roccat:kone-pro-air");
        assert!(!s.connected);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, 0x2C8E));
    }

    #[test]
    fn kone_pro_air_cable_merges_into_the_dongle_entry() {
        // The dongle answers first (72%), then the cable link (88%) merges: one entry, the
        // cable's charging reading wins.
        let mut io = MockFactory::new().with_reads(vec![
            vec![0x90, 0x0A, 0x04, 0x00, 0x00, 72],
            vec![0x90, 0x0A, 0x04, 0x00, 0x00, 88],
        ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls.push(collection(0x2C8E, 0xFF00, 0x0001, 0));
        ctx.colls.push(collection(0x2C92, 0xFF13, 0x0001, 1));
        poll_roccat(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.percent, 88);
        assert!(s.charging); // the cable link shows charging
        assert_eq!(s.via, "USB cable");
        assert!(ctx.is_claimed(VID, 0x2C8E) && ctx.is_claimed(VID, 0x2C92));
    }

    // ---- Kone XP Air --------------------------------------------------------------------------------

    /// A 0x44 battery feature reply: [06][target][44][08][len][00][wired][level][...].
    fn xp_air_battery_reply(target: u8, wired: u8, level: u8) -> Vec<u8> {
        vec![0x06, target, 0x44, 0x08, 0x03, 0x00, wired, level, 0x00, 0x00]
    }

    #[test]
    fn xp_air_parse_rejects_busy_or_implausible_replies() {
        let mut pct = -1;
        let mut ch = false;
        assert!(parse_battery_reply(&xp_air_battery_reply(0, 0, 40), &mut pct, &mut ch));
        assert_eq!(pct, 40);
        assert!(ch); // wired == 0: on the cable / charging
        assert!(!parse_battery_reply(&[0x06, 0, 0x44, 0x00, 3, 0, 0, 40], &mut pct, &mut ch)); // busy
        assert!(!parse_battery_reply(&[0x06, 0, 0x45, 0x08, 3, 0, 0, 40], &mut pct, &mut ch)); // wrong cmd
        assert!(!parse_battery_reply(&[0x07, 0, 0x44, 0x08, 3, 0, 0, 40], &mut pct, &mut ch)); // wrong id
        assert!(!parse_battery_reply(&[0x06, 0, 0x44, 0x08, 3, 0, 2, 40], &mut pct, &mut ch)); // wired > 1
        assert!(!parse_battery_reply(&[0x06, 0, 0x44, 0x08, 3, 0, 0, 101], &mut pct, &mut ch)); // level > 100
    }

    #[test]
    fn xp_air_cable_reads_the_level_directly() {
        // Feature-only collection: set_feature then get_feature.
        let mut io = MockFactory::new().with_feature_reads(vec![xp_air_battery_reply(0, 1, 50)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0x2CB2, 0xFF03, 0xFF00, 2), &mut io);
        poll_roccat(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "roccat:kone-xp-air");
        assert_eq!(s.name, "ROCCAT Kone XP Air");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "USB cable");
        assert_eq!(s.percent, 50);
        assert!(s.charging); // wired == 1 over the link, but the cable link always shows charging
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, 0x2CB2));
        // set_feature payloads land in writes(): one 30-byte request, target 0, cmd 0x44, op 07.
        let f = probe.writes();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0][0], 0x06);
        assert_eq!(f[0][1], 0); // target 0
        assert_eq!(f[0][2], 0x44);
        assert_eq!(f[0][3], 0x07);
        assert!(f[0].len() == 30 && f[0][4..].iter().all(|&b| b == 0));
    }

    #[test]
    fn xp_air_dongle_runs_the_link_check_first() {
        // Link check (op 04, op 05, status 08, byte 13 = 01), then the battery read on target 1.
        let mut link_04 = vec![0u8; 30];
        link_04[0] = 0x06;
        link_04[3] = 0x08;
        let mut link_05 = vec![0u8; 30];
        link_05[0] = 0x06;
        link_05[3] = 0x08;
        link_05[13] = 0x01;
        let mut io = MockFactory::new().with_feature_reads(vec![
            link_04,
            link_05,
            xp_air_battery_reply(1, 1, 90),
        ]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0x2CB6, 0xFF03, 0xFF00, 2), &mut io);
        poll_roccat(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 90);
        assert!(!s.charging);
        assert!(ctx.is_claimed(VID, 0x2CB6));
        // Three set_feature reads: the two link-check ops and the battery query (target 1, 0x44).
        let f = probe.writes();
        assert_eq!(f.len(), 3);
        assert_eq!((f[0][1], f[0][2], f[0][3]), (0, 0x00, 0x04));
        assert_eq!((f[1][1], f[1][2], f[1][3]), (0, 0x00, 0x05));
        assert_eq!((f[2][1], f[2][2], f[2][3]), (1, 0x44, 0x07));
    }

    #[test]
    fn xp_air_unlinked_dongle_is_not_listed() {
        // The link check stalls at status 00 (the unlinked dongle answers 0c).
        let mut busy = vec![0u8; 30];
        busy[0] = 0x06; // reply[3] = 0: busy, polled 20 times then given up
        let mut io = MockFactory::new().with_feature_reads(vec![busy; 20]);
        let mut ctx = test_ctx(collection(0x2CB6, 0xFF03, 0xFF00, 2), &mut io);
        poll_roccat(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, 0x2CB6));
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        let mut coll = collection(0x2CB2, 0xFF03, 0xFF00, 2);
        coll.caps.feature_report_byte_length = 16; // must be 30
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_roccat(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
