//! Protocol pieces shared by several drivers of this batch (the C++ counterparts
//! ble_adverts.{h,cpp}, fastpair.cpp, fastpair_stream.h, event_decoders.h, hidpp_events.h,
//! logitech_events.cpp, sinowealth_receiver.cpp, gamesir_sapjoy_protocol.{h,cpp}).
//!
//! Everything here is free of Win32 so a captured frame can be decoded in a unit test without
//! hardware; the BLE watcher plumbing that feeds the caches lives with the Bluetooth fallback.

use std::collections::HashMap;

use crate::hid::{HidColl, HidIo};
use crate::win::now_ms;

// ---- ble_adverts: Fast Pair battery cache ---------------------------------------------------------

/// One battery split from the latest Fast Pair broadcast (fastpair.cpp `FastPairBattery`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FastPairBattery {
    pub left: i32,
    pub right: i32,
    pub box_: i32,
    pub left_chg: bool,
    pub right_chg: bool,
    pub box_chg: bool,
    pub tick: i64, // now_ms when the advert was heard
}

impl FastPairBattery {
    /// Unknown levels; matches the C++ defaults (-1).
    pub fn unknown() -> Self {
        Self { left: -1, right: -1, box_: -1, ..Default::default() }
    }
}

/// Latest Fast Pair broadcast per Bluetooth address, with the 5-minute freshness rule
/// (fastpair.cpp `g_battery` / `FastPairLookup`).
#[derive(Default)]
pub struct FastPairCache {
    map: HashMap<u64, FastPairBattery>,
}

const FASTPAIR_TTL_MS: i64 = 5 * 60 * 1000;

impl FastPairCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a parsed broadcast; stamps the receive time.
    pub fn record(&mut self, addr: u64, mut b: FastPairBattery) {
        b.tick = now_ms() as i64;
        self.map.insert(addr, b);
    }

    /// The latest broadcast of this address, if heard within the last 5 minutes.
    pub fn lookup(&self, addr: u64, now: i64) -> Option<FastPairBattery> {
        self.map.get(&addr).filter(|b| now - b.tick < FASTPAIR_TTL_MS).copied()
    }
}

// ---- fastpair.cpp: service-data parse --------------------------------------------------------------

/// One component byte: bit 7 charging, bits 0..6 level 0..100, 0x7F = unknown.
fn fastpair_component(b: u8, charging: &mut bool) -> i32 {
    let level = (b & 0x7F) as i32;
    *charging = level <= 100 && (b & 0x80) != 0;
    if level <= 100 { level } else { -1 }
}

/// Google Fast Pair battery fields (service data of 16-bit UUID 0xFE2C, bytes after the UUID):
/// `[0]` version/flags (0x00), then fields with header byte `0bLLLLTTTT`. Battery is type 3 or 4,
/// one byte per component in order left, right, case. Discoverable-mode ads (3-byte model id, no
/// version byte) are rejected. Returns false when nothing usable was found.
///
/// Layout from developers.google.com/nearby/fast-pair/specifications/extensions/batterynotification.
pub fn parse_fastpair_battery(d: &[u8], out: &mut FastPairBattery) -> bool {
    if d.len() < 2 || d[0] != 0x00 {
        return false;
    }
    let mut i = 1usize;
    while i < d.len() {
        let len = (d[i] >> 4) as usize;
        let typ = d[i] & 0x0F;
        if i + 1 + len > d.len() {
            return false;
        }
        if (typ == 3 || typ == 4) && len >= 1 {
            out.left = fastpair_component(d[i + 1], &mut out.left_chg);
            if len >= 2 {
                out.right = fastpair_component(d[i + 2], &mut out.right_chg);
            }
            if len >= 3 {
                out.box_ = fastpair_component(d[i + 3], &mut out.box_chg);
            }
            return out.left >= 0 || out.right >= 0 || out.box_ >= 0;
        }
        i += 1 + len;
    }
    false
}

// ---- fastpair_stream.h: Fast Pair Message Stream framing -------------------------------------------

/// What the device-information events of a Fast Pair message stream said (later ones win).
#[derive(Default)]
pub struct FastPairStreamInfo {
    pub has_model_id: bool,
    pub model_id: u32, // 24-bit Fast Pair model id
    pub has_le_address: bool,
    pub le_address: u64, // 48-bit, aa:bb:.. = 0xaabb.. as Windows' BluetoothLEDevice expects
}

/// Reads every complete message `[group][code][length BE16][data...]` in `data`; group 0x03
/// code 0x01 = model id (3 bytes), code 0x02 = current LE address (6 bytes, MSB first).
/// Returns the number of bytes consumed by complete messages; a trailing partial message is
/// left for the next call. Layout: developers.google.com/nearby/fast-pair/specifications/
/// extensions/messagestream.
pub fn parse_fastpair_stream(data: &[u8], info: &mut FastPairStreamInfo) -> usize {
    let mut pos = 0usize;
    while data.len() - pos >= 4 {
        let len = (data[pos + 2] as usize) << 8 | data[pos + 3] as usize;
        if data.len() - pos - 4 < len {
            break; // incomplete: wait for more bytes
        }
        let p = &data[pos + 4..];
        if data[pos] == 0x03 && data[pos + 1] == 0x01 && len == 3 {
            info.model_id = (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32;
            info.has_model_id = true;
        } else if data[pos] == 0x03 && data[pos + 1] == 0x02 && len == 6 {
            let mut a = 0u64;
            for b in &p[..6] {
                a = a << 8 | *b as u64;
            }
            info.le_address = a;
            info.has_le_address = a != 0;
        }
        pos += 4 + len;
    }
    pos
}

// ---- event_decoders.h: where / what of push events --------------------------------------------------

/// Where a vendor's unsolicited frames arrive (event_decoders.h `EventChannel`). Empty lists match
/// anything.
#[derive(Default)]
pub struct EventChannel {
    pub pids: Vec<u16>,
    pub usages: Vec<u16>,
    /// First byte of the frame; other report ids never reach the decoder.
    pub report_ids: Vec<u8>,
    pub vid: u16,
    pub usage_page: u16,
    pub min_input_len: u16,
}

fn has<T: PartialEq>(list: &[T], v: T) -> bool {
    list.is_empty() || list.contains(&v)
}

impl EventChannel {
    pub fn matches(&self, c: &HidColl) -> bool {
        c.vid == self.vid
            && c.page() == self.usage_page
            && c.in_len() >= self.min_input_len
            && has(&self.pids, c.pid)
            && has(&self.usages, c.usage())
    }

    pub fn accepts(&self, frame: &[u8]) -> bool {
        !frame.is_empty() && has(&self.report_ids, frame[0])
    }
}

/// What a frame says about one device. A field is set only when the frame carries it: a Logitech
/// receiver says "slot 2 is back" (present), a device that pushes its battery fills percent and
/// charging. Any change is reason to poll.
#[derive(Default)]
pub struct DeviceSignal {
    /// Which device on the channel (receiver slot, ...); empty = the only one.
    pub subject: String,
    pub present: Option<bool>,
    pub percent: Option<i32>,
    pub charging: Option<bool>,
    /// For `--events`, e.g. "device 2 connected".
    pub what: String,
}

#[derive(Default)]
struct Known {
    present: Option<bool>,
    percent: Option<i32>,
    charging: Option<bool>,
}

/// Signals are edges, not levels: vendor software asks receivers to re-announce paired devices
/// every few seconds, and battery-pushing devices repeat the same value; only a change is worth a
/// poll (event_decoders.h `SignalEdges`).
#[derive(Default)]
pub struct SignalEdges {
    known: HashMap<String, Known>,
}

fn update<T: PartialEq + Clone>(known: &mut Option<T>, now: &Option<T>) -> bool {
    match now {
        None => false,
        Some(v) if known.as_ref() == Some(v) => false,
        Some(v) => {
            *known = Some(v.clone());
            true
        }
    }
}

impl SignalEdges {
    pub fn new() -> Self {
        Self::default()
    }

    /// `channel` identifies where the signal came from (the collection path). The first word about
    /// a device always counts as a change.
    pub fn is_change(&mut self, channel: &str, s: &DeviceSignal) -> bool {
        let key = format!("{channel}|{}", s.subject);
        // The first word about this device: cannot know it is a repeat.
        let inserted = !self.known.contains_key(&key);
        let entry = self.known.entry(key).or_default();
        let mut changed = inserted;
        changed |= update(&mut entry.present, &s.present);
        changed |= update(&mut entry.percent, &s.percent);
        changed |= update(&mut entry.charging, &s.charging);
        changed
    }
}

// ---- hidpp_events.h / logitech_events.cpp: HID++ receiver notifications ------------------------------

/// Bit 0x000100 of register 0x00 ("wireless"): the receiver only sends device-connection
/// notifications while it is set.
pub const HIDPP_WIRELESS_NOTIFICATIONS: u32 = 0x000100;

/// A recognized HID++ notification (hidpp_events.h `Classify`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidppNotification {
    /// True for the device-connection notification (HID++ 1.0 sub id 0x41).
    pub device_connection: bool,
    /// Device index on the receiver.
    pub index: u8,
    pub link_up: bool,
}

/// n >= 7 and report id 0x10 or 0x11 (hidpp_events.h `IsHidppReport`).
pub fn hidpp_is_report(r: &[u8]) -> bool {
    r.len() >= 7 && (r[0] == 0x10 || r[0] == 0x11)
}

/// Device connection, HID++ 1.0 sub id 0x41, sent by Unifying / Bolt / LIGHTSPEED receivers:
/// `[0x10][device index 1..6][0x41][protocol][flags][wpid lo][wpid hi]`; flags bit 6 set = link
/// not established. 0x41 is not a register-access sub id (0x80..0x83), so a reply to anyone's
/// request can never look like this. Sources: Solaar (hidpp10 notifications), openlogi-hidpp.
pub fn hidpp_classify(r: &[u8]) -> HidppNotification {
    let mut out = HidppNotification { device_connection: false, index: 0, link_up: false };
    if !hidpp_is_report(r) || r[1] < 1 || r[1] > 6 || r[2] != 0x41 {
        return out;
    }
    out.device_connection = true;
    out.index = r[1];
    out.link_up = (r[4] & 0x40) == 0;
    out
}

/// Request for register 0x00 of the receiver itself (index 0xFF): a read, never a write.
pub fn hidpp_notification_flags_request() -> [u8; 7] {
    [0x10, 0xFF, 0x81, 0x00, 0, 0, 0]
}

/// Parses the reply to [`hidpp_notification_flags_request`]. None for any other frame.
pub fn parse_notification_flags(r: &[u8]) -> Option<u32> {
    if !hidpp_is_report(r) || r[1] != 0xFF || r[2] != 0x81 || r[3] != 0x00 {
        return None;
    }
    Some((r[4] as u32) << 16 | (r[5] as u32) << 8 | r[6] as u32)
}

/// The Logitech HID++ event channel (logitech_events.cpp): Unifying / Bolt / LIGHTSPEED
/// receivers, short and long HID++ collections.
pub fn logitech_event_channel() -> EventChannel {
    EventChannel {
        vid: 0x046D,
        usage_page: 0xFF00,
        usages: vec![0x0001, 0x0002],
        report_ids: vec![0x10, 0x11],
        min_input_len: 7,
        ..Default::default()
    }
}

/// Decodes one accepted frame into a device-connection signal, when it is one.
pub fn decode_logitech_signal(r: &[u8]) -> Option<DeviceSignal> {
    let ev = hidpp_classify(r);
    if !ev.device_connection {
        return None;
    }
    let subject = ev.index.to_string();
    Some(DeviceSignal {
        subject: subject.clone(),
        present: Some(ev.link_up),
        what: format!("device {subject} {}", if ev.link_up { "connected" } else { "disconnected" }),
        ..Default::default()
    })
}

// ---- sinowealth_receiver.cpp: the two read queries --------------------------------------------------

/// One feature-report exchange: set `[5][command]` (8 bytes), then get feature 5 and check the
/// echo. Protocol reference: github.com/OpenMouse-Project/mouse-protocol
/// (docs/redragon-m690-pro-testing.md).
pub fn sinowealth_query(d: &mut dyn HidIo, command: u8, reply: &mut Vec<u8>) -> bool {
    let req = [5u8, command, 0, 0, 0, 0, 0, 0];
    if !d.set_feature(&req) {
        return false;
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    d.get_feature(5, reply) && reply.len() == 8 && reply[0] == 5 && reply[1] == command
}

/// The same two read queries the driver sends: 0x80 link, then 0x90 battery. True and fills
/// `percent` when the receiver answered both.
pub fn read_sinowealth_status(d: &mut dyn HidIo, percent: &mut i32) -> bool {
    let mut link = Vec::new();
    let mut battery = Vec::new();
    if !sinowealth_query(d, 0x80, &mut link) || link[2] != 1 {
        return false;
    }
    if !sinowealth_query(d, 0x90, &mut battery) || battery[2] != 0x11 || battery[3] > 100 {
        return false;
    }
    *percent = battery[3] as i32;
    true
}

// ---- gamesir_sapjoy_protocol.{h,cpp}: the SAPJoy "device info" frame ---------------------------------

/// One decoded GetDeviceInfo reply. `answered` is false for anything that is not that reply.
#[derive(Clone, Debug, Default)]
pub struct SapjoyReading {
    pub address: [u8; 6],
    pub answered: bool,
    /// -1 when the reply carries no usable level (charging).
    pub percent: i32,
    pub charging: bool,
    pub device_id: u8,
    pub device_type: u8,
}

/// The complete GetDeviceInfo request frame HidIo::write expects: `[0x07][0x03][0x0A][0x01]`,
/// zero padded to the 32-byte output report length. Frame format (no checksum) from captured
/// traffic of GameSir's own client on a NovaPro / Super Nova (T4NPro), cross-checked with its
/// main.js decoder: host -> pad `[0x07][len][cmd][sub]`, len counts itself and excludes the
/// report id; GetDeviceInfo is cmd 0x0A, sub 0x01.
pub fn sapjoy_device_info_request() -> Vec<u8> {
    let mut req = vec![0u8; 32];
    req[0] = 0x07;
    req[1] = 0x03; // len: report id excluded, counts [1]..[3]
    req[2] = 0x0A; // GetDeviceInfo
    req[3] = 0x01; // sub 0x01
    req
}

/// Decodes one input report (`size` is what read returned, `reply[0]` is the report id). The pad
/// streams other reports (state frames) on the same collection, so every field of the header is
/// filtered, not just the report id. Reply layout: `[0]=06 [1]=len [2]=0A [3]=01 [4]=id
/// [5..6]=firmware [7..12]=MAC [13]=battery [14]=type`; battery 0..100 = percent, 0xFF =
/// charging, >100 (and not 0xFF) is clamped to 100 by the vendor app.
pub fn decode_sapjoy_device_info(reply: &[u8]) -> SapjoyReading {
    let mut r = SapjoyReading { percent: -1, ..Default::default() };
    if reply.len() < 15 || reply[0] != 0x06 || reply[2] != 0x0A || reply[3] != 0x01 {
        return r;
    }
    // [14] is the last byte we read, so a shorter buffer is not a GetDeviceInfo reply.
    let len = reply[1] as usize;
    if len < 14 || len + 1 > reply.len() {
        return r;
    }
    r.answered = true;
    r.address.copy_from_slice(&reply[7..13]);
    r.device_id = reply[4];
    r.device_type = reply[14];
    let battery = reply[13];
    if battery == 0xFF {
        r.charging = true; // no percentage while charging, the caller keeps the last value
    } else {
        r.percent = (battery as i32).min(100); // the vendor app clamps above 100
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- fastpair battery ----

    #[test]
    fn parses_battery_field_left_right_case() {
        // version 0, a 1-byte salt field (header 0x11), then the battery field: header 0x33 =
        // len 3, type 3; L 0xD0 = 80% charging, R 0x37 = 55%, case 0x0C = 12%.
        let d = [0x00, 0x11, 0x00, 0x33, 0xD0, 0x37, 0x0C];
        let mut b = FastPairBattery::unknown();
        assert!(parse_fastpair_battery(&d, &mut b));
        assert_eq!((b.left, b.right, b.box_), (80, 55, 12));
        assert!(b.left_chg && !b.right_chg && !b.box_chg);
    }

    #[test]
    fn unknown_level_byte_is_minus_one() {
        // L 0x7F is out of range: unknown level, not charging (the other two are usable, so
        // the parse still succeeds).
        let d = [0x00, 0x33, 0x7F, 0x50, 0x0A];
        let mut b = FastPairBattery::unknown();
        assert!(parse_fastpair_battery(&d, &mut b));
        assert_eq!(b.left, -1);
        assert!(!b.left_chg);
        assert_eq!(b.right, 80);
    }

    #[test]
    fn discoverable_model_id_ad_is_rejected() {
        // 3-byte model id, no version byte: d[0] != 0x00 shape -> rejected.
        let d = [0xAB, 0xCD, 0xEF];
        let mut b = FastPairBattery::unknown();
        assert!(!parse_fastpair_battery(&d, &mut b));
    }

    #[test]
    fn truncated_field_is_rejected() {
        let d = [0x00, 0x34, 0x50]; // battery field claims len 4 but only 1 byte follows
        let mut b = FastPairBattery::unknown();
        assert!(!parse_fastpair_battery(&d, &mut b));
    }

    // ---- fastpair cache ----

    #[test]
    fn cache_fresh_within_five_minutes() {
        // record() stamps the real clock, so base the lookups on now_ms() too.
        let now = now_ms() as i64;
        let mut c = FastPairCache::new();
        c.record(0xAABBCCDDEEFF, FastPairBattery { left: 90, ..FastPairBattery::unknown() });
        let got = c.lookup(0xAABBCCDDEEFF, now + 4 * 60 * 1000);
        assert_eq!(got.map(|b| b.left), Some(90));
        assert!(c.lookup(0xAABBCCDDEEFF, now + 6 * 60 * 1000).is_none());
    }

    // ---- fastpair stream ----

    #[test]
    fn stream_parses_model_id_and_le_address() {
        let mut buf = vec![0x03, 0x01, 0x00, 0x03, 0x12, 0x34, 0x56];
        buf.extend_from_slice(&[0x03, 0x02, 0x00, 0x06, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        let mut info = FastPairStreamInfo::default();
        let n = parse_fastpair_stream(&buf, &mut info);
        assert_eq!(n, buf.len());
        assert!(info.has_model_id && info.model_id == 0x123456);
        assert!(info.has_le_address && info.le_address == 0xAABBCCDDEEFF);
    }

    #[test]
    fn stream_leaves_partial_message() {
        let mut buf = vec![0x03, 0x01, 0x00, 0x03, 0x12]; // 1 data byte of 3 promised
        let mut info = FastPairStreamInfo::default();
        assert_eq!(parse_fastpair_stream(&buf, &mut info), 0);
        assert!(!info.has_model_id);
        buf.extend_from_slice(&[0x34, 0x56]);
        assert_eq!(parse_fastpair_stream(&buf, &mut info), 7);
        assert_eq!(info.model_id, 0x123456);
    }

    // ---- event channel + signals ----

    #[test]
    fn logitech_channel_matches_hidpp_collection() {
        let ch = logitech_event_channel();
        let mut coll = HidColl::default();
        coll.vid = 0x046D;
        coll.pid = 0xC548;
        coll.caps.usage_page = 0xFF00;
        coll.caps.usage = 0x0002;
        coll.caps.input_report_byte_length = 20;
        assert!(ch.matches(&coll));
        assert!(ch.accepts(&[0x11, 0x02, 0x41, 0x00, 0x00, 0, 0]));
        // A 0x10 register reply also passes the channel (report id 0x10); decode filters it.
        assert!(ch.accepts(&[0x10, 0x20, 0x81, 0, 0, 0, 0]));
        coll.caps.input_report_byte_length = 6;
        assert!(!ch.matches(&coll)); // too short
    }

    #[test]
    fn hidpp_connection_notification_decodes() {
        let ev = hidpp_classify(&[0x10, 0x02, 0x41, 0x00, 0x00, 0x1B, 0x20]);
        assert!(ev.device_connection && ev.index == 2 && ev.link_up);
        let s = decode_logitech_signal(&[0x10, 0x03, 0x41, 0x00, 0x40, 0, 0]).unwrap();
        assert_eq!(s.subject, "3");
        assert_eq!(s.present, Some(false));
        assert_eq!(s.what, "device 3 disconnected");
        assert!(decode_logitech_signal(&[0x10, 0x02, 0x80, 0x00, 0, 0, 0]).is_none()); // a reply
    }

    #[test]
    fn signal_edges_only_report_changes() {
        let mut e = SignalEdges::new();
        let s = DeviceSignal { subject: "2".into(), present: Some(true), ..Default::default() };
        assert!(e.is_change("ch", &s)); // first word
        assert!(!e.is_change("ch", &s)); // repeat
        let s2 = DeviceSignal { subject: "2".into(), present: Some(false), ..Default::default() };
        assert!(e.is_change("ch", &s2)); // edge
        let s3 = DeviceSignal { subject: "3".into(), present: Some(true), ..Default::default() };
        assert!(e.is_change("ch", &s3)); // different device
    }

    #[test]
    fn notification_flags_request_and_reply() {
        assert_eq!(hidpp_notification_flags_request(), [0x10, 0xFF, 0x81, 0x00, 0, 0, 0]);
        assert_eq!(parse_notification_flags(&[0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00]),
                   Some(HIDPP_WIRELESS_NOTIFICATIONS));
        assert_eq!(parse_notification_flags(&[0x10, 0xFF, 0x81, 0x01, 0, 0, 0]), None);
    }

    // ---- sinowealth ----

    #[test]
    fn sapjoy_request_frame() {
        let req = sapjoy_device_info_request();
        assert_eq!(req.len(), 32);
        assert_eq!(&req[..4], &[0x07, 0x03, 0x0A, 0x01]);
        assert!(req[4..].iter().all(|&b| b == 0));
    }

    #[test]
    fn sapjoy_reply_decodes_level_and_address() {
        let mut r = vec![0u8; 64];
        r[0] = 0x06;
        r[1] = 0x0E;
        r[2] = 0x0A;
        r[3] = 0x01;
        r[4] = 0x01;
        r[7..13].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        r[13] = 0x60;
        r[14] = 0x02;
        let d = decode_sapjoy_device_info(&r);
        assert!(d.answered && !d.charging && d.percent == 96);
        assert_eq!(d.address, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        assert_eq!(d.device_type, 0x02);
    }

    #[test]
    fn sapjoy_charging_and_clamp() {
        let mut r = vec![0u8; 64];
        r[0] = 0x06;
        r[1] = 0x0E;
        r[2] = 0x0A;
        r[3] = 0x01;
        r[13] = 0xFF;
        let d = decode_sapjoy_device_info(&r);
        assert!(d.answered && d.charging && d.percent == -1);
        r[13] = 0xC8; // 200, clamped to 100 by the vendor app
        let d = decode_sapjoy_device_info(&r);
        assert!(d.answered && !d.charging && d.percent == 100);
    }

    #[test]
    fn sapjoy_state_frame_is_not_answered() {
        // Short buffer, wrong report id, or wrong cmd/sub all reject.
        assert!(!decode_sapjoy_device_info(&[0x06, 0x0A, 0x01, 0x00]).answered);
        let mut r = vec![0u8; 64];
        r[0] = 0x06;
        r[1] = 0x0E;
        r[2] = 0x0B; // state frame
        r[3] = 0x01;
        assert!(!decode_sapjoy_device_info(&r).answered);
    }
}
