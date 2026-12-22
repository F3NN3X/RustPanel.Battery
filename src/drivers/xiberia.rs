//! XIBERIA K03S Wireless 7.1, receiver 36F9:C001, FF90:0001 (64-byte reports).
//! Read-only BLK battery command from src/drivers/mchose_v9pro.cpp and MCHOSE M HUB.
//! Hardware lead: https://Rpbattery/issues/528
//! Local K03S capture: 55 65 01 00 ... -> 55 65 2D 02 ... (45%, discharging).
//! The T7 request 55 65 00 00 is echoed unchanged on this receiver: NOT a 0% sample.
//! Match the product string as C001 is also shared by S21/K05S, not tested here.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::now_ms;

const VID: u16 = 0x36F9;
const PID: u16 = 0xC001;
const TIMEOUT_MS: u64 = 1000;

fn is_vendor_collection(c: &crate::hid::HidColl) -> bool {
    c.iface == 0 && c.page() == 0xFF90 && c.usage() == 1 && c.in_len() == 64 && c.out_len() == 64
}

/// Decodes one 64-byte reply into `s`; true when the frame carried a battery answer.
fn parse_battery(r: &[u8], s: &mut DeviceStatus) -> bool {
    if r.len() != 64 || r[0] != 0x55 || r[1] != 0x65 || r[2] > 100 {
        return false;
    }
    if r[3] == 2 {
        s.percent = r[2] as i32;
        s.asleep = false;
        return true;
    }
    // K03S while plugged in: 55 65 34 00 (52), user confirmed charging.
    // State 00 with level 0/1 is ambiguous with the echoed T7/BLK requests: reject it.
    // The charging percentage has not been validated: expose charging, not a fresh level.
    if r[3] == 0 && r[2] > 1 {
        s.charging = true;
        s.asleep = false;
        return true;
    }
    // Reject query echoes and all states not observed on this K03S hardware.
    false
}

pub fn poll_xiberia(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    for c in ctx.find(VID, PID, is_vendor_collection) {
        if crate::hid::hid_product(&c) != "XIBERIA K03S Wireless 7.1" {
            continue;
        }
        let mut s = DeviceStatus::default();
        s.key = "xiberia:k03s:c001".into();
        s.name = "XIBERIA K03S Wireless 7.1".into();
        s.kind = DeviceKind::Headset;
        s.via = "2.4 GHz receiver".into();
        s.asleep = true; // no response is never a fresh battery value
        s.grace_sec = 1800;

        if let Some(mut d) = ctx.open(&c) {
            d.flush();
            let mut request = vec![0u8; 64];
            request[0] = 0x55;
            request[1] = 0x65;
            request[2] = 0x01;
            let deadline = now_ms() + TIMEOUT_MS;
            let mut reply = Vec::new();
            let mut n = d.set_output_and_read(&request, &mut reply, TIMEOUT_MS as u32);
            let mut count = 0;
            while n > 0 && count < 32 {
                if parse_battery(&reply, &mut s) {
                    break;
                }
                let now = now_ms();
                if now >= deadline || count == 31 {
                    break;
                }
                n = d.read(&mut reply, (deadline - now) as u32);
                count += 1;
            }
        }
        ctx.add(s, VID, PID);
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{test_seam, HidCaps, HidColl};

    fn collection() -> HidColl {
        HidColl {
            path: "xiberia-c001".into(),
            vid: VID,
            pid: PID,
            iface: 0,
            caps: HidCaps {
                usage_page: 0xFF90,
                usage: 1,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A 64-byte BLK reply: 55 65 <level> <state>.
    fn frame(level: u8, state: u8) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0x55;
        r[1] = 0x65;
        r[2] = level;
        r[3] = state;
        r
    }

    /// The read-only BLK battery request: 55 65 01 00 ...
    fn request() -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0x55;
        r[1] = 0x65;
        r[2] = 0x01;
        r
    }

    #[test]
    fn discharging_reply_is_listed() {
        // Local K03S capture: 55 65 01 00 (request) -> 55 65 2D 02 (45%, discharging).
        let mut io = MockFactory::new()
            .with_expected_writes(vec![request()])
            .with_reads(vec![frame(0x2D, 2)]);
        let mut ctx = test_ctx(collection(), &mut io);
        test_seam::with_product("XIBERIA K03S Wireless 7.1", || poll_xiberia(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "xiberia:k03s:c001");
        assert_eq!(s.name, "XIBERIA K03S Wireless 7.1");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 45);
        assert!(!s.asleep && !s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, PID));
    }

    #[test]
    fn charging_state_exposes_charging_not_a_level() {
        // K03S while plugged in: 55 65 34 00 (52), user confirmed charging. The charging
        // percentage has not been validated, so only the flag is exposed.
        let mut io = MockFactory::new().with_reads(vec![frame(52, 0)]);
        let mut ctx = test_ctx(collection(), &mut io);
        test_seam::with_product("XIBERIA K03S Wireless 7.1", || poll_xiberia(&mut ctx));
        assert!(ctx.out[0].charging);
        assert!(!ctx.out[0].asleep);
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn query_echoes_are_rejected() {
        // The T7 request 55 65 00 00 is echoed unchanged: not a 0% sample. State 0 with
        // level 0/1 is ambiguous with the echo and rejected too.
        for (level, state) in [(0u8, 0u8), (1, 0), (50, 1), (50, 3)] {
            let mut s = DeviceStatus::default();
            assert!(!parse_battery(&frame(level, state), &mut s));
        }
        // Level over 100 is rejected even with a valid state.
        let mut s = DeviceStatus::default();
        assert!(!parse_battery(&frame(101, 2), &mut s));
    }

    #[test]
    fn silent_receiver_is_listed_asleep() {
        // No response is never a fresh battery value: listed asleep with no level.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(), &mut io);
        test_seam::with_product("XIBERIA K03S Wireless 7.1", || poll_xiberia(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert_eq!(ctx.out[0].percent, -1);
        assert!(ctx.is_claimed(VID, PID));
    }

    #[test]
    fn other_products_with_the_same_pid_are_skipped() {
        // C001 is also shared by S21/K05S, not tested here: the product string gates the query.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(), &mut io);
        test_seam::with_product("S21 Wireless", || poll_xiberia(&mut ctx));
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        let mut coll = collection();
        coll.caps.input_report_byte_length = 32; // must be 64 in and out
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_xiberia(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
