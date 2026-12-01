#![cfg(not(windows))]

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use victory_hle::HleResolver;
use victory_hle::HostPolicy;
use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

use victory_hle::modules::lifecycle_linux::{
    RegisterAppConstrainedChangeNotification, RegisterAppStateChangeNotification,
    UnregisterAppConstrainedChangeNotification, UnregisterAppStateChangeNotification,
};

static CALLBACKS: AtomicUsize = AtomicUsize::new(0);
static CALLBACK_FLAGS: AtomicUsize = AtomicUsize::new(0);
static CONSTRAINED_CALLBACKS: AtomicUsize = AtomicUsize::new(0);

extern "win64" fn callback(flag: u8, _: *mut c_void) {
    CALLBACKS.fetch_add(1, Ordering::Relaxed);
    CALLBACK_FLAGS.fetch_or(1 << flag, Ordering::Relaxed);
}

extern "win64" fn constrained_callback(_: u8, _: *mut c_void) {
    CONSTRAINED_CALLBACKS.fetch_add(1, Ordering::Relaxed);
}

fn name(value: &str) -> ImportSymbol {
    ImportSymbol::Name {
        hint: 0,
        name: value.into(),
    }
}

#[test]
fn appnotify_imports_resolve_and_dispatch_initial_state() {
    let resolver = HleResolver::new(HostPolicy::none());
    for symbol in [
        "RegisterAppStateChangeNotification",
        "UnregisterAppStateChangeNotification",
        "RegisterAppConstrainedChangeNotification",
        "UnregisterAppConstrainedChangeNotification",
    ] {
        assert!(matches!(
            resolver.resolve("api-ms-win-core-psm-appnotify-l1-1-0.dll", &name(symbol)),
            Resolution::Found {
                provenance: Provenance::Hle,
                ..
            }
        ));
    }

    CALLBACKS.store(0, Ordering::Relaxed);
    CALLBACK_FLAGS.store(0, Ordering::Relaxed);
    CONSTRAINED_CALLBACKS.store(0, Ordering::Relaxed);
    let (mut state, mut constrained) = (0, 0);
    assert_eq!(
        RegisterAppStateChangeNotification(Some(callback), std::ptr::null_mut(), &mut state),
        0
    );
    assert_eq!(
        RegisterAppConstrainedChangeNotification(
            Some(constrained_callback),
            std::ptr::null_mut(),
            &mut constrained
        ),
        0
    );
    assert_ne!(state, 0);
    assert_ne!(constrained, 0);
    assert_ne!(state, constrained);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while CALLBACKS.load(Ordering::Acquire) != 1 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(CALLBACKS.load(Ordering::Acquire), 1);
    assert_eq!(CONSTRAINED_CALLBACKS.load(Ordering::Acquire), 0);
    assert_eq!(CALLBACK_FLAGS.load(Ordering::Acquire), 1);

    UnregisterAppStateChangeNotification(state);
    UnregisterAppConstrainedChangeNotification(constrained);
}

#[test]
fn appnotify_registration_rejects_invalid_arguments() {
    let mut registration = 0;
    assert_eq!(
        RegisterAppStateChangeNotification(None, std::ptr::null_mut(), &mut registration),
        87
    );
    assert_eq!(
        RegisterAppConstrainedChangeNotification(
            Some(callback),
            std::ptr::null_mut(),
            std::ptr::null_mut()
        ),
        87
    );
}
