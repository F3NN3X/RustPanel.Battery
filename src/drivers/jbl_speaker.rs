//! JBL Flip 7 speaker (Harman manufacturer 0x0057, product PID 0x2107) over Bluetooth LE.
//!
//! Windows reports no battery for JBL speakers, but the speaker answers a read-only "speaker
//! info" request on its JBL Portable control service
//! ({65786365-6C70-6F69-6E74-2E636F6D0000}): a notify-enabled characteristic then delivers
//!   [AA] [12] [03] [00] [44] [pct | chg]  -- percent in the low 7 bits, charging in bit 7
//!   [AA] [12] [04] [00] [42] [pid hi] [pid lo]
//!   [AA] [12] [08] [00] [48] [6 address bytes]
//! Protocol: https://github.com/ffrafat/JBLControl/blob/main/docs/PROTOCOL-FLIP7.md
//! (ported from jbl_speaker_protocol.h / jbl_speaker.cpp); the WinRT GATT ABI follows the
//! Windows SDK IDL, as in airpods.rs.
//!
//! Connecting takes seconds (and up to 10 s for the first discovery scan), so a background
//! worker refreshes about once a minute and every poll reports the latest cached result.
//! Entries are keyed "jbl-speaker:<mac>", discovered from connected BTHENUM\DEV_ nodes whose
//! name contains "jbl flip 7" (the device key Windows uses for the paired speaker).
#![allow(dead_code)]  // unused vtable slots of the hand-rolled WinRT ABI
#![allow(non_snake_case)]  // the WinRT ABI structs keep the Windows SDK vtable member names
#![allow(non_upper_case_globals)]  // ... and the C++ IID constant names

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;

use windows_sys::core::{GUID, HSTRING, HRESULT, IInspectable_Vtbl, IUnknown_Vtbl, IID_IUnknown};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW, DIGCF_ALLCLASSES, DIGCF_PRESENT,
    SP_DEVINFO_DATA,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_FriendlyName, DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_STRING,
};
use windows_sys::Win32::Foundation::{DEVPROPKEY, E_NOINTERFACE, S_OK};

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::{now_ms, sleep_ms, to_wide, wide_to_string};

fn succeeded(hr: HRESULT) -> bool { hr >= 0 }
fn failed(hr: HRESULT) -> bool { hr < 0 }

// DEVPKEY_Device_IsConnected ({83da6326-97a6-4088-9453-a1923f573b29}, pid 15)
const kConnected: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x83da6326_97a6_4088_9453_a1923f573b29),
    pid: 15,
};

// ---- AA frame parser (jbl_speaker_protocol.h, pure and testable) ---------------------------------

/// Battery / identity info decoded from the speaker's notify frames.
struct JblInfo {
    percent: i32, // -1 until a battery frame arrives
    charging: bool,
    pid: u16,     // 0 until a product-id frame arrives
    address: u64, // 0 until an address frame arrives
    pending: Vec<u8>,
}

impl JblInfo {
    const fn new() -> Self {
        JblInfo { percent: -1, charging: false, pid: 0, address: 0, pending: Vec::new() }
    }

    /// Feeds received bytes into the pending buffer and decodes every complete frame (the C++
    /// `Info::Feed`). Frames are [AA] [cmd] [len] [payload ...]; long-length commands (0x92 and
    /// 0x96..=0x99) carry a big-endian 16-bit length. Incomplete frames stay buffered.
    fn feed(&mut self, data: &[u8]) {
        if data.is_empty() || data.len() > 4096 { return; }
        if self.pending.len() + data.len() > 8192 { self.pending.clear(); }
        self.pending.extend_from_slice(data);
        loop {
            // Resync on the 0xAA start byte, discarding any leading garbage.
            let Some(start) = self.pending.iter().position(|&b| b == 0xAA) else {
                self.pending.clear();
                return;
            };
            self.pending.drain(..start);
            if self.pending.len() < 3 { return; }
            let cmd = self.pending[1];
            let long_len = cmd == 0x92 || (0x96..=0x99).contains(&cmd);
            let header = if long_len { 4 } else { 3 };
            if self.pending.len() < header { return; }
            let len = if long_len {
                (self.pending[2] as usize) * 256 + self.pending[3] as usize
            } else {
                self.pending[2] as usize
            };
            if len > 4096 {
                self.pending.drain(..1); // implausible length: skip the start byte and resync
                continue;
            }
            if self.pending.len() < header + len { return; }
            let p = &self.pending[header..header + len];
            if cmd == 0x12 && len >= 3 && p[0] == 0 {
                if p[1] == 0x44 && len == 3 && (p[2] & 0x7F) <= 100 {
                    self.percent = (p[2] & 0x7F) as i32;
                    self.charging = (p[2] & 0x80) != 0;
                } else if p[1] == 0x42 && len == 4 {
                    self.pid = ((p[2] as u16) << 8) | p[3] as u16;
                } else if p[1] == 0x48 && len == 8 {
                    self.address = 0;
                    for &b in &p[2..8] { self.address = (self.address << 8) | b as u64; }
                }
            }
            self.pending.drain(..header + len);
        }
    }
}

// ---- minimal WinRT ABI declarations (windows-sys ships no BluetoothLE/GATT projections) -----------
// Vtable order from the Windows SDK IDL, matching airpods.rs and jbl_speaker.cpp.

const IID_Watcher: GUID = GUID::from_u128(0xa6ac336f_f3d3_4297_8d6c_c81ea6623f40);
const IID_ReceivedArgs: GUID = GUID::from_u128(0x27987ddf_e596_41be_8d43_9e6731d4a913);
// ITypedEventHandler<BluetoothLEAdvertisementWatcher, BluetoothLEAdvertisementReceivedEventArgs>
const IID_ReceivedHandler: GUID = GUID::from_u128(0x90eb4eca_d465_5ea0_a61c_033c8c5ecef2);
// ITypedEventHandler<GattCharacteristic, GattCharacteristicValueChangedEventArgs>
const IID_ValueChangedHandler: GUID = GUID::from_u128(0xc1f420f6_6292_5760_a2c9_9ddf98683cfc);
// IGattCharacteristicValueChangedEventArgs (the IChanged::Value slot)
const IID_ValueChangedArgs: GUID = GUID::from_u128(0xd21bdb54_06e3_4ed8_a263_acfac8ba7313);
const IID_ReceivedArgs2: GUID = GUID::from_u128(0x12d9c87b_0399_5f0e_a348_53b02b6b162e);
const IID_BufferByteAccess: GUID = GUID::from_u128(0x905a0fef_bc53_11df_8c49_001e4fc686da);
const IID_Agile: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);
// IID_Unknown is windows_sys::core::IID_IUnknown.

/// windows-sys' GUID carries no PartialEq; the C++ compares GUIDs with operator==.
fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

#[repr(C)]
struct EventRegistrationToken { value: i64 }

// WinRT activation from combase.dll (the C++ pulled these in from roapi.h / winstring.h).
#[link(name = "runtimeobject")] // SDK import lib for combase.dll's Ro* exports
unsafe extern "system" {
    fn RoInitialize(init_type: u32) -> HRESULT;
    fn RoUninitialize();
    fn RoActivateInstance(activatable_class_id: HSTRING, instance: *mut *mut c_void) -> HRESULT;
    fn RoGetActivationFactory(class_id: HSTRING, iid: *const GUID, instance: *mut *mut c_void) -> HRESULT;
    fn WindowsCreateString(source: *const u16, length: u32, string: *mut HSTRING) -> HRESULT;
    fn WindowsDeleteString(string: HSTRING) -> HRESULT;
}
const RO_INIT_MULTITHREADED: u32 = 0;

#[repr(C)]
struct IBufferAbi { vtbl: *const IBufferAbi_Vtbl }
#[repr(C)]
struct IBufferAbi_Vtbl {
    base: IInspectable_Vtbl,
    get_Capacity: unsafe extern "system" fn(this: *mut c_void, v: *mut u32) -> HRESULT,
    get_Length: unsafe extern "system" fn(this: *mut c_void, v: *mut u32) -> HRESULT,
    put_Length: unsafe extern "system" fn(this: *mut c_void, v: u32) -> HRESULT,
}
impl IBufferAbi {
    unsafe fn get_Length(&mut self, v: *mut u32) -> HRESULT {
        unsafe { ((*self.vtbl).get_Length)(self as *mut _ as *mut c_void, v) }
    }
    unsafe fn put_Length(&mut self, v: u32) -> HRESULT {
        unsafe { ((*self.vtbl).put_Length)(self as *mut _ as *mut c_void, v) }
    }
}

#[repr(C)]
struct IBufferByteAccessAbi { vtbl: *const IBufferByteAccessAbi_Vtbl }
#[repr(C)]
struct IBufferByteAccessAbi_Vtbl {
    base: IUnknown_Vtbl,
    Buffer: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut u8) -> HRESULT,
}
impl IBufferByteAccessAbi {
    unsafe fn Buffer(&mut self, v: *mut *mut u8) -> HRESULT {
        unsafe { ((*self.vtbl).Buffer)(self as *mut _ as *mut c_void, v) }
    }
}

#[repr(C)]
struct IManufacturerData { vtbl: *const IManufacturerData_Vtbl }
#[repr(C)]
struct IManufacturerData_Vtbl {
    base: IInspectable_Vtbl,
    get_CompanyId: unsafe extern "system" fn(this: *mut c_void, v: *mut u16) -> HRESULT,
    put_CompanyId: unsafe extern "system" fn(this: *mut c_void, v: u16) -> HRESULT,
    get_Data: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut IBufferAbi) -> HRESULT,
    put_Data: unsafe extern "system" fn(this: *mut c_void, v: *mut IBufferAbi) -> HRESULT,
}
impl IManufacturerData {
    unsafe fn get_Data(&mut self, v: *mut *mut IBufferAbi) -> HRESULT {
        unsafe { ((*self.vtbl).get_Data)(self as *mut _ as *mut c_void, v) }
    }
}

#[repr(C)]
struct IManufacturerDataView { vtbl: *const IManufacturerDataView_Vtbl }
#[repr(C)]
struct IManufacturerDataView_Vtbl { // IVectorView<BluetoothLEManufacturerData>
    base: IInspectable_Vtbl,
    GetAt: unsafe extern "system" fn(this: *mut c_void, i: u32, v: *mut *mut IManufacturerData) -> HRESULT,
    get_Size: unsafe extern "system" fn(this: *mut c_void, v: *mut u32) -> HRESULT,
}
impl IManufacturerDataView {
    unsafe fn GetAt(&mut self, i: u32, v: *mut *mut IManufacturerData) -> HRESULT {
        unsafe { ((*self.vtbl).GetAt)(self as *mut _ as *mut c_void, i, v) }
    }
    unsafe fn get_Size(&mut self, v: *mut u32) -> HRESULT {
        unsafe { ((*self.vtbl).get_Size)(self as *mut _ as *mut c_void, v) }
    }
}

#[repr(C)]
struct IAdvertisement { vtbl: *const IAdvertisement_Vtbl }
#[repr(C)]
struct IAdvertisement_Vtbl {
    base: IInspectable_Vtbl,
    get_Flags: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    put_Flags: unsafe extern "system" fn(this: *mut c_void, v: *mut c_void) -> HRESULT,
    get_LocalName: unsafe extern "system" fn(this: *mut c_void, v: *mut HSTRING) -> HRESULT,
    put_LocalName: unsafe extern "system" fn(this: *mut c_void, v: HSTRING) -> HRESULT,
    get_ServiceUuids: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    get_ManufacturerData: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    get_DataSections: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    GetManufacturerDataByCompanyId: unsafe extern "system" fn(
        this: *mut c_void, company: u16, v: *mut *mut IManufacturerDataView) -> HRESULT,
    GetSectionsByType: unsafe extern "system" fn(this: *mut c_void, ty: u8, v: *mut *mut c_void) -> HRESULT,
}
impl IAdvertisement {
    unsafe fn GetManufacturerDataByCompanyId(
        &mut self, company: u16, v: *mut *mut IManufacturerDataView) -> HRESULT {
        unsafe {
            ((*self.vtbl).GetManufacturerDataByCompanyId)(self as *mut _ as *mut c_void, company, v)
        }
    }
}

#[repr(C)]
struct IReceivedArgs { vtbl: *const IReceivedArgs_Vtbl }
#[repr(C)]
struct IReceivedArgs_Vtbl {
    base: IInspectable_Vtbl,
    get_RawSignalStrengthInDBm: unsafe extern "system" fn(this: *mut c_void, v: *mut i16) -> HRESULT,
    get_BluetoothAddress: unsafe extern "system" fn(this: *mut c_void, v: *mut u64) -> HRESULT,
    get_AdvertisementType: unsafe extern "system" fn(this: *mut c_void, v: *mut i32) -> HRESULT,
    get_Timestamp: unsafe extern "system" fn(this: *mut c_void, v: *mut i64) -> HRESULT,
    get_Advertisement: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut IAdvertisement) -> HRESULT,
}
impl IReceivedArgs {
    unsafe fn get_RawSignalStrengthInDBm(&mut self, v: *mut i16) -> HRESULT {
        unsafe { ((*self.vtbl).get_RawSignalStrengthInDBm)(self as *mut _ as *mut c_void, v) }
    }
    unsafe fn get_BluetoothAddress(&mut self, v: *mut u64) -> HRESULT {
        unsafe { ((*self.vtbl).get_BluetoothAddress)(self as *mut _ as *mut c_void, v) }
    }
    unsafe fn get_Advertisement(&mut self, v: *mut *mut IAdvertisement) -> HRESULT {
        unsafe { ((*self.vtbl).get_Advertisement)(self as *mut _ as *mut c_void, v) }
    }
}

#[repr(C)]
struct IReceivedArgs2 { vtbl: *const IReceivedArgs2_Vtbl }
#[repr(C)]
struct IReceivedArgs2_Vtbl {
    base: IInspectable_Vtbl,
    get_AddressType: unsafe extern "system" fn(this: *mut c_void, v: *mut i32) -> HRESULT,
}
impl IReceivedArgs2 {
    unsafe fn get_AddressType(&mut self, v: *mut i32) -> HRESULT {
        unsafe { ((*self.vtbl).get_AddressType)(self as *mut _ as *mut c_void, v) }
    }
}

#[repr(C)]
struct IWatcher { vtbl: *const IWatcher_Vtbl }
#[repr(C)]
struct IWatcher_Vtbl {
    base: IInspectable_Vtbl,
    get_MinSamplingInterval: unsafe extern "system" fn(this: *mut c_void, v: *mut i64) -> HRESULT,
    get_MaxSamplingInterval: unsafe extern "system" fn(this: *mut c_void, v: *mut i64) -> HRESULT,
    get_MinOutOfRangeTimeout: unsafe extern "system" fn(this: *mut c_void, v: *mut i64) -> HRESULT,
    get_MaxOutOfRangeTimeout: unsafe extern "system" fn(this: *mut c_void, v: *mut i64) -> HRESULT,
    get_Status: unsafe extern "system" fn(this: *mut c_void, v: *mut i32) -> HRESULT,
    get_ScanningMode: unsafe extern "system" fn(this: *mut c_void, v: *mut i32) -> HRESULT,
    put_ScanningMode: unsafe extern "system" fn(this: *mut c_void, v: i32) -> HRESULT,
    get_SignalStrengthFilter: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    put_SignalStrengthFilter: unsafe extern "system" fn(this: *mut c_void, v: *mut c_void) -> HRESULT,
    get_AdvertisementFilter: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    put_AdvertisementFilter: unsafe extern "system" fn(this: *mut c_void, v: *mut c_void) -> HRESULT,
    Start: unsafe extern "system" fn(this: *mut c_void) -> HRESULT,
    Stop: unsafe extern "system" fn(this: *mut c_void) -> HRESULT,
    add_Received: unsafe extern "system" fn(
        this: *mut c_void, handler: *mut c_void, token: *mut EventRegistrationToken) -> HRESULT,
    remove_Received: unsafe extern "system" fn(this: *mut c_void, token: EventRegistrationToken) -> HRESULT,
}
impl IWatcher {
    unsafe fn put_ScanningMode(&mut self, v: i32) -> HRESULT {
        unsafe { ((*self.vtbl).put_ScanningMode)(self as *mut _ as *mut c_void, v) }
    }
    unsafe fn Start(&mut self) -> HRESULT {
        unsafe { ((*self.vtbl).Start)(self as *mut _ as *mut c_void) }
    }
    unsafe fn Stop(&mut self) -> HRESULT {
        unsafe { ((*self.vtbl).Stop)(self as *mut _ as *mut c_void) }
    }
    unsafe fn add_Received(&mut self, handler: *mut c_void, token: *mut EventRegistrationToken) -> HRESULT {
        unsafe { ((*self.vtbl).add_Received)(self as *mut _ as *mut c_void, handler, token) }
    }
    unsafe fn remove_Received(&mut self, token: EventRegistrationToken) -> HRESULT {
        unsafe { ((*self.vtbl).remove_Received)(self as *mut _ as *mut c_void, token) }
    }
}

/// The inherited `p->QueryInterface(iid, (void**)&q)`: vtable slot 0 of every interface.
unsafe fn qi<T>(obj: *mut c_void, iid: *const GUID, out: *mut *mut T) -> HRESULT {
    unsafe {
        let vtbl = *(obj as *mut *const IUnknown_Vtbl);
        ((*vtbl).QueryInterface)(obj, iid, out as *mut *mut c_void)
    }
}

/// The inherited `p->Release()`; a no-op on null.
unsafe fn release(p: *mut c_void) {
    unsafe {
        if !p.is_null() {
            let vtbl = *(p as *mut *const IUnknown_Vtbl);
            ((*vtbl).Release)(p);
        }
    }
}

// ---- GATT / async ABI (jbl_speaker.cpp namespace jbl_speaker_abi) ----------------------------------

const IID_AsyncInfo: GUID = GUID::from_u128(0x00000036_0000_0000_c000_000000000046);
// BluetoothLEDevice statics: IBluetoothLEDeviceStatics / ...Statics2
const IID_LeDeviceStatics: GUID = GUID::from_u128(0xc8cf1a19_f0b6_4bf0_8689_41303de2d9f4);
const IID_LeDeviceStatics2: GUID = GUID::from_u128(0x5f12c06b_3bac_43e8_ad16_563271bd41c2);
// IBluetoothLEDevice3
const IID_LeDevice3: GUID = GUID::from_u128(0xaee9e493_44ac_40dc_af33_b2c13c01ca46);
// IGattDeviceServicesResult / IGattCharacteristic (from CharacteristicsUuidCached)
const IID_GattServicesResult: GUID = GUID::from_u128(0x171dd3ee_016d_419d_838a_576cf475a3d8);
const IID_GattCharacteristicsResult: GUID = GUID::from_u128(0x1194945c_b257_4f3e_9db7_f68bc9a9aef2);
const IID_GattCharacteristic: GUID = GUID::from_u128(0x59cb50c1_5934_4f68_a198_eb864fa44e6b);
// IGattDeviceService3
const IID_GattService3: GUID = GUID::from_u128(0xb293a950_0c53_437c_a9b3_5c3210c6e569);
// Windows.Storage.Streams.Buffer activation factory (IBufferFactory)
const IID_BufferFactory: GUID = GUID::from_u128(0x71af914d_c10f_484b_bc50_14bc623b3a27);

/// AsyncOperation<T>: the only member used is GetResults at the third slot.
#[repr(C)]
struct IAsyncOp { vtbl: *const IAsyncOp_Vtbl }
#[repr(C)]
struct IAsyncOp_Vtbl {
    base: IInspectable_Vtbl,
    put_Completed: unsafe extern "system" fn(this: *mut c_void, v: *mut c_void) -> HRESULT,
    get_Completed: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    GetResults: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
}
impl IAsyncOp {
    unsafe fn GetResults(&mut self, v: *mut *mut c_void) -> HRESULT {
        unsafe { ((*self.vtbl).GetResults)(self as *mut _ as *mut c_void, v) }
    }
}

/// IAsyncInfo (QI'd from every operation): get_Status / Cancel.
#[repr(C)]
struct IAsyncInfo { vtbl: *const IAsyncInfo_Vtbl }
#[repr(C)]
struct IAsyncInfo_Vtbl {
    base: IInspectable_Vtbl,
    get_Id: unsafe extern "system" fn(this: *mut c_void, v: *mut u32) -> HRESULT,
    get_Status: unsafe extern "system" fn(this: *mut c_void, v: *mut i32) -> HRESULT,
    Cancel: unsafe extern "system" fn(this: *mut c_void) -> HRESULT,
    Close: unsafe extern "system" fn(this: *mut c_void) -> HRESULT,
    get_ErrorCode: unsafe extern "system" fn(this: *mut c_void, v: *mut HRESULT) -> HRESULT,
    get_ErrorCount: unsafe extern "system" fn(this: *mut c_void, v: *mut u32) -> HRESULT,
}
impl IAsyncInfo {
    unsafe fn get_Status(&mut self, v: *mut i32) -> HRESULT {
        unsafe { ((*self.vtbl).get_Status)(self as *mut _ as *mut c_void, v) }
    }
    unsafe fn Cancel(&mut self) -> HRESULT {
        unsafe { ((*self.vtbl).Cancel)(self as *mut _ as *mut c_void) }
    }
}

#[repr(C)]
struct IStatics { vtbl: *const IStatics_Vtbl }
#[repr(C)]
struct IStatics_Vtbl {
    base: IInspectable_Vtbl,
    FromIdAsync: unsafe extern "system" fn(
        this: *mut c_void, id: HSTRING, v: *mut *mut IAsyncOp) -> HRESULT,
    FromBluetoothAddressAsync: unsafe extern "system" fn(
        this: *mut c_void, addr: u64, v: *mut *mut IAsyncOp) -> HRESULT,
}
impl IStatics {
    unsafe fn FromIdAsync(&mut self, id: HSTRING, v: *mut *mut IAsyncOp) -> HRESULT {
        unsafe { ((*self.vtbl).FromIdAsync)(self as *mut _ as *mut c_void, id, v) }
    }
    unsafe fn FromBluetoothAddressAsync(&mut self, addr: u64, v: *mut *mut IAsyncOp) -> HRESULT {
        unsafe { ((*self.vtbl).FromBluetoothAddressAsync)(self as *mut _ as *mut c_void, addr, v) }
    }
}

#[repr(C)]
struct IStatics2 { vtbl: *const IStatics2_Vtbl }
#[repr(C)]
struct IStatics2_Vtbl {
    base: IInspectable_Vtbl,
    Pairing: unsafe extern "system" fn(this: *mut c_void, v: i32, s: *mut HSTRING) -> HRESULT,
    Connection: unsafe extern "system" fn(this: *mut c_void, v: i32, s: *mut HSTRING) -> HRESULT,
    Name: unsafe extern "system" fn(this: *mut c_void, v: HSTRING, s: *mut HSTRING) -> HRESULT,
    Address: unsafe extern "system" fn(this: *mut c_void, v: u64, s: *mut HSTRING) -> HRESULT,
    AddressType: unsafe extern "system" fn(this: *mut c_void, v: u64, t: i32, s: *mut HSTRING) -> HRESULT,
    Appearance: unsafe extern "system" fn(this: *mut c_void, v: *mut c_void, s: *mut HSTRING) -> HRESULT,
    FromAddressType: unsafe extern "system" fn(
        this: *mut c_void, addr: u64, ty: i32, v: *mut *mut IAsyncOp) -> HRESULT,
}
impl IStatics2 {
    unsafe fn FromAddressType(&mut self, addr: u64, ty: i32, v: *mut *mut IAsyncOp) -> HRESULT {
        unsafe { ((*self.vtbl).FromAddressType)(self as *mut _ as *mut c_void, addr, ty, v) }
    }
}

#[repr(C)]
struct IDevice3 { vtbl: *const IDevice3_Vtbl }
#[repr(C)]
struct IDevice3_Vtbl {
    base: IInspectable_Vtbl,
    AccessInfo: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    RequestAccess: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut IAsyncOp) -> HRESULT,
    Services: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut IAsyncOp) -> HRESULT,
    ServicesCached: unsafe extern "system" fn(this: *mut c_void, v: i32, o: *mut *mut IAsyncOp) -> HRESULT,
    ServicesUuid: unsafe extern "system" fn(
        this: *mut c_void, uuid: GUID, v: *mut *mut IAsyncOp) -> HRESULT,
    ServicesUuidCached: unsafe extern "system" fn(
        this: *mut c_void, uuid: GUID, v: i32, o: *mut *mut IAsyncOp) -> HRESULT,
}
impl IDevice3 {
    unsafe fn ServicesUuidCached(&mut self, uuid: GUID, v: i32, o: *mut *mut IAsyncOp) -> HRESULT {
        unsafe { ((*self.vtbl).ServicesUuidCached)(self as *mut _ as *mut c_void, uuid, v, o) }
    }
}

/// IVectorView<T>
#[repr(C)]
struct IView { vtbl: *const IView_Vtbl }
#[repr(C)]
struct IView_Vtbl {
    base: IInspectable_Vtbl,
    GetAt: unsafe extern "system" fn(this: *mut c_void, i: u32, v: *mut *mut c_void) -> HRESULT,
    get_Size: unsafe extern "system" fn(this: *mut c_void, v: *mut u32) -> HRESULT,
}
impl IView {
    unsafe fn GetAt(&mut self, i: u32, v: *mut *mut c_void) -> HRESULT {
        unsafe { ((*self.vtbl).GetAt)(self as *mut _ as *mut c_void, i, v) }
    }
    unsafe fn get_Size(&mut self, v: *mut u32) -> HRESULT {
        unsafe { ((*self.vtbl).get_Size)(self as *mut _ as *mut c_void, v) }
    }
}

/// IGattDeviceServicesResult / IGattCharacteristicsResult
#[repr(C)]
struct IResult { vtbl: *const IResult_Vtbl }
#[repr(C)]
struct IResult_Vtbl {
    base: IInspectable_Vtbl,
    get_Status: unsafe extern "system" fn(this: *mut c_void, v: *mut i32) -> HRESULT,
    get_Error: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    get_Items: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut IView) -> HRESULT,
}
impl IResult {
    unsafe fn get_Status(&mut self, v: *mut i32) -> HRESULT {
        unsafe { ((*self.vtbl).get_Status)(self as *mut _ as *mut c_void, v) }
    }
    unsafe fn get_Items(&mut self, v: *mut *mut IView) -> HRESULT {
        unsafe { ((*self.vtbl).get_Items)(self as *mut _ as *mut c_void, v) }
    }
}

#[repr(C)]
struct IService3 { vtbl: *const IService3_Vtbl }
#[repr(C)]
struct IService3_Vtbl {
    base: IInspectable_Vtbl,
    AccessInfo: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    Session: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    Sharing: unsafe extern "system" fn(this: *mut c_void, v: *mut i32) -> HRESULT,
    RequestAccess: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut IAsyncOp) -> HRESULT,
    Open: unsafe extern "system" fn(this: *mut c_void, v: i32, o: *mut *mut IAsyncOp) -> HRESULT,
    Characteristics: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut IAsyncOp) -> HRESULT,
    CharacteristicsCached: unsafe extern "system" fn(
        this: *mut c_void, v: i32, o: *mut *mut IAsyncOp) -> HRESULT,
    CharacteristicsUuid: unsafe extern "system" fn(
        this: *mut c_void, uuid: GUID, v: *mut *mut IAsyncOp) -> HRESULT,
    CharacteristicsUuidCached: unsafe extern "system" fn(
        this: *mut c_void, uuid: GUID, v: i32, o: *mut *mut IAsyncOp) -> HRESULT,
}
impl IService3 {
    unsafe fn CharacteristicsUuidCached(&mut self, uuid: GUID, v: i32, o: *mut *mut IAsyncOp) -> HRESULT {
        unsafe {
            ((*self.vtbl).CharacteristicsUuidCached)(self as *mut _ as *mut c_void, uuid, v, o)
        }
    }
}

/// IGattCharacteristic (the members used here)
#[repr(C)]
struct IChar { vtbl: *const IChar_Vtbl }
#[repr(C)]
struct IChar_Vtbl {
    base: IInspectable_Vtbl,
    Descriptors: unsafe extern "system" fn(
        this: *mut c_void, uuid: GUID, v: *mut *mut c_void) -> HRESULT,
    Properties: unsafe extern "system" fn(this: *mut c_void, v: *mut i32) -> HRESULT,
    Protection: unsafe extern "system" fn(this: *mut c_void, v: *mut i32) -> HRESULT,
    SetProtection: unsafe extern "system" fn(this: *mut c_void, v: i32) -> HRESULT,
    Description: unsafe extern "system" fn(this: *mut c_void, v: *mut HSTRING) -> HRESULT,
    Uuid: unsafe extern "system" fn(this: *mut c_void, v: *mut GUID) -> HRESULT,
    Handle: unsafe extern "system" fn(this: *mut c_void, v: *mut u16) -> HRESULT,
    Formats: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut c_void) -> HRESULT,
    Read: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut IAsyncOp) -> HRESULT,
    ReadCached: unsafe extern "system" fn(
        this: *mut c_void, v: i32, o: *mut *mut IAsyncOp) -> HRESULT,
    Write: unsafe extern "system" fn(
        this: *mut c_void, v: *mut IBufferAbi, o: *mut *mut IAsyncOp) -> HRESULT,
    WriteOption: unsafe extern "system" fn(
        this: *mut c_void, v: *mut IBufferAbi, opt: i32, o: *mut *mut IAsyncOp) -> HRESULT,
    ReadCccd: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut IAsyncOp) -> HRESULT,
    WriteCccd: unsafe extern "system" fn(
        this: *mut c_void, v: i32, o: *mut *mut IAsyncOp) -> HRESULT,
    AddChanged: unsafe extern "system" fn(
        this: *mut c_void, handler: *mut c_void, token: *mut EventRegistrationToken) -> HRESULT,
    RemoveChanged: unsafe extern "system" fn(this: *mut c_void, token: EventRegistrationToken) -> HRESULT,
}
impl IChar {
    unsafe fn Properties(&mut self, v: *mut i32) -> HRESULT {
        unsafe { ((*self.vtbl).Properties)(self as *mut _ as *mut c_void, v) }
    }
    unsafe fn WriteOption(&mut self, v: *mut IBufferAbi, opt: i32, o: *mut *mut IAsyncOp) -> HRESULT {
        unsafe { ((*self.vtbl).WriteOption)(self as *mut _ as *mut c_void, v, opt, o) }
    }
    unsafe fn WriteCccd(&mut self, v: i32, o: *mut *mut IAsyncOp) -> HRESULT {
        unsafe { ((*self.vtbl).WriteCccd)(self as *mut _ as *mut c_void, v, o) }
    }
    unsafe fn AddChanged(&mut self, handler: *mut c_void, token: *mut EventRegistrationToken) -> HRESULT {
        unsafe { ((*self.vtbl).AddChanged)(self as *mut _ as *mut c_void, handler, token) }
    }
    unsafe fn RemoveChanged(&mut self, token: EventRegistrationToken) -> HRESULT {
        unsafe { ((*self.vtbl).RemoveChanged)(self as *mut _ as *mut c_void, token) }
    }
}

/// IGattCharacteristicValueChangedEventArgs
#[repr(C)]
struct IChanged { vtbl: *const IChanged_Vtbl }
#[repr(C)]
struct IChanged_Vtbl {
    base: IInspectable_Vtbl,
    Value: unsafe extern "system" fn(this: *mut c_void, v: *mut *mut IBufferAbi) -> HRESULT,
}
impl IChanged {
    unsafe fn Value(&mut self, v: *mut *mut IBufferAbi) -> HRESULT {
        unsafe { ((*self.vtbl).Value)(self as *mut _ as *mut c_void, v) }
    }
}

#[repr(C)]
struct IBufferFactory { vtbl: *const IBufferFactory_Vtbl }
#[repr(C)]
struct IBufferFactory_Vtbl {
    base: IInspectable_Vtbl,
    Create: unsafe extern "system" fn(this: *mut c_void, size: u32, v: *mut *mut IBufferAbi) -> HRESULT,
}
impl IBufferFactory {
    unsafe fn Create(&mut self, size: u32, v: *mut *mut IBufferAbi) -> HRESULT {
        unsafe { ((*self.vtbl).Create)(self as *mut _ as *mut c_void, size, v) }
    }
}

// ---- discovery (connected BTHENUM\DEV_ "jbl flip 7" nodes) ------------------------------------------

struct Speaker { name: String, key: String, address: u64 }
#[derive(Clone, Copy)]
struct Candidate { addr: u64, type_: i32, rssi: i32 }

fn Speakers() -> Vec<Speaker> {
    let mut out: Vec<Speaker> = Vec::new();
    unsafe {
        let di = SetupDiGetClassDevsW(std::ptr::null(), to_wide("BTHENUM").as_ptr(),
                                      std::ptr::null_mut(), DIGCF_ALLCLASSES | DIGCF_PRESENT);
        if di == -1 { return out; }  // INVALID_HANDLE_VALUE (HDEVINFO is isize)
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut i = 0u32;
        while SetupDiEnumDeviceInfo(di, i, &mut dd) != 0 {
            i += 1;
            let mut inst = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(di, &dd, inst.as_mut_ptr(), 512,
                                           std::ptr::null_mut()) == 0 { continue; }
            let inst_s = wide_to_string(&inst);
            if !inst_s.to_ascii_uppercase().starts_with("BTHENUM\\DEV_") { continue; }
            let mut t: u32 = 0;
            let mut conn: u8 = 0; // DEVPROP_BOOLEAN
            if SetupDiGetDevicePropertyW(di, &dd, &kConnected, &mut t, &mut conn, 1,
                                         std::ptr::null_mut(), 0) == 0
                || t != DEVPROP_TYPE_BOOLEAN || conn == 0 { continue; }
            let mut name = [0u16; 256];
            if SetupDiGetDevicePropertyW(di, &dd, &DEVPKEY_Device_FriendlyName, &mut t,
                                         name.as_mut_ptr() as *mut u8,
                                         ((name.len() - 1) * 2) as u32, std::ptr::null_mut(), 0) == 0
                || t != DEVPROP_TYPE_STRING { continue; }
            let name_s = wide_to_string(&name);
            if !name_s.to_lowercase().contains("jbl flip 7") { continue; }
            let hex: String = inst_s[12..].chars().take(12).collect();
            if hex.chars().count() != 12 { continue; }
            let Ok(addr) = u64::from_str_radix(&hex, 16) else { continue };
            if addr == 0 { continue; }
            out.push(Speaker { key: format!("jbl-speaker:{hex}"), name: name_s, address: addr });
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    out
}

// ---- scan handler: collect JBL (company 0x0057) advertisers of the AA 21 message -------------------

static SCAN_CANDIDATES: Mutex<BTreeMap<u64, Candidate>> = Mutex::new(BTreeMap::new());

#[repr(C)]
struct ScanHandler { vtbl: *const ScanHandlerVtbl }
unsafe impl Send for ScanHandler {}
unsafe impl Sync for ScanHandler {}

#[repr(C)]
struct ScanHandlerVtbl {
    base: IUnknown_Vtbl,
    // ITypedEventHandler<BluetoothLEAdvertisementWatcher, BluetoothLEAdvertisementReceivedEventArgs>
    Invoke: unsafe extern "system" fn(this: *mut c_void, sender: *mut c_void, args: *mut c_void) -> HRESULT,
}

unsafe extern "system" fn scan_QueryInterface(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        if guid_eq(&*iid, &IID_IUnknown) || guid_eq(&*iid, &IID_Agile) || guid_eq(&*iid, &IID_ReceivedHandler) {
            *out = this;
            return S_OK;
        }
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}
unsafe extern "system" fn scan_AddRef(_this: *mut c_void) -> u32 { 2 }
unsafe extern "system" fn scan_Release(_this: *mut c_void) -> u32 { 1 }

unsafe extern "system" fn scan_Invoke(_this: *mut c_void, _sender: *mut c_void, argsObj: *mut c_void) -> HRESULT {
    unsafe {
        let mut args: *mut IReceivedArgs = std::ptr::null_mut();
        if failed(qi(argsObj, &IID_ReceivedArgs, &mut args)) || args.is_null() { return S_OK; }
        let mut adv: *mut IAdvertisement = std::ptr::null_mut();
        if succeeded((*args).get_Advertisement(&mut adv)) && !adv.is_null() {
            let mut view: *mut IManufacturerDataView = std::ptr::null_mut();
            if succeeded((*adv).GetManufacturerDataByCompanyId(0x0057, &mut view)) && !view.is_null() {
                let mut count: u32 = 0;
                (*view).get_Size(&mut count);
                for i in 0..count {
                    let mut md: *mut IManufacturerData = std::ptr::null_mut();
                    let mut buf: *mut IBufferAbi = std::ptr::null_mut();
                    let mut bytes: *mut IBufferByteAccessAbi = std::ptr::null_mut();
                    let mut p: *mut u8 = std::ptr::null_mut();
                    let mut len: u32 = 0;
                    if succeeded((*view).GetAt(i, &mut md)) && !md.is_null()
                        && succeeded((*md).get_Data(&mut buf)) && !buf.is_null()
                        && succeeded((*buf).get_Length(&mut len)) && len >= 2
                        && succeeded(qi(buf as *mut c_void, &IID_BufferByteAccess, &mut bytes))
                        && !bytes.is_null()
                        && succeeded((*bytes).Buffer(&mut p)) && !p.is_null()
                        && *p == 0x07 && *p.add(1) == 0x21
                    {
                        let mut addr: u64 = 0;
                        let mut rssi: i16 = -127;
                        (*args).get_BluetoothAddress(&mut addr);
                        (*args).get_RawSignalStrengthInDBm(&mut rssi);
                        let mut type_: i32 = -1;
                        let mut a2: *mut IReceivedArgs2 = std::ptr::null_mut();
                        if succeeded(qi(argsObj, &IID_ReceivedArgs2, &mut a2)) && !a2.is_null() {
                            (*a2).get_AddressType(&mut type_);
                        }
                        if let Ok(mut g) = SCAN_CANDIDATES.lock() {
                            g.insert(addr, Candidate { addr, type_, rssi: rssi as i32 });
                        }
                    }
                    release(bytes as *mut c_void);
                    release(buf as *mut c_void);
                    release(md as *mut c_void);
                }
                release(view as *mut c_void);
            }
            release(adv as *mut c_void);
        }
        release(args as *mut c_void);
    }
    S_OK
}

static G_SCAN_HANDLER: ScanHandler = ScanHandler {
    vtbl: &ScanHandlerVtbl {
        base: IUnknown_Vtbl {
            QueryInterface: scan_QueryInterface,
            AddRef: scan_AddRef,
            Release: scan_Release,
        },
        Invoke: scan_Invoke,
    },
};

/// Starts a 2.5 s scan for JBL advertisers; returns the candidates sorted by strongest signal.
fn Scan() -> Vec<Candidate> {
    let cls = to_wide("Windows.Devices.Bluetooth.Advertisement.BluetoothLEAdvertisementWatcher");
    unsafe {
        let mut obj: *mut c_void = std::ptr::null_mut();
        let mut h: HSTRING = std::ptr::null_mut();
        if failed(WindowsCreateString(cls.as_ptr(), (cls.len() - 1) as u32, &mut h)) || h.is_null() {
            return Vec::new();
        }
        let hr = RoActivateInstance(h, &mut obj);
        WindowsDeleteString(h);
        if failed(hr) || obj.is_null() { return Vec::new(); }
        let mut watcher: *mut IWatcher = std::ptr::null_mut();
        if failed(qi(obj, &IID_Watcher, &mut watcher)) || watcher.is_null() {
            release(obj);
            return Vec::new();
        }
        if let Ok(mut g) = SCAN_CANDIDATES.lock() { g.clear(); }
        let mut token = EventRegistrationToken { value: 0 };
        (*watcher).put_ScanningMode(1);
        if succeeded((*watcher).add_Received(&G_SCAN_HANDLER as *const _ as *mut c_void, &mut token)) {
            if succeeded((*watcher).Start()) {
                sleep_ms(2500);
                (*watcher).Stop();
            }
            (*watcher).remove_Received(token);
        }
        release(watcher as *mut c_void);
        release(obj); // the watcher QI keeps its own reference; releasing the instance is enough
    }
    let mut out: Vec<Candidate> = match SCAN_CANDIDATES.lock() {
        Ok(g) => g.values().copied().collect(),
        Err(_) => Vec::new(),
    };
    out.sort_by(|a, b| b.rssi.cmp(&a.rssi));
    out
}

// ---- GATT query helpers -----------------------------------------------------------------------------

/// Waits for a WinRT async operation to complete, returning its result (the C++ `Await` template);
/// cancels it when the deadline passes.
unsafe fn Await(op: *mut IAsyncOp, result: *mut *mut c_void, deadline: u64) -> bool {
    unsafe {
        if op.is_null() { return false; }
        let mut info: *mut IAsyncInfo = std::ptr::null_mut();
        if failed(qi(op as *mut _ as *mut c_void, &IID_AsyncInfo, &mut info)) || info.is_null() {
            return false;
        }
        // AsyncStatus: 0 = Started, 1 = Completed, 2 = Canceled, 3 = Error.
        let mut status: i32 = 0;
        while now_ms() < deadline {
            if failed((*info).get_Status(&mut status)) { return false; }
            if status == 1 {
                return succeeded((*op).GetResults(result));
            }
            if status != 0 { return false; }
            sleep_ms(20);
        }
        (*info).Cancel();
        false
    }
}

/// RoGetActivationFactory helper (the C++ `Factory` template).
unsafe fn Factory(cls: &str, iid: &GUID) -> Option<*mut c_void> {
    unsafe {
        let wide = to_wide(cls);
        let mut h: HSTRING = std::ptr::null_mut();
        if failed(WindowsCreateString(wide.as_ptr(), (wide.len() - 1) as u32, &mut h)) || h.is_null() {
            return None;
        }
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = RoGetActivationFactory(h, iid, &mut out);
        WindowsDeleteString(h);
        if succeeded(hr) && !out.is_null() { Some(out) } else { None }
    }
}

/// First() helper: awaits a ...Result operation and requires exactly one item.
unsafe fn First(op: *mut IAsyncOp, iid: &GUID, deadline: u64) -> Option<*mut c_void> {
    unsafe {
        let mut obj: *mut c_void = std::ptr::null_mut();
        if !Await(op, &mut obj, deadline) || obj.is_null() { return None; }
        let mut r: *mut IResult = std::ptr::null_mut();
        let mut status: i32 = -1;
        let mut view: *mut IView = std::ptr::null_mut();
        let mut size: u32 = 0;
        let ok = succeeded(qi(obj, iid, &mut r)) && !r.is_null()
            && succeeded((*r).get_Status(&mut status)) && status == 0
            && succeeded((*r).get_Items(&mut view))
            && !view.is_null()
            && succeeded((*view).get_Size(&mut size))
            && size == 1;
        let mut item: *mut c_void = std::ptr::null_mut();
        if ok {
            if failed((*view).GetAt(0, &mut item)) { item = std::ptr::null_mut(); }
        }
        release(view as *mut c_void);
        release(r as *mut c_void);
        release(obj);
        if !item.is_null() { Some(item) } else { None }
    }
}

/// CharacteristicsUuidCached(uuid, 1) + First() + QI to the characteristic interface.
unsafe fn Characteristic(svc: *mut IService3, uuid: GUID, deadline: u64) -> Option<*mut IChar> {
    unsafe {
        let mut op: *mut IAsyncOp = std::ptr::null_mut();
        if failed((*svc).CharacteristicsUuidCached(uuid, 1, &mut op)) { return None; }
        let obj = First(op, &IID_GattCharacteristicsResult, deadline)?;
        let mut ch: *mut IChar = std::ptr::null_mut();
        let ok = succeeded(qi(obj, &IID_GattCharacteristic, &mut ch)) && !ch.is_null();
        release(obj);
        if ok { Some(ch) } else { None }
    }
}

/// The C++ ReverseAddress: the six address bytes in reverse order.
fn ReverseAddress(n: u64) -> u64 {
    let mut out = 0u64;
    let mut n = n;
    for _ in 0..6 {
        out = (out << 8) | (n & 0xFF);
        n >>= 8;
    }
    out
}

/// The whole read-only query: connect (by scanned address+type or plain address), find the JBL
/// service, subscribe to the rx characteristic, send the speaker-info request, wait for a frame
/// from THIS speaker (pid 0x2107, matching address in either byte order).
unsafe fn Query(c: &Candidate, sp: &Speaker, deadline: u64) -> Option<DeviceStatus> {
    let mut keep: Vec<*mut c_void> = Vec::new();
    let result = unsafe { QueryInner(c, sp, &mut keep, deadline) };
    for p in keep { unsafe { release(p); } }
    result
}

unsafe fn QueryInner(c: &Candidate, sp: &Speaker, keep: &mut Vec<*mut c_void>, deadline: u64) -> Option<DeviceStatus> {
    unsafe {
        let mut op: *mut IAsyncOp = std::ptr::null_mut();
        if c.type_ == 0 || c.type_ == 1 {
            let f = Factory("Windows.Devices.Bluetooth.BluetoothLEDevice", &IID_LeDeviceStatics2)?;
            keep.push(f);
            let s = f as *mut IStatics2;
            if failed((*s).FromAddressType(c.addr, c.type_, &mut op)) { return None; }
        } else {
            let f = Factory("Windows.Devices.Bluetooth.BluetoothLEDevice", &IID_LeDeviceStatics)?;
            keep.push(f);
            let s = f as *mut IStatics;
            if failed((*s).FromBluetoothAddressAsync(c.addr, &mut op)) { return None; }
        }
        let mut device: *mut c_void = std::ptr::null_mut();
        if !Await(op, &mut device, deadline) || device.is_null() { return None; }
        keep.push(device);
        let mut dev: *mut IDevice3 = std::ptr::null_mut();
        if failed(qi(device, &IID_LeDevice3, &mut dev)) || dev.is_null() { return None; }

        let mut svcOp: *mut IAsyncOp = std::ptr::null_mut();
        let svc_uuid = GUID::from_u128(0x65786365_6c70_6f69_6e74_2e636f6d0000);
        if failed((*dev).ServicesUuidCached(svc_uuid, 1, &mut svcOp)) { return None; }
        let service = First(svcOp, &IID_GattServicesResult, deadline)?;
        keep.push(service);
        let mut svc: *mut IService3 = std::ptr::null_mut();
        if failed(qi(service, &IID_GattService3, &mut svc)) || svc.is_null() { return None; }

        let rx = Characteristic(svc, GUID::from_u128(0x65786365_6c70_6f69_6e74_2e636f6d0001), deadline)?;
        let tx = Characteristic(svc, GUID::from_u128(0x65786365_6c70_6f69_6e74_2e636f6d0002), deadline)?;
        let mut rp: i32 = 0;
        let mut tp: i32 = 0;
        if failed((*rx).Properties(&mut rp)) || failed((*tx).Properties(&mut tp))
            || (rp & 16) == 0 || (tp & 12) == 0 { return None; }

        // A 3-byte buffer holding the speaker-info request {AA, 11, 00}.
        let bf = Factory("Windows.Storage.Streams.Buffer", &IID_BufferFactory)?;
        keep.push(bf as *mut c_void);
        let mut buf: *mut IBufferAbi = std::ptr::null_mut();
        if failed((*(bf as *mut IBufferFactory)).Create(3, &mut buf)) || buf.is_null() {
            return None;
        }
        keep.push(buf as *mut c_void);
        if failed((*buf).put_Length(3)) { return None; }
        let mut bytes: *mut IBufferByteAccessAbi = std::ptr::null_mut();
        if failed(qi(buf as *mut c_void, &IID_BufferByteAccess, &mut bytes)) || bytes.is_null() { return None; }
        keep.push(bytes as *mut c_void);
        let mut p: *mut u8 = std::ptr::null_mut();
        if failed((*bytes).Buffer(&mut p)) || p.is_null() { return None; }
        *p = 0xAA;
        *p.add(1) = 0x11;
        *p.add(2) = 0x00;

        // Subscribe to notifications, enable them via the CCCD, then send the request.
        if let Ok(mut g) = NOTIFY_INFO.lock() { *g = JblInfo::new(); }
        let mut token = EventRegistrationToken { value: 0 };
        if failed((*rx).AddChanged(&G_NOTIFY_HANDLER as *const _ as *mut c_void, &mut token)) { return None; }
        let mut notifyOp: *mut IAsyncOp = std::ptr::null_mut();
        let mut result: i32 = -1;
        if failed((*rx).WriteCccd(1, &mut notifyOp)) { return None; }
        if !Await(notifyOp, &mut result as *mut i32 as *mut *mut c_void, deadline) || result != 0 { return None; }
        (*rx).RemoveChanged(token);

        let mut writeOp: *mut IAsyncOp = std::ptr::null_mut();
        result = -1;
        let opt = if tp & 8 != 0 { 0 } else { 1 };
        if failed((*tx).WriteOption(buf, opt, &mut writeOp)) { return None; }
        if !Await(writeOp, &mut result as *mut i32 as *mut *mut c_void, deadline) || result != 0 { return None; }

        // Wait for a frame from THIS speaker (pid 0x2107 and the address in either byte order).
        while now_ms() < deadline {
            let ready = if let Ok(g) = NOTIFY_INFO.lock() {
                let i = &*g;
                i.pid == 0x2107 && i.percent >= 0
                    && (c.addr == sp.address || i.address == sp.address
                        || ReverseAddress(i.address) == sp.address)
            } else { false };
            if ready {
                let (percent, charging) = if let Ok(g) = NOTIFY_INFO.lock() {
                    (g.percent, g.charging)
                } else { return None; };
                return Some(DeviceStatus {
                    key: sp.key.clone(),
                    name: sp.name.clone(),
                    via: "Bluetooth LE".into(),
                    kind: DeviceKind::Other, // no DeviceKind::Speaker exists
                    percent,
                    charging,
                    grace_sec: 120,
                    ..DeviceStatus::default()
                });
            }
            sleep_ms(20);
        }
        None
    }
}

/// Calls RoInitialize for the current thread and RoUninitialize on drop.
struct RadioInit;
impl RadioInit {
    fn new() -> Option<RadioInit> {
        if succeeded(unsafe { RoInitialize(RO_INIT_MULTITHREADED) }) { Some(RadioInit) } else { None }
    }
}
impl Drop for RadioInit {
    fn drop(&mut self) { unsafe { RoUninitialize(); } }
}

// ---- notify handler: feeds the speaker's characteristic-value frames into JblInfo ------------------

static NOTIFY_INFO: Mutex<JblInfo> = Mutex::new(JblInfo::new());

#[repr(C)]
struct NotifyHandler { vtbl: *const NotifyHandlerVtbl }
unsafe impl Send for NotifyHandler {}
unsafe impl Sync for NotifyHandler {}

#[repr(C)]
struct NotifyHandlerVtbl {
    base: IUnknown_Vtbl,
    Invoke: unsafe extern "system" fn(this: *mut c_void, sender: *mut c_void, args: *mut c_void) -> HRESULT,
}

unsafe extern "system" fn notify_QueryInterface(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        if guid_eq(&*iid, &IID_IUnknown) || guid_eq(&*iid, &IID_Agile)
            || guid_eq(&*iid, &IID_ValueChangedHandler) {
            *out = this;
            return S_OK;
        }
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}
unsafe extern "system" fn notify_AddRef(_this: *mut c_void) -> u32 { 2 }
unsafe extern "system" fn notify_Release(_this: *mut c_void) -> u32 { 1 }

unsafe extern "system" fn notify_Invoke(_this: *mut c_void, _sender: *mut c_void, argsObj: *mut c_void) -> HRESULT {
    unsafe {
        let mut a: *mut IChanged = std::ptr::null_mut();
        if succeeded(qi(argsObj, &IID_ValueChangedArgs, &mut a)) && !a.is_null() {
            let mut buf: *mut IBufferAbi = std::ptr::null_mut();
            let mut bytes: *mut IBufferByteAccessAbi = std::ptr::null_mut();
            let mut p: *mut u8 = std::ptr::null_mut();
            let mut len: u32 = 0;
            if succeeded((*a).Value(&mut buf)) && !buf.is_null()
                && succeeded((*buf).get_Length(&mut len))
                && succeeded(qi(buf as *mut c_void, &IID_BufferByteAccess, &mut bytes))
                && !bytes.is_null()
                && succeeded((*bytes).Buffer(&mut p)) && !p.is_null()
            {
                if let Ok(mut g) = NOTIFY_INFO.lock() {
                    g.feed(std::slice::from_raw_parts(p, len as usize));
                }
            }
            release(bytes as *mut c_void);
            release(buf as *mut c_void);
            release(a as *mut c_void);
        }
    }
    S_OK
}

static G_NOTIFY_HANDLER: NotifyHandler = NotifyHandler {
    vtbl: &NotifyHandlerVtbl {
        base: IUnknown_Vtbl {
            QueryInterface: notify_QueryInterface,
            AddRef: notify_AddRef,
            Release: notify_Release,
        },
        Invoke: notify_Invoke,
    },
};

// ---- poll entry ------------------------------------------------------------------------------------

/// The refresh, run on its own thread: one query per connected speaker, with a previously verified
/// BLE address skipping the 2.5 s discovery scan.
fn RefreshJblSpeakers(out: &mut Vec<DeviceStatus>, known: &mut BTreeMap<String, Candidate>) {
    let speakers = Speakers();
    if speakers.is_empty() { known.clear(); return; }
    let Some(_radio) = RadioInit::new() else { return; };
    for sp in &speakers {
        // A previously verified BLE address avoids the discovery scan on routine refreshes.
        if let Some(old) = known.get(&sp.key).copied() {
            if let Some(st) = unsafe { Query(&old, sp, now_ms() + 4000) } {
                out.push(st);
                continue;
            }
            known.remove(&sp.key);
        }
        // The first discovery keeps the original hardware-tested scan and fallback.
        let mut list = Scan();
        if !list.iter().any(|c| c.addr == sp.address) {
            list.push(Candidate { addr: sp.address, type_: -1, rssi: -127 });
        }
        let deadline = now_ms() + 10000;
        for c in &list {
            if now_ms() >= deadline { break; }
            if let Some(st) = unsafe { Query(c, sp, deadline) } {
                known.insert(sp.key.clone(), *c);
                out.push(st);
                break;
            }
        }
    }
}

pub fn poll_jbl_speaker(ctx: &mut PollContext) {
    // Connecting to the speaker takes seconds (and up to 10 s for the first discovery), so a
    // background worker refreshes it about once a minute and every poll reports the latest
    // result, like the marshall and gamesir_ble drivers. A one-shot --list usually finishes
    // before the first reading.
    static LOCK: Mutex<()> = Mutex::new(());
    static CACHED: Mutex<Vec<DeviceStatus>> = Mutex::new(Vec::new());
    static CACHED_AT: Mutex<u64> = Mutex::new(0);
    static STARTED: Mutex<bool> = Mutex::new(false);

    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
        if !*started {
            *started = true;
            let _ = std::thread::Builder::new()
                .name("jbl-speaker".into())
                .spawn(|| {
                    let mut known: BTreeMap<String, Candidate> = BTreeMap::new();
                    loop {
                        let mut out: Vec<DeviceStatus> = Vec::new();
                        RefreshJblSpeakers(&mut out, &mut known);
                        if let Ok(mut g) = CACHED.lock() { *g = out; }
                        if let Ok(mut t) = CACHED_AT.lock() { *t = now_ms(); }
                        sleep_ms(60 * 1000);
                    }
                });
        }
    }
    let fresh = {
        let t = *CACHED_AT.lock().unwrap_or_else(|e| e.into_inner());
        t != 0 && now_ms().wrapping_sub(t) < 5 * 60 * 1000
    };
    if fresh {
        if let Ok(g) = CACHED.lock() {
            for s in g.iter() { ctx.out.push(s.clone()); }
        }
    }
}

// ---- tests (tests/jbl_speaker_protocol_test.cpp) ----------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_frame() {
        let mut info = JblInfo::new();
        info.feed(&[0xAA, 0x12, 0x03, 0x00, 0x44, 0x64]); // 100 %, not charging
        assert_eq!(info.percent, 100);
        assert!(!info.charging);
        assert!(info.pending.is_empty());

        info.feed(&[0xAA, 0x12, 0x03, 0x00, 0x44, 0xB4]); // 52 %, charging (bit 7)
        assert_eq!(info.percent, 52);
        assert!(info.charging);
    }

    #[test]
    fn implausible_percent_ignored() {
        let mut info = JblInfo::new();
        info.feed(&[0xAA, 0x12, 0x03, 0x00, 0x44, 0xFF]); // 127 % > 100: not a battery frame
        assert_eq!(info.percent, -1);
        assert!(info.pending.is_empty()); // ... but the frame is still consumed
    }

    #[test]
    fn pid_and_address_frames() {
        let mut info = JblInfo::new();
        info.feed(&[0xAA, 0x12, 0x04, 0x00, 0x42, 0x21, 0x07]);
        assert_eq!(info.pid, 0x2107);
        info.feed(&[0xAA, 0x12, 0x08, 0x00, 0x48, 0x00, 0x02, 0x5B, 0x12, 0x34, 0x56]);
        assert_eq!(info.address, 0x00025B123456);
    }

    #[test]
    fn split_frames_buffered() {
        let mut info = JblInfo::new();
        info.feed(&[0xAA, 0x12, 0x03, 0x00]); // header only
        assert_eq!(info.percent, -1);
        info.feed(&[0x44, 0x32]); // completes: 50 %, not charging
        assert_eq!(info.percent, 50);
        assert!(!info.charging);
    }

    #[test]
    fn garbage_is_skipped() {
        let mut info = JblInfo::new();
        info.feed(&[0x01, 0x02, 0x99, 0xAA, 0x12, 0x03, 0x00, 0x44, 0x19]);
        assert_eq!(info.percent, 25);
    }

    #[test]
    fn long_length_frames() {
        let mut info = JblInfo::new();
        // 0x96 carries a big-endian 16-bit length: a 4-byte header.
        info.feed(&[0xAA, 0x96, 0x00, 0x02, 0xAB, 0xCD]);
        assert!(info.pending.is_empty());
        // An implausible length (0x92 with len 0xFFFF > 4096) resyncs by skipping the start
        // byte; the following battery frame then decodes to 85 %.
        info.feed(&[0xAA, 0x92, 0xFF, 0xFF, 0xAA, 0x12, 0x03, 0x00, 0x44, 0x55]);
        assert_eq!(info.percent, 85);
    }

    #[test]
    fn pending_buffer_capped() {
        // An incomplete long-length frame stays buffered across feeds ...
        let mut info = JblInfo::new();
        info.feed(&[0xAA, 0x96, 0x00, 0x05, 0x01, 0x02]); // header + partial payload (len 5)
        assert_eq!(info.percent, -1);
        info.feed(&[0x03, 0x04, 0x05]); // completes; consumed, nothing decoded
        assert!(info.pending.is_empty());

        // ... and the pending buffer is cleared once it would exceed 8 KiB.
        let mut big = JblInfo::new();
        for _ in 0..2100 { big.feed(&[0xAA, 0x92, 0x0F, 0xFF]); } // len 4095: never completes
        assert!(big.pending.len() <= 8192);
    }

    #[test]
    fn full_reading_sequence() {
        let mut info = JblInfo::new();
        info.feed(&[0xAA, 0x12, 0x04, 0x00, 0x42, 0x21, 0x07]); // pid
        info.feed(&[0xAA, 0x12, 0x08, 0x00, 0x48, 0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6]); // address
        info.feed(&[0xAA, 0x12, 0x03, 0x00, 0x44, 0xD3]); // 83 %, charging
        assert_eq!(info.pid, 0x2107);
        assert_eq!(info.address, 0xA1B2C3D4E5F6);
        assert_eq!(info.percent, 83);
        assert!(info.charging);
        assert!(info.pending.is_empty());
    }

    #[test]
    fn reverse_address() {
        assert_eq!(ReverseAddress(0x123456ABCDEF), 0xEFCDAB563412);
    }
}