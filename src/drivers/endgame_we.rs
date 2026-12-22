//! Endgame Gear XM2we on its original 2.4 GHz receiver (3367:1961), not the newer 4K dongle
//! (endgame.rs). Ported from HaloBattery (github.com/HeyOkay/HaloBattery, providers/endgame_we.py,
//! MIT; verified there on hardware), itself from github.com/okms/xm2we-linux (PROTOCOL.md:
//! framing, battery).
//!   Request: 17-byte feature report 08 on FF02:0002: [08][op][00 x14][checksum], sum of all 17
//!            bytes = 0x55.
//!   Reply:   17-byte input report 09 on FF01:0000 of the same receiver:
//!            [09][op][00 00 00][size][payload].
//!   op 04 = battery: payload [percent][charging 0/1]; op 03 = radio link: payload [1 = mouse
//!   linked].
//! Only these two status queries are sent; no configuration or EEPROM writes. Battery is read
//! first because the link can drop as the charger goes in.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const K_VID: u16 = 0x3367;
const K_PIDS: [u16; 2] = [0x1960, 0x1961];
const K_BATTERY: u8 = 0x04;
const K_LINK: u8 = 0x03;

// ---- pure protocol helpers (kept I/O-free so a captured frame can be checked in a unit test) -------

/// 17-byte feature frame: report 08, op, zeroed body, checksum so the sum of all 17 bytes = 0x55.
fn frame(op: u8) -> Vec<u8> {
    let mut d = vec![0u8; 17];
    d[0] = 0x08;
    d[1] = op;
    let sum: u32 = d[..16].iter().map(|&b| b as u32).sum();
    d[16] = (0x55u32.wrapping_sub(sum)) as u8;
    d
}

/// The payload of a 17-byte reply for `op`, when the frame passes every check.
fn payload(r: &[u8], op: u8) -> Option<Vec<u8>> {
    if r.len() < 17 || r[0] != 0x09 || r[1] != op || r[2] != 0 || r[3] != 0 || r[4] != 0 {
        return None;
    }
    let sum: u32 = r[..17].iter().map(|&b| b as u32).sum();
    if (sum & 0xFF) != 0x55 {
        return None;
    }
    let size = r[5] as usize;
    if !(1..=10).contains(&size) || r.len() < 6 + size {
        return None;
    }
    Some(r[6..6 + size].to_vec())
}

/// The receiver part of a collection path: the two collections of one receiver differ only in
/// "&colNN" and the last "&NNNN" of the instance part.
fn receiver_key(path: &str) -> String {
    let p = path.to_lowercase();
    let a = p.find('#');
    let b = a.and_then(|a| p[a + 1..].find('#').map(|i| a + 1 + i));
    let e = b.and_then(|b| p[b + 1..].find('#').map(|i| b + 1 + i));
    let (Some(a), Some(b), Some(e)) = (a, b, e) else { return p };
    let hw = p[a + 1..b].to_string();
    let inst = p[b + 1..e].to_string();
    // erase("&col", 6) from the hardware id
    let hw = match hw.find("&col") {
        Some(col) => format!("{}{}", &hw[..col], &hw[col + 6..]),
        None => hw,
    };
    let inst = match inst.rfind('&') {
        Some(amp) => inst[..amp].to_string(),
        None => inst,
    };
    format!("{hw}#{inst}")
}

// ---- the query ---------------------------------------------------------------------------------------

/// Set the feature frame on `feat`, then collect input reports on `in` until the reply arrives.
fn query(feat: &mut dyn HidIo, inp: &mut dyn HidIo, op: u8) -> Option<Vec<u8>> {
    inp.flush();
    if !feat.set_feature(&frame(op)) {
        return None;
    }
    let end = now_ms() as i64 + 400;
    let mut r = Vec::new();
    loop {
        let left = end - now_ms() as i64;
        if left <= 0 {
            return None;
        }
        if inp.read(&mut r, left as u32) < 0 {
            return None;
        }
        if let Some(p) = payload(&r, op) {
            return Some(p);
        }
    }
}

fn is_input_collection(c: &HidColl) -> bool {
    c.page() == 0xFF01 && c.usage() == 0x0000 && c.in_len() >= 17
}

fn is_feature_collection(c: &HidColl) -> bool {
    c.page() == 0xFF02 && c.usage() == 0x0002 && c.feat_len() >= 17
}

pub fn poll_endgame_we(ctx: &mut PollContext) {
    for &pid in &K_PIDS {
        if ctx.is_claimed(K_VID, pid) {
            continue;
        }
        let ins = ctx.find(K_VID, pid, is_input_collection);
        for f in ctx.find(K_VID, pid, is_feature_collection) {
            let Some(in_coll) = ins.iter().find(|i| receiver_key(&i.path) == receiver_key(&f.path)) else {
                continue; // without the reply collection nothing is sent
            };
            let Some(mut feat) = ctx.open_feature_only(&f) else { continue };
            let Some(mut inp) = ctx.open(in_coll) else { continue };
            // Battery first: the link can drop as the charger goes in.
            let battery = query(feat.as_mut(), inp.as_mut(), K_BATTERY);
            let link = query(feat.as_mut(), inp.as_mut(), K_LINK);
            let Some(battery) = battery.filter(|b| !b.is_empty() && b[0] <= 100) else { continue };
            let mut s = DeviceStatus {
                key: format!("endgame:{}", hex4(pid)),
                name: "Endgame Gear XM2we".into(),
                kind: DeviceKind::Mouse,
                via: "2.4 GHz receiver".into(),
                grace_sec: 1800,
                ..Default::default()
            };
            let charging = battery.len() > 1 && battery[1] == 1;
            if charging || link.as_ref().map_or(false, |l| !l.is_empty() && l[0] == 1) {
                s.percent = battery[0] as i32;
                s.charging = charging;
            } else {
                s.asleep = true; // the receiver answered, the mouse is not linked: keep the last value
            }
            ctx.add(s, K_VID, pid);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::MockFactory;
    use crate::hid::HidColl;

    /// A reply frame for `op` with the given payload, checksum included.
    fn reply(op: u8, body: &[u8]) -> Vec<u8> {
        let mut r = vec![0u8; 17];
        r[0] = 0x09;
        r[1] = op;
        r[5] = body.len() as u8;
        r[6..6 + body.len()].copy_from_slice(body);
        let sum: u32 = r[..16].iter().map(|&b| b as u32).sum();
        r[16] = (0x55u32.wrapping_sub(sum)) as u8;
        r
    }

    #[test]
    fn frames_checksum_to_0x55() {
        let f = frame(0x04);
        assert_eq!(f.len(), 17);
        assert_eq!(f[0], 0x08);
        assert_eq!(f[1], 0x04);
        assert_eq!(f[..16].iter().map(|&b| b as u32).sum::<u32>() + f[16] as u32 & 0xFF, 0x55);
        assert!(f[2..16].iter().all(|&b| b == 0)); // only report id, op and the checksum
    }

    #[test]
    fn payload_accepts_and_rejects() {
        let r = reply(0x04, &[72, 1]);
        assert_eq!(payload(&r, 0x04), Some(vec![72, 1]));
        // Wrong op, wrong report id, bad checksum, zero size: all rejected.
        assert_eq!(payload(&r, 0x03), None);
        let mut bad = r.clone();
        bad[0] = 0x0A;
        assert_eq!(payload(&bad, 0x04), None);
        let mut bad = r.clone();
        bad[16] = bad[16].wrapping_add(1);
        assert_eq!(payload(&bad, 0x04), None);
        let mut bad = r;
        bad[5] = 0;
        assert_eq!(payload(&bad, 0x04), None);
    }

    #[test]
    fn receiver_key_strips_collection_and_instance_suffix() {
        assert_eq!(
            receiver_key(r"\\?\hid#vid_3367&pid_1961&col01#7&1a2b3c4d&0&0000#{...}"),
            receiver_key(r"\\?\hid#vid_3367&pid_1961&col05#7&1a2b3c4d&0&0001#{...}")
        );
    }

    fn coll(pid: u16, page: u16, usage: u16, feat: u16, col: u8) -> HidColl {
        HidColl {
            path: format!("\\\\?\\hid#vid_3367&pid_{pid:04X}&col{col:02}#7&1a2b3c4d&0&0000#{{88bae600}}"),
            vid: K_VID,
            pid,
            iface: 1,
            caps: crate::hid::HidCaps {
                usage_page: page,
                usage,
                input_report_byte_length: 17,
                output_report_byte_length: 17,
                feature_report_byte_length: feat,
            },
            ..Default::default()
        }
    }

    #[test]
    fn poll_reports_battery_and_charging() {
        let mut io = MockFactory::new()
            .with_feature_reads(vec![
                { let mut v = vec![0u8; 17]; v[0] = 8; v },
            ])
            .with_expected_writes(vec![frame(0x04)])
            .with_reads(vec![reply(0x04, &[72, 0]), reply(0x03, &[1])]);
        let mut ctx = crate::hid::mock::test_ctx(
            coll(0x1961, 0xFF02, 0x0002, 17, 1),
            &mut io,
        );
        ctx.colls.push(coll(0x1961, 0xFF01, 0x0000, 0, 2));
        poll_endgame_we(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "endgame:1961");
        assert_eq!(ctx.out[0].percent, 72);
        assert!(!ctx.out[0].charging && !ctx.out[0].asleep);
    }

    #[test]
    fn sleeping_mouse_keeps_last_value() {
        // Battery answers but the link query reports not linked: asleep, no percent.
        let mut io = MockFactory::new()
            .with_expected_writes(vec![frame(0x04), frame(0x03)])
            .with_reads(vec![reply(0x04, &[30, 0]), reply(0x03, &[0])]);
        let mut ctx = crate::hid::mock::test_ctx(
            coll(0x1960, 0xFF02, 0x0002, 17, 1),
            &mut io,
        );
        ctx.colls.push(coll(0x1960, 0xFF01, 0x0000, 0, 2));
        poll_endgame_we(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn no_reply_collection_no_query() {
        // Only the feature collection: nothing is sent, nothing reported.
        let mut io = MockFactory::new();
        let mut ctx = crate::hid::mock::test_ctx(coll(0x1961, 0xFF02, 0x0002, 17, 1), &mut io);
        poll_endgame_we(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.writes().len(), 0);
    }
}
