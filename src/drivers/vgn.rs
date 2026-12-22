//! VGN peripherals: read-only battery queries. One module for both VGN driver families.
//!
//! * ZHOU headset (src/drivers/vgn.cpp): the VGN OMNISOUND (ZHOUTING) headset on its 2.4 GHz
//!   dongle (372E:10BB) on the control collection 000C:0001 (32-byte input, 64-byte output,
//!   report ID 0x55). Protocol from VGN's own V HUB 4.0.8 renderer bundle (HdServe.getBattery,
//!   pid 4283 branch of ReadHidBuffer), verified on a ZHOUTING dongle: read battery = output
//!   report ID 0x55, payload [0] 0x65, [1] 0x01, rest zero (read-only). The reply is an input
//!   report that carries report ID 0x55, then 0x65, then the percentage. V HUB forces
//!   charging = false for this dongle; no charging bit is known, so charging stays false.
//!
//! * Wireless mice and keyboards (src/drivers/vgn_client.cpp + vgn_protocol.cpp +
//!   vgn_table.inc): layouts taken from VGN's own HUB client (VGN VHUB 4.0.11). The Electron
//!   renderer carries its device classes as plain JavaScript; the vendor serves the same bundle
//!   as their web client at drive.vgnlab.com.cn. The product ids, their HID collections and the
//!   report ids in the table below are exported verbatim from that client's deviceList, and
//!   every request is a "Get…" command from the matching class. Nothing here changes a mode, a
//!   profile, lighting or flash.
//!
//! Traps that cost the most time while mapping this (all verified against the JS):
//!  * The client talks WebHID, whose e.data does not contain the report id; hidapi and HidDev
//!    keep it. A one-byte shift here silently turns every level into 0, which is why each
//!    decoder strips the id explicitly instead of assuming a layout.
//!  * The same vendor id exposes five to seven HID collections and only the vendor page answers.
//!    Matching on vid/pid alone opens a keyboard or consumer-control collection that either
//!    times out or fails the read outright.
//!  * Two families answer "refused" with 0xFF in the length/sub-command position. That is what a
//!    sleeping 2.4 GHz keyboard returns, so it must not be reported as 0%.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{clamp100, hex4, hid_product, HidColl, HidIo, PollContext};
use crate::win::{now_ms, sleep_ms};

// ---- ZHOU headset ------------------------------------------------------------------------------

const ZHOU_VID: u16 = 0x372E;
const ZHOU_WIRELESS_PID: u16 = 0x10BB;
const ZHOU_REPORT_ID: u8 = 0x55;
const ZHOU_READ_BATTERY: u8 = 0x65;

/// Checks one input report for the battery reply. Reports are numbered here, so r[0] is the
/// report ID; a reply that arrives unnumbered (first payload byte 0x65) is accepted as well.
fn zhou_parse_battery(r: &[u8]) -> Option<i32> {
    let percent = if r.len() >= 3 && r[0] == ZHOU_REPORT_ID && r[1] == ZHOU_READ_BATTERY {
        r[2] as i32
    } else if r.len() >= 2 && r[0] == ZHOU_READ_BATTERY {
        r[1] as i32
    } else {
        return None;
    };
    (percent <= 100).then_some(percent)
}

fn zhou_query(d: &mut dyn HidIo) -> Option<i32> {
    d.flush();
    // Request: report ID 0x55, then 0x65 0x01. The collection has no interrupt OUT pipe, so the
    // request goes out as a HID output report and the reply is the next input report.
    let mut r = Vec::new();
    let n = d.set_output_and_read(
        &[ZHOU_REPORT_ID, ZHOU_READ_BATTERY, 0x01],
        &mut r,
        500,
    );
    if n < 0 {
        return None;
    }
    if let Some(percent) = zhou_parse_battery(&r) {
        return Some(percent);
    }
    // Keep listening briefly: the battery frame can arrive behind other notifications.
    let end = now_ms() + 300;
    while (end as i64 - now_ms() as i64) > 0 {
        let left = (end as i64 - now_ms() as i64) as u32;
        if d.read(&mut r, left) < 0 {
            break;
        }
        if let Some(percent) = zhou_parse_battery(&r) {
            return Some(percent);
        }
    }
    None
}

// ---- family protocol ---------------------------------------------------------------------------

/// One protocol family. Devices are mapped to a family by vendor/product id.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Da,         // vgn-y2 / vgn-f1-pm: F1 SE/MOBA, Y2 Ultra/Master/Pro Max, F2 Master
    King,       // vgn-king: Dragonfly King
    Kc2,        // vgn-kc2: Dragonfly 3 Turbo / F1 V5 Turbo line
    LdMs,       // vgn-ldMs: Falcon3 Extreme, F1 V2 Extreme
    Yongjiaxin, // yongjiaxin: Dragonfly 3 SE/Pro, F1 V2 Pro/SE, Y2 V2 Pro
    Tjx,        // yjxkeyboard: N87
    Weisheng,   // weisheng: S99, V98Pro/V2, S87
    Beiying,    // beiying: V98Pro V3/V4, V87 V2, N75 V2, V108, VXE V87pro
    Rongyuan,   // rongyuan: Neon75 / Air / He / Turbo / Extreme, Neon68 Extreme
    ByKeyboard, // bykeyboard: V98Pro V4 8K / 1K
}

/// How a family's request travels: output reports (Write) or feature reports
/// (SetFeature / GetFeature).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Channel {
    Output,
    Feature,
}

struct DeviceEntry {
    vid: u16,
    pid: u16,
    family: Family,
    channel: Channel,
    usage_page: u16,
    usage: u16,
    report_id: u8, // 0 when the device does not number its reports
    receiver: bool, // this id is the 2.4 GHz dongle rather than the device itself
}

macro_rules! entry {
    ($vid:expr, $pid:expr, $fam:ident, $ch:ident, $page:expr, $usage:expr, $rid:expr, $recv:expr) => {
        DeviceEntry {
            vid: $vid,
            pid: $pid,
            family: Family::$fam,
            channel: Channel::$ch,
            usage_page: $page,
            usage: $usage,
            report_id: $rid,
            receiver: $recv,
        }
    };
}

/// vid, pid, protocol family, channel, usage page, usage, report id and whether the id is the
/// 2.4 GHz dongle. Exported verbatim from VGN VHUB 4.0.11's deviceList.
///
/// Six ids that VGN also uses were left out because drivers that run earlier already claim them:
/// 3151:5038 (rongyuan), 320F:5055 and 320F:5088 (atk_keyboard), 3554:F505 and 3554:F506
/// (kysona), 3554:FA09 (aula / kysona).
static DEVICES: &[DeviceEntry] = &[
    entry!(0x258A, 0x010C, Beiying, Feature, 0xFF00, 1, 6, false),   // VXE V87pro
    entry!(0x258A, 0x024E, Beiying, Feature, 0xFF00, 1, 9, false),   // VGN V98pro V3
    entry!(0x258A, 0x024F, Beiying, Output, 0xFF02, 2, 19, true),    // VGN V98pro V3
    entry!(0x258A, 0x026A, Beiying, Feature, 0xFF00, 1, 9, false),   // VGN V87 V2
    entry!(0x258A, 0x027B, Beiying, Output, 0xFF02, 2, 19, true),    // VGN V87 V2
    entry!(0x258A, 0x027E, Beiying, Feature, 0xFF00, 1, 9, false),   // VGN V98pro V3
    entry!(0x258A, 0x027F, Beiying, Output, 0xFF02, 2, 19, true),    // VGN V98pro V3
    entry!(0x3151, 0x502D, Rongyuan, Feature, 0xFFFF, 2, 0, false),  // VGN Neon75 He
    entry!(0x3151, 0x502F, Rongyuan, Feature, 0xFFFF, 2, 0, false),  // VGN Neon75
    entry!(0x3151, 0x5054, Rongyuan, Feature, 0xFFFF, 2, 0, false),  // VGN Neon75 Extreme Tri-mode Keyboard
    entry!(0x3151, 0x5055, Rongyuan, Feature, 0xFFFF, 2, 0, true),   // VGN Neon75 Extreme 2.4G Dongle
    entry!(0x3554, 0xF502, Da, Output, 0xFF02, 2, 8, false),
    entry!(0x3554, 0xF503, Da, Output, 0xFF02, 2, 8, true),
    entry!(0x3554, 0xF50A, Da, Output, 0xFF02, 2, 8, false),
    entry!(0x3554, 0xF50B, Da, Output, 0xFF02, 2, 8, true),
    entry!(0x3554, 0xF511, Da, Output, 0xFF02, 2, 8, false),         // VGN F1 SE
    entry!(0x3554, 0xFB3D, Da, Output, 0xFF02, 2, 8, false),         // VGN Y2 Ultra
    entry!(0x3554, 0xFB3E, Da, Output, 0xFF02, 2, 8, true),          // VGN Y2 Ultra
    entry!(0x3554, 0xFB49, Da, Output, 0xFF02, 2, 8, true),          // VGN USB Receiver
    entry!(0x3554, 0xFB4A, Da, Output, 0xFF02, 2, 8, true),          // UFO Pro
    entry!(0x3554, 0xFB4B, Da, Output, 0xFF02, 2, 8, true),          // UFO Ultra
    entry!(0x3554, 0xFB50, Da, Output, 0xFF02, 2, 8, true),          // VGN F1 SE
    entry!(0x3554, 0xFB51, Da, Output, 0xFF02, 2, 8, false),         // VGN F1 SE
    entry!(0x3554, 0xFB52, Da, Output, 0xFF02, 2, 8, true),          // VGN Y2 Master
    entry!(0x3554, 0xFB53, Da, Output, 0xFF02, 2, 8, false),         // VGN Y2 Master
    entry!(0x3554, 0xFB54, Da, Output, 0xFF02, 2, 8, true),          // VGN Y2 Pro Max
    entry!(0x3554, 0xFB55, Da, Output, 0xFF02, 2, 8, false),         // VGN Y2 Pro Max
    entry!(0x3554, 0xFB56, Da, Output, 0xFF02, 2, 8, true),          // VGN F2 Master
    entry!(0x3554, 0xFB57, Da, Output, 0xFF02, 2, 8, false),         // VGN F2 Master
    entry!(0x3554, 0xFB58, Da, Output, 0xFF02, 2, 8, true),          // VGN USB Receiver
    entry!(0x3554, 0xFB59, Da, Output, 0xFF02, 2, 8, false),         // Dragonfly 3 Master
    entry!(0x372E, 0x10AC, King, Output, 0xFF10, 16, 32, false),     // VGN Dragonfly King
    entry!(0x372E, 0x10AD, King, Output, 0xFF10, 16, 32, true),      // VGN Dragonfly King
    entry!(0x373B, 0x1028, Weisheng, Output, 0xFF1C, 146, 4, false), // VGN S87
    entry!(0x373B, 0x1029, Weisheng, Output, 0xFF1C, 146, 4, true),  // VGN S87 Dongle
    entry!(0x3837, 0x4042, Yongjiaxin, Output, 0xFF01, 16, 0, false), // VGN Dragonfly3 SE
    entry!(0x391D, 0x1001, Yongjiaxin, Output, 0xFF01, 16, 0, false), // VGN Dragonfly3 SE
    entry!(0x391D, 0x1003, Yongjiaxin, Output, 0xFF01, 16, 0, false), // VGN Dragonfly3 Pro
    entry!(0x391D, 0x1005, Da, Output, 0xFF02, 2, 8, false),          // Dragonfly 3 Master
    entry!(0x391D, 0x100A, Yongjiaxin, Output, 0xFF01, 16, 0, false), // Dragonfly Y2 V2 Pro
    entry!(0x391D, 0x100B, Yongjiaxin, Output, 0xFF01, 16, 0, false), // Dragonfly Y2 V2 Plus
    entry!(0x391D, 0x1017, Yongjiaxin, Output, 0xFF01, 16, 0, false), // Dragonfly F1 V2 Pro
    entry!(0x391D, 0x1019, Yongjiaxin, Output, 0xFF01, 16, 0, false), // Dragonfly F1 V2 SE
    entry!(0x391D, 0x101B, LdMs, Output, 0xFFA0, 2, 160, false),      // Dragonfly F1 V2 Extreme
    entry!(0x391D, 0x101D, Da, Output, 0xFF02, 2, 8, false),          // Dragonfly 3 MasterGT
    entry!(0x391D, 0x1023, Kc2, Output, 0xFFC1, 1, 0, false),         // Dragonfly 3 Turbo
    entry!(0x391D, 0x1024, Kc2, Output, 0xFFC1, 1, 0, false),         // Dragonfly 3 Turbo+
    entry!(0x391D, 0x1025, Kc2, Output, 0xFFC1, 1, 0, false),         // Dragonfly F1 V5 Turbo
    entry!(0x391D, 0x1026, Kc2, Output, 0xFFC1, 1, 0, false),         // Dragonfly F1 V5 Turbo+
    entry!(0x391D, 0x102D, Da, Output, 0xFF02, 2, 8, true),           // Dragonfly F2 MasterGT
    entry!(0x391D, 0x102E, LdMs, Output, 0xFFA0, 2, 160, false),      // Falcon3 Extreme
    entry!(0x391D, 0x1032, Da, Output, 0xFF02, 2, 8, false),          // Dragonfly F2 MasterGT
    entry!(0x391D, 0x1034, Da, Output, 0xFF02, 2, 8, false),          // Dragonfly Y2 V2 MasterGT
    entry!(0x391D, 0x1035, Da, Output, 0xFF02, 2, 8, false),          // Dragonfly F2 Turbo
    entry!(0x391D, 0x1036, Da, Output, 0xFF02, 2, 8, false),          // Dragonfly F2 Turbo+
    entry!(0x391D, 0x1037, LdMs, Output, 0xFFA0, 2, 160, false),      // Falcon3 Extreme+
    entry!(0x391D, 0x1038, Da, Output, 0xFF02, 2, 8, false),          // Dragonfly F1 V2 SE+
    entry!(0x391D, 0x1039, Da, Output, 0xFF02, 2, 8, true),           // Dragonfly 3 MINI SE+
    entry!(0x391D, 0x103C, Kc2, Output, 0xFFC1, 1, 0, false),         // Dragonfly 3 MINI Turbo
    entry!(0x391D, 0x103D, Kc2, Output, 0xFFC1, 1, 0, false),         // Dragonfly 3 MINI Turbo+
    entry!(0x391D, 0x1042, Kc2, Output, 0xFFC1, 1, 0, false),         // Dragonfly F1 V5 Air Turbo
    entry!(0x391D, 0x1043, Kc2, Output, 0xFFC1, 1, 0, false),         // Dragonfly F1 V5 Air Turbo+
    entry!(0x391D, 0x1045, Kc2, Output, 0xFFC1, 1, 0, false),         // Dragonfly 3 RT+
    entry!(0x391D, 0x1A01, Yongjiaxin, Output, 0xFF01, 16, 0, true),  // VGN Dragonfly3 SE
    entry!(0x391D, 0x1A03, Yongjiaxin, Output, 0xFF01, 16, 0, true),  // VGN Dragonfly3 Pro
    entry!(0x391D, 0x1A05, Da, Output, 0xFF02, 2, 8, true),           // VGN USB Receiver
    entry!(0x391D, 0x1A09, Yongjiaxin, Output, 0xFF01, 16, 0, true),  // 2.4G Wireless Mouse
    entry!(0x391D, 0x1A0A, Yongjiaxin, Output, 0xFF01, 16, 0, true),  // 2.4G Wireless Mouse
    entry!(0x391D, 0x1A14, Yongjiaxin, Output, 0xFF01, 16, 0, true),  // 2.4G Wireless Mouse
    entry!(0x391D, 0x1A16, Yongjiaxin, Output, 0xFF01, 16, 0, true),  // 2.4G Wireless Mouse
    entry!(0x391D, 0x1A18, LdMs, Output, 0xFFA0, 2, 160, true),       // Dragonfly F1 V2 Extreme 2.4G
    entry!(0x391D, 0x1A1A, Da, Output, 0xFF02, 2, 8, true),           // Dragonfly 3 MasterGT
    entry!(0x391D, 0x1A20, Kc2, Output, 0xFFC1, 1, 0, true),          // Dragonfly 3 Turbo
    entry!(0x391D, 0x1A21, Kc2, Output, 0xFFC1, 1, 0, true),          // Dragonfly 3 Turbo+
    entry!(0x391D, 0x1A22, Kc2, Output, 0xFFC1, 1, 0, true),          // Dragonfly F1 V5 Turbo 2.4G
    entry!(0x391D, 0x1A23, Kc2, Output, 0xFFC1, 1, 0, true),          // Dragonfly F1 V5 Turbo+ 2.4G
    entry!(0x391D, 0x1A29, LdMs, Output, 0xFFA0, 2, 160, true),       // Falcon3 Extreme+ 2.4G
    entry!(0x391D, 0x1A2A, LdMs, Output, 0xFFA0, 2, 160, true),       // Falcon3 Extreme 2.4G
    entry!(0x391D, 0x1A2F, Da, Output, 0xFF02, 2, 8, true),           // Dragonfly Y2 V2 MasterGT
    entry!(0x391D, 0x1A30, Da, Output, 0xFF02, 2, 8, true),           // Dragonfly F2 Turbo
    entry!(0x391D, 0x1A31, Da, Output, 0xFF02, 2, 8, true),           // Dragonfly F2 Turbo+
    entry!(0x391D, 0x1A32, Da, Output, 0xFF02, 2, 8, true),           // Dragonfly F1 V2 SE+
    entry!(0x391D, 0x1A33, Da, Output, 0xFF02, 2, 8, false),          // Dragonfly 3 MINI SE+
    entry!(0x391D, 0x1A35, Kc2, Output, 0xFFC1, 1, 0, true),          // Dragonfly 3 MINI Turbo
    entry!(0x391D, 0x1A36, Kc2, Output, 0xFFC1, 1, 0, true),          // Dragonfly 3 MINI Turbo+
    entry!(0x391D, 0x1A3B, Kc2, Output, 0xFFC1, 1, 0, true),          // Dragonfly F1 V5 Air Turbo 2.4G
    entry!(0x391D, 0x1A3C, Kc2, Output, 0xFFC1, 1, 0, true),          // Dragonfly F1 V5 Air Turbo+ 2.4G
    entry!(0x391D, 0x1A3E, Kc2, Output, 0xFFC1, 1, 0, true),          // Dragonfly 3 RT+
    entry!(0x391D, 0x2001, Rongyuan, Feature, 0xFFFF, 2, 0, false),   // VGN Neon68 Extreme
    entry!(0x391D, 0x2003, Beiying, Feature, 0xFF00, 1, 9, false),    // VGN N75 V2
    entry!(0x391D, 0x2004, Beiying, Feature, 0xFF00, 1, 9, false),    // VGN N75 V2
    entry!(0x391D, 0x2005, Beiying, Feature, 0xFF00, 1, 9, false),    // VGN V108
    entry!(0x391D, 0x2006, Beiying, Feature, 0xFF00, 1, 9, false),    // VGN V108
    entry!(0x391D, 0x200B, ByKeyboard, Output, 0xFF60, 97, 9, false), // VGN V98Pro V4 8K
    entry!(0x391D, 0x200C, ByKeyboard, Output, 0xFF60, 97, 9, false), // VGN V98Pro V4 1K
    entry!(0x391D, 0x200D, Rongyuan, Feature, 0xFFFF, 2, 0, false),   // VGN Neon75 Air
    entry!(0x391D, 0x200F, Rongyuan, Feature, 0xFFFF, 2, 0, false),   // VGN Neon75 Air
    entry!(0x391D, 0x2016, Rongyuan, Feature, 0xFFFF, 2, 0, false),   // VGN Neon75 Turbo
    entry!(0x391D, 0x2A01, Beiying, Output, 0xFF02, 2, 19, true),     // VGN N75 V2
    entry!(0x391D, 0x2A02, Beiying, Output, 0xFF02, 2, 19, true),     // VGN V108
    entry!(0x391D, 0x2A03, ByKeyboard, Output, 0xFF60, 97, 9, true),  // VGN V98Pro V4 8K 2.4G Dongle
    entry!(0x391D, 0x2A04, ByKeyboard, Output, 0xFF60, 97, 9, true),  // VGN V98Pro V4 1K 2.4G Dongle
    entry!(0x391D, 0x2A05, Rongyuan, Feature, 0xFFFF, 2, 0, true),    // VGN Neon75 Air 2.4G
    entry!(0x391D, 0x2A07, Rongyuan, Feature, 0xFFFF, 2, 0, true),    // VGN Neon75 Turbo 2.4G
    entry!(0x9981, 0x6002, King, Output, 0xFF10, 16, 32, false),      // VGN Dragonfly King
    entry!(0x9981, 0x7002, King, Output, 0xFF10, 16, 32, true),       // VGN Dragonfly King
    entry!(0xA8A4, 0x2355, Tjx, Output, 0xFF01, 16, 240, false),      // VGN N87
    entry!(0xA8A5, 0x2255, Tjx, Output, 0xFF01, 16, 240, true),       // VGN N87
];

fn find_entry(vid: u16, pid: u16) -> Option<&'static DeviceEntry> {
    DEVICES.iter().find(|d| d.vid == vid && d.pid == pid)
}

fn family_key(f: Family) -> &'static str {
    match f {
        Family::Da => "da",
        Family::King => "king",
        Family::Kc2 => "kc2",
        Family::LdMs => "ldms",
        Family::Yongjiaxin => "yongjiaxin",
        Family::Tjx => "tjx",
        Family::Weisheng => "weisheng",
        Family::Beiying => "beiying",
        Family::Rongyuan => "rongyuan",
        Family::ByKeyboard => "bykeyboard",
    }
}

/// What a single reply told us.
struct Reading {
    answered: bool,  // the device replied to the battery query
    percent: i32,    // 0..100, -1 when the reply carries no usable level
    charging: bool,
    millivolts: i32, // 0 when the family does not report voltage
    wired: bool,     // the link is a cable, so the level is meaningless or the board charges
}

impl Reading {
    fn new() -> Self {
        Self {
            answered: false,
            percent: -1,
            charging: false,
            millivolts: 0,
            wired: false,
        }
    }
}

// A 16-byte Da-family frame ends with 85 - sum(bytes 0..14), minus the report id.
fn da_checksum(frame: &[u8], report_id: u8) -> u8 {
    let sum: u32 = frame[..15].iter().map(|&b| b as u32).sum();
    (85u32.wrapping_sub(sum & 0xFF).wrapping_sub(report_id as u32) & 0xFF) as u8
}

// The rongyuan feature frame stores 255 - sum(bytes 0..6) at [7].
fn rongyuan_checksum(frame: &[u8]) -> u8 {
    let sum: u32 = frame[..7].iter().map(|&b| b as u32).sum();
    ((255u32.wrapping_sub(sum & 0xFF)) & 0xFF) as u8
}

/// Reproduces HidDev's convention: a numbered report keeps its id at [0] (Read strips only a
/// zero leading byte), so replies from the ids in `ids` need one byte skipped.
fn starts_with_report_id(reply: &[u8], ids: &[u8]) -> bool {
    if reply.len() < 2 {
        return false;
    }
    ids.iter().any(|&id| id != 0 && reply[0] == id)
}

fn skip_report_id(reply: &[u8], report_id: u8) -> usize {
    if starts_with_report_id(reply, &[report_id]) {
        1
    } else {
        0
    }
}

fn plausible(level: i32) -> bool {
    (0..=100).contains(&level)
}

// ---- requests ------------------------------------------------------------------------------------
// Each builder returns the request body WITHOUT the report id; the caller prepends data[0] =
// report id and the transport zero-pads to the collection's report length.

fn build_da_request(cmd: u8, report_id: u8) -> Vec<u8> {
    // 3 = DeviceOnLine, 4 = BatteryLevel.
    let mut out = vec![0u8; 16];
    out[0] = cmd;
    out[15] = da_checksum(&out, report_id);
    out
}

fn build_king_request(cmd: u8) -> Vec<u8> {
    // [11][00][len=1][01][00][01][00][command] -- the client always sends a one-byte body.
    let mut out = vec![0u8; 8];
    out[0] = 0x11;
    out[2] = 0x01;
    out[3] = 0x01;
    out[5] = 0x01;
    out[7] = cmd; // 8 = GetUserMouseConfig (also carries the level)
    out
}

fn build_kc2_request(cmd: u8) -> Vec<u8> {
    let mut out = vec![0u8; 32];
    out[0] = cmd; // 6 = GetDeviceInfo
    out
}

fn build_ldms_request(cmd: u8, sub: u8) -> Vec<u8> {
    let mut out = vec![0u8; 32];
    out[0] = cmd; // 2 = GetDeviceInfo
    out[1] = sub; // 37 = battery
    out
}

fn build_yongjiaxin_request(cmd: u8) -> Vec<u8> {
    let mut out = vec![0u8; 64];
    out[0] = 0x55;
    out[1] = cmd; // 0x30 = GetBattery
    out
}

fn build_tjx_request(cmd: u8) -> Vec<u8> {
    let mut out = vec![0u8; 63];
    out[0] = cmd; // 0x30 = GetBattery
    out[1] = 0x02; // protocol version marker
    out[3] = 2; // payload length; read requests leave the checksum at byte 2 as zero
    out
}

fn build_weisheng_request(cmd: u8) -> Vec<u8> {
    // The client sends exactly seven bytes here, not the 520-byte length of the feature-report
    // families: [0][0][command][6][0][0][0].
    vec![0, 0, cmd, 6, 0, 0, 0] // 26 = GetBatterLevel
}

fn build_beiying_feature_request(cmd: u8) -> Vec<u8> {
    // 520-byte feature report: [cmd][0][0][1][0][2][0] then zero padding.
    let mut out = vec![0u8; 520];
    out[0] = cmd; // 135 = GetBattery on the wired N75V2 / V87Pro
    out[3] = 0x01;
    out[5] = 0x02;
    out
}

fn build_beiying_output_request(cmd: u8, sub: u8, report_id: u8) -> Vec<u8> {
    // 19-byte frame for the 2.4 GHz dongle channel, closed by (reportId + sum) & 0xFF.
    let mut out = vec![0u8; 19];
    out[0] = cmd; // 74 = battery
    out[1] = sub;
    let mut sum = report_id as u32;
    for &b in &out[..18] {
        sum += b as u32;
    }
    out[18] = (sum & 0xFF) as u8;
    out
}

fn build_rongyuan_request(cmd: u8) -> Vec<u8> {
    let mut out = vec![0u8; 64];
    out[0] = cmd; // 130 = GetBatterLevel
    out[7] = rongyuan_checksum(&out);
    out
}

fn build_bykeyboard_request(cmd: u8, report_id: u8) -> Vec<u8> {
    // 63-byte packet (64 bytes on wire with reportId):
    // [cmd][param=0][0][total=1][current=0][len=0][0...][checksum]
    let mut out = vec![0u8; 63];
    out[0] = cmd; // 0x87 (135) = getBatteryStatus
    out[3] = 0x01;
    let mut sum = report_id as u32;
    for &b in &out[..62] {
        sum += b as u32;
    }
    out[62] = ((255u32.wrapping_sub(sum & 0xFF)) & 0xFF) as u8;
    out
}

// ---- replies -------------------------------------------------------------------------------------
// `reply` is what HidDev::Read or GetFeature returned: a numbered reply still carries its report
// id at [0]; reports whose id is 0 lose that byte.

fn decode_da(reply: &[u8], report_id: u8) -> Reading {
    let mut r = Reading::new();
    let off = skip_report_id(reply, report_id);
    if reply.len() < off + 9 {
        return r;
    }
    let d = &reply[off..];
    if d[0] != 4 {
        return r; // not a BatteryLevel reply
    }
    let level = d[5] as i32;
    if !plausible(level) {
        return r;
    }
    r.answered = true;
    r.percent = level;
    r.charging = d[6] == 1;
    r.millivolts = ((d[7] as i32) << 8) | d[8] as i32;
    r
}

fn decode_king(reply: &[u8], report_id: u8) -> Reading {
    let mut r = Reading::new();
    let off = skip_report_id(reply, report_id);
    // The client slices the reply at byte 7 and reads the config block from there; the level is
    // nine bytes into that block.
    if reply.len() < off + 7 + 10 {
        return r;
    }
    let d = &reply[off + 7..];
    if d[0] != 8 {
        return r; // GetUserMouseConfig
    }
    let level = d[9] as i32;
    if !plausible(level) {
        return r;
    }
    r.answered = true;
    r.percent = level;
    r.wired = (d[8] & 0x02) == 0;
    r.charging = r.wired;
    r
}

fn decode_kc2(reply: &[u8], report_id: u8) -> Reading {
    let mut r = Reading::new();
    let off = skip_report_id(reply, report_id);
    if reply.len() < off + 20 {
        return r;
    }
    let d = &reply[off..];
    if d[0] != 6 {
        return r; // GetDeviceInfo
    }
    let level = (127 & d[19]) as i32;
    if !plausible(level) {
        return r;
    }
    r.answered = true;
    r.percent = level;
    r
}

fn decode_ldms(reply: &[u8], report_id: u8) -> Reading {
    let mut r = Reading::new();
    let off = skip_report_id(reply, report_id);
    if reply.len() < off + 3 {
        return r;
    }
    let d = &reply[off..];
    // Either the solicited GetDeviceInfo reply (code 2, sub 37) or the unsolicited 0x50 status.
    if d[0] == 2 && d[1] == 37 {
        let level = d[2] as i32;
        if !plausible(level) {
            return r;
        }
        r.answered = true;
        r.percent = level;
        return r;
    }
    if d[0] == 0x50 && reply.len() >= off + 8 {
        let level = d[7] as i32;
        if !plausible(level) {
            return r;
        }
        r.answered = true;
        r.percent = level;
        r.wired = d[1] == 0 && d[2] == 0;
        r.charging = r.wired;
        return r;
    }
    r
}

fn decode_yongjiaxin(reply: &[u8], report_id: u8) -> Reading {
    let mut r = Reading::new();
    let off = skip_report_id(reply, report_id);
    if reply.len() < off + 10 {
        return r;
    }
    let d = &reply[off..];
    if d[0] != 0x55 || d[1] != 0x30 {
        return r;
    }
    // The client jumps to byte 8 of the frame: [0] is the level, [1] is set on a cable link.
    let level = d[8] as i32;
    if !plausible(level) {
        return r;
    }
    r.answered = true;
    r.percent = level;
    r.wired = d[9] == 1;
    r.charging = r.wired;
    r
}

fn decode_tjx(reply: &[u8], report_id: u8) -> Reading {
    let mut r = Reading::new();
    let off = skip_report_id(reply, report_id);
    if reply.len() < off + 9 {
        return r;
    }
    let d = &reply[off..];
    if d[0] != 0x30 || d[1] != 0x02 {
        return r;
    }
    if d[3] < 2 {
        return r; // a zero-length payload is not a battery answer
    }
    let level = d[7] as i32;
    if !plausible(level) {
        return r;
    }
    r.answered = true;
    r.percent = level;
    r.charging = d[8] == 1;
    r
}

fn decode_weisheng(reply: &[u8], report_id: u8) -> Reading {
    let mut r = Reading::new();
    let off = skip_report_id(reply, report_id);
    if reply.len() < off + 9 {
        return r;
    }
    let d = &reply[off..];
    if d[2] != 26 {
        return r; // GetBatterLevel echoes at +2 for this family
    }
    if d[3] == 0xFF {
        return r; // refused: the board is asleep (or its config block is invalid)
    }
    let level = d[7] as i32;
    if !plausible(level) {
        return r;
    }
    r.answered = true;
    r.percent = level;
    r
}

fn decode_beiying_feature(reply: &[u8], _report_id: u8) -> Reading {
    let mut r = Reading::new();
    let ids = [6u8, 9];
    let off = if starts_with_report_id(reply, &ids) { 1 } else { 0 };
    if reply.len() < off + 9 {
        return r;
    }
    // A feature report has no command echo at [0]: the level is simply at +8.
    let level = reply[off + 8] as i32;
    if !plausible(level) {
        return r;
    }
    r.answered = true;
    r.percent = level;
    r
}

fn decode_beiying_output(reply: &[u8], _report_id: u8) -> Reading {
    let mut r = Reading::new();
    let ids = [19u8];
    let off = if starts_with_report_id(reply, &ids) { 1 } else { 0 };
    if reply.len() < off + 5 {
        return r;
    }
    let d = &reply[off..];
    if d[0] != 0x4A {
        return r; // battery reply marker
    }
    let level = d[4] as i32;
    if !plausible(level) {
        return r;
    }
    r.answered = true;
    r.percent = level;
    r
}

fn decode_rongyuan(reply: &[u8], _report_id: u8) -> Reading {
    let mut r = Reading::new();
    // This family talks over feature report id 0, whose leading id byte HidDev drops; a reply
    // that still carries an id therefore has to keep it rather than skip another byte.
    if reply.is_empty() {
        return r;
    }
    let d = reply;
    // GetBatterLevel(130) is normally answered with the command echoed in front of the level.
    // Some SKUs send the bare level instead, so that shape is accepted too -- but only while
    // the value is a percentage, so a stray status frame cannot be mistaken for 0x51 = 81%.
    if reply.len() >= 2 && d[0] == 130 && plausible(d[1] as i32) {
        r.answered = true;
        r.percent = d[1] as i32;
        return r;
    }
    if plausible(d[0] as i32) && d[0] != 130 {
        r.answered = true;
        r.percent = d[0] as i32;
        return r;
    }
    r
}

fn decode_bykeyboard(reply: &[u8], report_id: u8) -> Reading {
    let mut r = Reading::new();
    let off = skip_report_id(reply, report_id);
    if reply.len() < off + 63 {
        return r;
    }
    let d = &reply[off..];
    if d[0] != 0x87 || d[1] != 0x00 || d[3] != 0x01 || d[4] != 0x00 || d[5] < 2 {
        return r;
    }
    let mut sum = report_id as u32;
    for &b in &d[..62] {
        sum += b as u32;
    }
    if d[62] != ((255u32.wrapping_sub(sum & 0xFF)) & 0xFF) as u8 {
        return r;
    }
    let level = d[6] as i32;
    if !plausible(level) {
        return r;
    }
    r.answered = true;
    r.percent = level;
    r.charging = ((d[7] & 0xF0) >> 4) != 0;
    r
}

// ---- client dispatch ------------------------------------------------------------------------------

/// The kc2 mice keep reportId 0 in the client's device list and pick 179/181 at runtime, so the
/// id used for the wire is not always the one in the table.
fn wire_report_id(e: &DeviceEntry) -> u8 {
    if e.family == Family::Kc2 {
        179
    } else {
        e.report_id
    }
}

/// Report ids a family may answer on (reads and writes use different ids on the kc2 mice).
fn reply_ids(e: &DeviceEntry) -> (u8, u8) {
    match e.family {
        Family::Kc2 => (179, 181),
        Family::Beiying => {
            if e.channel == Channel::Feature {
                (6, 9)
            } else {
                (19, 0)
            }
        }
        _ => (wire_report_id(e), 0),
    }
}

fn build_request(e: &DeviceEntry) -> Vec<u8> {
    match e.family {
        Family::Da => build_da_request(4, wire_report_id(e)),
        Family::King => build_king_request(8),
        Family::Kc2 => build_kc2_request(6),
        Family::LdMs => build_ldms_request(2, 37),
        Family::Yongjiaxin => build_yongjiaxin_request(0x30),
        Family::Tjx => build_tjx_request(0x30),
        Family::Weisheng => build_weisheng_request(26),
        Family::Beiying => {
            if e.channel == Channel::Feature {
                build_beiying_feature_request(135)
            } else {
                build_beiying_output_request(0x4A, 0x01, wire_report_id(e))
            }
        }
        Family::Rongyuan => build_rongyuan_request(130),
        Family::ByKeyboard => build_bykeyboard_request(0x87, wire_report_id(e)),
    }
}

fn decode(e: &DeviceEntry, reply: &[u8]) -> Reading {
    let (first, second) = reply_ids(e);
    let pick = |report_id: u8| match e.family {
        Family::Da => decode_da(reply, report_id),
        Family::King => decode_king(reply, report_id),
        Family::Kc2 => decode_kc2(reply, report_id),
        Family::LdMs => decode_ldms(reply, report_id),
        Family::Yongjiaxin => decode_yongjiaxin(reply, report_id),
        Family::Tjx => decode_tjx(reply, report_id),
        Family::Weisheng => decode_weisheng(reply, report_id),
        Family::Beiying => {
            if e.channel == Channel::Feature {
                decode_beiying_feature(reply, report_id)
            } else {
                decode_beiying_output(reply, report_id)
            }
        }
        Family::Rongyuan => decode_rongyuan(reply, report_id),
        Family::ByKeyboard => decode_bykeyboard(reply, report_id),
    };
    let mut r = pick(first);
    if !r.answered && second != 0 {
        r = pick(second);
    }
    r
}

fn with_report_id(report_id: u8, body: &[u8]) -> Vec<u8> {
    let mut w = Vec::with_capacity(body.len() + 1);
    w.push(report_id);
    w.extend_from_slice(body);
    w
}

/// Reads input reports until one decodes, or the deadline passes. Unrelated frames (mouse
/// motion, key presses) are expected and simply skipped.
fn read_reading(d: &mut dyn HidIo, e: &DeviceEntry, out: &mut Reading, timeout_ms: u64) -> bool {
    let end = now_ms() + timeout_ms;
    loop {
        let left = end as i64 - now_ms() as i64;
        if left <= 0 {
            return false;
        }
        let mut r = Vec::new();
        if d.read(&mut r, left as u32) < 0 {
            return false;
        }
        let got = decode(e, &r);
        if got.answered {
            *out = got;
            return true;
        }
    }
}

/// Output-report query: write, then wait for the matching input report.
fn query_output(d: &mut dyn HidIo, e: &DeviceEntry, out: &mut Reading, timeout_ms: u64) -> bool {
    let body = build_request(e);
    d.flush();
    if !d.write(&with_report_id(wire_report_id(e), &body), 500) {
        return false;
    }
    read_reading(d, e, out, timeout_ms)
}

/// Feature-report query: SetFeature carries the request, GetFeature returns the answer.
fn query_feature(d: &mut dyn HidIo, e: &DeviceEntry, out: &mut Reading, timeout_ms: u64) -> bool {
    let body = build_request(e);
    if !d.set_feature(&with_report_id(wire_report_id(e), &body)) {
        return false;
    }
    // The keyboard families assemble the answer after the request arrives.
    sleep_ms((timeout_ms.min(400) / 4) as u32);
    for _ in 0..3 {
        let mut r = Vec::new();
        if !d.get_feature(wire_report_id(e), &mut r) {
            return false;
        }
        let got = decode(e, &r);
        if got.answered {
            *out = got;
            return true;
        }
        sleep_ms(60);
    }
    false
}

/// The Neon75 family parks device replies in the receiver until they are fetched with 0xF7
/// (read the queue status, whose byte 1 is the receiver's own view of the level) and 0xFC (take
/// the device payload). Both are read-only; without them a 2.4 GHz keyboard never answers.
fn rongyuan_fetch(d: &mut dyn HidIo, out: &mut Reading) -> bool {
    let mut frame = vec![0u8; 64];
    frame[0] = 0xF7;
    frame[7] = ((255u32.wrapping_sub(frame[0] as u32)) & 0xFF) as u8;
    if !d.set_feature(&with_report_id(0, &frame)) {
        return false;
    }
    sleep_ms(150);
    let mut r = Vec::new();
    if !d.get_feature(0, &mut r) || r.len() < 2 {
        return false;
    }
    // r[0] is the report id 0 that hidapi keeps for numbered reads; GetFeature(0) returns the
    // report starting at its own id byte, so the level is at r[1].
    let level = r[1] as i32;
    if plausible(level) {
        out.answered = true;
        out.percent = level;
    }
    // Queue the device payload so the following GetFeature(130) can decode it.
    frame[0] = 0xFC;
    frame[7] = ((255u32.wrapping_sub(frame[0] as u32)) & 0xFF) as u8;
    let _ = d.set_feature(&with_report_id(0, &frame));
    sleep_ms(30);
    out.answered
}

/// Picks the collection that actually speaks the family's protocol: the exact vendor page from
/// the client's device list, plus a report length big enough for the request.
fn candidates(ctx: &PollContext, e: &DeviceEntry) -> Vec<HidColl> {
    ctx.find(e.vid, e.pid, |c| {
        if c.page() != e.usage_page || c.usage() != e.usage {
            return false;
        }
        if e.channel == Channel::Feature {
            c.feat_len() >= 9
        } else {
            c.out_len() >= 8 && c.in_len() >= 8
        }
    })
}

fn is_keyboard_family(f: Family) -> bool {
    matches!(
        f,
        Family::Tjx | Family::Weisheng | Family::Beiying | Family::Rongyuan | Family::ByKeyboard
    )
}

fn kind_of(e: &DeviceEntry) -> DeviceKind {
    if is_keyboard_family(e.family) {
        DeviceKind::Keyboard
    } else {
        DeviceKind::Mouse
    }
}

fn kind_name(e: &DeviceEntry, product: &str) -> String {
    if product.is_empty() {
        if is_keyboard_family(e.family) {
            "VGN wireless keyboard".into()
        } else {
            "VGN wireless mouse".into()
        }
    } else {
        product.to_string()
    }
}

pub fn poll_vgn(ctx: &mut PollContext) {
    // ZHOU headset on the 372E:10BB dongle (not in the client's device table).
    if !ctx.is_claimed(ZHOU_VID, ZHOU_WIRELESS_PID) {
        for c in ctx.find(ZHOU_VID, ZHOU_WIRELESS_PID, |c| {
            c.page() == 0x000C && c.usage() == 0x0001 && c.out_len() >= 63 && c.in_len() >= 3
        }) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let Some(pct) = zhou_query(&mut *d) else { continue };
            let mut s = DeviceStatus::default();
            s.key = "vgn:zhou".into();
            s.name = hid_product(&c);
            if s.name.is_empty() {
                s.name = "VGN OMNISOUND (ZHOUTING)".into();
            }
            s.kind = DeviceKind::Headset;
            s.via = "2.4 GHz receiver".into();
            s.percent = clamp100(pct);
            // the dongle answers while the headset is awake; keep the last value otherwise
            s.grace_sec = 1800;
            ctx.add(s, ZHOU_VID, ZHOU_WIRELESS_PID);
            break;
        }
    }

    // One attempt per distinct product id; the table holds both the wired and the dongle ids.
    let mut products: Vec<(u16, u16)> = Vec::new();
    for c in &ctx.colls {
        if find_entry(c.vid, c.pid).is_none() {
            continue;
        }
        let key = (c.vid, c.pid);
        if !products.contains(&key) {
            products.push(key);
        }
    }

    for (vid, pid) in products {
        let Some(e) = find_entry(vid, pid) else { continue };
        if ctx.is_claimed(vid, pid) {
            continue;
        }
        for c in candidates(ctx, e) {
            let feature = e.channel == Channel::Feature;
            let opened = if feature {
                ctx.open_feature_only(&c)
            } else {
                ctx.open(&c)
            };
            let Some(mut d) = opened else { continue };

            let mut r = Reading::new();
            let mut ok = if feature {
                query_feature(&mut *d, e, &mut r, 1000)
            } else {
                query_output(&mut *d, e, &mut r, 1000)
            };
            // The Da mice want an online probe before the level; a sleeping mouse ignores the
            // first request. One retry covers that without stretching the poll budget.
            if !ok {
                match e.family {
                    Family::Da => {
                        let probe = with_report_id(
                            wire_report_id(e),
                            &build_da_request(3, wire_report_id(e)),
                        );
                        let _ = d.write(&probe, 500);
                        let _ = read_reading(&mut *d, e, &mut r, 300);
                    }
                    Family::Rongyuan => {
                        ok = rongyuan_fetch(&mut *d, &mut r);
                    }
                    _ => {}
                }
                if !ok && e.family != Family::Rongyuan {
                    ok = if feature {
                        query_feature(&mut *d, e, &mut r, 900)
                    } else {
                        query_output(&mut *d, e, &mut r, 900)
                    };
                }
            }
            if !ok {
                continue;
            }

            let mut s = DeviceStatus::default();
            s.key = format!("vgn:{}:{}:{}", hex4(vid), hex4(pid), family_key(e.family));
            s.name = kind_name(e, &hid_product(&c));
            s.kind = kind_of(e);
            s.via = if e.receiver {
                "2.4 GHz receiver".into()
            } else if r.wired {
                "USB cable".into()
            } else {
                "USB".into()
            };
            s.percent = r.percent;
            s.charging = r.charging;
            s.millivolts = r.millivolts;
            // VGN devices only refresh their level every few seconds; keep the last value across
            // the 60 s poll when the device naps.
            s.grace_sec = 1800;
            ctx.add(s, vid, pid);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{test_seam, HidCaps, HidColl};

    fn coll(vid: u16, pid: u16, page: u16, usage: u16, in_len: u16, out_len: u16, feat_len: u16) -> HidColl {
        HidColl {
            path: format!("vgn-{vid:04X}-{pid:04X}"),
            vid,
            pid,
            caps: HidCaps {
                usage_page: page,
                usage,
                input_report_byte_length: in_len,
                output_report_byte_length: out_len,
                feature_report_byte_length: feat_len,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    // ---- ZHOU headset --------------------------------------------------------------------------------

    #[test]
    fn zhou_accepts_numbered_and_unnumbered_replies() {
        assert_eq!(zhou_parse_battery(&[0x55, 0x65, 87]), Some(87));
        assert_eq!(zhou_parse_battery(&[0x65, 42]), Some(42)); // unnumbered: no report id byte
        assert_eq!(zhou_parse_battery(&[0x55, 0x65, 101]), None); // percent over 100
        assert_eq!(zhou_parse_battery(&[0x55, 0x66, 50]), None); // wrong command
        assert_eq!(zhou_parse_battery(&[0x56, 0x65, 50]), None); // wrong report id
        assert_eq!(zhou_parse_battery(&[0x65]), None); // too short
    }

    #[test]
    fn zhou_headset_is_listed_on_the_dongle() {
        // 372E:10BB, control collection 000C:0001 (32-byte in, 64-byte out).
        let mut io = MockFactory::new()
            .with_expected_writes(vec![vec![0x55, 0x65, 0x01]])
            .with_reads(vec![vec![0x55, 0x65, 87]]);
        let c = coll(0x372E, 0x10BB, 0x000C, 0x0001, 32, 64, 0);
        let mut ctx = test_ctx(c, &mut io);
        test_seam::with_product("VGN ZHOUTING", || poll_vgn(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "vgn:zhou");
        assert_eq!(s.name, "VGN ZHOUTING");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 87);
        assert!(!s.charging); // V HUB forces charging = false for this dongle
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(0x372E, 0x10BB));
    }

    #[test]
    fn zhou_battery_frame_behind_other_notifications_is_found() {
        // The reply can arrive behind other notifications: the 300 ms listen loop skips them.
        let mut io = MockFactory::new().with_reads(vec![
            vec![0x55, 0x01, 0x00], // unrelated input report
            vec![0x55, 0x65, 33],
        ]);
        let c = coll(0x372E, 0x10BB, 0x000C, 0x0001, 32, 64, 0);
        let mut ctx = test_ctx(c, &mut io);
        poll_vgn(&mut ctx);
        assert_eq!(ctx.out[0].percent, 33);
    }

    #[test]
    fn zhou_silent_dongle_is_not_listed() {
        let mut io = MockFactory::new(); // no reply at all
        let c = coll(0x372E, 0x10BB, 0x000C, 0x0001, 32, 64, 0);
        let mut ctx = test_ctx(c, &mut io);
        poll_vgn(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(0x372E, 0x10BB));
    }

    // ---- family protocol unit tests ---------------------------------------------------------------------

    #[test]
    fn da_request_checksum_and_decode() {
        // 16-byte frame, cmd 4 (BatteryLevel), closed by 85 - sum(bytes 0..14) - report id.
        let body = build_da_request(4, 8);
        assert_eq!(body.len(), 16);
        assert_eq!(body[0], 4);
        assert_eq!(body[15], (85 - 4 - 8) as u8); // 73

        // Reply: numbered with id 8, or unnumbered with report id 0.
        let da_reply = |level: u8, chg: u8, mv: u16| {
            let mut v = vec![0u8; 15];
            v[0] = 4;
            v[5] = level;
            v[6] = chg;
            v[7] = (mv >> 8) as u8;
            v[8] = (mv & 0xFF) as u8;
            v
        };
        let r = decode_da(&with_report_id(8, &da_reply(50, 1, 300)), 8);
        assert!(r.answered && r.percent == 50 && r.charging && r.millivolts == 300);
        let r = decode_da(&da_reply(99, 0, 0), 0);
        assert!(r.answered && r.percent == 99 && !r.charging);
        // A reply that arrives unnumbered (id 0 keeps no id byte) decodes the same way.
        let r = decode_da(&da_reply(0, 0, 0), 0);
        assert!(r.answered && r.percent == 0);
        // Not a BatteryLevel reply: no answer.
        let mut wrong = da_reply(50, 0, 0);
        wrong[0] = 5;
        assert!(!decode_da(&wrong, 0).answered);
    }

    #[test]
    fn king_kc2_ldms_yongjiaxin_decoders() {
        // King: [11][00][01][01][00][01][00][08]; the reply's config block starts at byte 7,
        // the GetUserMouseConfig echo sits at its offset 0 and the level nine bytes in.
        let body = build_king_request(8);
        assert_eq!(body, vec![0x11, 0x00, 0x01, 0x01, 0x00, 0x01, 0x00, 0x08]);
        let mut reply = vec![0u8; 24];
        reply[7] = 8;      // d[0]: GetUserMouseConfig echo
        reply[7 + 9] = 66; // d[9]: level
        let r = decode_king(&reply, 0);
        assert!(r.answered && r.percent == 66);
        assert!(r.wired && r.charging); // (d[8] & 0x02) == 0 -> cable link

        // Kc2: level masked to 7 bits at [19]; wire id is 179, not the table's 0.
        let e = find_entry(0x391D, 0x1023).unwrap();
        assert_eq!(wire_report_id(e), 179);
        assert_eq!(reply_ids(e), (179, 181));
        let mut reply = vec![0u8; 20];
        reply[0] = 6;
        reply[19] = 0x80 | 45; // high bit is not part of the level
        let r = decode_kc2(&reply, 179);
        assert!(r.answered && r.percent == 45);

        // LdMs: solicited (2, 37) or unsolicited 0x50 status.
        let mut reply = vec![0u8; 3];
        reply[0] = 2;
        reply[1] = 37;
        reply[2] = 88;
        let r = decode_ldms(&reply, 0);
        assert!(r.answered && r.percent == 88);
        let mut reply = vec![0u8; 8];
        reply[0] = 0x50;
        reply[7] = 12;
        let r = decode_ldms(&reply, 0);
        assert!(r.answered && r.percent == 12 && r.wired && r.charging);

        // Yongjiaxin: level at byte 8 of the 0x55/0x30 reply, cable flag at byte 9.
        let mut reply = vec![0u8; 10];
        reply[0] = 0x55;
        reply[1] = 0x30;
        reply[8] = 77;
        reply[9] = 1; // cable link
        let r = decode_yongjiaxin(&reply, 0);
        assert!(r.answered && r.percent == 77 && r.wired && r.charging);
    }

    #[test]
    fn tjx_weisheng_gates() {
        // Tjx: 0x30/0x02 echo, payload length at [3] must be >= 2, level at [7].
        let mut reply = vec![0u8; 9];
        reply[0] = 0x30;
        reply[1] = 0x02;
        reply[3] = 2;
        reply[7] = 91;
        reply[8] = 1;
        let r = decode_tjx(&reply, 0);
        assert!(r.answered && r.percent == 91 && r.charging);
        reply[3] = 0; // zero-length payload: not a battery answer
        assert!(!decode_tjx(&reply, 0).answered);

        // Weisheng: command echoes at +2; 0xFF at [3] means "refused" (board asleep), never 0%.
        let mut reply = vec![0u8; 9];
        reply[2] = 26;
        reply[7] = 55;
        let r = decode_weisheng(&reply, 0);
        assert!(r.answered && r.percent == 55);
        reply[3] = 0xFF;
        assert!(!decode_weisheng(&reply, 0).answered);
        let req = build_weisheng_request(26);
        assert_eq!(req, vec![0x00, 0x00, 26, 6, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn beiying_feature_and_output_decoders() {
        // Feature channel answers on ids 6/9: no command echo, level at +8.
        let req = build_beiying_feature_request(135);
        assert_eq!(req.len(), 520);
        assert_eq!(req[0], 135);
        assert_eq!(req[3], 0x01);
        assert_eq!(req[5], 0x02);
        let mut reply = vec![0u8; 9];
        reply[8] = 63;
        let r = decode_beiying_feature(&reply, 6);
        assert!(r.answered && r.percent == 63);
        // Numbered on id 9: skip the id byte, level still at +8 of the payload.
        let r = decode_beiying_feature(&with_report_id(9, &reply), 9);
        assert!(r.answered && r.percent == 63);

        // Output channel (dongle): 0x4A marker, level at [4]; reply id 19.
        let req = build_beiying_output_request(0x4A, 0x01, 19);
        assert_eq!(req.len(), 19);
        assert_eq!(req[18], (19 + 0x4A + 0x01) as u8); // (reportId + sum) & 0xFF
        let mut reply = vec![0u8; 5];
        reply[0] = 0x4A;
        reply[4] = 71;
        let r = decode_beiying_output(&with_report_id(19, &reply), 19);
        assert!(r.answered && r.percent == 71);
    }

    #[test]
    fn rongyuan_accepts_echoed_and_bare_levels() {
        // GetBatterLevel(130) echoed in front of the level.
        let r = decode_rongyuan(&[130, 44], 0);
        assert!(r.answered && r.percent == 44);
        // Bare level (some SKUs), only while it is a percentage.
        let r = decode_rongyuan(&[57], 0);
        assert!(r.answered && r.percent == 57);
        // A stray status frame (0x51 = 81) is not mistaken for a bare level over 130... but 81
        // IS a percentage, so the bare shape accepts it; 0xFF is not.
        assert!(!decode_rongyuan(&[0xFF], 0).answered);
        // Request frame: 64 bytes, cmd 130, checksum 255 - sum(bytes 0..6) at [7].
        let req = build_rongyuan_request(130);
        assert_eq!(req.len(), 64);
        assert_eq!(req[0], 130);
        assert_eq!(req[7], (255 - 130) as u8);
    }

    #[test]
    fn bykeyboard_checksum_roundtrip() {
        // 63-byte packet closed by 255 - (reportId + sum(bytes 0..61)).
        let req = build_bykeyboard_request(0x87, 9);
        assert_eq!(req.len(), 63);
        assert_eq!(req[0], 0x87);
        assert_eq!(req[3], 0x01);
        let expected = ((255u32 - (9 + 0x87 + 1) as u32) & 0xFF) as u8;
        assert_eq!(req[62], expected);

        // Reply with the same checksum: level at [6], charging in the high nibble of [7].
        let mut reply = vec![0u8; 63];
        reply[0] = 0x87;
        reply[3] = 0x01;
        reply[4] = 0x00;
        reply[5] = 2;
        reply[6] = 80;
        reply[7] = 0x10; // charging
        let mut sum = 9u32;
        for &b in &reply[..62] {
            sum += b as u32;
        }
        reply[62] = ((255u32 - (sum & 0xFF)) & 0xFF) as u8;
        let r = decode_bykeyboard(&reply, 9);
        assert!(r.answered && r.percent == 80 && r.charging);
        // Bad checksum: no answer.
        reply[62] ^= 0xFF;
        assert!(!decode_bykeyboard(&reply, 9).answered);
    }

    // ---- family poll tests ---------------------------------------------------------------------------------

    #[test]
    fn da_mouse_is_polled_over_output_reports() {
        // 3554:F502 (Da, Output, FF02:0002, report id 8): write the 16-byte BatteryLevel request,
        // read the numbered reply.
        let req = with_report_id(8, &build_da_request(4, 8));
        let mut reply = vec![0u8; 15];
        reply[0] = 4;
        reply[5] = 50;
        reply[6] = 1;
        reply[7] = 0x01;
        reply[8] = 0x2C; // 300 mV
        let mut io = MockFactory::new()
            .with_expected_writes(vec![req])
            .with_reads(vec![with_report_id(8, &reply)]);
        let mut ctx = test_ctx(coll(0x3554, 0xF502, 0xFF02, 2, 64, 64, 0), &mut io);
        poll_vgn(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "vgn:3554:F502:da");
        assert_eq!(s.name, "VGN wireless mouse"); // no product string: family default
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "USB"); // not the receiver id, not a cable link
        assert_eq!(s.percent, 50);
        assert!(s.charging);
        assert_eq!(s.millivolts, 300);
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(0x3554, 0xF502));
    }

    #[test]
    fn da_sleeping_mouse_gets_a_probe_and_one_retry() {
        // A sleeping mouse ignores the first request: online probe (cmd 3), then one retry.
        let req4 = with_report_id(8, &build_da_request(4, 8));
        let req3 = with_report_id(8, &build_da_request(3, 8));
        let mut io = MockFactory::new()
            .with_expected_writes(vec![req4.clone(), req3, req4])
            .with_reads(vec![]); // nothing ever answers
        let mut ctx = test_ctx(coll(0x3554, 0xF502, 0xFF02, 2, 64, 64, 0), &mut io);
        poll_vgn(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.writes().len(), 3);
    }

    #[test]
    fn rongyuan_keyboard_fetches_the_parked_reply() {
        // 3151:502D (Rongyuan, Feature, FFFF:0002, id 0): the first query gets nothing, then
        // rongyuan_fetch's 0xF7 read returns the receiver's own view of the level.
        let garbage = vec![0xFFu8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let mut io = MockFactory::new().with_feature_reads(vec![
            garbage.clone(),
            garbage.clone(),
            garbage,
            vec![0x00, 62, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0xF7 reply: level at r[1]
        ]);
        let mut ctx = test_ctx(coll(0x3151, 0x502D, 0xFFFF, 2, 0, 0, 64), &mut io);
        poll_vgn(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "vgn:3151:502D:rongyuan");
        assert_eq!(s.name, "VGN wireless keyboard");
        assert_eq!(s.kind, DeviceKind::Keyboard);
        assert_eq!(s.via, "USB"); // 502D is not the dongle id
        assert_eq!(s.percent, 62);
        assert_eq!(s.grace_sec, 1800);
        // Three set_feature calls: the query, then 0xF7 and 0xFC.
        assert_eq!(io.writes().len(), 3);
        assert_eq!(io.writes()[0][0], 0);
        assert_eq!(io.writes()[0][1], 130);
        assert_eq!(io.writes()[1][1], 0xF7);
        assert_eq!(io.writes()[2][1], 0xFC);
    }

    #[test]
    fn unlisted_pids_are_ignored() {
        // 36F9 is XIBERIA's: not in the VGN table, so nothing is opened.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll(0x36F9, 0xC001, 0xFF02, 2, 64, 64, 0), &mut io);
        poll_vgn(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
