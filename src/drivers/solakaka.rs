//! Solakaka SM809 Pro wireless mouse (ELAN controller): 2.4 GHz receiver 04F3:026F ("2.4G
//! Wireless mouse"), USB cable 04F3:026E ("MMO Gaming Mouse"). Battery is pushed; no commands
//! or handshake are sent. Source: captures from the owner's mouse (hardware-tested on receiver
//! and cable). On interface 1, the 000A:0000 input collection (32-byte reports) carries report
//! 04 about every 5 s:
//!     04 LL 01 01 PP CC 00 00 01 11 00 01 00 ...
//!   LL  1 = the mouse currently reports over this link. While the cable is plugged in, the
//!       receiver keeps sending the same frame with LL = 0 and the cable interface sends
//!       LL = 1. With the mouse switched off, the receiver keeps pushing LL = 0 with the last
//!       known (stale) percent, so an LL = 0 frame is never shown as a reading.
//!   PP  battery percent (vendor app "GamingMS" shows it as Sufficient / Normal / Insufficient).
//!       Observed 0x3C (60) while charging and 0x32 (50) right after unplugging: the level
//!       reads higher while the cable is connected.
//!   CC  1 while charging over the cable, 0 otherwise.
//! Exact product ids only: vendor 04F3 is ELAN, which is also used by touchpads and other
//! devices. Handles stay open between polls (like the Rapoo driver) so Windows queues the
//! pushed reports that arrive during the refresh interval; the next poll then reads them
//! without waiting.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x04F3;
const PID_CABLE: u16 = 0x026E;
const PID_RECEIVER: u16 = 0x026F;

#[derive(Default)]
struct Frame {
    percent: i32,
    charging: bool,
    active: bool, // LL: the mouse is reporting over this link
}

impl Frame {
    fn new() -> Self {
        Self { percent: -1, charging: false, active: false }
    }
}

/// Decodes report 04; LL = r[1], percent = r[4], charging = r[5].
fn decode(r: &[u8], f: &mut Frame) -> bool {
    if r.len() < 12 || r[0] != 0x04 || r[2] != 0x01 || r[3] != 0x01 {
        return false;
    }
    if r[1] > 1 || r[4] > 100 || r[5] > 1 {
        return false;
    }
    f.active = r[1] == 1;
    f.percent = r[4] as i32;
    f.charging = r[5] == 1;
    true
}

fn drain_queued(d: &mut dyn HidIo, f: &mut Frame) -> bool {
    let mut got = false;
    for _ in 0..64 {
        let mut r = Vec::new();
        if d.read(&mut r, 30) < 0 {
            break;
        }
        if decode(&r, f) {
            got = true; // keep the newest frame
        }
    }
    got
}

fn wait_frame(d: &mut dyn HidIo, f: &mut Frame, end: u64) -> bool {
    loop {
        let now = now_ms();
        if now >= end {
            return false;
        }
        let mut r = Vec::new();
        if d.read(&mut r, (end - now) as u32) < 0 {
            return false;
        }
        if decode(&r, f) {
            return true;
        }
    }
}

thread_local! {
    /// Persistent handles by collection path (C++ `std::map<std::wstring, std::unique_ptr<HidDev>> g_sm809`):
    /// keep handles open between polls so Windows queues the pushed reports that arrive during
    /// the refresh interval; the next poll then reads them without waiting.
    static SM809_HANDLES: RefCell<HashMap<String, Box<dyn HidIo>>> = RefCell::new(HashMap::new());
}

pub fn poll_solakaka(ctx: &mut PollContext) {
    let mut present: BTreeSet<String> = BTreeSet::new();
    for (vid, pid) in ctx.products(VID) {
        if pid != PID_CABLE && pid != PID_RECEIVER {
            continue;
        }
        let cable = pid == PID_CABLE;
        for c in ctx.find(vid, pid, |c| c.page() == 0x000A && c.usage() == 0x0000 && c.in_len() == 32) {
            present.insert(c.path.clone());
            let mut f = Frame::new();
            let got = SM809_HANDLES.with(|m| {
                let mut m = m.borrow_mut();
                let fresh = !m.contains_key(&c.path);
                if fresh {
                    let Some(d) = ctx.open_read_only(&c) else { return false };
                    m.insert(c.path.clone(), d);
                }
                let slot = m.get_mut(&c.path).expect("inserted above");
                let start = now_ms();
                if !fresh && drain_queued(slot.as_mut(), &mut f) {
                    return true;
                }
                // The mouse pushes every 5 s, so the first read after opening (or after a
                // reconnect) waits up to 5 s, as the Rapoo driver does. One absolute deadline
                // covers unrelated reports. Later polls drain the reports Windows queued on the
                // persistent handle instead of waiting.
                let end = start + 5000;
                if wait_frame(slot.as_mut(), &mut f, end) {
                    return true;
                }
                // A persistent handle that fails at once (receiver unplugged and replugged
                // between polls): reopen once.
                if !fresh && now_ms() - start < 50 {
                    let Some(d) = ctx.open_read_only(&c) else { return false };
                    *slot = d;
                    return wait_frame(slot.as_mut(), &mut f, end);
                }
                false
            });
            if !got {
                continue;
            }
            ctx.claim(vid, pid);
            if !f.active {
                break; // the other link (cable) carries the reading
            }

            let mut s = DeviceStatus::default();
            s.key = "solakaka:sm809pro".into();
            s.name = "Solakaka SM809 Pro".into();
            s.kind = DeviceKind::Mouse;
            s.via = if cable { "USB cable" } else { "2.4 GHz receiver" }.into();
            s.percent = f.percent; // decode() accepts 0..100 only
            s.charging = f.charging;
            s.grace_sec = 1800; // keep the last reading, dimmed, while the mouse sleeps

            match ctx.out.iter_mut().find(|o| o.key == s.key) {
                None => ctx.add(s, vid, pid),
                Some(existing) => {
                    if cable {
                        *existing = s; // prefer the cable while it is plugged in
                    }
                }
            }
            break;
        }
    }
    SM809_HANDLES.with(|m| m.borrow_mut().retain(|path, _| present.contains(path)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection(pid: u16) -> HidColl {
        HidColl {
            path: format!("solakaka-{pid:04X}"),
            vid: VID,
            pid,
            caps: HidCaps {
                usage_page: 0x000A,
                usage: 0x0000,
                input_report_byte_length: 32,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A pushed report 04 frame: [04][LL][01][01][PP][CC][...].
    fn frame(ll: u8, pct: u8, charging: u8) -> Vec<u8> {
        vec![0x04, ll, 0x01, 0x01, pct, charging, 0x00, 0x00, 0x01, 0x11, 0x00, 0x01, 0x00]
    }

    #[test]
    fn pushed_receiver_frame_is_listed() {
        let mut io = MockFactory::new().with_reads(vec![frame(1, 60, 1)]);
        let mut ctx = test_ctx(collection(PID_RECEIVER), &mut io);
        poll_solakaka(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "solakaka:sm809pro");
        assert_eq!(s.name, "Solakaka SM809 Pro");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 60);
        assert!(s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID_RECEIVER));
    }

    #[test]
    fn stale_ll0_frame_is_claimed_but_not_shown() {
        // Mouse switched off: the receiver keeps pushing LL = 0 with a stale percent.
        let mut io = MockFactory::new().with_reads(vec![frame(0, 50, 0)]);
        let mut ctx = test_ctx(collection(PID_RECEIVER), &mut io);
        poll_solakaka(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VID, PID_RECEIVER));
    }

    #[test]
    fn decode_gates() {
        let mut f = Frame::new();
        assert!(decode(&frame(1, 100, 1), &mut f));
        assert_eq!(f.percent, 100);
        assert!(f.active && f.charging);
        assert!(!decode(&frame(2, 50, 0), &mut f)); // LL over 1
        assert!(!decode(&frame(1, 101, 0), &mut f)); // percent over 100
        assert!(!decode(&frame(1, 50, 2), &mut f)); // charging over 1
        assert!(!decode(&[0x04, 1, 1], &mut f)); // too short
        assert!(!decode(&[0x05, 1, 1, 1, 50, 0, 0, 0, 0, 0, 0, 0, 0], &mut f)); // wrong report id
    }

    #[test]
    fn cable_and_receiver_are_one_entry() {
        // Cable (026E) polled first: stale LL = 0 frame, claimed but not shown. Receiver
        // (026F): the active link carries the reading.
        let mut io = MockFactory::new().with_reads(vec![
            frame(0, 40, 0), // cable: stale
            frame(1, 55, 0), // receiver: active
        ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls.push(collection(PID_CABLE));
        ctx.colls.push(collection(PID_RECEIVER));
        poll_solakaka(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 55);
        assert!(ctx.is_claimed(VID, PID_CABLE) && ctx.is_claimed(VID, PID_RECEIVER));
    }

    #[test]
    fn later_polls_drain_the_queued_pushes_on_the_persistent_handle() {
        // First poll (fresh handle): 60%. Second poll on the same handle: the queued 58% push
        // is drained without waiting and no new collection is opened.
        let mut io = MockFactory::new().with_reads(vec![frame(1, 60, 0), frame(1, 58, 0)]);
        let mut ctx = test_ctx(collection(PID_RECEIVER), &mut io);
        poll_solakaka(&mut ctx);
        assert_eq!(ctx.out[0].percent, 60);
        let mut ctx2 = PollContext::new(&mut io);
        ctx2.colls.push(collection(PID_RECEIVER));
        poll_solakaka(&mut ctx2);
        assert_eq!(ctx2.out.len(), 1);
        assert_eq!(ctx2.out[0].percent, 58);
        assert_eq!(io.opens(), 1); // the persistent handle was reused, not reopened
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        let mut coll = collection(PID_RECEIVER);
        coll.caps.input_report_byte_length = 64; // must be 32
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_solakaka(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }

    #[test]
    fn other_04f3_products_are_not_matched() {
        // 04F3 is ELAN, also used by touchpads: only the two exact pids are handled.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(0x5500), &mut io);
        poll_solakaka(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
