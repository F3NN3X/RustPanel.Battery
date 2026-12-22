//! Glorious Model I 2 / O 2 / D 2 wireless mice on their 2.4 GHz receivers
//! (093A:821D, 822D, 822A, 824D, 826D).
//!
//! The receiver broadcasts the level every 20-40 s as input report 6 on the vendor collection
//! FF00:FF00 (interface 1), frame `06 FB <percent> <toggle> 00 00 00 00`
//! (glorious_model_i2_protocol.h; source: tvollstaedt/glorious-i2-battery, protocol notes from
//! Glorious CORE captures). It answers no query, so this driver only listens: one read-only
//! handle stays open per receiver between polls, and Windows queues the frames meanwhile.
//!
//! The cable (093A:821A) sends nothing; when it is present the mouse is on its cable and shown
//! as charging, keeping the last level the receiver reported. Byte 3 of the frame is not a
//! charging flag (Glorious CORE treats it as one and gets it wrong).
//!
//! The per-receiver listeners live in thread-local storage: the poll loop runs on one thread, so
//! the open handles survive between polls exactly like the C++ `g_listeners` map, and each test
//! thread gets its own.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const K_VID: u16 = 0x093A;
const K_RECEIVERS: [u16; 5] = [0x821D, 0x822D, 0x822A, 0x824D, 0x826D];
const K_CABLE: u16 = 0x821A;
const K_FRAME_FRESH_MS: u64 = 90_000; // frames every 20-40 s; older means the mouse is off

/// Returns Some(percent) when the report is a battery frame (glorious_model_i2_protocol.h).
pub fn parse_battery_report(report: &[u8]) -> Option<i32> {
    if report.len() < 3 {
        return None;
    }
    if report[0] != 0x06 {
        return None; // numbered input report
    }
    if report[1] != 0xFB {
        return None; // battery frame
    }
    if report[2] > 100 {
        return None;
    }
    Some(report[2] as i32)
}

fn receiver_name(pid: u16) -> &'static str {
    match pid {
        0x821D => "Glorious Model I 2 Wireless",
        0x822D | 0x822A => "Glorious Model O 2 Wireless",
        0x824D => "Glorious Model D 2 Wireless",
        0x826D => "Glorious Model O 2 Mini Wireless",
        _ => "Glorious wireless mouse",
    }
}

fn is_battery_collection(c: &HidColl) -> bool {
    c.iface == 1 && c.page() == 0xFF00 && c.usage() == 0xFF00 && c.in_len() == 8
}

struct Listener {
    dev: Box<dyn HidIo>,
    percent: i32,
    last_frame_at: u64,
}

thread_local! {
    static LISTENERS: RefCell<HashMap<String, Listener>> = RefCell::new(HashMap::new());
}

pub fn poll_glorious_model_i2(ctx: &mut PollContext) {
    let mut present: Vec<String> = Vec::new();
    for pid in K_RECEIVERS {
        if ctx.is_claimed(K_VID, pid) {
            continue;
        }
        for c in ctx.find(K_VID, pid, is_battery_collection) {
            present.push(c.path.clone());

            // Drain everything queued since the last poll. A new listener waits up to 5 s for
            // its first frame; afterwards a short read is enough.
            let (percent, last_frame_at) = LISTENERS.with(|ls| {
                let mut ls = ls.borrow_mut();
                let fresh = !ls.contains_key(&c.path);
                if fresh {
                    let Some(dev) = ctx.open_read_only(&c) else { return (-1, 0u64) };
                    ls.insert(c.path.clone(), Listener { dev, percent: -1, last_frame_at: 0 });
                }
                let l = ls.get_mut(&c.path).expect("listener just inserted");
                let until = now_ms() + if fresh { 5000 } else { 0 };
                let mut report = Vec::new();
                loop {
                    let now = now_ms();
                    let left = until as i64 - now as i64;
                    if fresh && left <= 0 {
                        break;
                    }
                    let wait = if fresh { left.max(1) as u32 } else { 30 };
                    if l.dev.read(&mut report, wait) < 3 {
                        break;
                    }
                    if let Some(pct) = parse_battery_report(&report) {
                        l.percent = pct;
                        l.last_frame_at = now_ms();
                    }
                }
                (l.percent, l.last_frame_at)
            });

            if percent < 0 {
                continue;
            }
            let cable = !ctx.find(K_VID, K_CABLE, &|_: &HidColl| true).is_empty();
            // No cable and the last frame is old: the mouse is off; grace keeps the value.
            if !cable && now_ms().wrapping_sub(last_frame_at) > K_FRAME_FRESH_MS {
                continue;
            }
            let s = DeviceStatus {
                key: if pid == 0x821D {
                    "glorious:model-i-2".into()
                } else {
                    format!("glorious:{}", hex4(pid))
                },
                name: receiver_name(pid).into(),
                kind: DeviceKind::Mouse,
                via: "2.4 GHz receiver".into(),
                percent,
                charging: cable,
                grace_sec: 1800,
                ..Default::default()
            };
            ctx.add(s, K_VID, pid);
            break; // one report per receiver
        }
    }
    // Prune listeners whose receiver is gone.
    LISTENERS.with(|ls| {
        let mut ls = ls.borrow_mut();
        ls.retain(|path, _| present.contains(path));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{test_ctx, MockFactory};
    use crate::hid::HidCaps;

    fn coll(pid: u16, iface: i32, page: u16, usage: u16, in_len: u16) -> HidColl {
        HidColl {
            path: format!(r"\\?\hid#vid_093a&pid_{:04x}&col01#7&3b20a1c2&0&{:04x}0", pid, iface),
            vid: K_VID,
            pid,
            iface,
            caps: HidCaps { usage_page: page, usage, input_report_byte_length: in_len, ..Default::default() },
            ..Default::default()
        }
    }

    fn battery_coll(pid: u16) -> HidColl {
        coll(pid, 1, 0xFF00, 0xFF00, 8)
    }

    fn frame(percent: u8) -> Vec<u8> {
        vec![0x06, 0xFB, percent, 0x01, 0x00, 0x00, 0x00, 0x00]
    }

    #[test]
    fn parse_accepts_the_battery_frame() {
        assert_eq!(parse_battery_report(&frame(90)), Some(90));
        assert_eq!(parse_battery_report(&frame(0)), Some(0));
        assert_eq!(parse_battery_report(&frame(100)), Some(100));
        // Longer reports (queued extras) still parse from the head.
        let mut long = frame(42);
        long.extend_from_slice(&[0u8; 8]);
        assert_eq!(parse_battery_report(&long), Some(42));
    }

    #[test]
    fn parse_rejects_wrong_reports() {
        assert_eq!(parse_battery_report(&[]), None); // short buffer
        assert_eq!(parse_battery_report(&[0x06, 0xFB]), None); // short buffer
        let mut r = frame(50);
        r[0] = 0x05; // wrong report id
        assert_eq!(parse_battery_report(&r), None);
        let mut r = frame(50);
        r[1] = 0xFA; // wrong frame tag
        assert_eq!(parse_battery_report(&r), None);
        let mut r = frame(50);
        r[2] = 101; // above 100
        assert_eq!(parse_battery_report(&r), None);
    }

    #[test]
    fn poll_reports_the_receiver_level() {
        let mut io = MockFactory::new().with_reads(vec![frame(72)]);
        let mut ctx = test_ctx(battery_coll(0x821D), &mut io);
        poll_glorious_model_i2(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "glorious:model-i-2");
        assert_eq!(s.name, "Glorious Model I 2 Wireless");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 72);
        assert!(!s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(K_VID, 0x821D));
    }

    #[test]
    fn cable_presence_shows_charging_and_keeps_the_level() {
        let mut io = MockFactory::new().with_reads(vec![frame(55)]);
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(battery_coll(0x822D));
        ctx.colls.push(coll(0x821A, 1, 0x0001, 0x0002, 64)); // the cable sends no frames
        poll_glorious_model_i2(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "glorious:822D");
        assert_eq!(s.name, "Glorious Model O 2 Wireless");
        assert_eq!(s.percent, 55);
        assert!(s.charging);
    }

    #[test]
    fn silent_receiver_reports_nothing() {
        // The mock has no queued reads: the fresh listener times out and the driver stays quiet.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(battery_coll(0x824D), &mut io);
        poll_glorious_model_i2(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(K_VID, 0x824D));
    }
}
