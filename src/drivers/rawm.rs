//! RAWM mice (Leviathan V4, ES21 / ER21 / SA-* / G11 families) and the SADES Dagger on their
//! 2.4 GHz receivers or USB cable (Nordic VID 1915). Protocol: RAWM HUB "Hub Web 2.0" from the
//! RAWM HUB web app (https://www.rawmtech.com/hub.html, hub.miracletek.net/hub/js/library.min.js:
//! send_event_query, send_event_ping, read_event, device_receive_data, parse_cmd,
//! parse_device_info), verified against a Leviathan V4 on the RAWM HS Receiver (1915:2346).
//! The product list is RAWM HUB's device table (www.miracletek.net/game/device.php, used by the
//! web app). Only the requests the RAWM HUB app sends on connect are used: the device-info
//! query and pings. Not covered: Leviathan V4 GT / NYX60 (VID 373E, a different protocol) and
//! the HS keyboards.
//!
//! Transport: 64-byte unnumbered output / input reports on vendor collection FF00:0001.
//!  * Packet byte 0: type (top two bits) | payload size (low six bits). 0x80 = event data,
//!    0x40 = buffer-size (flow control), 0xC0 | n = "extended": next byte is a packet for ESB
//!    channel n (the mouse behind a receiver is channel 0).
//!  * Event data forms a byte stream. Events start with FF FF FF FF (device to host only), then
//!    [cmd | ((len >> 4) & 0xF0), len & 0xFF, body...], where len counts the two header bytes.
//!  * The device only answers while the host keeps sending packets, so the host pings.
//! Commands used here are the ones the app sends on connect: CMD_QUERY (0x01) and CMD_PING
//! (0x0E). CMD_QUERY_RESULT (0x02) carries a JSON object; for mice it has "battery" (percent)
//! and "chr" (1 = charging). CMD_NOTIFY (0x0B) type 0x17 carries [battery, charging] when it
//! changes. The protocol layer (rawm_protocol.h) is folded into this module.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x1915;

const CMD_QUERY: u8 = 0x01;
const CMD_QUERY_RESULT: u8 = 0x02;
const CMD_NOTIFY: u8 = 0x0B;
const CMD_PING: u8 = 0x0E;
const NOTIFY_BATTERY: u8 = 0x17;
const OS_PC: u8 = 0x03;
const NO_CHANNEL: i32 = -1;

fn is_receiver(pid: u16) -> bool {
    matches!(pid, 0x232A | 0x232B | 0x2335 | 0x2336 | 0x233B | 0x233C | 0x2346 | 0x2347 | 0x234B)
}

fn is_mouse(pid: u16) -> bool {
    matches!(pid,
        0x2328 | 0x2329 | 0x232C | 0x232D | 0x232E | 0x232F | 0x2330 | 0x2331 | 0x2332 | 0x2333 |
        0x2334 | 0x2337 | 0x2338 | 0x2339 | 0x233A | 0x233E | 0x233F | 0x2340 | 0x2341 | 0x2343 |
        0x2344 | 0x2348 | 0x2349 | 0x234A | 0x2352)
}

// ---- protocol (rawm_protocol.h) -------------------------------------------------------------------------

/// Output report (with the leading 0 report ID) carrying one event, optionally for an ESB
/// channel.
fn packet(event: &[u8], channel: i32) -> Vec<u8> {
    let mut p = vec![0x00u8];
    if channel >= 0 {
        p.push((0xC0 | (channel as u8 & 0x3F)) as u8);
    }
    p.push(0x80 | (event.len() as u8 & 0x3F));
    p.extend_from_slice(event);
    p
}

/// send_event_query: [CMD_QUERY, len, OS_PC, 0, 0, unix seconds (8 bytes, little endian)].
fn query_event(unix_seconds: u64) -> Vec<u8> {
    let mut e = vec![CMD_QUERY, 0, OS_PC, 0, 0];
    for i in 0..8 {
        e.push((unix_seconds >> (8 * i)) as u8);
    }
    e[1] = e.len() as u8;
    e
}

/// send_event_ping as the app actually transmits it (its sync string collapses to one zero
/// byte).
fn ping_event() -> Vec<u8> {
    vec![CMD_PING, 4, 0, 0]
}

#[derive(Clone)]
struct Status {
    have_info: bool,  // a QUERY_RESULT was parsed
    json: String,     // its JSON text
    percent: i32,     // 0..100 when known
    charging: bool,
}

impl Default for Status {
    fn default() -> Self {
        Self { have_info: false, json: String::new(), percent: -1, charging: false }
    }
}

/// Integer value of "key" in a flat JSON object; None when missing (the strtol semantics of
/// rawm_protocol.h JsonInt).
fn json_int(json: &str, key: &str) -> Option<i64> {
    let k = format!("\"{key}\":");
    let p = json.find(&k)? + k.len();
    let s = &json[p..];
    let mut chars = s.chars().peekable();
    // strtol skips leading whitespace, then an optional sign, then digits.
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() { chars.next(); } else { break; }
    }
    let mut neg = false;
    match chars.peek() {
        Some('-') => { neg = true; chars.next(); }
        Some('+') => { chars.next(); }
        _ => {}
    }
    let mut v: i64 = 0;
    let mut any = false;
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            v = v.saturating_mul(10) + (c as u8 - b'0') as i64;
            any = true;
            chars.next();
        } else {
            break;
        }
    }
    if !any { return None; }
    Some(if neg { -v } else { v })
}

/// String value of "key" in a flat JSON object; empty when missing.
fn json_string(json: &str, key: &str) -> String {
    let k = format!("\"{key}\":\"");
    let Some(p) = json.find(&k) else { return String::new() };
    let p = p + k.len();
    let Some(e) = json[p..].find('"') else { return String::new() };
    json[p..p + e].to_string()
}

/// Reassembles the event stream of one channel and decodes the events of interest.
#[derive(Default)]
struct Stream {
    buf: Vec<u8>,
    st: Status,
}

impl Stream {
    fn append(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
        if self.buf.len() > 8192 {
            let keep = self.buf.len() - 4096;
            self.buf.drain(..keep);
        }
        self.parse();
    }

    fn parse(&mut self) {
        let mut o = 0usize;
        while o + 6 <= self.buf.len() {
            if !(self.buf[o] == 0xFF && self.buf[o + 1] == 0xFF
                && self.buf[o + 2] == 0xFF && self.buf[o + 3] == 0xFF)
            {
                o += 1;
                continue;
            }
            let h = o + 4;
            let cmd = self.buf[h] & 0x0F;
            let len = (((self.buf[h] as usize) << 4) & 0xF00) | self.buf[h + 1] as usize;
            if len < 2 {
                o = h;
                continue;
            }
            if h + len > self.buf.len() {
                break;  // wait for the rest
            }
            let body = self.buf[h + 2..h + len].to_vec();
            let n = len - 2;
            if cmd == CMD_QUERY_RESULT {
                self.on_info(&body);
            } else if cmd == CMD_NOTIFY && n >= 3 && body[0] == NOTIFY_BATTERY && body[1] <= 100 {
                self.st.percent = body[1] as i32;
                self.st.charging = body[2] == 1;
            }
            o = h + len;
        }
        self.buf.drain(..o);
    }

    fn on_info(&mut self, body: &[u8]) {
        let mut s = String::from_utf8_lossy(body).into_owned();
        if let Some(z) = s.find('\0') {
            s.truncate(z);
        }
        if s.is_empty() || !s.starts_with('{') {
            return;
        }
        self.st.have_info = true;
        self.st.json = s.clone();
        if let Some(v) = json_int(&s, "battery") {
            if (0..=100).contains(&v) {
                self.st.percent = v as i32;
            }
        }
        if let Some(v) = json_int(&s, "chr") {
            self.st.charging = v == 1;
        }
    }
}

/// Routes one input report (report ID already stripped) to the receiver stream or a channel
/// stream.
#[derive(Default)]
struct Link {
    direct: Stream,   // the USB device itself (receiver, or a mouse on its cable)
    channel0: Stream, // the mouse behind a receiver
}

impl Link {
    fn feed(&mut self, r: &[u8]) {
        if r.is_empty() {
            return;
        }
        let (stream, r): (&mut Stream, &[u8]) = if (r[0] & 0xC0) == 0xC0 {
            if (r[0] & 0x3F) != 0 {
                return;
            }
            let r = &r[1..];
            if r.is_empty() {
                return;
            }
            (&mut self.channel0, r)
        } else {
            (&mut self.direct, r)
        };
        if (r[0] & 0xC0) != 0x80 {
            return;  // flow control / raw packets
        }
        let mut n = (r[0] & 0x3F) as usize;
        if n > r.len() - 1 {
            n = r.len() - 1;
        }
        stream.append(&r[1..1 + n]);
    }

    fn status_of(&self, channel: i32) -> &Status {
        if channel == NO_CHANNEL {
            &self.direct.st
        } else {
            &self.channel0.st
        }
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn send(d: &mut dyn HidIo, event: &[u8], channel: i32) -> bool {
    d.write(&packet(event, channel), 200)
}

/// Reads every report that arrives within `ms`, never past `deadline`.
fn pump(d: &mut dyn HidIo, link: &mut Link, ms: u64, deadline: u64) {
    let end = (now_ms() + ms).min(deadline);
    loop {
        let now = now_ms();
        if now >= end {
            return;
        }
        let mut r = Vec::new();
        if d.read(&mut r, (end - now) as u32) < 0 {
            return;
        }
        link.feed(&r);
    }
}

/// Asks for the device info of `channel` (or of the USB device itself) and keeps pinging, since
/// the device only returns data while the host sends. Returns once the info JSON is complete.
fn query(d: &mut dyn HidIo, link: &mut Link, channel: i32, deadline: u64) -> Option<Status> {
    if !send(d, &query_event(unix_seconds()), channel) {
        return None;
    }
    while now_ms() < deadline {
        if !send(d, &ping_event(), channel) {
            return None;
        }
        pump(d, link, 80, deadline);
        if link.status_of(channel).have_info {
            return Some(link.status_of(channel).clone());
        }
    }
    None
}

// ---- driver ----------------------------------------------------------------------------------------

pub fn poll_rawm(ctx: &mut PollContext) {
    for (vid, pid) in ctx.products(VID) {
        let receiver = is_receiver(pid);
        if !receiver && !is_mouse(pid) {
            continue;
        }
        for c in ctx.find(vid, pid, |c| {
            c.page() == 0xFF00 && c.usage() == 0x0001 && c.in_len() == 65 && c.out_len() == 65
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            d.flush();
            // Receiver hello (~5 ms), then the mouse's ~550-byte info over ESB (~200 ms on the
            // Leviathan V4). One absolute deadline covers both steps; a sleeping mouse uses all
            // of it.
            let deadline = now_ms() + 1200;
            let mut link = Link::default();
            let mut info = match query(d.as_mut(), &mut link, NO_CHANNEL, deadline) {
                Some(st) => st,
                None => continue,
            };
            if receiver {
                // The receiver must answer first; the mouse behind it is then ESB channel 0.
                match query(d.as_mut(), &mut link, 0, deadline) {
                    Some(st) => info = st,
                    None => {
                        ctx.claim(vid, pid);  // receiver found, mouse off or out of range
                        break;
                    }
                }
            }
            if info.percent < 0 {
                continue;
            }

            let mouse_pid = json_int(&info.json, "pi").unwrap_or(0);
            let mut name = json_string(&info.json, "dn");
            if name.is_empty() {
                name = "wireless mouse".into();
            }
            if !name.contains("RAWM") && !name.contains("SADES") {
                name = format!("RAWM {name}");
            }

            let mut s = DeviceStatus::default();
            s.key = format!(
                "rawm:{}",
                hex4(if mouse_pid > 0 && mouse_pid <= 0xFFFF { mouse_pid as u16 } else { pid })
            );
            s.name = name;
            s.kind = DeviceKind::Mouse;
            s.via = if receiver { "2.4 GHz receiver" } else { "USB cable" }.into();
            s.percent = info.percent;
            s.charging = info.charging;
            // A sleeping mouse stops answering through the receiver (seen on the Leviathan V4);
            // the UI keeps the last reading, dimmed, meanwhile.
            s.grace_sec = 1800;

            // A charging mouse can be reachable through both its cable and the receiver: keep
            // one entry, preferring the cable's charging state.
            match ctx.out.iter_mut().find(|o| o.key == s.key) {
                Some(existing) => {
                    if !receiver {
                        *existing = s;
                    }
                    ctx.claim(vid, pid);
                }
                None => ctx.add(s, vid, pid),
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection(pid: u16) -> HidColl {
        HidColl {
            path: format!("rawm-{pid:04X}"),
            vid: VID,
            pid,
            caps: HidCaps {
                usage_page: 0xFF00,
                usage: 0x0001,
                input_report_byte_length: 65,
                output_report_byte_length: 65,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// One input event packet as the transport delivers it (report ID stripped):
    /// [80 | len][event ...].
    fn pkt(event: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80 | (event.len() as u8 & 0x3F)];
        p.extend_from_slice(event);
        p
    }

    /// One ESB channel-0 input packet: [C0][80 | len][event ...].
    fn pkt_ch0(event: &[u8]) -> Vec<u8> {
        let mut p = vec![0xC0, 0x80 | (event.len() as u8 & 0x3F)];
        p.extend_from_slice(event);
        p
    }

    /// A QUERY_RESULT event as the device sends it: the stream prefix FF FF FF FF, then the
    /// header [cmd | ((len >> 4) & 0xF0), len & 0xFF], then the JSON body.
    fn query_result(json: &str) -> Vec<u8> {
        let body = json.as_bytes();
        let len = body.len() + 2;
        let mut e = vec![0xFF, 0xFF, 0xFF, 0xFF,
            CMD_QUERY_RESULT | ((len >> 4) as u8 & 0xF0), (len & 0xFF) as u8];
        e.extend_from_slice(body);
        e
    }

    /// A CMD_NOTIFY battery event, with the stream prefix.
    fn notify_battery(pct: u8, charging: u8) -> Vec<u8> {
        vec![0xFF, 0xFF, 0xFF, 0xFF, CMD_NOTIFY, 5, NOTIFY_BATTERY, pct, charging]
    }

    #[test]
    fn framing_matches_the_web_app() {
        // send_event_query: cmd, len (13), OS_PC, 0, 0, 8-byte little-endian unix seconds.
        let q = query_event(0x0102030405060708);
        assert_eq!(q[0], CMD_QUERY);
        assert_eq!(q[1], 13);
        assert_eq!(q[2], OS_PC);
        assert_eq!(&q[5..], &[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]);
        assert_eq!(ping_event(), vec![CMD_PING, 4, 0, 0]);
        // Packet: leading 0 report id, type byte 0x80 | size, then the event.
        assert_eq!(packet(&[0x0E, 4, 0, 0], NO_CHANNEL), vec![0x00, 0x84, 0x0E, 4, 0, 0]);
        // Channel 0: extended marker before the event packet (the 2-byte event sizes the
        // type byte: 0x80 | 2).
        assert_eq!(packet(&[0x01, 13], 0), vec![0x00, 0xC0, 0x80 | 2, 0x01, 13]);
    }

    #[test]
    fn json_helpers() {
        let j = r#"{"battery":64,"chr":1,"dn":"Leviathan V4","pi":9030}"#;
        assert_eq!(json_int(j, "battery"), Some(64));
        assert_eq!(json_int(j, "chr"), Some(1));
        assert_eq!(json_int(j, "pi"), Some(9030));
        assert_eq!(json_int(j, "missing"), None);
        assert_eq!(json_string(j, "dn"), "Leviathan V4");
        assert_eq!(json_string(j, "missing"), "");
        // strtol semantics: leading spaces and a sign are accepted, no digits is not.
        assert_eq!(json_int(r#"{"x": -42}"#, "x"), Some(-42));
        assert_eq!(json_int(r#"{"x": "42"}"#, "x"), None);
    }

    #[test]
    fn stream_reassembles_split_events() {
        let mut s = Stream::default();
        let full = query_result(r#"{"battery":80,"chr":0}"#);
        // Feed one byte at a time: nothing decodes until the whole event is there.
        for (i, &b) in full.iter().enumerate() {
            s.append(&[b]);
            if i + 1 < full.len() {
                assert!(!s.st.have_info);
            }
        }
        assert!(s.st.have_info);
        assert_eq!(s.st.percent, 80);
        assert!(!s.st.charging);
        // A notify event updates level and charging without a query result.
        s.append(&pkt(&notify_battery(35, 1)));
        assert_eq!(s.st.percent, 35);
        assert!(s.st.charging);
    }

    #[test]
    fn link_routes_channel_packets() {
        let mut l = Link::default();
        // Direct event (0x80 type byte).
        l.feed(&pkt(&notify_battery(50, 0)));
        assert_eq!(l.direct.st.percent, 50);
        // Extended channel-0 event: C0 marker, then the event packet.
        l.feed(&pkt_ch0(&notify_battery(60, 1)));
        assert_eq!(l.channel0.st.percent, 60);
        // Flow-control and other-type packets are ignored.
        l.feed(&[0x40, 0x02]);  // 0x40 = buffer size
        l.feed(&[0x00]);        // raw packet, top bits 0
        assert_eq!(l.direct.st.percent, 50);
    }

    #[test]
    fn receiver_queries_both_links() {
        // Receiver answers the direct query, the mouse behind it answers on channel 0
        // (extended C0 packet, as the receiver tags forwarded ESB data).
        let mut io = MockFactory::new().with_reads(vec![
            pkt(&query_result(r#"{"dn":"RAWM HS Receiver","battery":100,"chr":0}"#)),
            pkt_ch0(&query_result(r#"{"dn":"RAWM Leviathan V4","battery":64,"chr":1,"pi":9030}"#)),
        ]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0x2346), &mut io);
        poll_rawm(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "rawm:2346");  // "pi" 9030 decimal = 0x2346
        assert_eq!(s.name, "RAWM Leviathan V4");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 64);
        assert!(s.charging);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, 0x2346));
        // Every write is a query or ping packet; the first is the query event.
        let writes = probe.writes();
        assert!(!writes.is_empty());
        assert_eq!(writes[0][1], 0x80 | 13);
        assert_eq!(writes[0][2], CMD_QUERY);
        // The channel-0 query carries the C0 extended marker.
        assert!(writes.iter().any(|w| w.len() > 2 && w[1] == 0xC0));
    }

    #[test]
    fn cable_mouse_uses_the_direct_link_only() {
        // A mouse pid on its cable: one query, no channel-0 step.
        let mut io = MockFactory::new().with_reads(vec![
            pkt(&query_result(r#"{"dn":"ES21","battery":45,"chr":0,"pi":9004}"#)),
        ]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0x2328), &mut io);
        poll_rawm(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "rawm:232C");  // "pi" 9004 decimal = 0x232C
        assert_eq!(s.name, "RAWM ES21");  // brand prefix added
        assert_eq!(s.via, "USB cable");
        assert_eq!(s.percent, 45);
        assert!(!s.charging);
        // No extended (C0) packets: the cable mouse is talked to directly.
        assert!(probe.writes().iter().all(|w| w[1] & 0xC0 == 0x80));
    }

    #[test]
    fn receiver_without_mouse_is_claimed_only() {
        // Receiver answers, the mouse behind it never does: claimed, no device listed.
        let mut io = MockFactory::new().with_reads(vec![
            pkt(&query_result(r#"{"dn":"RAWM HS Receiver"}"#)),
        ]);
        let mut ctx = test_ctx(collection(0x2347), &mut io);
        poll_rawm(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.is_claimed(VID, 0x2347));
    }

    #[test]
    fn silent_device_is_not_listed() {
        let mut io = MockFactory::new();  // no reports at all
        let mut ctx = test_ctx(collection(0x2346), &mut io);
        poll_rawm(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, 0x2346));
    }

    #[test]
    fn duplicate_key_prefers_the_cable_reading() {
        // The same mouse (pi 9010 = 0x2332) seen through its cable and the receiver: one entry,
        // the cable's charging state wins. Products are polled in pid order: the cable mouse
        // 0x2328 first (direct query), then the receiver 0x2346 (direct + channel 0). The mock
        // shares one read queue across handles, so the replies are scripted per written packet:
        // every direct query (cable mouse and receiver alike) is answered with the mouse's own
        // info, and the channel-0 query with the mouse behind the receiver.
        let mut script = std::collections::HashMap::new();
        script.insert(
            (0x00, 0x80 | 13),
            vec![pkt(&query_result(r#"{"dn":"ER21","battery":72,"chr":1,"pi":9010}"#))],
        );
        script.insert(
            (0x00, 0xC0),
            vec![pkt_ch0(&query_result(r#"{"dn":"ER21","battery":70,"chr":0,"pi":9010}"#))],
        );
        let mut io = MockFactory::new().with_script(script);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls.push(collection(0x2346));  // receiver
        ctx.colls.push(collection(0x2328));  // mouse on its cable
        poll_rawm(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "rawm:2332");
        assert_eq!(s.percent, 72);       // the cable reading, not the receiver's 70
        assert!(s.charging);             // the cable's charging state
        assert_eq!(s.via, "USB cable");
        assert!(ctx.is_claimed(VID, 0x2328) && ctx.is_claimed(VID, 0x2346));
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        let mut coll = collection(0x2346);
        coll.caps.input_report_byte_length = 64;  // must be 65/65
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_rawm(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }

    #[test]
    fn other_1915_products_are_not_matched() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(0x9999), &mut io);
        poll_rawm(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
