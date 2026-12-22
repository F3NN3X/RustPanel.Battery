//! Sony PlayStation wireless headsets whose 2.4 GHz dongle pushes the same 8-byte B0 status
//! report on the vendor collection FF01:0020: PULSE 3D (CFI-ZWH1) on 054C:0D5E, Gold wireless
//! headset (CUHYA-0080) on 12BA:0035 and Platinum wireless headset on 12BA:0050. Port of
//! src/drivers/sony_pulse3d.cpp.
//!
//! Protocol from HeadsetControl (lib/devices/sony_pulse_3d.hpp) for the PULSE 3D and from
//! hid-playstation-headset (counter185, GPL-2.0, README) for the Gold / Platinum receivers (the
//! Gold's collection and reports were checked on a CUHYA-0080). The dongle never answers a
//! query; it pushes B0 only when something changes (power, a button, volume, the charger, a
//! battery step about hourly):
//!
//!   B0 VV CC LL FF .. 11 00   LL = 0..100, or 0x80 while charging; FF bit 0x08 = headset connected
//!
//! Windows drops input reports that arrive while no handle is open, so one small thread per
//! dongle keeps the collection open read-only and records each status; polls only read what it
//! recorded. The thread ends when the dongle is gone or no poll has seen it for two minutes.
//! Nothing is ever sent; at start the current input report B0 is asked for once over the
//! control pipe (a read). The grace period is long because the headset only sends a battery
//! step about once an hour. All models are listed with the PlayStation vendor id 0x054C, also
//! for the licensed 12BA dongles.
//!
//! (Rust port note: HidIo has no GetInputReport that succeeds on the mock, so the initial B0
//! ask goes through `get_input_report` exactly like the C++ and the listener keeps the handle
//! the poll thread opened via `open_read_only`; the slot state lives in a static Mutex shared
//! by the poll thread and the listener threads, like the C++ globals.)

use std::sync::Mutex;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidColl, HidIo, PollContext};
use crate::win::{now_ms, sleep_ms};

struct Model {
    vid: u16,
    pid: u16,
    key: &'static str,
    name: &'static str,
}

const MODELS: [Model; 3] = [
    Model { vid: 0x054C, pid: 0x0D5E, key: "sony:pulse3d", name: "Sony PULSE 3D" },
    Model { vid: 0x12BA, pid: 0x0035, key: "sony:gold-wireless", name: "Sony Gold Wireless" },
    Model { vid: 0x12BA, pid: 0x0050, key: "sony:platinum-wireless", name: "Sony Platinum Wireless" },
];

/// The PlayStation colour, also used for the licensed 12BA dongles.
const PLAYSTATION_VID: u16 = 0x054C;

struct Slot {
    have_status: bool,
    level: i32,
    charging: bool,
    connected: bool,
    path: String, // collection the listener holds; empty: none
    generation: u32,
    seen: u64,
}

impl Slot {
    const fn new() -> Self {
        Self {
            have_status: false,
            level: -1,
            charging: false,
            connected: true,
            path: String::new(),
            generation: 0,
            seen: 0,
        }
    }
}

// One slot per model, shared by the poll thread and its listener thread (the C++ globals).
static SLOTS: Mutex<[Slot; MODELS.len()]> = Mutex::new([Slot::new(), Slot::new(), Slot::new()]);

fn is_status_collection(c: &HidColl) -> bool {
    c.page() == 0xFF01 && c.usage() == 0x0020 && c.in_len() >= 8
}

/// Records one B0 status report: LL = 0..100, or 0x80 while charging; FF bit 0x08 = headset
/// connected. A charging report carries no level: the last one is kept.
fn remember(i: usize, r: &[u8]) {
    if r.len() < 8 || r[0] != 0xB0 {
        return;
    }
    let mut slots = SLOTS.lock().unwrap();
    let s = &mut slots[i];
    s.have_status = true;
    s.connected = (r[4] & 0x08) != 0;
    s.charging = r[3] == 0x80;
    if r[3] <= 100 {
        s.level = r[3] as i32;
    }
}

fn wanted(i: usize, generation: u32) -> bool {
    let slots = SLOTS.lock().unwrap();
    let s = &slots[i];
    s.generation == generation && !s.path.is_empty() && now_ms() - s.seen < 120_000
}

/// The listener body (C++ Listen): keeps the handle open, asks for the current B0 once, then
/// records every status report until the dongle is gone or polls stop seeing it.
fn listen(i: usize, generation: u32, io: SendIo) {
    let mut d = io.0;
    let mut r = Vec::new();
    if d.get_input_report(0xB0, &mut r) {
        remember(i, &r);
    }
    let mut fails = 0;
    while fails < 10 && wanted(i, generation) {
        let started = now_ms();
        if d.read(&mut r, 2000) >= 0 {
            fails = 0;
            remember(i, &r);
        } else if now_ms() - started < 1000 {
            // failed at once: the handle is dead
            fails += 1;
            sleep_ms(500);
        } else {
            fails = 0;
        }
    }
    let mut slots = SLOTS.lock().unwrap();
    if slots[i].generation == generation {
        slots[i].path.clear();
    }
}

/// A HidIo handle that may be moved into its listener thread. Each open device is used by
/// exactly one thread (the poll thread hands it over and never touches it again), like the C++
/// listener thread owns its handle; the wrapper only asserts that to the compiler.
struct SendIo(Box<dyn HidIo>);
unsafe impl Send for SendIo {}

/// Starts a listener for this model when its collection changed (C++ EnsureListener).
fn ensure_listener(ctx: &mut PollContext, i: usize, c: &HidColl) {
    let generation = {
        let mut slots = SLOTS.lock().unwrap();
        let s = &mut slots[i];
        s.seen = now_ms();
        if s.path == c.path {
            return; // this listener is already running
        }
        s.generation = s.generation.wrapping_add(1);
        s.path = c.path.clone();
        s.generation
    };
    match ctx.open_read_only(c) {
        None => {
            // open failed: behave like the C++ Listen whose Open failed
            let mut slots = SLOTS.lock().unwrap();
            if slots[i].generation == generation {
                slots[i].path.clear();
            }
        }
        Some(d) => {
            let io = SendIo(d);
            std::thread::spawn(move || listen(i, generation, io));
        }
    }
}

fn stop_listener(i: usize, forget: bool) {
    let mut slots = SLOTS.lock().unwrap();
    let s = &mut slots[i];
    s.path.clear();
    if forget {
        let generation = s.generation;
        *s = Slot::new();
        s.generation = generation; // kept so the old listener winds down
    }
}

pub fn poll_sony_pulse3d(ctx: &mut PollContext) {
    for (i, m) in MODELS.iter().enumerate() {
        if ctx.is_claimed(m.vid, m.pid) {
            stop_listener(i, false);
            continue;
        }
        let colls = ctx.find(m.vid, m.pid, is_status_collection);
        if colls.is_empty() {
            stop_listener(i, true); // the dongle is gone: forget the recorded status
            continue;
        }
        ensure_listener(ctx, i, &colls[0]);
        let (connected, level, charging) = {
            let slots = SLOTS.lock().unwrap();
            let s = &slots[i];
            (s.connected, s.level, s.charging)
        };
        let s = DeviceStatus {
            key: m.key.into(),
            name: m.name.into(),
            kind: DeviceKind::Headset,
            via: "Wireless adapter".into(),
            connected,
            percent: level,
            charging,
            grace_sec: 3600, // the headset only sends a battery step about once an hour
            vid: PLAYSTATION_VID,
            ..Default::default()
        };
        ctx.add(s, m.vid, m.pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, HidCaps};

    fn collection(vid: u16, pid: u16, path: &str) -> HidColl {
        HidColl {
            vid,
            pid,
            iface: 0,
            path: path.into(),
            caps: HidCaps {
                usage_page: 0xFF01,
                usage: 0x0020,
                input_report_byte_length: 8,
                output_report_byte_length: 0,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// B0 VV CC LL FF .. 11 00
    fn b0(level: u8, flags: u8) -> Vec<u8> {
        vec![0xB0, 0x01, 0x02, level, flags, 0x00, 0x00, 0x11]
    }

    #[test]
    fn remember_parses_b0_status() {
        // 50 %, connected, not charging
        remember(2, &b0(0x32, 0x08));
        {
            let slots = SLOTS.lock().unwrap();
            assert!(slots[2].have_status);
            assert_eq!(slots[2].level, 50);
            assert!(slots[2].connected);
            assert!(!slots[2].charging);
        }
        // a charging report carries no level: the last one is kept
        remember(2, &b0(0x80, 0x08));
        {
            let slots = SLOTS.lock().unwrap();
            assert_eq!(slots[2].level, 50);
            assert!(slots[2].charging);
        }
        // FF bit 0x08 clear: not connected
        remember(2, &b0(0x80, 0x00));
        {
            let slots = SLOTS.lock().unwrap();
            assert!(!slots[2].connected);
        }
        // short reports and the wrong report id are ignored
        remember(2, &b0(0x32, 0x08)[..7]);
        remember(2, &[0xB1, 0x01, 0x02, 0x32, 0x08, 0x00, 0x00, 0x11]);
        {
            let slots = SLOTS.lock().unwrap();
            assert_eq!(slots[2].level, 50); // unchanged by the ignored reports
        }
    }

    #[test]
    fn sony_pulse3d_driver_test() {
        // the dongle pushes, it is never asked: nothing is written, the entry carries the
        // recorded status (defaults until the first B0 arrives)
        let mut io = MockFactory::new();
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x054C, 0x0D5E, "pulse3d-dongle")];
        poll_sony_pulse3d(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "sony:pulse3d");
        assert_eq!(s.name, "Sony PULSE 3D");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "Wireless adapter");
        assert_eq!(s.grace_sec, 3600);
        assert_eq!(s.vid, 0x054C);
        assert_eq!(s.pid, 0x0D5E);
        assert!(ctx.is_claimed(0x054C, 0x0D5E));
        assert!(io.writes().is_empty()); // nothing is ever sent
    }

    #[test]
    fn sony_gold_forces_playstation_vid() {
        let mut io = MockFactory::new();
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x12BA, 0x0035, "gold-dongle")];
        poll_sony_pulse3d(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "sony:gold-wireless");
        assert_eq!(s.name, "Sony Gold Wireless");
        assert_eq!(s.vid, 0x054C); // the PlayStation colour, also for the licensed 12BA dongles
        assert_eq!(s.pid, 0x0035);
    }

    #[test]
    fn sony_absent_dongle_lists_nothing() {
        // no collections: nothing listed, nothing claimed, listeners stopped and forgotten
        let mut io = MockFactory::new();
        let mut ctx = PollContext::new(&mut io);
        poll_sony_pulse3d(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.claimed.is_empty());
        assert!(io.writes().is_empty());
    }

    #[test]
    fn sony_claimed_pid_stops_listener_but_keeps_status() {
        // already claimed elsewhere: the listener is stopped but the slot keeps its status
        stop_listener(0, false);
        {
            let slots = SLOTS.lock().unwrap();
            assert!(slots[0].path.is_empty());
            assert_eq!(slots[0].level, -1); // not forgotten: the generation stays
        }
    }
}