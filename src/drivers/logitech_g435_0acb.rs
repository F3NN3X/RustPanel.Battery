//! Logitech G435 (046D:0ACB) on the older LIGHTSPEED dongle.
//!
//! The dongle bridges report 6 to the headset's radio SoC with "PA" commands; the battery is a
//! millivolt reading, converted with the same Li-Po curve as the newer 0ADF dongle. Protocol:
//! github.com/deddroid/logitech-g435-battery (MIT; docs/PROTOCOL.md, src/device.rs), from endes'
//! "USB HID down the rabbit hole" write-up. Also github.com/minchiki/g435-hub (MIT;
//! docs/battery.md), whose rules this port follows for the charging inference.
//!
//! Every read runs in a short session: enter the bridge (06 01 03, ACK 06 5A), drain stale
//! feature reports, ask GetConnect (0x0E / 0xE3 — 0 means the headset is off), then GET_BATTERY
//! (category 0x06, `00 31`, reply carries mV). An implausible mV means remote mode 0 (the dongle
//! answered for itself): route SetMode (0x0E / 0xE1 01) to the headset and ask once more. The
//! session always leaves the bridge (06 08 03) — the audio is stopped until then.
//!
//! The dongle reports no charging state, so charging is inferred from a rising voltage
//! (ChargeInference, minchiki's rules) and shown as such; the voltage reads high while charging.
//!
//! Reads are rare (each stops the dongle's audio and microphone for about 0.6 s), so a Gate paces
//! them: 15 minutes after a success, 5 minutes after a failure, and a newly plugged dongle
//! settles for 15 s first.
//!
//! Simplification: the C++ gates reads on a WASAPI peak-meter sample of the G435's USB audio
//! endpoints (behind the G435ReadDuringAudio device pref). This build does not link Win32_Media,
//! so the poll always reads when the gate is due; Gate and its audio flags stay intact and
//! testable for a build that samples the meters.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{HidColl, HidIo, PollContext};
use crate::win::{now_ms, sleep_ms};

pub const K_VID: u16 = 0x046D;
pub const K_PID: u16 = 0x0ACB;
const K_DEVICE_KEY: &str = "g435:0ACB";
const K_REPORT_ID: u8 = 0x06;
const K_CAT_OTA: u8 = 0x06;
const K_CAT_WIRELESS: u8 = 0x0E;
const K_GET_CONNECT: u8 = 0xE3;
const K_SET_MODE: u8 = 0xE1;
const K_ACK_OK: u8 = 0x5A;
const K_ACK_ALREADY: u8 = 0xFE;
const K_WAITING_FOR_QUIET: &str = "Waiting for a pause in the audio to read the battery";

const K_INTERVAL_MS: u64 = 15 * 60 * 1000; // deddroid's default
const K_RETRY_MS: u64 = 5 * 60 * 1000; // after a failed read; never sooner
const K_SETTLE_MS: u64 = 15 * 1000; // a dongle that just appeared is left alone this long
const K_BUSY_RECHECK_MS: u64 = 30 * 1000; // between checks for a pause in the audio

// ---- pure protocol (logitech_g435_0acb.h) --------------------------------------------------------

/// Bridge messages, sent as output report 6 (zero-padded to the report length by the HID layer).
pub fn enter() -> Vec<u8> { vec![K_REPORT_ID, 0x01, 0x03] }
pub fn leave() -> Vec<u8> { vec![K_REPORT_ID, 0x08, 0x03] }

/// "PA" command for the radio SoC: 50 41 <category> <seq> <length field> <payload...>.
pub fn pa(category: u8, seq: u8, len: u8, payload: &[u8]) -> Vec<u8> {
    let mut cmd = vec![0x50, 0x41, category, seq, len];
    cmd.extend_from_slice(payload);
    cmd
}

/// 06 04 03 <len lo> <len hi> <PA command>: pass a command to the SoC (output-report format,
/// 16-bit length).
pub fn send(pa_cmd: &[u8]) -> Vec<u8> {
    let mut r = vec![K_REPORT_ID, 0x04, 0x03,
                     (pa_cmd.len() & 0xFF) as u8, (pa_cmd.len() >> 8) as u8];
    r.extend_from_slice(pa_cmd);
    r
}

/// Sequence numbers run 1..127.
pub fn next_seq(seq: u8) -> u8 { seq % 127 + 1 }

/// Bridge ACK on the input endpoint: 06 5A (ok) or 06 FE (already in the bootloader). Volume-key
/// reports (other report IDs) are not ACKs. Returns the ACK byte, or -1.
pub fn parse_ack(data: &[u8]) -> i32 {
    if data.len() >= 2 && data[0] == K_REPORT_ID { data[1] as i32 } else { -1 }
}

/// A feature-report read with nothing in it: 06 FF FF ...
pub fn is_empty(data: &[u8]) -> bool { data.len() < 2 || data[1] == 0xFF }

/// Value of a wireless-category "get" reply: 02 00 <cmd> <value>. Returns -1 when absent.
pub fn parse_remote_value(data: &[u8], cmd: u8) -> i32 {
    for i in 0..data.len().saturating_sub(3) {
        if data[i] == 0x02 && data[i + 1] == 0x00 && data[i + 2] == cmd {
            return data[i + 3] as i32;
        }
    }
    -1
}

/// GET_BATTERY reply, whatever value it carries: 07 00 06 <seq|80> 00 <mV lo> <mV hi>.
/// Returns -1 when absent.
pub fn parse_battery_raw(data: &[u8]) -> i32 {
    for i in 0..data.len().saturating_sub(6) {
        if data[i] == 0x07 && data[i + 1] == 0x00 && data[i + 2] == K_CAT_OTA
            && (data[i + 3] & 0x80) != 0 && data[i + 4] == 0x00 {
            return (data[i + 5] as i32) | ((data[i + 6] as i32) << 8);
        }
    }
    -1
}

/// In remote mode 0 the dongle answers GET_BATTERY itself with a small meaningless value
/// (105, 210 seen).
pub fn is_battery_mv(mv: i32) -> bool { (2500..=4600).contains(&mv) }

/// When a read may run. Each read stops the dongle's audio and microphone for about 0.6 s, so
/// reads are rare, a newly plugged dongle settles first, and a failed read is retried only after
/// K_RETRY_MS.
#[derive(Clone, Debug, Default)]
pub struct Gate {
    seen: bool,
    next: u64,
    busy_until: u64,
}

impl Gate {
    /// app_running is false on the app's first poll, when the dongle was presumably plugged in
    /// long ago.
    pub fn seen(&mut self, now: u64, app_running: bool) {
        if self.seen {
            return;
        }
        self.seen = true;
        self.next = if app_running { now + K_SETTLE_MS } else { now };
    }
    pub fn due(&self, now: u64, read_during_audio: bool) -> bool {
        self.seen && now >= self.next && (read_during_audio || !self.waiting_for_audio(now))
    }
    pub fn waiting_for_audio(&self, now: u64) -> bool { now < self.busy_until }
    /// Defer the read while the audio is in use; false when a read may run now.
    pub fn defer_for_audio(&mut self, now: u64, read_during_audio: bool, audio_in_use: bool) -> bool {
        if read_during_audio || !audio_in_use {
            return false;
        }
        self.busy_until = now + K_BUSY_RECHECK_MS;
        true
    }
    pub fn done(&mut self, now: u64, ok: bool) {
        self.next = now + if ok { K_INTERVAL_MS } else { K_RETRY_MS };
        self.busy_until = 0;
    }
}

/// The dongle has no charging signal (neither project found one), so charging is inferred from
/// the voltage, after minchiki's rules: a rise of at least 30 mV between neighbouring readings
/// (at most 2 h apart) starts it, and it holds until the voltage falls more than 15 mV below the
/// highest reading since.
#[derive(Clone, Debug)]
pub struct ChargeInference {
    last_mv: i32,
    last_at: u64,
    charging: bool,
    peak_mv: i32,
}

impl Default for ChargeInference {
    fn default() -> Self {
        // -1 marks "no reading yet", so the first observation is never an increase (C++ lastMv = -1).
        Self { last_mv: -1, last_at: 0, charging: false, peak_mv: 0 }
    }
}

impl ChargeInference {
    pub fn observe(&mut self, mv: i32, now_ms_: u64) -> bool {
        let neighbour = self.last_mv >= 0 && now_ms_.wrapping_sub(self.last_at) <= 2 * 60 * 60 * 1000;
        if !neighbour {
            self.charging = false;
        } else if self.charging {
            self.charging = mv >= self.peak_mv - 15;
        } else if mv - self.last_mv >= 30 {
            self.charging = true;
            self.peak_mv = mv;
        }
        if !self.charging {
            self.peak_mv = 0;
        } else if mv > self.peak_mv {
            self.peak_mv = mv;
        }
        self.last_mv = mv;
        self.last_at = now_ms_;
        self.charging
    }
}

/// Voltage -> % for the G435 Li-Po cell (portyporty's curve, piecewise-linear), duplicated from
/// logitech_g435_0adf where it is private to that module.
fn percent(mv: i32) -> i32 {
    const V: [i32; 16] = [4200, 4150, 4100, 4050, 4000, 3950, 3900, 3850, 3800, 3750, 3700, 3650, 3600, 3550, 3500, 3400];
    const P: [i32; 16] = [100, 95, 90, 85, 80, 75, 70, 62, 55, 45, 35, 25, 15, 10, 5, 0];
    if mv >= V[0] {
        return 100;
    }
    for i in 1..16 {
        if mv >= V[i] {
            return P[i] + ((P[i - 1] - P[i]) * (mv - V[i]) + (V[i - 1] - V[i]) / 2) / (V[i - 1] - V[i]);
        }
    }
    0
}

// ---- the dongle session ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Result {
    Ok,
    Off,
    Failed,
}

/// Waits up to 800 ms for the bridge ACK, skipping volume-key reports.
fn wait_ack(d: &mut dyn HidIo) -> i32 {
    let end = now_ms() + 800;
    let mut r = Vec::new();
    loop {
        let left = end as i64 - now_ms() as i64;
        if left <= 0 {
            return -1;
        }
        if d.read(&mut r, (left.min(100)) as u32) < 0 {
            continue;
        }
        let ack = parse_ack(&r);
        if ack >= 0 {
            return ack;
        }
    }
}

fn bridge(d: &mut dyn HidIo, msg: &[u8]) -> bool {
    d.flush();
    d.write(msg, 0) && wait_ack(d) >= 0
}

struct Session<'a> {
    d: &'a mut dyn HidIo,
    seq: u8,
}

impl Session<'_> {
    /// Sends a PA command and polls GET_FEATURE 6 for up to 1.5 s until `parse` finds its reply
    /// (>= 0).
    fn query<F: Fn(&[u8]) -> i32>(&mut self, cat: u8, len: u8, payload: &[u8], parse: F) -> i32 {
        let pa_cmd = pa(cat, self.seq, len, payload);
        self.seq = next_seq(self.seq);
        if !bridge(self.d, &send(&pa_cmd)) {
            return -1;
        }
        let end = now_ms() + 1500;
        let mut r = Vec::new();
        while now_ms() < end {
            if !self.d.get_feature(K_REPORT_ID, &mut r) {
                return -1;
            }
            if is_empty(&r) {
                sleep_ms(30);
                continue;
            }
            let v = parse(&r);
            if v >= 0 {
                return v;
            }
        }
        -1
    }

    fn battery(&mut self) -> i32 {
        self.query(K_CAT_OTA, 1, &[0x00, 0x31], parse_battery_raw)
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        // Always leave the bootloader: the audio is stopped until then.
        let _ = bridge(self.d, &leave());
    }
}

fn read_millivolts(d: &mut dyn HidIo) -> (Result, i32) {
    d.flush();
    if !d.write(&enter(), 0) {
        return (Result::Failed, -1);
    }
    let mut s = Session { d, seq: 1 }; // from here on, leaving is sent whatever happens
    if wait_ack(&mut *s.d) < 0 {
        return (Result::Failed, -1);
    }
    let mut r = Vec::new();
    for _ in 0..16 {
        if !s.d.get_feature(K_REPORT_ID, &mut r) || is_empty(&r) {
            break;
        }
    }

    let connected = s.query(K_CAT_WIRELESS, 1, &[K_GET_CONNECT], |r| parse_remote_value(r, K_GET_CONNECT));
    if connected == 0 {
        return (Result::Off, -1);
    }

    let mut mv = s.battery();
    if !is_battery_mv(mv) {
        // Remote mode 0: the dongle answered for itself. Route the command to the headset and
        // ask once more (status-only parse).
        s.query(K_CAT_WIRELESS, 2, &[K_SET_MODE, 0x01], |_| 0);
        mv = s.battery();
        if !is_battery_mv(mv) {
            return (Result::Failed, mv);
        }
    }
    (Result::Ok, mv)
}

// ---- the poll -------------------------------------------------------------------------------------

fn is_dongle_collection(c: &HidColl) -> bool {
    c.page() == 0xFFC0 && c.usage() == 0x0001 && c.feat_len() == 64 && c.out_len() >= 64
}

/// Per-dongle state, keyed by HID path (a replugged dongle starts over), like the C++ static map.
#[derive(Default)]
struct Dongle {
    gate: Gate,
    charge: ChargeInference,
    last: DeviceStatus,
    have_last: bool,
}

thread_local! {
    static DONGLES: RefCell<HashMap<String, Dongle>> = RefCell::new(HashMap::new());
    /// The app's first poll has appRunning = false: the dongle was presumably plugged in long ago.
    static POLLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn base_status() -> DeviceStatus {
    DeviceStatus {
        key: K_DEVICE_KEY.into(),
        name: "Logitech G435".into(),
        kind: DeviceKind::Headset,
        via: "2.4 GHz receiver".into(),
        ..Default::default()
    }
}

/// Keep the receiver in the device menu while its first battery read is pending.
fn report_status(ctx: &mut PollContext, path: &str, note_without_reading: &str) {
    let last = DONGLES.with(|ds| {
        ds.borrow()
            .get(path)
            .filter(|dg| dg.have_last)
            .map(|dg| dg.last.clone())
    });
    match last {
        Some(last) => ctx.add(last, K_VID, K_PID),
        None => {
            let mut s = base_status();
            s.note = note_without_reading.into();
            ctx.add(s, K_VID, K_PID);
        }
    }
}

fn gate_done(path: &str, now: u64, ok: bool) {
    DONGLES.with(|ds| {
        if let Some(dg) = ds.borrow_mut().get_mut(path) {
            dg.gate.done(now, ok);
        }
    });
}

pub fn poll_logitech_g435_0acb(ctx: &mut PollContext) {
    let app_running = POLLED.with(|p| {
        let v = p.get();
        p.set(true);
        v
    });
    // The dongle is claimed whenever it is present, so no other driver probes its collections.
    if ctx.is_claimed(K_VID, K_PID) {
        return;
    }
    let present = ctx.colls.iter().any(|c| c.vid == K_VID && c.pid == K_PID);
    let colls = ctx.find(K_VID, K_PID, is_dongle_collection);
    DONGLES.with(|ds| {
        let mut ds = ds.borrow_mut();
        ds.retain(|path, _| colls.iter().any(|c| &c.path == path));
    });
    if !present {
        return;
    }
    ctx.claim(K_VID, K_PID);
    if colls.is_empty() {
        return;
    }

    let c = &colls[0];
    let now = now_ms();
    // Simplification: the poll always reads when the gate is due (no WASAPI sampling, no device
    // pref); Gate keeps both flags for a build that has them.
    let not_due = DONGLES.with(|ds| {
        let mut ds = ds.borrow_mut();
        let dg = ds.entry(c.path.clone()).or_default();
        dg.gate.seen(now, app_running);
        !dg.gate.due(now, true)
    });
    if not_due {
        report_status(ctx, &c.path, "");
        return;
    }

    let Some(mut d) = ctx.open(c) else {
        gate_done(&c.path, now, false);
        report_status(ctx, &c.path, "");
        return;
    };
    let (res, mv) = read_millivolts(&mut *d);
    gate_done(&c.path, now_ms(), res != Result::Failed);
    match res {
        Result::Failed => report_status(ctx, &c.path, ""),
        Result::Off => {
            let mut s = base_status();
            s.connected = false; // dongle present, headset off or out of range
            DONGLES.with(|ds| {
                if let Some(dg) = ds.borrow_mut().get_mut(&c.path) {
                    dg.last = s.clone();
                    dg.have_last = true;
                }
            });
            ctx.add(s, K_VID, K_PID);
        }
        Result::Ok => {
            let mut s = base_status();
            s.millivolts = mv;
            s.percent = percent(mv);
            let charging = DONGLES.with(|ds| {
                match ds.borrow_mut().get_mut(&c.path) {
                    Some(dg) => dg.charge.observe(mv, now),
                    None => false,
                }
            });
            s.charging = charging;
            if charging {
                s.detail = "Charging inferred from a rising battery voltage".into();
            }
            DONGLES.with(|ds| {
                if let Some(dg) = ds.borrow_mut().get_mut(&c.path) {
                    dg.last = s.clone();
                    dg.have_last = true;
                }
            });
            ctx.add(s, K_VID, K_PID);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{test_ctx, MockFactory};
    use crate::hid::HidCaps;

    fn dongle_coll() -> HidColl {
        HidColl {
            path: r"\\?\hid#vid_046d&pid_0acb&col01#7&3b20a1c2&0&0000#{e606870b}".into(),
            vid: K_VID,
            pid: K_PID,
            iface: 1,
            caps: HidCaps {
                usage_page: 0xFFC0,
                usage: 0x0001,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                feature_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn ack() -> Vec<u8> { vec![0x06, 0x5A] }
    fn empty_feature() -> Vec<u8> { vec![0x06, 0xFF, 0xFF] }
    /// The "PA" reply carries `02 00 <cmd> <value>` somewhere in the feature report.
    fn connect_reply(value: u8) -> Vec<u8> { vec![0x06, 0x02, 0x00, K_GET_CONNECT, value] }
    fn battery_reply(mv: u16) -> Vec<u8> {
        vec![0x06, 0x07, 0x00, K_CAT_OTA, 0x81, 0x00, (mv & 0xFF) as u8, (mv >> 8) as u8]
    }

    #[test]
    fn bridge_frames_match_the_protocol_header() {
        assert_eq!(enter(), vec![0x06, 0x01, 0x03]);
        assert_eq!(leave(), vec![0x06, 0x08, 0x03]);
        assert_eq!(pa(K_CAT_OTA, 1, 1, &[0x00, 0x31]), vec![0x50, 0x41, 0x06, 0x01, 0x01, 0x00, 0x31]);
        // 06 04 03 <len lo> <len hi> <PA command>
        assert_eq!(send(&pa(K_CAT_OTA, 2, 1, &[0x00, 0x31])),
                   vec![0x06, 0x04, 0x03, 0x07, 0x00, 0x50, 0x41, 0x06, 0x02, 0x01, 0x00, 0x31]);
        assert_eq!(next_seq(1), 2);
        assert_eq!(next_seq(126), 127);
        assert_eq!(next_seq(127), 1); // sequences run 1..127
    }

    #[test]
    fn parsers_pick_the_right_frames() {
        assert_eq!(parse_ack(&ack()), 0x5A);
        assert_eq!(parse_ack(&[0x06, K_ACK_ALREADY]), K_ACK_ALREADY as i32);
        assert_eq!(parse_ack(&[0x07, 0x5A]), -1); // volume-key reports are not ACKs
        assert_eq!(parse_ack(&[0x06]), -1);

        assert!(is_empty(&empty_feature()));
        assert!(is_empty(&[0x06])); // short buffer
        assert!(!is_empty(&connect_reply(1)));

        assert_eq!(parse_remote_value(&connect_reply(1), K_GET_CONNECT), 1);
        assert_eq!(parse_remote_value(&connect_reply(0), K_GET_CONNECT), 0);
        assert_eq!(parse_remote_value(&connect_reply(1), 0xE1), -1); // wrong command
        assert_eq!(parse_remote_value(&[0x02, 0x00], K_GET_CONNECT), -1); // short

        // 3900 mV = 0x0F3C
        assert_eq!(parse_battery_raw(&battery_reply(3900)), 3900);
        assert_eq!(parse_battery_raw(&[0x07, 0x00, 0x05, 0x81, 0x00, 0x00, 0x0F]), -1); // wrong category
        assert_eq!(parse_battery_raw(&[0x07, 0x00, 0x06, 0x01, 0x00, 0x00, 0x0F]), -1); // seq bit 7 clear
        assert_eq!(parse_battery_raw(&[0x00]), -1);

        assert!(is_battery_mv(2500) && is_battery_mv(4600) && is_battery_mv(3900));
        assert!(!is_battery_mv(2499) && !is_battery_mv(4601) && !is_battery_mv(-1)); // mode-0 junk
    }

    #[test]
    fn gate_paces_reads() {
        let mut g = Gate::default();
        // First poll with the app already running: the dongle settles for 15 s first.
        g.seen(1000, true);
        assert!(!g.due(1000, false));
        assert!(g.due(1000 + K_SETTLE_MS, false));
        // A success waits 15 minutes, a failure 5.
        g.done(20_000, true);
        assert!(!g.due(20_000 + K_INTERVAL_MS - 1, false));
        assert!(g.due(20_000 + K_INTERVAL_MS, false));
        g.done(30_000, false);
        assert!(g.due(30_000 + K_RETRY_MS, false));
        // Deferring for audio blocks reads for 30 s; read_during_audio skips the check.
        let mut g2 = Gate::default();
        g2.seen(0, false);
        assert!(g2.due(0, false)); // first poll, app not running: read now
        assert!(g2.defer_for_audio(1000, false, true));
        assert!(g2.waiting_for_audio(1000));
        assert!(!g2.due(1000, false));
        assert!(g2.due(1000, true)); // read during audio
        assert!(g2.due(1000 + K_BUSY_RECHECK_MS, false));
        assert!(!g2.defer_for_audio(2000, false, false)); // no audio: never defers
    }

    #[test]
    fn charge_inference_follows_minchikis_rules() {
        let mut ci = ChargeInference::default();
        // A rise of at least 30 mV between readings at most 2 h apart starts charging.
        assert!(!ci.observe(3700, 0));
        assert!(ci.observe(3740, 60_000));
        // It holds while the voltage stays within 15 mV of the peak.
        assert!(ci.observe(3726, 120_000));
        assert!(!ci.observe(3700, 180_000)); // fell more than 15 mV below the peak
        // A rise too far apart in time is not a neighbour: no inference.
        let mut ci2 = ChargeInference::default();
        assert!(!ci2.observe(3700, 0));
        assert!(!ci2.observe(3800, 3 * 60 * 60 * 1000));
    }

    #[test]
    fn percent_curve_matches_the_0adf_conversion() {
        assert_eq!(percent(4200), 100);
        assert_eq!(percent(3900), 70);
        assert_eq!(percent(3400), 0);
        assert_eq!(percent(3000), 0); // below the curve's floor
        assert_eq!(percent(5000), 100);
        // Monotonic across the curve: higher voltage, never lower percent.
        let mut prev = -1;
        for mv in (3400..=4200).step_by(10) {
            let p = percent(mv);
            assert!(p >= prev, "percent({mv}) = {p} < {prev}");
            prev = p;
        }
    }

    #[test]
    fn full_session_reads_millivolts_and_leaves() {
        let mut io = MockFactory::new()
            .with_reads(vec![ack(), ack(), ack(), ack()]) // enter ACK, GetConnect ACK, SetMode-free battery ACK, leave ACK
            .with_feature_reads(vec![empty_feature(), connect_reply(1), battery_reply(3900)])
            .with_expected_writes(vec![
                enter(),
                send(&pa(K_CAT_WIRELESS, 1, 1, &[K_GET_CONNECT])),
                send(&pa(K_CAT_OTA, 2, 1, &[0x00, 0x31])),
                leave(), // the session always leaves, whatever happens
            ]);
        let mut ctx = test_ctx(dongle_coll(), &mut io);
        poll_logitech_g435_0acb(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "g435:0ACB");
        assert_eq!(s.name, "Logitech G435");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.millivolts, 3900);
        assert_eq!(s.percent, 70);
        assert!(s.connected);
        assert!(!s.charging); // first reading: no inference yet
        assert!(ctx.is_claimed(K_VID, K_PID));
    }

    #[test]
    fn connect_zero_reports_off() {
        let mut io = MockFactory::new()
            .with_reads(vec![ack(), ack()])
            .with_feature_reads(vec![empty_feature(), connect_reply(0)])
            .with_expected_writes(vec![
                enter(),
                send(&pa(K_CAT_WIRELESS, 1, 1, &[K_GET_CONNECT])),
                leave(),
            ]);
        let mut ctx = test_ctx(dongle_coll(), &mut io);
        poll_logitech_g435_0acb(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert!(!ctx.out[0].connected); // dongle present, headset off or out of range
        assert_eq!(ctx.out[0].percent, -1);
    }

    #[test]
    fn failed_write_still_reports_the_receiver() {
        let mut io = MockFactory::new().with_write_ok(false).with_expected_writes(vec![enter()]);
        let mut ctx = test_ctx(dongle_coll(), &mut io);
        poll_logitech_g435_0acb(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "g435:0ACB");
        assert_eq!(s.percent, -1); // no reading yet, but the receiver stays in the menu
        assert!(ctx.is_claimed(K_VID, K_PID));
    }
}
