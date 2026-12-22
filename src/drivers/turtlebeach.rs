//! Turtle Beach Stealth 700 Gen 3 headsets (VID 10F5) on the USB transmitter or the headset's
//! own USB cable. Ported from HaloBattery (github.com/HeyOkay/HaloBattery, providers/turtlebeach.py,
//! MIT), whose Stealth 700 Gen 3 path comes from @PaulRichez's reverse engineering of Swarm II
//! (github.com/PaulRichez/halobattery-stealth700, docs/protocol.md, MIT; tested on the Stealth
//! 700X Gen 3 transmitter 10F5:2251, and the headset's cable 10F5:2253 answers the same
//! request). lykosapps/Neap (FINDINGS.md, GPL-3.0; only its findings are used, no code) lists
//! the Stealth 700 PC, PlayStation and Xbox versions in Swarm II's catalogue as the same Airoha
//! chip family, with the same control channel. Port of src/drivers/turtlebeach.cpp.
//!   Vendor collection FF13:0001 on interface 3. Host -> device: 62-byte output report 06,
//!   `06 <len> <RACE bytes>`; device -> host: input report 07 framed `07 <len> 00 <payload>`,
//!   fetched with read() (HidIo has no GetInputReport; the real transport keeps the report ID).
//!   1. RACE 0x9942, enable the chip's CoAP client: 05 5A 02 00 42 99 (what Swarm II sends on
//!      every poll).
//!   2. RACE 0x9902 carrying a CoAP GET /GSI: 05 5A 0A 00 02 99 40 01 00 01 B3 47 53 49.
//!   The answer is a JSON document {"OR":"GSI","KVP":{..., "240":"<percent>", ...}}, split
//!   across reports. Nothing else is sent, and nothing on the headset is changed. Charging is
//!   not reported: key 250 stayed "0" with the cable in on the Stealth 700 Gen 3 (HaloBattery
//!   #211), so it is left out.
//! 10F5:2262 ("Stealth 700PC Gen 3", issue #1413) has the same FF13:0001 62-byte collection on
//! interface 3; it is the PC version of the same headset and is read the same way (untested on
//! hardware). The unconfirmed transmitter 10F5:2250 and the other models of the family (Stealth
//! 600 Gen 3, Atlas Air, Stealth Pro II, which HaloBattery reads with different requests) are
//! not enabled here.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidColl, HidIo, PollContext};
use crate::win::sleep_ms;

const VID: u16 = 0x10F5;

struct Model {
    pid: u16,
    cable: bool,
}

// The transmitters first: the same headset is listed once, through whichever answers first.
const MODELS: [Model; 3] = [
    Model { pid: 0x2251, cable: false }, // Stealth 700X Gen 3 transmitter (tested in HaloBattery)
    Model { pid: 0x2262, cable: false }, // Stealth 700PC Gen 3 transmitter (#1413)
    Model { pid: 0x2253, cable: true },  // the headset on its own USB cable (tested in HaloBattery)
];

fn is_vendor_collection(c: &HidColl) -> bool {
    c.page() == 0xFF13 && c.usage() == 0x0001 && c.in_len() > 0 && c.out_len() > 0
}

/// 62-byte output report 06: [06][RACE byte count][00][RACE bytes], zero padded.
fn send(d: &mut dyn HidIo, race: &[u8]) -> bool {
    let mut buf = vec![0u8; 62];
    buf[0] = 0x06;
    buf[1] = race.len() as u8;
    buf[2] = 0;
    buf[3..3 + race.len()].copy_from_slice(race);
    d.write(&buf, 500)
}

/// Empties up to n queued input reports (results ignored, like the C++ Drain).
fn drain(d: &mut dyn HidIo, n: usize) {
    let mut r = Vec::new();
    for _ in 0..n {
        let _ = d.read(&mut r, 20);
    }
}

/// The newest "240" (battery percent) of a GSI document in the payload stream, or -1.
fn find_level(s: &str) -> i32 {
    if !s.contains("\"GSI\"") {
        return -1;
    }
    let mut level = -1;
    let key = "\"240\":\"";
    let b = s.as_bytes();
    let mut start = 0;
    while let Some(p) = s[start..].find(key) {
        let p = start + p;
        let mut q = p + key.len();
        let (mut v, mut digits) = (0i32, 0);
        while q < b.len() && b[q].is_ascii_digit() && digits < 4 {
            v = v * 10 + (b[q] - b'0') as i32;
            q += 1;
            digits += 1;
        }
        if digits > 0 && q < b.len() && b[q] == b'"' && v <= 100 {
            level = v; // the newest match wins
        }
        start = p + 1;
    }
    level
}

/// Drain, enable the CoAP client, give the chip a moment, drain, GET /GSI, then put the JSON
/// payload back together from up to 30 input reports 30 ms apart; the level is the newest "240"
/// value seen. -1 when nothing usable arrives (headset off, or Swarm II holding the channel).
fn read_level(d: &mut dyn HidIo) -> i32 {
    drain(d, 5);
    if !send(d, &[0x05, 0x5A, 0x02, 0x00, 0x42, 0x99]) {
        return -1; // enable the CoAP client
    }
    sleep_ms(300); // the chip needs a moment after the client is enabled
    drain(d, 5);
    if !send(
        d,
        &[0x05, 0x5A, 0x0A, 0x00, 0x02, 0x99, 0x40, 0x01, 0x00, 0x01, 0xB3, b'G', b'S', b'I'],
    ) {
        return -1;
    }
    let mut payload = String::new();
    let mut r = Vec::new();
    for _ in 0..30 {
        sleep_ms(30);
        if d.read(&mut r, 20) < 0 || r.len() < 3 || r[0] != 0x07 {
            continue;
        }
        let mut n = r[1] as usize;
        if n > r.len() - 3 {
            n = r.len() - 3;
        }
        payload.push_str(&String::from_utf8_lossy(&r[3..3 + n]));
        let level = find_level(&payload);
        if level >= 0 {
            return level;
        }
    }
    -1
}

/// The product string, with the brand prefixed when the dongle does not name it.
fn model_name(c: &HidColl) -> String {
    let product = hid_product(c); // e.g. "Stealth 700X Gen 3"
    if product.is_empty() {
        return "Turtle Beach Stealth 700 Gen 3".into();
    }
    if product.to_lowercase().starts_with("turtle beach") {
        product
    } else {
        format!("Turtle Beach {product}")
    }
}

pub fn poll_turtlebeach(ctx: &mut PollContext) {
    let mut found: Option<(HidColl, &'static Model)> = None;
    let mut level = -1;
    for m in &MODELS {
        if ctx.is_claimed(VID, m.pid) {
            continue;
        }
        let colls = ctx.find(VID, m.pid, is_vendor_collection);
        if colls.is_empty() {
            continue;
        }
        if found.is_none() {
            // keep the first-found as the fallback even when the read fails
            found = Some((colls[0].clone(), m));
        }
        let Some(mut d) = ctx.open(&colls[0]) else { continue };
        level = read_level(d.as_mut());
        if level >= 0 {
            found = Some((colls[0].clone(), m));
            break;
        }
    }
    let Some((coll, model)) = found else { return };
    let mut s = DeviceStatus {
        key: "turtlebeach:stealth700".into(), // transmitter and cable are one headset
        name: model_name(&coll),
        kind: DeviceKind::Headset,
        via: if model.cable { "USB cable" } else { "2.4 GHz transmitter" }.into(),
        grace_sec: 300,
        ..Default::default()
    };
    if level < 0 {
        s.asleep = true; // no record (headset off, or Swarm II holding the channel): keep the last value
    } else {
        s.percent = level;
    }
    ctx.add(s, VID, model.pid);
    for o in &MODELS {
        ctx.claim(VID, o.pid); // one entry for the headset
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, test_seam, HidCaps};

    fn collection(pid: u16) -> HidColl {
        HidColl {
            vid: VID,
            pid,
            iface: 3,
            path: "stealth-700".into(),
            caps: HidCaps {
                usage_page: 0xFF13,
                usage: 0x0001,
                input_report_byte_length: 62,
                output_report_byte_length: 62,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn send_frame(race: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 62];
        buf[0] = 0x06;
        buf[1] = race.len() as u8;
        buf[2] = 0;
        buf[3..3 + race.len()].copy_from_slice(race);
        buf
    }

    /// Input report 07 carrying `payload` as the GSI JSON bytes.
    fn gsi_report(payload: &str) -> Vec<u8> {
        let mut r = vec![0x07, payload.len() as u8, 0x00];
        r.extend_from_slice(payload.as_bytes());
        r
    }

    #[test]
    fn find_level_scans_json_stream() {
        assert_eq!(find_level(r#"{"OR":"GSI","KVP":{"240":"68","250":"0"}}"#), 68);
        // without the GSI marker nothing counts
        assert_eq!(find_level(r#"{"OR":"OTHER","KVP":{"240":"68"}}"#), -1);
        // the newest match wins
        assert_eq!(
            find_level(r#"{"240":"40"}{"OR":"GSI","240":"68"}"#),
            68
        );
        // a value above 100 is not a level
        assert_eq!(find_level(r#"{"OR":"GSI","240":"128"}"#), -1);
        // a split stream only counts once the value is complete
        assert_eq!(find_level(r#"{"OR":"GSI","KVP":{"240":""#), -1);
        assert_eq!(find_level(r#"{"OR":"GSI","KVP":{"240":"6"#), -1); // no closing quote yet
        assert_eq!(find_level(r#"{"OR":"GSI","KVP":{"240":"68""#), 68);
    }

    #[test]
    fn turtlebeach_transmitter_driver_test() {
        // each drain window (before and after the CoAP enable) eats its own filler reports; the
        // GSI answer must survive both so it arrives in the read loop
        let filler = || vec![0u8; 62];
        let fillers = || vec![filler(), filler(), filler(), filler(), filler()];
        let mut io = MockFactory::new()
            .with_reads(
                [
                    fillers(),
                    fillers(),
                    vec![gsi_report(r#"{"OR":"GSI","KVP":{"240":"68","250":"0"}}"#)],
                ]
                .concat(),
            )
            .with_expected_writes(vec![
                send_frame(&[0x05, 0x5A, 0x02, 0x00, 0x42, 0x99]),
                send_frame(&[0x05, 0x5A, 0x0A, 0x00, 0x02, 0x99, 0x40, 0x01, 0x00, 0x01, 0xB3, b'G', b'S', b'I']),
            ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x2251)];
        test_seam::with_product("Stealth 700X Gen 3", || poll_turtlebeach(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "turtlebeach:stealth700");
        assert_eq!(s.name, "Turtle Beach Stealth 700X Gen 3"); // brand prefixed
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz transmitter");
        assert_eq!(s.percent, 68);
        assert!(!s.asleep);
        assert_eq!(s.grace_sec, 300);
        // one entry for the headset: every model pid is claimed
        for pid in [0x2251u16, 0x2262, 0x2253] {
            assert!(ctx.is_claimed(VID, pid), "pid {pid:04X} not claimed");
        }
    }

    #[test]
    fn turtlebeach_cable_fallback_when_silent() {
        // the cable answers nothing: the first-found model is kept, listed as asleep
        let mut io = MockFactory::new().with_expected_writes(vec![
            send_frame(&[0x05, 0x5A, 0x02, 0x00, 0x42, 0x99]),
            send_frame(&[0x05, 0x5A, 0x0A, 0x00, 0x02, 0x99, 0x40, 0x01, 0x00, 0x01, 0xB3, b'G', b'S', b'I']),
        ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x2253)];
        test_seam::with_product("", || poll_turtlebeach(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.via, "USB cable");
        assert!(s.asleep); // no record: keep the last value
        assert_eq!(s.percent, -1);
        assert_eq!(s.name, "Turtle Beach Stealth 700 Gen 3"); // empty product: the generic name
        assert!(ctx.is_claimed(VID, 0x2253));
    }

    #[test]
    fn turtlebeach_already_braded_name_is_not_prefixed() {
        let mut io = MockFactory::new().with_expected_writes(vec![
            send_frame(&[0x05, 0x5A, 0x02, 0x00, 0x42, 0x99]),
            send_frame(&[0x05, 0x5A, 0x0A, 0x00, 0x02, 0x99, 0x40, 0x01, 0x00, 0x01, 0xB3, b'G', b'S', b'I']),
        ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x2262)];
        test_seam::with_product("turtle beach stealth 700pc", || poll_turtlebeach(&mut ctx));
        assert_eq!(ctx.out[0].name, "turtle beach stealth 700pc"); // starts with the brand: kept
    }
}