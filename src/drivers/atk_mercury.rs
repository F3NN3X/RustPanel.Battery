//! ATK Mercury I / M1 headset on its 373B:107C 2.4 GHz receiver. The receiver exposes a 64-byte
//! feature-report mailbox on FF22:0001 (mi_00/col02). Each command is sent with SetFeature,
//! followed by a 300 ms wait and GetFeature:
//!   1. firmware probe  [AA][01][00 ...] — the answer must start with the Joule or Mercury M1
//!      firmware banner (AA 01 00 00 00 07 / AA 01 00 00 01 03 FF 25 05 08 11 34),
//!   2. memory read of the power-pointer word address 0x0100FE94 — it must hold the expected
//!      pointer 0x0100FE5C (little-endian, in reply bytes 3..7 of an AA 03 04 reply),
//!   3. memory read of the capacity word address 0x0100FE78 — the level (must be <= 100).
//! Memory request: [AA][03][00][01][04][addr >> 24][addr >> 16][addr >> 8][addr][00 ...].
//! This VID:PID belongs to the headset receiver even if its firmware or collection layout is
//! unknown, so it is claimed either way (keeping the generic ATK mouse driver away from it).
//! Protocol and addresses: Joule PR #79 (github.com/DillanCidral/Joule/pull/79).

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidIo, PollContext};
use crate::win::sleep_ms;

const VID: u16 = 0x373B;
const PID: u16 = 0x107C;
const RECEIVER_VERSION: u16 = 0x0005;
const POWER_POINTER_ADDRESS: u32 = 0x0100FE94;
const EXPECTED_POWER_POINTER: u32 = 0x0100FE5C;
const CAPACITY_ADDRESS: u32 = 0x0100FE78;

/// The receiver mailbox collection: version 5, FF22:0001, 64-byte features, mi_00/col02.
fn is_mercury_collection(c: &crate::hid::HidColl) -> bool {
    c.version == RECEIVER_VERSION
        && c.page() == 0xFF22
        && c.usage() == 0x0001
        && c.feat_len() == 64
        && c.path.to_lowercase().contains("&mi_00&col02")
}

/// SetFeature, 300 ms wait, GetFeature of the same report id; the reply must be a full 64 bytes.
fn query(d: &mut dyn HidIo, request: &[u8], reply: &mut Vec<u8>) -> bool {
    if request.len() != 64 || !d.set_feature(request) { return false; }
    sleep_ms(300);
    d.get_feature(request[0], reply) && reply.len() == 64
}

fn known_firmware_reply(reply: &[u8]) -> bool {
    let joule: [u8; 6] = [0xAA, 0x01, 0x00, 0x00, 0x00, 0x07];
    let mercury_m1: [u8; 12] = [0xAA, 0x01, 0x00, 0x00, 0x01, 0x03, 0xFF, 0x25, 0x05, 0x08, 0x11, 0x34];
    reply.len() == 64
        && (reply.starts_with(&joule) || reply.starts_with(&mercury_m1))
}

fn memory_request(address: u32) -> Vec<u8> {
    let mut request = vec![0u8; 64];
    request[0] = 0xAA;
    request[1] = 0x03;
    request[3] = 0x01;
    request[4] = 0x04;
    request[5] = (address >> 24) as u8;
    request[6] = (address >> 16) as u8;
    request[7] = (address >> 8) as u8;
    request[8] = address as u8;
    request
}

/// AA 03 04 reply: a 32-bit little-endian word in bytes 3..7.
fn parse_memory_reply(reply: &[u8]) -> Option<u32> {
    if reply.len() != 64 || reply[0] != 0xAA || reply[1] != 0x03 || reply[2] != 0x04 { return None; }
    Some(reply[3] as u32
        | ((reply[4] as u32) << 8)
        | ((reply[5] as u32) << 16)
        | ((reply[6] as u32) << 24))
}

fn read_battery(d: &mut dyn HidIo, percent: &mut i32) -> bool {
    let mut request = vec![0u8; 64];
    request[0] = 0xAA;
    request[1] = 0x01;
    let mut reply = Vec::new();
    if !query(d, &request, &mut reply) || !known_firmware_reply(&reply) { return false; }

    if !query(d, &memory_request(POWER_POINTER_ADDRESS), &mut reply) { return false; }
    let value = match parse_memory_reply(&reply) {
        Some(v) => v,
        None => return false,
    };
    if value != EXPECTED_POWER_POINTER { return false; }

    if !query(d, &memory_request(CAPACITY_ADDRESS), &mut reply) { return false; }
    let value = match parse_memory_reply(&reply) {
        Some(v) => v,
        None => return false,
    };
    if value > 100 { return false; }
    *percent = value as i32;
    true
}

pub fn poll_atk_mercury(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) { return; }

    let mut present = false;
    for c in &ctx.colls {
        present |= c.vid == VID && c.pid == PID;
    }
    if !present { return; }

    // This VID:PID belongs to the headset receiver even if its firmware or collection layout is
    // unknown. Keep the generic ATK mouse driver from sending an unrelated protocol to it.
    ctx.claim(VID, PID);
    for c in ctx.find(VID, PID, is_mercury_collection) {
        let mut percent = -1;
        let Some(mut d) = ctx.open_feature_only(&c) else { continue };
        if !read_battery(d.as_mut(), &mut percent) { continue; }

        let mut s = DeviceStatus::default();
        s.key = "atk_mercury:107C".into();
        s.name = "ATK Mercury I / M1".into();
        s.kind = DeviceKind::Headset;
        s.via = "2.4 GHz receiver".into();
        s.percent = percent;
        ctx.add(s, VID, PID);
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection() -> HidColl {
        HidColl {
            path: r"\\?\hid#vid_373b&pid_107c&mi_00&col02#8&3a65a3b&0&0002#{4d1e55b2-f16f-11cf-88cb-001111000030}".into(),
            vid: VID,
            pid: PID,
            version: RECEIVER_VERSION,
            caps: HidCaps {
                usage_page: 0xFF22,
                usage: 0x0001,
                feature_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn memory_reply(word: u32) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0xAA;
        r[1] = 0x03;
        r[2] = 0x04;
        r[3] = word as u8;
        r[4] = (word >> 8) as u8;
        r[5] = (word >> 16) as u8;
        r[6] = (word >> 24) as u8;
        r
    }

    fn firmware_reply() -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0xAA;
        r[1] = 0x01;
        r[5] = 0x07;  // the Joule banner: AA 01 00 00 00 07
        r
    }

    #[test]
    fn mercury_reads_capacity_over_the_mailbox() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            firmware_reply(),
            memory_reply(EXPECTED_POWER_POINTER),
            memory_reply(57),
        ]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(), &mut io);
        poll_atk_mercury(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "atk_mercury:107C");
        assert_eq!(s.name, "ATK Mercury I / M1");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 57);
        assert!(ctx.is_claimed(VID, PID));
        // Three set_feature exchanges: firmware probe, power pointer, capacity.
        let writes = probe.writes();
        assert_eq!(writes.len(), 3);
        assert_eq!(writes[0][..2], [0xAA, 0x01]);
        assert_eq!(writes[1][..5], [0xAA, 0x03, 0x00, 0x01, 0x04]);
        assert_eq!(writes[1][5..9], POWER_POINTER_ADDRESS.to_be_bytes());
        assert_eq!(writes[2][5..9], CAPACITY_ADDRESS.to_be_bytes());
    }

    #[test]
    fn wrong_firmware_banner_is_not_queried() {
        let mut io = MockFactory::new().with_feature_reads(vec![{
            let mut r = firmware_reply();
            r[2] = 0x09;  // not the Joule/Mercury M1 banner
            r
        }]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_atk_mercury(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VID, PID));  // claimed anyway: the receiver belongs to this driver
    }

    #[test]
    fn wrong_power_pointer_is_not_read() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            firmware_reply(),
            memory_reply(0x0100FFFF),  // not the expected pointer
        ]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_atk_mercury(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn capacity_over_100_is_rejected() {
        let mut io = MockFactory::new().with_feature_reads(vec![
            firmware_reply(),
            memory_reply(EXPECTED_POWER_POINTER),
            memory_reply(101),
        ]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_atk_mercury(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn short_feature_reply_is_rejected() {
        // GetFeature answering with fewer than 64 bytes fails the exchange.
        let mut io = MockFactory::new().with_feature_reads(vec![vec![0xAA, 0x01, 0x00]]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_atk_mercury(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn other_version_is_not_the_mercury_mailbox() {
        let mut coll = collection();
        coll.version = 0x0001;  // wrong receiver firmware: no mailbox, but still claimed
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_atk_mercury(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VID, PID));
        assert_eq!(io.opens(), 0);
    }
}