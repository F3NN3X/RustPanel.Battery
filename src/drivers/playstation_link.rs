//! PlayStation PULSE Explore earbuds on the PlayStation Link USB adapter (054C:0ECC).
//! Read-only: the same feature reports the PlayStation Link PC app polls, on the vendor collection
//! with usage page FF01, usage 0020 (64-byte feature reports, interface 3):
//!   82: link state, byte 1 = 01 while a device is connected, 00 otherwise
//!   A0: name of the connected device, ASCII from byte 1 ("PULSE Explore")
//!   B0: device status; fails while nothing is connected. Byte 55 holds the earbud levels as two
//!       nibbles on a 0-15 scale: low nibble = left, high nibble = right.
//! Decoded from USB captures of the PlayStation Link app (version on Windows, November 2026) and
//! checked on one pair of PULSE Explore earbuds: AE = L 93% R 67%, FF = L 100% R 100%, matching
//! what the app showed. Charging state, the case level and buds-in-case readings are not decoded.
//! The PULSE Elite headset uses the same adapter, but its status layout is unverified, so other
//! device names are left alone.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};

const K_VID: u16 = 0x054C;
const K_PID: u16 = 0x0ECC;
const K_LEVELS_BYTE: usize = 55;

fn is_link_collection(c: &HidColl) -> bool {
    c.page() == 0xFF01 && c.usage() == 0x0020 && c.feat_len() >= 64
}

/// 0-15 nibble -> percent, rounded: 14 -> 93, 10 -> 67.
fn nibble_to_percent(n: i32) -> i32 {
    (n * 100 + 7) / 15
}

/// ASCII printable bytes from index 1 of the name reply.
fn ascii_name(r: &[u8]) -> String {
    let mut s = String::new();
    for &b in &r[1..] {
        if !(0x20..0x7F).contains(&b) {
            break;
        }
        s.push(b as char);
    }
    s
}

pub fn poll_playstation_link(ctx: &mut PollContext) {
    if ctx.is_claimed(K_VID, K_PID) {
        return;
    }
    for c in ctx.find(K_VID, K_PID, is_link_collection) {
        let Some(mut d) = ctx.open_feature_only(&c) else { continue };
        let mut s = DeviceStatus {
            key: format!("pslink:{}", hex4(K_PID)),
            name: "PULSE Explore".into(),
            kind: DeviceKind::Headset,
            via: "PlayStation Link adapter".into(),
            ..Default::default()
        };

        let mut link = Vec::new();
        let mut name = Vec::new();
        let mut status = Vec::new();
        let connected = d.get_feature(0x82, &mut link)
            && link.len() >= 2
            && link[1] != 0x00
            && d.get_feature(0xA0, &mut name)
            && d.get_feature(0xB0, &mut status)
            && status.len() > K_LEVELS_BYTE
            && status[0] == 0xB0;
        if !connected {
            s.connected = false; // adapter present, earbuds off or in the case: hidden
            ctx.add(s, K_VID, K_PID);
            return;
        }
        if ascii_name(&name) != "PULSE Explore" {
            return; // another PlayStation Link device: layout unknown
        }

        let levels = status[K_LEVELS_BYTE];
        let left = nibble_to_percent((levels & 0x0F) as i32);
        let right = nibble_to_percent((levels >> 4) as i32);
        s.percent = left.min(right);
        s.detail = format!("L {left}%, R {right}%");
        ctx.add(s, K_VID, K_PID);
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::MockFactory;
    use crate::hid::HidColl;

    fn coll() -> HidColl {
        HidColl {
            path: r"\\?\hid#vid_054c&pid_0ecc&col03#7&2f8a91b&0&0003#{...}".into(),
            vid: K_VID,
            pid: K_PID,
            iface: 3,
            caps: crate::hid::HidCaps {
                usage_page: 0xFF01,
                usage: 0x0020,
                feature_report_byte_length: 65,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The three feature replies of a connected pair: AE = L 93% (nibble 14) R 67% (nibble 10).
    fn replies(levels: u8) -> Vec<Vec<u8>> {
        let mut status = vec![0u8; 64];
        status[0] = 0xB0;
        status[K_LEVELS_BYTE] = levels;
        vec![
            vec![0x82, 0x01],
            {
                let mut n = vec![0u8; 64];
                n[0] = 0xA0;
                n[1..14].copy_from_slice(b"PULSE Explore");
                n
            },
            status,
        ]
    }

    #[test]
    fn nibble_rounding() {
        assert_eq!(nibble_to_percent(14), 93);
        assert_eq!(nibble_to_percent(10), 67);
        assert_eq!(nibble_to_percent(15), 100);
        assert_eq!(nibble_to_percent(0), 0);
    }

    #[test]
    fn ascii_name_stops_at_first_nonprintable() {
        assert_eq!(ascii_name(&[0xA0, b'P', b'U', b'L', b'S', b'E', 0, 0]), "PULSE");
    }

    #[test]
    fn poll_reports_both_buds() {
        let mut io = MockFactory::new().with_feature_reads(replies(0xAE));
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        poll_playstation_link(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "pslink:0ECC");
        assert_eq!(ctx.out[0].percent, 67); // min(L 93, R 67)
        assert_eq!(ctx.out[0].detail, "L 93%, R 67%");
        assert_eq!(ctx.out[0].via, "PlayStation Link adapter");
    }

    #[test]
    fn full_charge_reply() {
        let mut io = MockFactory::new().with_feature_reads(replies(0xFF));
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        poll_playstation_link(&mut ctx);
        assert_eq!(ctx.out[0].percent, 100);
        assert_eq!(ctx.out[0].detail, "L 100%, R 100%");
    }

    #[test]
    fn adapter_without_buds_is_hidden() {
        // Link byte 1 = 00: adapter present, earbuds off or in the case.
        let mut io = MockFactory::new().with_feature_reads(vec![vec![0x82, 0x00]]);
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        poll_playstation_link(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected);
    }

    #[test]
    fn other_device_name_is_left_alone() {
        // PULSE Elite on the same adapter: name does not match, nothing is added.
        let mut r = replies(0xAE);
        r[1][1..].copy_from_slice(&[0u8; 63]);
        r[1][1..12].copy_from_slice(b"PULSE Elite");
        let mut io = MockFactory::new().with_feature_reads(r);
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        poll_playstation_link(&mut ctx);
        assert!(ctx.out.is_empty());
    }
}
