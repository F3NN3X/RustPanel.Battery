//! CHERRY MX 3.0S Wireless on its 2.4 GHz dongle (USB 046A:00EA, "MX 3.0S Dongle") or on the USB
//! cable (046A:00E3, "MX 3.0S Wireless Keyboard"). Over Bluetooth Windows' own level is used instead.
//! CHERRY MX-LP 2.1 Compact Wireless uses the same query on its 2.4 GHz dongle (046A:01B7)
//! and USB cable (046A:01B2).
//!
//! Both expose a 64-byte vendor channel on usage page FF1C, usage 0092 (a second FF1C:0092
//! collection with 9-byte reports is not used). The framing and the battery command come from the
//! community tool B1Chat/BatteryWatch (MIT), which verified them on the CHERRY PIXIU 75 receiver
//! (046A:01E4); the CHERRY MX 3.0S Wireless uses the same usage page, usage and report size.
//!
//!   frame:  [0] report ID 4, [1..2] checksum (LE) = sum(bytes[3..end]) & 0xFFFF, [3] type, [4..] payload
//!   query:  type 0x1A, payload 03 00 00 55 (read-only status request)
//!   reply:  [0] 4, [3] 0x1A, [8] battery percent, [9] non-zero while USB powered
//!
//! On a real MX-LP 2.1 receiver, an acknowledgement (type 0xAA) preceded the status reply (type 0x1A),
//! which contained 0x21 in byte 8 (33%). The MX 3.0S receiver was also verified on hardware.
//! The MX-LP 2.1 cable returned the same level and set byte 9 to 0x01 while USB powered.
//! The MX 3.0S cable (00E3) uses the same channel layout and is assumed to answer the same query.
//!
//! Also: Cherry XTRFY 1K Mouse Receiver (046A:0330) and the mouse paired to it. The receiver
//! exposes a 17-byte vendor channel on usage page FF02, usage 0002 (in 17 / out 17). It speaks the
//! shared CompX framing also used by the Corsair Sabre V2 Pro (1B1C:2B2A) and the Areson
//! receivers: 17-byte frames, report ID 08, checksum = 0x55 - sum of the first 16 bytes. Two
//! read-only commands are sent, nothing else:
//!   query:  [08][cmd][00 ...][checksum]
//!     03 = link status -> [6] non-zero while the mouse is connected
//!     04 = GetPower    -> [6] percent, [7] charging, [8..9] millivolts (big endian)
//!   reply:  arrives on the same collection.
//! Captured live from a Cherry XTRFY 1K Mouse Receiver with the mouse at 95% / 4084 mV:
//!   08 04 00 00 00 02 5f 00 0f f4 00 00 00 00 00 00 e5
//! Port of src/drivers/cherry.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x046A; // CHERRY
const PAGE: u16 = 0xFF1C;
const USAGE: u16 = 0x0092;
const LEN: usize = 64; // report length including the report ID
const REPORT_ID: u8 = 0x04;
const STATUS_TYPE: u8 = 0x1A;

struct Model {
    key: &'static str,
    name: &'static str,
    receiver_pid: u16,
    cable_pid: u16,
}

const MODELS: [Model; 2] = [
    Model { key: "cherry:mx30s", name: "CHERRY MX 3.0S Wireless", receiver_pid: 0x00EA, cable_pid: 0x00E3 },
    Model { key: "cherry:mxlp21", name: "CHERRY MX-LP 2.1 Compact Wireless", receiver_pid: 0x01B7, cable_pid: 0x01B2 },
];

struct Transport {
    pid: u16,
    via: &'static str,
}

/// The one and only frame this driver ever sends.
fn build_query() -> Vec<u8> {
    let mut f = vec![0u8; LEN];
    f[0] = REPORT_ID;
    f[3] = STATUS_TYPE;
    f[4] = 0x03;
    f[7] = 0x55;
    let sum: u16 = f[3..].iter().map(|&b| b as u16).sum();
    f[1] = (sum & 0xFF) as u8;
    f[2] = ((sum >> 8) & 0xFF) as u8;
    f
}

fn is_status_reply(r: &[u8]) -> bool {
    r.len() >= 10 && r[0] == REPORT_ID && r[3] == STATUS_TYPE
}

/// Sends the status query on one collection. Returns false when nothing usable answered.
fn query(d: &mut dyn HidIo, reply: &mut Vec<u8>) -> bool {
    d.flush();
    let q = build_query();
    // The dongle only answers while the keyboard is awake: two tries, well under a second in all.
    for _attempt in 0..2 {
        if !d.write(&q, 300) {
            return false;
        }
        let end = now_ms() + 400;
        loop {
            let left = (end as i64 - now_ms() as i64) as i32;
            if left <= 0 {
                break;
            }
            let mut r = Vec::new();
            if d.read(&mut r, left as u32) < 0 {
                break;
            }
            if is_status_reply(&r) {
                *reply = r;
                return true;
            }
        }
    }
    false
}

fn poll_cherry_keyboard(ctx: &mut PollContext, model: &Model) {
    // Prefer the cable when available and report at most one entry for this model.
    let transports = [
        Transport { pid: model.cable_pid, via: "USB cable" },
        Transport { pid: model.receiver_pid, via: "2.4 GHz receiver" },
    ];
    for transport in transports {
        if transport.pid == 0 || ctx.is_claimed(VID, transport.pid) {
            continue;
        }
        for c in ctx.find(VID, transport.pid, |c| {
            c.page() == PAGE && c.usage() == USAGE && c.in_len() == LEN as u16 && c.out_len() == LEN as u16
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let mut reply = Vec::new();
            // Keyboard off or asleep: show nothing (last value is kept for a while).
            if !query(d.as_mut(), &mut reply) {
                continue;
            }
            let mut s = DeviceStatus::default();
            s.key = model.key.into();
            s.name = model.name.into();
            s.kind = DeviceKind::Keyboard;
            s.via = transport.via.into();
            if reply[8] <= 100 {
                s.percent = reply[8] as i32;
                s.charging = reply[9] != 0; // USB powered, i.e. plugged in
            } else {
                s.asleep = true; // answered without a usable level
            }
            s.grace_sec = 1800; // the dongle stops answering while the keyboard sleeps
            ctx.add(s, VID, transport.pid);
            return;
        }
    }
}

// ---- Cherry XTRFY 1K Mouse Receiver -------------------------------------------------------------

const XTRFY_PID: u16 = 0x0330;
const XTRFY_LEN: usize = 17;
const XTRFY_REPORT_ID: u8 = 0x08;
const XTRFY_LINK: u8 = 0x03;
const XTRFY_POWER: u8 = 0x04;

fn compx_checksum(b: &[u8]) -> u8 {
    let sum: u16 = b[..16].iter().map(|&x| x as u16).sum();
    0x55u8.wrapping_sub(sum as u8)
}

fn xtrfy_query(cmd: u8) -> Vec<u8> {
    let mut f = vec![0u8; XTRFY_LEN];
    f[0] = XTRFY_REPORT_ID;
    f[1] = cmd;
    f[XTRFY_LEN - 1] = compx_checksum(&f);
    f
}

fn xtrfy_checksum_ok(r: &[u8]) -> bool {
    if r.len() != XTRFY_LEN {
        return false;
    }
    r[XTRFY_LEN - 1] == compx_checksum(r)
}

/// One command/reply exchange on the FF02:0002 collection. Fills `r` when a well-formed reply to
/// exactly this command arrived.
fn xtrfy_exchange(d: &mut dyn HidIo, cmd: u8, r: &mut Vec<u8>) -> bool {
    d.flush();
    if !d.write(&xtrfy_query(cmd), 300) {
        return false;
    }
    let end = now_ms() + 500;
    loop {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            return false;
        }
        let mut frame = Vec::new();
        if d.read(&mut frame, left as u32) < 0 {
            return false;
        }
        if frame.len() == XTRFY_LEN && frame[0] == XTRFY_REPORT_ID && frame[1] == cmd && xtrfy_checksum_ok(&frame) {
            *r = frame;
            return true;
        }
    }
}

fn poll_cherry_xtrfy(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, XTRFY_PID) {
        return;
    }
    for c in ctx.find(VID, XTRFY_PID, |c| {
        c.page() == 0xFF02 && c.usage() == 0x0002 && c.in_len() == XTRFY_LEN as u16 && c.out_len() == XTRFY_LEN as u16
    }) {
        let Some(mut d) = ctx.open(&c) else { return };
        let mut s = DeviceStatus::default();
        let mut r = Vec::new();
        let mut answered = false;
        // Check whether the mouse is switched on and linked before asking it for power.
        if xtrfy_exchange(d.as_mut(), XTRFY_LINK, &mut r) {
            answered = true;
            s.connected = r[6] != 0;
        }
        if (!answered || s.connected) && xtrfy_exchange(d.as_mut(), XTRFY_POWER, &mut r) {
            answered = true;
            s.connected = true;
            if r[6] <= 100 {
                s.percent = r[6] as i32;
            }
            s.charging = r[7] != 0;
            s.millivolts = ((r[8] as i32) << 8) | r[9] as i32;
        } else if answered && s.connected {
            s.asleep = true; // linked, but no usable power reply
        }
        if !answered {
            return; // silent: mouse switched off or asleep; the last value is kept
        }
        if !s.connected {
            ctx.claim(VID, XTRFY_PID);
            return;
        }
        s.key = "cherry:xtrfy".into();
        s.name = "Cherry XTRFY wireless mouse".into();
        s.kind = DeviceKind::Mouse;
        s.via = "2.4 GHz receiver".into();
        s.grace_sec = 1800; // existing UI keeps the last reading, dimmed, while the mouse sleeps
        ctx.add(s, VID, XTRFY_PID);
        return;
    }
}

pub fn poll_cherry(ctx: &mut PollContext) {
    for model in &MODELS {
        poll_cherry_keyboard(ctx, model);
    }
    poll_cherry_xtrfy(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn keyboard_coll(pid: u16) -> HidColl {
        HidColl {
            vid: VID, pid, iface: 1, path: format!("cherry-{pid:04X}"),
            caps: HidCaps { usage_page: PAGE, usage: USAGE,
                input_report_byte_length: LEN as u16, output_report_byte_length: LEN as u16,
                ..Default::default() },
            ..Default::default()
        }
    }

    fn status_reply(percent: u8, charging: u8) -> Vec<u8> {
        let mut r = vec![0u8; 12];
        r[0] = REPORT_ID;
        r[3] = STATUS_TYPE;
        r[8] = percent;
        r[9] = charging;
        r
    }

    fn xtrfy_coll() -> HidColl {
        HidColl {
            vid: VID, pid: XTRFY_PID, iface: 1, path: "cherry-xtrfy".into(),
            caps: HidCaps { usage_page: 0xFF02, usage: 0x0002,
                input_report_byte_length: XTRFY_LEN as u16, output_report_byte_length: XTRFY_LEN as u16,
                ..Default::default() },
            ..Default::default()
        }
    }

    /// A CompX frame: report 08, cmd, zeros, checksum = 0x55 - sum(bytes 0..15).
    fn xtrfy_reply(cmd: u8, percent: u8, charging: u8, mv: u16) -> Vec<u8> {
        let mut f = vec![0u8; XTRFY_LEN];
        f[0] = XTRFY_REPORT_ID;
        f[1] = cmd;
        f[6] = percent;
        f[7] = charging;
        f[8] = (mv >> 8) as u8;
        f[9] = (mv & 0xFF) as u8;
        f[XTRFY_LEN - 1] = compx_checksum(&f);
        f
    }

    #[test]
    fn query_frame_checksum() {
        let q = build_query();
        assert_eq!(q.len(), LEN);
        // checksum = 0x1A + 0x03 + 0x55 = 0x72, little endian in bytes 1..2
        assert_eq!(&q[0..8], &[0x04, 0x72, 0x00, 0x1A, 0x03, 0x00, 0x00, 0x55]);
    }

    #[test]
    fn mx30s_cable_preferred_over_receiver() {
        // Both the cable and the receiver are present; the cable answers first.
        let mut io = MockFactory::new().with_reads(vec![status_reply(77, 1)]);
        let mut ctx = test_ctx(keyboard_coll(0x00E3), &mut io);
        ctx.colls.push(keyboard_coll(0x00EA));
        poll_cherry(&mut ctx);
        // Only the mx30s entry (the mxlp21 pid is not present).
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "cherry:mx30s");
        assert_eq!(s.name, "CHERRY MX 3.0S Wireless");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.via, "USB cable");
        assert_eq!(s.percent, 77);
        assert!(s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, 0x00E3));
        assert_eq!(io.writes()[0][0..8], build_query()[0..8]);
    }

    #[test]
    fn receiver_when_no_cable() {
        let mut io = MockFactory::new().with_reads(vec![status_reply(33, 0)]);
        let mut ctx = test_ctx(keyboard_coll(0x00EA), &mut io);
        poll_cherry(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].via, "2.4 GHz receiver");
        assert_eq!(ctx.out[0].percent, 33);
        assert!(!ctx.out[0].charging);
    }

    #[test]
    fn answered_without_a_usable_level_is_asleep() {
        let r = status_reply(200, 0); // percent above 100: not a usable level
        let mut io = MockFactory::new().with_reads(vec![r]);
        let mut ctx = test_ctx(keyboard_coll(0x00E3), &mut io);
        poll_cherry(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep, "answered without a usable level");
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn xtrfy_link_and_power() {
        // The captured XTRFY exchange: link status (byte 6 = 1: connected), then power.
        let link = xtrfy_reply(XTRFY_LINK, 1, 0, 0);
        let mut io = MockFactory::new().with_reads(vec![
            link,
            xtrfy_reply(XTRFY_POWER, 95, 0, 4084),
        ]);
        let mut ctx = test_ctx(xtrfy_coll(), &mut io);
        poll_cherry(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "cherry:xtrfy");
        assert_eq!(s.name, "Cherry XTRFY wireless mouse");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.percent, 95);
        assert!(!s.charging);
        assert_eq!(s.millivolts, 4084);
        assert!(s.connected);
        assert_eq!(s.grace_sec, 1800);
        let w = io.writes();
        assert_eq!(w.len(), 2);
        assert_eq!((w[0][0], w[0][1]), (XTRFY_REPORT_ID, XTRFY_LINK));
        assert_eq!((w[1][0], w[1][1]), (XTRFY_REPORT_ID, XTRFY_POWER));
        assert_eq!(w[0].len(), XTRFY_LEN);
    }

    #[test]
    fn xtrfy_not_linked_claims_without_status() {
        let link = xtrfy_reply(XTRFY_LINK, 0, 0, 0); // byte 6 = 0: not connected
        let mut io = MockFactory::new().with_reads(vec![link]);
        let mut ctx = test_ctx(xtrfy_coll(), &mut io);
        poll_cherry(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VID, XTRFY_PID));
        assert_eq!(io.writes().len(), 1, "power query skipped when not linked");
    }

    #[test]
    fn xtrfy_silent_keeps_last_value() {
        let mut io = MockFactory::new(); // no replies
        let mut ctx = test_ctx(xtrfy_coll(), &mut io);
        poll_cherry(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, XTRFY_PID), "silent: nothing claimed, last value kept");
    }
}