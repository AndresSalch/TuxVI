//! Linux-side app lifecycle notification imports.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::{hle_export, HleModule};

type Routine = extern "win64" fn(flag: u8, context: *mut c_void);
type Registration = (usize, Routine, usize);

struct CallbackInvocation {
    routine: Routine,
    flag: u8,
    context: usize,
}

static ROUTINES: Mutex<Vec<Registration>> = Mutex::new(Vec::new());
static CONSTRAINED: Mutex<Vec<Registration>> = Mutex::new(Vec::new());
static NEXT_REGISTRATION: AtomicUsize = AtomicUsize::new(1);

fn registrations(
    list: &'static Mutex<Vec<Registration>>,
) -> MutexGuard<'static, Vec<Registration>> {
    list.lock().unwrap_or_else(|error| error.into_inner())
}

extern "win64" fn invoke_callback(parameter: usize) -> u32 {
    // SAFETY: dispatch_callback transfers this Box to the new title thread.
    let invocation = unsafe { Box::from_raw(parameter as *mut CallbackInvocation) };
    (invocation.routine)(invocation.flag, invocation.context as *mut c_void);
    0
}

fn dispatch_initial_state(routine: Routine, context: usize) -> bool {
    let invocation = Box::into_raw(Box::new(CallbackInvocation {
        routine,
        flag: 0,
        context,
    }));
    let handle = super::win32_linux::CreateThread(
        std::ptr::null_mut(),
        0,
        invoke_callback as usize,
        invocation as usize,
        0,
        std::ptr::null_mut(),
    );
    if handle == 0 {
        // SAFETY: CreateThread failed, so it did not transfer ownership.
        unsafe { drop(Box::from_raw(invocation)) };
        return false;
    }
    super::win32_linux::CloseHandle(handle);
    true
}

fn register(
    list: &'static Mutex<Vec<Registration>>,
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
    notify_initial_state: bool,
) -> u32 {
    const ERROR_INVALID_PARAMETER: u32 = 87;
    let Some(routine) = routine else {
        return ERROR_INVALID_PARAMETER;
    };
    if registration.is_null() {
        return ERROR_INVALID_PARAMETER;
    }

    let id = NEXT_REGISTRATION.fetch_add(1, Ordering::Relaxed);
    registrations(list).push((id, routine, context as usize));
    // SAFETY: checked non-null; the title passes room for its registration.
    unsafe { registration.write(id) };
    // Deliver the host's initial active state on a title thread. Calling into
    // the title inline can re-enter its startup synchronization before it is
    // ready to process lifecycle work.
    if notify_initial_state && !dispatch_initial_state(routine, context as usize) {
        registrations(list).retain(|&(registered_id, ..)| registered_id != id);
        // SAFETY: checked non-null above.
        unsafe { registration.write(0) };
        return 8;
    }
    0
}

pub extern "win64" fn RegisterAppStateChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    register(&ROUTINES, routine, context, registration, true)
}

pub extern "win64" fn UnregisterAppStateChangeNotification(registration: usize) {
    registrations(&ROUTINES).retain(|&(id, ..)| id != registration);
}

pub extern "win64" fn RegisterAppConstrainedChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    register(&CONSTRAINED, routine, context, registration, false)
}

pub extern "win64" fn UnregisterAppConstrainedChangeNotification(registration: usize) {
    registrations(&CONSTRAINED).retain(|&(id, ..)| id != registration);
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "lifecycle",
        dlls: &["api-ms-win-core-psm-appnotify-*"],
        exports: vec![
            hle_export!(RegisterAppStateChangeNotification),
            hle_export!(UnregisterAppStateChangeNotification),
            hle_export!(RegisterAppConstrainedChangeNotification),
            hle_export!(UnregisterAppConstrainedChangeNotification),
        ],
    }
}
