#![cfg(target_os = "linux")]

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use victory_hle::modules::{ucrt_linux, win32_linux};

#[test]
fn wait_all_preserves_auto_reset_events_until_every_handle_is_ready() {
    let first = win32_linux::CreateEventW(ptr::null_mut(), 0, 1, ptr::null());
    let second = win32_linux::CreateEventW(ptr::null_mut(), 0, 0, ptr::null());
    let handles = [first, second];

    assert_eq!(
        win32_linux::WaitForMultipleObjects(2, handles.as_ptr(), 1, 0),
        0x102
    );
    assert_eq!(win32_linux::WaitForSingleObject(first, 0), 0);

    assert_eq!(win32_linux::SetEvent(first), 1);
    assert_eq!(win32_linux::SetEvent(second), 1);
    assert_eq!(
        win32_linux::WaitForMultipleObjects(2, handles.as_ptr(), 1, 0),
        0
    );
    assert_eq!(win32_linux::WaitForSingleObject(first, 0), 0x102);
    assert_eq!(win32_linux::WaitForSingleObject(second, 0), 0x102);

    win32_linux::CloseHandle(first);
    win32_linux::CloseHandle(second);
}

#[test]
fn invalid_multiple_waits_fail_instead_of_reporting_success() {
    assert_eq!(
        win32_linux::WaitForMultipleObjects(0, ptr::null(), 0, 0),
        u32::MAX
    );

    let handle = win32_linux::CreateEventW(ptr::null_mut(), 1, 0, ptr::null());
    let duplicate_handles = [handle, handle];
    assert_eq!(
        win32_linux::WaitForMultipleObjects(2, duplicate_handles.as_ptr(), 0, 0),
        u32::MAX
    );
    win32_linux::CloseHandle(handle);
}

#[test]
fn waits_block_until_an_event_is_signaled() {
    let event = win32_linux::CreateEventW(ptr::null_mut(), 0, 0, ptr::null());
    let signal_event = event;
    let signaler = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        win32_linux::SetEvent(signal_event);
    });

    assert_eq!(win32_linux::WaitForSingleObject(event, 1_000), 0);
    signaler.join().unwrap();
    win32_linux::CloseHandle(event);
}

#[test]
fn create_thread_suspended_honors_nested_suspend_counts() {
    unsafe extern "win64" fn increment(param: usize) -> u32 {
        unsafe { &*(param as *const AtomicUsize) }.fetch_add(1, Ordering::SeqCst);
        0
    }

    let runs = AtomicUsize::new(0);
    let handle = win32_linux::CreateThread(
        ptr::null_mut(),
        0,
        increment as *const () as usize,
        &runs as *const AtomicUsize as usize,
        0x4,
        ptr::null_mut(),
    );
    assert_ne!(handle, 0);
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(win32_linux::WaitForSingleObject(handle, 0), 0x102);

    assert_eq!(win32_linux::SuspendThread(handle), 1);
    assert_eq!(win32_linux::ResumeThread(handle), 2);
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(win32_linux::ResumeThread(handle), 1);
    assert_eq!(win32_linux::WaitForSingleObject(handle, u32::MAX), 0);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    win32_linux::CloseHandle(handle);
}

#[test]
fn below_normal_thread_priority_maps_to_host_nice() {
    thread::spawn(|| {
        assert_eq!(
            victory_hle::modules::kernel::SetThreadPriority((-2isize) as *mut c_void, -1),
            1
        );
        let tid = unsafe { libc::syscall(libc::SYS_gettid) as u32 };
        assert_eq!(unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) }, 15);
    })
    .join()
    .unwrap();
}

#[test]
fn ordinary_thread_priority_is_lowered_relative_to_time_critical() {
    thread::spawn(|| {
        assert_eq!(
            victory_hle::modules::kernel::SetThreadPriority((-2isize) as *mut c_void, 1),
            1
        );
        let tid = unsafe { libc::syscall(libc::SYS_gettid) as u32 };
        assert_eq!(unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) }, 12);
    })
    .join()
    .unwrap();
}

#[test]
fn semaphore_limits_are_enforced() {
    let semaphore = win32_linux::CreateSemaphoreW(ptr::null_mut(), 1, 1, ptr::null());
    let mut previous = -1;

    assert_eq!(
        win32_linux::ReleaseSemaphore(semaphore, 1, &mut previous),
        0
    );
    assert_eq!(win32_linux::WaitForSingleObject(semaphore, 0), 0);
    assert_eq!(win32_linux::WaitForSingleObject(semaphore, 0), 0x102);

    win32_linux::CloseHandle(semaphore);
}

#[test]
fn mutex_waits_for_its_owner_to_release() {
    let mutex = win32_linux::CreateMutexW(ptr::null_mut(), 1, ptr::null());
    let child_mutex = mutex;
    let waiter = thread::spawn(move || {
        let result = win32_linux::WaitForSingleObject(child_mutex, 1_000);
        if result == 0 {
            win32_linux::ReleaseMutex(child_mutex);
        }
        result
    });

    thread::sleep(Duration::from_millis(20));
    assert_eq!(win32_linux::ReleaseMutex(mutex), 1);
    assert_eq!(waiter.join().unwrap(), 0);
    win32_linux::CloseHandle(mutex);
}

#[test]
fn try_lock_exports_report_contention() {
    let mut srw = Box::new(0usize);
    ucrt_linux::AcquireSRWLockExclusive(&mut *srw);
    let srw_address = (&mut *srw) as *mut usize as usize;
    assert_eq!(
        thread::spawn(move || {
            win32_linux::TryAcquireSRWLockExclusive(srw_address as *mut usize)
        })
        .join()
        .unwrap(),
        0
    );
    ucrt_linux::ReleaseSRWLockExclusive(&mut *srw);

    let mut critical_section = Box::new(0usize);
    ucrt_linux::EnterCriticalSection(&mut *critical_section);
    let cs_address = (&mut *critical_section) as *mut usize as usize;
    assert_eq!(
        thread::spawn(move || { win32_linux::TryEnterCriticalSection(cs_address as *mut c_void) })
            .join()
            .unwrap(),
        0
    );
    ucrt_linux::LeaveCriticalSection(&mut *critical_section);
}
