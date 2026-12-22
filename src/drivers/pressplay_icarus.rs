//! Press Play ICARUS V2 Nearlink (7768:6434) and AJAZZ AJ159NL P NearLink (7768:6425), both on
//! the vendor collection FFB2:0001 with 64-byte reports and report id 06.
//! ICARUS uses its own documented 06 05 / 06 05 26 battery reply: SET_OUTPUT_AND_READ
//! [06][05][00 ...], reply [06][05][26] ... with the level at byte 13.
//! AJAZZ uses the receiver's 06 FA status input report: byte 6 is percent and byte 7 is the
//! charging flag. Its setup exchange mirrors the official AJAZZ app's read-only output reports
//! captured on HID interface 1: 06 05, 06 05, 06 07, 06 11, 06 31 3B, 06 31 05 3B (each padded
//! to the 64-byte output-report length by the transport), then listens for the 06 FA status
//! push. The receiver handle stays open between polls so status reports can queue between
//! refreshes (the AJAZZ app also keeps its HID collection open); the last valid reading is
//! retained. This module owns the shared Icarus reader (family_readers.h IcarusQueryBattery):
//! the AJAZZ NearLink devices share the layout.

use std::collections::{BTreeSet, HashMap};
use std::cell::RefCell;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidIo, PollContext};

const VID: u16 = 0x7768;
const ICARUS_PID: u16 = 0x6434;
const AJAZZ_PID: u16 = 0x6425;
const USAGE_PAGE: u16 = 0xFFB2;
const USAGE: u16 = 0x0001;
const REPORT_LEN: usize = 64;
const REPORT_ID: u8 = 0x06;

// ---- Press Play ICARUS V2 ----------------------------------------------------------------------------

const ICARUS_BATTERY_COMMAND: u8 = 0x05;
const ICARUS_REPLY_MARKER: u8 = 0x26;
const ICARUS_PERCENT_OFFSET: usize = 13;

/// Writes the read-only battery query and accepts the reply only when it echoes the report id
/// and command, carries the 0x26 marker and a sane level.
pub fn icarus_query_battery(d: &mut dyn HidIo, percent: &mut i32) -> bool {
    d.flush();
    let mut request = vec![0u8; REPORT_LEN];
    request[0] = REPORT_ID;
    request[1] = ICARUS_BATTERY_COMMAND;
    let mut reply = Vec::new();
    let n = d.set_output_and_read(&request, &mut reply, 500);
    if n < (ICARUS_PERCENT_OFFSET + 1) as i32 || reply.len() < ICARUS_PERCENT_OFFSET + 1
        || reply[0] != REPORT_ID || reply[1] != ICARUS_BATTERY_COMMAND
        || reply[2] != ICARUS_REPLY_MARKER || reply[ICARUS_PERCENT_OFFSET] > 100
    {
        return false;
    }
    *percent = reply[ICARUS_PERCENT_OFFSET] as i32;
    true
}

fn poll_icarus(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, ICARUS_PID) {
        return;
    }
    for c in ctx.find(VID, ICARUS_PID, |c| {
        c.page() == USAGE_PAGE && c.usage() == USAGE && c.in_len() as usize == REPORT_LEN
            && c.out_len() as usize == REPORT_LEN
    }) {
        let Some(mut d) = ctx.open(&c) else { continue };
        let mut percent = -1;
        if !icarus_query_battery(d.as_mut(), &mut percent) {
            continue;
        }
        let mut s = DeviceStatus::default();
        s.key = "pressplay:icarus-v2".into();
        s.name = "Press Play ICARUS V2 Nearlink".into();
        s.kind = DeviceKind::Mouse;
        s.via = "2.4 GHz receiver".into();
        s.percent = percent;
        ctx.add(s, VID, ICARUS_PID);
        break;
    }
}

// ---- AJAZZ AJ159NL P -----------------------------------------------------------------------------------

/// The official AJAZZ app's read-only initialization/status sequence, report id 6; each command
/// is padded to the 64-byte output-report length by the transport.
const AJAZZ_STARTUP_COMMANDS: [&[u8]; 6] = [
    &[REPORT_ID, 0x05],
    &[REPORT_ID, 0x05],
    &[REPORT_ID, 0x07],
    &[REPORT_ID, 0x11],
    &[REPORT_ID, 0x31, 0x3B],
    &[REPORT_ID, 0x31, 0x05, 0x3B],
];

/// Captured AJAZZ NearLink input report:
/// 06 FA 03 00 00 03 [percent 0..100] [charging 0|1] ...
fn decode_ajazz_status(report: &[u8], percent: &mut i32, charging: &mut bool) -> bool {
    if report.len() < 8 || report[0] != REPORT_ID || report[1] != 0xFA
        || report[2] != 0x03 || report[5] != 0x03 || report[6] > 100 || report[7] > 1
    {
        return false;
    }
    *percent = report[6] as i32;
    *charging = report[7] != 0;
    true
}

struct AjazzSession {
    device: Box<dyn HidIo>,
    percent: i32,
    charging: bool,
}

thread_local! {
    /// Keep the receiver handle open between polls so input status reports can queue between
    /// refreshes (the AJAZZ app also keeps its HID collection open), by collection path
    /// (C++ `static std::map<std::wstring, AjazzSession>`).
    static AJAZZ_SESSIONS: RefCell<HashMap<String, AjazzSession>> = RefCell::new(HashMap::new());
}

fn poll_ajazz_nearlink(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, AJAZZ_PID) {
        return;
    }
    let colls = ctx.find(VID, AJAZZ_PID, |c| {
        c.iface == 1 && c.page() == USAGE_PAGE && c.usage() == USAGE
            && c.in_len() as usize == REPORT_LEN && c.out_len() as usize == REPORT_LEN
    });
    let present: BTreeSet<String> = colls.iter().map(|c| c.path.clone()).collect();

    for c in &colls {
        // Open the session on first sight, then run the app's setup exchange until the first
        // valid status arrives; afterwards just listen for later 06 FA status pushes rather
        // than repeatedly replaying the startup/configuration exchange.
        let reading: Option<(i32, bool)> = AJAZZ_SESSIONS.with(|m| {
            let mut m = m.borrow_mut();
            if !m.contains_key(&c.path) {
                let Some(mut d) = ctx.open(c) else { return None };
                d.flush();
                m.insert(c.path.clone(), AjazzSession { device: d, percent: -1, charging: false });
            }
            let session = m.get_mut(&c.path)?;
            if session.percent < 0 {
                for cmd in AJAZZ_STARTUP_COMMANDS {
                    let mut reply = Vec::new();
                    if session.device.set_output_and_read(cmd, &mut reply, 250) > 0 {
                        let mut p = -1;
                        let mut ch = false;
                        if decode_ajazz_status(&reply, &mut p, &mut ch) {
                            session.percent = p;
                            session.charging = ch;
                        }
                    }
                }
            }
            // The battery/charging status is a separate 06 FA input report, not the 06 05/07/11/31
            // command echo. It may arrive just after setup or be queued after a state change, so
            // listen briefly and retain the last valid reading between polls. Wait long only
            // until the first reading: after that a push is either queued already or the last
            // value stands, and a 1.5 s wait on every refresh would slow down all other devices.
            let first = session.percent < 0;
            for i in 0..6 {
                let mut report = Vec::new();
                let n = session.device.read(&mut report, if i == 0 && first { 1500 } else { 50 });
                if n < 0 {
                    break;
                }
                let mut p = -1;
                let mut ch = false;
                if decode_ajazz_status(&report, &mut p, &mut ch) {
                    session.percent = p;
                    session.charging = ch;
                }
            }
            if session.percent >= 0 {
                Some((session.percent, session.charging))
            } else {
                None
            }
        });
        if let Some((percent, charging)) = reading {
            let mut s = DeviceStatus::default();
            s.key = "ajazz:aj159nlp-nearlink".into();
            s.name = "AJAZZ AJ159NL P".into();
            s.kind = DeviceKind::Mouse;
            s.via = "2.4 GHz receiver".into();
            s.percent = percent;
            s.charging = charging;
            s.grace_sec = 1800;
            ctx.add(s, VID, AJAZZ_PID);
            break;
        }
    }

    // Drop sessions of collections that are no longer present.
    AJAZZ_SESSIONS.with(|m| m.borrow_mut().retain(|path, _| present.contains(path)));
}

pub fn poll_pressplay_icarus(ctx: &mut PollContext) {
    poll_icarus(ctx);
    poll_ajazz_nearlink(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection(vid_pid: u16, iface: i32) -> HidColl {
        HidColl {
            path: format!("nearlink-{vid_pid:04X}"),
            vid: VID,
            pid: vid_pid,
            iface,
            caps: HidCaps {
                usage_page: USAGE_PAGE,
                usage: USAGE,
                input_report_byte_length: REPORT_LEN as u16,
                output_report_byte_length: REPORT_LEN as u16,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// An ICARUS battery reply: [06][05][26] ... level at byte 13.
    fn icarus_reply(level: u8) -> Vec<u8> {
        let mut r = vec![0u8; REPORT_LEN];
        r[0] = REPORT_ID;
        r[1] = ICARUS_BATTERY_COMMAND;
        r[2] = ICARUS_REPLY_MARKER;
        r[ICARUS_PERCENT_OFFSET] = level;
        r
    }

    /// A captured AJAZZ status push: 06 FA 03 00 00 03 [percent] [charging] ...
    fn ajazz_reply(percent: u8, charging: u8) -> Vec<u8> {
        let mut r = vec![0u8; REPORT_LEN];
        r[0] = REPORT_ID;
        r[1] = 0xFA;
        r[2] = 0x03;
        r[5] = 0x03;
        r[6] = percent;
        r[7] = charging;
        r
    }

    #[test]
    fn icarus_answers_the_battery_query() {
        let mut io = MockFactory::new().with_reads(vec![icarus_reply(83)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(ICARUS_PID, 0), &mut io);
        poll_pressplay_icarus(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "pressplay:icarus-v2");
        assert_eq!(s.name, "Press Play ICARUS V2 Nearlink");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 83);
        assert!(ctx.is_claimed(VID, ICARUS_PID));
        let w = &probe.writes()[0];
        assert_eq!(w.len(), REPORT_LEN);
        assert_eq!(w[0], REPORT_ID);
        assert_eq!(w[1], ICARUS_BATTERY_COMMAND);
        assert!(w[2..].iter().all(|&b| b == 0));
        // The AJAZZ product is absent from this context.
        assert_eq!(io.opens(), 1);
    }

    #[test]
    fn icarus_rejects_wrong_marker_command_or_level() {
        let mut r = icarus_reply(50);
        r[2] = 0x27;  // wrong marker
        let mut io = MockFactory::new().with_reads(vec![r]);
        let mut ctx = test_ctx(collection(ICARUS_PID, 0), &mut io);
        poll_icarus(&mut ctx);
        assert!(ctx.out.is_empty());
        let r = icarus_reply(101);  // level over 100
        let mut io = MockFactory::new().with_reads(vec![r]);
        let mut ctx = test_ctx(collection(ICARUS_PID, 0), &mut io);
        poll_icarus(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn ajazz_startup_then_status_push() {
        // The setup exchange replays the app's six commands; the status arrives as a 06 FA push.
        let mut io = MockFactory::new().with_reads(vec![
            // six command echoes, none of them a valid status ...
            vec![REPORT_ID, 0x05],
            vec![REPORT_ID, 0x05],
            vec![REPORT_ID, 0x07],
            vec![REPORT_ID, 0x11],
            vec![REPORT_ID, 0x31, 0x3B],
            vec![REPORT_ID, 0x31, 0x05, 0x3B],
            // ... then the real status push.
            ajazz_reply(64, 1),
        ]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(AJAZZ_PID, 1), &mut io);
        poll_pressplay_icarus(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "ajazz:aj159nlp-nearlink");
        assert_eq!(s.name, "AJAZZ AJ159NL P");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 64);
        assert!(s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, AJAZZ_PID));
        // Six startup commands, each padded by the transport.
        let writes = probe.writes();
        assert_eq!(writes.len(), 6);
        assert_eq!(writes[0], &[REPORT_ID, 0x05]);
        assert_eq!(writes[4], &[REPORT_ID, 0x31, 0x3B]);
        assert_eq!(writes[5], &[REPORT_ID, 0x31, 0x05, 0x3B]);
    }

    #[test]
    fn ajazz_retains_the_last_reading_between_polls() {
        // First poll: setup + status push. Second poll (same thread, session kept): the startup
        // exchange is skipped, the queued push is read and the reading is retained. The session
        // keeps the handle from the first poll, so both polls share one factory.
        let mut io = MockFactory::new().with_reads(vec![ajazz_reply(55, 0)]);
        let mut ctx = test_ctx(collection(AJAZZ_PID, 1), &mut io);
        poll_pressplay_icarus(&mut ctx);
        assert_eq!(ctx.out[0].percent, 55);
        io.push_reads(vec![ajazz_reply(52, 1)]);
        let probe2 = io.clone();
        let mut ctx2 = test_ctx(collection(AJAZZ_PID, 1), &mut io);
        poll_pressplay_icarus(&mut ctx2);
        assert_eq!(ctx2.out.len(), 1);
        assert_eq!(ctx2.out[0].percent, 52);
        assert!(ctx2.out[0].charging);
        // No writes on the second poll: the session is already initialized.
        assert_eq!(probe2.writes().len(), 6);
    }

    #[test]
    fn ajazz_invalid_status_frames_are_skipped() {
        let mut p = -1;
        let mut ch = false;
        assert!(decode_ajazz_status(&ajazz_reply(100, 1), &mut p, &mut ch));
        assert_eq!(p, 100);
        assert!(ch);
        let mut r = ajazz_reply(50, 0);
        r[1] = 0x05;  // wrong command byte
        assert!(!decode_ajazz_status(&r, &mut p, &mut ch));
        let r = ajazz_reply(101, 0);  // percent over 100
        assert!(!decode_ajazz_status(&r, &mut p, &mut ch));
        let r = ajazz_reply(50, 2);  // charging flag over 1
        assert!(!decode_ajazz_status(&r, &mut p, &mut ch));
        assert!(!decode_ajazz_status(&[REPORT_ID, 0xFA, 0x03], &mut p, &mut ch));  // too short
    }

    #[test]
    fn ajazz_wrong_collection_layout_is_not_opened() {
        let mut coll = collection(AJAZZ_PID, 0);  // iface must be 1
        coll.iface = 0;
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_ajazz_nearlink(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
