//! Redragon wireless mice on an Evision 2.4 GHz receiver (320F:226F, "2.4G Wireless Receiver"),
//! e.g. the K1NG M999. Same battery request as the ATK V75X driver (atk_keyboard.rs, from
//! HaloBattery / ATK HUB), which is Evision's protocol too. Confirmed on a Redragon M999 by a
//! USB capture (Wireshark + USBPcap) of the vendor software:
//!   Output report 04 on FF1C:0092, 31 payload bytes: [04][seq lo][seq hi][1A][02][00 ...]
//!   Input report 04: [04][seq lo][seq hi][1A][02][00 00][00][percent][state]
//!   (percent 0x61 = 97 % matched the vendor app)
//! The state byte (0 on battery, 1/2 charging) comes from the ATK driver; on the M999 the charging
//! indicator shows while it sits on its magnetic dock. With the USB cable plugged in the receiver
//! kept answering 97 % with state 0 (the mouse probably switches to wired mode and stops talking
//! to the receiver, which then repeats its last value). The vendor software repeats the request
//! about every 300 ms; this app asks once per poll.

use std::cell::Cell;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const K_VID: u16 = 0x320F;
const K_RECEIVER: u16 = 0x226F;

thread_local! {
    /// The request sequence number, as the C++ static (shared by every call in a poll).
    static SEQ: Cell<u16> = const { Cell::new(0) };
}

fn is_evision_collection(c: &HidColl) -> bool {
    c.page() == 0xFF1C && c.usage() == 0x0092
}

/// One battery query on the Evision receiver: write the 04 frame with the next sequence number,
/// then wait for the echoed reply. False on no reply or an implausible reply.
fn read_battery(d: &mut dyn HidIo) -> Option<(i32, bool)> {
    let seq = SEQ.with(|s| {
        let v = s.get() % 0xFFFF + 1;
        s.set(v);
        v
    });
    d.flush();
    let mut req = vec![0u8; 32];
    req[0] = 0x04;
    req[1] = (seq & 0xFF) as u8;
    req[2] = (seq >> 8) as u8;
    req[3] = 0x1A;
    req[4] = 0x02; // sent by the vendor software for this receiver
    if !d.write(&req, 500) {
        return None;
    }
    let end = now_ms() as i64 + 1000;
    let mut r = Vec::new();
    while end - now_ms() as i64 > 0 {
        let n = d.read(&mut r, 100);
        if n < 10 || r[0] != 0x04 || r[1] != req[1] || r[2] != req[2] || r[3] != 0x1A || r[5] != 0 || r[6] != 0 {
            continue;
        }
        if r[8] > 100 || r[9] > 2 {
            return None;
        }
        return Some((r[8] as i32, r[9] == 1 || r[9] == 2));
    }
    None
}

pub fn poll_redragon_evision(ctx: &mut PollContext) {
    if ctx.is_claimed(K_VID, K_RECEIVER) {
        return;
    }
    for c in ctx.find(K_VID, K_RECEIVER, is_evision_collection) {
        let Some(mut d) = ctx.open(&c) else { continue };
        let mut s = DeviceStatus {
            key: format!("redragon_evision:{}", hex4(K_RECEIVER)),
            // the receiver id may be shared by several models; only the M999 is verified
            name: "Redragon wireless mouse".into(),
            kind: DeviceKind::Mouse,
            via: "2.4 GHz receiver".into(),
            grace_sec: 1800,
            ..Default::default()
        };
        match read_battery(d.as_mut()) {
            Some((percent, charging)) => {
                s.percent = percent;
                s.charging = charging;
            }
            None => s.asleep = true, // no reply: asleep, off or busy; keep the last value
        }
        ctx.add(s, K_VID, K_RECEIVER);
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::MockFactory;
    use crate::hid::HidColl;

    fn coll() -> HidColl {
        HidColl {
            path: r"\\?\hid#vid_320f&pid_226f&col01#7&37c71e4&0&0000#{...}".into(),
            vid: K_VID,
            pid: K_RECEIVER,
            iface: 1,
            caps: crate::hid::HidCaps {
                usage_page: 0xFF1C,
                usage: 0x0092,
                input_report_byte_length: 32,
                output_report_byte_length: 32,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// An input report 04 echoing the sequence with the given percent/state.
    fn reply(seq: u16, percent: u8, state: u8) -> Vec<u8> {
        let mut r = vec![0u8; 10];
        r[0] = 0x04;
        r[1] = (seq & 0xFF) as u8;
        r[2] = (seq >> 8) as u8;
        r[3] = 0x1A;
        r[4] = 0x02;
        r[8] = percent;
        r[9] = state;
        r
    }

    #[test]
    fn poll_reports_level_and_charging_state() {
        let mut io = MockFactory::new().with_reads(vec![reply(1, 97, 2)]);
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        // seq starts at 1 in a fresh thread (cargo runs tests on separate threads).
        poll_redragon_evision(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "redragon_evision:226F");
        assert_eq!(ctx.out[0].percent, 97);
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn no_reply_reports_asleep() {
        let mut io = MockFactory::new();
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        // The write is expected but the device never answers.
        poll_redragon_evision(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn wrong_seq_or_short_reply_is_ignored() {
        let mut wrong = reply(2, 50, 0); // echoes seq 2 while the request carries seq 1
        wrong[1] = 2;
        wrong[2] = 0;
        let mut io = MockFactory::new()
            .with_reads(vec![wrong, vec![0x04, 0x01, 0x00, 0x1A]]); // then a short frame
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        poll_redragon_evision(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep); // neither frame was accepted
    }
}
