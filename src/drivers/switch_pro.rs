//! Switch Pro-compatible controllers (057E:2009), including the GameSir Tarantula Pro over its
//! 2.4 GHz receiver in Switch mode. SDL's SDL_hidapi_switch.c documents byte 2 of full input
//! report 0x30: bits 7..5 are the battery level (0..4) and bit 4 indicates charging. Steam Input
//! or another host must enable full reports. The driver only listens; it never writes.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidColl, PollContext};
use crate::win::now_ms;

const K_VID: u16 = 0x057E;
const K_PID: u16 = 0x2009;
const LEVELS: [&str; 5] = ["Empty", "Critical", "Low", "Medium", "Full"];

fn is_gamepad_collection(c: &HidColl) -> bool {
    c.page() == 0x01 && (c.usage() == 0x04 || c.usage() == 0x05) && c.in_len() >= 13
}

/// FNV-1a over the HID path's UTF-16 code units, as in the C++ (wchar_t) driver: identity by
/// device, not by product name.
fn path_hash(path: &str) -> u32 {
    let mut h = 2166136261u32;
    for ch in path.encode_utf16() {
        h ^= ch as u32;
        h = h.wrapping_mul(16777619);
    }
    h
}

pub fn poll_switch_pro(ctx: &mut PollContext) {
    for c in ctx.find(K_VID, K_PID, is_gamepad_collection) {
        let Some(mut d) = ctx.open_read_only(&c) else { continue };

        let deadline = now_ms() as i64 + 350;
        let mut report = Vec::new();
        loop {
            let now = now_ms() as i64;
            if now >= deadline {
                break;
            }
            let size = d.read(&mut report, (deadline - now) as u32);
            if size < 0 {
                break;
            }
            if size < 13 || report[0] != 0x30 {
                continue;
            }

            let level = ((report[2] & 0xE0) >> 5) as i32;
            if level > 4 {
                continue;
            }

            let s = DeviceStatus {
                key: format!("switchpro:{}", path_hash(&c.path)),
                name: { let p = hid_product(&c); if p.is_empty() { "Nintendo Switch Pro Controller".into() } else { p } },
                kind: DeviceKind::Gamepad,
                via: "Switch mode".into(),
                percent: 25 * level,
                level_text: LEVELS[level as usize].into(),
                charging: (report[2] & 0x10) != 0 && level < 4,
                grace_sec: 300,
                ..Default::default()
            };
            ctx.add(s, K_VID, K_PID);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::MockFactory;
    use crate::hid::HidColl;

    fn coll() -> HidColl {
        HidColl {
            path: r"\\?\hid#vid_057e&pid_2009&col05#7&3b20a1c2&0&0000#{e606870b}".into(),
            vid: K_VID,
            pid: K_PID,
            iface: 1,
            caps: crate::hid::HidCaps {
                usage_page: 0x0001,
                usage: 0x0005,
                input_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Full input report 0x30 with the given level (0..4) and charging bit.
    fn full_report(level: u8, charging: bool) -> Vec<u8> {
        let mut r = vec![0u8; 13];
        r[0] = 0x30;
        r[2] = level << 5 | if charging { 0x10 } else { 0 };
        r
    }

    #[test]
    fn path_hash_is_stable_and_distinct() {
        let a = path_hash(r"\\?\hid#a#b");
        assert_eq!(a, path_hash(r"\\?\hid#a#b")); // stable across calls
        assert_ne!(a, path_hash(r"\\?\hid#a#c")); // distinct paths, distinct hashes
    }

    #[test]
    fn full_report_decodes_level_and_charging() {
        // Level 3 (Medium), charging: byte 2 = 0x60 | 0x10.
        let r = full_report(3, true);
        assert_eq!(r[2], 0x70);
        let level = ((r[2] & 0xE0) >> 5) as i32;
        assert_eq!(level, 3);
        assert_eq!(25 * level, 75);
        assert!((r[2] & 0x10) != 0);
    }

    #[test]
    fn poll_adds_controller_from_pushed_report() {
        let mut io = MockFactory::new().with_reads(vec![full_report(2, false)]);
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        crate::hid::test_seam::with_product("Pro Controller", || poll_switch_pro(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 50);
        assert_eq!(ctx.out[0].level_text, "Low");
        assert!(!ctx.out[0].charging);
        assert_eq!(ctx.out[0].via, "Switch mode");
        assert!(ctx.out[0].key.starts_with("switchpro:"));
    }

    #[test]
    fn charging_at_full_level_is_not_reported() {
        let mut io = MockFactory::new().with_reads(vec![full_report(4, true)]);
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        poll_switch_pro(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 100);
        assert_eq!(ctx.out[0].level_text, "Full");
        assert!(!ctx.out[0].charging); // bit 4 only counts below level 4
    }

    #[test]
    fn wrong_report_or_short_read_is_ignored() {
        // A state report (wrong id) then nothing: no device added.
        let mut io = MockFactory::new()
            .with_reads(vec![vec![0x31, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]]);
        let mut ctx = crate::hid::mock::test_ctx(coll(), &mut io);
        poll_switch_pro(&mut ctx);
        assert!(ctx.out.is_empty());
    }
}
