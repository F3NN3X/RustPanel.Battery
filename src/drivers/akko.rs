//! Akko V9 Dash Pro (38EE:000C) and Akko Dash V9 Ultra (38EE:000F, "Akko 8K Receiver") over 2.4 GHz.
//! Uses the same 64-byte vendor channel on usage page FF1C, usage 0092 as Evision / CHERRY / ATK devices
//! (protocol documented in cherry.rs, originally from B1Chat/BatteryWatch, MIT; verified with both
//! receivers):
//!   frame:  [0] report ID 4, [1..2] checksum (LE) = sum(bytes[3..end]) & 0xFFFF, [3] type, [4..] payload
//!   query:  type 0x1A, payload 03 00 00 55 (read-only status request)
//!   reply:  [0] 4, [3] 0x1A, [8] battery percent (0..100), [9] non-zero while charging
//! Port of src/drivers/akko.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x38EE;
const PAGE: u16 = 0xFF1C;
const USAGE: u16 = 0x0092;
const LEN: usize = 64;
const REPORT_ID: u8 = 0x04;
const STATUS_TYPE: u8 = 0x1A;

const MODELS: [(u16, &str, &str); 2] = [
    (0x000C, "Akko V9 Dash Pro", "akko:38ee:000c"),
    (0x000F, "Akko Dash V9 Ultra", "akko:38ee:000f"),
];

/// The one and only frame this driver ever sends (read-only status request).
fn build_query() -> Vec<u8> {
    let mut f = vec![0u8; LEN];
    f[0] = REPORT_ID;
    f[3] = STATUS_TYPE;
    f[4] = 0x03;
    f[7] = 0x55;
    let sum: u16 = f[3..].iter().map(|&b| b as u16).sum();
    f[1] = (sum & 0xFF) as u8;
    f[2] = ((sum >> 8) & 0xFF) as u8;
    f
}

fn is_status_reply(r: &[u8]) -> bool {
    r.len() >= 10 && r[0] == REPORT_ID && r[3] == STATUS_TYPE && r[8] <= 100
}

// Sends the status query and waits for the 4/0x1A reply; two attempts.
fn query(d: &mut dyn HidIo, reply: &mut Vec<u8>) -> bool {
    d.flush();
    let q = build_query();
    for _attempt in 0..2 {
        if !d.write(&q, 300) { return false; }
        let end = now_ms() + 400;
        loop {
            let left = (end as i64 - now_ms() as i64) as i32;
            if left <= 0 { break; }
            let mut r = Vec::new();
            if d.read(&mut r, left as u32) < 0 { break; }
            if is_status_reply(&r) {
                *reply = r;
                return true;
            }
        }
    }
    false
}

pub fn poll_akko(ctx: &mut PollContext) {
    for &(pid, name, key) in &MODELS {
        if ctx.is_claimed(VID, pid) { continue; }
        for c in ctx.find(VID, pid, |c| {
            c.page() == PAGE && c.usage() == USAGE && c.in_len() as usize == LEN && c.out_len() as usize == LEN
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let mut reply = Vec::new();
            if !query(d.as_mut(), &mut reply) { continue; }
            let mut s = DeviceStatus::default();
            s.key = key.into();
            s.name = name.into();
            s.kind = DeviceKind::Mouse;
            s.via = "2.4 GHz receiver".into();
            s.percent = reply[8] as i32;
            s.charging = reply[9] != 0;
            s.grace_sec = 1800;
            ctx.add(s, VID, pid);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn coll(pid: u16) -> HidColl {
        HidColl {
            vid: VID, pid, iface: 1, path: format!("akko-{pid:04X}"),
            caps: HidCaps { usage_page: PAGE, usage: USAGE,
                input_report_byte_length: LEN as u16, output_report_byte_length: LEN as u16, ..Default::default() },
            ..Default::default()
        }
    }

    fn reply(id: u8, pct: u8, charging: u8) -> Vec<u8> {
        let mut r = vec![0u8; 12];
        r[0] = id; r[3] = STATUS_TYPE; r[8] = pct; r[9] = charging;
        r
    }

    #[test]
    fn happy_path_dash_pro() {
        let mut io = MockFactory::new().with_reads(vec![reply(0x04, 88, 1)]);
        let mut ctx = test_ctx(coll(0x000C), &mut io);
        poll_akko(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "akko:38ee:000c");
        assert_eq!(s.name, "Akko V9 Dash Pro");
        assert_eq!(s.percent, 88);
        assert!(s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, 0x000C));
        // The query frame: report 4, type 0x1A, payload 03 .. 55, LE checksum of bytes 3..
        let w = io.writes();
        assert_eq!(w[0][0], 0x04);
        assert_eq!(w[0][3], 0x1A);
        assert_eq!(w[0][4], 0x03);
        assert_eq!(w[0][7], 0x55);
        let sum: u16 = w[0][3..].iter().map(|&b| b as u16).sum();
        assert_eq!(w[0][1] as u16 | ((w[0][2] as u16) << 8), sum & 0xFFFF);
    }

    #[test]
    fn happy_path_dash_v9_ultra() {
        let mut io = MockFactory::new().with_reads(vec![reply(0x04, 42, 0)]);
        let mut ctx = test_ctx(coll(0x000F), &mut io);
        poll_akko(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "akko:38ee:000f");
        assert_eq!(ctx.out[0].percent, 42);
        assert!(!ctx.out[0].charging);
    }

    #[test]
    fn wrong_report_id_or_short_buffer_is_not_a_reply() {
        assert!(!is_status_reply(&reply(0x03, 88, 0)), "wrong report id");
        assert!(!is_status_reply(&[0x04, 0, 0, 0x1A, 0x50]), "short buffer");
        assert!(!is_status_reply(&reply(0x04, 101, 0)), "percent out of range");
        assert!(is_status_reply(&reply(0x04, 100, 1)));
    }

    #[test]
    fn silent_receiver_reports_nothing() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll(0x000C), &mut io);
        poll_akko(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, 0x000C));
    }

    #[test]
    fn query_frame_matches_cpp() {
        let q = build_query();
        assert_eq!(q.len(), LEN);
        // checksum = 0x1A + 0x03 + 0x55 = 0x72, little endian in bytes 1..2
        assert_eq!(&q[0..8], &[0x04, 0x72, 0x00, 0x1A, 0x03, 0x00, 0x00, 0x55][..]);
    }
}