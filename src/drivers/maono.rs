//! MAONO PD200W battery reporting over its 2.4 GHz receiver.
//!
//! Hardware-tested by the device owner: VID:PID 352F:040E, interface 3, usage page/usage
//! 000C:0001, input/output reports 64 bytes, no feature reports. Battery register 0x0042
//! tracks the vendor software's battery level as the battery discharges. If the mic stops
//! answering, the receiver must stay claimed so the generic HID fallback cannot report a
//! spurious 0%.
//!   PD200W transport reference (documented for a different PID, 352F:0411):
//!   https://github.com/iamsh4/maomao/blob/main/protocol-pd200w.md
//!   Battery register reference from the related PD100W:
//!   https://github.com/shahriyardx/maono/blob/main/src/mic.rs
//! Only sends GET (0x04), never SET (0x03); charging status is not implemented:
//!   request  C4 09 00 00 04 42 00 <checksum LE16>, zero padded to 64 bytes — C4 is the HID
//!            report ID, so no extra leading zero is added; checksum = (0x10000 - sum) & 0xFFFF
//!            over the first 7 bytes, little endian.
//!   reply    C4 <len> 00 00 04 <register,value>... <checksum LE16>: one or more
//!            little-endian (register, value) pairs; the battery pair is register 0x0042.
//! A single absolute 1000 ms deadline is shared by sending and receiving (write timeout
//! min(remaining, 250), up to 128 reports, unrelated reports do not restart the deadline).
//! Port of src/drivers/maono.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidColl, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x352F;
const PID: u16 = 0x040E;
const REPORT_ID: u8 = 0xC4;
const GET: u8 = 0x04;
// Inherited from PD100W; battery readings tested on PD200W 352F:040E.
const BATTERY_REGISTER: u16 = 0x0042;
const REPORT_LEN: usize = 64;
const TIMEOUT_MS: u64 = 1000;

fn is_battery_collection(c: &HidColl) -> bool {
    c.iface == 3
        && c.page() == 0x000C
        && c.usage() == 0x0001
        && c.in_len() == REPORT_LEN as u16
        && c.out_len() == REPORT_LEN as u16
        && c.feat_len() == 0
}

fn le16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn checksum(data: &[u8], count: usize) -> u16 {
    let sum: u32 = data[..count].iter().map(|&b| b as u32).sum();
    ((0x10000 - (sum & 0xFFFF)) & 0xFFFF) as u16
}

/// GET frame: C4 09 00 00 04 42 00 <checksum LE16>, zero padded (a register GET; this does not
/// send a settings-changing SET command).
fn battery_request() -> Vec<u8> {
    let mut request = vec![0u8; REPORT_LEN];
    request[0] = REPORT_ID;
    request[1] = 9;
    request[4] = GET;
    request[5] = (BATTERY_REGISTER & 0xFF) as u8;
    request[6] = (BATTERY_REGISTER >> 8) as u8;
    let csum = checksum(&request, 7);
    request[7] = (csum & 0xFF) as u8;
    request[8] = (csum >> 8) as u8;
    request
}

/// Reply body: one or more little-endian (register, value) pairs (interpretation based on the
/// related PD100W implementation, tested on PD200W). True only when register 0x0042 carries a
/// plausible value (<= 100).
fn parse_battery(reply: &[u8], percent: &mut i32) -> bool {
    if reply.len() < 11 || reply[0] != REPORT_ID {
        return false;
    }
    let length = reply[1] as usize;
    if length < 11 || length > reply.len() {
        return false;
    }
    if reply[2] != 0 || reply[3] != 0 || reply[4] != GET {
        return false;
    }
    let body_end = length - 2;
    if (body_end - 5) % 4 != 0 {
        return false;
    }
    if le16(reply, body_end) != checksum(reply, body_end) {
        return false;
    }
    let mut offset = 5;
    while offset < body_end {
        if le16(reply, offset) == BATTERY_REGISTER {
            let value = le16(reply, offset + 2);
            if value > 100 {
                return false;
            }
            *percent = value as i32;
            return true;
        }
        offset += 4;
    }
    false
}

/// One exchange under a single absolute deadline: flush, write with timeout min(remaining, 250),
/// then read up to 128 reports, ignoring unrelated reports without restarting the deadline.
fn read_battery(d: &mut dyn HidIo, percent: &mut i32) -> bool {
    let deadline = now_ms() + TIMEOUT_MS;
    let request = battery_request();
    d.flush();
    let now = now_ms();
    if now >= deadline {
        return false;
    }
    let write_timeout = (deadline - now).min(250) as u32;
    if !d.write(&request, write_timeout) {
        return false;
    }
    let mut reply = Vec::new();
    for _ in 0..128 {
        let now = now_ms();
        if now >= deadline {
            break;
        }
        let remaining = (deadline - now) as u32;
        if d.read(&mut reply, remaining) < 0 {
            break;
        }
        if now_ms() >= deadline {
            break;
        }
        if parse_battery(&reply, percent) {
            return true;
        }
    }
    false
}

pub fn poll_maono(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    let collections = ctx.find(VID, PID, is_battery_collection);
    if collections.is_empty() {
        return;
    }
    // The USB receiver remains enumerated when the microphone is off. Reserve this exact device
    // even if opening it or reading its battery fails: otherwise the generic HID fallback may
    // report the receiver's battery field as a connected 0%.
    ctx.claim(VID, PID);
    for c in &collections {
        let Some(mut d) = ctx.open(c) else { continue };
        let mut percent = -1;
        if !read_battery(d.as_mut(), &mut percent) {
            continue;
        }
        let status = DeviceStatus {
            key: ctx.stable_key("maono:pd200w".into()),
            name: "MAONO PD200W".into(),
            kind: DeviceKind::Microphone,
            via: "2.4 GHz receiver".into(),
            percent,
            ..Default::default()
        };
        // Charging and link-state registers are not established.
        // Do not infer either state from the battery percentage.
        ctx.add(status, VID, PID);
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, HidCaps};

    fn collection() -> HidColl {
        HidColl {
            vid: VID,
            pid: PID,
            iface: 3,
            path: "maono-pd200w".into(),
            caps: HidCaps {
                usage_page: 0x000C,
                usage: 0x0001,
                input_report_byte_length: REPORT_LEN as u16,
                output_report_byte_length: REPORT_LEN as u16,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Minimal reply: one (0x0042, percent) pair, len 11, correct checksum.
    fn reply(percent: u8) -> Vec<u8> {
        let mut r = vec![REPORT_ID, 11, 0, 0, GET, 0x42, 0x00, percent, 0x00];
        let csum = checksum(&r, 9);
        r.push((csum & 0xFF) as u8);
        r.push((csum >> 8) as u8);
        r
    }

    #[test]
    fn request_frame_is_correct() {
        let req = battery_request();
        assert_eq!(req.len(), REPORT_LEN);
        // C4 09 00 00 04 42 00 + checksum (0x10000 - 0x113) & 0xFFFF = 0xFEED, LE
        assert_eq!(&req[..9], &[0xC4, 0x09, 0x00, 0x00, 0x04, 0x42, 0x00, 0xED, 0xFE]);
        assert!(req[9..].iter().all(|&b| b == 0));
    }

    #[test]
    fn parse_battery_validates_frame() {
        let mut percent = -1;
        assert!(parse_battery(&reply(80), &mut percent));
        assert_eq!(percent, 80);
        // broken checksum
        let mut bad = reply(80);
        bad[9] = bad[9].wrapping_add(1);
        assert!(!parse_battery(&bad, &mut percent));
        // length not in [11, size]
        let mut bad = reply(80);
        bad[1] = 9;
        assert!(!parse_battery(&bad, &mut percent));
        // value above 100 fails the whole frame
        let mut bad = reply(0);
        bad[7] = 101; // value = 101
        let csum = checksum(&bad, 9);
        bad[9] = (csum & 0xFF) as u8;
        bad[10] = (csum >> 8) as u8;
        assert!(!parse_battery(&bad, &mut percent));
        // wrong report id
        let mut bad = reply(80);
        bad[0] = 0xC5;
        assert!(!parse_battery(&bad, &mut percent));
    }

    #[test]
    fn maono_driver_test() {
        let mut io = MockFactory::new()
            .with_reads(vec![reply(80)])
            .with_expected_writes(vec![battery_request()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        poll_maono(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "maono:pd200w");
        assert_eq!(s.name, "MAONO PD200W");
        assert_eq!(s.kind, DeviceKind::Microphone);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 80);
        // charging is not implemented: not inferred from the percentage
        assert!(!s.charging);
        assert!(ctx.is_claimed(VID, PID));
    }

    #[test]
    fn maono_silent_receiver_stays_claimed() {
        // the mic is off: the receiver is still claimed so the fallback cannot report 0%
        let mut io = MockFactory::new().with_expected_writes(vec![battery_request()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        poll_maono(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VID, PID));
        assert_eq!(io.writes().len(), 1);
    }
}