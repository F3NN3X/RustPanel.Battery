//! Alienware AW920H Tri-Mode Wireless Gaming Headset on its 2.4 GHz dongle (413C:A515).
//! Protocol from Alienware Command Center: the packet log its AlienFX SubAgent writes and the
//! GetRFBatteryStatus / IsChecksumOk methods of its AW920H plugin (HeadsetDevice.cs in
//! AW920H_VID_413C_PID_A515.dll; it sends the same query once a minute). Checked on an AW920H:
//!  * Collection: interface 5, usage page FF13:0001; output report 06 / input report 07, 62 bytes each.
//!  * Request: HidD_SetOutputReport [06][C0][0A][00 ...].
//!  * Reply, read with HidD_GetInputReport 07 every ~15 ms: [07][C0][0A][09][00][linked][percent]
//!    [charging][critical][..][..][critical percent][charge mode][checksum]:
//!    [13] = XOR of bytes 3..12, and Command Center also rejects a reply whose [6] is 0.
//!    [7] = 1 while charging ([12] = 0 normal, 1 / 2 quick charge). [8] = 1 when the battery is
//!    critical; the level is then taken from [11] instead of [6].
//!    [07][00][80] means "no answer yet"; the dongle answers after 2-3 reads (30-100 ms) while the
//!    headset is on, and keeps answering 00 80 while it is off.
//!    Example: 07 C0 0A 09 00 01 5F 00 00 1C 10 5F 02 06 = 95%, not charging.
//!  * About 1 query in 100 is dropped and never answered (measured: none of those answered within 3 s),
//!    so the query is resent; Command Center likewise retries. A headset that still does not answer is
//!    left out of the results so the tray keeps its last level for grace_sec instead of flickering.
//! In Bluetooth mode (413C:A514) Windows keeps the level itself, so the Bluetooth driver covers it.
//! Port of src/drivers/alienware.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidIo, PollContext};
use crate::win::{now_ms, sleep_ms};

const VENDOR: u16 = 0x413C;
const AW920H_DONGLE: u16 = 0xA515;
const REQUEST_ID: u8 = 0x06;
const REPLY_ID: u8 = 0x07;
const BATTERY_CMD0: u8 = 0xC0;
const BATTERY_CMD1: u8 = 0x0A;
const ATTEMPTS: i32 = 3;
const ATTEMPT_MS: u64 = 180; // a normal reply takes 30-100 ms
const TOTAL_TIMEOUT_MS: u64 = 600;

fn is_vendor_collection(c: &crate::hid::HidColl) -> bool {
    c.iface == 5 && c.page() == 0xFF13 && c.usage() == 0x0001 && c.in_len() == 62 && c.out_len() == 62
}

/// A decoded battery reply; percent -1 means no valid reply (headset off or out of range).
#[derive(Default)]
struct Battery {
    percent: i32, // -1 when invalid
    charging: bool,
}

/// Decodes a battery reply the way Command Center does; false when `r` is not a valid one.
fn decode_battery(r: &[u8], b: &mut Battery) -> bool {
    if r.len() < 14 || r[0] != REPLY_ID || r[1] != BATTERY_CMD0 || r[2] != BATTERY_CMD1 || r[3] != 0x09 {
        return false;
    }
    let mut x = 0u8;
    for i in 3..=12 {
        x ^= r[i];
    }
    if x != r[13] {
        return false;
    }
    // In critical mode ([8] == 1) the level comes from [11], so a zero [6] is fine there;
    // in normal mode [6] is the level and zero means "no answer yet".
    if r[8] != 1 && r[6] == 0 {
        return false;
    }
    let pct = if r[8] == 1 { r[11] } else { r[6] } as i32;
    if pct > 100 {
        return false;
    }
    b.percent = pct;
    b.charging = r[7] == 1;
    true
}

/// Sends the output report the way Command Center does (HidD_SetOutputReport). The reply is
/// normally fetched over the control pipe below, but take it if it also arrives as an interrupt report.
fn query_battery(d: &mut dyn HidIo) -> Battery {
    let mut req = vec![0u8; 62];
    req[0] = REQUEST_ID;
    req[1] = BATTERY_CMD0;
    req[2] = BATTERY_CMD1;
    let deadline = now_ms() + TOTAL_TIMEOUT_MS;
    for _attempt in 0..ATTEMPTS {
        if now_ms() >= deadline {
            break;
        }
        let mut r = Vec::new();
        let mut b = Battery::default();
        if d.set_output_and_read(&req, &mut r, 20) > 0 && decode_battery(&r, &mut b) {
            return b;
        }
        let attempt_end = deadline.min(now_ms() + ATTEMPT_MS);
        loop {
            sleep_ms(15);
            let mut r = Vec::new();
            if d.get_input_report(REPLY_ID, &mut r) && decode_battery(&r, &mut b) {
                return b;
            }
            if now_ms() >= attempt_end {
                break;
            }
        }
    }
    Battery { percent: -1, charging: false }
}

pub fn poll_alienware(ctx: &mut PollContext) {
    if ctx.is_claimed(VENDOR, AW920H_DONGLE) {
        return;
    }
    for c in ctx.find(VENDOR, AW920H_DONGLE, is_vendor_collection) {
        let Some(mut d) = ctx.open(&c) else { continue };
        let b = query_battery(d.as_mut());
        if b.percent < 0 {
            // Headset off, out of range, or every query dropped: leave it out (the tray keeps the last
            // level for grace_sec, then removes it) and keep the generic fallbacks off this dongle.
            ctx.claim(VENDOR, AW920H_DONGLE);
            break;
        }
        let mut s = DeviceStatus::default();
        s.key = format!("alienware:{}", hex4(AW920H_DONGLE));
        s.name = "Alienware AW920H".into();
        s.kind = DeviceKind::Headset;
        s.via = "2.4 GHz dongle".into();
        s.percent = b.percent;
        s.charging = b.charging;
        s.grace_sec = 180;
        ctx.add(s, VENDOR, AW920H_DONGLE);
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn coll() -> HidColl {
        HidColl {
            vid: VENDOR, pid: AW920H_DONGLE, iface: 5, path: "aw920h".into(),
            caps: HidCaps { usage_page: 0xFF13, usage: 0x0001,
                input_report_byte_length: 62, output_report_byte_length: 62, ..Default::default() },
            ..Default::default()
        }
    }

    /// The example reply from the C++ header: 07 C0 0A 09 00 01 5F 00 00 1C 10 5F 02 06 = 95%.
    fn example_reply(percent: u8, charging: u8) -> Vec<u8> {
        let mut r = vec![0u8; 14];
        r[0] = REPLY_ID; r[1] = BATTERY_CMD0; r[2] = BATTERY_CMD1; r[3] = 0x09;
        r[5] = 1; // linked
        r[6] = percent;
        r[7] = charging;
        let mut x = 0u8;
        for i in 3..=12 { x ^= r[i]; }
        r[13] = x;
        r
    }

    #[test]
    fn happy_path_via_output_report() {
        // The driver writes [06 C0 0A ...]; the script queues the reply for that (id, cmd) pair,
        // which set_output_and_read pops directly.
        let mut script = std::collections::HashMap::new();
        script.insert((0x06, 0xC0), vec![example_reply(0x5F, 0)]);
        let mut io = MockFactory::new().with_script(script);
        let mut ctx = test_ctx(coll(), &mut io);
        poll_alienware(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "alienware:A515");
        assert_eq!(s.name, "Alienware AW920H");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.percent, 95);
        assert!(!s.charging);
        assert_eq!(s.grace_sec, 180);
        assert!(ctx.is_claimed(VENDOR, AW920H_DONGLE));
    }

    #[test]
    fn critical_battery_uses_byte_11() {
        // Critical mode: the level comes from [11], so a zero [6] (normal percent) is allowed.
        let mut r = example_reply(0, 0);
        r[6] = 0;
        r[8] = 1; // critical
        r[11] = 42;
        let mut x = 0u8;
        for i in 3..=12 { x ^= r[i]; }
        r[13] = x; // recompute the XOR checksum over the changed bytes
        let mut b = Battery::default();
        assert!(decode_battery(&r, &mut b));
        assert_eq!(b.percent, 42);
    }

    #[test]
    fn bad_checksum_or_zero_level_rejected() {
        let mut r = example_reply(0x5F, 0);
        assert!(decode_battery(&r, &mut Battery::default()));
        r[13] ^= 0xFF; // break the XOR checksum
        assert!(!decode_battery(&r, &mut Battery::default()));
        let mut r = example_reply(0x5F, 0);
        r[6] = 0; // Command Center rejects a reply whose [6] is 0
        let mut x = 0u8;
        for i in 3..=12 { x ^= r[i]; }
        r[13] = x;
        assert!(!decode_battery(&r, &mut Battery::default()));
        assert!(!decode_battery(&[REPLY_ID, BATTERY_CMD0, BATTERY_CMD1, 0x09, 0, 1, 0x50], &mut Battery::default()),
                "short buffer");
    }

    #[test]
    fn silent_headset_claims_without_status() {
        let mut io = MockFactory::new(); // get_input_report and set_output_and_read both fail
        let mut ctx = test_ctx(coll(), &mut io);
        poll_alienware(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VENDOR, AW920H_DONGLE), "claimed so the generic fallbacks stay off");
    }
}