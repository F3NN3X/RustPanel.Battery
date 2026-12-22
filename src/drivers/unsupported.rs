//! Unsupported-device fallback: reports mice and keyboards that no driver produced a battery level
//! for, so the menu can say "seen, but not supported (VID:PID)" instead of the device silently
//! missing. Runs after every other driver; the results carry `unsupported` and never reach the
//! taskbar or tray. Port of src/drivers/unsupported.cpp.
//!
//! Windows has no wired / wireless flag, so the product string decides ("2.4G Wireless Receiver"):
//! only names containing wireless / receiver / dongle / 2.4g / bluetooth (case-insensitive) are
//! listed, and each (vid, pid) shows once even through several collections.

use std::collections::BTreeSet;

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiCreateDeviceInfoList, SetupDiDestroyDeviceInfoList, SetupDiGetDeviceInterfaceDetailW,
    SetupDiGetDevicePropertyW, SetupDiOpenDeviceInterfaceW, SP_DEVINFO_DATA,
    SP_DEVICE_INTERFACE_DATA,
};
use windows_sys::Win32::Devices::Properties::{DEVPKEY_Device_ContainerId, DEVPROP_TYPE_GUID, DEVPROPTYPE};
use windows_sys::Win32::System::Com::StringFromGUID2;

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::{hex4, hid_product, kind_from_collections, PollContext};
use crate::win::{to_wide, wide_to_string};

/// Container id ("{...}") of the physical device an HID interface belongs to, or "" if unknown.
/// Same SetupAPI chain as generic.rs container_of: CM_Get_Device_Interface_PropertyW is missing
/// from older MinGW import libraries.
fn container_of(path: &str) -> String {
    let di = unsafe { SetupDiCreateDeviceInfoList(std::ptr::null(), std::ptr::null_mut()) };
    if di == -1 {
        return String::new(); // INVALID_HANDLE_VALUE
    }
    let mut result = String::new();
    unsafe {
        let mut ifd: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
        ifd.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut t: DEVPROPTYPE = 0;
        let mut g: GUID = std::mem::zeroed();
        let wide = to_wide(path);
        if SetupDiOpenDeviceInterfaceW(di, wide.as_ptr(), 0, &mut ifd) != 0
            && SetupDiGetDeviceInterfaceDetailW(di, &ifd, std::ptr::null_mut(), 0,
                                                std::ptr::null_mut(), &mut dd) == 0
            && dd.DevInst != 0
            && SetupDiGetDevicePropertyW(di, &dd, &DEVPKEY_Device_ContainerId, &mut t,
                                         &mut g as *mut GUID as *mut u8,
                                         std::mem::size_of::<GUID>() as u32,
                                         std::ptr::null_mut(), 0) != 0
            && t == DEVPROP_TYPE_GUID
        {
            let mut buf = [0u16; 64];
            StringFromGUID2(&g, buf.as_mut_ptr(), 64);
            result = wide_to_string(&buf);
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    result
}

/// Physical-device key for the skip rules: the SetupAPI container id when known, the interface
/// path itself otherwise (mock/test paths carry no container).
fn container_key(path: &str) -> String {
    let c = container_of(path);
    if c.is_empty() { path.to_string() } else { c }
}

/// Words that make a product name count as wireless (lowercased).
const WIRELESS_WORDS: [&str; 5] = ["wireless", "receiver", "dongle", "2.4g", "bluetooth"];

pub fn poll_unsupported(ctx: &mut PollContext) {
    // Physical devices already shown (e.g. Windows' Bluetooth level).
    let mut reported: BTreeSet<String> = BTreeSet::new();
    for c in &ctx.colls {
        if ctx.is_claimed(c.vid, c.pid) {
            reported.insert(container_key(&c.path));
        }
    }

    // One entry per (vid, pid), even when several collections describe the same product.
    let mut done: BTreeSet<(u16, u16)> = BTreeSet::new();
    for c in &ctx.colls {
        if ctx.is_claimed(c.vid, c.pid) || done.contains(&(c.vid, c.pid)) {
            continue;
        }
        let container = container_key(&c.path);
        if ctx.bt_containers.contains(&container) || reported.contains(&container) {
            continue;
        }
        let kind = kind_from_collections(&ctx.colls, c.vid, c.pid);
        if kind != DeviceKind::Mouse && kind != DeviceKind::Keyboard {
            continue; // headsets, gamepads and the like get their own drivers or the tray fallback
        }
        done.insert((c.vid, c.pid));
        let mut s = DeviceStatus::default();
        s.key = format!("unsupported:{}:{}", hex4(c.vid), hex4(c.pid));
        // Not every collection carries the product string.
        for o in &ctx.colls {
            if s.name.is_empty() && o.vid == c.vid && o.pid == c.pid {
                s.name = hid_product(o);
            }
        }
        // Windows has no wired / wireless flag, so go by the product string ("2.4G Wireless Receiver").
        let low = s.name.to_lowercase();
        if !WIRELESS_WORDS.iter().any(|w| low.contains(w)) {
            continue; // listed as done, but not wireless: no entry
        }
        s.name = format!("{} ({}:{})", s.name, hex4(c.vid), hex4(c.pid));
        s.kind = kind;
        s.vid = c.vid;
        s.pid = c.pid;
        s.unsupported = true;
        ctx.out.push(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{mock::MockFactory, test_seam::with_product, HidCaps, HidColl};

    fn coll(path: &str, vid: u16, pid: u16, page: u16, usage: u16) -> HidColl {
        HidColl {
            path: path.to_string(),
            vid,
            pid,
            iface: -1,
            caps: HidCaps {
                usage_page: page,
                usage,
                input_report_byte_length: 8,
                output_report_byte_length: 8,
                feature_report_byte_length: 0,
            },
            ..Default::default()
        }
    }

    #[test]
    fn wireless_mouse_gets_an_unsupported_entry() {
        let mut io = MockFactory::new();
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(coll("hid#test#1", 0x1A2C, 0x0360, 0x01, 0x02)); // Generic Desktop, mouse
        with_product("2.4G Wireless Mouse", || poll_unsupported(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        let s = &ctx.out[0];
        assert_eq!(s.key, "unsupported:1A2C:0360");
        assert_eq!(s.name, "2.4G Wireless Mouse (1A2C:0360)");
        assert_eq!(s.kind, DeviceKind::Mouse);
        assert!(s.unsupported);
        assert!(s.percent == -1, "no level was read");
    }

    #[test]
    fn keyboard_counts_too() {
        let mut io = MockFactory::new();
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(coll("hid#test#2", 0x046D, 0xC547, 0x01, 0x06)); // keyboard
        with_product("Wireless Keyboard", || poll_unsupported(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].kind, DeviceKind::Keyboard);
        assert_eq!(ctx.out[0].key, "unsupported:046D:C547");
    }

    #[test]
    fn wired_and_other_kinds_are_skipped() {
        // Mouse but no wireless word in the name: done, yet not listed.
        let mut io = MockFactory::new();
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.colls.push(coll("hid#test#3", 0x045E, 0x00DD, 0x01, 0x02));
        with_product("USB Mouse", || poll_unsupported(&mut ctx));
        assert!(ctx.out.is_empty(), "no wireless word in the product name");
        // Gamepad kind: skipped before the wireless check (fresh poll cycle).
        let mut io2 = MockFactory::new();
        let mut ctx2 = crate::hid::PollContext::new(&mut io2);
        ctx2.colls.push(coll("hid#test#4", 0x045E, 0x00DF, 0x01, 0x04));
        with_product("Bluetooth Gamepad", || poll_unsupported(&mut ctx2));
        assert!(ctx2.out.is_empty(), "a gamepad kind is never listed here");
    }

    #[test]
    fn claimed_and_done_products_are_skipped() {
        let mut io = MockFactory::new();
        let mut ctx = crate::hid::PollContext::new(&mut io);
        ctx.claim(0x1A2C, 0x0361); // a driver already reports it
        ctx.colls.push(coll("hid#test#5", 0x1A2C, 0x0361, 0x01, 0x02));
        // Same product through two collections (split interfaces): listed once.
        ctx.colls.push(coll("hid#test#6", 0x1A2C, 0x0362, 0x01, 0x02));
        ctx.colls.push(coll("hid#test#7", 0x1A2C, 0x0362, 0x01, 0x06));
        with_product("2.4G Wireless Receiver", || poll_unsupported(&mut ctx));
        assert_eq!(ctx.out.len(), 1);
        assert_eq!(ctx.out[0].key, "unsupported:1A2C:0362");
    }

    #[test]
    fn bluetooth_and_reported_containers_are_skipped() {
        let mut io = MockFactory::new();
        let mut ctx = crate::hid::PollContext::new(&mut io);
        // poll_bluetooth already showed this physical device (its container key is the mock path).
        ctx.bt_containers.insert("hid#test#8".to_string());
        ctx.colls.push(coll("hid#test#8", 0x045E, 0x0972, 0x01, 0x02));
        // The claimed product's container is taken by another product id of the same device.
        ctx.claim(0x045E, 0x00CB);
        ctx.colls.push(coll("hid#test#9", 0x045E, 0x00CB, 0x01, 0x02));
        ctx.colls.push(coll("hid#test#9", 0x045E, 0x0973, 0x01, 0x02));
        with_product("Wireless Mouse", || poll_unsupported(&mut ctx));
        assert!(ctx.out.is_empty(), "both containers are already shown");
    }
}
