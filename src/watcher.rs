//! Tells the poll thread when a device comes or goes and when the PC wakes.
//! Both are callbacks from Windows, so there is no window and no message loop.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::mpsc::Sender;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL,
    CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
    CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES, CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
    CM_Register_Notification, CR_SUCCESS, HCMNOTIFICATION,
};
use windows_sys::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC};

use crate::poller::Wake;

static WAKE: OnceLock<Sender<Wake>> = OnceLock::new();

/// Registers for the life of the process. Without the events the devices are
/// still checked on time, so a failure is only logged.
pub fn start(wake: Sender<Wake>) {
    if WAKE.set(wake).is_err() {
        return;
    }
    let filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES,
        FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
        ..Default::default()
    };
    let mut handle: HCMNOTIFICATION = Default::default();
    // SAFETY: the filter and the out-pointer are valid for the call; the callback is a
    // function of this program and uses no context.
    let result = unsafe {
        CM_Register_Notification(&filter, std::ptr::null(), Some(on_device), &mut handle)
    };
    if result != CR_SUCCESS {
        tracing::warn!(
            code = result,
            "no device events; devices are only checked on time"
        );
    }

    // Leaked: Windows does not say that it copies the parameters.
    let parameters = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
        Callback: Some(on_power),
        Context: std::ptr::null_mut(),
    }));
    let mut handle = std::ptr::null_mut();
    // SAFETY: with DEVICE_NOTIFY_CALLBACK the recipient is a pointer to these parameters,
    // which live as long as the process.
    let result = unsafe {
        PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            std::ptr::from_mut(parameters).cast(),
            &mut handle,
        )
    };
    if result != 0 {
        tracing::warn!(
            code = result,
            "no wake-up events; devices are only checked on time"
        );
    }
}

fn send(wake: Wake) {
    if let Some(sender) = WAKE.get() {
        let _ = sender.send(wake);
    }
}

unsafe extern "system" fn on_device(
    _: HCMNOTIFICATION,
    _: *const c_void,
    action: CM_NOTIFY_ACTION,
    _: *const CM_NOTIFY_EVENT_DATA,
    _: u32,
) -> u32 {
    if action == CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL
        || action == CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL
    {
        send(Wake::DevicesChanged);
    }
    0
}

unsafe extern "system" fn on_power(_: *const c_void, event: u32, _: *const c_void) -> u32 {
    if event == PBT_APMRESUMEAUTOMATIC {
        send(Wake::Resumed);
    }
    0
}
