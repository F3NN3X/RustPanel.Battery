//! AKG N9 Hybrid on its USB-C dongle (0ECB:20D9, Harman vendor id).
//!
//! The dongle is an Airoha part and speaks Airoha's RACE protocol on the vendor collection
//! FF13:0001 (interface 3), wrapped the same way as the Audeze Maxwell:
//!   request:  62-byte output report 06: [06][07][80][05 5A 03 00 D6 0C 00]
//!             = RACE command (05 5A), length 3, id 0x0CD6 (battery), agent 00; byte 1 = the
//!             7 RACE bytes.
//!   answer:   62-byte input report 07: [07][valid length][80] followed by RACE bytes; the rest
//!             of the report is left over from earlier answers. A RACE frame can be split over
//!             several reports. The dongle acknowledges with 05 5B .. D6 0C, then replies
//!             [05 5D 05 00 D6 0C][status 00][agent][percent]. With the headset off there is no
//!             battery reply (only notifications 2C80 / 2CB1).
//! Checked on an AKG N9 Hybrid playing music on the dongle: 05 5D 05 00 D6 0C 00 00 32 = 50%,
//! the level the AKG Headphones app showed at the same time. The dongle also keeps sending other
//! RACE notifications (ids 0901, 2C80, 2C82, 2CB1) that are not needed here.
//! From a user who debugged it on real hardware: queued unsolicited reports 07 are drained
//! (until byte 1 is 0) before the query, the valid bytes of each report are put back together,
//! and the 5D reply only counts after its 5B ack; one retry, and a grace period so the reading
//! survives multipoint / Bluetooth source switches. A frame whose length bytes do not match
//! (e.g. 06 08 80 ...) locks the dongle until it is replugged, so the request is built from its
//! RACE bytes and checked before it is sent. Only this single read-only query is sent; no
//! charging flag is known.
//! Protocol: github.com/jeromeof/devicePEQ (airohaRaceHandler.js); port of src/drivers/akg.cpp.
//! (Rust port note: HidIo has no GetInputReport, so report 07 arrives via `read()`; the frame
//! parsers are byte-identical to the C++ PollAkg.)

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidColl, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x0ECB;
const N9_HYBRID_DONGLE: u16 = 0x20D9;
const BATTERY_ID: u16 = 0x0CD6;
const REPORT_LEN: usize = 62;

/// Report 06 carrying one RACE frame: [06][RACE byte count][80][05 5A <len LE16> <payload>].
fn build_request() -> Vec<u8> {
    let payload = [BATTERY_ID as u8, (BATTERY_ID >> 8) as u8, 0x00]; // id, agent
    let mut race = vec![0x05, 0x5A, payload.len() as u8, 0x00];
    race.extend_from_slice(&payload);
    let mut req = vec![0u8; REPORT_LEN];
    req[0] = 0x06;
    req[1] = race.len() as u8;
    req[2] = 0x80;
    req[3..3 + race.len()].copy_from_slice(&race);
    req
}

/// True only for a report 06 whose wrapper count and RACE length agree with each other and the
/// report size.
fn well_formed(req: &[u8]) -> bool {
    if req.len() != REPORT_LEN || req[0] != 0x06 || req[2] != 0x80 {
        return false;
    }
    let n = req[1] as usize;
    if n < 4 || 3 + n > req.len() || req[3] != 0x05 {
        return false;
    }
    let race_len = ((req[5] as u16) | ((req[6] as u16) << 8)) as usize;
    race_len + 4 == n
}

/// RACE frames put back together from the valid bytes of successive reports 07.
struct Stream {
    bytes: Vec<u8>,
    acked: bool,
    level: i32,
}
impl Default for Stream {
    fn default() -> Self {
        // level starts "unknown" (-1), like the C++ Stream; a 5D reply only counts after its 5B ack
        Stream { bytes: Vec::new(), acked: false, level: -1 }
    }
}

impl Stream {
    fn add(&mut self, r: &[u8]) {
        if r.len() < 4 || r[0] != 0x07 || r[1] == 0 {
            return;
        }
        let end = r.len().min(3 + r[1] as usize);
        self.bytes.extend_from_slice(&r[3..end]);
        self.parse();
    }

    fn parse(&mut self) {
        loop {
            if self.bytes.is_empty() {
                return;
            }
            if self.bytes[0] != 0x05 {
                self.bytes.remove(0); // resync on the next frame start
                continue;
            }
            if self.bytes.len() < 4 {
                return;
            }
            let len = ((self.bytes[2] as u16) | ((self.bytes[3] as u16) << 8)) as usize;
            if len > 256 {
                self.bytes.remove(0); // not a frame header
                continue;
            }
            if self.bytes.len() < 4 + len {
                return; // rest of the frame still to come
            }
            let kind = self.bytes[1];
            let id = if len >= 2 {
                u16::from_le_bytes([self.bytes[4], self.bytes[5]])
            } else {
                0
            };
            if id == BATTERY_ID && kind == 0x5B {
                self.acked = true;
            }
            if id == BATTERY_ID
                && kind == 0x5D
                && self.acked
                && len >= 5
                && self.bytes[6] == 0x00
                && self.bytes[8] <= 100
            {
                self.level = self.bytes[8] as i32;
            }
            self.bytes.drain(..4 + len);
        }
    }
}

/// Empties the queue of unsolicited reports 07 (valid length 0 = nothing left). Bounded.
fn drain(d: &mut dyn HidIo) {
    let mut r = Vec::new();
    for _ in 0..32 {
        if d.read(&mut r, 20) < 0 || r.len() < 2 || r[1] == 0 {
            return;
        }
    }
}

/// Drain, write the query, reassemble reports 07 until the 5D battery reply arrives (the reply
/// shows up within ~100 ms while the headset is on; 600 ms window, C++ `Exchange`).
fn exchange(d: &mut dyn HidIo, req: &[u8]) -> i32 {
    drain(d);
    if !d.write(req, 500) {
        return -1;
    }
    let mut s = Stream::default();
    let end = now_ms() + 600;
    let mut r = Vec::new();
    while now_ms() < end {
        if d.read(&mut r, 100) >= 0 {
            s.add(&r);
            if s.level >= 0 {
                return s.level;
            }
        }
    }
    -1
}

fn is_dongle_collection(c: &HidColl) -> bool {
    c.iface == 3 && c.page() == 0xFF13 && c.usage() == 0x0001 && c.in_len() == 62 && c.out_len() == 62
}

pub fn poll_akg(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, N9_HYBRID_DONGLE) {
        return;
    }
    for c in ctx.find(VID, N9_HYBRID_DONGLE, is_dongle_collection) {
        let req = build_request();
        // never send a frame the dongle could choke on
        if !well_formed(&req) || c.out_len() as usize != req.len() {
            continue;
        }
        let Some(mut d) = ctx.open(&c) else { continue };
        let mut level = -1;
        for _ in 0..2 {
            // one retry (C++ `ReadLevel`)
            level = exchange(d.as_mut(), &req);
            if level >= 0 {
                break;
            }
        }
        if level < 0 {
            continue;
        }
        let s = DeviceStatus {
            key: format!("akg:{}", hex4(N9_HYBRID_DONGLE)),
            name: "AKG N9 Hybrid".into(),
            kind: DeviceKind::Headset,
            via: "USB dongle".into(),
            percent: level,
            grace_sec: 600, // multipoint / Bluetooth source switches leave the dongle quiet for a while
            ..Default::default()
        };
        ctx.add(s, VID, N9_HYBRID_DONGLE);
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, HidCaps};

    fn collection() -> HidColl {
        HidColl {
            vid: VID,
            pid: N9_HYBRID_DONGLE,
            iface: 3,
            path: "akg-dongle".into(),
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

    /// Report 07 with `race` valid bytes, padded to the report length.
    fn report(race: &[u8]) -> Vec<u8> {
        let mut r = vec![0x07, race.len() as u8, 0x80];
        r.extend_from_slice(race);
        r.resize(REPORT_LEN, 0);
        r
    }

    fn ack() -> Vec<u8> {
        vec![0x05, 0x5B, 0x03, 0x00, 0xD6, 0x0C, 0x00]
    }

    fn result(pct: u8) -> Vec<u8> {
        vec![0x05, 0x5D, 0x05, 0x00, 0xD6, 0x0C, 0x00, 0x00, pct]
    }

    #[test]
    fn request_is_well_formed() {
        let req = build_request();
        assert_eq!(req.len(), REPORT_LEN);
        assert_eq!(&req[..10], &[0x06, 0x07, 0x80, 0x05, 0x5A, 0x03, 0x00, 0xD6, 0x0C, 0x00]);
        assert!(req[10..].iter().all(|&b| b == 0));
        assert!(well_formed(&req));
        // a frame whose length bytes do not match locks the dongle until it is replugged
        let mut bad = req.clone();
        bad[1] = 8; // wrapper says 8 RACE bytes, the RACE header still says 3
        assert!(!well_formed(&bad));
    }

    #[test]
    fn stream_counts_level_only_after_ack() {
        let mut s = Stream::default();
        s.add(&report(&result(50))); // 5D without the 5B ack: ignored
        assert_eq!(s.level, -1);
        s.add(&report(&ack()));
        assert!(s.acked);
        s.add(&report(&result(50)));
        assert_eq!(s.level, 50);
    }

    #[test]
    fn stream_reassembles_split_frames() {
        let mut s = Stream::default();
        let mut race = ack();
        race.extend_from_slice(&result(68));
        // split the stream in the middle of the second frame
        s.add(&report(&race[..10]));
        assert_eq!(s.level, -1); // ack consumed, result header only half arrived
        s.add(&report(&race[10..]));
        assert_eq!(s.level, 68);
    }

    #[test]
    fn stream_resyncs_on_garbage() {
        let mut s = Stream::default();
        let mut race = vec![0x11, 0x22]; // not a frame start
        race.extend_from_slice(&ack());
        race.extend_from_slice(&result(42));
        s.add(&report(&race));
        assert_eq!(s.level, 42);
    }

    #[test]
    fn akg_driver_test() {
        let mut race = ack();
        race.extend_from_slice(&result(50));
        // drain() reads until a report with valid length 0, so the queue must carry the stale
        // notification, that stop sentinel, and only then the answer to the query.
        let mut io = MockFactory::new()
            .with_reads(vec![
                report(&vec![0x05, 0x2C, 0x03, 0x00, 0x80, 0x2C, 0x00]), // unsolicited notification
                report(&[]), // valid length 0: drain stops here
                report(&race),
            ])
            .with_expected_writes(vec![build_request()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        poll_akg(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "akg:20D9");
        assert_eq!(s.name, "AKG N9 Hybrid");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "USB dongle");
        assert_eq!(s.percent, 50);
        assert_eq!(s.grace_sec, 600);
        assert!(ctx.is_claimed(VID, N9_HYBRID_DONGLE));
    }

    #[test]
    fn akg_no_answer_claims_nothing() {
        let mut io = MockFactory::new().with_expected_writes(vec![build_request(), build_request()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection()];
        poll_akg(&mut ctx);
        // no battery reply (headset off): nothing is listed or claimed, the fallback may report
        assert!(ctx.out.is_empty());
        assert!(ctx.claimed.is_empty());
        assert_eq!(io.writes().len(), 2); // two exchange attempts
    }
}