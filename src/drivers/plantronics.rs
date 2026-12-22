//! Plantronics / Poly headsets (Voyager 8200 UC) behind the BT600 USB Bluetooth adapter
//! (047F:02E6 / 02EE / 02F7). Ported from HaloBattery (github.com/HeyOkay/HaloBattery,
//! providers/plantronics.py, MIT; confirmed there on hardware), itself from HeadsetControl's
//! plantronics_bt600.hpp. Port of src/drivers/plantronics.cpp.
//!
//! Report 07 on the vendor collection FFA2:0003, 64 bytes, zero-padded:
//!   07 01 01 10 <len> <addr> 00 00 <op> <grp> <item> <value...>
//!   addr 00 = the adapter, 20 = the headset; replies carry 00 (adapter) / 02 (headset).
//! The adapter needs the attach sequence first (output report 06 01, a HELLO to the adapter, a
//! HELLO to the headset). Then GET group 0A item 1A: <level> <level count> <charging>
//! <minutes hi> <minutes lo>, and the percentage is level * 100 / (count - 1). Only the battery
//! is read; no setting is written.

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{clamp100, hex4, HidColl, HidIo, PollContext};

const VID: u16 = 0x047F;
const REPORT: u8 = 0x07;
const ADDR_DONGLE: u8 = 0x00;
const ADDR_HEADSET: u8 = 0x20;
const ADDR_REPLY_DONGLE: u8 = 0x00;
const ADDR_REPLY_HEADSET: u8 = 0x02;
const OP_HELLO: u8 = 0x01;
const OP_GET: u8 = 0x02;
const OP_HELLO_ACK: u8 = 0x08;
const OP_GET_REPLY: u8 = 0x03;
const GRP_HELLO: u8 = 0x01;
const ITEM_HELLO: u8 = 0x02;
const GRP_BATTERY: u8 = 0x0A;
const ITEM_BATTERY: u8 = 0x1A;

const ADAPTER_PIDS: [u16; 3] = [0x02E6, 0x02EE, 0x02F7];

fn is_vendor_collection(c: &HidColl) -> bool {
    c.page() == 0xFFA2 && c.usage() == 0x0003
}

/// 64-byte frame: [07][01][01][10][len][addr][00][00][op][grp][item], zero padded. The length
/// byte is 06 for a GET and 07 otherwise.
fn frame(op: u8, grp: u8, item: u8, addr: u8) -> Vec<u8> {
    let mut f = vec![0u8; 64];
    let len = if op == OP_GET { 0x06 } else { 0x07 };
    let head = [REPORT, 0x01, 0x01, 0x10, len, addr, 0x00, 0x00, op, grp, item];
    f[..head.len()].copy_from_slice(&head);
    f
}

fn is_reply(r: &[u8], op: u8, grp: u8, item: u8, addr: u8) -> bool {
    r.len() > 10
        && r[0] == REPORT
        && r[1] == 0x01
        && r[2] == 0x01
        && r[3] == 0x10
        && r[5] == addr
        && r[9] == grp
        && r[10] == item
        && r[8] == op
}

/// Waits for the reply to (op, grp, item), skipping events; false after 16 reports or a 1 s
/// silence.
fn await_reply(d: &mut dyn HidIo, op: u8, grp: u8, item: u8, addr: u8) -> Option<Vec<u8>> {
    let mut r = Vec::new();
    for _ in 0..16 {
        if d.read(&mut r, 1000) <= 0 {
            return None;
        }
        if is_reply(&r, op, grp, item, addr) {
            return Some(r);
        }
    }
    None
}

/// The attach sequence and the battery GET; false when the headset does not answer (off, out of
/// range or not paired with the adapter).
fn read_battery(d: &mut dyn HidIo) -> Option<(i32, bool)> {
    d.flush();
    d.write(&[0x06, 0x01], 200); // the adapter's attach nudge; harmless if it is already attached
    d.write(&frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_DONGLE), 200);
    // the adapter's HELLO ack is best effort; the headset's must come
    let _ = await_reply(d, OP_HELLO_ACK, GRP_HELLO, ITEM_HELLO, ADDR_REPLY_DONGLE);
    if !d.write(&frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_HEADSET), 200) {
        return None;
    }
    if await_reply(d, OP_HELLO_ACK, GRP_HELLO, ITEM_HELLO, ADDR_REPLY_HEADSET).is_none() {
        return None; // headset off, out of range or not paired with the adapter
    }
    if !d.write(&frame(OP_GET, GRP_BATTERY, ITEM_BATTERY, ADDR_HEADSET), 200) {
        return None;
    }
    let Some(r) = await_reply(d, OP_GET_REPLY, GRP_BATTERY, ITEM_BATTERY, ADDR_REPLY_HEADSET) else {
        return None;
    };
    if r.len() < 14 {
        return None;
    }
    let (level, count) = (r[11] as i32, r[12] as i32);
    if count < 2 || level >= count {
        return None; // not the adapter's own scale
    }
    Some((level * 100 / (count - 1), r[13] != 0))
}

pub fn poll_plantronics(ctx: &mut PollContext) {
    for &pid in &ADAPTER_PIDS {
        if ctx.is_claimed(VID, pid) {
            continue;
        }
        for c in ctx.find(VID, pid, is_vendor_collection) {
            let Some(mut d) = ctx.open(&c) else { continue };
            let Some((percent, charging)) = read_battery(d.as_mut()) else { continue };
            let s = DeviceStatus {
                key: format!("plantronics:{}", hex4(pid)),
                name: "Poly / Plantronics headset".into(),
                kind: DeviceKind::Headset,
                via: "BT600 adapter".into(),
                percent: clamp100(percent),
                charging,
                ..Default::default()
            };
            ctx.add(s, VID, pid);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, HidCaps};

    fn collection(pid: u16) -> HidColl {
        HidColl {
            vid: VID,
            pid,
            iface: 0,
            path: "bt600-adapter".into(),
            caps: HidCaps {
                usage_page: 0xFFA2,
                usage: 0x0003,
                input_report_byte_length: 64,
                output_report_byte_length: 64,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A reply frame: [07][01][01][10][len][addr][00][00][op][grp][item] then values.
    fn reply(op: u8, addr: u8, grp: u8, item: u8, values: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; 64];
        f[0] = REPORT;
        f[1] = 0x01;
        f[2] = 0x01;
        f[3] = 0x10;
        f[5] = addr;
        f[8] = op;
        f[9] = grp;
        f[10] = item;
        f[11..11 + values.len()].copy_from_slice(values);
        f
    }

    #[test]
    fn frames_carry_report_and_opcode() {
        let hello = frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_DONGLE);
        assert_eq!(&hello[..11], &[0x07, 0x01, 0x01, 0x10, 0x07, 0x00, 0x00, 0x00, 0x01, 0x01, 0x02]);
        let get = frame(OP_GET, GRP_BATTERY, ITEM_BATTERY, ADDR_HEADSET);
        assert_eq!(&get[..11], &[0x07, 0x01, 0x01, 0x10, 0x06, 0x20, 0x00, 0x00, 0x02, 0x0A, 0x1A]);
        assert!(get[11..].iter().all(|&b| b == 0));
    }

    #[test]
    fn is_reply_matches_addr_op_grp_item() {
        let r = reply(OP_GET_REPLY, ADDR_REPLY_HEADSET, GRP_BATTERY, ITEM_BATTERY, &[3, 5, 0, 0]);
        assert!(is_reply(&r, OP_GET_REPLY, GRP_BATTERY, ITEM_BATTERY, ADDR_REPLY_HEADSET));
        assert!(!is_reply(&r, OP_GET_REPLY, GRP_BATTERY, ITEM_BATTERY, ADDR_REPLY_DONGLE)); // wrong addr
        assert!(!is_reply(&r, OP_HELLO_ACK, GRP_BATTERY, ITEM_BATTERY, ADDR_REPLY_HEADSET)); // wrong op
        assert!(!is_reply(&r[..10], OP_GET_REPLY, GRP_BATTERY, ITEM_BATTERY, ADDR_REPLY_HEADSET)); // too short
    }

    #[test]
    fn plantronics_driver_test() {
        // attach nudge + HELLO to the adapter (ack optional), HELLO to the headset (must be
        // acked), then the battery GET: level 3 of 5 steps, not charging -> 75 %
        let mut io = MockFactory::new()
            .with_reads(vec![
                reply(OP_HELLO_ACK, ADDR_REPLY_DONGLE, GRP_HELLO, ITEM_HELLO, &[]),
                reply(OP_HELLO_ACK, ADDR_REPLY_HEADSET, GRP_HELLO, ITEM_HELLO, &[]),
                reply(OP_GET_REPLY, ADDR_REPLY_HEADSET, GRP_BATTERY, ITEM_BATTERY, &[3, 5, 0, 0]),
            ])
            .with_expected_writes(vec![
                vec![0x06, 0x01],
                frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_DONGLE),
                frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_HEADSET),
                frame(OP_GET, GRP_BATTERY, ITEM_BATTERY, ADDR_HEADSET),
            ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x02EE)];
        poll_plantronics(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "plantronics:02EE");
        assert_eq!(s.name, "Poly / Plantronics headset");
        assert_eq!(s.kind, DeviceKind::Headset);
        assert_eq!(s.via, "BT600 adapter");
        assert_eq!(s.percent, 75); // 3 * 100 / (5 - 1)
        assert!(!s.charging);
        assert!(ctx.is_claimed(VID, 0x02EE));
    }

    #[test]
    fn plantronics_charging_flag() {
        // the adapter acks its own HELLO first (the driver waits for it best-effort), then the
        // headset acks and answers the GET: level 1 of 4 steps, charging -> 33 %
        let mut io = MockFactory::new()
            .with_reads(vec![
                reply(OP_HELLO_ACK, ADDR_REPLY_DONGLE, GRP_HELLO, ITEM_HELLO, &[]),
                reply(OP_HELLO_ACK, ADDR_REPLY_HEADSET, GRP_HELLO, ITEM_HELLO, &[]),
                reply(OP_GET_REPLY, ADDR_REPLY_HEADSET, GRP_BATTERY, ITEM_BATTERY, &[1, 4, 1, 0]),
            ])
            .with_expected_writes(vec![
                vec![0x06, 0x01],
                frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_DONGLE),
                frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_HEADSET),
                frame(OP_GET, GRP_BATTERY, ITEM_BATTERY, ADDR_HEADSET),
            ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x02E6)];
        poll_plantronics(&mut ctx);
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].percent, 33); // 1 * 100 / 3
        assert!(ctx.out[0].charging);
    }

    #[test]
    fn plantronics_headset_silent_claims_nothing() {
        // the headset never acks its HELLO: off, out of range or not paired
        let mut io = MockFactory::new().with_expected_writes(vec![
            vec![0x06, 0x01],
            frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_DONGLE),
            frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_HEADSET),
        ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x02F7)];
        poll_plantronics(&mut ctx);
        assert!(ctx.out.is_empty());
        assert!(ctx.claimed.is_empty());
    }

    #[test]
    fn plantronics_rejects_foreign_scale() {
        // level >= count is not the adapter's own scale
        let mut io = MockFactory::new()
            .with_reads(vec![
                reply(OP_HELLO_ACK, ADDR_REPLY_DONGLE, GRP_HELLO, ITEM_HELLO, &[]),
                reply(OP_HELLO_ACK, ADDR_REPLY_HEADSET, GRP_HELLO, ITEM_HELLO, &[]),
                reply(OP_GET_REPLY, ADDR_REPLY_HEADSET, GRP_BATTERY, ITEM_BATTERY, &[5, 4, 0, 0]),
            ])
            .with_expected_writes(vec![
                vec![0x06, 0x01],
                frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_DONGLE),
                frame(OP_HELLO, GRP_HELLO, ITEM_HELLO, ADDR_HEADSET),
                frame(OP_GET, GRP_BATTERY, ITEM_BATTERY, ADDR_HEADSET),
            ]);
        let mut ctx = PollContext::new(&mut io);
        ctx.colls = vec![collection(0x02F7)];
        poll_plantronics(&mut ctx);
        assert!(ctx.out.is_empty());
    }
}