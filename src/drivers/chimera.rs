//! Chimera V2 (VID 3554 / PID F512) wireless mouse.
//! Battery protocol on the vendor collection FF02:0002 (17 in / 17 out): report id 0x08,
//! checksum = 0x55 - sum(bytes 0..15).
//!   cmd 0x03 -> online status : reply [08 03 00 00 00 status .. .. .. ..]  (byte[5] != 0 = online)
//!   cmd 0x04 -> battery       : reply [08 04 00 00 00 status percent charging mv_hi mv_lo ..]
//!     byte[5] == 0x02  : connected
//!     byte[6]          : percent (1..100)
//!     byte[7] != 0     : charging
//!     bytes[8..9] big-endian : millivolts
//! Read-only: only battery state is queried.
//! Protocol discovered by probing the device (--dump shows 3554:F512 on FF02:0002 17/17/0).
//! Port of src/drivers/chimera.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x3554;
const PID: u16 = 0xF512;

/// Sends a 17-byte checksummed report id 0x08 and waits for the matching reply with a valid
/// checksum. Returns true when a valid reply is in `r`.
fn query(d: &mut dyn HidIo, cmd: u8, r: &mut Vec<u8>, deadline_ms: u64) -> bool {
    let mut req = vec![0u8; 17];
    req[0] = 0x08;
    req[1] = cmd;
    let sum: u16 = req[..16].iter().map(|&b| b as u16).sum();
    req[16] = 0x55u8.wrapping_sub(sum as u8);
    let end = now_ms() + deadline_ms;
    d.flush();
    loop {
        let left = (end as i64 - now_ms() as i64) as i32;
        if left <= 0 {
            return false;
        }
        if !d.write(&req, 500) {
            return false;
        }
        let mut reply = Vec::new();
        let n = d.read(&mut reply, left.min(800) as u32);
        if n >= 17 && reply[0] == 0x08 && reply[1] == cmd {
            let rs: u16 = reply[..16].iter().map(|&b| b as u16).sum();
            if reply[16] == 0x55u8.wrapping_sub(rs as u8) {
                *r = reply;
                return true;
            }
        }
    }
}

pub fn poll_chimera(ctx: &mut PollContext) {
    for (vid, pid) in ctx.products(VID) {
        if pid != PID {
            continue; // Chimera V2 only
        }
        for c in ctx.find(vid, pid, |c| {
            c.page() == 0xFF02 && c.usage() == 0x0002 && c.in_len() >= 17 && c.out_len() >= 17
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let mut r = Vec::new();
            // Wake the device with the online-status query, then read the battery.
            if !query(d.as_mut(), 0x03, &mut r, 800) {
                continue;
            }
            if r.len() < 7 || r[5] == 0 {
                continue; // not connected
            }
            if !query(d.as_mut(), 0x04, &mut r, 800) {
                continue;
            }
            if r.len() < 10 || r[5] != 0x02 {
                continue; // expect connected status
            }
            let percent = r[6] as i32;
            if percent < 1 || percent > 100 {
                continue;
            }
            let mut s = DeviceStatus::default();
            s.key = format!("chimera:{}:{}", hex4(vid), hex4(pid));
            s.name = "Chimera V2".into();
            s.kind = DeviceKind::Mouse;
            s.via = "2.4 GHz receiver".into();
            s.percent = percent;
            s.charging = r[7] != 0;
            s.millivolts = ((r[8] as i32) << 8) | r[9] as i32;
            s.grace_sec = 1800;
            ctx.add(s, vid, pid);
            break;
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
            vid: VID, pid: PID, iface: 1, path: "chimera-v2".into(),
            caps: HidCaps { usage_page: 0xFF02, usage: 0x0002,
                input_report_byte_length: 17, output_report_byte_length: 17, ..Default::default() },
            ..Default::default()
        }
    }

    /// A 17-byte CompX-style frame with the checksum filled in.
    fn reply(cmd: u8, status: u8, percent: u8, charging: u8, mv: u16) -> Vec<u8> {
        let mut f = vec![0u8; 17];
        f[0] = 0x08;
        f[1] = cmd;
        f[5] = status;
        f[6] = percent;
        f[7] = charging;
        f[8] = (mv >> 8) as u8;
        f[9] = (mv & 0xFF) as u8;
        let sum: u16 = f[..16].iter().map(|&b| b as u16).sum();
        f[16] = 0x55u8.wrapping_sub(sum as u8);
        f
    }

    #[test]
    fn happy_path() {
        let mut io = MockFactory::new().with_reads(vec![
            reply(0x03, 1, 0, 0, 0),      // online status: connected
            reply(0x04, 0x02, 88, 1, 4100), // battery: 88%, charging, 4100 mV
        ]);
        let mut ctx = test_ctx(coll(), &mut io);
        poll_chimera(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "chimera:3554:F512");
        assert_eq!(s.name, "Chimera V2");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.percent, 88);
        assert!(s.charging);
        assert_eq!(s.millivolts, 4100);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID));
        let w = io.writes();
        assert_eq!(w.len(), 2);
        assert_eq!((w[0][0], w[0][1]), (0x08, 0x03));
        assert_eq!((w[1][0], w[1][1]), (0x08, 0x04));
        assert_eq!(w[0].len(), 17);
    }

    #[test]
    fn not_connected_is_skipped() {
        // Online status says offline: no battery query is sent.
        let mut io = MockFactory::new().with_reads(vec![reply(0x03, 0, 0, 0, 0)]);
        let mut ctx = test_ctx(coll(), &mut io);
        poll_chimera(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.writes().len(), 1);
    }

    #[test]
    fn bad_checksum_is_skipped() {
        let mut good = reply(0x03, 1, 0, 0, 0);
        good[16] ^= 0xFF; // break the checksum
        let mut io = MockFactory::new().with_reads(vec![good]);
        let mut ctx = test_ctx(coll(), &mut io);
        poll_chimera(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn percent_out_of_range_is_skipped() {
        let mut io = MockFactory::new().with_reads(vec![
            reply(0x03, 1, 0, 0, 0),
            reply(0x04, 0x02, 150, 0, 0), // percent above 100
        ]);
        let mut ctx = test_ctx(coll(), &mut io);
        poll_chimera(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn other_3554_products_are_left_alone() {
        // The F512 filter: a different pid on the same vendor is not Chimera V2.
        let c = HidColl { pid: 0xF55D, ..coll() };
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(c, &mut io);
        poll_chimera(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, 0xF55D));
    }
}