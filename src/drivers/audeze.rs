//! Audeze Maxwell headsets (VID 3329) on the USB dongle or the USB-C cable.
//!
//! Ported from HaloBattery (github.com/HeyOkay/HaloBattery, providers/audeze.py, MIT; the dongle
//! 4B19 and the cable 4B1A were tested there on hardware), whose packets come from HeadsetControl
//! (lib/devices/audeze_maxwell.hpp). The Xbox dongle 4B18 and the Xbox cable 4B1E were tested with
//! the C++ driver; captured frames and the protocol notes are in docs/audeze_maxwell.md.
//!   Vendor collection FF13:0001. Request: 62-byte output report 06
//!   [06][07][80][05 5A 03 00 D6 0C] (RACE, attribute 0x0CD6); answer: 62-byte input report 07.
//!   The answer is a rolling buffer of recent replies, so it is scanned for the battery marker
//!   D6 0C 00 00 <percent>. Byte 1 of an answer is the length of the new data in it, and 0 means
//!   "nothing new yet" whatever the other bytes hold (HeadsetControl,
//!   lib/devices/audeze_maxwell_device.hpp). The headset answers after 60-120 ms, so three reads
//!   60 ms apart are always made, and while no battery marker has come the dongle is read up to
//!   10 times (about 0.6 s) before this poll gives up.
//! Only the single battery query is sent (HaloBattery measured that to be enough on the dongle and
//! the cable; its 14-packet HeadsetControl initialisation fallback is deliberately left out). With
//! no headset linked the dongle names itself "... Dongle" ("Audeze Maxwell XBOX Dongle" for the
//! Xbox one) and keeps answering with a stale value, so it is not asked then. There is no charging
//! flag: a Maxwell always charges on its USB-C cable, so the cable answering means charging.
//! Stuck dongle: a dongle can stop passing requests to the headset while audio keeps playing; it
//! then answers every request with an empty frame (07 00 80 00 ...) until it is replugged. One
//! such poll is shown as asleep; from the second in a row the dongle is shown with the advice to
//! replug it. Also: a headset reports 0% for a moment right after power-on, so 0% within 90 s of
//! the first sighting is shown as asleep.
//! (Rust port note: HidIo has no GetInputReport, so report 07 arrives via `read()`; the parsers
//! and the read pacing are byte-identical to the C++ PollAudeze.)

use std::cell::RefCell;
use std::collections::HashMap;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x3329;
const READS: i32 = 3; // always made: the answer can arrive a little later; the newest frame counts
const MAX_READS: i32 = 10; // while no battery marker has come
const STUCK_POLLS: i32 = 2; // polls in a row with only empty frames before a dongle counts as stuck

struct Model {
    pid: u16,
    cable: bool,
    name: &'static str,
}

// Cables first: the direct connection wins.
const MODELS: [Model; 6] = [
    Model { pid: 0x4B1A, cable: true, name: "Audeze Maxwell" },
    Model { pid: 0x4B1E, cable: true, name: "Audeze Maxwell" },
    Model { pid: 0x4B19, cable: false, name: "Audeze Maxwell" },
    Model { pid: 0x4B18, cable: false, name: "Audeze Maxwell" },
    Model { pid: 0x4B29, cable: false, name: "Audeze Maxwell 2" },
    Model { pid: 0x4B28, cable: false, name: "Audeze Maxwell 2" },
];

// Per-PID poll memory (the C++ statics): the power-on 0% window and the stuck-dongle counter.
thread_local! {
    static FIRST_SEEN: RefCell<HashMap<u16, u64>> = RefCell::new(HashMap::new());
    static SILENT_POLLS: RefCell<HashMap<u16, i32>> = RefCell::new(HashMap::new());
}

fn forget(pid: u16) {
    FIRST_SEEN.with(|f| {
        f.borrow_mut().remove(&pid);
    });
    SILENT_POLLS.with(|p| {
        p.borrow_mut().remove(&pid);
    });
}

/// The acknowledgement 5B 03 00 D6 0C <status 00> is not a level, although it looks like the
/// marker with 0% when zero padding follows it in a frame of its own; the result is
/// 5D 05 00 D6 0C 00 00 <percent>.
fn is_acknowledgement(b: &[u8], i: usize) -> bool {
    i >= 3 && b[i - 3] == 0x5B && b[i - 2] == 0x03 && b[i - 1] == 0x00
}

/// The battery marker D6 0C 00 00 <percent ≤ 100> in the rolling answer buffer, or -1.
fn find_level(b: &[u8]) -> i32 {
    for i in 0..b.len().saturating_sub(4) {
        if b[i] == 0xD6
            && b[i + 1] == 0x0C
            && b[i + 2] == 0x00
            && b[i + 3] == 0x00
            && b[i + 4] <= 100
            && !is_acknowledgement(b, i)
        {
            return b[i + 4] as i32;
        }
    }
    -1
}

/// Input report 07 whose length byte says it carries nothing new.
fn is_empty_frame(r: &[u8]) -> bool {
    r.len() >= 3 && r[0] == 0x07 && r[1] == 0x00
}

#[derive(Default)]
struct Reading {
    level: i32,
    silent: bool, // the dongle answered, but every frame was empty
}

impl Reading {
    fn new() -> Self {
        Self { level: -1, silent: false }
    }
}

/// Write the query, then read up to MAX_READS reports 60 ms apart (the read timeout replaces the
/// C++ Sleep(60) + GetInputReport pacing); stop early once answered or unreadable.
fn read_level(d: &mut dyn HidIo) -> Reading {
    let mut out = Reading::new();
    let mut req = vec![0u8; 62];
    req[..9].copy_from_slice(&[0x06, 0x07, 0x80, 0x05, 0x5A, 0x03, 0x00, 0xD6, 0x0C]);
    if !d.write(&req, 500) {
        return out;
    }
    let (mut frames, mut empty) = (0, 0);
    let mut r = Vec::new();
    for i in 0..MAX_READS {
        // up to ~0.6 s for a late answer (replaces sending the query twice)
        if i >= READS && (out.level >= 0 || frames == 0) {
            break; // answered, or the dongle cannot be read
        }
        if d.read(&mut r, 60) >= 0 {
            frames += 1;
            if is_empty_frame(&r) {
                empty += 1;
            }
            let l = find_level(&r);
            if l >= 0 {
                out.level = l;
            }
        }
    }
    out.silent = out.level < 0 && frames > 0 && empty == frames;
    out
}

pub fn poll_audeze(ctx: &mut PollContext) {
    for m in &MODELS {
        if ctx.is_claimed(VID, m.pid) {
            continue;
        }
        let colls = ctx.find(VID, m.pid, |c| c.page() == 0xFF13 && c.usage() == 0x0001 && c.in_len() > 0);
        if colls.is_empty() {
            forget(m.pid);
            continue;
        }
        let product = hid_product(&colls[0]);
        if !m.cable && product.to_lowercase().ends_with("dongle") {
            // no headset linked: nothing to read (and the stored value is stale)
            ctx.claim(VID, m.pid);
            forget(m.pid);
            continue;
        }
        let reading = match ctx.open(&colls[0]) {
            Some(mut d) => read_level(d.as_mut()),
            None => Reading::new(), // open failed: report as asleep, like the C++ Reading default
        };
        let silent = SILENT_POLLS.with(|p| {
            let mut p = p.borrow_mut();
            let n = if reading.silent { p.get(&m.pid).copied().unwrap_or(0) + 1 } else { 0 };
            p.insert(m.pid, n);
            n
        });
        let now = now_ms();
        let first = FIRST_SEEN.with(|f| {
            let mut f = f.borrow_mut();
            *f.entry(m.pid).or_insert(now)
        });
        let mut s = DeviceStatus {
            key: "audeze:maxwell".into(), // dongle and cable are one headset
            name: m.name.into(),
            kind: DeviceKind::Headset,
            via: if m.cable { "USB cable" } else { "2.4 GHz dongle" }.into(),
            grace_sec: 300,
            ..Default::default()
        };
        if !m.cable && silent >= STUCK_POLLS {
            // stuck: only a replug brings the answers back
            s.note = "unplug the dongle and plug it back in".into();
        } else if reading.level < 0 || (reading.level == 0 && now - first < 90_000) {
            // no reading yet (or the power-on 0%): keep the last value
            s.asleep = true;
        } else {
            s.percent = reading.level;
            s.charging = m.cable; // a Maxwell always charges on its USB-C cable
        }
        ctx.add(s, VID, m.pid);
        for o in &MODELS {
            ctx.claim(VID, o.pid); // one entry for the headset
        }
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, test_seam, HidCaps, HidColl};

    fn collection(pid: u16) -> HidColl {
        HidColl {
            vid: VID,
            pid,
            iface: 0,
            path: "audeze-dongle".into(),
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

    fn request() -> Vec<u8> {
        let mut req = vec![0u8; 62];
        req[..9].copy_from_slice(&[0x06, 0x07, 0x80, 0x05, 0x5A, 0x03, 0x00, 0xD6, 0x0C]);
        req
    }

    /// Report 07 with `valid` new bytes (the C++ tests' captured-frame shape).
    fn report(valid: &[u8]) -> Vec<u8> {
        let mut r = vec![0x07, valid.len() as u8, 0x80];
        r.extend_from_slice(valid);
        r.resize(62, 0);
        r
    }

    #[test]
    fn find_level_skips_acknowledgement() {
        // the ack frame alone with zero padding looks like the marker with 0%
        assert_eq!(find_level(&[0x05, 0x5B, 0x03, 0x00, 0xD6, 0x0C, 0x00, 0x00, 0x00]), -1);
        // the result frame 5D 05 00 D6 0C 00 00 44 = 68%
        assert_eq!(find_level(&[0x05, 0x5D, 0x05, 0x00, 0xD6, 0x0C, 0x00, 0x00, 0x44]), 68);
        // a marker above 100 is not a level
        assert_eq!(find_level(&[0x00, 0xD6, 0x0C, 0x00, 0x00, 0xFF]), -1);
    }

    #[test]
    fn find_level_on_captured_xbox_frame() {
        // what an Xbox dongle (3329:4B18) sent while the driver was tested on it: acknowledgement
        // and result in one frame, 0x44 = 68%.
        let valid = [
            0x05, 0x5B, 0x03, 0x00, 0xD6, 0x0C, 0x00, 0x05, 0x5D, 0x05, 0x00, 0xD6, 0x0C, 0x00, 0x00, 0x44,
        ];
        assert_eq!(find_level(&report(&valid)), 68);
        assert!(is_empty_frame(&report(&[])));
        assert!(!is_empty_frame(&report(&valid)));
    }

    #[test]
    fn audeze_dongle_driver_test() {
        let mut io = MockFactory::new()
            .with_reads(vec![report(&[
                0x05, 0x5B, 0x03, 0x00, 0xD6, 0x0C, 0x00, 0x05, 0x5D, 0x05, 0x00, 0xD6, 0x0C, 0x00, 0x00, 0x44,
            ])])
            .with_expected_writes(vec![request()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x4B19)];
        poll_audeze(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "audeze:maxwell");
        assert_eq!(s.name, "Audeze Maxwell");
        assert_eq!(s.via, "2.4 GHz dongle");
        assert_eq!(s.percent, 68);
        assert!(!s.charging);
        assert_eq!(s.grace_sec, 300);
        // one entry for the headset: every model pid is claimed
        for pid in [0x4B1Au16, 0x4B1E, 0x4B19, 0x4B18, 0x4B29, 0x4B28] {
            assert!(ctx.is_claimed(VID, pid), "pid {pid:04X} not claimed");
        }
    }

    #[test]
    fn audeze_cable_charges() {
        let mut io = MockFactory::new()
            .with_reads(vec![report(&[0x05, 0x5D, 0x05, 0x00, 0xD6, 0x0C, 0x00, 0x00, 0x32])])
            .with_expected_writes(vec![request()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x4B1A)];
        poll_audeze(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].via, "USB cable");
        assert_eq!(ctx.out[0].percent, 50);
        assert!(ctx.out[0].charging); // the cable answering means charging
    }

    #[test]
    fn audeze_unlinked_dongle_claims_without_reading() {
        let mut io = MockFactory::new();
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x4B19)];
        test_seam::with_product("Audeze Maxwell XBOX Dongle", || poll_audeze(&mut ctx));
        // no headset linked: claimed so the fallback stays quiet, nothing listed, nothing read
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VID, 0x4B19));
        assert!(io.writes().is_empty());
    }

    #[test]
    fn audeze_stuck_dongle_note_after_two_silent_polls() {
        let empty = || report(&[]);
        // first silent poll: shown as asleep (a headset that is just waking up)
        let mut io = MockFactory::new().with_reads(vec![empty(), empty(), empty()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x4B19)];
        poll_audeze(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(ctx.out[0].asleep);
        assert!(ctx.out[0].note.is_empty());
        // second in a row: the replug advice appears
        let mut io = MockFactory::new().with_reads(vec![empty(), empty(), empty()]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x4B19)];
        poll_audeze(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].asleep);
        assert_eq!(ctx.out[0].note, "unplug the dongle and plug it back in");
    }
}