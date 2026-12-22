//! AULA X9 Ultra, verified on receiver 320F:22A0, FF1C:0092, 64-byte reports.
//! This receiver ID is shared with V9 mice, so do not infer the model from the ID.
//! Protocol reference: https://github.com/HeyOkay/HaloBattery/issues/325 and
//! https://github.com/ahmedkhursheed23/HaloBattery/blob/main/providers/lofree.py
//! Independently verified: START 01, battery 1A, END 02, report ID 04.
//! Battery reply byte 8 = percent, byte 9 = 0 battery / 1 charging / 2 full.
//! The receiver caches the level. A pushed AA link-down frame marks it asleep;
//! lack of a heartbeat is NOT proof of disconnection. Zero is an uninitialised cache.
//! Only read-state transactions; no settings, pairing or firmware commands.
//! Port of src/drivers/aula_mouse.cpp + aula_mouse_protocol.h.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x320F;
const PID: u16 = 0x22A0;

/// A 64-byte request: report ID 4, command at byte 3, zeros elsewhere.
fn request(cmd: u8) -> Vec<u8> {
    let mut r = vec![0u8; 64];
    r[0] = 4;
    r[3] = cmd;
    r
}

/// The receiver pushes link-state heartbeats between transactions.
fn is_heartbeat(r: &[u8]) -> bool {
    r.len() >= 9 && r[0] == 4 && r[1] == 0xAA && r[2] == 0 && r[3] == 0xAA &&
        (r[8] == 0 || r[8] == 0xFF)
}

fn is_reply(r: &[u8], cmd: u8) -> bool {
    r.len() >= 8 && r[0] == 4 && r[1] == 0 && r[2] == 0 && r[3] == cmd &&
        r[4] == 0 && r[5] == 0 && r[6] == 0 && r[7] == 0
}

/// Battery reply: byte 8 = percent (1..100), byte 9 = 0 battery / 1 charging / 2 full.
fn parse_battery(r: &[u8], percent: &mut i32, charging: &mut bool) -> bool {
    if r.len() < 10 || !is_reply(r, 0x1A) || r[8] == 0 || r[8] > 100 || r[9] > 2 {
        return false;
    }
    *percent = r[8] as i32;
    *charging = r[9] != 0;
    true
}

/// Waits for the reply to `cmd` until `end`, consuming heartbeats (which set `link_down`).
fn wait_reply(d: &mut dyn HidIo, cmd: u8, end: u64, reply: &mut Vec<u8>, link_down: &mut bool) -> bool {
    while now_ms() < end {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            break;
        }
        let mut r = Vec::new();
        if d.read(&mut r, left.max(1) as u32) < 0 {
            continue;
        }
        if is_heartbeat(&r) {
            *link_down = r[8] == 0;
            continue;
        }
        if is_reply(&r, cmd) && (cmd != 0x1A || r.len() >= 10) {
            *reply = r;
            return true;
        }
    }
    false
}

/// The whole transaction, including cleanup, is bounded to one second.
fn read_battery(d: &mut dyn HidIo, percent: &mut i32, charging: &mut bool, link_down: &mut bool) -> bool {
    d.flush();
    let end = now_ms() + 1000;
    let mut reply = Vec::new();
    if !d.write(&request(1), 150) {
        return false;
    }
    let started = wait_reply(d, 1, end - 550, &mut reply, link_down);
    let mut valid = false;
    if started && d.write(&request(0x1A), 150) &&
        wait_reply(d, 0x1A, end - 200, &mut reply, link_down) {
        valid = parse_battery(&reply, percent, charging);
    }
    // End even after a missing acknowledgement, to leave no transaction open.
    if d.write(&request(2), 100) {
        wait_reply(d, 2, end, &mut reply, link_down);
    }
    valid
}

pub fn poll_aula_mouse(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    for c in ctx.find(VID, PID, |c| {
        c.iface == 1 && c.page() == 0xFF1C && c.usage() == 0x0092 &&
            c.in_len() == 64 && c.out_len() == 64
    }) {
        if hid_product(&c) != "AULA-8K Dongle" {
            continue;
        }
        let Some(mut d) = ctx.open(&c) else { continue };
        let mut s = DeviceStatus::default();
        s.key = "aula_mouse:320F:22A0".into();
        s.name = "AULA wireless mouse (X9 / V9)".into();
        s.kind = DeviceKind::Mouse;
        s.via = "2.4 GHz receiver".into();
        s.grace_sec = 1800;
        let mut link_down = false;
        let mut percent = -1i32;
        let mut charging = false;
        if read_battery(d.as_mut(), &mut percent, &mut charging, &mut link_down) && !link_down {
            s.percent = percent;
            s.charging = charging;
        } else {
            s.asleep = true;
        }
        ctx.add(s, VID, PID);
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::test_seam::with_product;

    fn coll() -> HidColl {
        HidColl {
            vid: VID, pid: PID, iface: 1, path: "aula-8k".into(),
            caps: HidCaps { usage_page: 0xFF1C, usage: 0x0092,
                input_report_byte_length: 64, output_report_byte_length: 64, ..Default::default() },
            ..Default::default()
        }
    }

    fn reply(cmd: u8, percent: u8, charging: u8) -> Vec<u8> {
        let mut r = vec![0u8; 12];
        r[0] = 4;
        r[3] = cmd;
        r[8] = percent;
        r[9] = charging;
        r
    }

    fn heartbeat(link_up: bool) -> Vec<u8> {
        let mut r = vec![0u8; 12];
        r[0] = 4;
        r[1] = 0xAA;
        r[3] = 0xAA;
        r[8] = if link_up { 0xFF } else { 0 };
        r
    }

    #[test]
    fn protocol_frames() {
        let q = request(0x1A);
        assert_eq!(q.len(), 64);
        assert_eq!(q[0], 4);
        assert_eq!(q[3], 0x1A);
        assert!(q[1] == 0 && q[2] == 0 && q[4..].iter().all(|&b| b == 0),
            "rest of the frame is zero (report id and command aside)");
        assert!(is_heartbeat(&heartbeat(true)));
        assert!(is_heartbeat(&heartbeat(false)));
        assert!(!is_heartbeat(&reply(1, 0, 0)), "a battery reply is not a heartbeat");
        assert!(is_reply(&reply(1, 0, 0), 1));
        assert!(!is_reply(&reply(2, 0, 0), 1), "wrong command");
        let mut percent = -1;
        let mut charging = false;
        assert!(parse_battery(&reply(0x1A, 75, 1), &mut percent, &mut charging));
        assert_eq!(percent, 75);
        assert!(charging);
        assert!(!parse_battery(&reply(0x1A, 0, 0), &mut percent, &mut charging), "zero is an uninitialised cache");
        assert!(!parse_battery(&reply(0x1A, 101, 0), &mut percent, &mut charging), "percent out of range");
        assert!(!parse_battery(&reply(0x1A, 50, 3), &mut percent, &mut charging), "charge state out of range");
        assert!(!parse_battery(&reply(0x1A, 50, 0)[..9], &mut percent, &mut charging), "short buffer");
    }

    #[test]
    fn happy_path_full_transaction() {
        // START 01 ack, battery 1A, END 02 ack, with a heartbeat in between.
        let mut io = MockFactory::new().with_reads(vec![
            reply(1, 0, 0),
            heartbeat(true),
            reply(0x1A, 88, 1),
            reply(2, 0, 0),
        ]);
        let mut ctx = test_ctx(coll(), &mut io);
        with_product("AULA-8K Dongle", || poll_aula_mouse(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "aula_mouse:320F:22A0");
        assert_eq!(s.name, "AULA wireless mouse (X9 / V9)");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.percent, 88);
        assert!(s.charging);
        assert!(!s.asleep);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID));
        let w = io.writes();
        assert_eq!(w.len(), 3, "START, battery, END");
        assert_eq!((w[0][0], w[0][3]), (4, 1));
        assert_eq!((w[1][0], w[1][3]), (4, 0x1A));
        assert_eq!((w[2][0], w[2][3]), (4, 2));
    }

    #[test]
    fn link_down_marks_asleep() {
        // The transaction completes but a pushed heartbeat says the mouse left the link.
        let mut io = MockFactory::new().with_reads(vec![
            reply(1, 0, 0),
            heartbeat(false), // link down
            reply(0x1A, 88, 0),
            reply(2, 0, 0),
        ]);
        let mut ctx = test_ctx(coll(), &mut io);
        with_product("AULA-8K Dongle", || poll_aula_mouse(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn silent_receiver_is_listed_asleep() {
        let mut io = MockFactory::new(); // no replies: every wait times out
        let mut ctx = test_ctx(coll(), &mut io);
        with_product("AULA-8K Dongle", || poll_aula_mouse(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert!(ctx.is_claimed(VID, PID));
    }

    #[test]
    fn wrong_product_string_is_left_to_other_drivers() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll(), &mut io);
        with_product("Some Other 8K Dongle", || poll_aula_mouse(&mut ctx));
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID));
    }
}