//! MCHOSE first-generation A5 mice (VID 2023): A5 Pro and A5 Pro Max. These predate M HUB and
//! use a different chip and protocol from the 5253 / 3837 families in mchose.rs:
//!   2023:F013  1K 2.4 GHz receiver (shared by A5 Pro and A5 Pro Max; product string
//!              "MCHOSE A5 2.4G"),
//!   2023:F015  4K 2.4 GHz receiver (shared as well),
//!   2023:F017  A5 Pro on its USB cable,
//!   2023:F018  A5 Pro Max 1K receiver (Klegus/mchose-macos table),
//!   2023:F019  A5 Pro Max on its USB cable.
//! Transport: 64-byte feature reports (65 with the report id) on the vendor collection, usage
//! page FFFF (interface 2), report id 0. Only the battery read is sent:
//!   request: [00 report id][00 00][route 02 = mouse][len 02][page 00][cmd 83][00 ...]
//!   reply:   read back with a get-feature on report id 0:
//!            [00 report id][A1 success][..][..][..][page 00][cmd 83][charging][level]
//!            (0xA1 = OK, 0xA3 = unsupported; page and command are echoed)
//! The mouse only answers while it is awake, so the reference writes once, waits 34 ms, then
//! reads back up to eight times with one re-send in the middle; a silent receiver means the
//! mouse is asleep or off, and is only shown as asleep once its mouse has answered at least once
//! (a cable mouse never is — it simply disappears when asleep).
//! Sources:
//!   - github.com/z750sasr/mchose-a5-pro-max-web-driver (MIT), docs/PROTOCOL.md,
//!   - github.com/HeyOkay/HaloBattery (MIT), providers/mchose.py (34 ms / 8-read loop,
//!     confirmed on a real A5 Pro Max on the F013 receiver, issue #149),
//!   - github.com/Klegus/mchose-macos (MIT), README + mchose_config.py (the id table; F017 and
//!     F018 come from this table only, not tested on real hardware),
//!   - github.com/OpenMouse-Project/mouse-protocol, docs/mchose-a5-gen1.md (documentation only).
//! VID 2023 is not used by any other driver (Glorious' 0x2023 is a product id under VID 258A).

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidIo, PollContext};
use crate::win::sleep_ms;

const VID: u16 = 0x2023;
const REPORT_ID: u8 = 0x00;
const ROUTE_MOUSE: u8 = 0x02;
const PAGE: u8 = 0x00;
const CMD_BATTERY: u8 = 0x83;
const OK: u8 = 0xA1;

struct Model {
    pid: u16,
    name: &'static str,
    cable: bool,
}

const MODELS: [Model; 5] = [
    Model { pid: 0xF013, name: "MCHOSE A5 Pro / Pro Max", cable: false },
    Model { pid: 0xF015, name: "MCHOSE A5 Pro / Pro Max", cable: false },
    Model { pid: 0xF017, name: "MCHOSE A5 Pro", cable: true },
    Model { pid: 0xF018, name: "MCHOSE A5 Pro Max", cable: false },
    Model { pid: 0xF019, name: "MCHOSE A5 Pro Max", cable: true },
];

fn request(len: usize) -> Vec<u8> {
    let mut req = vec![0u8; len];
    req[0] = REPORT_ID;
    req[3] = ROUTE_MOUSE;
    req[4] = 2;  // payload length, as in the reference
    req[5] = PAGE;
    req[6] = CMD_BATTERY;
    req
}

/// r[0] is the report id on Windows; the A1 marker may or may not follow it directly.
/// True for a battery reply: the marker, then the echoed page and command, charging, level.
fn parse(r: &[u8], level: &mut i32, charging: &mut bool) -> bool {
    if r.len() < 9 { return false; }
    if r[0] != OK && r[1] != OK { return false; }
    let at = if r[1] == OK { 1 } else { 0 };
    if r[at + 4] != PAGE || r[at + 5] != CMD_BATTERY { return false; }
    let lv = r[at + 7];
    if lv == 0xFF { return false; }
    *level = (if lv > 100 { 100 } else { lv }) as i32;  // the reference clamps to 100
    *charging = r[at + 6] != 0;
    true
}

/// 1 = battery read, 0 = collection works but the mouse did not answer, -1 = could not talk to it.
fn query(d: &mut dyn HidIo, feat_len: u16, level: &mut i32, charging: &mut bool) -> i32 {
    let req = request(feat_len as usize);
    if !d.set_feature(&req) { return -1; }
    sleep_ms(34);
    for attempt in 0..8 {
        if attempt == 3 {
            if !d.set_feature(&req) { return -1; }
            sleep_ms(34);
        }
        let mut r = Vec::new();
        if d.get_feature(REPORT_ID, &mut r) && parse(&r, level, charging) { return 1; }
        sleep_ms(30);
    }
    0
}

pub fn poll_mchose_a5(ctx: &mut PollContext) {
    // Thread-local so unit tests are deterministic; one poll worker thread in production.
    thread_local! {
        /// A silent receiver is only shown as asleep once its mouse has answered.
        static ANSWERED: std::cell::RefCell<std::collections::BTreeSet<u16>> =
            std::cell::RefCell::new(std::collections::BTreeSet::new());
    }
    for m in &MODELS {
        if ctx.is_claimed(VID, m.pid) { continue; }
        let mut colls = ctx.find(VID, m.pid, |c| c.page() == 0xFFFF && c.feat_len() >= 65);
        // interface 2 first: that is where the references talk to it
        colls.sort_by_key(|c| std::cmp::Reverse(c.iface == 2));
        let mut state = -1;
        let mut level = 0;
        let mut charging = false;
        for c in &colls {
            let Some(mut d) = ctx.open_feature_only(c) else { continue };
            let st = query(d.as_mut(), c.feat_len(), &mut level, &mut charging);
            if st > state { state = st; }
            if st == 1 { break; }
        }
        if state < 0 { continue; }
        let mut s = DeviceStatus::default();
        s.key = format!("mchose-a5:{}", hex4(m.pid));
        s.name = m.name.into();
        s.kind = DeviceKind::Mouse;
        s.via = if m.cable { "USB cable" } else { "2.4 GHz receiver" }.into();
        if state == 1 {
            ANSWERED.with(|a| a.borrow_mut().insert(m.pid));
            s.percent = level;
            s.charging = charging;
        } else {
            if m.cable || !ANSWERED.with(|a| a.borrow().contains(&m.pid)) { continue; }
            s.asleep = true;
        }
        ctx.add(s, VID, m.pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl, PollContext};

    fn collection(pid: u16, iface: i32) -> HidColl {
        HidColl {
            path: format!("a5-{pid:04X}"),
            vid: VID,
            pid,
            iface,
            caps: HidCaps {
                usage_page: 0xFFFF,
                usage: 0x0001,
                feature_report_byte_length: 65,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A battery reply: [00 report id][A1][00 00 00][page 00][cmd 83][charging][level].
    fn reply(charging: u8, level: u8) -> Vec<u8> {
        let mut r = vec![0u8; 65];
        r[1] = OK;
        r[5] = PAGE;
        r[6] = CMD_BATTERY;
        r[7] = charging;
        r[8] = level;
        r
    }

    #[test]
    fn parse_accepts_the_battery_reply() {
        let mut level = 0;
        let mut charging = false;
        assert!(parse(&reply(1, 55), &mut level, &mut charging));
        assert_eq!(level, 55);
        assert!(charging);
        // Without the leading report id the marker sits at byte 0 and the payload shifts down.
        let mut r = reply(0, 100);
        r[0] = OK;
        r[1] = 0x00;
        r[5] = CMD_BATTERY;  // page/cmd echo moves up one byte (page 00 stays at r[4])
        r[6] = 0;            // charging
        r[7] = 100;          // level
        assert!(parse(&r, &mut level, &mut charging));
        assert_eq!(level, 100);
        assert!(!charging);
    }

    #[test]
    fn parse_rejects_wrong_page_command_and_marker() {
        let mut level = 0;
        let mut charging = false;
        let mut r = reply(0, 50);
        r[5] = 0x01;  // wrong page echo
        assert!(!parse(&r, &mut level, &mut charging));
        let mut r = reply(0, 50);
        r[6] = 0x84;  // wrong command echo
        assert!(!parse(&r, &mut level, &mut charging));
        let mut r = reply(0, 50);
        r[0] = 0x01;
        r[1] = 0x02;  // no A1 marker at all
        assert!(!parse(&r, &mut level, &mut charging));
        assert!(!parse(&[OK], &mut level, &mut charging));  // too short
    }

    #[test]
    fn parse_clamps_the_level_and_rejects_ff() {
        let mut level = 0;
        let mut charging = false;
        assert!(parse(&reply(0, 200), &mut level, &mut charging));
        assert_eq!(level, 100);  // clamped
        assert!(!parse(&reply(0, 0xFF), &mut level, &mut charging));
        assert!(!parse(&[OK, 0x00], &mut level, &mut charging));  // too short
    }

    #[test]
    fn receiver_reads_battery_over_feature_reports() {
        let mut io = MockFactory::new().with_feature_reads(vec![reply(0, 62)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0xF013, 2), &mut io);
        poll_mchose_a5(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "mchose-a5:F013");
        assert_eq!(s.name, "MCHOSE A5 Pro / Pro Max");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 62);
        assert!(!s.charging && !s.asleep);
        assert!(ctx.is_claimed(VID, 0xF013));
        // One write per query attempt that got an answer: the initial set_feature only.
        let writes = probe.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].len(), 65);
        assert_eq!(writes[0][0], REPORT_ID);
        assert_eq!(writes[0][3], ROUTE_MOUSE);
        assert_eq!(writes[0][4], 2);
        assert_eq!(writes[0][5], PAGE);
        assert_eq!(writes[0][6], CMD_BATTERY);
    }

    #[test]
    fn interface_2_collection_is_probed_first() {
        // Two collections for one pid; the driver must open the interface-2 one first.
        let mut io = MockFactory::new().with_feature_reads(vec![reply(0, 40)]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls.push(collection(0xF015, 0));  // listed first, wrong interface
        ctx.colls.push(collection(0xF015, 2));  // the reference interface
        poll_mchose_a5(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(io.opened_colls().first().unwrap().iface, 2);
    }

    #[test]
    fn silent_receiver_is_not_listed_until_it_answers() {
        // A brand-new receiver whose mouse never answers is not shown at all ...
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(0xF017, 2), &mut io);
        poll_mchose_a5(&mut ctx);
        assert!(ctx.out.is_empty());
        // ... once the cable mouse has answered, a silent receiver shows as asleep.
        let mut io2 = MockFactory::new().with_feature_reads(vec![reply(0, 70)]);
        let mut ctx2 = test_ctx(collection(0xF019, 2), &mut io2);
        poll_mchose_a5(&mut ctx2);
        assert_eq!(ctx2.out.len(), 1);
        assert_eq!(ctx2.out[0].key, "mchose-a5:F019");
        let mut io3 = MockFactory::new();  // silent
        let mut ctx3 = test_ctx(collection(0xF018, 2), &mut io3);
        poll_mchose_a5(&mut ctx3);
        assert!(ctx3.out.is_empty());  // 0xF018 has not answered on this thread yet
    }

    #[test]
    fn answered_receiver_goes_asleep_when_silent() {
        // First poll: the mouse answers (the receiver is now "known answered"). Second poll on
        // the same thread with a silent receiver for that pid: listed as asleep, not dropped.
        let mut io = MockFactory::new().with_feature_reads(vec![reply(0, 62)]);
        let mut ctx = test_ctx(collection(0xF013, 2), &mut io);
        poll_mchose_a5(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 62);
        let mut io2 = MockFactory::new();  // silent this time
        let mut ctx2 = test_ctx(collection(0xF013, 2), &mut io2);
        poll_mchose_a5(&mut ctx2);
        assert_eq!(ctx2.out.len(), 1);
        assert!(ctx2.out[0].asleep);
        assert_eq!(ctx2.out[0].percent, -1);
    }
}