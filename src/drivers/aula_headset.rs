//! AULA A7Pro 2.4 GHz receiver (38A6:0001, interface 0, FF90:0001, 64-byte reports).
//!
//! AULA Audio Center 1.0.1.0 sends the read-only battery query 55 65 01, padded with zeros.
//! Reply bytes 2/3 are battery percent and power state: 00 with the cable connected, 02 on
//! battery. At 100% with the cable connected the charge light is off, so 00 identifies external
//! power rather than active charging; report full at 100%. Verified on hardware via interrupt I/O
//! (port of src/drivers/aula_headset.cpp; the C++ test tests/aula_headset_driver_test.cpp covers
//! the same bytes). AULA also uses this VID:PID and collection layout for the A700, so the
//! product string must be exactly "AULA-A7Pro".

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x38A6;
const PID: u16 = 0x0001;
const REPORT: u8 = 0x55;
const BATTERY: u8 = 0x65;
const REPORT_LEN: usize = 64;

fn is_battery_collection(c: &HidColl) -> bool {
    c.iface == 0
        && c.page() == 0xFF90
        && c.usage() == 0x0001
        && c.in_len() == REPORT_LEN as u16
        && c.out_len() == REPORT_LEN as u16
        && c.feat_len() == 0
}

/// Reply bytes: [55][65][percent][power state], the rest zero padding. Power state 00 = external
/// power, 02 = on battery.
fn parse_reply(r: &[u8]) -> Option<(i32, bool)> {
    if r.len() != REPORT_LEN || r[0] != REPORT || r[1] != BATTERY || r[2] > 100
        || (r[3] != 0x00 && r[3] != 0x02)
    {
        return None;
    }
    Some((r[2] as i32, r[3] == 0x00))
}

/// Write the query, then read reports until one parses, within a 750 ms deadline.
fn read_battery(d: &mut dyn HidIo) -> Option<(i32, bool)> {
    d.flush();
    let end = now_ms() + 750;
    if !d.write(&[REPORT, BATTERY, 0x01], 200) {
        return None;
    }
    let mut r = Vec::new();
    loop {
        let now = now_ms();
        if now >= end {
            return None;
        }
        if d.read(&mut r, (end - now) as u32) < 0 {
            return None;
        }
        if let Some(v) = parse_reply(&r) {
            return Some(v);
        }
    }
}

pub fn poll_aula_headset(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    for c in ctx.find(VID, PID, is_battery_collection) {
        // AULA also uses this VID:PID and collection layout for the A700 (upstream issue #3436).
        if hid_product(&c) != "AULA-A7Pro" {
            continue;
        }
        let Some(mut d) = ctx.open(&c) else { continue };
        let Some((percent, external_power)) = read_battery(d.as_mut()) else { continue };
        let s = DeviceStatus {
            key: "aula:a7pro".into(),
            name: "AULA A7Pro".into(),
            kind: DeviceKind::Headset,
            via: "2.4 GHz receiver".into(),
            percent,
            charging: external_power && percent < 100,
            full: if external_power && percent == 100 { 1 } else { 0 },
            ..Default::default()
        };
        ctx.add(s, VID, PID);
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, test_seam, HidCaps};

    fn collection() -> HidColl {
        HidColl {
            vid: VID,
            pid: PID,
            iface: 0,
            path: "aula-a7pro".into(),
            caps: HidCaps {
                usage_page: 0xFF90,
                usage: 0x0001,
                input_report_byte_length: REPORT_LEN as u16,
                output_report_byte_length: REPORT_LEN as u16,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The reply laid out the way the receiver sends it: report bytes, then zero padding.
    fn battery(percent: u8, power_state: u8) -> Vec<u8> {
        let mut r = vec![0u8; REPORT_LEN];
        r[0] = REPORT;
        r[1] = BATTERY;
        r[2] = percent;
        r[3] = power_state;
        r
    }

    #[test]
    fn parse_reply_validates_bytes() {
        assert_eq!(parse_reply(&battery(50, 0x02)), Some((50, false))); // on battery
        assert_eq!(parse_reply(&battery(50, 0x00)), Some((50, true))); // external power
        assert_eq!(parse_reply(&battery(101, 0x02)), None); // percent above 100
        assert_eq!(parse_reply(&battery(50, 0x03)), None); // unknown power state
        let mut bad = battery(50, 0x02);
        bad.resize(63, 0);
        assert_eq!(parse_reply(&bad), None); // wrong report length
    }

    #[test]
    fn aula_headset_driver_test() {
        let mut io = MockFactory::new()
            .with_reads(vec![battery(80, 0x02)])
            .with_expected_writes(vec![vec![REPORT, BATTERY, 0x01]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        test_seam::with_product("AULA-A7Pro", || poll_aula_headset(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "aula:a7pro");
        assert_eq!(s.name, "AULA A7Pro");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 80);
        assert!(!s.charging); // on battery: not charging
        assert_eq!(s.full, 0);
        assert!(ctx.is_claimed(VID, PID));
    }

    #[test]
    fn aula_external_power_reports_charging_and_full() {
        // 80% on external power: charging
        let mut io = MockFactory::new()
            .with_reads(vec![battery(80, 0x00)])
            .with_expected_writes(vec![vec![REPORT, BATTERY, 0x01]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        test_seam::with_product("AULA-A7Pro", || poll_aula_headset(&mut ctx));
        assert!(ctx.out[0].charging);
        assert_eq!(ctx.out[0].full, 0);

        // 100% on external power: the charge light is off, report full instead of charging
        let mut io = MockFactory::new()
            .with_reads(vec![battery(100, 0x00)])
            .with_expected_writes(vec![vec![REPORT, BATTERY, 0x01]]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        test_seam::with_product("AULA-A7Pro", || poll_aula_headset(&mut ctx));
        assert!(!ctx.out[0].charging);
        assert_eq!(ctx.out[0].full, 1);
    }

    #[test]
    fn aula_a700_is_skipped() {
        // the A700 shares the VID:PID and collection layout but not the product string
        let mut io = MockFactory::new().with_reads(vec![battery(80, 0x02)]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        test_seam::with_product("AULA-A700", || poll_aula_headset(&mut ctx));
        assert!(ctx.out.is_empty());
        assert!(io.writes().is_empty());
    }
}