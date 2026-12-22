//! Evision keyboards on the shared 2.4 GHz receiver (320F:5088) or USB cable (320F:5055): the ATK
//! V75X and the VGN / VXE keyboards VGN HUB drives the same way. These ids are shared by many
//! Evision keyboards, so the product name is checked as well and the keyboard is named after it
//! (the receiver's name without "2.4G Dongle").
//!   Output report 04 on FF1C:0092, 31 payload bytes: [04][seq lo][seq hi][1A][00, or 06 for
//!   VGN][00 ...]
//!   Input report 04: [04][seq lo][seq hi][1A][..][00 00][..][percent][state: 0 on battery,
//!   1/2 charging]
//! The reply must echo the request's seq, command and zero bytes 5/6; the receiver is asked at
//! most every 10 minutes (a sleeping keyboard is not woken), the cable on every poll; the cable
//! wins when both are connected. Verified on a Feker Alice80 under the generic receiver name
//! "Wireless Gaming Keyboard" too.
//! Also the ATK Z87 (373B:1012) and ATK V100 (373B:305F) dongles: the same 0x1A frame with 64-byte
//! in/out reports; a sleeping keyboard answers with r[3] == 0xFF there.
//! Protocol: HaloBattery (github.com/HeyOkay/HaloBattery, providers/atk_keyboard.py, MIT), ATK HUB
//! 3.2.29's Evision keyboard driver (keyboard-info.util-*.js), VGN HUB (drive.vgnlab.com.cn,
//! assets/index-*.js, type "weisheng") and myfinder-device-battery (engine/upstream-protocols.md).

use std::cell::RefCell;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hid_product, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x320F;
const RECEIVER: u16 = 0x5088;
const CABLE: u16 = 0x5055;
const RECEIVER_INTERVAL_MS: u64 = 10 * 60 * 1000;

/// A product string this driver recognises on the receiver or the cable; `vgn` = asked the way
/// VGN HUB asks (variant byte 06 instead of 00).
struct Model {
    product: &'static str,
    vgn: bool,
}

const MODELS: [Model; 19] = [
    Model { product: "ATK V75X 2.4G Dongle", vgn: false },
    Model { product: "ATK V75X", vgn: false },
    Model { product: "VGN S99 2.4G Dongle", vgn: true },
    Model { product: "VGN S99", vgn: true },
    Model { product: "VGN V98pro V2 2.4G Dongle", vgn: true },
    Model { product: "VGN V98pro V2", vgn: true },
    Model { product: "VGN V98 PRO 2.4G Dongle", vgn: true },
    Model { product: "VGN V98pro", vgn: true },
    Model { product: "VGN N75 PRO 2.4G Dongle", vgn: true },
    Model { product: "VGN N75 PRO", vgn: true },
    Model { product: "VGN VXE75 V2 2.4G Dongle", vgn: true },
    Model { product: "VGN VXE75 V2", vgn: true },
    Model { product: "VGN VXE75 2.4G Dongle", vgn: true },
    Model { product: "VGN VXE75", vgn: true },
    Model { product: "VXE V87 2.4G Dongle", vgn: true },
    Model { product: "VXE V87", vgn: true },
    Model { product: "VXE V87 RGB", vgn: true },
    // Generic receiver name (Feker Alice80 and others): the same request and reply confirmed there.
    Model { product: "Wireless Gaming Keyboard", vgn: false },
    // Wobkey Rainy 75: the same Evision controller under Wobkey's name, on the cable id
    // (320F:5055) rather than the 36B0 ids the Rainy75 V2 driver expects.
    Model { product: "Rainy 75", vgn: false },
];

/// Case-insensitive match of the receiver's or cable's product string, trailing spaces ignored.
fn find_model(name: &str) -> Option<&'static Model> {
    let name = name.trim_end_matches(' ');
    MODELS.iter().find(|m| name.eq_ignore_ascii_case(m.product))
}

/// The receiver's name without a " 2.4G Dongle" suffix (case-insensitive).
fn keyboard_name(product: &str) -> String {
    const SUFFIX: &str = " 2.4G Dongle";
    if product.len() > SUFFIX.len()
        && product[product.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX)
    {
        product[..product.len() - SUFFIX.len()].to_string()
    } else {
        product.to_string()
    }
}

// Thread-local so unit tests get deterministic sequence numbers; the real poll runs on a single
// worker thread, so the C++ function-static semantics are kept there.
thread_local! {
    /// Shared Evision sequence counter: 1..=0xFFFF, wrapping (C++ `static USHORT seq`).
    static EVOLUTION_SEQ: RefCell<u16> = const { RefCell::new(0) };
    /// (next_ask, last_percent, last_charging) of the receiver/cable path (C++ function statics).
    static EVOLUTION_STATE: RefCell<(u64, i32, bool)> = const { RefCell::new((0, -1, false)) };
    /// Per-Z87-model read cache (C++ `static std::map<USHORT, Cache> caches`).
    static Z87_CACHES: RefCell<Vec<(u16, Z87Cache)>> = const { RefCell::new(Vec::new()) };
}

fn bump_evision_seq() -> u16 {
    EVOLUTION_SEQ.with(|s| {
        let next = *s.borrow() % 0xFFFF + 1;
        *s.borrow_mut() = next;
        next
    })
}

/// Sends the 0x1A battery request over an open collection and waits for the echoed reply, up to
/// 2.5 s (the reference saw it arrive about 1 s after the request).
fn read_battery(d: &mut dyn HidIo, vgn: bool, percent: &mut i32, charging: &mut bool) -> bool {
    let seq = bump_evision_seq();
    d.flush();
    let mut req = vec![0u8; 32];
    req[0] = 0x04;
    req[1] = (seq & 0xFF) as u8;
    req[2] = (seq >> 8) as u8;
    req[3] = 0x1A;
    req[4] = if vgn { 0x06 } else { 0x00 };
    if !d.write(&req, 500) { return false; }
    let end = now_ms() + 2500;
    let mut r = Vec::new();
    while (end as i64 - now_ms() as i64) > 0 {
        let n = d.read(&mut r, 100);
        if n < 10 || r[0] != 0x04 || r[1] != (seq & 0xFF) as u8 || r[2] != (seq >> 8) as u8
            || r[3] != 0x1A || r[5] != 0 || r[6] != 0
        {
            continue;
        }
        if r[8] > 100 || r[9] > 2 { return false; }
        *percent = r[8] as i32;
        *charging = r[9] == 1 || r[9] == 2;
        return true;
    }
    false
}

// ---- ATK Z87 / V100 dongles (373B) ----------------------------------------------------------------

const Z87_VID: u16 = 0x373B;

struct Z87Model {
    pid: u16,
    product: &'static str,
    key: &'static str,
    name: &'static str,
}

const Z87_MODELS: [Z87Model; 2] = [
    Z87Model { pid: 0x1012, product: "ATK Z87 Dongle", key: "atk_keyboard:1012", name: "ATK Z87" },
    Z87Model { pid: 0x305F, product: "ATK V100 2.4G Dongle", key: "atk_keyboard:305F", name: "ATK V100" },
];

#[derive(Default, Clone)]
struct Z87Cache {
    sequence: u16,
    next_ask: u64,
    percent: i32,
    charging: bool,
}

/// Same 0x1A frame, 64-byte in/out reports, 1 s deadline. A sleeping keyboard answers with
/// r[3] == 0xFF on this firmware.
fn read_z87_battery(
    d: &mut dyn HidIo,
    vid: u16,
    cache: &mut Z87Cache,
) -> bool {
    cache.sequence = cache.sequence % 0xFFFF + 1;
    let seq = cache.sequence;
    d.flush();
    let mut req = vec![0u8; 32];  // the real transport pads to the output report length (64 here)
    req[0] = 0x04;
    req[1] = (seq & 0xFF) as u8;
    req[2] = (seq >> 8) as u8;
    req[3] = 0x1A;
    if !d.write(&req, 500) { return false; }
    let end = now_ms() + 1000;
    let mut r = Vec::new();
    loop {
        let now = now_ms();
        if now >= end { return false; }
        let n = d.read(&mut r, (end - now) as u32);
        if n < 0 { return false; }
        if n < 4 || r[0] != 0x04 || r[1] != req[1] || r[2] != req[2] { continue; }
        if vid == Z87_VID && r[3] == 0xFF { return false; }  // sleeping keyboard
        if n < 10 || r[3] != 0x1A || r[5] != 0 || r[6] != 0 { continue; }
        if r[8] > 100 || r[9] > 2 { return false; }
        cache.percent = r[8] as i32;
        cache.charging = r[9] == 1 || r[9] == 2;
        return true;
    }
}

fn z87_cache(pid: u16) -> Z87Cache {
    Z87_CACHES.with(|c| {
        c.borrow()
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    })
}

fn set_z87_cache(pid: u16, cache: Z87Cache) {
    Z87_CACHES.with(|c| {
        let mut caches = c.borrow_mut();
        match caches.iter_mut().find(|(p, _)| *p == pid) {
            Some(slot) => slot.1 = cache,
            None => caches.push((pid, cache)),
        }
    });
}

/// Keep the Z87 cache separate from the existing VGN/VXE/Feker/V75X path.
fn poll_z87_model(ctx: &mut PollContext, m: &Z87Model) {
    if ctx.is_claimed(Z87_VID, m.pid) { return; }
    for c in ctx.find(Z87_VID, m.pid, |c| {
        c.page() == 0xFF1C && c.usage() == 0x0092 && c.in_len() == 64 && c.out_len() == 64
    }) {
        let name = hid_product(&c);
        if !name.trim_end_matches(' ').eq_ignore_ascii_case(m.product) { continue; }
        let mut cache = z87_cache(m.pid);
        let now = now_ms();
        if now >= cache.next_ask {
            cache.next_ask = now + RECEIVER_INTERVAL_MS;
            let ok = match ctx.open(&c) {
                Some(mut d) => read_z87_battery(d.as_mut(), Z87_VID, &mut cache),
                None => false,
            };
            if !ok {
                cache.percent = -1;
                cache.charging = false;
                cache.next_ask = now + 30 * 1000;
            }
        }
        let mut s = DeviceStatus::default();
        s.key = m.key.into();
        s.name = m.name.into();
        s.kind = DeviceKind::Keyboard;
        s.via = "2.4 GHz receiver".into();
        s.grace_sec = 1800;
        s.percent = cache.percent;
        s.charging = cache.charging;
        s.asleep = s.percent < 0;
        ctx.add(s, Z87_VID, m.pid);
        set_z87_cache(m.pid, cache);
        return;
    }
    // Reconnects should not inherit an old receiver reading.
    set_z87_cache(m.pid, Z87Cache::default());
}

fn poll_z87(ctx: &mut PollContext) {
    for m in &Z87_MODELS {
        poll_z87_model(ctx, m);
    }
}

pub fn poll_atk_keyboard(ctx: &mut PollContext) {
    poll_z87(ctx);
    for &pid in &[CABLE, RECEIVER] {  // the cable wins when both are connected
        if ctx.is_claimed(VID, pid) { continue; }
        let cable = pid == CABLE;
        for c in ctx.find(VID, pid, |c| c.page() == 0xFF1C && c.usage() == 0x0092) {
            let product = hid_product(&c);
            let Some(model) = find_model(&product) else { continue };
            let mut s = DeviceStatus::default();
            s.key = "atk_keyboard:5088".into();  // one entry for the keyboard on either connection
            s.name = keyboard_name(model.product);
            s.kind = DeviceKind::Keyboard;
            s.via = if cable { "USB cable" } else { "2.4 GHz receiver" }.into();
            s.grace_sec = 1800;
            let (next_ask, last_percent, last_charging) = EVOLUTION_STATE.with(|st| *st.borrow());
            let now = now_ms();
            let ask = cable || now >= next_ask;
            let mut percent = -1;
            let mut charging = false;
            if ask {
                let ok = match ctx.open(&c) {
                    Some(mut d) => read_battery(d.as_mut(), model.vgn, &mut percent, &mut charging),
                    None => false,
                };
                let state = if ok {
                    (now + RECEIVER_INTERVAL_MS, percent, charging)
                } else {
                    (now + if last_percent < 0 { 30 * 1000 } else { RECEIVER_INTERVAL_MS }, last_percent, last_charging)
                };
                EVOLUTION_STATE.with(|st| *st.borrow_mut() = state);
            }
            if ask && percent < 0 {
                s.asleep = true;  // no reply: asleep, off or busy; keep the last value
            } else {
                s.percent = if ask { percent } else { last_percent };
                s.charging = if ask { charging } else { last_charging };
                if s.percent < 0 { s.asleep = true; }
            }
            ctx.add(s, VID, pid);
            if cable { ctx.claim(VID, RECEIVER); }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::test_seam::with_product;
    use crate::hid::{HidCaps, HidColl};

    fn collection(vid: u16, pid: u16) -> HidColl {
        HidColl {
            path: "atk".into(),
            vid,
            pid,
            caps: HidCaps {
                usage_page: 0xFF1C,
                usage: 0x0092,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A 0x1A reply for the given seq, level and state byte.
    fn reply(seq: u16, percent: u8, state: u8) -> Vec<u8> {
        vec![0x04, (seq & 0xFF) as u8, (seq >> 8) as u8, 0x1A, 0x00, 0x00, 0x00, 0x00, percent, state]
    }

    #[test]
    fn cable_reads_level_and_charging() {
        // First Evision request on a fresh thread: seq 1 (thread-local counter, deterministic).
        let mut io = MockFactory::new().with_reads(vec![reply(1, 42, 2)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(VID, CABLE), &mut io);
        with_product("ATK V75X", || poll_atk_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "atk_keyboard:5088");
        assert_eq!(s.name, "ATK V75X");  // product without the dongle suffix
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.via, "USB cable");
        assert_eq!(s.percent, 42);
        assert!(s.charging && s.grace_sec == 1800 && !s.asleep);
        assert!(ctx.is_claimed(VID, CABLE));
        // The request: report 04, seq 1, command 1A, non-VGN variant byte.
        let w = &probe.writes()[0];
        assert_eq!(w.len(), 32);
        assert_eq!(w[0], 0x04);
        assert_eq!(w[1], 0x01);
        assert_eq!(w[2], 0x00);
        assert_eq!(w[3], 0x1A);
        assert_eq!(w[4], 0x00);
        assert!(w[5..].iter().all(|&b| b == 0));
    }

    #[test]
    fn receiver_vgn_variant_and_name_from_dongle() {
        let mut io = MockFactory::new().with_reads(vec![reply(1, 93, 0)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(VID, RECEIVER), &mut io);
        with_product("VGN V98pro V2 2.4G Dongle", || poll_atk_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.name, "VGN V98pro V2");  // " 2.4G Dongle" stripped
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 93);
        assert!(!s.charging);
        // The VGN models are asked with variant byte 06.
        assert_eq!(probe.writes()[0][4], 0x06);
        assert!(ctx.is_claimed(VID, RECEIVER));
    }

    #[test]
    fn cable_claims_receiver_too() {
        let mut io = MockFactory::new().with_reads(vec![reply(1, 80, 0)]);
        let mut colls = vec![collection(VID, CABLE), collection(VID, RECEIVER)];
        let mut ctx = PollContext::new(&mut io);
        for c in colls.drain(..) {
            ctx.colls.push(c);
        }
        with_product("ATK V75X 2.4G Dongle", || poll_atk_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);  // one entry for the keyboard, not one per connection
        assert_eq!(ctx.out[0].via, "USB cable");
        assert!(ctx.is_claimed(VID, CABLE) && ctx.is_claimed(VID, RECEIVER));
    }

    #[test]
    fn sleeping_keyboard_is_listed_asleep() {
        // No reply at all: the entry still appears, marked asleep, and the receiver is retried
        // after 30 s instead of 10 minutes.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(VID, RECEIVER), &mut io);
        with_product("ATK V75X", || poll_atk_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.percent, -1);
        assert!(s.asleep && s.grace_sec == 1800);
        let (next_ask, last_percent, _) = EVOLUTION_STATE.with(|st| *st.borrow());
        assert_eq!(last_percent, -1);
        assert!(next_ask > now_ms());  // retried soon, not in 10 minutes
    }

    #[test]
    fn z87_dongle_reads_cached_level() {
        let mut io = MockFactory::new().with_reads(vec![reply(1, 64, 1)]);
        let mut ctx = test_ctx(collection(Z87_VID, 0x1012), &mut io);
        with_product("ATK Z87 Dongle", || poll_atk_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "atk_keyboard:1012");
        assert_eq!(s.name, "ATK Z87");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 64);
        assert!(s.charging);
        assert!(ctx.is_claimed(Z87_VID, 0x1012));
    }

    #[test]
    fn z87_sleeping_answer_fails_the_read() {
        // 0xFF in the command byte means "sleeping keyboard": no level, entry listed as asleep.
        let mut io = MockFactory::new().with_reads(vec![vec![0x04, 0x01, 0x00, 0xFF]]);
        let mut ctx = test_ctx(collection(Z87_VID, 0x305F), &mut io);
        with_product("ATK V100 2.4G Dongle", || poll_atk_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "atk_keyboard:305F");
        assert_eq!(s.name, "ATK V100");
        assert_eq!(s.percent, -1);
        assert!(s.asleep);
    }

    #[test]
    fn unknown_product_is_left_to_other_drivers() {
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(collection(VID, CABLE), &mut io);
        with_product("Some Other Keyboard", || poll_atk_keyboard(&mut ctx));
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, CABLE));
        assert_eq!(io.opens(), 0);  // never opened: nothing matched
    }
}