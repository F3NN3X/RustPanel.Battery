//! Arbiter Studio Akitsu wireless mice on the shared DriverCore vendor id 373E:
//!  * Akitsu (PAW3395):        0009 USB cable, 000A 8K receiver
//!  * Akitsu 3950 (PAW3950):   0038 USB cable, 0039 8K receiver
//!  * Akitsu Medium (PAW3950): 0066 USB cable, 0067 8K receiver (both verified on hardware)
//! Runs before the lamzu driver, which scans all unclaimed 373E products with the same DriverCore
//! query and would otherwise report these mice as "LAMZU wireless mouse".
//! Protocol and model ids from Arbiter Web HUB (webapp.arbiterstudio.com/Config/env-models.json,
//! "IsNewProtocol" getBatPer() in the DriverCore bundle; see also the lamzu and wlmouse ports):
//!   Vendor collection FFFF:0000 (65-byte feature report 0):
//!   SET_FEATURE [00][00][00][02][02][00][83][00 ...], wait ~100 ms, GET_FEATURE report 0 ->
//!   [00][status][..][..][02][..][83][charging][percent] (or without the leading report id byte).
//!   status A1 / A2 = answered, A0 = mouse asleep; charging 1 = on the cable; percent 0 on a receiver
//!   means the mouse is switched off or not linked. Read-only: no settings or mode writes are sent.
//! Port of src/drivers/arbiter.cpp.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};
use crate::win::sleep_ms;

const VID: u16 = 0x373E;

// Cables come before receivers: when both the USB cable and the 8K receiver are plugged in, an
// answering cable claims its paired receiver so the mouse is listed once.
struct Model {
    pid: u16,
    receiver: bool,
    name: &'static str,
    receiver_pid: u16,
}

const MODELS: [Model; 6] = [
    Model { pid: 0x0009, receiver: false, name: "Arbiter Studio Akitsu", receiver_pid: 0x000A },
    Model { pid: 0x0038, receiver: false, name: "Arbiter Studio Akitsu 3950", receiver_pid: 0x0039 },
    Model { pid: 0x0066, receiver: false, name: "Arbiter Studio Akitsu Medium", receiver_pid: 0x0067 },
    Model { pid: 0x000A, receiver: true, name: "Arbiter Studio Akitsu", receiver_pid: 0 },
    Model { pid: 0x0039, receiver: true, name: "Arbiter Studio Akitsu 3950", receiver_pid: 0 },
    Model { pid: 0x0067, receiver: true, name: "Arbiter Studio Akitsu Medium", receiver_pid: 0 },
];

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Reply {
    Battery,
    Asleep,
    None,
}

/// Decodes a GET_FEATURE reply; with or without the leading report id byte.
fn decode(r: &[u8], pct: &mut i32, charging: &mut bool) -> Reply {
    let (status, chg, level);
    if r.len() >= 9 && r[4] == 0x02 && r[6] == 0x83 {
        status = r[1];
        chg = r[7];
        level = r[8];
    } else if r.len() >= 8 && r[3] == 0x02 && r[5] == 0x83 {
        status = r[0];
        chg = r[6];
        level = r[7];
    } else {
        return Reply::None;
    }
    if status == 0xA0 {
        return Reply::Asleep;
    }
    if status != 0xA1 && status != 0xA2 {
        return Reply::None;
    }
    if level > 100 {
        return Reply::None;
    }
    *pct = level as i32;
    *charging = chg == 0x01;
    Reply::Battery
}

fn query(d: &mut dyn HidIo, pct: &mut i32, charging: &mut bool) -> Reply {
    let mut req = vec![0u8; 65]; // [0] = report id 0
    req[3] = 0x02;
    req[4] = 0x02;
    req[6] = 0x83;
    for _attempt in 0..2 {
        if !d.set_feature(&req) {
            return Reply::None;
        }
        for read in 0..3 {
            sleep_ms(if read == 0 { 100 } else { 60 });
            let mut r = Vec::new();
            if !d.get_feature(0x00, &mut r) {
                return Reply::None;
            }
            let rep = decode(&r, pct, charging);
            if rep != Reply::None {
                return rep;
            }
        }
    }
    Reply::None
}

pub fn poll_arbiter(ctx: &mut PollContext) {
    for m in &MODELS {
        if ctx.is_claimed(VID, m.pid) {
            continue;
        }
        let mut colls = ctx.find(VID, m.pid, |c: &HidColl| c.page() == 0xFFFF && c.feat_len() == 65);
        if colls.is_empty() {
            continue;
        }
        // Collections with usage 0 first (std::stable_sort in the C++ original).
        colls.sort_by(|a, b| ((b.usage() == 0) as i32).cmp(&((a.usage() == 0) as i32)));
        let mut handled = false;
        for c in &colls {
            let Some(mut d) = ctx.open_feature_only(c) else { continue };
            let mut pct = -1i32;
            let mut charging = false;
            let rep = query(d.as_mut(), &mut pct, &mut charging);
            if rep == Reply::None {
                continue;
            }
            let mut s = DeviceStatus::default();
            // Share one key between cable and receiver so plugging in the cable updates the existing
            // entry in place instead of leaving the receiver entry dimmed for grace_sec.
            let key_pid = if m.receiver_pid != 0 { m.receiver_pid } else { m.pid };
            s.key = format!("arbiter:{}:{}", hex4(VID), hex4(key_pid));
            s.name = m.name.into();
            s.kind = DeviceKind::Mouse;
            s.via = if m.receiver { "2.4 GHz receiver" } else { "USB cable" }.into();
            if m.receiver || !ctx.find(VID, m.receiver_pid, |col| col.page() == 0xFFFF && col.feat_len() == 65).is_empty() {
                s.grace_sec = 1800;
            }
            if rep == Reply::Asleep {
                s.asleep = true;
            } else {
                s.connected = pct > 0 || !m.receiver; // 0 from a dongle = mouse off or out of range
                if s.connected {
                    s.percent = pct;
                }
                s.charging = charging;
            }
            ctx.add(s, VID, m.pid);
            if m.receiver_pid != 0 {
                ctx.claim(VID, m.receiver_pid);
            }
            handled = true;
            break;
        }
        // Claim present Akitsu hardware even when silent so the lamzu driver does not mislabel it on
        // 373E, and so the app keeps the last reading across sleep via grace_sec.
        if !handled {
            ctx.claim(VID, m.pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidCaps, HidColl};
    use crate::hid::mock::{MockFactory, test_ctx};

    fn coll(pid: u16) -> HidColl {
        HidColl {
            vid: VID, pid, iface: 1, path: format!("arbiter-{pid:04X}"),
            caps: HidCaps { usage_page: 0xFFFF, usage: 0xFFFD,
                feature_report_byte_length: 65, ..Default::default() },
            ..Default::default()
        }
    }

    /// GET_FEATURE reply with the leading report id byte.
    fn reply(status: u8, charging: u8, level: u8) -> Vec<u8> {
        vec![0x00, status, 0, 0, 0x02, 0, 0x83, charging, level]
    }

    #[test]
    fn decode_with_and_without_report_id() {
        let mut pct = -1;
        let mut chg = false;
        assert_eq!(decode(&reply(0xA1, 1, 75), &mut pct, &mut chg), Reply::Battery);
        assert_eq!(pct, 75);
        assert!(chg);
        assert_eq!(decode(&reply(0xA2, 0, 100), &mut pct, &mut chg), Reply::Battery);
        assert_eq!(decode(&reply(0xA0, 0, 0), &mut pct, &mut chg), Reply::Asleep);
        assert_eq!(decode(&reply(0xA3, 0, 50), &mut pct, &mut chg), Reply::None, "unknown status");
        assert_eq!(decode(&reply(0xA1, 0, 101), &mut pct, &mut chg), Reply::None, "level out of range");
        // Without the leading report id byte.
        let bare = vec![0xA1, 0, 0, 0x02, 0, 0x83, 1, 42];
        assert_eq!(decode(&bare, &mut pct, &mut chg), Reply::Battery);
        assert_eq!(pct, 42);
        assert!(chg);
        assert_eq!(decode(&[0xA1, 0, 0, 0x03], &mut pct, &mut chg), Reply::None, "wrong marker bytes");
    }

    #[test]
    fn happy_path_cable() {
        let mut io = MockFactory::new().with_feature_reads(vec![reply(0xA1, 1, 88)]);
        let mut ctx = test_ctx(coll(0x0009), &mut io);
        poll_arbiter(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "arbiter:373E:000A", "cable shares the receiver key");
        assert_eq!(s.name, "Arbiter Studio Akitsu");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "USB cable");
        assert_eq!(s.percent, 88);
        assert!(s.charging);
        assert!(s.connected);
        assert!(ctx.is_claimed(VID, 0x0009));
        assert!(ctx.is_claimed(VID, 0x000A), "paired receiver claimed");
        // The feature request: [00][00][00][02][02][00][83][00 ...]
        let w = &io.writes()[0];
        assert_eq!(w.len(), 65);
        assert_eq!(w[3], 0x02);
        assert_eq!(w[4], 0x02);
        assert_eq!(w[6], 0x83);
    }

    #[test]
    fn receiver_zero_level_is_not_connected() {
        let mut io = MockFactory::new().with_feature_reads(vec![reply(0xA1, 0, 0)]);
        let mut ctx = test_ctx(coll(0x000A), &mut io);
        poll_arbiter(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected, "0 from a dongle = mouse off or out of range");
        assert_eq!(ctx.out[0].percent, -1);
        assert_eq!(ctx.out[0].via, "2.4 GHz receiver");
        assert_eq!(ctx.out[0].grace_sec, 1800);
    }

    #[test]
    fn asleep_mouse() {
        let mut io = MockFactory::new().with_feature_reads(vec![reply(0xA0, 0, 0)]);
        let mut ctx = test_ctx(coll(0x0066), &mut io);
        poll_arbiter(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert_eq!(ctx.out[0].grace_sec, 0, "cable without a present receiver: no grace");
    }

    #[test]
    fn silent_hardware_is_claimed_so_lamzu_does_not_mislabel() {
        let mut io = MockFactory::new().with_open_ok(false); // open fails: no query possible
        let mut ctx = test_ctx(coll(0x0009), &mut io);
        poll_arbiter(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VID, 0x0009));
    }
}