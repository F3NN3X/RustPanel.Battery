//! FNATIC BOLT and EWEADN X23 Pro.
//!
//! FNATIC BOLT on its wireless receiver (2F0E:0203) or USB cable (2F0E:0204); from USBPcap
//! captures. A read-only 0C query on the receiver's interface 1 (vendor collection
//! 00FF:0001, 65-byte reports) answers 0C LL (level %). The cable's own 0C reply can say 100 %
//! all along, so it is never asked: with the cable plugged in the mouse is shown on the cable,
//! charging (inferred, not a hardware flag), with the receiver's level, or the last receiver
//! level for up to 15 minutes.
//!
//! EWEADN X23 Pro on its 2.4 GHz receiver (04F3:026F, "X23 Pro Receiver"). Protocol as
//! documented by eweadn-battery-tray (MIT, github.com/17iii/eweadn-battery-tray,
//! EweadnBattery.cs), verified on real 04F3:026F hardware: the 000A:0000 collection (32-byte
//! input report) pushes 04 01 02 02 LL ... (LL = level %) about every 5 s with nothing written.
//! No charging flag. The handle stays open between polls so the reports queue up.
//! Note: 04F3:026F is also the Solakaka SM809 Pro receiver (solakaka.rs), which gates on the
//! stricter 000A:0000 frame layout; solakaka runs first in the chain, so an SM809 Pro frame is
//! claimed there and only frames it rejects reach this driver.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidIo, PollContext};
use crate::win::now_ms;

// ---- FNATIC BOLT (2F0E) ----------------------------------------------------------------------------

const VID: u16 = 0x2F0E;
const RECEIVER: u16 = 0x0203;
const CABLE: u16 = 0x0204;

thread_local! {
    /// Last receiver level and when it was seen (C++ function statics lastLevel / lastAt).
    static BOLT_CACHE: RefCell<(i32, u64)> = const { RefCell::new((-1, 0)) };
}

fn poll_fnatic_bolt(ctx: &mut PollContext) {
    let cable = !ctx.find(VID, CABLE, |_| true).is_empty();
    let dongle = !ctx.find(VID, RECEIVER, |_| true).is_empty();
    if !cable && !dongle { return; }
    if (cable && ctx.is_claimed(VID, CABLE)) || (dongle && ctx.is_claimed(VID, RECEIVER)) { return; }
    let mut level = -1;
    if dongle {
        for c in ctx.find(VID, RECEIVER, |c| {
            c.iface == 1 && c.page() == 0x00FF && c.usage() == 0x0001
                && c.in_len() == 65 && c.out_len() == 65
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            // AskHid: write [00][0C], hand each report that arrives within 1200 ms to the accept.
            d.flush();
            if d.write(&[0x00, 0x0C], 500) {
                let end = now_ms() + 1200;
                let mut r = Vec::new();
                while (end as i64 - now_ms() as i64) > 0 {
                    let n = d.read(&mut r, 1200);
                    if n < 0 { break; }
                    if r.len() == 64 && r[0] == 0x0C && r[1] <= 100 {
                        level = r[1] as i32;
                        break;
                    }
                }
            }
            if level >= 0 { break; }
        }
    }
    let now = now_ms();
    let (last_level, last_at) = BOLT_CACHE.with(|c| *c.borrow());
    let (level, cache) = if level >= 0 {
        (level, (level, now))
    } else if last_level >= 0 && now - last_at <= 15 * 60 * 1000 {
        (last_level, (last_level, last_at))  // last receiver level for up to 15 minutes
    } else {
        (-1, (-1, last_at))
    };
    BOLT_CACHE.with(|c| *c.borrow_mut() = cache);
    let mut s = DeviceStatus::default();
    s.key = "fnatic:bolt".into();
    s.name = "FNATIC BOLT".into();
    s.kind = DeviceKind::Mouse;
    s.via = if cable { "USB cable" } else { "2.4 GHz receiver" }.into();
    s.grace_sec = 60;
    s.percent = level;
    s.charging = cable && level != 100;
    if !cable && level < 0 { s.connected = false; }
    ctx.add(s, VID, if cable { CABLE } else { RECEIVER });
    if cable { ctx.claim(VID, CABLE); }
    if dongle { ctx.claim(VID, RECEIVER); }
}

// ---- EWEADN X23 Pro (04F3:026F) ---------------------------------------------------------------------

const X23_VID: u16 = 0x04F3;
const X23_PID: u16 = 0x026F;

thread_local! {
    /// Open read-only handles kept between polls, by collection path (C++ `static std::map`),
    /// so the pushed reports queue up instead of being lost.
    static X23_OPEN: RefCell<HashMap<String, Box<dyn HidIo>>> = RefCell::new(HashMap::new());
}

/// One pushed 04 frame: 04 LL ... with LL = level %, newest counts.
fn accepts_x23(r: &[u8]) -> Option<i32> {
    if r.len() >= 5 && r[0] == 0x04 && (r[1] | r[2] | r[3]) != 0 && r[4] <= 100 {
        Some(r[4] as i32)
    } else {
        None
    }
}

fn poll_eweadn_x23(ctx: &mut PollContext) {
    if ctx.is_claimed(X23_VID, X23_PID) { return; }
    let colls = ctx.find(X23_VID, X23_PID, |c| c.page() == 0x000A && c.in_len() == 32);
    if colls.is_empty() {
        X23_OPEN.with(|m| m.borrow_mut().clear());
        return;
    }
    let mut s = DeviceStatus::default();
    s.key = "eweadn:026f".into();
    s.name = "EWEADN X23 Pro".into();
    s.kind = DeviceKind::Mouse;
    s.via = "2.4 GHz receiver".into();
    s.grace_sec = 1800;
    s.connected = false;
    for c in &colls {
        let fresh = X23_OPEN.with(|m| !m.borrow().contains_key(&c.path));
        if fresh {
            let Some(d) = ctx.open_read_only(c) else { continue };
            X23_OPEN.with(|m| m.borrow_mut().insert(c.path.clone(), d));
        }
        // A handle open since the last poll has queued every report: nothing there means the
        // mouse is off. Drain what queued (the newest counts), then wait for one if nothing was
        // there; a fresh handle waits up to 6 s for the first push.
        let end = now_ms() + if fresh { 6000 } else { 0 };
        let mut level = -1;
        let mut r = Vec::new();
        let mut read_failed = false;
        X23_OPEN.with(|m| {
            let mut m = m.borrow_mut();
            let Some(d) = m.get_mut(&c.path) else { return };
            while d.read(&mut r, 30) >= 0 {
                if let Some(ll) = accepts_x23(&r) { level = ll; }
            }
            while level < 0 {
                let left = (end as i64 - now_ms() as i64) as i32;
                if left <= 0 || d.read(&mut r, left as u32) < 0 { read_failed = true; break; }
                if let Some(ll) = accepts_x23(&r) { level = ll; }
            }
        });
        if read_failed && level < 0 { continue; }
        if level >= 0 {
            s.percent = level;
            s.connected = true;
            break;
        }
    }
    ctx.add(s, X23_VID, X23_PID);
}

pub fn poll_fnatic_eweadn_x23(ctx: &mut PollContext) {
    poll_fnatic_bolt(ctx);
    poll_eweadn_x23(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn bolt_receiver() -> HidColl {
        HidColl {
            path: "bolt-rx".into(),
            vid: VID,
            pid: RECEIVER,
            iface: 1,
            caps: HidCaps {
                usage_page: 0x00FF,
                usage: 0x0001,
                input_report_byte_length: 65,
                output_report_byte_length: 65,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn x23_collection() -> HidColl {
        HidColl {
            path: "x23-rx".into(),
            vid: X23_VID,
            pid: X23_PID,
            caps: HidCaps {
                usage_page: 0x000A,
                usage: 0x0000,
                input_report_byte_length: 32,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A 64-byte 0C reply with the level.
    fn bolt_reply(level: u8) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0x0C;
        r[1] = level;
        r
    }

    #[test]
    fn bolt_receiver_answers_the_0c_query() {
        let mut io = MockFactory::new().with_reads(vec![bolt_reply(77)]);
        let probe = io.clone();
        let coll = bolt_receiver();
        let mut ctx = test_ctx(coll, &mut io);
        poll_fnatic_eweadn_x23(&mut ctx);
        assert_eq!(ctx.out.len(), 1);  // BOLT only; the X23 collection is absent
        let s = &ctx.out[0];
        assert_eq!(s.key, "fnatic:bolt");
        assert_eq!(s.name, "FNATIC BOLT");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 77);
        assert!(!s.charging && s.connected);
        assert_eq!(s.grace_sec, 60);
        assert!(ctx.is_claimed(VID, RECEIVER));
        assert_eq!(probe.writes()[0], vec![0x00, 0x0C]);
    }

    #[test]
    fn bolt_cable_is_shown_charging_without_asking() {
        // Cable present, no receiver: never queried, level inferred from the cable, charging
        // unless the (absent) receiver said 100 %.
        let mut io = MockFactory::new();
        let coll = HidColl {
            path: "bolt-cable".into(),
            vid: VID,
            pid: CABLE,
            caps: HidCaps::default(),
            ..Default::default()
        };
        let mut ctx = test_ctx(coll, &mut io);
        poll_fnatic_eweadn_x23(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.via, "USB cable");
        assert_eq!(s.percent, -1);  // no receiver level cached on this thread
        assert!(s.charging);        // cable && level != 100
        assert!(ctx.is_claimed(VID, CABLE));
        assert_eq!(io.opens(), 0);  // the cable is never opened
    }

    #[test]
    fn bolt_off_receiver_is_listed_disconnected() {
        let mut io = MockFactory::new();  // no reply at all
        let mut ctx = test_ctx(bolt_receiver(), &mut io);
        poll_fnatic_eweadn_x23(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.percent, -1);
        assert!(!s.connected);  // receiver present, mouse off
        assert!(ctx.is_claimed(VID, RECEIVER));
    }

    #[test]
    fn x23_pushes_the_level_passively() {
        let mut io = MockFactory::new().with_reads(vec![{
            let mut r = vec![0u8; 32];
            r[0] = 0x04;
            r[1] = 0x01;
            r[2] = 0x02;
            r[3] = 0x02;
            r[4] = 66;  // LL
            r
        }]);
        let probe = io.clone();
        let mut ctx = test_ctx(x23_collection(), &mut io);
        poll_fnatic_eweadn_x23(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "eweadn:026f");
        assert_eq!(s.name, "EWEADN X23 Pro");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 66);
        assert!(s.connected && s.grace_sec == 1800);
        assert!(ctx.is_claimed(X23_VID, X23_PID));
        assert!(probe.writes().is_empty());  // passive: nothing is ever written
    }

    #[test]
    fn x23_silent_receiver_is_listed_disconnected() {
        let mut io = MockFactory::new();  // no pushed reports
        let mut ctx = test_ctx(x23_collection(), &mut io);
        poll_fnatic_eweadn_x23(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert!(!s.connected);
        assert_eq!(s.percent, -1);
    }

    #[test]
    fn x23_malformed_frames_are_ignored() {
        // Wrong report id, zero LL bytes, level over 100: none accepted, mouse shown off.
        let mut io = MockFactory::new().with_reads(vec![
            vec![0x05, 0x01, 0x02, 0x02, 50],
            vec![0x04, 0x00, 0x00, 0x00, 50],
            vec![0x04, 0x01, 0x02, 0x02, 200],
        ]);
        let mut ctx = test_ctx(x23_collection(), &mut io);
        poll_fnatic_eweadn_x23(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
    }
}