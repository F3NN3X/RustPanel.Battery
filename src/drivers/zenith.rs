//! Zenith Pro mouse (260D:1114, "Segment" vendor software) on its 2.4 GHz receiver (1114) or
//! over USB (1143). Observed on hardware: write a 17-byte report on the FF02:0002 collection,
//! [08][04][0 x 14][checksum = 0x55 - sum(bytes 0..15)]; the mouse answers 17 bytes:
//! [08][04]...[6=percent][7=charging][8..9=millivolts big-endian][16=checksum, byte sum of the
//! whole report is 0x55 mod 256]. Port of src/drivers/zenith.cpp.
//!
//! Exactly one matching collection per PID is required (the C++ driver bails otherwise, so a
//! multi-interface variant is left to the generic fallback). The dongle stops answering while
//! the mouse sleeps, hence the long grace period.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x260D;
const REPORT_LEN: usize = 17;

fn is_battery_collection(c: &HidColl) -> bool {
    c.iface == 1 && c.page() == 0xFF02 && c.usage() == 2 && c.in_len() == REPORT_LEN as u16 && c.out_len() == REPORT_LEN as u16
}

fn poll_zenith_pid(ctx: &mut PollContext, pid: u16, via: &'static str) {
    if ctx.is_claimed(VID, pid) {
        return;
    }
    let colls = ctx.find(VID, pid, is_battery_collection);
    if colls.len() != 1 {
        return; // exactly one collection, or the generic fallback handles it
    }
    let Some(mut d) = ctx.open(&colls[0]) else { return };
    let mut req = vec![0u8; REPORT_LEN];
    req[0] = 0x08;
    req[1] = 0x04;
    req[16] = 0x49; // 0x55 - sum(bytes 0..15) = 0x55 - 0x0C
    d.flush();
    if !d.write(&req, 500) {
        return;
    }
    let end = now_ms() + 1000;
    let mut r = Vec::new();
    for _ in 0..32 {
        let left = end.saturating_sub(now_ms());
        if left == 0 || d.read(&mut r, left as u32) < 0 {
            return;
        }
        if r.len() != REPORT_LEN || r[0] != 0x08 || r[1] != 0x04 || r[6] > 100 {
            continue;
        }
        let sum = r.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        if sum != 0x55 {
            continue;
        }
        let s = DeviceStatus {
            key: format!("zenith:{}:{}", hex4(VID), hex4(pid)),
            name: "Zenith Pro".into(),
            kind: DeviceKind::Mouse,
            via: via.into(),
            percent: r[6] as i32,
            charging: r[7] != 0,
            millivolts: ((r[8] as i32) << 8) | r[9] as i32,
            grace_sec: 1800, // the dongle stops answering while the mouse sleeps: keep the last value
            ..Default::default()
        };
        ctx.add(s, VID, pid);
        return;
    }
}

pub fn poll_zenith(ctx: &mut PollContext) {
    poll_zenith_pid(ctx, 0x1114, "2.4 GHz receiver");
    poll_zenith_pid(ctx, 0x1143, "USB cable");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, HidCaps};

    fn collection(pid: u16) -> HidColl {
        HidColl {
            vid: VID,
            pid,
            iface: 1,
            path: "zenith-pro".into(),
            caps: HidCaps {
                usage_page: 0xFF02,
                usage: 0x0002,
                input_report_byte_length: REPORT_LEN as u16,
                output_report_byte_length: REPORT_LEN as u16,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn request() -> Vec<u8> {
        let mut req = vec![0u8; REPORT_LEN];
        req[0] = 0x08;
        req[1] = 0x04;
        req[16] = 0x49;
        req
    }

    /// Answer: 80 %, charging, 4000 mV, checksum so the whole report sums to 0x55.
    fn answer(percent: u8, charging: bool, mv: u16) -> Vec<u8> {
        let mut r = vec![0u8; REPORT_LEN];
        r[0] = 0x08;
        r[1] = 0x04;
        r[6] = percent;
        r[7] = if charging { 1 } else { 0 };
        r[8] = (mv >> 8) as u8;
        r[9] = (mv & 0xFF) as u8;
        let sum: u8 = r[..16].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        r[16] = 0x55u8.wrapping_sub(sum);
        r
    }

    #[test]
    fn request_frame_is_correct() {
        let req = request();
        assert_eq!(req.len(), REPORT_LEN);
        assert_eq!(req[0], 0x08);
        assert_eq!(req[1], 0x04);
        assert!(req[2..16].iter().all(|&b| b == 0));
        assert_eq!(req[16], 0x49); // 0x55 - 0x0C
    }

    #[test]
    fn zenith_receiver_driver_test() {
        let mut io = MockFactory::new()
            .with_reads(vec![answer(80, true, 4000)])
            .with_expected_writes(vec![request()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x1114)];
        poll_zenith(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "zenith:260D:1114");
        assert_eq!(s.name, "Zenith Pro");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 80);
        assert!(s.charging);
        assert_eq!(s.millivolts, 4000);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, 0x1114));
    }

    #[test]
    fn zenith_cable_driver_test() {
        let mut io = MockFactory::new()
            .with_reads(vec![answer(35, false, 3700)])
            .with_expected_writes(vec![request()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x1143)];
        poll_zenith(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "zenith:260D:1143");
        assert_eq!(ctx.out[0].via, "USB cable");
        assert_eq!(ctx.out[0].percent, 35);
        assert!(!ctx.out[0].charging);
        assert_eq!(ctx.out[0].millivolts, 3700);
    }

    #[test]
    fn zenith_rejects_bad_reports() {
        // wrong size, wrong header, percent above 100 and a broken checksum are all skipped;
        // after the skip the read comes up empty and the poll gives up
        let mut bad = answer(80, true, 4000);
        bad[16] = bad[16].wrapping_add(1); // broken checksum
        let mut io = MockFactory::new()
            .with_reads(vec![bad])
            .with_expected_writes(vec![request()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x1114)];
        poll_zenith(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn zenith_requires_exactly_one_collection() {
        // two matching collections: the driver leaves it to the generic fallback
        let mut io = MockFactory::new().with_expected_writes(vec![request()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x1114), collection(0x1114)];
        ctx.colls[1].path = "zenith-pro-2".into();
        poll_zenith(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(io.writes().is_empty());
    }
}