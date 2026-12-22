//! MCHOSE keyboards on the current common 2.4 GHz receiver, VID 3837 PID 3033 (product string
//! "MCHOSE <model> 2.4G"; the G75 V2, G87 V2, K99 V3 and K87S all ship with it) and the Mix
//! 87-III (3837:300D, hardware untested). M HUB pairs this receiver with two different protocols
//! depending on the keyboard: the G75 V2 / G87 V2 / K99 V3 speak "GLW" frames on the id-less
//! 64-byte collection 0001:0000 (the FF31:0074 collection answers the same frames as a
//! fallback), while the K87S speaks the "QHW" report-0x4D protocol behind different report
//! descriptors. This driver implements GLW only: a QHW receiver never answers these frames, so
//! it stays hidden instead of showing a phantom entry.
//!   request: 64-byte output report without a report id:
//!            [0]=0x55 flag [1]=command [2]=0x00 [3]=checksum [4]=size [5]=offset lo
//!            [6]=offset hi [7]=0x00, zero padded; checksum = (size + offset + payload) & 0xFF,
//!            reads have no payload
//!   reply:   input report with the same header, flag 0xAA, payload from byte 8 on
//!   battery: "func config" read (command 0x05, offset 0, size 56): payload[32] bit 7 =
//!            charging, bits 0..6 = battery percent (85 % while discharging on the test G75 V2)
//! Protocol from MCHOSE's own M HUB web driver (cdn.mchose.com.cn customPage bundle,
//! "Channel:Keyboard" GLW class: _simpleGetCommand / getFuncConfig /
//! parseBaseFuncConfigStruct), confirmed on a real MCHOSE G75 V2 receiver (3837:3033): the
//! func-config checksum matches byte for byte and the battery byte follows the keyboard. The
//! battery pushes (FA FB 07 <percent> <charge>) that M HUB also listens for were never observed
//! on this receiver, so the value is polled instead. Like the ATK keyboard, the receiver is
//! asked at most every 10 minutes rather than every poll: the keyboard decides on its own when
//! to sleep, and the app should not keep it awake.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{clamp100, hex4, hid_product, HidIo, PollContext};
use crate::win::{now_ms, sleep_ms};

const VID: u16 = 0x3837;

struct Target {
    pid: u16,
    fallback_name: &'static str,
}

const TARGETS: [Target; 2] = [
    Target { pid: 0x3033, fallback_name: "MCHOSE keyboard" },
    Target { pid: 0x300D, fallback_name: "MCHOSE Mix 87-III" },  // hardware untested
];

const FLAG: u8 = 0x55;          // request flag; replies use 0xAA
const CMD_FUNC_CONFIG: u8 = 0x05;
const PAYLOAD: usize = 8;       // payload starts at byte 8 of the reply
const BATTERY: usize = 32;      // battery byte inside the func-config payload
const ASK_INTERVAL_MS: u64 = 10 * 60 * 1000;

/// The keyboard's product string without a " 2.4G" suffix, or the fallback name.
fn display_name(c: &crate::hid::HidColl, fallback: &str) -> String {
    let name = hid_product(c);
    let name = name.strip_suffix(" 2.4G").unwrap_or(&name);
    if name.is_empty() { fallback.into() } else { name.to_string() }
}

/// A GLW func-config reply: flag 0xAA, command, size, offset 0, checksum over header and
/// payload, battery byte at payload[32] (bit 7 charging, bits 0..6 percent).
fn parse_func_config(r: &[u8], percent: &mut i32, charging: &mut bool) -> bool {
    if r.len() < PAYLOAD + BATTERY + 1 { return false; }
    if r[0] != 0xAA || r[1] != CMD_FUNC_CONFIG || r[5] != 0 || r[6] != 0 { return false; }  // offset 0
    let size = r[4] as usize;
    if size < BATTERY + 1 || PAYLOAD + size > r.len() { return false; }
    let mut sum: u32 = (r[4] + r[5] + r[6] + r[7]) as u32;
    for i in 0..size { sum += r[PAYLOAD + i] as u32; }
    if (sum as u8) != r[3] { return false; }
    *percent = (r[PAYLOAD + BATTERY] & 0x7F) as i32;
    *charging = (r[PAYLOAD + BATTERY] >> 7) != 0;
    *percent <= 100
}

/// Two attempts (the second after 150 ms): the func-config read, 56 bytes at offset 0.
fn query_battery(d: &mut dyn HidIo, percent: &mut i32, charging: &mut bool) -> bool {
    d.flush();
    for attempt in 0..2 {
        if attempt != 0 { sleep_ms(150); }
        // Read command, 56 bytes at offset 0: [report id 0] flag, command, 0x00, checksum, size,
        // offset.
        let req = [0x00u8, FLAG, CMD_FUNC_CONFIG, 0x00, 56, 56, 0x00, 0x00, 0x00];
        if !d.write(&req, 500) { continue; }
        let end = now_ms() + 500;
        let mut r = Vec::new();
        while (end as i64 - now_ms() as i64) > 0 {
            let left = (end as i64 - now_ms() as i64) as i32;
            if d.read(&mut r, left as u32) < 0 { break; }
            if parse_func_config(&r, percent, charging) { return true; }
        }
    }
    false
}

struct State {
    last_ask: u64,
    last_percent: i32,
    last_charging: bool,
}

// C++ `State { lastAsk = 0; lastPercent = -1; lastCharging = false; }`: the derived Default
// would give last_percent 0, which would wrongly read as "already answered".
impl Default for State {
    fn default() -> Self {
        Self { last_ask: 0, last_percent: -1, last_charging: false }
    }
}

fn poll_target(ctx: &mut PollContext, t: &Target, st: &mut State) {
    if ctx.is_claimed(VID, t.pid) { return; }
    let cs = ctx.find(VID, t.pid, |c| {
        c.in_len() == 65 && c.out_len() == 65
            && ((c.page() == 0x0001 && c.usage() == 0x0000)   // M HUB's filter for this receiver
                || (c.page() == 0xFF31 && c.usage() == 0x0074))  // answers the same frames
    });
    if cs.is_empty() {
        *st = State::default();  // unplugged: ask at once when it comes back
        return;
    }

    let now = now_ms();
    let ask = st.last_ask == 0 || now - st.last_ask >= ASK_INTERVAL_MS;
    let mut percent = -1;
    let mut charging = false;
    if ask {
        st.last_ask = now;
        for c in &cs {
            let Some(mut d) = ctx.open(c) else { continue };
            if query_battery(d.as_mut(), &mut percent, &mut charging) { break; }
        }
    }
    if percent < 0 && !ask {  // between asks: keep showing the previous reading
        percent = st.last_percent;
        charging = st.last_charging;
    }
    if percent < 0 && st.last_percent < 0 { return; }  // never answered: QHW receiver or dead link
    if percent >= 0 {
        st.last_percent = percent;
        st.last_charging = charging;
    }

    let mut s = DeviceStatus::default();
    s.key = format!("mchose:3837:{}", hex4(t.pid));
    s.name = display_name(&cs[0], t.fallback_name);
    s.kind = DeviceKind::Keyboard;
    s.via = "2.4 GHz receiver".into();
    s.grace_sec = 1800;
    if percent >= 0 {
        s.percent = clamp100(percent);
        s.charging = charging;
    } else {
        s.asleep = true;  // asked but no reply: keyboard off, asleep or busy; keep the last value
    }
    ctx.add(s, VID, t.pid);
}

pub fn poll_mchose_keyboard(ctx: &mut PollContext) {
    // Thread-local per-target state so unit tests are deterministic; one poll worker thread in
    // production (C++ `static State states[]`).
    thread_local! {
        static STATES: std::cell::RefCell<[State; 2]> =
            std::cell::RefCell::new([State::default(), State::default()]);
    }
    STATES.with(|s| {
        let mut states = s.borrow_mut();
        for (t, st) in TARGETS.iter().zip(states.iter_mut()) {
            poll_target(ctx, t, st);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::test_seam::with_product;
    use crate::hid::{HidCaps, HidColl};

    fn collection(pid: u16) -> HidColl {
        HidColl {
            path: format!("mchose-kbd-{pid:04X}"),
            vid: VID,
            pid,
            caps: HidCaps {
                usage_page: 0x0001,
                usage: 0x0000,
                input_report_byte_length: 65,
                output_report_byte_length: 65,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A GLW func-config reply, 64 bytes of payload after the 8-byte header, checksummed.
    fn reply(percent_byte: u8, size: u8) -> Vec<u8> {
        let mut r = vec![0u8; 8 + size as usize];
        r[0] = 0xAA;
        r[1] = CMD_FUNC_CONFIG;
        r[3] = 0;  // checksum, fixed below
        r[4] = size;
        if PAYLOAD + BATTERY < r.len() {
            r[PAYLOAD + BATTERY] = percent_byte;
        }
        let mut sum: u32 = (r[4] + r[5] + r[6] + r[7]) as u32;
        for i in 0..size as usize { sum += r[PAYLOAD + i] as u32; }
        r[3] = sum as u8;
        r
    }

    #[test]
    fn parse_accepts_a_valid_func_config_frame() {
        let mut percent = 0;
        let mut charging = false;
        let r = reply(0x80 | 85, 56);  // 85 % + charging
        assert!(parse_func_config(&r, &mut percent, &mut charging));
        assert_eq!(percent, 85);
        assert!(charging);
        let r = reply(40, 56);  // 40 %, not charging
        assert!(parse_func_config(&r, &mut percent, &mut charging));
        assert_eq!(percent, 40);
        assert!(!charging);
    }

    #[test]
    fn parse_rejects_bad_header_checksum_and_size() {
        let mut percent = 0;
        let mut charging = false;
        let mut r = reply(85, 56);
        r[3] ^= 0xFF;  // broken checksum
        assert!(!parse_func_config(&r, &mut percent, &mut charging));
        let mut r = reply(85, 56);
        r[5] = 1;  // offset not 0
        assert!(!parse_func_config(&r, &mut percent, &mut charging));
        assert!(!parse_func_config(&reply(85, 32), &mut percent, &mut charging));  // size < 33
        let mut r = reply(85, 56);
        r[1] = 0x06;  // wrong command
        assert!(!parse_func_config(&r, &mut percent, &mut charging));
        assert!(!parse_func_config(&[0xAA], &mut percent, &mut charging));  // too short
    }

    #[test]
    fn glw_receiver_reads_the_func_config() {
        let mut io = MockFactory::new().with_reads(vec![reply(0x80 | 85, 56)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(0x3033), &mut io);
        with_product("MCHOSE G75 V2 2.4G", || poll_mchose_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "mchose:3837:3033");
        assert_eq!(s.name, "MCHOSE G75 V2");  // " 2.4G" suffix stripped
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 85);
        assert!(s.charging && s.grace_sec == 1800 && !s.asleep);
        assert!(ctx.is_claimed(VID, 0x3033));
        assert_eq!(probe.writes()[0], vec![0x00, 0x55, 0x05, 0x00, 56, 56, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn fallback_name_without_a_product_string() {
        let mut io = MockFactory::new().with_reads(vec![reply(50, 56)]);
        let mut ctx = test_ctx(collection(0x300D), &mut io);
        with_product("", || poll_mchose_keyboard(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].name, "MCHOSE Mix 87-III");
    }

    #[test]
    fn between_asks_the_previous_reading_is_kept() {
        // First poll answers (state cached); the second poll, moments later, does not ask again
        // and keeps showing the cached reading instead of marking the keyboard asleep.
        let mut io = MockFactory::new().with_reads(vec![reply(61, 56)]);
        let mut ctx = test_ctx(collection(0x3033), &mut io);
        with_product("MCHOSE G87 V2 2.4G", || poll_mchose_keyboard(&mut ctx));
        assert_eq!(ctx.out[0].percent, 61);
        let mut io2 = MockFactory::new();  // silent, but no ask is due yet
        let mut ctx2 = test_ctx(collection(0x3033), &mut io2);
        poll_mchose_keyboard(&mut ctx2);
        assert_eq!(ctx2.out.len(), 1);
        assert_eq!(ctx2.out[0].percent, 61);
        assert!(!ctx2.out[0].asleep);
        assert_eq!(io2.opens(), 0);  // no query between asks
    }

    #[test]
    fn qhw_receiver_never_answers_and_stays_hidden() {
        // Wrong flag / no reply at all: after both attempts the target is never listed.
        let mut io = MockFactory::new().with_reads(vec![{
            let mut r = reply(85, 56);
            r[0] = 0x55;  // request flag echoed back: not a reply
            r
        }]);
        let mut ctx = test_ctx(collection(0x3033), &mut io);
        poll_mchose_keyboard(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, 0x3033));
    }

    #[test]
    fn ff31_collection_is_also_accepted() {
        let mut coll = collection(0x3033);
        coll.caps.usage_page = 0xFF31;
        coll.caps.usage = 0x0074;
        let mut io = MockFactory::new().with_reads(vec![reply(70, 56)]);
        let mut ctx = test_ctx(coll, &mut io);
        poll_mchose_keyboard(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 70);
    }
}