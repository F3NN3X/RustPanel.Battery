//! Marshall EMBERTON II Bluetooth speaker.
//!
//! Paired with Windows the speaker is audio only (A2DP sink + AVRCP, no Hands-Free), so Windows
//! has no battery level for it and the Bluetooth fallback skips it. The level lives on its
//! Bluetooth LE side, which Marshall's app reads: the standard Battery Service 0x180F, Battery
//! Level 0x2A19, one byte 0-100 (10% steps). Windows does not pair that LE side (pairing fails),
//! but the speaker lets an unpaired client read Battery Level.
//!
//! The LE side advertises from a rotating private address, so the advertisement alone does not
//! say which "EMBERTON II [LE]" is the one paired with this PC. The speaker's Fast Pair Message
//! Stream (RFCOMM service {df21fe2c-2515-4fdb-8886-f12c4d67927c}, reachable through the existing
//! Classic pairing) does: right after the stream opens the speaker sends its Fast Pair model id
//! and its current LE address (fastpair_stream.h). Nothing is ever sent on the stream, and on LE
//! only Battery Level is read (no writes, no notifications).
//!
//! Windows only opens a random LE address it has recently heard advertising, so a shared passive
//! advertisement watcher (listen only) is started and the lookup is retried for a few seconds;
//! the speaker advertises about once a second. Right after an LE connection the speaker can
//! report a placeholder 100% for about two seconds before the real level, so the level is read
//! twice, 2.5 s apart, and the second read is used. Ported from marshall.cpp / fastpair_stream.h
//! (worked out from an Android HCI log of the Marshall Bluetooth app and nRF Connect, tested on
//! a real EMBERTON II, firmware 14.0.35).
//!
//! Connecting takes seconds (or fails while the speaker is out of range), so the query runs on
//! its own thread at most every two minutes and the poll reports the cached result.
#![allow(dead_code)]  // unused vtable slots of the hand-rolled WinRT ABI
#![allow(non_snake_case)]  // the WinRT ABI structs keep the Windows SDK vtable member names
#![allow(non_upper_case_globals)]  // ... and the C++ constant names

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use windows_sys::core::{GUID, HSTRING, HRESULT, IInspectable_Vtbl, IUnknown_Vtbl};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW, DIGCF_ALLCLASSES, DIGCF_PRESENT,
    SP_DEVINFO_DATA,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_FriendlyName, DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_STRING,
};
use windows_sys::Win32::Foundation::DEVPROPKEY;
use windows_sys::Win32::Networking::WinSock::{
    closesocket, connect, ioctlsocket, recv, select, socket, WSAGetLastError, WSAStartup, FD_SET,
    FIONBIO, INVALID_SOCKET, SOCKADDR, SOCK_STREAM, SOCKET, TIMEVAL, WSADATA, WSAEWOULDBLOCK,
};

use crate::devices::{DeviceKind, DeviceStatus};
use crate::hid::PollContext;
use crate::win::{now_ms, sleep_ms, to_wide, wide_to_string};

fn succeeded(hr: HRESULT) -> bool { hr >= 0 }
fn failed(hr: HRESULT) -> bool { hr < 0 }

// DEVPKEY_Device_IsConnected ({83da6326-97a6-4088-9453-a1923f573b29}, pid 15)
const kIsConnected: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x83da6326_97a6_4088_9453_a1923f573b29),
    pid: 15,
};

// ws2bth.h keeps these behind windows-sys' Win32_Devices_Bluetooth feature, which the crate does
// not enable; the ABI is declared here like the C++ includes ws2bth.h.
const AF_BTH: u16 = 32;
const BTHPROTO_RFCOMM: i32 = 3;

#[repr(C)]
struct SockAddrBth {
    addressFamily: u16,
    btAddr: u64,
    serviceClassId: GUID,
    port: u32,
}

// {df21fe2c-2515-4fdb-8886-f12c4d67927c}: Fast Pair Message Stream (RFCOMM).
const kMessageStream: GUID = GUID::from_u128(0xdf21fe2c_2515_4fdb_8886_f12c4d67927c);
const kStreamNodePrefix: &str = "BTHENUM\\{DF21FE2C-2515-4FDB-8886-F12C4D67927C}";
// {0000180f-0000-1000-8000-00805f9b34fb}: Battery Service.
const kBatteryService: GUID = GUID::from_u128(0x0000180f_0000_1000_8000_00805f9b34fb);
// {00002a19-0000-1000-8000-00805f9b34fb}: Battery Level.
const kBatteryLevel: GUID = GUID::from_u128(0x00002a19_0000_1000_8000_00805f9b34fb);

/// Fast Pair model ids this driver reads. Only the EMBERTON II has been checked; other Marshall
/// speakers may work the same way but are not matched until someone verifies them.
const kModelIds: [u32; 1] = [0x15AE46]; // EMBERTON II

const kQueryEveryMs: u64 = 120 * 1000; // successful reads
const kRetryMs: u64 = 60 * 1000;       // after a failed read (speaker off, out of range)
const kStaleMs: u64 = 6 * 60 * 1000;   // stop reporting a reading this old
const kSettleMs: u64 = 2500;           // between the two reads (placeholder 100% after connecting)
const kLookupTries: u32 = 10;          // 500 ms apart: wait up to ~5 s to hear the LE address

// ---- Google Fast Pair Message Stream parser (fastpair_stream.h, pure and testable) ----------------
// Each message: [group][code][length, 2 bytes big-endian][data...]. Messages may be split across
// or share socket reads, so the parser works on everything received so far. Group 0x03 (device
// information event): code 0x01 model id (3 bytes, big-endian), code 0x02 BLE address updated
// (6 bytes, most significant byte first). Layout from the Fast Pair specification
// (developers.google.com/nearby/fast-pair/specifications/extensions/messagestream).

const kGroupDeviceInfo: u8 = 0x03;
const kCodeModelId: u8 = 0x01;
const kCodeBleAddress: u8 = 0x02;

#[derive(Default)]
struct FastPairInfo {
    has_model_id: bool,
    model_id: u32,    // 24-bit Fast Pair model id
    has_le_address: bool,
    le_address: u64,  // 48-bit, as Windows' BluetoothLEDevice expects it (aa:bb:.. = 0xaabb..)
}

/// Reads every complete message in `data` and records the ones above (later ones win). Returns
/// the number of bytes consumed by complete messages; a trailing partial message is left for the
/// next call (the C++ `FastPairStream::Parse`).
fn ParseFastPair(data: &[u8], info: &mut FastPairInfo) -> usize {
    let size = data.len();
    let mut pos = 0usize;
    while size - pos >= 4 {
        let len = (data[pos + 2] as usize) << 8 | data[pos + 3] as usize;
        if size - pos - 4 < len { break; } // incomplete: wait for more bytes
        let p = &data[pos + 4..pos + 4 + len];
        if data[pos] == kGroupDeviceInfo && data[pos + 1] == kCodeModelId && len == 3 {
            info.model_id = (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32;
            info.has_model_id = true;
        } else if data[pos] == kGroupDeviceInfo && data[pos + 1] == kCodeBleAddress && len == 6 {
            let mut a = 0u64;
            for &b in p { a = (a << 8) | b as u64; }
            info.le_address = a;
            info.has_le_address = a != 0;
        }
        pos += 4 + len;
    }
    pos
}

fn KnownModel(id: u32) -> bool { kModelIds.contains(&id) }

// ---- paired, connected EMBERTON speakers -----------------------------------------------------------

struct Speaker { name: String, addrText: String, addr: u64 } // Classic (public) address

fn LooksLikeEmberton(name: &str) -> bool {
    name.to_lowercase().starts_with("emberton")
}

/// Paired, connected EMBERTON speakers whose Classic pairing exposes the Fast Pair Message
/// Stream (the C++ `FindConnectedSpeakers`).
fn FindConnectedSpeakers() -> Vec<Speaker> {
    let mut streamNodes: Vec<String> = Vec::new();
    let mut candidates: Vec<Speaker> = Vec::new();
    unsafe {
        let di = SetupDiGetClassDevsW(std::ptr::null(), to_wide("BTHENUM").as_ptr(),
                                      std::ptr::null_mut(), DIGCF_ALLCLASSES | DIGCF_PRESENT);
        if di == -1 { return Vec::new(); }  // INVALID_HANDLE_VALUE (HDEVINFO is isize)
        let mut dd: SP_DEVINFO_DATA = std::mem::zeroed();
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let mut i = 0u32;
        while SetupDiEnumDeviceInfo(di, i, &mut dd) != 0 {
            i += 1;
            let mut inst = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(di, &dd, inst.as_mut_ptr(), 512,
                                           std::ptr::null_mut()) == 0 { continue; }
            let inst_s = wide_to_string(&inst);
            if inst_s.to_ascii_uppercase().starts_with(&kStreamNodePrefix.to_ascii_uppercase()) {
                streamNodes.push(inst_s);
                continue;
            }
            if !inst_s.to_ascii_uppercase().starts_with("BTHENUM\\DEV_") { continue; }
            let hex: String = inst_s[12..].chars().take(12).collect();
            if hex.chars().count() != 12 { continue; }
            let Ok(addr) = u64::from_str_radix(&hex, 16) else { continue };
            if addr == 0 { continue; }
            let mut t: u32 = 0;
            let mut conn: u8 = 0; // DEVPROP_BOOLEAN
            if SetupDiGetDevicePropertyW(di, &dd, &kIsConnected, &mut t, &mut conn, 1,
                                         std::ptr::null_mut(), 0) == 0
                || t != DEVPROP_TYPE_BOOLEAN || conn == 0 { continue; }
            let mut name = [0u16; 256];
            if SetupDiGetDevicePropertyW(di, &dd, &DEVPKEY_Device_FriendlyName, &mut t,
                                         name.as_mut_ptr() as *mut u8,
                                         ((name.len() - 1) * 2) as u32, std::ptr::null_mut(), 0) == 0
                || t != DEVPROP_TYPE_STRING { continue; }
            let name_s = wide_to_string(&name);
            if !LooksLikeEmberton(&name_s) { continue; }
            candidates.push(Speaker { name: name_s, addrText: hex.to_ascii_uppercase(), addr });
        }
        SetupDiDestroyDeviceInfoList(di);
    }
    // Service node ids end in "...&<address>_C00000000".
    let mut out: Vec<Speaker> = Vec::new();
    for s in candidates {
        let needle = format!("&{}_", s.addrText);
        if streamNodes.iter().any(|n| n.contains(&needle)) {
            out.push(s);
        }
    }
    out
}

// ---- RFCOMM helpers (same shapes as galaxy_buds.rs) ---------------------------------------------------

fn StartWinsock() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| unsafe {
        let mut wsa: WSADATA = std::mem::zeroed();
        WSAStartup(0x0202, &mut wsa) == 0  // MAKEWORD(2, 2)
    })
}

// The ws2_32 FD_SET / FD_ISSET macros (windows-sys ships only the fd_set struct).
fn fd_insert(s: SOCKET, set: &mut FD_SET) {
    for i in 0..set.fd_count as usize {
        if set.fd_array[i] == s { return; }
    }
    if (set.fd_count as usize) < set.fd_array.len() {
        set.fd_array[set.fd_count as usize] = s;
        set.fd_count += 1;
    }
}
fn fd_isset(s: SOCKET, set: &FD_SET) -> bool {
    (0..set.fd_count as usize).any(|i| set.fd_array[i] == s)
}

// Waits until `s` is readable (read) or connected (write). Returns false on timeout or error.
fn WaitSocket(s: SOCKET, forWrite: bool, timeoutMs: i32) -> bool {
    unsafe {
        let mut set: FD_SET = std::mem::zeroed();
        let mut err: FD_SET = std::mem::zeroed();
        fd_insert(s, &mut set);
        fd_insert(s, &mut err);
        let tv = TIMEVAL { tv_sec: timeoutMs / 1000, tv_usec: (timeoutMs % 1000) * 1000 };
        let r = select(0,
                       if forWrite { std::ptr::null_mut() } else { &mut set },
                       if forWrite { &mut set } else { std::ptr::null_mut() },
                       &mut err, &tv);
        r > 0 && fd_isset(s, &set) && !fd_isset(s, &err)
    }
}

/// Opens the Message Stream and collects what the speaker sends by itself. Listen only: nothing
/// is ever written to the stream (the C++ `ReadStreamInfo`).
fn ReadStreamInfo(addr: u64, info: &mut FastPairInfo) -> bool {
    unsafe {
        let s = socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM);
        if s == INVALID_SOCKET { return false; }
        let mut nonBlocking: u32 = 1;
        ioctlsocket(s, FIONBIO, &mut nonBlocking);
        let mut sa: SockAddrBth = std::mem::zeroed();
        sa.addressFamily = AF_BTH;
        sa.btAddr = addr;
        sa.serviceClassId = kMessageStream; // Windows looks the RFCOMM channel up over SDP
        sa.port = 0;
        if connect(s, &sa as *const SockAddrBth as *const SOCKADDR,
                   std::mem::size_of::<SockAddrBth>() as i32) == 0
            || (WSAGetLastError() == WSAEWOULDBLOCK && WaitSocket(s, true, 3000)) {
            let mut buf: Vec<u8> = Vec::new();
            let deadline = now_ms() + 2000;
            while !(info.has_model_id && info.has_le_address) && buf.len() < 4096 {
                let now = now_ms();
                if now >= deadline { break; }
                if !WaitSocket(s, false, (deadline - now) as i32) { break; }
                let mut chunk = [0u8; 512];
                let n = recv(s, chunk.as_mut_ptr(), chunk.len() as i32, 0);
                if n <= 0 { break; }
                buf.extend_from_slice(&chunk[..n as usize]);
                let used = ParseFastPair(&buf, info);
                buf.drain(..used);
            }
        }
        closesocket(s);
    }
    info.has_model_id && info.has_le_address
}

// ---- minimal WinRT ABI declarations (windows-sys ships no BluetoothLE/GATT projections) --------------
// Interface ids and vtable order checked against Windows' own metadata (Windows.Devices.winmd) and
// the Windows SDK headers, as in marshall.cpp / jbl_speaker.cpp.

const IID_Watcher: GUID = GUID::from_u128(0xa6ac336f_f3d3_4297_8d6c_c81ea6623f40);
// IBluetoothLEDeviceStatics2 {5f12c06b-3bac-43e8-ad16-563271bd41c2}
const IID_LEDeviceStatics2: GUID = GUID::from_u128(0x5f12c06b_3bac_43e8_ad16_563271bd41c2);
// IBluetoothLEDevice3 {aee9e493-44ac-40dc-af33-b2c13c01ca46}
const IID_LEDevice3: GUID = GUID::from_u128(0xaee9e493_44ac_40dc_af33_b2c13c01ca46);
// IGattDeviceService3 {b293a950-0c53-437c-a9b3-5c3210c6e569}
const IID_GattDeviceService3: GUID = GUID::from_u128(0xb293a950_0c53_437c_a9b3_5c3210c6e569);
// IAsyncInfo {00000036-0000-0000-c000-000000000046}
const IID_AsyncInfo: GUID = GUID::from_u128(0x00000036_0000_0000_c000_000000000046);
// IClosable {30d5a829-7fa4-4026-83bb-d75bae4ea99e}
const IID_Closable: GUID = GUID::from_u128(0x30d5a829_7fa4_4026_83bb_d75bae4ea99e);
const IID_BufferByteAccess: GUID = GUID::from_u128(0x905a0fef_bc53_11df_8c49_001e4fc686da);
const IID_Agile: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);

const kAsyncCompleted: i32 = 1;
const kCacheModeUncached: i32 = 1; // CacheMode::Uncached
const kAddressTypeRandom: i32 = 1; // BluetoothAddressType::Random
const kGattSuccess: i32 = 0;       // GattCommunicationStatus::Success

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

/// The inherited `p->QueryInterface(iid, (void**)&q)`: vtable slot 0 of every interface.
unsafe fn qi<T>(obj: *mut std::ffi::c_void, iid: *const GUID, out: *mut *mut T) -> HRESULT {
    unsafe {
        let vtbl = *(obj as *mut *const IUnknown_Vtbl);
        ((*vtbl).QueryInterface)(obj, iid, out as *mut *mut std::ffi::c_void)
    }
}

/// The inherited `p->Release()`; a no-op on null.
unsafe fn release(p: *mut std::ffi::c_void) {
    unsafe {
        if !p.is_null() {
            let vtbl = *(p as *mut *const IUnknown_Vtbl);
            ((*vtbl).Release)(p);
        }
    }
}

#[repr(C)]
struct IBufferAbi { vtbl: *const IBufferAbi_Vtbl }
#[repr(C)]
struct IBufferAbi_Vtbl {
    base: IInspectable_Vtbl,
    get_Capacity: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut u32) -> HRESULT,
    get_Length: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut u32) -> HRESULT,
    put_Length: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: u32) -> HRESULT,
}
impl IBufferAbi {
    unsafe fn get_Length(&mut self, v: *mut u32) -> HRESULT {
        unsafe { ((*self.vtbl).get_Length)(self as *mut _ as *mut std::ffi::c_void, v) }
    }
}

#[repr(C)]
struct IBufferByteAccessAbi { vtbl: *const IBufferByteAccessAbi_Vtbl }
#[repr(C)]
struct IBufferByteAccessAbi_Vtbl {
    base: IUnknown_Vtbl,
    Buffer: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut *mut u8) -> HRESULT,
}
impl IBufferByteAccessAbi {
    unsafe fn Buffer(&mut self, v: *mut *mut u8) -> HRESULT {
        unsafe { ((*self.vtbl).Buffer)(self as *mut _ as *mut std::ffi::c_void, v) }
    }
}

/// IBluetoothLEAdvertisementWatcher (listen-only use: Start is all this driver needs).
#[repr(C)]
struct IWatcher { vtbl: *const IWatcher_Vtbl }
#[repr(C)]
struct IWatcher_Vtbl {
    base: IInspectable_Vtbl,
    get_MinSamplingInterval: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i64) -> HRESULT,
    get_MaxSamplingInterval: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i64) -> HRESULT,
    get_MinOutOfRangeTimeout: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i64) -> HRESULT,
    get_MaxOutOfRangeTimeout: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i64) -> HRESULT,
    get_Status: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i32) -> HRESULT,
    get_ScanningMode: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i32) -> HRESULT,
    put_ScanningMode: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: i32) -> HRESULT,
    get_SignalStrengthFilter: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut *mut std::ffi::c_void) -> HRESULT,
    put_SignalStrengthFilter: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut std::ffi::c_void) -> HRESULT,
    get_AdvertisementFilter: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut *mut std::ffi::c_void) -> HRESULT,
    put_AdvertisementFilter: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut std::ffi::c_void) -> HRESULT,
    Start: unsafe extern "system" fn(this: *mut std::ffi::c_void) -> HRESULT,
    Stop: unsafe extern "system" fn(this: *mut std::ffi::c_void) -> HRESULT,
    add_Received: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, handler: *mut std::ffi::c_void, token: *mut i64) -> HRESULT,
    remove_Received: unsafe extern "system" fn(this: *mut std::ffi::c_void, token: i64) -> HRESULT,
}
impl IWatcher {
    unsafe fn put_ScanningMode(&mut self, v: i32) -> HRESULT {
        unsafe { ((*self.vtbl).put_ScanningMode)(self as *mut _ as *mut std::ffi::c_void, v) }
    }
    unsafe fn Start(&mut self) -> HRESULT {
        unsafe { ((*self.vtbl).Start)(self as *mut _ as *mut std::ffi::c_void) }
    }
}

/// IAsyncOperation<T>: GetResults returns T's default interface (a pointer out param).
#[repr(C)]
struct IAsyncOp { vtbl: *const IAsyncOp_Vtbl }
#[repr(C)]
struct IAsyncOp_Vtbl {
    base: IInspectable_Vtbl,
    put_Completed: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut std::ffi::c_void) -> HRESULT,
    get_Completed: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut *mut std::ffi::c_void) -> HRESULT,
    GetResults: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut *mut std::ffi::c_void) -> HRESULT,
}
impl IAsyncOp {
    unsafe fn GetResults(&mut self, v: *mut *mut std::ffi::c_void) -> HRESULT {
        unsafe { ((*self.vtbl).GetResults)(self as *mut _ as *mut std::ffi::c_void, v) }
    }
}

/// IAsyncInfo (QI'd from every operation).
#[repr(C)]
struct IAsyncInfo { vtbl: *const IAsyncInfo_Vtbl }
#[repr(C)]
struct IAsyncInfo_Vtbl {
    base: IInspectable_Vtbl,
    get_Id: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut u32) -> HRESULT,
    get_Status: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i32) -> HRESULT,
    Cancel: unsafe extern "system" fn(this: *mut std::ffi::c_void) -> HRESULT,
    Close: unsafe extern "system" fn(this: *mut std::ffi::c_void) -> HRESULT,
    get_ErrorCode: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut HRESULT) -> HRESULT,
    get_ErrorCount: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut u32) -> HRESULT,
}
impl IAsyncInfo {
    unsafe fn get_Status(&mut self, v: *mut i32) -> HRESULT {
        unsafe { ((*self.vtbl).get_Status)(self as *mut _ as *mut std::ffi::c_void, v) }
    }
    unsafe fn Cancel(&mut self) -> HRESULT {
        unsafe { ((*self.vtbl).Cancel)(self as *mut _ as *mut std::ffi::c_void) }
    }
}

/// IVectorView<T> (only the first two methods are used).
#[repr(C)]
struct IVectorViewAbi { vtbl: *const IVectorViewAbi_Vtbl }
#[repr(C)]
struct IVectorViewAbi_Vtbl {
    base: IInspectable_Vtbl,
    GetAt: unsafe extern "system" fn(this: *mut std::ffi::c_void, i: u32, v: *mut *mut std::ffi::c_void) -> HRESULT,
    get_Size: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut u32) -> HRESULT,
}
impl IVectorViewAbi {
    unsafe fn GetAt(&mut self, i: u32, v: *mut *mut std::ffi::c_void) -> HRESULT {
        unsafe { ((*self.vtbl).GetAt)(self as *mut _ as *mut std::ffi::c_void, i, v) }
    }
}

#[repr(C)]
struct ILEDeviceStatics2 { vtbl: *const ILEDeviceStatics2_Vtbl }
#[repr(C)]
struct ILEDeviceStatics2_Vtbl {
    base: IInspectable_Vtbl,
    GetDeviceSelectorFromPairingState: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, paired: u8, v: *mut HSTRING) -> HRESULT,
    GetDeviceSelectorFromConnectionStatus: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, status: i32, v: *mut HSTRING) -> HRESULT,
    GetDeviceSelectorFromDeviceName: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, name: HSTRING, v: *mut HSTRING) -> HRESULT,
    GetDeviceSelectorFromBluetoothAddress: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, addr: u64, v: *mut HSTRING) -> HRESULT,
    GetDeviceSelectorFromBluetoothAddressWithType: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, addr: u64, ty: i32, v: *mut HSTRING) -> HRESULT,
    GetDeviceSelectorFromAppearance: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, appearance: *mut std::ffi::c_void, v: *mut HSTRING) -> HRESULT,
    FromBluetoothAddressWithTypeAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, addr: u64, ty: i32, op: *mut *mut IAsyncOp) -> HRESULT,
}
impl ILEDeviceStatics2 {
    unsafe fn FromBluetoothAddressWithTypeAsync(&mut self, addr: u64, ty: i32, op: *mut *mut IAsyncOp) -> HRESULT {
        unsafe {
            ((*self.vtbl).FromBluetoothAddressWithTypeAsync)(
                self as *mut _ as *mut std::ffi::c_void, addr, ty, op)
        }
    }
}

#[repr(C)]
struct ILEDevice3 { vtbl: *const ILEDevice3_Vtbl }
#[repr(C)]
struct ILEDevice3_Vtbl {
    base: IInspectable_Vtbl,
    get_DeviceAccessInformation: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, v: *mut *mut std::ffi::c_void) -> HRESULT,
    RequestAccessAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, op: *mut *mut IAsyncOp) -> HRESULT,
    GetGattServicesAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, op: *mut *mut IAsyncOp) -> HRESULT,
    GetGattServicesWithCacheModeAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, mode: i32, op: *mut *mut IAsyncOp) -> HRESULT,
    GetGattServicesForUuidAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, uuid: GUID, op: *mut *mut IAsyncOp) -> HRESULT,
    GetGattServicesForUuidWithCacheModeAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, uuid: GUID, mode: i32, op: *mut *mut IAsyncOp) -> HRESULT,
}
impl ILEDevice3 {
    unsafe fn GetGattServicesForUuidWithCacheModeAsync(&mut self, uuid: GUID, mode: i32, op: *mut *mut IAsyncOp) -> HRESULT {
        unsafe {
            ((*self.vtbl).GetGattServicesForUuidWithCacheModeAsync)(
                self as *mut _ as *mut std::ffi::c_void, uuid, mode, op)
        }
    }
}

/// IGattDeviceServicesResult / IGattCharacteristicsResult: status, protocol error, items.
#[repr(C)]
struct IGattListResult { vtbl: *const IGattListResult_Vtbl }
#[repr(C)]
struct IGattListResult_Vtbl {
    base: IInspectable_Vtbl,
    get_Status: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i32) -> HRESULT,
    get_ProtocolError: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, v: *mut *mut std::ffi::c_void) -> HRESULT,
    get_Items: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, v: *mut *mut IVectorViewAbi) -> HRESULT,
}
impl IGattListResult {
    unsafe fn get_Status(&mut self, v: *mut i32) -> HRESULT {
        unsafe { ((*self.vtbl).get_Status)(self as *mut _ as *mut std::ffi::c_void, v) }
    }
    unsafe fn get_Items(&mut self, v: *mut *mut IVectorViewAbi) -> HRESULT {
        unsafe { ((*self.vtbl).get_Items)(self as *mut _ as *mut std::ffi::c_void, v) }
    }
}

#[repr(C)]
struct IGattDeviceService3 { vtbl: *const IGattDeviceService3_Vtbl }
#[repr(C)]
struct IGattDeviceService3_Vtbl {
    base: IInspectable_Vtbl,
    get_DeviceAccessInformation: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, v: *mut *mut std::ffi::c_void) -> HRESULT,
    get_Session: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, v: *mut *mut std::ffi::c_void) -> HRESULT,
    get_SharingMode: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i32) -> HRESULT,
    RequestAccessAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, op: *mut *mut IAsyncOp) -> HRESULT,
    OpenAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, mode: i32, op: *mut *mut IAsyncOp) -> HRESULT,
    GetCharacteristicsAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, op: *mut *mut IAsyncOp) -> HRESULT,
    GetCharacteristicsWithCacheModeAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, mode: i32, op: *mut *mut IAsyncOp) -> HRESULT,
    GetCharacteristicsForUuidAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, uuid: GUID, op: *mut *mut IAsyncOp) -> HRESULT,
    GetCharacteristicsForUuidWithCacheModeAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, uuid: GUID, mode: i32, op: *mut *mut IAsyncOp) -> HRESULT,
}
impl IGattDeviceService3 {
    unsafe fn GetCharacteristicsForUuidWithCacheModeAsync(&mut self, uuid: GUID, mode: i32, op: *mut *mut IAsyncOp) -> HRESULT {
        unsafe {
            ((*self.vtbl).GetCharacteristicsForUuidWithCacheModeAsync)(
                self as *mut _ as *mut std::ffi::c_void, uuid, mode, op)
        }
    }
}

#[repr(C)]
struct IGattCharacteristicAbi { vtbl: *const IGattCharacteristicAbi_Vtbl }
#[repr(C)]
struct IGattCharacteristicAbi_Vtbl {
    base: IInspectable_Vtbl,
    GetDescriptors: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, uuid: GUID, v: *mut *mut std::ffi::c_void) -> HRESULT,
    get_CharacteristicProperties: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, v: *mut u32) -> HRESULT,
    get_ProtectionLevel: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i32) -> HRESULT,
    put_ProtectionLevel: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: i32) -> HRESULT,
    get_UserDescription: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut HSTRING) -> HRESULT,
    get_Uuid: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut GUID) -> HRESULT,
    get_AttributeHandle: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut u16) -> HRESULT,
    get_PresentationFormats: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, v: *mut *mut std::ffi::c_void) -> HRESULT,
    ReadValueAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, op: *mut *mut IAsyncOp) -> HRESULT,
    ReadValueWithCacheModeAsync: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, mode: i32, op: *mut *mut IAsyncOp) -> HRESULT,
}
impl IGattCharacteristicAbi {
    unsafe fn ReadValueWithCacheModeAsync(&mut self, mode: i32, op: *mut *mut IAsyncOp) -> HRESULT {
        unsafe {
            ((*self.vtbl).ReadValueWithCacheModeAsync)(
                self as *mut _ as *mut std::ffi::c_void, mode, op)
        }
    }
}

/// IGattReadResult: status + value buffer.
#[repr(C)]
struct IGattReadResultAbi { vtbl: *const IGattReadResultAbi_Vtbl }
#[repr(C)]
struct IGattReadResultAbi_Vtbl {
    base: IInspectable_Vtbl,
    get_Status: unsafe extern "system" fn(this: *mut std::ffi::c_void, v: *mut i32) -> HRESULT,
    get_Value: unsafe extern "system" fn(
        this: *mut std::ffi::c_void, v: *mut *mut IBufferAbi) -> HRESULT,
}
impl IGattReadResultAbi {
    unsafe fn get_Status(&mut self, v: *mut i32) -> HRESULT {
        unsafe { ((*self.vtbl).get_Status)(self as *mut _ as *mut std::ffi::c_void, v) }
    }
    unsafe fn get_Value(&mut self, v: *mut *mut IBufferAbi) -> HRESULT {
        unsafe { ((*self.vtbl).get_Value)(self as *mut _ as *mut std::ffi::c_void, v) }
    }
}

#[repr(C)]
struct IClosableAbi { vtbl: *const IClosableAbi_Vtbl }
#[repr(C)]
struct IClosableAbi_Vtbl {
    base: IInspectable_Vtbl,
    Close: unsafe extern "system" fn(this: *mut std::ffi::c_void) -> HRESULT,
}
impl IClosableAbi {
    unsafe fn Close(&mut self) -> HRESULT {
        unsafe { ((*self.vtbl).Close)(self as *mut _ as *mut std::ffi::c_void) }
    }
}

// ---- WinRT plumbing ----------------------------------------------------------------------------------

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

/// Creates an HSTRING from a Rust string (WindowsCreateString; caller deletes with
/// WindowsDeleteString — the helpers below do that internally where they own the string).
unsafe fn MakeString(s: &str) -> Option<HSTRING> {
    unsafe {
        let w = to_wide(s);
        let mut h: HSTRING = std::ptr::null_mut();
        if failed(WindowsCreateString(w.as_ptr(), (w.len() - 1) as u32, &mut h)) { return None; }
        Some(h)
    }
}

/// Activates a WinRT runtime class (used for the advertisement watcher factory).
unsafe fn Factory(classId: &str, iid: &GUID) -> Option<*mut std::ffi::c_void> {
    unsafe {
        let h = MakeString(classId)?;
        let mut obj: *mut std::ffi::c_void = std::ptr::null_mut();
        let hr = RoGetActivationFactory(h, iid, &mut obj);
        WindowsDeleteString(h);
        if failed(hr) || obj.is_null() { return None; }
        Some(obj)
    }
}

/// Starts a shared, passive advertisement watcher so Windows starts hearing the speaker's LE
/// advertisements (it only opens addresses it has recently seen). The watcher is started once per
/// worker-thread lifetime and left running (like the C++ `StartBleWatcher`).
fn StartBleWatcher() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::Relaxed) { return; }
    unsafe {
        let f = match Factory("Windows.Devices.Bluetooth.Advertisement.BluetoothLEAdvertisementWatcher",
                              &IID_Watcher) { Some(f) => f, None => return };
        let w = f as *mut IWatcher;
        // ScanningMode both (Windows picks the best available); Start on success.
        let _ = (*w).put_ScanningMode(2); // BluetoothLEScanningMode::Active
        let hr = (*w).Start();
        release(f);
        if failed(hr) { STARTED.store(false, std::sync::atomic::Ordering::Relaxed); }
    }
}

/// Polls `op` (IAsyncInfo via QI) until Completed (status 1) or the deadline, cancelling at the
/// deadline. On success writes GetResults into `result`. (Same shape as jbl_speaker.rs.)
unsafe fn Await(op: *mut IAsyncOp, result: *mut *mut std::ffi::c_void, deadline: u64) -> bool {
    unsafe {
        if op.is_null() { return false; }
        let mut info: *mut IAsyncInfo = std::ptr::null_mut();
        if failed(qi(op as *mut std::ffi::c_void, &IID_AsyncInfo, &mut info)) || info.is_null() {
            return false;
        }
        // AsyncStatus: 0 = Started, 1 = Completed, 2 = Canceled, 3 = Error.
        let mut status: i32 = 0;
        while now_ms() < deadline {
            if failed((*info).get_Status(&mut status)) { break; }
            if status == 1 {
                release(info as *mut std::ffi::c_void);
                return succeeded((*op).GetResults(result));
            }
            if status != 0 { break; }
            sleep_ms(20);
        }
        (*info).Cancel();
        release(info as *mut std::ffi::c_void);
        false
    }
}

/// First item of an IVectorView result (index 0), or null. The result's Status is checked by the
/// caller before this is called.
unsafe fn FirstItem(view: *mut IVectorViewAbi) -> *mut std::ffi::c_void {
    unsafe {
        let mut item: *mut std::ffi::c_void = std::ptr::null_mut();
        if failed((*view).GetAt(0, &mut item)) { item = std::ptr::null_mut(); }
        item
    }
}

/// Bytes of an IBuffer (Windows.Storage.Streams.IBuffer): copies them out. Returns false on
/// failure; the buffer is released either way.
unsafe fn BufferBytes(buf: *mut IBufferAbi, out: &mut Vec<u8>) -> bool {
    unsafe {
        let mut bytes: *mut IBufferByteAccessAbi = std::ptr::null_mut();
        let mut p: *mut u8 = std::ptr::null_mut();
        let mut len: u32 = 0;
        let ok = !buf.is_null()
            && succeeded((*buf).get_Length(&mut len))
            && succeeded(qi(buf as *mut std::ffi::c_void, &IID_BufferByteAccess, &mut bytes))
            && !bytes.is_null()
            && succeeded((*bytes).Buffer(&mut p)) && !p.is_null();
        if ok && len > 0 {
            out.extend_from_slice(std::slice::from_raw_parts(p, len as usize));
        }
        release(bytes as *mut std::ffi::c_void);
        true
    }
}

/// Closes a WinRT object that implements IClosable (a GattDeviceService holds the LE connection
/// until closed) and releases it.
unsafe fn CloseAndRelease(obj: *mut std::ffi::c_void) {
    unsafe {
        let mut c: *mut IClosableAbi = std::ptr::null_mut();
        if succeeded(qi(obj, &IID_Closable, &mut c)) && !c.is_null() {
            let _ = (*c).Close();
            release(obj); // the QI kept its own reference
        }
        release(obj);
    }
}

// ---- the LE battery query (the C++ `Query`) ----------------------------------------------------------

/// Connects to the speaker's LE side over the address the Fast Pair stream just reported and
/// reads Battery Level twice, `kSettleMs` apart (a fresh LE connection can report a placeholder
/// 100% first). Returns false if any step fails; the caller then retries later.
unsafe fn QueryLe(addr: u64) -> Option<i32> {
    unsafe {
        StartBleWatcher();
        // Windows only opens an LE address it has recently heard advertising, so retry the lookup.
        for attempt in 0..kLookupTries {
            if attempt > 0 { sleep_ms(500); }
            let h = MakeString("Windows.Devices.Bluetooth.BluetoothLEDevice")?;
            let mut devObj: *mut std::ffi::c_void = std::ptr::null_mut();
            let hr = RoGetActivationFactory(h, &IID_LEDeviceStatics2, &mut devObj);
            WindowsDeleteString(h);
            if failed(hr) { continue; }
            let mut op: *mut IAsyncOp = std::ptr::null_mut();
            let s = devObj as *mut ILEDeviceStatics2;
            let start = failed((*s).FromBluetoothAddressWithTypeAsync(addr, kAddressTypeRandom, &mut op));
            release(devObj);
            if start { continue; }
            let deadline = now_ms() + 15000;
            let mut res: *mut std::ffi::c_void = std::ptr::null_mut();
            if !Await(op, &mut res, deadline) || res.is_null() { continue; }
            let mut dev: *mut ILEDevice3 = std::ptr::null_mut();
            if failed(qi(res, &IID_LEDevice3, &mut dev)) || dev.is_null() {
                release(res);
                continue;
            }
            release(res);

            // Battery Service, uncached (the LE side is not paired, so a stale cache cannot be trusted).
            let mut op2: *mut IAsyncOp = std::ptr::null_mut();
            if failed((*dev).GetGattServicesForUuidWithCacheModeAsync(
                kBatteryService, kCacheModeUncached, &mut op2)) {
                release(dev as *mut std::ffi::c_void);
                continue;
            }
            let deadline = now_ms() + 15000;
            let mut svcRes: *mut std::ffi::c_void = std::ptr::null_mut();
            if !Await(op2, &mut svcRes, deadline) || svcRes.is_null() {
                release(dev as *mut std::ffi::c_void);
                continue;
            }
            // The result: status 0 + at least one service.
            let r = svcRes as *mut IGattListResult;
            let mut st: i32 = -1;
            let mut items: *mut IVectorViewAbi = std::ptr::null_mut();
            let listOk = succeeded((*r).get_Status(&mut st))
                && st == kGattSuccess
                && succeeded((*r).get_Items(&mut items))
                && !items.is_null();
            let svcItem = if listOk { FirstItem(items) } else { std::ptr::null_mut() };
            release(svcRes);
            let mut level: Option<i32> = None;
            if !svcItem.is_null() {
                level = QueryLevel(svcItem, kSettleMs);
                CloseAndRelease(svcItem);
            }
            CloseAndRelease(dev as *mut std::ffi::c_void);
            if let Some(p) = level { return Some(p); }
        }
        None
    }
}

/// One uncached Battery Level read (one byte, 0-100) via the service, `settleMs` after the
/// previous read. The service is not closed here; the caller releases it.
unsafe fn ReadLevelOnce(svc: *mut std::ffi::c_void) -> Option<i32> {
    unsafe {
        // Battery Level characteristic within the service.
        let s = svc as *mut IGattDeviceService3;
        let mut op: *mut IAsyncOp = std::ptr::null_mut();
        if failed((*s).GetCharacteristicsForUuidWithCacheModeAsync(
            kBatteryLevel, kCacheModeUncached, &mut op)) {
            return None;
        }
        let mut res: *mut std::ffi::c_void = std::ptr::null_mut();
        if !Await(op, &mut res, now_ms() + 10000) || res.is_null() { return None; }
        let r = res as *mut IGattListResult;
        let mut st: i32 = -1;
        let mut items: *mut IVectorViewAbi = std::ptr::null_mut();
        let listOk = succeeded((*r).get_Status(&mut st))
            && st == kGattSuccess
            && succeeded((*r).get_Items(&mut items))
            && !items.is_null();
        let ch = if listOk { FirstItem(items) } else { std::ptr::null_mut() };
        release(res);
        if ch.is_null() { return None; }
        let c = ch as *mut IGattCharacteristicAbi;
        let mut readOp: *mut IAsyncOp = std::ptr::null_mut();
        let hr = (*c).ReadValueWithCacheModeAsync(kCacheModeUncached, &mut readOp);
        let mut val: Option<i32> = None;
        if succeeded(hr) && !readOp.is_null() {
            let mut vres: *mut std::ffi::c_void = std::ptr::null_mut();
            if Await(readOp, &mut vres, now_ms() + 5000) && !vres.is_null() {
                let rr = vres as *mut IGattReadResultAbi;
                let mut rst: i32 = -1;
                let mut buf: *mut IBufferAbi = std::ptr::null_mut();
                let mut bytes = Vec::new();
                if succeeded((*rr).get_Status(&mut rst)) && rst == kGattSuccess
                    && succeeded((*rr).get_Value(&mut buf)) && !buf.is_null()
                    && BufferBytes(buf, &mut bytes)
                    && !bytes.is_empty() && bytes[0] <= 100
                {
                    val = Some(bytes[0] as i32);
                }
                release(buf as *mut std::ffi::c_void);
                release(vres);
            }
        }
        release(ch);
        val
    }
}

/// Reads Battery Level, then again after `settleMs` (the speaker can report a placeholder 100%
/// right after connecting); the second read wins.
unsafe fn QueryLevel(svc: *mut std::ffi::c_void, settleMs: u64) -> Option<i32> {
    if ReadLevelOnce(svc).is_none() { return None; }
    sleep_ms(settleMs as u32);
    ReadLevelOnce(svc)
}

// ---- the query thread and the poll entry --------------------------------------------------------------

struct Marshall { name: String, addr: u64 } // Classic pairing address
struct State { lastOk: u64, nextTry: u64, level: i32, name: String } // cached result per speaker

/// One refresh per connected speaker, on the worker thread (the C++ `Query`).
fn RefreshMarshall(out: &mut Vec<DeviceStatus>, state: &mut BTreeMap<String, State>) {
    let speakers = FindConnectedSpeakers();
    if speakers.is_empty() { state.clear(); return; }
    let Some(_radio) = RadioInit::new() else { return; };
    let now = now_ms();
    for sp in &speakers {
        let key = format!("marshall:{:012X}", sp.addr);
        let due = match state.get(&key) {
            None => true,
            Some(s) => now >= s.nextTry,
        };
        if !due { continue; }
        let mut info = FastPairInfo::default();
        let level = ReadStreamInfo(sp.addr, &mut info)
            .then(|| unsafe { QueryLe(info.le_address) })
            .flatten();
        let st = state.entry(key.clone()).or_insert_with(|| State {
            lastOk: 0, nextTry: now, level: -1, name: sp.name.clone(),
        });
        st.name = sp.name.clone();
        match level {
            Some(p) => { st.level = p; st.lastOk = now; st.nextTry = now + kQueryEveryMs; }
            None => { st.nextTry = now + kRetryMs; }
        }
    }
    // Report only speakers whose cached reading is still fresh.
    for (key, st) in state.iter() {
        if st.lastOk != 0 && now_ms().wrapping_sub(st.lastOk) < kStaleMs && st.level >= 0 {
            out.push(DeviceStatus {
                key: key.clone(),
                name: st.name.clone(),
                via: "Bluetooth".into(),
                kind: DeviceKind::Other, // no Speaker variant in DeviceKind
                percent: st.level,
                charging: false,
                grace_sec: 600,
                ..DeviceStatus::default()
            });
        }
    }
}

pub fn poll_marshall(ctx: &mut PollContext) {
    // Connecting and reading takes seconds (or fails while the speaker is out of range), so a
    // background worker does the queries and every poll reports the cached result, like the
    // jbl_speaker driver. A one-shot --list usually finishes before the first reading; the first
    // poll waits up to 4 s so a warm cache is common even then.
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
                .name("marshall".into())
                .spawn(|| {
                    let mut state: BTreeMap<String, State> = BTreeMap::new();
                    loop {
                        let mut out: Vec<DeviceStatus> = Vec::new();
                        RefreshMarshall(&mut out, &mut state);
                        if let Ok(mut g) = CACHED.lock() { *g = out; }
                        if let Ok(mut t) = CACHED_AT.lock() { *t = now_ms(); }
                        sleep_ms(10 * 1000);
                    }
                });
            // Give the first refresh a moment so --list usually shows a reading.
            for _ in 0..8 {
                sleep_ms(500);
                if CACHED_AT.lock().map(|t| *t != 0).unwrap_or(false) { break; }
            }
        }
    }
    if let Ok(g) = CACHED.lock() {
        for s in g.iter() { ctx.out.push(s.clone()); }
    }
}

// ---- tests (mirroring the Fast Pair parser checks in the C++ tests) ------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_id_message() {
        let mut info = FastPairInfo::default();
        // [group 0x03][code 0x01][len 0x0003][15 AE 46]
        let n = ParseFastPair(&[0x03, 0x01, 0x00, 0x03, 0x15, 0xAE, 0x46], &mut info);
        assert_eq!(n, 7);
        assert!(info.has_model_id);
        assert_eq!(info.model_id, 0x15AE46);
        assert!(KnownModel(info.model_id));
    }

    #[test]
    fn le_address_message() {
        let mut info = FastPairInfo::default();
        let n = ParseFastPair(&[0x03, 0x02, 0x00, 0x06, 0xC0, 0x01, 0x4B, 0x4A, 0xB0, 0x07], &mut info);
        assert_eq!(n, 10);
        assert!(info.has_le_address);
        assert_eq!(info.le_address, 0xC0014B4AB007);
    }

    #[test]
    fn both_messages_in_one_read() {
        let mut info = FastPairInfo::default();
        let data = [
            0x03, 0x01, 0x00, 0x03, 0x15, 0xAE, 0x46,
            0x03, 0x02, 0x00, 0x06, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06,
        ];
        let n = ParseFastPair(&data, &mut info);
        assert_eq!(n, data.len());
        assert!(info.has_model_id && info.has_le_address);
    }

    #[test]
    fn split_across_reads() {
        let mut info = FastPairInfo::default();
        let mut buf: Vec<u8> = Vec::new();
        assert_eq!(ParseFastPair(&[0x03, 0x01, 0x00, 0x03, 0x15], &mut info), 0); // partial
        assert!(!info.has_model_id);
        buf.extend_from_slice(&[0x03, 0x01, 0x00, 0x03, 0x15]);
        assert_eq!(ParseFastPair(&buf[5..], &mut info), 0);
        buf.extend_from_slice(&[0xAE, 0x46]);
        assert_eq!(ParseFastPair(&buf, &mut info), 7);
        assert_eq!(info.model_id, 0x15AE46);
    }

    #[test]
    fn unknown_groups_and_codes_ignored_but_consumed() {
        let mut info = FastPairInfo::default();
        // Group 0x02 (unknown to this parser): consumed, nothing recorded.
        let n = ParseFastPair(&[0x02, 0x05, 0x00, 0x02, 0xAA, 0xBB], &mut info);
        assert_eq!(n, 6);
        assert!(!info.has_model_id && !info.has_le_address);
        // Wrong length for a known code: consumed, nothing recorded.
        let n = ParseFastPair(&[0x03, 0x01, 0x00, 0x04, 0x15, 0xAE, 0x46, 0xFF], &mut info);
        assert_eq!(n, 8);
        assert!(!info.has_model_id);
    }

    #[test]
    fn zero_address_means_no_le_address() {
        let mut info = FastPairInfo::default();
        ParseFastPair(&[0x03, 0x02, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], &mut info);
        assert!(!info.has_le_address);
        // A later real address replaces it.
        ParseFastPair(&[0x03, 0x02, 0x00, 0x06, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66], &mut info);
        assert!(info.has_le_address);
        assert_eq!(info.le_address, 0x112233445566);
    }

    #[test]
    fn unknown_model_not_matched() {
        let mut info = FastPairInfo::default();
        ParseFastPair(&[0x03, 0x01, 0x00, 0x03, 0x12, 0x34, 0x56], &mut info);
        assert!(!KnownModel(info.model_id)); // only the EMBERTON II is matched today
    }
}