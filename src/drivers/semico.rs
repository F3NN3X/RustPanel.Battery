//! Semico (VID 1A2C) tri-mode keyboards using the AA 55 CC 33 vendor HID protocol on interface
//! 0, usage page FF02 / usage 0002 (65-byte input and output reports: report ID 0 + 64-byte
//! payload). Covers Attack Shark X98 (2.4 GHz dongle 1A2C:8FFF, USB cable 1A2C:A034; tested on
//! dongle) and AJAZZ AK820 Max Plus (1A2C:8FFF dongle, 1A2C:A036 cable).
//!   request  [00 AA 55 CC 33 0E 00 ...]       read-only status query (0x0E)
//!   reply    [AA 55 CC 33 0E percent state]   percent 0..100; state 0 = offline, 1..3 = online
//! Hardware testing on the Attack Shark X98 over 2.4 GHz showed state=1 both while charging
//! (75% -> 81% -> 88% -> 100%) and while unplugged on battery (96%), so charging is not inferred
//! from state=1 to avoid a permanent false charging indicator on battery.
//! Sources:
//!  * https://github.com/shrey715/openajazz (PROTOCOL.md, openajazz/protocol.py)
//!  * https://github.com/AkashPanja/Kraber (Battery/KeyboardBattery.cs)
//!  * Live captures on Attack Shark X98 (1A2C:8FFF / 1A2C:A034, issue #265)
//! This module owns the shared Semico reader (family_readers.h SemicoQuery).

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x1A2C;
const PID_DONGLE: u16 = 0x8FFF;
const PID_X98_CABLE: u16 = 0xA034;
const PID_AK820_CABLE: u16 = 0xA036;

fn is_known_pid(pid: u16) -> bool {
    pid == PID_DONGLE || pid == PID_X98_CABLE || pid == PID_AK820_CABLE
}

fn is_cable_pid(pid: u16) -> bool {
    pid == PID_X98_CABLE || pid == PID_AK820_CABLE
}

fn known_model_name(pid: u16) -> Option<&'static str> {
    match pid {
        PID_X98_CABLE => Some("Attack Shark X98"),
        PID_AK820_CABLE => Some("AJAZZ AK820 Max Plus"),
        _ => None,
    }
}

#[derive(Default)]
struct QueryResult {
    answered: bool,
    online: bool,
    percent: i32,
}

/// Writes the read-only status query, then accepts the reply only when it carries the
/// AA 55 CC 33 0E marker and a sane level/state; -1 percent until answered.
fn query_status(d: &mut dyn HidIo) -> QueryResult {
    let mut req = vec![0u8; 65]; // [0] = report ID 0
    req[1] = 0xAA;
    req[2] = 0x55;
    req[3] = 0xCC;
    req[4] = 0x33;
    req[5] = 0x0E;
    d.flush();
    if !d.write(&req, 500) {
        return QueryResult::default();
    }
    let end = now_ms() + 600;
    loop {
        let now = now_ms();
        if now >= end {
            return QueryResult::default();
        }
        let mut r = Vec::new();
        // Report ID 0 is stripped by the transport: r[0] is the first payload byte.
        if d.read(&mut r, (end - now) as u32) < 0 {
            return QueryResult::default();
        }
        if r.len() < 7 || r[0] != 0xAA || r[1] != 0x55 || r[2] != 0xCC || r[3] != 0x33
            || r[4] != 0x0E
        {
            continue;
        }
        let pct = r[5];
        let state = r[6];
        if state == 0 {
            return QueryResult { answered: true, online: false, percent: -1 };
        }
        if state > 3 || pct > 100 {
            return QueryResult::default();
        }
        return QueryResult { answered: true, online: true, percent: pct as i32 };
    }
}

/// The shared Semico status query (family_readers.h SemicoQuery): fills connected, percent and
/// asleep on `status` and reports whether the keyboard answered at all.
///
/// Exported for reuse (autodetect reads Semico layouts, like C++ `ReadSemico`); `poll_semico`
/// uses the inner `query_status` directly to match C++ `PollSemico`.
#[allow(dead_code)]
pub fn semico_query(d: &mut dyn HidIo, status: &mut DeviceStatus) -> bool {
    let result = query_status(d);
    status.connected = result.online;
    status.percent = result.percent;
    status.asleep = result.answered && !result.online; // answered, keyboard switched off
    result.answered
}

fn keyboard_name(pid: u16, known_cable_pid: u16, c: &crate::hid::HidColl) -> String {
    if let Some(n) = known_model_name(pid) {
        return n.into();
    }
    if let Some(n) = known_model_name(known_cable_pid) {
        return n.into();
    }
    let name = hid_product(c);
    let generic = name.is_empty() || name == "2.4 Wireless Device" || name == "USB Gaming Keyboard";
    if generic { "Wireless keyboard".into() } else { name }
}

pub fn poll_semico(ctx: &mut PollContext) {
    let mut products = ctx.products(VID);
    let known_cable_pid = products
        .iter()
        .find(|(_, pid)| is_cable_pid(*pid))
        .map(|(_, pid)| *pid)
        .unwrap_or(0);

    // Poll dongle first so an active 2.4 GHz keyboard answers immediately even if the USB cable
    // is also plugged in for charging (the cable collection times out while switched to 2.4G).
    products.sort_by_key(|&(_, pid)| pid != PID_DONGLE);

    let mut found_online = false;
    let mut answered_offline: Vec<u16> = Vec::new();

    for &(_, pid) in &products {
        if !is_known_pid(pid) {
            continue;
        }
        for c in ctx.find(VID, pid, |c| {
            c.iface == 0 && c.page() == 0xFF02 && c.usage() == 0x0002
                && c.in_len() == 65 && c.out_len() == 65
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let q = query_status(d.as_mut());
            if !q.answered {
                continue;
            }
            if !q.online {
                answered_offline.push(pid);
                break;
            }
            let mut s = DeviceStatus::default();
            s.key = "semico:1A2C".into();
            s.name = keyboard_name(pid, known_cable_pid, &c);
            s.kind = DeviceKind::Keyboard;
            s.via = if is_cable_pid(pid) { "USB cable" } else { "2.4 GHz receiver" }.into();
            s.percent = q.percent;
            s.grace_sec = 1800; // keep last reading dimmed if the keyboard sleeps
            ctx.add(s, VID, pid);
            found_online = true;
            break;
        }
        if found_online {
            break;
        }
    }

    if found_online {
        // Claim any sibling PID (e.g. cable plugged in for charging while switched to 2.4G).
        for &(vid, pid) in &products {
            if is_known_pid(pid) {
                ctx.claim(vid, pid);
            }
        }
    } else if !answered_offline.is_empty() {
        let mut s = DeviceStatus::default();
        s.key = "semico:1A2C".into();
        s.name = known_model_name(known_cable_pid)
            .map(String::from)
            .unwrap_or_else(|| "Wireless keyboard".into());
        s.kind = DeviceKind::Keyboard;
        s.via = "2.4 GHz receiver".into();
        s.connected = false;
        ctx.out.push(s);
        for pid in answered_offline {
            ctx.claim(VID, pid);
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
            path: format!("semico-{pid:04X}"),
            vid: VID,
            pid,
            iface: 0,
            caps: HidCaps {
                usage_page: 0xFF02,
                usage: 0x0002,
                input_report_byte_length: 65,
                output_report_byte_length: 65,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A status reply with the report ID 0 stripped: [AA 55 CC 33 0E percent state ...].
    fn reply(percent: u8, state: u8) -> Vec<u8> {
        vec![0xAA, 0x55, 0xCC, 0x33, 0x0E, percent, state]
    }

    #[test]
    fn dongle_query_returns_level() {
        let mut io = MockFactory::new().with_reads(vec![reply(88, 1)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(PID_DONGLE), &mut io);
        poll_semico(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "semico:1A2C");
        assert_eq!(s.name, "Wireless keyboard"); // no product string: generic fallback
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 88);
        assert!(!s.charging); // state=1 does not mean charging (X98 tests)
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID_DONGLE));
        let w = &probe.writes()[0];
        assert_eq!(w.len(), 65);
        assert_eq!(&w[0..6], &[0x00, 0xAA, 0x55, 0xCC, 0x33, 0x0E]);
        assert!(w[6..].iter().all(|&b| b == 0));
    }

    #[test]
    fn dongle_is_polled_before_the_cable() {
        // Cable and dongle both present: the dongle answers first and wins the entry.
        let mut io = MockFactory::new().with_reads(vec![reply(64, 2)]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls.push(collection(PID_X98_CABLE));
        ctx.colls.push(collection(PID_DONGLE));
        poll_semico(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].via, "2.4 GHz receiver");
        assert_eq!(ctx.out[0].percent, 64);
        // Siblings are claimed too (cable plugged in for charging while switched to 2.4G).
        assert!(ctx.is_claimed(VID, PID_X98_CABLE));
    }

    #[test]
    fn cable_keyboard_gets_its_model_name() {
        let mut io = MockFactory::new().with_reads(vec![reply(100, 3)]);
        let mut ctx = test_ctx(collection(PID_AK820_CABLE), &mut io);
        poll_semico(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].name, "AJAZZ AK820 Max Plus");
        assert_eq!(ctx.out[0].via, "USB cable");
        assert_eq!(ctx.out[0].percent, 100);
    }

    #[test]
    fn offline_answer_lists_a_disconnected_keyboard() {
        // state 0: answered but the keyboard is switched off.
        let mut io = MockFactory::new().with_reads(vec![reply(0, 0)]);
        let mut ctx = test_ctx(collection(PID_X98_CABLE), &mut io);
        poll_semico(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "semico:1A2C");
        assert_eq!(s.name, "Attack Shark X98"); // from the known cable pid
        assert!(!s.connected);
        assert_eq!(s.percent, -1);
        assert!(ctx.is_claimed(VID, PID_X98_CABLE));
    }

    #[test]
    fn invalid_state_or_level_is_not_answered() {
        // state 4 and percent 101 both fail the sanity gates: nothing is listed.
        let mut io = MockFactory::new().with_reads(vec![reply(50, 4)]);
        let mut ctx = test_ctx(collection(PID_DONGLE), &mut io);
        poll_semico(&mut ctx);
        assert!(ctx.out.is_empty());
        let mut io = MockFactory::new().with_reads(vec![reply(101, 1)]);
        let mut ctx = test_ctx(collection(PID_DONGLE), &mut io);
        poll_semico(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn wrong_marker_frames_are_skipped() {
        let mut io = MockFactory::new().with_reads(vec![
            vec![0xAA, 0x55, 0xCC, 0x33, 0x0F, 50, 1], // wrong command
            reply(35, 1),                              // accepted
        ]);
        let mut ctx = test_ctx(collection(PID_DONGLE), &mut io);
        poll_semico(&mut ctx);
        assert_eq!(ctx.out[0].percent, 35);
    }

    #[test]
    fn other_1a2c_products_are_not_matched() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(0x1234), &mut io);
        poll_semico(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
