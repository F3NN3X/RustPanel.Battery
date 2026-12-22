//! Scyrox V12M on its 2.4 GHz receiver 395A:0006 (issue #1380). Only this exact id is handled:
//! the Scyrox V6S / V8S on the same vendor id (receiver 000E, cable 000B / 000C) answer a
//! different status command (2E 00 03), and the older V6 / V8 sit on Compx's 3554.
//! Read-only profile read from Scyrox's S-Center 2.0 web driver, on the vendor collection
//! FF00:0002 of interface 2 (64-byte input and output reports):
//!   Output report 08: [08][01][00 ...][checksum], checksum = low byte of 08 + 01 = 09 in the
//!   last byte.
//!   The receiver answers with a stream of 64-byte input reports 08 (one 08 01 frame per
//!   profile plus axis frames 23 / 25, ended by an 08 01 frame with [3] = 0). The frame of the
//!   active profile has [1] = 01, [3] != 0, [4] = active profile = [5] (profile in this frame,
//!   0..3), [7] = DPI stage count 1..5, [62] = 0 (1 = error), and the battery percent at [20]
//!   (after five 16-bit DPI values and the polling rate).
//!   The protocol has no charging field that the sources confirm, so charging is not shown.
//! From late-autumn-gif/mousedock (MIT): ReferenceBatteryProtocol.cs / ScyroxV12Dpi.cs, profile
//! 395A:0006 FF00:0002 with tests in ReferenceBatteryRegression.cs; the same frame and checks
//! in MoFeng2223/BrimDeck (src/BrimDeck.Core/Brands/Scyrox.cs). Nothing here writes settings:
//! command 01 only reads the profiles.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, HidIo, PollContext};
use crate::win::now_ms;

const VID: u16 = 0x395A;
const V12M_RECEIVER: u16 = 0x0006;
const REPORT_LEN: usize = 64;
const REPLY_TIMEOUT_MS: u64 = 1500;

/// True when the frame is an 08 01 profile frame of the active profile (the gate checks of
/// ReadBattery); [20] then holds the battery percent.
fn is_active_profile_frame(r: &[u8]) -> bool {
    r.len() == REPORT_LEN
        && r[0] == 0x08
        && r[1] == 0x01
        && r[3] != 0
        && r[62] != 1
        && r[4] <= 3
        && r[4] == r[5]
        && (1..=5).contains(&r[7])
}

/// Writes the read-profiles request (checksum = low byte of 08 + 01 = 09 in the last byte),
/// then walks the frame stream until the active profile's frame or the stream's end marker.
/// -1 when there is no valid reply (mouse asleep / off, or an invalid level).
fn read_battery(d: &mut dyn HidIo) -> i32 {
    let mut req = vec![0u8; REPORT_LEN];
    req[0] = 0x08;
    req[1] = 0x01; // read profiles (current configuration)
    req[63] = 0x09; // low byte of 08 + 01
    d.flush();
    if !d.write(&req, 500) {
        return -1;
    }
    let end = now_ms() + REPLY_TIMEOUT_MS;
    let mut pct = -1;
    loop {
        let now = now_ms();
        if now >= end {
            break;
        }
        let mut r = Vec::new();
        if d.read(&mut r, (end - now) as u32) < 0 {
            break;
        }
        if r.len() != REPORT_LEN || r[0] != 0x08 || r[1] != 0x01 {
            continue; // axis frames, other replies
        }
        if r[3] == 0 {
            break; // end of the stream (or our own request echoed back)
        }
        if !is_active_profile_frame(&r) {
            continue; // not the active profile
        }
        if r[20] > 100 {
            break;
        }
        pct = r[20] as i32;
        break;
    }
    d.flush(); // drop the rest of the profile stream
    pct
}

pub fn poll_scyrox(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, V12M_RECEIVER) {
        return;
    }
    for c in ctx.find(VID, V12M_RECEIVER, |c| {
        c.page() == 0xFF00 && c.usage() == 0x0002 && c.out_len() as usize == REPORT_LEN
            && c.in_len() as usize == REPORT_LEN
    }) {
        let Some(mut d) = ctx.open(&c) else { continue };
        let pct = read_battery(d.as_mut());
        if pct < 0 {
            continue; // mouse asleep / off, or no valid reply
        }
        let mut s = DeviceStatus::default();
        s.key = format!("scyrox:{}", hex4(V12M_RECEIVER));
        s.name = "Scyrox V12M".into();
        s.kind = DeviceKind::Mouse;
        s.via = "2.4 GHz receiver".into();
        s.grace_sec = 1800; // keep the last value while the mouse sleeps
        s.percent = pct;
        ctx.add(s, VID, V12M_RECEIVER);
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::{MockFactory, test_ctx};
    use crate::hid::{HidCaps, HidColl};

    fn collection() -> HidColl {
        HidColl {
            path: "scyrox-rx".into(),
            vid: VID,
            pid: V12M_RECEIVER,
            caps: HidCaps {
                usage_page: 0xFF00,
                usage: 0x0002,
                input_report_byte_length: REPORT_LEN as u16,
                output_report_byte_length: REPORT_LEN as u16,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// One 64-byte 08 01 profile frame with the active-profile gate fields set.
    fn profile_frame(profile: u8, percent: u8) -> Vec<u8> {
        let mut r = vec![0u8; REPORT_LEN];
        r[0] = 0x08;
        r[1] = 0x01;
        r[3] = 1; // stream not ended
        r[4] = profile;
        r[5] = profile; // active profile
        r[7] = 3; // DPI stage count
        r[20] = percent;
        r
    }

    #[test]
    fn request_matches_the_web_driver() {
        let mut io = MockFactory::new().with_reads(vec![profile_frame(2, 73)]);
        let probe = io.clone();
        let mut ctx = test_ctx(collection(), &mut io);
        poll_scyrox(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "scyrox:0006");
        assert_eq!(s.name, "Scyrox V12M");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert_eq!(s.via, "2.4 GHz receiver");
        assert_eq!(s.percent, 73);
        assert!(!s.charging); // the protocol has no confirmed charging field
        assert_eq!(s.grace_sec, 1800);
        assert!(ctx.is_claimed(VID, V12M_RECEIVER));
        let w = &probe.writes()[0];
        assert_eq!(w.len(), REPORT_LEN);
        assert_eq!(w[0], 0x08);
        assert_eq!(w[1], 0x01);
        assert_eq!(w[63], 0x09);
        assert!(w[2..63].iter().all(|&b| b == 0));
    }

    #[test]
    fn axis_frames_and_inactive_profiles_are_skipped() {
        // An axis frame (r[1] = 23), an inactive profile frame ([4] != [5]), and an errored
        // frame ([62] = 1) all pass over; the active profile's frame is taken.
        let mut axis = vec![0u8; REPORT_LEN];
        axis[0] = 0x08;
        axis[1] = 23;
        let mut inactive = profile_frame(1, 90);
        inactive[4] = 1;
        inactive[5] = 2;
        let mut errored = profile_frame(2, 90);
        errored[62] = 1;
        let mut io = MockFactory::new().with_reads(vec![
            axis,
            inactive,
            errored,
            profile_frame(0, 42),
        ]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_scyrox(&mut ctx);
        assert_eq!(ctx.out[0].percent, 42);
    }

    #[test]
    fn stream_end_marker_without_a_valid_frame_is_not_listed() {
        // Only the end-of-stream frame (r[3] = 0): nothing valid was read.
        let mut end = vec![0u8; REPORT_LEN];
        end[0] = 0x08;
        end[1] = 0x01; // r[3] = 0 ends the stream
        let mut io = MockFactory::new().with_reads(vec![end]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_scyrox(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(!ctx.is_claimed(VID, V12M_RECEIVER));
    }

    #[test]
    fn invalid_level_aborts_the_stream() {
        // [20] = 101 fails the <= 100 check: ReadBattery aborts and nothing is listed.
        let mut io = MockFactory::new().with_reads(vec![profile_frame(2, 101)]);
        let mut ctx = test_ctx(collection(), &mut io);
        poll_scyrox(&mut ctx);
        assert!(ctx.out.is_empty());
    }

    #[test]
    fn wrong_collection_layout_is_not_opened() {
        let mut coll = collection();
        coll.caps.output_report_byte_length = 63; // must be 64/64
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(coll, &mut io);
        poll_scyrox(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }

    #[test]
    fn other_395a_products_are_not_matched() {
        // The V6S / V8S receiver 000E answers a different command and is not opened here.
        let mut io = MockFactory::new();
        let mut ctx = test_ctx(
            HidColl {
                pid: 0x000E,
                ..collection()
            },
            &mut io,
        );
        poll_scyrox(&mut ctx);
        assert!(ctx.out.is_empty());
        assert_eq!(io.opens(), 0);
    }
}
