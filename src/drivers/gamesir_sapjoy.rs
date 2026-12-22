//! GameSir Tarantula Pro / NovaPro (Super Nova, T4NPro) — battery over the SAPJoy "device info"
//! frame (VID 3537, pids 100E / 103E / 1050). These pads show up as a wired Xbox controller to
//! XInput, so the level is read from their vendor collection (usage page 0xFFA0, output report
//! 0x07 / 32 bytes, input report 0x06 / 64 bytes, no feature channel) with the read-only
//! GetDeviceInfo query GameSir's own client sends (frame format in `shared`):
//!   Request: 07 03 0A 01, zero padded to 32 bytes
//!   Reply:   [0]=06 [1]=len [2]=0A [3]=01 [4]=id [5..6]=firmware [7..12]=MAC
//!            [13]=battery (0..100 percent, FF = charging) [14]=type
//!
//! Protocol from the captured traffic of GameSir's client on a NovaPro (Super Nova / T4NPro) and
//! its main.js decoder (chargeState = 255 == battery, battery clamped at 100). Confirmed on real
//! hardware: the pad reported 0x60 (96%) while GameSir's own UI showed 96%.
//!
//! 3537:103E is shared by the Tarantula Pro and the NovaPro on their receivers, and the two answer
//! this same frame, so the product string is used for the name instead of a fixed one.
//! 3537:100E is the NovaPro on a cable: same frame, and the pad reports a level there too.
//! Nova / Nova 2 / Nova 2 Lite (1098 / 100F / 1040) and Cyclone 2 (100B) are handled by the
//! gamesir driver and are deliberately not claimed here.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, hid_product, HidColl, PollContext};
use crate::win::now_ms;

use crate::drivers::shared::{decode_sapjoy_device_info, sapjoy_device_info_request, SapjoyReading};

const K_VID: u16 = 0x3537;
const K_PIDS: [u16; 3] = [0x100E, 0x103E, 0x1050];

/// The SAPJoy collection the vendor library hard-checks: 0xFFA0 is the page it uses; the
/// keyboard/gamepad pages either time out or refuse the write.
fn is_sapjoy_collection(c: &HidColl) -> bool {
    c.page() == 0xFFA0 && c.out_len() == 32 && c.in_len() == 64 && c.feat_len() == 0
}

/// Stable key: only deduplicate links with the same concrete address, never just the shared
/// model id (an all-0 or all-FF address means the pad did not fill it in).
fn identity(address: &[u8; 6], pid: u16) -> String {
    let zero = address.iter().all(|&b| b == 0);
    let erased = address.iter().all(|&b| b == 0xFF);
    if zero || erased {
        format!("gamesir:{}", hex4(pid))
    } else {
        let mut key = String::from("gamesir:sapjoy:");
        for b in address {
            key.push_str(&format!("{b:02X}"));
        }
        key
    }
}

pub fn poll_gamesir_sapjoy(ctx: &mut PollContext) {
    let first = ctx.out.len();
    for &pid in &K_PIDS {
        if ctx.is_claimed(K_VID, pid) {
            continue;
        }
        for c in ctx.find(K_VID, pid, is_sapjoy_collection) {
            let Some(mut d) = ctx.open(&c) else { continue };
            d.flush();
            if !d.write(&sapjoy_device_info_request(), 500) {
                continue;
            }
            let mut r = Vec::new();
            let mut reading = SapjoyReading::default();
            let end = now_ms() as i64 + 900;
            loop {
                let left = end - now_ms() as i64;
                if left <= 0 {
                    break;
                }
                let n = d.read(&mut r, left.min(200) as u32);
                if n < 0 {
                    break;
                }
                if n < 15 {
                    continue; // state frames are shorter or use another header
                }
                reading = decode_sapjoy_device_info(&r);
                if reading.answered {
                    break;
                }
            }
            if !reading.answered {
                continue;
            }
            let key = identity(&reading.address, pid);
            // Prefer a valid cable reading when the same address answers over both links: only
            // add when this batch has not already reported the key.
            let duplicate = ctx.out[first..].iter().any(|o| o.key == key);
            let mut s = DeviceStatus {
                key,
                name: { let p = hid_product(&c); if p.is_empty() { "GameSir controller".into() } else { p } },
                kind: DeviceKind::Gamepad,
                via: if pid == 0x100E { "USB cable" } else { "2.4 GHz receiver" }.into(),
                charging: reading.charging,
                ..Default::default()
            };
            if !reading.charging && reading.percent >= 0 {
                s.percent = reading.percent;
            }
            if duplicate {
                ctx.claim(K_VID, pid);
            } else {
                ctx.add(s, K_VID, pid);
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, HidColl};

    fn coll(pid: u16) -> HidColl {
        HidColl {
            path: format!("test#{pid:04X}"),
            vid: K_VID,
            pid,
            iface: 1,
            caps: crate::hid::HidCaps {
                usage_page: 0xFFA0,
                input_report_byte_length: 64,
                output_report_byte_length: 32,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A GetDeviceInfo reply as the real transport delivers it (report id kept for 0x06).
    fn sapjoy_reply(battery: u8) -> Vec<u8> {
        let mut r = vec![0u8; 15];
        r[0] = 0x06;
        r[1] = 0x0E;
        r[2] = 0x0A;
        r[3] = 0x01;
        r[4] = 0x01;
        r[7..13].copy_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        r[13] = battery;
        r[14] = 0x02;
        r
    }

    #[test]
    fn sapjoy_level_reported() {
        let mut io = MockFactory::new()
            .with_expected_writes(vec![sapjoy_device_info_request()])
            .with_reads(vec![sapjoy_reply(96)]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x100E), &mut io);
        crate::hid::test_seam::with_product("GameSir Nova Pro", || poll_gamesir_sapjoy(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "gamesir:sapjoy:112233445566");
        assert_eq!(ctx.out[0].name, "GameSir Nova Pro");
        assert_eq!(ctx.out[0].percent, 96);
        assert!(!ctx.out[0].charging);
        assert_eq!(ctx.out[0].via, "USB cable");
    }

    #[test]
    fn sapjoy_charging_pad_keeps_no_level() {
        let mut io = MockFactory::new()
            .with_expected_writes(vec![sapjoy_device_info_request()])
            .with_reads(vec![sapjoy_reply(0xFF)]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x103E), &mut io);
        crate::hid::test_seam::with_product("", || poll_gamesir_sapjoy(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "gamesir:sapjoy:112233445566");
        assert_eq!(ctx.out[0].name, "GameSir controller"); // empty product -> fallback name
        assert_eq!(ctx.out[0].percent, -1);
        assert!(ctx.out[0].charging);
        assert_eq!(ctx.out[0].via, "2.4 GHz receiver");
    }

    #[test]
    fn sapjoy_state_frame_only_is_ignored() {
        // A short state frame and nothing else: no device added, nothing claimed.
        let mut io = MockFactory::new()
            .with_expected_writes(vec![sapjoy_device_info_request()])
            .with_reads(vec![vec![0x06, 0x0A, 0x01, 0x00]]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x1050), &mut io);
        poll_gamesir_sapjoy(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.claimed.is_empty());
    }

    #[test]
    fn sapjoy_wrong_report_id_is_ignored() {
        let mut io = MockFactory::new()
            .with_expected_writes(vec![sapjoy_device_info_request()])
            .with_reads(vec![vec![0x05, 0x0E, 0x0A, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 60, 2]]);
        let mut ctx = crate::hid::mock::test_ctx(coll(0x1050), &mut io);
        poll_gamesir_sapjoy(&mut ctx);
        assert!(ctx.out.is_empty());
    }
}
