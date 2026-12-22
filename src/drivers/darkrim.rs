//! DARKRIM SHADOW receiver (3654:6901), hardware-tested, no vendor software required.
//! Source: https://app.darkrim.net/hub/zh.html -> DARKRIM 0.1.26, statically inspected:
//! sendGetBasicInfo @ 140124C80, frame builder @ 140118D30 / 140119200.
//! Only GET 0010 (Request 01), battery TLV selector 01 00, is sent. The reply
//! carries TLV 01: bit 7 charging, bits 0..6 percentage. See docs/darkrim.md.
//! The request sequence number cycles 1..15 like the C++ driver's static nextSeq
//! (ported as a module static).
//! Port of src/drivers/darkrim.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidColl, HidIo, PollContext};
use crate::win::now_ms;
use std::sync::atomic::{AtomicU8, Ordering};

const VID: u16 = 0x3654;
const PID: u16 = 0x6901;

/// The request sequence number cycles 1..15, like the C++ driver's static nextSeq.
static NEXT_SEQ: AtomicU8 = AtomicU8::new(0);

/// CRC-16/CCITT (init 0xFFFF, poly 0x1021) over the first `count` bytes.
fn crc(r: &[u8], count: usize) -> u16 {
    let mut crc = 0xFFFFu16;
    for i in 0..count {
        crc ^= (r[i] as u16) << 8;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc & 0x8000 != 0 { 0x1021 } else { 0 };
        }
    }
    crc
}

/// FE seq cmdLE type index count lengthLE payload CRC-BE; then HID report id 0.
fn battery_request(seq: u8) -> Vec<u8> {
    let mut r = vec![0xFE, seq, 0x10, 0, 1, 0, 1, 2, 0, 1, 0];
    let c = crc(&r, r.len());
    r.push((c >> 8) as u8);
    r.push(c as u8);
    r.insert(0, 0);
    r
}

/// True when `r` is the battery reply to request `seq`; fills percent (bits 0..6) and charging (bit 7).
fn battery_reply(r: &[u8], seq: u8, percent: &mut i32, charging: &mut bool) -> bool {
    if r.len() < 11 || r[0] != 0xFE || r[1] != seq || r[2] != 0x10 || r[3] != 0 ||
        r[4] != 2 || r[5] != 0 || r[6] > 1 {
        return false;
    }
    let len = (r[7] as usize) | ((r[8] as usize) << 8);
    if len > 53 || len + 11 > r.len() {
        return false;
    }
    let end = 9 + len;
    if crc(r, end) != ((r[end] as u16) << 8 | r[end + 1] as u16) {
        return false;
    }
    let mut value = -1i32;
    let mut i = 9;
    while i < end {
        if end - i < 2 {
            return false;
        }
        let t = r[i];
        let size = r[i + 1] as usize;
        i += 2;
        if size > end - i {
            return false;
        }
        if t == 1 {
            if size != 1 || value >= 0 || (r[i] & 0x7F) > 100 {
                return false;
            }
            value = r[i] as i32;
        }
        i += size;
    }
    if value < 0 {
        return false;
    }
    *percent = value & 0x7F;
    *charging = (value & 0x80) != 0;
    true
}

pub fn poll_darkrim(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    for c in ctx.find(VID, PID, |c: &HidColl| {
        c.iface == 3 && c.page() == 0xFF02 && c.usage() == 2 && c.in_len() == 65 && c.out_len() == 65
    }) {
        let Some(mut d) = ctx.open(&c) else { continue };
        d.flush();
        let prev = NEXT_SEQ.load(Ordering::Relaxed);
        let seq = prev % 15 + 1; // static nextSeq = (BYTE)(nextSeq % 15 + 1), cycles 1..15
        NEXT_SEQ.store(seq, Ordering::Relaxed);
        if !d.write(&battery_request(seq), 200) {
            continue;
        }
        // The receiver first sends several startup notifications; the matching
        // GET response was measured at ~406 ms. Keep one deadline across them.
        let end = now_ms() + 800;
        loop {
            let left = (end as i64 - now_ms() as i64) as i32;
            if left <= 0 {
                break;
            }
            let mut r = Vec::new();
            if d.read(&mut r, left as u32) < 0 {
                break;
            }
            let mut s = DeviceStatus::default();
            if !battery_reply(&r, seq, &mut s.percent, &mut s.charging) {
                continue;
            }
            s.key = "darkrim:SHADOW".into();
            s.name = "DARKRIM SHADOW".into();
            s.kind = DeviceKind::Headset;
            s.via = "2.4 GHz receiver".into();
            ctx.add(s, VID, PID);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn coll() -> HidColl {
        HidColl {
            vid: VID, pid: PID, iface: 3, path: "darkrim-shadow".into(),
            caps: HidCaps { usage_page: 0xFF02, usage: 2,
                input_report_byte_length: 65, output_report_byte_length: 65, ..Default::default() },
            ..Default::default()
        }
    }

    /// Builds a valid battery reply to request `seq` with one TLV 01 value.
    /// Frame: FE seq 10 00 02 00 01 <lenLE=3> 00 <TLV: type 01, size 01, value> + CRC-BE.
    fn reply(seq: u8, value: u8) -> Vec<u8> {
        let mut r = vec![0xFE, seq, 0x10, 0, 2, 0, 1, 3, 0, 1, 1, value];
        let c = crc(&r, r.len());
        r.push((c >> 8) as u8);
        r.push(c as u8);
        r
    }

    #[test]
    fn request_frame() {
        let q = battery_request(3);
        assert_eq!(q.len(), 14, "report id 0 + 11 frame bytes + CRC-BE");
        assert_eq!(&q[0..6], &[0, 0xFE, 3, 0x10, 0, 1]);
        assert_eq!(q[6], 0); // count
        assert_eq!(&q[7..11], &[1, 2, 0, 1], "TLV selector 01 00, length 2");
        let c = crc(&q[1..12], 11);
        assert_eq!((q[12], q[13]), ((c >> 8) as u8, (c & 0xFF) as u8), "CRC big endian");
    }

    #[test]
    fn reply_parsing() {
        let mut p = -1;
        let mut chg = false;
        assert!(battery_reply(&reply(3, 0x2D), 3, &mut p, &mut chg), "TLV 01 value 0x2D = 45%");
        assert_eq!(p, 45);
        assert!(!chg);
        assert!(battery_reply(&reply(3, 0xB4), 3, &mut p, &mut chg), "bit 7 charging");
        assert_eq!(p, 52);
        assert!(chg);
        assert!(!battery_reply(&reply(3, 0x2D), 4, &mut p, &mut chg), "wrong seq");
        let mut bad = reply(3, 0x2D);
        bad[12] ^= 0xFF; // break the CRC
        assert!(!battery_reply(&bad, 3, &mut p, &mut chg));
        assert!(!battery_reply(&reply(3, 0xFF), 3, &mut p, &mut chg), "percent above 100");
        assert!(!battery_reply(&reply(3, 0x2D)[..8], 3, &mut p, &mut chg), "short buffer");
    }

    #[test]
    fn happy_path() {
        // NEXT_SEQ is a module static shared across tests, so queue a reply for
        // every possible request seq (1..15) and let whichever one is sent match.
        let reads: Vec<Vec<u8>> = (1..=15).map(|s| reply(s, 0x2D)).collect();
        let mut io = MockFactory::new().with_reads(reads);
        let mut ctx = test_ctx(coll(), &mut io);
        poll_darkrim(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "darkrim:SHADOW");
        assert_eq!(s.name, "DARKRIM SHADOW");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 45);
        assert!(!s.charging);
        assert!(ctx.is_claimed(VID, PID));
        let w = &io.writes()[0];
        assert_eq!(w[0], 0, "HID report id 0");
        assert_eq!(w[1], 0xFE);
        assert!((1..=15).contains(&w[2]), "seq cycles 1..15");
        assert_eq!((w[3], w[4]), (0x10, 0), "GET 0010");
    }

    #[test]
    fn silent_receiver_claims_nothing_listed() {
        let mut io = MockFactory::new(); // no replies
        let mut ctx = test_ctx(coll(), &mut io);
        poll_darkrim(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID));
    }

    #[test]
    fn wrong_collection_sizes_are_left_alone() {
        let mut c = coll();
        c.iface = 1; // driver wants iface 3
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(c, &mut io);
        poll_darkrim(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, PID));
    }
}