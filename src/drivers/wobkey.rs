//! Wobkey Rainy75 V2 keyboard on its 2.4 GHz receiver (36B0:3071) or USB cable (36B0:3075).
//! Battery telemetry is pushed passively: after the 0x93 "enable" command the keyboard
//! broadcasts a 0xBB report about every 5 s carrying the percent and charge state. No further
//! query is needed.
//!
//! Framing (unnumbered 256-byte report, report id 0, on the FF60:0061 vendor collection):
//!   BE <cmd> <len> <payload...> ED, zero-padded to the report length
//!   enable (TX):    BE 93 05 01 ED
//!   telemetry (RX): BE BB 06 <percent> <charge> ED   (percent = byte 3; charge: 0 = not charging)
//!
//! Protocol captured from WOBHub (https://wob.mkbms.cn/), Wobkey's WebHID configurator, which
//! logs the full TX/RX traffic of its "Rainy75 V2 battery query" tool. Handles stay open between
//! polls (like the solakaka driver) so the OS buffers passive 0xBB reports arriving during the
//! 60 s refresh interval instead of missing them; the cable wins when both links are connected
//! (it powers the keyboard and stays awake).

use std::cell::RefCell;
use std::collections::HashMap;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{clamp100, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x36B0;
const PID_RECEIVER: u16 = 0x3071;
const PID_CABLE: u16 = 0x3075;
const PAGE: u16 = 0xFF60;
const USAGE: u16 = 0x0061;
const POLL_BUDGET_MS: u64 = 4000;
const BUFFERED_READ_MS: u64 = 30;

fn is_vendor_collection(c: &crate::hid::HidColl) -> bool {
    c.page() == PAGE && c.usage() == USAGE && c.in_len() >= 256 && c.out_len() >= 256
}

fn is_telemetry(r: &[u8]) -> bool {
    r.len() >= 6 && r[0] == 0xBE && r[1] == 0xBB && r[2] == 0x06
}

fn decode(r: &[u8], percent: &mut i32, charging: &mut bool) -> bool {
    if !is_telemetry(r) {
        return false;
    }
    *percent = clamp100(r[3] as i32);
    *charging = r[4] != 0;
    true
}

/// Keep the newest queued report. If the first push (~5 s apart) misses the deadline, the
/// retained handle lets the next poll pick up the queued report.
fn read_battery(d: &mut dyn HidIo, deadline: u64, percent: &mut i32, charging: &mut bool) -> bool {
    // Drain whatever is already queued with short reads.
    let mut got = false;
    for _ in 0..64 {
        let now = now_ms();
        if now >= deadline {
            return got;
        }
        let left = (deadline - now).min(BUFFERED_READ_MS) as u32;
        let mut r = Vec::new();
        if d.read(&mut r, left) < 0 {
            break;
        }
        if decode(&r, percent, charging) {
            got = true;
        }
    }
    if got {
        return true;
    }
    // Otherwise wait for the next push until the deadline.
    loop {
        let now = now_ms();
        if now >= deadline {
            return false;
        }
        let mut r = Vec::new();
        if d.read(&mut r, (deadline - now) as u32) < 0 {
            return false;
        }
        if decode(&r, percent, charging) {
            return true;
        }
    }
}

thread_local! {
    /// Persistent handles by collection path (C++ `std::map<std::wstring, std::unique_ptr<HidDev>> g_wobkey`):
    /// keep handles open between polls so the OS buffers passive 0xBB reports arriving during the
    /// refresh interval instead of missing them.
    static WOBKEY_HANDLES: RefCell<HashMap<String, Box<dyn HidIo>>> = RefCell::new(HashMap::new());
}

pub fn poll_wobkey(ctx: &mut PollContext) {
    // Always drop disconnected handles before a successful poll can return.
    WOBKEY_HANDLES.with(|m| {
        let mut m = m.borrow_mut();
        m.retain(|path, _| ctx.colls.iter().any(|c| &c.path == path));
    });

    // The cable wins when both are connected (it powers the keyboard and stays awake).
    for (pid, cable) in [(PID_CABLE, true), (PID_RECEIVER, false)] {
        if ctx.is_claimed(VID, pid) {
            continue;
        }
        for c in ctx.find(VID, pid, is_vendor_collection) {
            let deadline = now_ms() + POLL_BUDGET_MS;
            let fresh = !WOBKEY_HANDLES.with(|m| m.borrow().contains_key(&c.path));
            if fresh {
                let Some(mut d) = ctx.open(&c) else { continue };
                let left = deadline.saturating_sub(now_ms());
                if left == 0 || !d.write(&[0x00, 0xBE, 0x93, 0x05, 0x01, 0xED], left.min(500) as u32) {
                    continue;
                }
                WOBKEY_HANDLES.with(|m| m.borrow_mut().insert(c.path.clone(), d));
            }
            let mut percent = -1;
            let mut charging = false;
            let ok = WOBKEY_HANDLES.with(|m| {
                let mut m = m.borrow_mut();
                let slot = m.get_mut(&c.path).expect("inserted above");
                read_battery(slot.as_mut(), deadline, &mut percent, &mut charging)
            });
            if !ok {
                continue; // asleep/off: keep the last value
            }

            let mut s = DeviceStatus::default();
            s.key = "wobkey:rainy75v2".into();
            s.name = "Rainy75 V2".into();
            s.kind = DeviceKind::Keyboard;
            s.via = if cable { "USB cable" } else { "2.4 GHz receiver" }.into();
            s.percent = percent;
            s.charging = charging;
            s.grace_sec = 1800; // keep the last value, dimmed, while the keyboard sleeps
            ctx.add(s, VID, pid);
            if cable {
                ctx.claim(VID, PID_RECEIVER);
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection(pid: u16) -> HidColl {
        HidColl {
            path: format!("wobkey-{pid:04X}"),
            vid: VID,
            pid,
            caps: HidCaps {
                usage_page: PAGE,
                usage: USAGE,
                input_report_byte_length: 256,
                output_report_byte_length: 256,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A telemetry push: BE BB 06 <percent> <charge> ED.
    fn telemetry(pct: u8, charge: u8) -> Vec<u8> {
        vec![0xBE, 0xBB, 0x06, pct, charge, 0xED]
    }

    #[test]
    fn cable_wins_and_claims_the_receiver() {
        // Both links connected: the cable is polled first and its claim covers the receiver.
        let mut io = MockFactory::new()
            .with_expected_writes(vec![vec![0x00, 0xBE, 0x93, 0x05, 0x01, 0xED]])
            .with_reads(vec![telemetry(45, 1)]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls.push(collection(PID_CABLE));
        ctx.colls.push(collection(PID_RECEIVER));
        poll_wobkey(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "wobkey:rainy75v2");
        assert_eq!(s.name, "Rainy75 V2");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.via, "USB cable");
        assert_eq!(s.percent, 45);
        assert!(s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID_CABLE) && ctx.is_claimed(VID, PID_RECEIVER));
    }

    #[test]
    fn receiver_only_link_is_listed() {
        let mut io = MockFactory::new().with_reads(vec![telemetry(78, 0)]);
        let mut ctx = test_ctx(collection(PID_RECEIVER), &mut io);
        poll_wobkey(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].via, "2.4 GHz receiver");
        assert_eq!(ctx.out[0].percent, 78);
        assert!(!ctx.out[0].charging);
        assert!(ctx.is_claimed(VID, PID_RECEIVER));
    }

    #[test]
    fn percent_over_100_is_clamped() {
        let mut io = MockFactory::new().with_reads(vec![telemetry(200, 0)]);
        let mut ctx = test_ctx(collection(PID_CABLE), &mut io);
        poll_wobkey(&mut ctx);
        assert_eq!(ctx.out[0].percent, 100);
    }

    #[test]
    fn asleep_keyboard_keeps_the_last_value_and_lists_nothing() {
        // Only unrelated 256-byte traffic within the budget: no entry, the handle is retained
        // for the next poll.
        let mut io = MockFactory::new().with_reads(vec![vec![0xBE, 0x01, 0x00]]);
        let mut ctx = test_ctx(collection(PID_CABLE), &mut io);
        poll_wobkey(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID_CABLE));
        let opens = io.opens();
        assert_eq!(opens, 1);
    }

    #[test]
    fn persistent_handle_drains_queued_pushes_on_later_polls() {
        // First poll: enable write, then the drain loop keeps the newest of the two queued
        // pushes. Second poll on the retained handle: no enable write, no reopen.
        let mut io = MockFactory::new()
            .with_expected_writes(vec![vec![0x00, 0xBE, 0x93, 0x05, 0x01, 0xED]])
            .with_reads(vec![telemetry(60, 0), telemetry(58, 0)]);
        let mut ctx = test_ctx(collection(PID_CABLE), &mut io);
        poll_wobkey(&mut ctx);
        assert_eq!(ctx.out[0].percent, 58); // newest queued report wins
        let mut ctx2 = PollContext::new(&mut io);
        ctx2.colls.push(collection(PID_CABLE));
        poll_wobkey(&mut ctx2);
        // Queue is empty now: read_battery fails and nothing is listed, but the handle is
        // retained (no second enable write, no second open).
        assert!(ctx2.out.is_empty());
        assert_eq!(io.writes().len(), 1);
        assert_eq!(io.opens(), 1);
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        let mut coll = collection(PID_CABLE);
        coll.caps.input_report_byte_length = 64; // must be >= 256
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_wobkey(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }

    #[test]
    fn failed_write_keeps_no_handle() {
        let mut io = MockFactory::new().with_write_ok(false);
        let mut ctx = test_ctx(collection(PID_CABLE), &mut io);
        poll_wobkey(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(WOBKEY_HANDLES.with(|m| m.borrow().len()), 0);
    }
}
