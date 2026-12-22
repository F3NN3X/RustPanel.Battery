//! Bloody Wireless M-Esport mice (R72 / R73 / R76 / R77 series, VID 0x1956, E-Signal platform).
//! Protocol notes and the 28-model table from Bloody Wireless M-Esport Editor (ESAPI.dll and
//! VendorConfig.ini) live below; Tested live on a Bloody R72 Ultra over its 2.4 GHz
//! receiver (1956:3031); wired USB cable PIDs and charging/dock flags come from Wireless M-Esport
//! Editor and are covered by simulated tests. Only read-only queries (0x80 firmware/link check and
//! 0x80 0xFF status notify) are ever sent; older R36 Pro/Ultra devices (3001..3004, different
//! ESAPI.dll) are not matched.
//!
//! Transport:
//!  * Command collection: FF02:0001 (9-byte feature report, 65-byte input/output reports, Report ID 0x00).
//!    Feature request payload is 8 bytes whose byte sum mod 256 equals 0xFF:
//!      - 0x80 (GetFirmwareVersion): [0x00, 0x80, 0, 0, 0, 0, 0, 0, 0x7F]
//!        Input reply on FF02:0001 (after leading 0x00 report ID is stripped):
//!        [0x80, fw_hi, fw_lo, 0x00, model_id, rf_connected, ...]
//!      - 0x80 0xFF (setUiReadyForNotify): [0x00, 0x80, 0xFF, 0, 0, 0, 0, 0, 0x80]
//!        Triggers an immediate burst of 8-byte numbered input reports (Report ID 0x06) on FF01:0001.
//!  * Notification collection: FF01:0001 (8-byte input reports, Report ID 0x06):
//!      - [0x06, 0x56, percent, charging, ...]  (percent 0..100, 0xFF = unknown/asleep; charging != 0)
//!      - [0x06, 0x58, dock_active, ...]        (dock_active != 0 when charging on dock)
//!      - [0x06, 0x55, 0xBB, ...]               (end-of-burst sentinel)
//! Port of src/drivers/bloody.cpp + bloody_protocol.h.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x1956;

const CMD_PAGE: u16 = 0xFF02;
const CMD_USAGE: u16 = 0x0001;
const CMD_FEAT_LEN: u16 = 9;
const CMD_IN_LEN: u16 = 65;

const NOTIFY_PAGE: u16 = 0xFF01;
const NOTIFY_USAGE: u16 = 0x0001;
const NOTIFY_IN_LEN: u16 = 8;
const NOTIFY_REPORT_ID: u8 = 0x06;

struct Model {
    model_id: u8,
    wired_pid: u16,
    name: &'static str,
}

struct FirmwareInfo {
    model_id: u8,
    rf_connected: bool,
}

struct NotifyState {
    percent: i32,      // 0..100 when valid; -1 when unknown/0xFF
    saw_battery: bool, // 0x56 battery notification seen in this burst
    charging: bool,    // cable / USB charging flag (0x56 byte 3)
    dock_charging: bool, // charging dock node active (0x58 byte 2)
    done: bool,        // trailing end-of-burst sentinel (0x55 0xBB) seen after 0x56
}

impl Default for NotifyState {
    fn default() -> Self {
        Self { percent: -1, saw_battery: false, charging: false, dock_charging: false, done: false }
    }
}

const RECEIVER_PIDS: [u16; 4] = [
    0x3031, // R72 / R73 / R76 / R77 shared 2.4 GHz receiver
    0x3064, // R72 / R73 Duo / +60E shared receiver
    0x3088, // R72 / R73 / R76 Duo3 shared receiver
    0x2088, // R73-61F shared receiver
];

const MODELS: [Model; 28] = [
    Model { model_id: 0x01, wired_pid: 0x3065, name: "Bloody R72 Ultra" },
    Model { model_id: 0x02, wired_pid: 0x3066, name: "Bloody R72 Pro" },
    Model { model_id: 0x03, wired_pid: 0x3067, name: "Bloody R73 Ultra" },
    Model { model_id: 0x04, wired_pid: 0x3068, name: "Bloody R73 Pro" },
    Model { model_id: 0x0B, wired_pid: 0x3046, name: "Bloody R72 Ultra Duo" },
    Model { model_id: 0x0C, wired_pid: 0x3047, name: "Bloody R72 Pro Duo" },
    Model { model_id: 0x0F, wired_pid: 0x3050, name: "Bloody R73 Ultra Duo" },
    Model { model_id: 0x10, wired_pid: 0x3051, name: "Bloody R73 Pro Duo" },
    Model { model_id: 0x15, wired_pid: 0x3078, name: "Bloody R72 Ultra Duo3" },
    Model { model_id: 0x16, wired_pid: 0x3079, name: "Bloody R72 Pro Duo3" },
    Model { model_id: 0x17, wired_pid: 0x3080, name: "Bloody R73 Ultra Duo3" },
    Model { model_id: 0x18, wired_pid: 0x3081, name: "Bloody R73 Pro Duo3" },
    Model { model_id: 0x19, wired_pid: 0x3117, name: "Bloody R76 Ultra Duo3" },
    Model { model_id: 0x1A, wired_pid: 0x3118, name: "Bloody R76 Pro Duo3" },
    Model { model_id: 0x1C, wired_pid: 0x3154, name: "Bloody R72A2 Ultra" },
    Model { model_id: 0x32, wired_pid: 0x3082, name: "Bloody R72 Ultra3" },
    Model { model_id: 0x33, wired_pid: 0x3083, name: "Bloody R72 Pro3" },
    Model { model_id: 0x34, wired_pid: 0x3084, name: "Bloody R73 Ultra3" },
    Model { model_id: 0x35, wired_pid: 0x3085, name: "Bloody R73 Pro3" },
    Model { model_id: 0x36, wired_pid: 0x3115, name: "Bloody R76 Ultra3" },
    Model { model_id: 0x37, wired_pid: 0x3116, name: "Bloody R76 Pro3" },
    Model { model_id: 0x38, wired_pid: 0x3139, name: "Bloody R77 Ultra3" },
    Model { model_id: 0x40, wired_pid: 0x2149, name: "Bloody R73-61F Ultra" },
    Model { model_id: 0x41, wired_pid: 0x2150, name: "Bloody R73-61F Pro" },
    Model { model_id: 0x42, wired_pid: 0x1149, name: "Bloody R72 Ultra+60E" },
    Model { model_id: 0x43, wired_pid: 0x1150, name: "Bloody R72 Pro+60E" },
    Model { model_id: 0x44, wired_pid: 0x3165, name: "Bloody R72 Ultra3" },
    Model { model_id: 0x45, wired_pid: 0x3172, name: "Bloody R72 Ultra Duo" },
];

fn is_receiver_pid(pid: u16) -> bool {
    RECEIVER_PIDS.contains(&pid)
}

fn find_model_by_id(model_id: u8) -> Option<&'static Model> {
    if model_id == 0 {
        return None;
    }
    MODELS.iter().find(|m| m.model_id == model_id)
}

fn find_model_by_wired_pid(pid: u16) -> Option<&'static Model> {
    MODELS.iter().find(|m| m.wired_pid == pid)
}

fn is_wired_pid(pid: u16) -> bool {
    find_model_by_wired_pid(pid).is_some()
}

fn firmware_version_feature() -> Vec<u8> {
    vec![0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7F]
}

fn notify_ready_feature() -> Vec<u8> {
    vec![0x00, 0x80, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80]
}

/// Parses an input report returned on FF02:0001 after the leading 0x00 report ID is stripped.
fn parse_firmware_reply(r: &[u8], out: &mut FirmwareInfo) -> bool {
    if r.len() < 6 || r[0] != 0x80 {
        return false;
    }
    out.model_id = r[4];
    out.rf_connected = r[5] != 0;
    true
}

/// Applies one numbered 0x06 notification report from FF01:0001 to `state`.
fn apply_notify_report(r: &[u8], state: &mut NotifyState) {
    if r.len() < 3 || r[0] != NOTIFY_REPORT_ID {
        return;
    }
    if r[1] == 0x56 && r.len() >= 4 {
        state.saw_battery = true;
        if r[2] <= 100 {
            state.percent = r[2] as i32;
            state.charging = r[3] != 0;
        }
    } else if r[1] == 0x58 {
        state.dock_charging = r[2] != 0;
    } else if r[1] == 0x55 && r[2] == 0xBB && state.saw_battery {
        state.done = true;
    }
}

fn is_cmd_coll(c: &HidColl) -> bool {
    // Windows HIDP_CAPS counts a leading 0x00 report ID byte (65); Linux hidraw omits it (64).
    c.page() == CMD_PAGE && c.usage() == CMD_USAGE &&
        c.feat_len() == CMD_FEAT_LEN &&
        (c.in_len() == CMD_IN_LEN || c.in_len() == CMD_IN_LEN - 1)
}

fn is_notify_coll(c: &HidColl) -> bool {
    c.page() == NOTIFY_PAGE && c.usage() == NOTIFY_USAGE && c.in_len() == NOTIFY_IN_LEN
}

fn query_firmware(d: &mut dyn HidIo, out: &mut FirmwareInfo, deadline: u64) -> bool {
    d.flush();
    if !d.set_feature(&firmware_version_feature()) {
        return false;
    }
    let fw_end = (now_ms() + 250).min(deadline);
    loop {
        let left = (fw_end as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            return false;
        }
        let mut r = Vec::new();
        if d.read(&mut r, left as u32) < 0 {
            return false;
        }
        if parse_firmware_reply(&r, out) {
            return true;
        }
    }
}

fn read_notify_burst(d: &mut dyn HidIo, notify: &mut dyn HidIo, state: &mut NotifyState, deadline: u64) {
    notify.flush();
    if !d.set_feature(&notify_ready_feature()) {
        return;
    }
    while !state.done {
        let left = (deadline as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            break;
        }
        let mut r = Vec::new();
        if notify.read(&mut r, left as u32) < 0 {
            break;
        }
        apply_notify_report(&r, state);
    }
}

fn poll_product(ctx: &mut PollContext, pid: u16, receiver: bool) {
    let cmd_colls = ctx.find(VID, pid, is_cmd_coll);
    let notify_colls = ctx.find(VID, pid, is_notify_coll);
    if cmd_colls.is_empty() || notify_colls.is_empty() {
        return;
    }

    let Some(mut cmd_dev) = ctx.open(&cmd_colls[0]) else { return };
    let mut notify_dev = match ctx.open_read_only(&notify_colls[0]) {
        Some(d) => d,
        None => match ctx.open(&notify_colls[0]) {
            Some(d) => d,
            None => return,
        },
    };

    let deadline = now_ms() + 600;
    let mut fw = FirmwareInfo { model_id: 0, rf_connected: false };
    if receiver {
        if !query_firmware(cmd_dev.as_mut(), &mut fw, deadline) {
            return; // silent / not our protocol
        }
        if !fw.rf_connected {
            ctx.claim(VID, pid); // receiver alive, mouse asleep or turned off
            return;
        }
    }

    let model = if receiver { find_model_by_id(fw.model_id) } else { find_model_by_wired_pid(pid) };
    let key = format!("bloody:{}", hex4(model.map(|m| m.wired_pid).unwrap_or(pid)));
    let name = model.map(|m| m.name).unwrap_or("Bloody Wireless Mouse");

    let existing = ctx.out.iter().position(|o| o.key == key);
    if existing.is_some() && receiver {
        ctx.claim(VID, pid); // USB cable already reported this mouse
        return;
    }

    let mut state = NotifyState::default();
    read_notify_burst(cmd_dev.as_mut(), notify_dev.as_mut(), &mut state, deadline);
    if state.percent < 0 {
        if receiver {
            ctx.claim(VID, pid);
        }
        return;
    }

    let mut s = DeviceStatus::default();
    s.key = key;
    s.name = name.into();
    s.kind = DeviceKind::Mouse;
    s.via = if receiver { "2.4 GHz receiver" } else { "USB cable" }.into();
    s.percent = state.percent;
    s.charging = state.charging || state.dock_charging;
    s.grace_sec = 1800;

    match existing {
        None => {
            ctx.add(s, VID, pid);
        }
        Some(i) => {
            if !receiver {
                ctx.out[i] = s; // the cable reading replaces the receiver one in place
            }
            ctx.claim(VID, pid);
        }
    }
}

pub fn poll_bloody(ctx: &mut PollContext) {
    let mut wired_pids = Vec::new();
    let mut receiver_pids = Vec::new();
    for (_vid, pid) in ctx.products(VID) {
        if is_wired_pid(pid) {
            wired_pids.push(pid);
        } else if is_receiver_pid(pid) {
            receiver_pids.push(pid);
        }
    }
    // Poll wired USB mice first so cable charging state wins over a simultaneously connected dongle.
    for pid in wired_pids {
        poll_product(ctx, pid, false);
    }
    for pid in receiver_pids {
        poll_product(ctx, pid, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn cmd_coll(pid: u16) -> HidColl {
        HidColl {
            vid: VID, pid, iface: 1, path: format!("bloody-cmd-{pid:04X}"),
            caps: HidCaps { usage_page: CMD_PAGE, usage: CMD_USAGE,
                feature_report_byte_length: CMD_FEAT_LEN,
                input_report_byte_length: CMD_IN_LEN, output_report_byte_length: CMD_IN_LEN,
                ..Default::default() },
            ..Default::default()
        }
    }

    fn notify_coll(pid: u16) -> HidColl {
        HidColl {
            vid: VID, pid, iface: 2, path: format!("bloody-notify-{pid:04X}"),
            caps: HidCaps { usage_page: NOTIFY_PAGE, usage: NOTIFY_USAGE,
                input_report_byte_length: NOTIFY_IN_LEN, ..Default::default() },
            ..Default::default()
        }
    }

    /// Firmware reply on FF02:0001 after the leading 0x00 report ID is stripped.
    fn fw_reply(model_id: u8, rf_connected: bool) -> Vec<u8> {
        vec![0x80, 0x01, 0x00, 0x00, model_id, rf_connected as u8]
    }

    fn battery_notify(percent: u8, charging: u8) -> Vec<u8> {
        vec![NOTIFY_REPORT_ID, 0x56, percent, charging]
    }

    fn dock_notify(active: bool) -> Vec<u8> {
        vec![NOTIFY_REPORT_ID, 0x58, active as u8]
    }

    fn sentinel() -> Vec<u8> {
        vec![NOTIFY_REPORT_ID, 0x55, 0xBB]
    }

    #[test]
    fn protocol_tables() {
        assert_eq!(firmware_version_feature(), vec![0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7F]);
        assert_eq!(notify_ready_feature(), vec![0x00, 0x80, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80]);
        // Feature request payload: byte sum mod 256 equals 0xFF.
        assert_eq!(firmware_version_feature().iter().map(|&b| b as u16).sum::<u16>() % 256, 0xFF);
        assert_eq!(notify_ready_feature().iter().map(|&b| b as u16).sum::<u16>() % 256, 0xFF);
        assert!(is_receiver_pid(0x3031));
        assert!(!is_receiver_pid(0x3065), "a wired pid is not a receiver");
        assert!(is_wired_pid(0x3065));
        assert_eq!(find_model_by_id(0x01).unwrap().name, "Bloody R72 Ultra");
        assert!(find_model_by_id(0).is_none(), "model id 0 means no model");
        assert!(find_model_by_id(0x7F).is_none(), "unknown model id");
        assert_eq!(find_model_by_wired_pid(0x3065).unwrap().model_id, 0x01);
        assert!(find_model_by_wired_pid(0x9999).is_none());
    }

    #[test]
    fn firmware_and_notify_parsing() {
        let mut fw = FirmwareInfo { model_id: 0, rf_connected: false };
        assert!(parse_firmware_reply(&fw_reply(0x01, true), &mut fw));
        assert_eq!(fw.model_id, 0x01);
        assert!(fw.rf_connected);
        assert!(!parse_firmware_reply(&[0x81, 0, 0, 0, 0, 0], &mut fw), "wrong command");
        assert!(!parse_firmware_reply(&[0x80, 0, 0, 0], &mut fw), "short buffer");

        let mut state = NotifyState::default();
        assert_eq!(state.percent, -1);
        apply_notify_report(&sentinel(), &mut state); // sentinel before any battery report
        assert!(!state.done, "sentinel only ends the burst after a battery report");
        apply_notify_report(&battery_notify(0xFF, 0), &mut state); // 0xFF = unknown/asleep
        assert!(state.saw_battery);
        assert_eq!(state.percent, -1, "0xFF leaves the level unknown");
        apply_notify_report(&dock_notify(true), &mut state);
        assert!(state.dock_charging);
        apply_notify_report(&sentinel(), &mut state);
        assert!(state.done);
        // A short or wrong-report-id report is ignored.
        apply_notify_report(&[0x07, 0x56, 50, 0], &mut NotifyState::default());
        apply_notify_report(&[NOTIFY_REPORT_ID, 0x56], &mut NotifyState::default());
    }

    #[test]
    fn receiver_happy_path() {
        // Both collections must be present for the driver to run.
        let mut io = MockFactory::new().with_reads(vec![
            fw_reply(0x01, true),
            battery_notify(88, 1),
            dock_notify(false),
            sentinel(),
        ]);
        let mut ctx = test_ctx(cmd_coll(0x3031), &mut io);
        ctx.colls.push(notify_coll(0x3031));
        poll_bloody(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "bloody:3065", "model id 0x01 maps to the R72 Ultra wired pid");
        assert_eq!(s.name, "Bloody R72 Ultra");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 88);
        assert!(s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, 0x3031));
        let w = io.writes();
        assert_eq!(w[0], firmware_version_feature());
        assert_eq!(w[1], notify_ready_feature());
    }

    #[test]
    fn silent_receiver_reports_and_claims_nothing() {
        // C++ case 3: a silent receiver (no 0x80 reply) is not our protocol: nothing
        // reported and nothing claimed, so another driver can still try it.
        let mut io = MockFactory::new(); // no firmware reply: not our protocol
        let mut ctx = test_ctx(cmd_coll(0x3031), &mut io);
        ctx.colls.push(notify_coll(0x3031));
        poll_bloody(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, 0x3031));
    }

    #[test]
    fn receiver_without_rf_link_claims_asleep() {
        let mut io = MockFactory::new().with_reads(vec![fw_reply(0x01, false)]);
        let mut ctx = test_ctx(cmd_coll(0x3031), &mut io);
        ctx.colls.push(notify_coll(0x3031));
        poll_bloody(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VID, 0x3031), "receiver alive, mouse asleep or turned off");
    }

    #[test]
    fn wired_cable_wins_over_receiver() {
        // Wired pid 0x3065 polled first (no firmware query), then the receiver on the same mouse:
        // its firmware model id 0x01 maps back to the same wired pid, so the receiver is claimed
        // against the cable entry instead of adding a second one.
        let mut io = MockFactory::new().with_reads(vec![
            battery_notify(64, 0),
            sentinel(),
            fw_reply(0x01, true),
        ]);
        let mut ctx = test_ctx(cmd_coll(0x3065), &mut io);
        ctx.colls.push(notify_coll(0x3065));
        ctx.colls.push(cmd_coll(0x3031));
        ctx.colls.push(notify_coll(0x3031));
        poll_bloody(&mut ctx);
        // One entry: the cable reading, and the receiver is claimed against it.
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "bloody:3065");
        assert_eq!(ctx.out[0].via, "USB cable");
        assert_eq!(ctx.out[0].percent, 64);
        assert!(ctx.is_claimed(VID, 0x3065));
        assert!(ctx.is_claimed(VID, 0x3031));
    }

    #[test]
    fn dock_charging_counts() {
        let mut io = MockFactory::new().with_reads(vec![
            fw_reply(0x44, true), // model 0x44 -> wired pid 0x3165
            battery_notify(30, 0),
            dock_notify(true),
            sentinel(),
        ]);
        let mut ctx = test_ctx(cmd_coll(0x3064), &mut io);
        ctx.colls.push(notify_coll(0x3064));
        poll_bloody(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "bloody:3165");
        assert!(ctx.out[0].charging, "charging on the dock");
    }
}