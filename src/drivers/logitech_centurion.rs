//! Logitech G PRO X 2 LIGHTSPEED (046D:0AF7), G522 LIGHTSPEED (046D:0B18), G325 LIGHTSPEED
//! (046D:0B21) and ASTRO A20 X (046D:0B35) headsets over their 2.4 GHz receivers.
//!
//! Not HID++ on FF43: Logitech's "Centurion" transport on the vendor collection FFA0:0001,
//! 64-byte output / input report 51 (G522, G325 and A20 X: prefix 50 23). Protocol as documented
//! by HeadsetControl (GPL-3.0, lib/devices/logitech_gpro_x2_lightspeed.hpp,
//! logitech_g522_lightspeed.hpp, logitech_astro_a20x.hpp and
//! protocols/logitech_centurion_protocol.hpp), Solaar (its PRO X 2 device dump), HaloBattery
//! (MIT, providers/logitech_centurion.py, confirmed on hardware in its issue #103).
//!
//!   frame   <prefix> LL 00 <payload>                 LL = payload length + 1
//!   direct  payload <feature index> <function | 01> <params>; the reply echoes the index,
//!           data at 2
//!   bridge  payload <bridge> 11 <size hi> <size lo> 00 <headset feature index>
//!           <function | 01> <params>
//!           the receiver acknowledges (<bridge> 11), the headset answers
//!           <bridge> 10 .. .. 00 <index> <function> <data>   (<index> FF = rejected)
//!   event   <bridge> 00 00 00                        headset disconnected
//!
//! Root (index 0) function 0 with feature 0003 gives the receiver's bridge index; through the
//! bridge, Root function 0 with 0104 gives the headset's battery feature index; its function 0
//! answers [level %] [..] [state], state 1 / 2 = charging, 3 = charged. On the G325 (046D:0B21),
//! function 0 reports coarse 10 % steps while function 1 returns
//! [voltage hi][voltage lo][temp1 x2][temp2 x2].. in millivolts (verified on hardware:
//! 0E 5A = 3674 mV -> 0E 59 = 3673 mV while discharging at 10 %). When discharging,
//! interpolating that live millivolt reading gives 1 % resolution; while charging or full (where
//! terminal voltage rises with charge current), function 0's percentage is kept. PRO X 2 firmware
//! without 0104 gets HeadsetControl's fixed request 51 08 00 03 1A 00 03 00 04 0A instead (never
//! sent to the G522 / G325 / A20 X). Only these reads are sent; no setting is changed.
//!
//! The same file also carries the G321 LIGHTSPEED (046D:0B39): the receiver has no HID++
//! collections; the battery is asked on the vendor collection FF00:0212 of interface 3 (numbered
//! reports, 67-byte feature / 61-byte input), which relays the request to the headset:
//!   request  feature report 24 2B 00 ..
//!   reply    input report   27 2B 00 0B <peer address x6> <version x4> <percent 0..100>
//! No reply: headset off or out of range. The reply has no charging flag. Protocol from G321
//! Studio (MIT, github.com/gleyssonsc/g321-studio, LightspeedConnection.cs); tested on hardware
//! (on battery, charging, off).

use std::cell::RefCell;
use std::collections::HashMap;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const K_VID: u16 = 0x046D;
const K_WAIT_MS: i64 = 1500;

struct Model {
    pid: u16,
    prefix: &'static [u8],
    name: &'static str,
    /// the PRO X 2's fixed battery request as a fallback
    legacy: bool,
    /// query 0x0104 fn 1 for live mV and 1 % discharging resolution (G325 fn 0 is 10 % stepped)
    read_voltage: bool,
}

const MODELS: [Model; 4] = [
    Model { pid: 0x0AF7, prefix: &[0x51], name: "Logitech G PRO X 2 LIGHTSPEED", legacy: true, read_voltage: false },
    Model { pid: 0x0B18, prefix: &[0x50, 0x23], name: "Logitech G522 LIGHTSPEED", legacy: false, read_voltage: false },
    Model { pid: 0x0B21, prefix: &[0x50, 0x23], name: "Logitech G325 LIGHTSPEED", legacy: false, read_voltage: true },
    Model { pid: 0x0B35, prefix: &[0x50, 0x23], name: "Logitech ASTRO A20 X", legacy: false, read_voltage: false },
];

/// What a Centurion exchange ended with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CenturionErr {
    None,
    Offline,
    NotSupported,
    Failed,
}

// ---- pure protocol helpers (kept I/O-free so a captured frame can be checked in a unit test) -------

/// Voltage -> % for a single-cell Li-ion battery (same discharge table as logitech.rs
/// LiIonPercent).
fn li_ion_percent(mv: i32) -> i32 {
    const V: [i32; 13] = [4186, 4067, 3989, 3922, 3859, 3811, 3778, 3751, 3717, 3671, 3646, 3579, 3500];
    const P: [i32; 13] = [100, 90, 80, 70, 60, 50, 40, 30, 20, 10, 5, 2, 0];
    if mv >= V[0] {
        return P[0];
    }
    for i in 1..13 {
        if mv >= V[i] {
            let span = V[i - 1] - V[i];
            return P[i] + ((P[i - 1] - P[i]) * (mv - V[i]) + span / 2) / (if span != 0 { span } else { 1 });
        }
    }
    P[12]
}

/// A 64-byte frame: prefix, length byte (payload length + 1), 00, payload.
fn frame(pre: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut f = vec![0u8; 64];
    let h = pre.len();
    f[..h].copy_from_slice(pre);
    f[h] = (payload.len() + 1) as u8;
    let n = payload.len().min(62 - h);
    f[h + 2..h + 2 + n].copy_from_slice(&payload[..n]);
    f
}

/// The payload of a received frame, or None.
fn payload_of(pre: &[u8], r: &[u8]) -> Option<Vec<u8>> {
    let h = pre.len();
    if r.len() < h + 3 || !r.starts_with(pre) {
        return None;
    }
    let len = r[h] as usize;
    if len <= 1 || len + h >= r.len() {
        return None;
    }
    Some(r[h + 2..h + 1 + len].to_vec())
}

/// One request / reply exchange (ask.h `AskHid`): writes `req` and hands each input report that
/// arrives before the deadline to `accept` until it returns true.
fn ask_hid(d: &mut dyn HidIo, req: &[u8], timeout_ms: i64, mut accept: impl FnMut(&[u8]) -> bool) -> bool {
    d.flush();
    if !d.write(req, 500) {
        return false;
    }
    let end = now_ms() as i64 + timeout_ms;
    let mut r = Vec::new();
    loop {
        let left = end - now_ms() as i64;
        if left <= 0 {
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

/// Direct exchange: payload <feature index> <function | 01> <params>.
fn ask_direct(d: &mut dyn HidIo, pre: &[u8], index: u8, params: Vec<u8>) -> Result<Vec<u8>, CenturionErr> {
    let mut p = vec![index, 0x01];
    p.extend_from_slice(&params);
    let mut data = Vec::new();
    let ok = ask_hid(d, &frame(pre, &p), K_WAIT_MS, |r| {
        let Some(pl) = payload_of(pre, r) else { return false };
        if pl.len() < 2 || pl[0] != index {
            return false;
        }
        data = pl[2..].to_vec();
        true
    });
    if ok {
        Ok(data)
    } else {
        Err(CenturionErr::Failed)
    }
}

/// Bridged exchange: the receiver acknowledges (<bridge> 11), the headset answers
/// <bridge> 10 .. .. 00 <index> <function> <data>.
fn ask_bridged(
    d: &mut dyn HidIo,
    pre: &[u8],
    bridge: u8,
    index: u8,
    func: u8,
    params: Vec<u8>,
) -> Result<Vec<u8>, CenturionErr> {
    let size = 3 + params.len();
    let mut p = vec![
        bridge,
        0x11,
        ((size >> 8) & 0x0F) as u8,
        size as u8,
        0x00,
        index,
        ((func << 4) | 0x01) as u8,
    ];
    p.extend_from_slice(&params);
    let mut data = Vec::new();
    let mut acked = false;
    let mut result = CenturionErr::Failed;
    ask_hid(d, &frame(pre, &p), K_WAIT_MS, |r| {
        let Some(pl) = payload_of(pre, r) else { return false };
        if pl.len() >= 4 && pl[0] == 0xFF && pl[1] == bridge && pl[2] == 0x11 {
            result = CenturionErr::Offline;
            return true;
        }
        if pl.len() < 2 || pl[0] != bridge {
            return false;
        }
        if pl[1] == 0x00 {
            if pl.len() >= 4 && pl[3] == 0x00 {
                result = CenturionErr::Offline;
                return true;
            }
            return false;
        }
        if (pl[1] >> 4) != 0x1 {
            return false;
        }
        if (pl[1] & 0x0F) == 0x01 {
            acked = true;
            return false;
        }
        if (pl[1] & 0x0F) != 0x00 || pl.len() < 7 || pl[4] != 0x00 {
            return false;
        }
        if pl[5] == index {
            data = pl[7..].to_vec();
            result = CenturionErr::None;
            return true;
        }
        if pl[5] == 0xFF && pl[6] == index {
            result = CenturionErr::Offline;
            return true;
        }
        false
    });
    // Acknowledged by the receiver but never answered by the headset: off or out of range.
    if result == CenturionErr::Failed && acked {
        result = CenturionErr::Offline;
    }
    if result == CenturionErr::None {
        Ok(data)
    } else {
        Err(result)
    }
}

/// The PRO X 2's fixed battery request for firmware without 0104.
fn ask_legacy(d: &mut dyn HidIo) -> Result<(i32, bool), CenturionErr> {
    let req: Vec<u8> = vec![0x51, 0x08, 0x00, 0x03, 0x1A, 0x00, 0x03, 0x00, 0x04, 0x0A];
    let mut level = -1i32;
    let mut charging = false;
    let mut skips = 0;
    let mut result = CenturionErr::Failed;
    ask_hid(d, &req, K_WAIT_MS, |r| {
        if r.len() < 2 || r[0] != 0x51 {
            return false;
        }
        if r[1] == 0x05 && r.len() >= 7 && r[6] == 0x00 {
            result = CenturionErr::Offline;
            return true;
        }
        if r[1] == 0x03 || r[1] == 0x05 {
            skips += 1;
            return skips >= 4;
        }
        if r[1] == 0x0B && r.len() >= 13 && r[8] == 0x04 && r[10] <= 100 {
            level = r[10] as i32;
            charging = r[12] == 0x02;
            result = CenturionErr::None;
            return true;
        }
        false
    });
    if result == CenturionErr::None {
        Ok((level, charging))
    } else {
        Err(result)
    }
}

// ---- the read sequence ------------------------------------------------------------------------------

thread_local! {
    /// Bridge and battery feature index per collection path, kept while they keep working
    /// (0 = look it up).
    static INDEXES: RefCell<HashMap<String, (u8, u8)>> = RefCell::new(HashMap::new());
}

fn is_centurion_collection(c: &HidColl) -> bool {
    c.page() == 0xFFA0 && c.usage() == 0x0001 && c.in_len() >= 64 && c.out_len() >= 64
}

fn read_battery(d: &mut dyn HidIo, m: &Model, path: &str, s: &mut DeviceStatus) -> CenturionErr {
    INDEXES.with(|idx| {
        let mut idx = idx.borrow_mut();
        let entry = idx.entry(path.to_string()).or_default();
        if entry.0 == 0 {
            // Root function 0 with feature 0003 gives the receiver's bridge index.
            match ask_direct(d, m.prefix, 0x00, vec![0x00, 0x03]) {
                Ok(data) if !data.is_empty() && data[0] != 0 => entry.0 = data[0],
                _ => return CenturionErr::Failed,
            }
        }
        if entry.1 == 0 {
            // Through the bridge, Root function 0 with 0104 gives the battery feature index.
            let mut e = ask_bridged(d, m.prefix, entry.0, 0x00, 0, vec![0x01, 0x04]);
            if let Ok(data) = &e {
                if data.is_empty() || data[0] == 0 {
                    e = Err(CenturionErr::NotSupported);
                }
            }
            if e == Err(CenturionErr::NotSupported) && m.legacy {
                return match ask_legacy(d) {
                    Ok((level, charging)) => {
                        s.percent = level;
                        s.charging = charging;
                        CenturionErr::None
                    }
                    Err(e) => e,
                };
            }
            match e {
                Ok(data) => entry.1 = data[0],
                Err(e) => return e,
            }
        }
        match ask_bridged(d, m.prefix, entry.0, entry.1, 0, vec![]) {
            Ok(data) => {
                if data.is_empty() || data[0] > 100 {
                    entry.1 = 0; // look the feature up again next time
                    return CenturionErr::Failed;
                }
                let state = if data.len() > 2 { data[2] } else { 0 };
                s.percent = data[0] as i32;
                s.charging = state == 1 || state == 2;
                s.full = (state == 3) as i32;
                if m.read_voltage {
                    if let Ok(vdata) = ask_bridged(d, m.prefix, entry.0, entry.1, 1, vec![]) {
                        if vdata.len() >= 2 {
                            let mv = ((vdata[0] as i32) << 8) | vdata[1] as i32;
                            if (2500..=4500).contains(&mv) {
                                s.millivolts = mv;
                                if !s.charging && s.full != 1 {
                                    s.percent = li_ion_percent(mv);
                                }
                            }
                        }
                    }
                }
                CenturionErr::None
            }
            Err(e) => {
                entry.1 = 0; // look the feature up again next time
                e
            }
        }
    })
}

pub fn poll_logitech_centurion(ctx: &mut PollContext) {
    for m in &MODELS {
        if ctx.is_claimed(K_VID, m.pid) {
            continue;
        }
        let colls = ctx.find(K_VID, m.pid, is_centurion_collection);
        if colls.is_empty() {
            continue;
        }
        let mut s = DeviceStatus {
            key: format!("logi-centurion:{}", hex4(m.pid)),
            name: m.name.into(),
            kind: DeviceKind::Headset,
            via: "2.4 GHz receiver".into(),
            grace_sec: 60,
            ..Default::default()
        };
        let mut read = false;
        for c in &colls {
            if let Some(mut d) = ctx.open(c) {
                if read_battery(d.as_mut(), m, &c.path, &mut s) == CenturionErr::None {
                    read = true;
                    break;
                }
            }
        }
        if !read {
            s.connected = false;
            s.percent = -1;
        }
        ctx.add(s, K_VID, m.pid);
    }
}

pub fn poll_logitech_g321(ctx: &mut PollContext) {
    const K_PID: u16 = 0x0B39;
    if ctx.is_claimed(K_VID, K_PID) {
        return;
    }
    let colls = ctx.find(K_VID, K_PID, |c| {
        c.iface == 3 && c.page() == 0xFF00 && c.usage() == 0x0212 && c.feat_len() >= 3 && c.in_len() > 14
    });
    if colls.is_empty() {
        return;
    }
    let mut s = DeviceStatus {
        key: format!("logi-g321:{}", hex4(K_PID)),
        name: "Logitech G321 LIGHTSPEED".into(),
        kind: DeviceKind::Headset,
        via: "2.4 GHz receiver".into(),
        grace_sec: 60,
        connected: false,
        ..Default::default()
    };
    for c in &colls {
        let Some(mut d) = ctx.open(c) else { continue };
        d.flush();
        if !d.set_feature(&[0x24, 0x2B, 0x00]) {
            continue;
        }
        let mut r = Vec::new();
        let end = now_ms() as i64 + 800;
        loop {
            let left = end - now_ms() as i64;
            if left <= 0 || d.read(&mut r, left as u32) < 0 {
                break;
            }
            if r.len() > 14 && r[0] == 0x27 && r[1] == 0x2B && r[2] == 0x00 && r[3] == 0x0B && r[14] <= 100 {
                s.percent = r[14] as i32;
                s.connected = true;
                break;
            }
        }
        if s.connected {
            break;
        }
    }
    ctx.add(s, K_VID, K_PID);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::MockFactory;
    use crate::hid::HidColl;

    fn coll(pid: u16) -> HidColl {
        HidColl {
            path: format!("\\\\?\\hid#vid_046d&pid_{pid:04X}&col01#7&2c1&0&0001#{{...}}"),
            vid: K_VID,
            pid,
            iface: 1,
            caps: crate::hid::HidCaps {
                usage_page: 0xFFA0,
                usage: 0x0001,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A received frame: prefix, length, 00, payload.
    fn reply(pre: &[u8], p: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; 64];
        f[..pre.len()].copy_from_slice(pre);
        f[pre.len()] = (p.len() + 1) as u8;
        f[pre.len() + 2..pre.len() + 2 + p.len()].copy_from_slice(p);
        f
    }

    /// A bridged headset answer: <bridge> 10 <size hi> <size lo> 00 <index> <fn> <data...>.
    fn bridged_reply(pre: &[u8], bridge: u8, index: u8, func: u8, data: &[u8]) -> Vec<u8> {
        let size = 4 + data.len();
        let mut p = vec![bridge, 0x10, ((size >> 8) & 0x0F) as u8, size as u8, 0x00, index, func];
        p.extend_from_slice(data);
        reply(pre, &p)
    }

    #[test]
    fn frame_layout() {
        let f = frame(&[0x51], &[0x02, 0x01]);
        assert_eq!(f[0], 0x51);
        assert_eq!(f[1], 3); // payload length + 1
        assert_eq!(f[2], 0);
        assert_eq!(&f[3..5], &[0x02, 0x01]);
        assert!(f[5..].iter().all(|&b| b == 0));
    }

    #[test]
    fn payload_round_trip() {
        let pre = [0x50u8, 0x23];
        let f = frame(&pre, &[1, 2, 3, 4]);
        assert_eq!(payload_of(&pre, &f), Some(vec![1, 2, 3, 4]));
        // Too short, or a length byte that runs past the frame: rejected.
        assert_eq!(payload_of(&pre, &[0x50, 0x23, 0x02]), None);
        let mut bad = f.clone();
        bad[2] = 0x40;
        assert_eq!(payload_of(&pre, &bad), None);
    }

    #[test]
    fn li_ion_curve() {
        assert_eq!(li_ion_percent(4200), 100);
        assert_eq!(li_ion_percent(4186), 100);
        assert_eq!(li_ion_percent(3751), 30);
        assert_eq!(li_ion_percent(3500), 0);
        assert_eq!(li_ion_percent(3000), 0);
    }

    /// The full centurion exchange for one model: bridge lookup, feature-index lookup, battery.
    fn scripted(prefix: &[u8], bridge: u8) -> Vec<Vec<u8>> {
        vec![
            // direct reply: index 0 echoes, data = [bridge]
            reply(prefix, &[0x00, 0x01, bridge]),
            // bridged ack of the feature-index request
            reply(prefix, &[bridge, 0x11]),
            // bridged answer of the feature-index request: data = [feature index]
            bridged_reply(prefix, bridge, 0x00, 0x00, &[0x02]),
            // bridged ack of the battery request
            reply(prefix, &[bridge, 0x11]),
            // bridged battery answer: [level][..][state 2 = charging]
            bridged_reply(prefix, bridge, 0x02, 0x00, &[64, 0, 0x02]),
        ]
    }

    #[test]
    fn centurion_full_exchange() {
        let mut io = MockFactory::new()
            .with_reads(scripted(&[0x50, 0x23], 0x05));
        let mut ctx = crate::hid::mock::test_ctx(coll(0x0B18), &mut io);
        poll_logitech_centurion(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "logi-centurion:0B18");
        assert_eq!(ctx.out[0].name, "Logitech G522 LIGHTSPEED");
        assert_eq!(ctx.out[0].percent, 64);
        assert!(ctx.out[0].charging);
        assert_eq!(ctx.out[0].grace_sec, 60);
    }

    #[test]
    fn centurion_offline_headset() {
        // The receiver acknowledges the feature-index request but the headset never answers.
        let mut io = MockFactory::new()
            .with_reads(vec![reply(&[0x51], &[0x00, 0x01, 0x03]), reply(&[0x51], &[0x03, 0x11])]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x0AF7), &mut io);
        poll_logitech_centurion(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn centurion_g325_uses_millivolts() {
        // G325: fn 1 answer with a live voltage replaces the coarse percentage.
        let mut io = MockFactory::new().with_reads(vec![
            reply(&[0x50, 0x23], &[0x00, 0x01, 0x04]), // bridge = 4
            reply(&[0x50, 0x23], &[0x04, 0x11]), // ack
            bridged_reply(&[0x50, 0x23], 0x04, 0x00, 0x00, &[0x03]), // feature index 3
            reply(&[0x50, 0x23], &[0x04, 0x11]), // ack
            bridged_reply(&[0x50, 0x23], 0x04, 0x03, 0x00, &[10, 0, 0x00]), // fn 0: 10 %, discharging
            reply(&[0x50, 0x23], &[0x04, 0x11]), // ack
            bridged_reply(&[0x50, 0x23], 0x04, 0x03, 0x01, &[0x0E, 0x5A, 0x00, 0x00]), // fn 1: 3674 mV
        ]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x0B21), &mut io);
        poll_logitech_centurion(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].millivolts, 3674);
        // 3674 mV discharging: interpolated between 3717 (20) and 3671 (10) -> 10 %.
        assert_eq!(ctx.out[0].percent, 11);
    }

    #[test]
    fn g321_replies_with_percent() {
        let mut r = vec![0u8; 15];
        r[0] = 0x27;
        r[1] = 0x2B;
        r[2] = 0x00;
        r[3] = 0x0B;
        r[14] = 88;
        let mut io = MockFactory::new()
            .with_expected_writes(vec![vec![0x24, 0x2B, 0x00]])
            .with_reads(vec![r]);
        let mut ctx = crate::hid::mock::test_ctx(HidColl {
            path: r"\\?\hid#vid_046d&pid_0b39&col03#7&9a1&0&0003#{...}".into(),
            vid: K_VID,
            pid: 0x0B39,
            iface: 3,
            caps: crate::hid::HidCaps {
                usage_page: 0xFF00,
                usage: 0x0212,
                feature_report_byte_length: 67,
                input_report_byte_length: 61,
                ..Default::default()
            },
            ..Default::default()
        }, &mut io);
        poll_logitech_g321(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "logi-g321:0B39");
        assert_eq!(ctx.out[0].percent, 88);
        assert!(ctx.out[0].connected);
    }

    #[test]
    fn g321_no_reply_is_off() {
        let mut io = MockFactory::new()
            .with_expected_writes(vec![vec![0x24, 0x2B, 0x00]]);
        let mut ctx = crate::hid::mock::test_ctx(HidColl {
            path: r"\\?\hid#vid_046d&pid_0b39&col03#7&9a1&0&0003#{...}".into(),
            vid: K_VID,
            pid: 0x0B39,
            iface: 3,
            caps: crate::hid::HidCaps {
                usage_page: 0xFF00,
                usage: 0x0212,
                feature_report_byte_length: 67,
                input_report_byte_length: 61,
                ..Default::default()
            },
            ..Default::default()
        }, &mut io);
        poll_logitech_g321(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, -1);
    }
}
