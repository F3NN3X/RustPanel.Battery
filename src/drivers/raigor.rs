//! Fantech Raigor III, Raigor II WG10 and other cheap 2.4 GHz mouse devices on the reused
//! Sharkoon 1EA7:0066 / 0064 dongle, and the 32C2:0064 / 32C2:0066 "2.4G Mouse" dongles with
//! the same layout. Owners of both Raigor models reported the same FFB5:0001 collection and ids
//! in Rpbattery issues #2891, #411 and #1312.
//! Battery lives in the vendor collection FFB5:0001, report id B5, 8-byte in/out reports:
//!   output [B5 05 00 00 00 00 00 00] -> the dongle streams its 256-byte status page as 64
//!          frames [B5 05 addr 04 d0 d1 d2 d3], addr = 00, 04, ... FC; chunk 94 holds
//!          [id3, state, %].
//!   the dongle also pushes [B5 67 id[4] state level] on wake / re-link / heartbeat.
//! The page answers even while the mouse sleeps but holds the last radio report, so a sleeping
//! mouse keeps its last value (graceSec). This firmware does not report charging at all.
//! Protocol: github.com/tuttizpro218/t20-battery (docs/PROTOCOL.md), verified live on a Fantech
//! Raigor III dongle 1EA7:0066 (chunk 94 = 35 09 40 38 -> 64%). The 32C2 ids are device
//! requests, untested: other "2.4G Mouse" dongles with the same FFB5:0001 8/8 collection, so
//! the same query is sent; only replies of the exact frame shape are accepted.
//! This module owns the shared Raigor reader (family_readers.h RaigorQueryBattery).

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, hid_product, kind_from_collections, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x1EA7;
const ALT_VID: u16 = 0x32C2;

fn is_dongle(vid: u16, pid: u16) -> bool {
    (vid == VID && (pid == 0x0066 || pid == 0x0064))
        || (vid == ALT_VID && (pid == 0x0064 || pid == 0x0066))
}

/// Writes the status-page query, then accepts the level from chunk 0x94 or a wake / heartbeat
/// announcement, reading in slices of at most 200 ms until the 1200 ms deadline.
pub fn raigor_query_battery(d: &mut dyn HidIo, pct: &mut i32) -> bool {
    d.flush();
    if !d.write(&[0xB5, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], 500) {
        return false;
    }
    let end = now_ms() + 1200;
    loop {
        let now = now_ms();
        if now >= end {
            break;
        }
        let left = ((end - now) as u32).min(200);
        let mut r = Vec::new();
        let n = d.read(&mut r, left);
        if n < 0 {
            break;
        }
        if n as usize != 8 || r.len() != 8 {
            continue;
        }
        if r[0] != 0xB5 {
            continue;
        }
        if r[1] == 0x05 && r[2] == 0x94 && r[3] == 0x04 {
            // status page chunk 0x94: [id3, state, %]
            if r[6] <= 100 {
                *pct = r[6] as i32;
                return true;
            }
        }
        if r[1] == 0x67 && r[7] <= 100 {
            // wake / heartbeat announcement
            *pct = r[7] as i32;
            return true;
        }
    }
    false
}

pub fn poll_raigor(ctx: &mut PollContext) {
    for vendor in [VID, ALT_VID] {
        for (vid, pid) in ctx.products(vendor) {
            if !is_dongle(vid, pid) {
                continue;
            }
            for c in ctx.find(vid, pid, |c| {
                c.page() == 0xFFB5 && c.usage() == 0x0001 && c.in_len() == 8 && c.out_len() == 8
            }) {
                let Some(mut d) = ctx.open(&c) else { continue };
                let mut pct = -1;
                if !raigor_query_battery(d.as_mut(), &mut pct) {
                    continue;
                }
                let mut s = DeviceStatus::default();
                s.key = format!("raigor:{}:{}", hex4(vid), hex4(pid));
                s.name = hid_product(&c);
                if s.name.is_empty() {
                    s.name = "2.4 GHz mouse".into();
                }
                s.kind = kind_from_collections(&ctx.colls, vid, pid);
                if s.kind == DeviceKind::Other {
                    s.kind = DeviceKind::Mouse;
                }
                s.via = "2.4 GHz receiver".into();
                s.percent = pct;
                s.grace_sec = 1800;
                ctx.add(s, vid, pid);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::test_seam::with_product;
    use crate::hid::{HidCaps, HidColl};

    fn collection(vid: u16, pid: u16) -> HidColl {
        HidColl {
            path: format!("raigor-{vid:04X}-{pid:04X}"),
            vid,
            pid,
            caps: HidCaps {
                usage_page: 0xFFB5,
                usage: 0x0001,
                input_report_byte_length: 8,
                output_report_byte_length: 8,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A status-page chunk frame: [B5 05 addr 04 d0 d1 d2 d3].
    fn chunk(addr: u8, d0: u8, d1: u8, d2: u8, d3: u8) -> Vec<u8> {
        vec![0xB5, 0x05, addr, 0x04, d0, d1, d2, d3]
    }

    #[test]
    fn chunk_94_carries_the_level() {
        // Verified live: chunk 94 = 35 09 40 38 -> 64%.
        let mut io = MockFactory::new().with_reads(vec![chunk(0x94, 0x35, 0x09, 0x40, 0x38)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(VID, 0x0066), &mut io);
        poll_raigor(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "raigor:1EA7:0066");
        assert_eq!(s.name, "2.4 GHz mouse");  // empty product string: fallback name
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 64);
        assert!(!s.charging);  // this firmware does not report charging at all
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, 0x0066));
        let w = &probe.writes()[0];
        assert_eq!(w, &[0xB5, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn other_chunk_addresses_are_skipped() {
        // Only chunk 0x94 holds the battery; frames for other addresses are ignored.
        // The level sits at byte 6 (d2) of the chunk-94 frame, per the live-verified
        // "35 09 40 38 -> 64%" example.
        let mut io = MockFactory::new().with_reads(vec![
            chunk(0x00, 0x01, 0x02, 0x03, 0x04),
            chunk(0x04, 0x00, 0x00, 0x00, 0x00),
            chunk(0x94, 0x35, 0x09, 0x28, 0x38),  // 40% at byte 6
        ]);
        let mut ctx = test_ctx(collection(VID, 0x0064), &mut io);
        poll_raigor(&mut ctx);
        assert_eq!(ctx.out[0].percent, 40);
    }

    #[test]
    fn wake_announcement_carries_the_level() {
        let mut io = MockFactory::new().with_reads(vec![vec![0xB5, 0x67, 0x11, 0x22, 0x33, 0x44, 0x55, 77]]);
        let mut ctx = test_ctx(collection(ALT_VID, 0x0066), &mut io);
        with_product("2.4G Mouse", || poll_raigor(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "raigor:32C2:0066");
        assert_eq!(ctx.out[0].name, "2.4G Mouse");
        assert_eq!(ctx.out[0].percent, 77);
    }

    #[test]
    fn malformed_frames_are_ignored() {
        // Wrong report id, wrong length, level over 100: none accepted. The level is byte 6
        // (d2) of a chunk-94 frame.
        let mut io = MockFactory::new().with_reads(vec![
            vec![0xB6, 0x05, 0x94, 0x04, 0, 0, 50, 0],  // wrong id
            vec![0xB5, 0x05, 0x94, 0x04, 0, 0, 50],     // 7 bytes
            chunk(0x94, 0x35, 0x09, 0xFF, 0x38),        // level over 100 at byte 6
            chunk(0x94, 0x35, 0x09, 0x32, 0x38),        // 50%, accepted
        ]);
        let mut ctx = test_ctx(collection(VID, 0x0066), &mut io);
        poll_raigor(&mut ctx);
        assert_eq!(ctx.out[0].percent, 50);
    }

    #[test]
    fn silent_dongle_is_not_listed() {
        let mut io = MockFactory::new();  // no frames at all
        let mut ctx = test_ctx(collection(VID, 0x0066), &mut io);
        poll_raigor(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, 0x0066));
    }

    #[test]
    fn other_products_on_the_vendor_ids_are_not_matched() {
        // 1EA7 with a pid outside the dongle table: not opened.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(VID, 0x1234), &mut io);
        poll_raigor(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        let mut coll = collection(VID, 0x0066);
        coll.caps.input_report_byte_length = 64;  // must be 8/8
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_raigor(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
