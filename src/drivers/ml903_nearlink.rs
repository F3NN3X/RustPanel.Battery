//! Thunderobot ML903 NearLink (369B:0024), hardware-tested.
//!
//! Read-only battery query on FFA0:0002:
//!   Output: A0 02 followed by 62 zero bytes (64 bytes total).
//!   Input:  A1 02 ... 02 25 <percentage> ...
//!
//! Verified on a real ML903 connected through NearLink (StarFlash): three consecutive queries
//! returned 73%. The response byte at offset 22 is the battery percentage. Other undocumented
//! response fields are intentionally ignored. Protocol identified by capturing the official
//! Thunderobot software's read-only HID communication with a real ML903 NearLink receiver.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};

const K_VID: u16 = 0x369B;
const K_PIDS: [u16; 3] = [0x0024, 0x0114, 0x0134];
const K_REPORT_LEN: usize = 64;
const K_TIMEOUT_MS: u32 = 1000;

fn is_nearlink_collection(c: &HidColl) -> bool {
    c.page() == 0xFFA0
        && c.usage() == 0x0002
        && c.in_len() as usize == K_REPORT_LEN
        && c.out_len() as usize == K_REPORT_LEN
}

/// One battery query: A0 02 + 62 zero bytes, then the A1 02 reply must be the full 64 bytes with
/// the battery-field marker at [20]/[21] and a plausible level at [22].
fn query_ml903_battery(d: &mut dyn HidIo) -> Option<i32> {
    // A0 02 + 62 zero bytes: the only command verified on ML903 hardware.
    let mut request = vec![0u8; K_REPORT_LEN];
    request[0] = 0xA0;
    request[1] = 0x02;

    let mut reply = Vec::new();
    let n = d.set_output_and_read(&request, &mut reply, K_TIMEOUT_MS);
    if n != K_REPORT_LEN as i32 || reply.len() != K_REPORT_LEN {
        return None;
    }

    // Validate the response header and the battery field marker.
    if reply[0] != 0xA1 || reply[1] != 0x02 || reply[20] != 0x02 || reply[21] != 0x25 || reply[22] > 100 {
        return None;
    }
    Some(reply[22] as i32)
}

pub fn poll_ml903_nearlink(ctx: &mut PollContext) {
    for &pid in &K_PIDS {
        if ctx.is_claimed(K_VID, pid) {
            continue;
        }
        for c in ctx.find(K_VID, pid, is_nearlink_collection) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let mut s = DeviceStatus {
                // keeps saved settings for the verified pid
                key: if pid == 0x0024 {
                    "thunderobot:ml903:nearlink".into()
                } else {
                    format!("thunderobot:ml903:nearlink:{}", hex4(pid))
                },
                name: "Thunderobot ML903".into(),
                kind: DeviceKind::Mouse,
                via: "NearLink receiver".into(),
                asleep: true,
                grace_sec: 1800,
                ..Default::default()
            };
            if let Some(percent) = query_ml903_battery(d.as_mut()) {
                s.percent = percent;
                s.asleep = false;
            }
            // Keep the device registered even if it is temporarily asleep or does not answer.
            // Rpbattery can retain its previous reading.
            ctx.add(s, K_VID, pid);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::MockFactory;
    use crate::hid::HidColl;

    fn coll(pid: u16) -> HidColl {
        HidColl {
            path: format!("\\\\?\\hid#vid_369b&pid_{pid:04X}&col01#7&5b0f5e2&0&0000#{{...}}"),
            vid: K_VID,
            pid,
            iface: 1,
            caps: crate::hid::HidCaps {
                usage_page: 0xFFA0,
                usage: 0x0002,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn request() -> Vec<u8> {
        let mut req = vec![0u8; 64];
        req[0] = 0xA0;
        req[1] = 0x02;
        req
    }

    /// An A1 02 reply with the marker bytes and the given level.
    fn reply(level: u8) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0xA1;
        r[1] = 0x02;
        r[20] = 0x02;
        r[21] = 0x25;
        r[22] = level;
        r
    }

    #[test]
    fn poll_reports_level_and_clears_asleep() {
        let mut io = MockFactory::new()
            .with_expected_writes(vec![request()])
            .with_reads(vec![reply(73)]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x0024), &mut io);
        poll_ml903_nearlink(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "thunderobot:ml903:nearlink");
        assert_eq!(ctx.out[0].percent, 73);
        assert!(!ctx.out[0].asleep);
        assert_eq!(ctx.out[0].via, "NearLink receiver");
    }

    #[test]
    fn no_reply_still_registers_asleep() {
        let mut io = MockFactory::new().with_expected_writes(vec![request()]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x0114), &mut io);
        poll_ml903_nearlink(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "thunderobot:ml903:nearlink:0114");
        assert!(ctx.out[0].asleep);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn bad_marker_or_level_is_ignored() {
        // Header wrong.
        let mut bad = reply(50);
        bad[0] = 0xA2;
        let mut io = MockFactory::new()
            .with_expected_writes(vec![request()])
            .with_reads(vec![bad]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x0134), &mut io);
        poll_ml903_nearlink(&mut ctx);
        assert!(ctx.out[0].asleep);

        // Level above 100.
        let mut bad = reply(0);
        bad[22] = 101;
        let mut io = MockFactory::new()
            .with_expected_writes(vec![request()])
            .with_reads(vec![bad]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x0134), &mut io);
        poll_ml903_nearlink(&mut ctx);
        assert!(ctx.out[0].asleep);
    }
}
