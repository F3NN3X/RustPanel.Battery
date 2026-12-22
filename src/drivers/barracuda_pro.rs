//! Razer Barracuda Pro on its 2.4 GHz receiver (1532:053A): the Razer "PA" protocol family.
//!
//! Ported from HaloBattery (github.com/HeyOkay/HaloBattery, providers/barracuda.py, MIT; tested
//! there on a real Barracuda Pro); the wire layout was read off a USB capture of Razer Synapse
//! refreshing the battery page (port of src/drivers/barracuda_pro.cpp). The Barracuda X (2022)
//! and BlackShark headsets live in the razer drivers.
//!   vendor collection FF00, outLen >= 64, 64-byte reports:
//!   query:  [01][80][08]['P']['A'][08][08][03][cmd]
//!   remote: [01][80][07]['P']['A'][0E][08][02][E1][1 on / 0 off] — switched on for one query
//!           and off again, as Synapse does; it is not stored on the headset
//!   reply:  [01][80][len]['P']['I'][08][..] with [13] = command echo, [14] = 01/02,
//!           [15] = length (1..32), [16] = data
//!   cmd 21 = battery percent, cmd 2A = charging.
//! The LED is parked on (up to 3 tries, sleeping 150*(n+1) ms between failures) before the
//! queries and off afterwards; stale reports are drained (<= 8 reads, 20 ms each) before every
//! write. Each query gets 4 attempts with 6 reads (150 ms timeout) each. The charging query is
//! only sent when the battery query answered. If the level never answers (or is above 100), the
//! headset is listed as connected=false (receiver present, headset off or out of range) rather
//! than dropping the entry, so the generic fallback does not take over. Grace 600 s.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidColl, HidIo, PollContext};
use crate::win::sleep_ms;

const VID: u16 = 0x1532;
const PID: u16 = 0x053A;
const CMD_BATTERY: u8 = 0x21;
const CMD_CHARGING: u8 = 0x2A;

fn is_receiver_collection(c: &HidColl) -> bool {
    c.page() == 0xFF00 && c.out_len() >= 64
}

/// 64-byte query frame: [01][80][08]['P']['A'][08][08][03][cmd], zero padded.
fn query_frame(cmd: u8) -> Vec<u8> {
    let mut b = vec![0u8; 64];
    let head = [0x01, 0x80, 0x08, 0x50, 0x41, 0x08, 0x08, 0x03, cmd];
    b[..head.len()].copy_from_slice(&head);
    b
}

/// Remote LED frame; `on` true parks the LEDs lit, false parks them off.
fn remote_frame(on: bool) -> Vec<u8> {
    let mut b = vec![0u8; 64];
    let head = [0x01, 0x80, 0x07, 0x50, 0x41, 0x0E, 0x08, 0x02, 0xE1, if on { 1 } else { 0 }];
    b[..head.len()].copy_from_slice(&head);
    b
}

/// Empty the queue of stale reports (<= 8 reads, 20 ms each).
fn drain(d: &mut dyn HidIo) {
    let mut r = Vec::new();
    for _ in 0..8 {
        if d.read(&mut r, 20) <= 0 {
            return;
        }
    }
}

/// Drain, write the query, read up to 6 answers (150 ms) per attempt, 4 attempts.
/// The first data byte of the reply to `cmd`, or -1. Valid: n >= 17, r[13] == cmd echo,
/// r[14] in {01, 02}, r[15] in 1..32.
fn ask(d: &mut dyn HidIo, cmd: u8) -> i32 {
    for _attempt in 0..4 {
        drain(d);
        if !d.write(&query_frame(cmd), 200) {
            return -1;
        }
        let mut r = Vec::new();
        for _ in 0..6 {
            if d.read(&mut r, 150) >= 17
                && r[13] == cmd
                && (r[14] == 0x01 || r[14] == 0x02)
                && (1..=32).contains(&r[15])
            {
                return r[16] as i32;
            }
        }
    }
    -1
}

pub fn poll_barracuda_pro(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    for c in ctx.find(VID, PID, is_receiver_collection) {
        let Some(mut d) = ctx.open(&c) else { continue };
        // park the LEDs on first (up to 3 tries, like Synapse), then query, then park them off
        let mut remote = false;
        for attempt in 0..3 {
            if remote {
                break;
            }
            drain(d.as_mut());
            remote = d.as_mut().write(&remote_frame(true), 200);
            if !remote {
                sleep_ms(150 * (attempt + 1));
            }
        }
        let mut level = -1;
        let mut charging = -1;
        if remote {
            sleep_ms(50);
            level = ask(d.as_mut(), CMD_BATTERY);
            if level >= 0 {
                charging = ask(d.as_mut(), CMD_CHARGING);
            }
            drain(d.as_mut());
            d.as_mut().write(&remote_frame(false), 200);
        }
        let mut s = DeviceStatus {
            key: "barracuda:053A".into(),
            name: "Razer Barracuda Pro".into(),
            kind: DeviceKind::Headset,
            via: "2.4 GHz receiver".into(),
            grace_sec: 600,
            ..Default::default()
        };
        if level < 0 || level > 100 {
            s.connected = false; // receiver present, headset off or out of range
        } else {
            s.percent = level;
            s.charging = charging > 0;
        }
        ctx.add(s, VID, PID);
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, HidCaps};

    fn collection() -> HidColl {
        HidColl {
            vid: VID,
            pid: PID,
            iface: 0,
            path: "barracuda-pro".into(),
            caps: HidCaps {
                usage_page: 0xFF00,
                usage: 0x0001,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A valid status answer echoing `cmd` with `data` at r[16].
    fn answer(cmd: u8, state: u8, data: u8) -> Vec<u8> {
        let mut f = vec![0u8; 64];
        f[..6].copy_from_slice(&[0x01, 0x80, 0x07, 0x50, 0x41, 0x0E]);
        f[13] = cmd;
        f[14] = state;
        f[15] = 8; // length within 1..32
        f[16] = data;
        f
    }

    fn stale() -> Vec<u8> {
        vec![0u8; 64] // a report that never parses
    }

    #[test]
    fn frames_are_well_formed() {
        let q = query_frame(CMD_BATTERY);
        assert_eq!(q.len(), 64);
        assert_eq!(&q[..9], &[0x01, 0x80, 0x08, 0x50, 0x41, 0x08, 0x08, 0x03, 0x21]);
        let r = remote_frame(true);
        assert_eq!(r.len(), 64);
        assert_eq!(&r[..10], &[0x01, 0x80, 0x07, 0x50, 0x41, 0x0E, 0x08, 0x02, 0xE1, 0x01]);
        assert_eq!(remote_frame(false)[9], 0x00);
    }

    #[test]
    fn barracuda_pro_driver_test() {
        // every drain window (before the LED write, inside each ask, and the final one) pops
        // reports until its 8-read budget or an empty queue, so each window is padded with 8
        // stale reports and the two answers survive for the battery and charging read loops.
        let mut io = MockFactory::new()
            .with_reads(
                [
                    vec![stale(); 8], // drain before the LED write
                    vec![stale(); 8], // drain inside ask(battery)
                    vec![answer(CMD_BATTERY, 0x01, 75)],
                    vec![stale(); 8], // drain inside ask(charging)
                    vec![answer(CMD_CHARGING, 0x02, 1)],
                ]
                .concat(),
            )
            .with_expected_writes(vec![
                remote_frame(true),
                query_frame(CMD_BATTERY),
                query_frame(CMD_CHARGING),
                remote_frame(false),
            ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        poll_barracuda_pro(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "barracuda:053A");
        assert_eq!(s.name, "Razer Barracuda Pro");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 75);
        assert!(s.charging);
        assert!(s.connected);
        assert_eq!(s.grace_sec, 600);
        assert!(ctx.is_claimed(VID, PID));
        // charging answer > 0 means charging; a zero answer would not
        assert_eq!(io.writes().len(), 4);
    }

    #[test]
    fn barracuda_pro_no_answer_lists_disconnected() {
        // nothing ever answers: 4 attempts x 6 reads per ask, all empty
        let mut io = MockFactory::new()
            .with_reads(vec![stale(), stale(), stale()]) // drained before the first query
            .with_expected_writes(vec![
                remote_frame(true),
                query_frame(CMD_BATTERY),
                query_frame(CMD_BATTERY),
                query_frame(CMD_BATTERY),
                query_frame(CMD_BATTERY),
                remote_frame(false),
            ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        poll_barracuda_pro(&mut ctx);
        // still listed (receiver present) but as connected=false, percent -1
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
        assert_eq!(ctx.out[0].percent, -1);
        assert!(!ctx.out[0].charging);
        // no charging query was sent (the battery query never answered)
        assert_eq!(io.writes().len(), 6);
    }
}