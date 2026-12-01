#![allow(non_snake_case, non_camel_case_types, clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::{HleExport, HleModule};

static G_ROOT: OnceLock<PathBuf> = OnceLock::new();
static T_ROOT: OnceLock<PathBuf> = OnceLock::new();

pub fn mount_linux(letter: char, path: &Path) {
    match letter.to_ascii_uppercase() {
        'G' => {
            let _ = G_ROOT.set(path.to_path_buf());
        }
        'T' => {
            let _ = T_ROOT.set(path.to_path_buf());
        }
        _ => {}
    }
}

struct ThreadRunningGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for ThreadRunningGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

struct ThreadSpawnRequest {
    stack_size: usize,
    task: Box<dyn FnOnce() + Send + 'static>,
    result: std::sync::mpsc::SyncSender<std::io::Result<()>>,
}

fn thread_spawner() -> Result<&'static std::sync::mpsc::Sender<ThreadSpawnRequest>, &'static str> {
    static SPAWNER: OnceLock<Result<std::sync::mpsc::Sender<ThreadSpawnRequest>, String>> =
        OnceLock::new();

    SPAWNER
        .get_or_init(|| {
            let (sender, receiver) = std::sync::mpsc::channel::<ThreadSpawnRequest>();
            let worker = std::thread::Builder::new()
                .name("win32-thread-spawner".to_owned())
                .spawn(move || {
                    while let Ok(request) = receiver.recv() {
                        let result = std::thread::Builder::new()
                            .stack_size(request.stack_size)
                            .spawn(request.task)
                            .map(|thread| drop(thread));
                        let _ = request.result.send(result);
                    }
                })
                .map_err(|error| error.to_string())?;
            drop(worker);
            Ok(sender)
        })
        .as_ref()
        .map_err(String::as_str)
}

fn spawn_win32_thread(
    stack_size: usize,
    task: impl FnOnce() + Send + 'static,
) -> std::io::Result<()> {
    let sender =
        thread_spawner().map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))?;
    let (result_sender, result_receiver) = std::sync::mpsc::sync_channel(0);
    sender
        .send(ThreadSpawnRequest {
            stack_size,
            task: Box::new(task),
            result: result_sender,
        })
        .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
    result_receiver
        .recv()
        .map_err(|_| std::io::ErrorKind::BrokenPipe)?
}

pub(crate) fn resolve_xbox_path(raw: &str) -> PathBuf {
    let s = raw.trim_start_matches(r"\\?\").replace('\\', "/");
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("g:/") {
        let orig_rest = &s[3..];
        let base = G_ROOT.get().cloned().unwrap_or_else(|| PathBuf::from("."));
        return find_ci_path(&base, orig_rest);
    }
    if let Some(rest) = lower.strip_prefix("t:/") {
        let orig_rest = &s[3..];
        let base = T_ROOT
            .get()
            .cloned()
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        return base.join(orig_rest);
    }
    for prefix in ["d:/", "x:/", "s:/", "z:/", "app:/", "game:/"] {
        if lower.starts_with(prefix) {
            let orig_rest = &s[prefix.len()..];
            let base = G_ROOT.get().cloned().unwrap_or_else(|| PathBuf::from("."));
            return find_ci_path(&base, orig_rest);
        }
    }
    let p_path = Path::new(&s);
    if !p_path.is_absolute() {
        let base = G_ROOT.get().cloned().unwrap_or_else(|| PathBuf::from("."));
        let cand = find_ci_path(&base, &s);
        if cand.exists() {
            return cand;
        }
    }
    PathBuf::from(s)
}

fn find_ci_path(base: &Path, rel: &str) -> PathBuf {
    let mut cur = base.to_path_buf();
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        let exact = cur.join(part);
        if exact.exists() {
            cur = exact;
        } else if let Some(found) = std::fs::read_dir(&cur).ok().and_then(|rd| {
            rd.flatten()
                .find(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(part))
        }) {
            cur = found.path();
        } else {
            cur = exact;
        }
    }
    cur
}

fn wide_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let len = (0..).take_while(|&i| unsafe { *ptr.add(i) } != 0).count();
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) })
}

static HANDLES: OnceLock<Mutex<HashMap<isize, File>>> = OnceLock::new();
static NEXT_HANDLE: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0x10000);

fn handles() -> &'static Mutex<HashMap<isize, File>> {
    HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub extern "win64" fn CreateFileW(
    name: *const u16,
    access: u32,
    _share: u32,
    _sec: *mut c_void,
    disp: u32,
    _flags: u32,
    _tmpl: isize,
) -> isize {
    let path = resolve_xbox_path(&wide_to_string(name));
    let write = (access & 0x4000_0000) != 0;
    let mut opts = OpenOptions::new();
    opts.read(true);
    if write || disp == 2 || disp == 4 {
        opts.write(true).create(true);
        if disp == 2 {
            opts.truncate(true);
        }
    }
    match opts.open(&path) {
        Ok(file) => {
            let h = NEXT_HANDLE.fetch_add(4, std::sync::atomic::Ordering::Relaxed);
            handles().lock().unwrap().insert(h, file);
            h
        }
        Err(_) => {
            tracing::info!(raw = %wide_to_string(name), resolved = %path.display(), "CreateFileW missing");
            super::ucrt_linux::SetLastError(2);
            -1
        }
    }
}

pub extern "win64" fn CreateFileA(
    name: *const c_char,
    access: u32,
    share: u32,
    sec: *mut c_void,
    disp: u32,
    flags: u32,
    tmpl: isize,
) -> isize {
    if name.is_null() {
        return -1;
    }
    let s = unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy();
    let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    CreateFileW(wide.as_ptr(), access, share, sec, disp, flags, tmpl)
}

#[repr(C)]
pub struct Overlapped {
    pub internal: usize,
    pub internal_high: usize,
    pub offset: u32,
    pub offset_high: u32,
    pub event: isize,
}

pub extern "win64" fn ReadFile(
    h: isize,
    buf: *mut u8,
    len: u32,
    read_out: *mut u32,
    ov: *mut Overlapped,
) -> i32 {
    use std::os::unix::fs::FileExt;
    let file = {
        let map = handles().lock().unwrap();
        let Some(f) = map.get(&h) else { return 0 };
        let Ok(cloned) = f.try_clone() else { return 0 };
        cloned
    };
    let slice = unsafe { std::slice::from_raw_parts_mut(buf, len as usize) };
    let res = if let Some(ov_ref) = unsafe { ov.as_ref() } {
        let off = (u64::from(ov_ref.offset_high) << 32) | u64::from(ov_ref.offset);
        file.read_at(slice, off)
    } else {
        (&file).read(slice)
    };
    match res {
        Ok(n) => {
            if !read_out.is_null() {
                unsafe { *read_out = n as u32 };
            }
            if let Some(ov_mut) = unsafe { ov.as_mut() } {
                ov_mut.internal = 0;
                ov_mut.internal_high = n;
                if ov_mut.event != 0 {
                    SetEvent(ov_mut.event);
                }
            }
            1
        }
        Err(_) => 0,
    }
}

pub extern "win64" fn WriteFile(
    h: isize,
    buf: *const u8,
    len: u32,
    written_out: *mut u32,
    ov: *mut Overlapped,
) -> i32 {
    use std::os::unix::fs::FileExt;
    let file = {
        let map = handles().lock().unwrap();
        let Some(f) = map.get(&h) else { return 0 };
        let Ok(cloned) = f.try_clone() else { return 0 };
        cloned
    };
    let slice = unsafe { std::slice::from_raw_parts(buf, len as usize) };
    let res = if let Some(ov_ref) = unsafe { ov.as_ref() } {
        let off = (u64::from(ov_ref.offset_high) << 32) | u64::from(ov_ref.offset);
        file.write_at(slice, off)
    } else {
        (&file).write(slice)
    };
    match res {
        Ok(n) => {
            if !written_out.is_null() {
                unsafe { *written_out = n as u32 };
            }
            if let Some(ov_mut) = unsafe { ov.as_mut() } {
                ov_mut.internal = 0;
                ov_mut.internal_high = n;
                if ov_mut.event != 0 {
                    SetEvent(ov_mut.event);
                }
            }
            1
        }
        Err(_) => 0,
    }
}

pub extern "win64" fn GetOverlappedResult(
    _h: isize,
    ov: *const Overlapped,
    bytes: *mut u32,
    _wait: i32,
) -> i32 {
    if let Some(ov_ref) = unsafe { ov.as_ref() } {
        if !bytes.is_null() {
            unsafe { *bytes = ov_ref.internal_high as u32 };
        }
        return 1;
    }
    0
}

pub extern "win64" fn SetFilePointerEx(h: isize, dist: i64, new_pos: *mut i64, method: u32) -> i32 {
    let mut map = handles().lock().unwrap();
    let Some(file) = map.get_mut(&h) else {
        return 0;
    };
    let seek = match method {
        0 => SeekFrom::Start(dist as u64),
        1 => SeekFrom::Current(dist),
        2 => SeekFrom::End(dist),
        _ => return 0,
    };
    match file.seek(seek) {
        Ok(pos) => {
            if !new_pos.is_null() {
                unsafe { *new_pos = pos as i64 };
            }
            1
        }
        Err(_) => 0,
    }
}

pub extern "win64" fn GetFileSizeEx(h: isize, size_out: *mut i64) -> i32 {
    let map = handles().lock().unwrap();
    let Some(file) = map.get(&h) else { return 0 };
    match file.metadata() {
        Ok(m) => {
            if !size_out.is_null() {
                unsafe { *size_out = m.len() as i64 };
            }
            1
        }
        Err(_) => 0,
    }
}

pub extern "win64" fn CloseHandle(h: isize) -> i32 {
    handles().lock().unwrap().remove(&h);
    let _monitor = wait_monitor().0.lock().unwrap_or_else(|e| e.into_inner());
    event_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&h);
    semaphore_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&h);
    mutex_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&h);
    thread_done_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&h);
    thread_suspend_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&h);
    wait_monitor().1.notify_all();
    1
}

pub extern "win64" fn GetFileAttributesW(name: *const u16) -> u32 {
    let path = resolve_xbox_path(&wide_to_string(name));
    match std::fs::metadata(&path) {
        Ok(m) if m.is_dir() => 0x10,
        Ok(_) => 0x80,
        Err(_) => u32::MAX,
    }
}

pub extern "win64" fn CreateDirectoryW(name: *const u16, _sec: *mut c_void) -> i32 {
    let path = resolve_xbox_path(&wide_to_string(name));
    i32::from(std::fs::create_dir_all(path).is_ok())
}

// --- Sync, Events, Threads & Math ---
#[repr(C)]
pub struct WinRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
#[repr(C)]
pub struct MonitorInfo {
    pub cb_size: u32,
    pub rc_monitor: WinRect,
    pub rc_work: WinRect,
    pub flags: u32,
}
pub extern "win64" fn GetDesktopWindow() -> isize {
    0x10001
}
pub extern "win64" fn MonitorFromWindow(_hwnd: isize, _flags: u32) -> isize {
    0x20001
}
pub extern "win64" fn GetMonitorInfoW(_hmon: isize, mi: *mut MonitorInfo) -> i32 {
    if !mi.is_null() {
        unsafe {
            (*mi).rc_monitor = WinRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            };
            (*mi).rc_work = WinRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            };
            (*mi).flags = 1;
        }
    }
    1
}
pub extern "win64" fn GetMonitorInfoA(hmon: isize, mi: *mut MonitorInfo) -> i32 {
    GetMonitorInfoW(hmon, mi)
}
#[inline(never)]
#[inline(never)]
pub extern "win64" fn RaiseException(_code: u32, _flags: u32, _n_args: u32, _args: *const usize) {}
pub extern "win64" fn Sleep(ms: u32) {
    std::thread::sleep(std::time::Duration::from_millis(ms as u64));
}
static CV_MAP: std::sync::OnceLock<
    std::sync::Mutex<
        std::collections::HashMap<
            usize,
            std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>,
        >,
    >,
> = std::sync::OnceLock::new();
fn get_cv(addr: usize) -> std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)> {
    let map = CV_MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    g.entry(addr)
        .or_insert_with(|| {
            std::sync::Arc::new((std::sync::Mutex::new(0), std::sync::Condvar::new()))
        })
        .clone()
}
pub extern "win64" fn InitializeConditionVariable(cv: *mut usize) {
    if !cv.is_null() {
        unsafe { *cv = 0 };
    }
}
pub extern "win64" fn WakeAllConditionVariable(cv: *mut usize) {
    if cv.is_null() {
        return;
    }
    let obj = get_cv(cv as usize);
    let mut g = obj.0.lock().unwrap_or_else(|e| e.into_inner());
    *g = g.wrapping_add(1);
    obj.1.notify_all();
}
pub extern "win64" fn WakeConditionVariable(cv: *mut usize) {
    if cv.is_null() {
        return;
    }
    let obj = get_cv(cv as usize);
    let mut g = obj.0.lock().unwrap_or_else(|e| e.into_inner());
    *g = g.wrapping_add(1);
    obj.1.notify_one();
}
pub extern "win64" fn SleepConditionVariableCS(cv: *mut usize, cs: *mut usize, ms: u32) -> i32 {
    if cv.is_null() || cs.is_null() {
        return 0;
    }
    let obj = get_cv(cv as usize);
    let mut g = obj.0.lock().unwrap_or_else(|e| e.into_inner());
    let epoch = *g;
    super::ucrt_linux::LeaveCriticalSection(cs);
    let ok = if ms == u32::MAX {
        while *g == epoch {
            let (ng, _) = obj
                .1
                .wait_timeout(g, std::time::Duration::from_millis(250))
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
        true
    } else {
        let dur = std::time::Duration::from_millis(ms as u64);
        let (ng, res) = obj
            .1
            .wait_timeout_while(g, dur, |v| *v == epoch)
            .unwrap_or_else(|e| e.into_inner());
        g = ng;
        !res.timed_out()
    };
    drop(g);
    super::ucrt_linux::EnterCriticalSection(cs);
    i32::from(ok)
}
pub extern "win64" fn SleepConditionVariableSRW(
    cv: *mut usize,
    lock: *mut usize,
    ms: u32,
    flags: u32,
) -> i32 {
    if cv.is_null() || lock.is_null() {
        return 0;
    }
    let obj = get_cv(cv as usize);
    let mut g = obj.0.lock().unwrap_or_else(|e| e.into_inner());
    let epoch = *g;
    if (flags & 1) != 0 {
        super::ucrt_linux::ReleaseSRWLockShared(lock);
    } else {
        super::ucrt_linux::ReleaseSRWLockExclusive(lock);
    }
    let ok = if ms == u32::MAX {
        while *g == epoch {
            let (ng, _) = obj
                .1
                .wait_timeout(g, std::time::Duration::from_millis(250))
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
        true
    } else {
        let dur = std::time::Duration::from_millis(ms as u64);
        let (ng, res) = obj
            .1
            .wait_timeout_while(g, dur, |v| *v == epoch)
            .unwrap_or_else(|e| e.into_inner());
        g = ng;
        !res.timed_out()
    };
    drop(g);
    if (flags & 1) != 0 {
        super::ucrt_linux::AcquireSRWLockShared(lock);
    } else {
        super::ucrt_linux::AcquireSRWLockExclusive(lock);
    }
    i32::from(ok)
}
struct WinEvent {
    manual: bool,
    state: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
}
static EVENT_MAP: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<isize, std::sync::Arc<WinEvent>>>,
> = std::sync::OnceLock::new();
fn event_map()
-> &'static std::sync::Mutex<std::collections::HashMap<isize, std::sync::Arc<WinEvent>>> {
    EVENT_MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}
fn wait_monitor() -> &'static (Mutex<()>, std::sync::Condvar) {
    static MONITOR: OnceLock<(Mutex<()>, std::sync::Condvar)> = OnceLock::new();
    MONITOR.get_or_init(|| (Mutex::new(()), std::sync::Condvar::new()))
}
fn win_thread_id() -> u64 {
    unsafe { libc::syscall(libc::SYS_gettid) as u64 }
}
static THREAD_DONE: OnceLock<Mutex<HashMap<isize, std::sync::Arc<WinEvent>>>> = OnceLock::new();
fn thread_done_map() -> &'static Mutex<HashMap<isize, std::sync::Arc<WinEvent>>> {
    THREAD_DONE.get_or_init(|| Mutex::new(HashMap::new()))
}
struct ThreadDoneGuard(std::sync::Arc<WinEvent>);
impl Drop for ThreadDoneGuard {
    fn drop(&mut self) {
        let _monitor = wait_monitor().0.lock().unwrap_or_else(|e| e.into_inner());
        *self.0.state.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.0.cv.notify_all();
        wait_monitor().1.notify_all();
    }
}
static UNKNOWN_WAIT_HANDLES: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();
fn unknown_wait_handle(h: isize, ms: u32) -> u32 {
    let handles = UNKNOWN_WAIT_HANDLES.get_or_init(|| Mutex::new(HashSet::new()));
    if handles.lock().unwrap_or_else(|e| e.into_inner()).insert(h) {
        tracing::warn!(
            handle = format_args!("{h:#x}"),
            timeout_ms = ms,
            "wait on unknown handle"
        );
    }
    super::ucrt_linux::SetLastError(6);
    u32::MAX
}
struct WinMutex {
    owner: Mutex<(u64, u32)>,
}
static MUTEX_MAP: OnceLock<Mutex<HashMap<isize, std::sync::Arc<WinMutex>>>> = OnceLock::new();
fn mutex_map() -> &'static Mutex<HashMap<isize, std::sync::Arc<WinMutex>>> {
    MUTEX_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}
fn get_wait_event(h: isize) -> Option<std::sync::Arc<WinEvent>> {
    thread_done_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&h)
        .cloned()
        .or_else(|| {
            event_map()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&h)
                .cloned()
        })
}
fn try_acquire_waitable(h: isize, consume: bool) -> Option<bool> {
    if let Some(sem) = get_semaphore(h) {
        let mut count = sem.count.lock().unwrap_or_else(|e| e.into_inner());
        let ready = *count > 0;
        if ready && consume {
            *count -= 1;
        }
        return Some(ready);
    }
    if let Some(ev) = get_wait_event(h) {
        let mut signaled = ev.state.lock().unwrap_or_else(|e| e.into_inner());
        let ready = *signaled;
        if ready && consume && !ev.manual {
            *signaled = false;
        }
        return Some(ready);
    }
    if let Some(mutex) = mutex_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&h)
        .cloned()
    {
        let mut owner = mutex.owner.lock().unwrap_or_else(|e| e.into_inner());
        let tid = win_thread_id();
        let ready = owner.0 == 0 || owner.0 == tid;
        if ready && consume {
            owner.0 = tid;
            owner.1 += 1;
        }
        return Some(ready);
    }
    None
}
pub extern "win64" fn CreateEventW(
    _sec: *mut c_void,
    manual: i32,
    init: i32,
    _name: *const u16,
) -> isize {
    let h = NEXT_HANDLE.fetch_add(4, std::sync::atomic::Ordering::Relaxed);
    let ev = std::sync::Arc::new(WinEvent {
        manual: manual != 0,
        state: std::sync::Mutex::new(init != 0),
        cv: std::sync::Condvar::new(),
    });
    event_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(h, ev);
    h
}
pub extern "win64" fn CreateEventA(
    sec: *mut c_void,
    manual: i32,
    init: i32,
    _name: *const i8,
) -> isize {
    CreateEventW(sec, manual, init, std::ptr::null())
}
fn addr_wait_sync() -> &'static (std::sync::Mutex<()>, std::sync::Condvar) {
    static SYNC: OnceLock<(std::sync::Mutex<()>, std::sync::Condvar)> = OnceLock::new();
    SYNC.get_or_init(|| (std::sync::Mutex::new(()), std::sync::Condvar::new()))
}
unsafe fn read_addr_val(addr: *const u8, size: usize) -> u64 {
    use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
    unsafe {
        match size {
            1 => (*(addr as *const AtomicU8)).load(Ordering::Acquire) as u64,
            2 => (*(addr as *const AtomicU16)).load(Ordering::Acquire) as u64,
            4 => (*(addr as *const AtomicU32)).load(Ordering::Acquire) as u64,
            8 => (*(addr as *const AtomicU64)).load(Ordering::Acquire),
            _ => 0,
        }
    }
}
#[inline(never)]
pub extern "win64" fn WaitOnAddress(
    addr: *const u8,
    cmp: *const u8,
    size: usize,
    timeout_ms: u32,
) -> i32 {
    if addr.is_null() || cmp.is_null() || !matches!(size, 1 | 2 | 4 | 8) {
        unsafe {
            *libc::__errno_location() = libc::EINVAL;
        }
        return 0;
    }
    let target = unsafe { read_addr_val(cmp, size) };
    if unsafe { read_addr_val(addr, size) } != target {
        return 1;
    }
    let (lock, cv) = addr_wait_sync();
    let deadline = (timeout_ms != u32::MAX)
        .then(|| std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms as u64));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if unsafe { read_addr_val(addr, size) } != target {
            return 1;
        }
        let step = match deadline {
            Some(dl) => {
                let now = std::time::Instant::now();
                if now >= dl {
                    unsafe {
                        *libc::__errno_location() = libc::ETIMEDOUT;
                    }
                    return 0;
                }
                (dl - now).min(std::time::Duration::from_millis(1))
            }
            None => std::time::Duration::from_millis(1),
        };
        let (g, _) = cv
            .wait_timeout(guard, step)
            .unwrap_or_else(|e| e.into_inner());
        guard = g;
    }
}
pub extern "win64" fn WakeByAddressSingle(_addr: *const u8) {
    addr_wait_sync().1.notify_all();
}
pub extern "win64" fn WakeByAddressAll(_addr: *const u8) {
    addr_wait_sync().1.notify_all();
}
pub extern "win64" fn CreateEventExW(
    sec: *mut c_void,
    name: *const u16,
    flags: u32,
    _access: u32,
) -> isize {
    CreateEventW(
        sec,
        i32::from((flags & 1) != 0),
        i32::from((flags & 2) != 0),
        name,
    )
}
pub extern "win64" fn CreateEventExA(
    sec: *mut c_void,
    name: *const i8,
    flags: u32,
    _access: u32,
) -> isize {
    CreateEventA(
        sec,
        i32::from((flags & 1) != 0),
        i32::from((flags & 2) != 0),
        name,
    )
}
pub extern "win64" fn SetEvent(h: isize) -> i32 {
    let _monitor = wait_monitor().0.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ev) = event_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&h)
        .cloned()
    {
        let mut g = ev.state.lock().unwrap_or_else(|e| e.into_inner());
        *g = true;
        if ev.manual {
            ev.cv.notify_all();
        } else {
            ev.cv.notify_one();
        }
        wait_monitor().1.notify_all();
        1
    } else {
        super::ucrt_linux::SetLastError(6);
        0
    }
}
pub extern "win64" fn ResetEvent(h: isize) -> i32 {
    let _monitor = wait_monitor().0.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ev) = event_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&h)
        .cloned()
    {
        *ev.state.lock().unwrap_or_else(|e| e.into_inner()) = false;
        1
    } else {
        super::ucrt_linux::SetLastError(6);
        0
    }
}
struct WinSema {
    count: Mutex<isize>,
    max: isize,
    cv: std::sync::Condvar,
}
static SEMA_MAP: std::sync::OnceLock<Mutex<HashMap<isize, std::sync::Arc<WinSema>>>> =
    std::sync::OnceLock::new();
fn semaphore_map() -> &'static Mutex<HashMap<isize, std::sync::Arc<WinSema>>> {
    SEMA_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}
fn get_semaphore(h: isize) -> Option<std::sync::Arc<WinSema>> {
    semaphore_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&h)
        .cloned()
}
pub extern "win64" fn CreateSemaphoreW(
    _sec: *mut c_void,
    init: i32,
    max: i32,
    _name: *const u16,
) -> isize {
    if init < 0 || max <= 0 || init > max {
        super::ucrt_linux::SetLastError(87);
        return 0;
    }
    let h = NEXT_HANDLE.fetch_add(4, std::sync::atomic::Ordering::Relaxed);
    let sem = std::sync::Arc::new(WinSema {
        count: Mutex::new(init as isize),
        max: max as isize,
        cv: std::sync::Condvar::new(),
    });
    semaphore_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(h, sem);
    h
}
pub extern "win64" fn CreateSemaphoreA(
    sec: *mut c_void,
    init: i32,
    max: i32,
    _name: *const i8,
) -> isize {
    CreateSemaphoreW(sec, init, max, std::ptr::null())
}
pub extern "win64" fn CreateSemaphoreExW(
    sec: *mut c_void,
    init: i32,
    max: i32,
    name: *const u16,
    _flags: u32,
    _access: u32,
) -> isize {
    CreateSemaphoreW(sec, init, max, name)
}
pub extern "win64" fn CreateMutexW(
    _sec: *mut c_void,
    initial_owner: i32,
    _name: *const u16,
) -> isize {
    let h = NEXT_HANDLE.fetch_add(4, std::sync::atomic::Ordering::Relaxed);
    let owner = if initial_owner != 0 {
        (win_thread_id(), 1)
    } else {
        (0, 0)
    };
    mutex_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            h,
            std::sync::Arc::new(WinMutex {
                owner: Mutex::new(owner),
            }),
        );
    h
}
pub extern "win64" fn CreateMutexA(
    sec: *mut c_void,
    initial_owner: i32,
    _name: *const i8,
) -> isize {
    CreateMutexW(sec, initial_owner, std::ptr::null())
}
pub extern "win64" fn CreateMutexExW(
    sec: *mut c_void,
    name: *const u16,
    flags: u32,
    _access: u32,
) -> isize {
    CreateMutexW(sec, i32::from((flags & 1) != 0), name)
}
pub extern "win64" fn ReleaseMutex(h: isize) -> i32 {
    let mutex = mutex_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&h)
        .cloned();
    let Some(mutex) = mutex else {
        super::ucrt_linux::SetLastError(6);
        return 0;
    };
    let _monitor = wait_monitor().0.lock().unwrap_or_else(|e| e.into_inner());
    let mut owner = mutex.owner.lock().unwrap_or_else(|e| e.into_inner());
    if owner.0 != win_thread_id() || owner.1 == 0 {
        super::ucrt_linux::SetLastError(288);
        return 0;
    }
    owner.1 -= 1;
    if owner.1 == 0 {
        owner.0 = 0;
        wait_monitor().1.notify_all();
    }
    1
}
pub extern "win64" fn OpenMutexW(_access: u32, _inherit: i32, _name: *const u16) -> isize {
    super::ucrt_linux::SetLastError(2);
    0
}
pub extern "win64" fn OpenSemaphoreW(_access: u32, _inherit: i32, _name: *const u16) -> isize {
    super::ucrt_linux::SetLastError(2);
    0
}
pub extern "win64" fn OpenEventW(_access: u32, _inherit: i32, _name: *const u16) -> isize {
    super::ucrt_linux::SetLastError(2);
    0
}
pub extern "win64" fn OpenEventA(_access: u32, _inherit: i32, _name: *const i8) -> isize {
    super::ucrt_linux::SetLastError(2);
    0
}
pub extern "win64" fn ReleaseSemaphore(h: isize, rel: i32, prev: *mut i32) -> i32 {
    let _monitor = wait_monitor().0.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(sem) = get_semaphore(h) {
        let mut g = sem.count.lock().unwrap_or_else(|e| e.into_inner());
        if rel <= 0 || *g + rel as isize > sem.max {
            super::ucrt_linux::SetLastError(298);
            return 0;
        }
        if !prev.is_null() {
            unsafe { *prev = *g as i32 };
        }
        *g += rel as isize;
        sem.cv.notify_all();
        wait_monitor().1.notify_all();
        1
    } else {
        super::ucrt_linux::SetLastError(6);
        0
    }
}
pub extern "win64" fn WaitForSingleObject(h: isize, ms: u32) -> u32 {
    let (monitor_lock, monitor_cv) = wait_monitor();
    let deadline = (ms != u32::MAX)
        .then(|| std::time::Instant::now() + std::time::Duration::from_millis(ms as u64));
    let mut monitor = monitor_lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        match try_acquire_waitable(h, true) {
            Some(true) => return 0,
            None => return unknown_wait_handle(h, ms),
            Some(false) => {}
        }
        let Some(deadline) = deadline else {
            monitor = monitor_cv.wait(monitor).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        let now = std::time::Instant::now();
        if now >= deadline {
            return 0x102;
        }
        let (next_monitor, timeout) = monitor_cv
            .wait_timeout(monitor, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        monitor = next_monitor;
        if timeout.timed_out() && std::time::Instant::now() >= deadline {
            return 0x102;
        }
    }
}
pub extern "win64" fn WaitForMultipleObjects(n: u32, hs: *const isize, all: i32, ms: u32) -> u32 {
    if hs.is_null() || n == 0 || n > 64 {
        super::ucrt_linux::SetLastError(87);
        return u32::MAX;
    }
    let handles = unsafe { std::slice::from_raw_parts(hs, n as usize) };
    let mut unique = HashSet::with_capacity(handles.len());
    if handles.iter().any(|h| !unique.insert(*h)) {
        super::ucrt_linux::SetLastError(87);
        return u32::MAX;
    }

    let (monitor_lock, monitor_cv) = wait_monitor();
    let deadline = (ms != u32::MAX)
        .then(|| std::time::Instant::now() + std::time::Duration::from_millis(ms as u64));
    let mut monitor = monitor_lock.lock().unwrap_or_else(|e| e.into_inner());
    for &h in handles {
        if try_acquire_waitable(h, false).is_none() {
            return unknown_wait_handle(h, ms);
        }
    }

    loop {
        if all != 0 {
            if handles
                .iter()
                .all(|&h| try_acquire_waitable(h, false) == Some(true))
            {
                for &h in handles {
                    if try_acquire_waitable(h, true) != Some(true) {
                        return u32::MAX;
                    }
                }
                return 0;
            }
        } else {
            for (i, &h) in handles.iter().enumerate() {
                match try_acquire_waitable(h, true) {
                    Some(true) => return i as u32,
                    Some(false) => {}
                    None => return unknown_wait_handle(h, ms),
                }
            }
        }

        let Some(deadline) = deadline else {
            monitor = monitor_cv.wait(monitor).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        let now = std::time::Instant::now();
        if now >= deadline {
            return 0x102;
        }
        let (next_monitor, timeout) = monitor_cv
            .wait_timeout(monitor, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        monitor = next_monitor;
        if timeout.timed_out() && std::time::Instant::now() >= deadline {
            return 0x102;
        }
    }
}

static NEXT_TLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
thread_local! {
    static TLS_SLOTS: std::cell::RefCell<HashMap<u32, usize>> = std::cell::RefCell::new(HashMap::new());
}
pub extern "win64" fn TlsAlloc() -> u32 {
    NEXT_TLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
pub extern "win64" fn TlsGetValue(idx: u32) -> usize {
    TLS_SLOTS.with(|s| *s.borrow().get(&idx).unwrap_or(&0))
}
pub extern "win64" fn TlsSetValue(idx: u32, val: usize) -> i32 {
    TLS_SLOTS.with(|s| s.borrow_mut().insert(idx, val));
    1
}
pub extern "win64" fn TlsFree(idx: u32) -> i32 {
    TLS_SLOTS.with(|s| s.borrow_mut().remove(&idx));
    1
}

struct ThreadControl {
    suspend_count: std::sync::Arc<std::sync::atomic::AtomicU32>,
    resume_event: std::sync::Arc<WinEvent>,
    linux_tid: std::sync::Arc<std::sync::atomic::AtomicU32>,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

fn thread_suspend_map() -> &'static Mutex<HashMap<isize, ThreadControl>> {
    static MAP: OnceLock<Mutex<HashMap<isize, ThreadControl>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn set_thread_priority(handle: *mut c_void, priority: i32) -> i32 {
    let tid = if handle as isize == -2 {
        unsafe { libc::syscall(libc::SYS_gettid) as u32 }
    } else {
        thread_suspend_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(handle as isize))
            .map_or(0, |control| {
                control.linux_tid.load(std::sync::atomic::Ordering::Acquire)
            })
    };
    if tid == 0 {
        tracing::warn!(handle = ?handle, "SetThreadPriority received an unknown thread handle");
        return 0;
    }

    apply_linux_thread_priority(tid, priority)
}

fn linux_nice_for_priority(priority: i32) -> i32 {
    let priority = priority.clamp(-15, 15);
    match priority {
        -15 => 19,
        -14..=-3 => 19 - ((priority + 15) * 3 / 13),
        -2..=2 => 16 - ((priority + 2) * 6 + 1) / 4,
        3..=14 => 10 - ((priority - 2) * 10 + 6) / 13,
        _ => 0,
    }
}

fn linux_policy_for_priority(priority: i32) -> i32 {
    match priority {
        i32::MIN..=-15 => libc::SCHED_IDLE,
        -14..=-10 => libc::SCHED_BATCH,
        _ => libc::SCHED_OTHER,
    }
}

fn apply_linux_thread_priority(tid: u32, priority: i32) -> i32 {
    let desired_nice = linux_nice_for_priority(priority);
    let desired_policy = linux_policy_for_priority(priority);
    let current_policy = unsafe { libc::sched_getscheduler(tid as i32) };
    if current_policy >= 0 && current_policy != desired_policy {
        let param = libc::sched_param { sched_priority: 0 };
        if unsafe { libc::sched_setscheduler(tid as i32, desired_policy, &param) } != 0 {
            tracing::debug!(
                tid,
                priority,
                desired_policy,
                error = %std::io::Error::last_os_error(),
                "SetThreadPriority could not change host scheduling policy"
            );
        }
    }

    let current_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) };
    if current_nice < desired_nice {
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, desired_nice) } != 0 {
            tracing::warn!(
                tid,
                priority,
                error = %std::io::Error::last_os_error(),
                "SetThreadPriority could not adjust host scheduling priority"
            );
            return 0;
        }
    } else if current_nice > desired_nice {
        tracing::warn!(
            tid,
            priority,
            current_nice,
            desired_nice,
            "SetThreadPriority cannot raise a thread above its inherited priority without CAP_SYS_NICE; keeping its current nice value"
        );
    }
    tracing::info!(
        tid,
        priority,
        desired_nice,
        desired_policy,
        "SetThreadPriority"
    );
    1
}

pub extern "win64" fn CreateThread(
    _sec: *mut c_void,
    _stack: usize,
    start: usize,
    param: usize,
    flags: u32,
    tid_out: *mut u32,
) -> isize {
    static NEXT_TID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(100);
    let tid = NEXT_TID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if !tid_out.is_null() {
        unsafe { *tid_out = tid };
    }
    let h = NEXT_HANDLE.fetch_add(4, std::sync::atomic::Ordering::Relaxed);
    let suspended = (flags & 0x4) != 0;
    let susp_cnt = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(u32::from(suspended)));
    let linux_tid = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let resume_ev = std::sync::Arc::new(WinEvent {
        manual: true,
        state: std::sync::Mutex::new(!suspended),
        cv: std::sync::Condvar::new(),
    });
    thread_suspend_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            h,
            ThreadControl {
                suspend_count: susp_cnt.clone(),
                resume_event: resume_ev.clone(),
                linux_tid: linux_tid.clone(),
                running: running.clone(),
            },
        );
    let done_ev = std::sync::Arc::new(WinEvent {
        manual: true,
        state: std::sync::Mutex::new(false),
        cv: std::sync::Condvar::new(),
    });
    thread_done_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(h, done_ev.clone());
    let img_base = crate::runtime::main_image().unwrap_or(0);
    let child_tid = linux_tid.clone();
    let child_running = running.clone();
    let spawn_result = spawn_win32_thread(16 * 1024 * 1024, move || {
        let _done = ThreadDoneGuard(done_ev);
        let linux_tid = unsafe { libc::syscall(libc::SYS_gettid) as u32 };
        child_tid.store(linux_tid, std::sync::atomic::Ordering::Release);
        victory_loader::linux::LoadedImage::init_thread_teb(img_base);
        let mut gate = resume_ev.state.lock().unwrap_or_else(|e| e.into_inner());
        while susp_cnt.load(std::sync::atomic::Ordering::Acquire) > 0 || !*gate {
            gate = resume_ev.cv.wait(gate).unwrap_or_else(|e| e.into_inner());
        }
        if start != 0 {
            child_running.store(true, std::sync::atomic::Ordering::Release);
        }
        drop(gate);
        let _thread_notifications = victory_loader::linux::ThreadAttachGuard::new();
        if start != 0 {
            let _running = ThreadRunningGuard(child_running);
            let func: unsafe extern "win64" fn(usize) -> u32 =
                unsafe { std::mem::transmute(start) };
            unsafe { func(param) };
        }
    });
    if let Err(error) = spawn_result {
        tracing::error!(%error, thread_handle = h, "failed to spawn title thread");
        thread_suspend_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&h);
        thread_done_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&h);
        if !tid_out.is_null() {
            unsafe { *tid_out = 0 };
        }
        return 0;
    }
    while linux_tid.load(std::sync::atomic::Ordering::Acquire) == 0 {
        std::thread::yield_now();
    }
    h
}
pub extern "win64" fn ResumeThread(h: isize) -> u32 {
    if let Some((cnt, ev)) = thread_suspend_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&h)
        .map(|control| (control.suspend_count.clone(), control.resume_event.clone()))
    {
        let mut state = ev.state.lock().unwrap_or_else(|e| e.into_inner());
        let prev = cnt.load(std::sync::atomic::Ordering::Acquire);
        if prev > 0 && cnt.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            *state = true;
            ev.cv.notify_all();
        }
        prev
    } else {
        super::ucrt_linux::SetLastError(6);
        u32::MAX
    }
}
pub extern "win64" fn SuspendThread(h: isize) -> u32 {
    if let Some((cnt, ev, running)) = thread_suspend_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&h)
        .map(|control| {
            (
                control.suspend_count.clone(),
                control.resume_event.clone(),
                control.running.clone(),
            )
        })
    {
        let mut state = ev.state.lock().unwrap_or_else(|e| e.into_inner());
        if running.load(std::sync::atomic::Ordering::Acquire) {
            super::ucrt_linux::SetLastError(50);
            tracing::warn!(
                thread_handle = h,
                "SuspendThread cannot suspend a running Linux thread"
            );
            return u32::MAX;
        }
        let prev = cnt.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if prev == 0 {
            *state = false;
        }
        prev
    } else {
        super::ucrt_linux::SetLastError(6);
        u32::MAX
    }
}

pub extern "win64" fn c_pow(x: f64, y: f64) -> f64 {
    x.powf(y)
}
pub extern "win64" fn c_fseek(stream: *mut libc::FILE, offset: i64, whence: c_int) -> c_int {
    if stream.is_null() {
        -1
    } else {
        unsafe { libc::fseek(stream, offset, whence) }
    }
}

// --- C++ Runtime & Offline Console Network ---
thread_local! {
    static CUR_EXC: [usize; 2] = const { [0; 2] };
}
pub extern "win64" fn current_exception() -> *mut usize {
    CUR_EXC.with(|e| e.as_ptr() as *mut usize)
}
pub extern "win64" fn current_exception_context() -> *mut usize {
    CUR_EXC.with(|e| unsafe { e.as_ptr().add(1) as *mut usize })
}
pub extern "win64" fn std_terminate() -> ! {
    std::process::abort()
}
pub extern "win64" fn std_exception_copy(_src: *const c_void, _dst: *mut c_void) {}
pub extern "win64" fn std_exception_destroy(_exc: *mut c_void) {}
pub extern "win64" fn std_type_info_compare(_a: *const c_void, _b: *const c_void) -> c_int {
    1
}
pub extern "win64" fn cxx_throw_exception(_obj: *mut c_void, _info: *mut c_void) {
    tracing::warn!("title called _CxxThrowException");
}
pub extern "win64" fn cxx_frame_handler3() -> i32 {
    1
}
pub extern "win64" fn rt_dynamic_cast() -> *mut c_void {
    std::ptr::null_mut()
}
pub extern "win64" fn purecall() -> ! {
    std::process::abort()
}
pub extern "win64" fn c_memchr(s: *const c_void, c: c_int, n: usize) -> *mut c_void {
    if s.is_null() || n == 0 {
        std::ptr::null_mut()
    } else {
        unsafe { libc::memchr(s, c, n) }
    }
}
pub extern "win64" fn c_wcsrchr(s: *const u16, c: u16) -> *const u16 {
    if s.is_null() {
        return std::ptr::null();
    }
    let mut last = std::ptr::null();
    let mut p = s;
    loop {
        let ch = unsafe { *p };
        if ch == c {
            last = p;
        }
        if ch == 0 {
            break;
        }
        p = unsafe { p.add(1) };
    }
    last
}
pub extern "win64" fn crt_atexit(_func: usize) -> c_int {
    0
}
pub extern "win64" fn invalid_parameter_noinfo() {}
pub extern "win64" fn callnewh(_size: usize) -> c_int {
    0
}
pub extern "win64" fn winhttp_open() -> isize {
    0x20000
}
pub extern "win64" fn winhttp_connect() -> isize {
    super::ucrt_linux::SetLastError(12029);
    0
}
pub extern "win64" fn winhttp_zero() -> i32 {
    0
}
pub extern "win64" fn winhttp_one() -> i32 {
    1
}
pub extern "win64" fn wsa_startup(_ver: u16, _data: *mut c_void) -> i32 {
    0
}
pub extern "win64" fn wsa_err() -> i32 {
    10051
}
pub extern "win64" fn wsa_fail() -> i32 {
    -1
}

pub extern "win64" fn FlsAlloc(_cb: usize) -> u32 {
    TlsAlloc()
}
pub extern "win64" fn FlsGetValue(idx: u32) -> usize {
    TlsGetValue(idx)
}
pub extern "win64" fn FlsSetValue(idx: u32, val: usize) -> i32 {
    TlsSetValue(idx, val)
}
pub extern "win64" fn FlsFree(idx: u32) -> i32 {
    TlsFree(idx)
}
pub extern "win64" fn EncodePointer(ptr: usize) -> usize {
    ptr
}
pub extern "win64" fn DecodePointer(ptr: usize) -> usize {
    ptr
}
pub extern "win64" fn RtlPcToFileHeader(pc: usize, base_out: *mut usize) -> usize {
    if let Some(base) = crate::runtime::main_image() {
        if !base_out.is_null() {
            unsafe { *base_out = base };
        }
        return base;
    }
    let _ = pc;
    0
}
pub extern "win64" fn RtlUnwindEx(
    _frame: usize,
    _ip: usize,
    _rec: *mut c_void,
    _ret: usize,
    _ctx: *mut c_void,
    _hist: *mut c_void,
) {
}
pub extern "win64" fn processing_throw() -> i32 {
    0
}
pub extern "win64" fn uncaught_exception() -> i32 {
    0
}
pub extern "win64" fn uncaught_exceptions() -> i32 {
    0
}
pub extern "win64" fn adjust_pointer(ptr: usize, _adj: *const c_void) -> usize {
    ptr
}
pub extern "win64" fn beginthreadex(
    _sec: *mut c_void,
    _stack: u32,
    start: usize,
    param: usize,
    _flags: u32,
    tid: *mut u32,
) -> isize {
    CreateThread(std::ptr::null_mut(), 0, start, param, 0, tid)
}
pub extern "win64" fn endthreadex(_code: u32) {}
pub extern "win64" fn set_new_handler(_h: usize) -> usize {
    0
}
pub extern "win64" fn set_new_mode(_m: i32) -> i32 {
    0
}
pub extern "win64" fn qsort_win(base: *mut u8, num: usize, width: usize, cmp: usize) {
    if base.is_null() || num <= 1 || width == 0 || cmp == 0 {
        return;
    }
    let cmp_fn: unsafe extern "win64" fn(*const u8, *const u8) -> i32 =
        unsafe { std::mem::transmute(cmp) };
    let mut tmp = vec![0u8; width];
    for i in 1..num {
        let mut j = i;
        while j > 0 {
            let a = unsafe { base.add((j - 1) * width) };
            let b = unsafe { base.add(j * width) };
            if unsafe { cmp_fn(a, b) } > 0 {
                unsafe {
                    std::ptr::copy_nonoverlapping(a, tmp.as_mut_ptr(), width);
                    std::ptr::copy_nonoverlapping(b, a, width);
                    std::ptr::copy_nonoverlapping(tmp.as_ptr(), b, width);
                }
                j -= 1;
            } else {
                break;
            }
        }
    }
}

static PCTYPE_TABLE: [u16; 384] = {
    let mut t = [0u16; 384];
    let mut i = 0usize;
    while i < 256 {
        let b = i as u8;
        let mut flags = 0u16;
        if b < 0x20 || b == 0x7f {
            flags |= 0x0020;
        } // _CONTROL
        if b == b' ' || (b >= 0x09 && b <= 0x0d) {
            flags |= 0x0008;
        } // _SPACE
        if b == b' ' || b == 0x09 {
            flags |= 0x0040;
        } // _BLANK
        if b >= b'0' && b <= b'9' {
            flags |= 0x0004 | 0x0080;
        } // _DIGIT | _HEX
        if b >= b'A' && b <= b'Z' {
            flags |= 0x0001;
        } // _UPPER
        if b >= b'a' && b <= b'z' {
            flags |= 0x0002;
        } // _LOWER
        if (b >= b'A' && b <= b'F') || (b >= b'a' && b <= b'f') {
            flags |= 0x0080;
        } // _HEX
        if (b >= 0x21 && b <= 0x2f)
            || (b >= 0x3a && b <= 0x40)
            || (b >= 0x5b && b <= 0x60)
            || (b >= 0x7b && b <= 0x7e)
        {
            flags |= 0x0010; // _PUNCT
        }
        t[i + 128] = flags;
        i += 1;
    }
    t
};
static LC_NAMES: [usize; 6] = [0; 6];
static LCONV_BUF: [usize; 24] = [0; 24];

pub extern "win64" fn pctype_func() -> *const u16 {
    unsafe { PCTYPE_TABLE.as_ptr().add(128) }
}
pub extern "win64" fn lc_codepage_func() -> u32 {
    65001
}
pub extern "win64" fn lc_collate_cp_func() -> u32 {
    65001
}
pub extern "win64" fn lc_locale_name_func() -> *const usize {
    LC_NAMES.as_ptr()
}
pub extern "win64" fn mb_cur_max_func() -> i32 {
    4
}
pub extern "win64" fn c_setlocale(_cat: i32, _loc: *const c_char) -> *const c_char {
    b"C\0".as_ptr().cast()
}
pub extern "win64" fn c_localeconv() -> *const usize {
    LCONV_BUF.as_ptr()
}
pub extern "win64" fn lock_locales() {}
pub extern "win64" fn unlock_locales() {}

static COMMODE_VAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static FMODE_VAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static ARGC_VAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(1);
static ARGV0: &[u8] = b"game_scarlett_master.exe\0";
static mut ARGV_PTRS: [usize; 2] = [0; 2];
static mut ENV_PTRS: [usize; 1] = [0; 1];

pub extern "win64" fn p_commode() -> *mut i32 {
    COMMODE_VAL.as_ptr()
}
pub extern "win64" fn p_fmode() -> *mut i32 {
    FMODE_VAL.as_ptr()
}
pub extern "win64" fn set_app_type(_t: i32) {}
pub extern "win64" fn set_fmode(m: i32) -> i32 {
    FMODE_VAL.swap(m, std::sync::atomic::Ordering::Relaxed)
}
pub extern "win64" fn p_argc() -> *mut i32 {
    ARGC_VAL.as_ptr()
}
pub extern "win64" fn p_argv() -> *mut *mut *const u8 {
    unsafe {
        ARGV_PTRS[0] = ARGV0.as_ptr() as usize;
        &raw mut ARGV_PTRS as *mut *mut *const u8
    }
}
pub extern "win64" fn get_initial_narrow_environment() -> *mut *const u8 {
    unsafe { &raw mut ENV_PTRS as *mut *const u8 }
}
pub extern "win64" fn configthreadlocale(_flag: i32) -> i32 {
    0
}

const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;

pub extern "win64" fn ro_ok() -> i32 {
    0
}
pub extern "win64" fn ro_void() {}
pub extern "win64" fn ro_nointerface() -> i32 {
    E_NOINTERFACE
}
pub extern "win64" fn win_create_string_ref(
    src: *const u16,
    len: u32,
    header: *mut [usize; 4],
    out: *mut usize,
) -> i32 {
    if !header.is_null() {
        unsafe { *header = [1, len as usize, 0, src as usize] };
    }
    if !out.is_null() {
        unsafe { *out = header as usize };
    }
    0
}
pub extern "win64" fn win_create_string(src: *const u16, len: u32, out: *mut usize) -> i32 {
    if !out.is_null() {
        let mut buf = vec![0u16; len as usize + 1];
        if !src.is_null() && len > 0 {
            unsafe { std::ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), len as usize) };
        }
        let leaked = Box::leak(buf.into_boxed_slice());
        unsafe { *out = leaked.as_ptr() as usize };
    }
    0
}
pub extern "win64" fn win_get_string_raw(hstr: usize, len_out: *mut u32) -> *const u16 {
    if hstr == 0 {
        if !len_out.is_null() {
            unsafe { *len_out = 0 };
        }
        return [0u16].as_ptr();
    }
    // Check if HSTRING_HEADER (magic == 1)
    let hdr = hstr as *const usize;
    let (ptr, len) = if unsafe { *hdr } == 1 {
        (unsafe { *hdr.add(3) } as *const u16, unsafe { *hdr.add(1) }
            as u32)
    } else {
        let p = hstr as *const u16;
        let l = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count() as u32;
        (p, l)
    };
    if !len_out.is_null() {
        unsafe { *len_out = len };
    }
    ptr
}
pub extern "win64" fn co_task_mem_alloc(size: usize) -> *mut c_void {
    unsafe { libc::malloc(size.max(1)) }
}
pub extern "win64" fn co_task_mem_realloc(ptr: *mut c_void, size: usize) -> *mut c_void {
    unsafe { libc::realloc(ptr, size.max(1)) }
}
pub extern "win64" fn co_task_mem_free(ptr: *mut c_void) {
    if !ptr.is_null() {
        unsafe { libc::free(ptr) };
    }
}

pub extern "win64" fn reg_not_found() -> i32 {
    2
} // ERROR_FILE_NOT_FOUND
pub extern "win64" fn reg_ok() -> i32 {
    0
}
pub extern "win64" fn crypt_gen_random(_prov: usize, len: u32, buf: *mut u8) -> i32 {
    if !buf.is_null() && len > 0 {
        unsafe { libc::getrandom(buf.cast(), len as usize, 0) };
    }
    1
}
pub extern "win64" fn get_user_name_w(buf: *mut u16, len_inout: *mut u32) -> i32 {
    let name: [u16; 7] = [
        b'P' as u16,
        b'l' as u16,
        b'a' as u16,
        b'y' as u16,
        b'e' as u16,
        b'r' as u16,
        0,
    ];
    if !len_inout.is_null() {
        let cap = unsafe { *len_inout } as usize;
        unsafe { *len_inout = 7 };
        if !buf.is_null() && cap >= 7 {
            unsafe { std::ptr::copy_nonoverlapping(name.as_ptr(), buf, 7) };
            return 1;
        }
    }
    0
}

pub extern "win64" fn new_sync_handle() -> isize {
    NEXT_HANDLE.fetch_add(4, std::sync::atomic::Ordering::Relaxed)
}
pub extern "win64" fn sync_true() -> i32 {
    1
}

#[repr(C)]
pub struct SysLogicalProcInfo {
    pub processor_mask: usize,
    pub relationship: u32,
    pub flags: u8,
    pub _pad: [u8; 19],
}

pub extern "win64" fn GetLogicalProcessorInformation(
    buf: *mut SysLogicalProcInfo,
    len_inout: *mut u32,
) -> i32 {
    if len_inout.is_null() {
        return 0;
    }
    let needed = (8 * std::mem::size_of::<SysLogicalProcInfo>()) as u32;
    let cap = unsafe { *len_inout };
    unsafe { *len_inout = needed };
    if buf.is_null() || cap < needed {
        super::ucrt_linux::SetLastError(122); // ERROR_INSUFFICIENT_BUFFER
        return 0;
    }
    for i in 0..8usize {
        unsafe {
            *buf.add(i) = SysLogicalProcInfo {
                processor_mask: 1usize << i,
                relationship: 0, // RelationProcessorCore
                flags: 0,
                _pad: [0; 19],
            };
        }
    }
    1
}

pub extern "win64" fn GetSystemInfo(out: *mut u8) {
    if out.is_null() {
        return;
    }
    unsafe {
        std::ptr::write_bytes(out, 0, 48);
        *(out as *mut u16) = 9; // PROCESSOR_ARCHITECTURE_AMD64
        *(out.add(4) as *mut u32) = 4096; // dwPageSize
        *(out.add(8) as *mut usize) = 0x10000; // lpMinimumApplicationAddress
        *(out.add(16) as *mut usize) = 0x7FFF_FFFF_0000; // lpMaximumApplicationAddress
        *(out.add(24) as *mut usize) = 0xFF; // dwActiveProcessorMask (8 cores)
        *(out.add(32) as *mut u32) = 8; // dwNumberOfProcessors
        *(out.add(36) as *mut u32) = 8664; // dwProcessorType
        *(out.add(40) as *mut u32) = 65536; // dwAllocationGranularity
    }
}

pub extern "win64" fn GlobalMemoryStatusEx(out: *mut u64) -> i32 {
    if out.is_null() {
        return 0;
    }
    // MEMORYSTATUSEX (64 bytes = 8 x u64): dwLength/dwMemoryLoad, ullTotalPhys, ullAvailPhys, ullTotalPageFile, ullAvailPageFile, ullTotalVirtual, ullAvailVirtual, ullAvailExtendedVirtual
    let total_phys: u64 = 16 * 1024 * 1024 * 1024;
    let avail_phys: u64 = 12 * 1024 * 1024 * 1024;
    let total_virt: u64 = 128 * 1024 * 1024 * 1024 * 1024;
    unsafe {
        *out.add(1) = total_phys;
        *out.add(2) = avail_phys;
        *out.add(3) = total_phys;
        *out.add(4) = avail_phys;
        *out.add(5) = total_virt;
        *out.add(6) = total_virt - total_phys;
        *out.add(7) = 0;
    }
    1
}

static CMD_LINE_A: &[u8] = b"game_scarlett_master.exe\0";
static CMD_LINE_W: [u16; 25] = [
    b'g' as u16,
    b'a' as u16,
    b'm' as u16,
    b'e' as u16,
    b'_' as u16,
    b's' as u16,
    b'c' as u16,
    b'a' as u16,
    b'r' as u16,
    b'l' as u16,
    b'e' as u16,
    b't' as u16,
    b't' as u16,
    b'_' as u16,
    b'm' as u16,
    b'a' as u16,
    b's' as u16,
    b't' as u16,
    b'e' as u16,
    b'r' as u16,
    b'.' as u16,
    b'e' as u16,
    b'x' as u16,
    b'e' as u16,
    0,
];
static ENV_BLOCK_W: [u16; 2] = [0u16; 2];

pub extern "win64" fn GetCommandLineA() -> *const u8 {
    CMD_LINE_A.as_ptr()
}
pub extern "win64" fn GetCommandLineW() -> *const u16 {
    CMD_LINE_W.as_ptr()
}
pub extern "win64" fn GetEnvironmentStringsW() -> *const u16 {
    ENV_BLOCK_W.as_ptr()
}
pub extern "win64" fn FreeEnvironmentStringsW(_ptr: *const u16) -> i32 {
    1
}
pub extern "win64" fn c_tanf(x: f32) -> f32 {
    x.tan()
}
pub extern "win64" fn c_sinf(x: f32) -> f32 {
    x.sin()
}
pub extern "win64" fn c_cosf(x: f32) -> f32 {
    x.cos()
}
pub extern "win64" fn c_sqrtf(x: f32) -> f32 {
    x.sqrt()
}
pub extern "win64" fn c_atan2f(y: f32, x: f32) -> f32 {
    y.atan2(x)
}
pub extern "win64" fn c_acosf(x: f32) -> f32 {
    x.acos()
}
pub extern "win64" fn c_asinf(x: f32) -> f32 {
    x.asin()
}
pub extern "win64" fn c_expf(x: f32) -> f32 {
    x.exp()
}
pub extern "win64" fn c_fmodf(x: f32, y: f32) -> f32 {
    x % y
}

pub extern "win64" fn get_narrow_winmain_command_line() -> *const u8 {
    b"\0".as_ptr()
}
pub extern "win64" fn GetStartupInfoW(info: *mut u8) {
    if !info.is_null() {
        unsafe {
            std::ptr::write_bytes(info, 0, 104);
            *(info as *mut u32) = 104;
        }
    }
}
pub extern "win64" fn c_time64(out: *mut i64) -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(1700000000);
    if !out.is_null() {
        unsafe { *out = secs };
    }
    secs
}
pub extern "win64" fn c_rand_s(out: *mut u32) -> i32 {
    if !out.is_null() {
        let mut val = 0u32;
        unsafe { libc::getrandom(&mut val as *mut u32 as *mut c_void, 4, 0) };
        unsafe { *out = val };
    }
    0
}
pub extern "win64" fn c_strnicmp(a: *const c_char, b: *const c_char, n: usize) -> c_int {
    if a.is_null() || b.is_null() || n == 0 {
        return 0;
    }
    unsafe { libc::strncasecmp(a, b, n) }
}
pub extern "win64" fn c_exp2f(x: f32) -> f32 {
    x.exp2()
}
pub extern "win64" fn c_log10f(x: f32) -> f32 {
    x.log10()
}
pub extern "win64" fn c_powf(x: f32, y: f32) -> f32 {
    x.powf(y)
}

pub extern "win64" fn MultiByteToWideChar(
    _cp: u32,
    _flags: u32,
    src: *const u8,
    src_len: i32,
    dst: *mut u16,
    dst_len: i32,
) -> i32 {
    if src.is_null() {
        return 0;
    }
    let bytes = if src_len < 0 {
        let len = (0..).take_while(|&i| unsafe { *src.add(i) } != 0).count() + 1;
        unsafe { std::slice::from_raw_parts(src, len) }
    } else {
        unsafe { std::slice::from_raw_parts(src, src_len as usize) }
    };
    let text = String::from_utf8_lossy(bytes);
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if dst.is_null() || dst_len == 0 {
        return utf16.len() as i32;
    }
    let n = utf16.len().min(dst_len as usize);
    unsafe { std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, n) };
    n as i32
}

pub extern "win64" fn WideCharToMultiByte(
    _cp: u32,
    _flags: u32,
    src: *const u16,
    src_len: i32,
    dst: *mut u8,
    dst_len: i32,
    _def: *const u8,
    _used: *mut i32,
) -> i32 {
    if src.is_null() {
        return 0;
    }
    let units = if src_len < 0 {
        let len = (0..).take_while(|&i| unsafe { *src.add(i) } != 0).count() + 1;
        unsafe { std::slice::from_raw_parts(src, len) }
    } else {
        unsafe { std::slice::from_raw_parts(src, src_len as usize) }
    };
    let text = String::from_utf16_lossy(units);
    let bytes = text.as_bytes();
    if dst.is_null() || dst_len == 0 {
        return bytes.len() as i32;
    }
    let n = bytes.len().min(dst_len as usize);
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, n) };
    n as i32
}

pub extern "win64" fn c_wcslen(s: *const u16) -> usize {
    if s.is_null() {
        0
    } else {
        (0..).take_while(|&i| unsafe { *s.add(i) } != 0).count()
    }
}
pub extern "win64" fn c_strchr(s: *const c_char, c: c_int) -> *mut c_char {
    if s.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { libc::strchr(s, c) }
    }
}
pub extern "win64" fn c_strtok_s(
    s: *mut c_char,
    delim: *const c_char,
    ctx: *mut *mut c_char,
) -> *mut c_char {
    if delim.is_null() || ctx.is_null() {
        return std::ptr::null_mut();
    }
    unsafe { libc::strtok_r(s, delim, ctx) }
}
pub extern "win64" fn GetUserDefaultGeoName(buf: *mut u16, count: i32) -> i32 {
    let geo: [u16; 3] = [b'U' as u16, b'S' as u16, 0];
    if buf.is_null() || count <= 0 {
        return 3;
    }
    let n = 3usize.min(count as usize);
    unsafe { std::ptr::copy_nonoverlapping(geo.as_ptr(), buf, n) };
    3
}
pub extern "win64" fn GetThreadGroupAffinity(_h: isize, aff: *mut [usize; 2]) -> i32 {
    if !aff.is_null() {
        unsafe { *aff = [0xFF, 0] };
    }
    1
}
pub extern "win64" fn SetThreadGroupAffinity(
    _h: isize,
    _aff: *const [usize; 2],
    prev: *mut [usize; 2],
) -> i32 {
    if !prev.is_null() {
        unsafe { *prev = [0xFF, 0] };
    }
    1
}

pub extern "win64" fn c_wfopen(path: *const u16, mode: *const u16) -> *mut libc::FILE {
    let raw_w = wide_to_string(path);
    let resolved = resolve_xbox_path(&raw_w);
    let mode_str = wide_to_string(mode);
    let Ok(c_path) = std::ffi::CString::new(resolved.to_string_lossy().as_bytes()) else {
        return std::ptr::null_mut();
    };
    let plus = if mode_str.contains('+') { "+" } else { "" };
    let clean_mode = if mode_str.contains('w') {
        format!("w{plus}b")
    } else if mode_str.contains('a') {
        format!("a{plus}b")
    } else {
        format!("r{plus}b")
    };
    let Ok(c_mode) = std::ffi::CString::new(clean_mode) else {
        return std::ptr::null_mut();
    };
    unsafe { libc::fopen(c_path.as_ptr(), c_mode.as_ptr()) }
}
pub extern "win64" fn c_fopen(path: *const c_char, mode: *const c_char) -> *mut libc::FILE {
    if path.is_null() || mode.is_null() {
        return std::ptr::null_mut();
    }
    let raw = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    let resolved = resolve_xbox_path(&raw);
    let Ok(c_path) = std::ffi::CString::new(resolved.to_string_lossy().as_bytes()) else {
        return std::ptr::null_mut();
    };
    unsafe { libc::fopen(c_path.as_ptr(), mode) }
}
pub extern "win64" fn c_strrchr(s: *const c_char, c: c_int) -> *mut c_char {
    if s.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { libc::strrchr(s, c) }
    }
}
pub extern "win64" fn GetLocalTime(st: *mut u16) {
    if st.is_null() {
        return;
    }
    unsafe {
        std::ptr::write_bytes(st, 0, 8);
        *st = 2026; // wYear
        *st.add(1) = 11; // wMonth
        *st.add(2) = 5; // wDayOfWeek
        *st.add(3) = 27; // wDay
        *st.add(4) = 12; // wHour
    }
}

pub extern "win64" fn GetLogicalDrives() -> u32 {
    // D: (3), G: (6), S: (18), T: (19), X: (23)
    (1 << 3) | (1 << 6) | (1 << 18) | (1 << 19) | (1 << 23)
}
pub extern "win64" fn GetDriveTypeW(_root: *const u16) -> u32 {
    3
} // DRIVE_FIXED
pub extern "win64" fn GetDriveTypeA(_root: *const c_char) -> u32 {
    3
} // DRIVE_FIXED
pub extern "win64" fn GetVolumeInformationW(
    _root: *const u16,
    vol_name: *mut u16,
    vol_len: u32,
    serial: *mut u32,
    max_comp: *mut u32,
    flags: *mut u32,
    fs_name: *mut u16,
    fs_len: u32,
) -> i32 {
    if !vol_name.is_null() && vol_len > 0 {
        unsafe { *vol_name = 0 };
    }
    if !serial.is_null() {
        unsafe { *serial = 0x5649_4354 };
    }
    if !max_comp.is_null() {
        unsafe { *max_comp = 255 };
    }
    if !flags.is_null() {
        unsafe { *flags = 0x0000_0006 };
    }
    if !fs_name.is_null() && fs_len >= 5 {
        let ntfs: [u16; 5] = [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0];
        unsafe { std::ptr::copy_nonoverlapping(ntfs.as_ptr(), fs_name, 5) };
    }
    1
}

pub extern "win64" fn VirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    protect: u32,
) -> *mut c_void {
    super::xmem_linux::XMemVirtualAlloc(base, size, kind, protect, 0)
}

#[cfg(test)]
mod virtual_alloc_tests {
    use std::ffi::c_void;

    #[test]
    fn virtual_alloc_forwards_page_protection() {
        let address = super::VirtualAlloc(std::ptr::null_mut(), 4096, 0x3000, 0x01);
        assert!(!address.is_null());

        let address = address as usize;
        let permissions = std::fs::read_to_string("/proc/self/maps")
            .expect("read process mappings")
            .lines()
            .find_map(|line| {
                let (range, permissions) = {
                    let mut fields = line.split_whitespace();
                    (fields.next()?, fields.next()?)
                };
                let (start, end) = range.split_once('-')?;
                let start = usize::from_str_radix(start, 16).ok()?;
                let end = usize::from_str_radix(end, 16).ok()?;
                (start <= address && address < end).then_some(permissions.to_owned())
            });
        super::super::xmem_linux::title_virtual_free(address as *mut _, 0, 0x8000);

        assert_eq!(permissions.as_deref(), Some("---p"));
    }

    #[test]
    fn virtual_alloc_reserves_and_commits_small_ranges() {
        let address = super::VirtualAlloc(std::ptr::null_mut(), 1, 0x2000, 0x01);
        assert!(!address.is_null());
        assert_eq!(address as usize % 65536, 0);
        assert_eq!(
            super::VirtualAlloc(
                address.cast::<u8>().wrapping_add(4096).cast(),
                4096,
                0x1000,
                0x04
            ),
            address.cast::<u8>().wrapping_add(4096).cast::<c_void>()
        );
        unsafe {
            address.cast::<u8>().add(4096).write(0x5a);
            assert_eq!(address.cast::<u8>().add(4096).read(), 0x5a);
        }
        assert_eq!(super::VirtualFree(address, 0, 0x8000), 1);
    }
}

pub extern "win64" fn VirtualFree(address: *mut c_void, size: usize, kind: u32) -> i32 {
    super::xmem_linux::title_virtual_free(address, size, kind)
}
pub extern "win64" fn VirtualProtect(
    address: *mut c_void,
    size: usize,
    protect: u32,
    old_out: *mut u32,
) -> i32 {
    if !old_out.is_null() {
        unsafe { *old_out = 0x04 };
    }
    if address.is_null() || size == 0 {
        return 1;
    }
    let prot: i32 = match protect & 0xff {
        0x01 => libc::PROT_NONE,
        0x20 => libc::PROT_READ | libc::PROT_EXEC,
        0x40 => libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
        _ => libc::PROT_READ | libc::PROT_WRITE,
    };
    let start = (address as usize) & !0xfff;
    let end = (address as usize + size + 0xfff) & !0xfff;
    unsafe { libc::mprotect(start as *mut c_void, end - start, prot) };
    1
}
pub extern "win64" fn VirtualQueryEx(
    _proc: isize,
    address: *const c_void,
    out: *mut u8,
    len: usize,
) -> usize {
    if out.is_null() || len < 48 {
        return 0;
    }
    let base = (address as usize) & !0xfff;
    unsafe {
        std::ptr::write_bytes(out, 0, 48);
        *(out as *mut usize) = base;
        *(out.add(8) as *mut usize) = base;
        *(out.add(16) as *mut u32) = 0x04;
        *(out.add(24) as *mut usize) = 0x10000;
        *(out.add(32) as *mut u32) = 0x1000; // MEM_COMMIT
        *(out.add(36) as *mut u32) = 0x04; // PAGE_READWRITE
        *(out.add(40) as *mut u32) = 0x20000; // MEM_PRIVATE
    }
    48
}

pub extern "win64" fn InitOnceExecuteOnce(
    once: *mut usize,
    init_fn: Option<unsafe extern "win64" fn(*mut usize, *mut c_void, *mut *mut c_void) -> i32>,
    param: *mut c_void,
    ctx: *mut *mut c_void,
) -> i32 {
    if once.is_null() {
        return 0;
    }
    let atomic = unsafe { &*(once as *const std::sync::atomic::AtomicUsize) };
    loop {
        let cur = atomic.load(std::sync::atomic::Ordering::Acquire);
        if cur == 2 {
            return 1;
        }
        if cur == 0
            && atomic
                .compare_exchange(
                    0,
                    1,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                )
                .is_ok()
        {
            let ok = if let Some(f) = init_fn {
                unsafe { f(once, param, ctx) != 0 }
            } else {
                true
            };
            atomic.store(if ok { 2 } else { 0 }, std::sync::atomic::Ordering::Release);
            return i32::from(ok);
        }
        std::thread::yield_now();
    }
}

pub extern "win64" fn WaitForSingleObjectEx(h: isize, ms: u32, _alertable: i32) -> u32 {
    WaitForSingleObject(h, ms)
}
pub extern "win64" fn TryAcquireSRWLockExclusive(lock: *mut usize) -> u8 {
    super::ucrt_linux::TryAcquireSRWLockExclusive(lock)
}
pub extern "win64" fn TryEnterCriticalSection(cs: *mut c_void) -> i32 {
    super::ucrt_linux::TryEnterCriticalSection(cs.cast())
}
pub extern "win64" fn SwitchToThread() -> i32 {
    std::thread::yield_now();
    1
}
pub extern "win64" fn LocalFree(_ptr: *mut c_void) -> *mut c_void {
    std::ptr::null_mut()
}

#[repr(C)]
struct TpWork {
    cb: Option<unsafe extern "win64" fn(*mut c_void, *mut c_void, *mut c_void)>,
    ctx: usize,
    callbacks: std::sync::Arc<TpCallbacks>,
}

#[derive(Default)]
struct TpCallbackCounts {
    pending: usize,
    running: usize,
    generation: u64,
}

struct TpCallbacks {
    counts: Mutex<TpCallbackCounts>,
    cv: std::sync::Condvar,
}

impl TpCallbacks {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            counts: Mutex::new(TpCallbackCounts::default()),
            cv: std::sync::Condvar::new(),
        })
    }

    fn queue(self: &std::sync::Arc<Self>) -> TpCallbackTicket {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        counts.pending += 1;
        TpCallbackTicket {
            callbacks: self.clone(),
            generation: counts.generation,
            pending: true,
            running: false,
        }
    }

    fn cancel_pending(&self) {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        counts.generation = counts.generation.wrapping_add(1);
        self.cv.notify_all();
    }

    fn wait(&self, cancel_pending: bool) {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if cancel_pending {
            counts.generation = counts.generation.wrapping_add(1);
            self.cv.notify_all();
        }
        while counts.pending != 0 || counts.running != 0 {
            counts = self.cv.wait(counts).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct TpCallbackTicket {
    callbacks: std::sync::Arc<TpCallbacks>,
    generation: u64,
    pending: bool,
    running: bool,
}

impl TpCallbackTicket {
    fn start(&mut self) -> bool {
        let mut counts = self
            .callbacks
            .counts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.pending {
            counts.pending -= 1;
            self.pending = false;
        }
        if counts.generation != self.generation {
            self.callbacks.cv.notify_all();
            return false;
        }
        counts.running += 1;
        self.running = true;
        true
    }
}

impl Drop for TpCallbackTicket {
    fn drop(&mut self) {
        let mut counts = self
            .callbacks
            .counts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.pending {
            counts.pending -= 1;
        }
        if self.running {
            counts.running -= 1;
        }
        self.callbacks.cv.notify_all();
    }
}
pub extern "win64" fn CreateThreadpoolWork(
    cb: Option<unsafe extern "win64" fn(*mut c_void, *mut c_void, *mut c_void)>,
    ctx: *mut c_void,
    _env: *mut c_void,
) -> *mut TpWork {
    Box::into_raw(Box::new(TpWork {
        cb,
        ctx: ctx as usize,
        callbacks: TpCallbacks::new(),
    }))
}
pub extern "win64" fn SubmitThreadpoolWork(work: *mut TpWork) {
    if work.is_null() {
        return;
    }
    let w_addr = work as usize;
    let w = unsafe { &*work };
    let cb = w.cb;
    let ctx = w.ctx;
    let callbacks = w.callbacks.clone();
    let ticket = callbacks.queue();
    let img_base = crate::runtime::main_image().unwrap_or(0);
    let result = std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            victory_loader::linux::LoadedImage::init_thread_teb(img_base);
            let _thread_notifications = victory_loader::linux::ThreadAttachGuard::new();
            let mut ticket = ticket;
            if ticket.start() {
                if let Some(cb) = cb {
                    unsafe {
                        cb(
                            std::ptr::null_mut(),
                            ctx as *mut c_void,
                            w_addr as *mut c_void,
                        )
                    };
                }
            }
        });
    if let Err(error) = result {
        tracing::error!(%error, work = w_addr, "failed to spawn threadpool work callback");
    }
}
#[repr(C)]
struct TpWait {
    cb: Option<unsafe extern "win64" fn(*mut c_void, *mut c_void, *mut c_void, u32)>,
    ctx: usize,
    epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    callbacks: std::sync::Arc<TpCallbacks>,
}
pub extern "win64" fn CreateThreadpoolWait(
    cb: Option<unsafe extern "win64" fn(*mut c_void, *mut c_void, *mut c_void, u32)>,
    ctx: *mut c_void,
    _env: *mut c_void,
) -> *mut TpWait {
    Box::into_raw(Box::new(TpWait {
        cb,
        ctx: ctx as usize,
        epoch: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        callbacks: TpCallbacks::new(),
    }))
}
pub extern "win64" fn SetThreadpoolWait(wait: *mut TpWait, h: isize, _timeout: *const i64) {
    if wait.is_null() {
        return;
    }
    let w_addr = wait as usize;
    let w = unsafe { &*wait };
    let cb = w.cb;
    let ctx = w.ctx;
    let epoch = w.epoch.clone();
    let my_gen = epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
    let callbacks = w.callbacks.clone();
    callbacks.cancel_pending();
    if h == 0 || h == -1 {
        return;
    }
    let img_base = crate::runtime::main_image().unwrap_or(0);
    let result = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            victory_loader::linux::LoadedImage::init_thread_teb(img_base);
            let _thread_notifications = victory_loader::linux::ThreadAttachGuard::new();
            loop {
                if epoch.load(std::sync::atomic::Ordering::Acquire) != my_gen {
                    break;
                }
                let result = WaitForSingleObject(h, 10);
                if result == 0x102 {
                    continue;
                }
                if epoch.load(std::sync::atomic::Ordering::Acquire) != my_gen {
                    break;
                }
                let mut ticket = callbacks.queue();
                if ticket.start() {
                    if let Some(cb) = cb {
                        unsafe {
                            cb(
                                std::ptr::null_mut(),
                                ctx as *mut c_void,
                                w_addr as *mut c_void,
                                result,
                            )
                        };
                    }
                }
                break;
            }
        });
    if let Err(error) = result {
        tracing::error!(%error, wait = w_addr, "failed to spawn threadpool wait callback");
    }
}
pub extern "win64" fn CloseThreadpoolWait(wait: *mut TpWait) {
    if !wait.is_null() {
        let wait_ref = unsafe { &*wait };
        wait_ref
            .epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        wait_ref.callbacks.wait(true);
        unsafe { drop(Box::from_raw(wait)) };
    }
}
pub extern "win64" fn WaitForThreadpoolWaitCallbacks(wait: *mut TpWait, cancel: i32) {
    if !wait.is_null() {
        unsafe { &*wait }.callbacks.wait(cancel != 0);
    }
}
pub extern "win64" fn RegisterWaitForSingleObject(
    out: *mut isize,
    h: isize,
    cb: Option<unsafe extern "win64" fn(*mut c_void, u8)>,
    ctx: *mut c_void,
    ms: u32,
    _flags: u32,
) -> i32 {
    let wh = NEXT_HANDLE.fetch_add(4, std::sync::atomic::Ordering::Relaxed);
    if !out.is_null() {
        unsafe { *out = wh };
    }
    let ctx_u = ctx as usize;
    let img_base = crate::runtime::main_image().unwrap_or(0);
    let _ = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            victory_loader::linux::LoadedImage::init_thread_teb(img_base);
            let _thread_notifications = victory_loader::linux::ThreadAttachGuard::new();
            let res = WaitForSingleObject(h, ms);
            if let Some(f) = cb {
                unsafe { f(ctx_u as *mut c_void, u8::from(res != 0)) };
            }
        });
    1
}
#[repr(C)]
struct TpTimer {
    cb: Option<unsafe extern "win64" fn(*mut c_void, *mut c_void, *mut c_void)>,
    ctx: usize,
    epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    callbacks: std::sync::Arc<TpCallbacks>,
}
pub extern "win64" fn CreateThreadpoolTimer(
    cb: Option<unsafe extern "win64" fn(*mut c_void, *mut c_void, *mut c_void)>,
    ctx: *mut c_void,
    _env: *mut c_void,
) -> *mut TpTimer {
    Box::into_raw(Box::new(TpTimer {
        cb,
        ctx: ctx as usize,
        epoch: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        callbacks: TpCallbacks::new(),
    }))
}
pub extern "win64" fn SetThreadpoolTimer(
    timer: *mut TpTimer,
    due: *const i64,
    period_ms: u32,
    _win_ms: u32,
) {
    if timer.is_null() {
        return;
    }
    let t = unsafe { &*timer };
    let epoch = t.epoch.clone();
    let callbacks = t.callbacks.clone();
    let my_gen = epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
    if due.is_null() {
        return;
    }
    let raw_due = unsafe { *due };
    let delay_ms = if raw_due < 0 {
        raw_due.unsigned_abs() / 10_000
    } else {
        0
    };
    let cb = t.cb;
    let ctx = t.ctx;
    let t_addr = timer as usize;
    let img_base = crate::runtime::main_image().unwrap_or(0);
    let result = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            victory_loader::linux::LoadedImage::init_thread_teb(img_base);
            let _thread_notifications = victory_loader::linux::ThreadAttachGuard::new();
            let pause = |duration: std::time::Duration| {
                let deadline = std::time::Instant::now() + duration;
                loop {
                    if epoch.load(std::sync::atomic::Ordering::Acquire) != my_gen {
                        return false;
                    }
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        return true;
                    }
                    std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(10)));
                }
            };
            if delay_ms > 0 && !pause(std::time::Duration::from_millis(delay_ms)) {
                return;
            }
            loop {
                if epoch.load(std::sync::atomic::Ordering::Acquire) != my_gen {
                    break;
                }
                let mut ticket = callbacks.queue();
                if !ticket.start() {
                    break;
                }
                if let Some(cb) = cb {
                    unsafe {
                        cb(
                            std::ptr::null_mut(),
                            ctx as *mut c_void,
                            t_addr as *mut c_void,
                        )
                    };
                }
                drop(ticket);
                if period_ms == 0 || epoch.load(std::sync::atomic::Ordering::Acquire) != my_gen {
                    break;
                }
                if !pause(std::time::Duration::from_millis(period_ms as u64)) {
                    break;
                }
            }
        });
    if let Err(error) = result {
        tracing::error!(%error, timer = t_addr, "failed to spawn threadpool timer callback");
    }
}
pub extern "win64" fn CloseThreadpoolTimer(timer: *mut TpTimer) {
    if !timer.is_null() {
        let timer_ref = unsafe { &*timer };
        timer_ref
            .epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        timer_ref.callbacks.wait(true);
        unsafe { drop(Box::from_raw(timer)) };
    }
}
pub extern "win64" fn WaitForThreadpoolTimerCallbacks(timer: *mut TpTimer, cancel: i32) {
    if !timer.is_null() {
        unsafe { &*timer }.callbacks.wait(cancel != 0);
    }
}
pub extern "win64" fn CallbackMayRunLong(_inst: *mut c_void) -> i32 {
    1
}
pub extern "win64" fn CloseThreadpoolWork(work: *mut TpWork) {
    if !work.is_null() {
        unsafe { &*work }.callbacks.wait(true);
        unsafe { drop(Box::from_raw(work)) };
    }
}
pub extern "win64" fn WaitForThreadpoolWorkCallbacks(work: *mut TpWork, cancel: i32) {
    if !work.is_null() {
        unsafe { &*work }.callbacks.wait(cancel != 0);
    }
}
pub extern "win64" fn GetCPInfo(_cp: u32, out: *mut u8) -> i32 {
    if out.is_null() {
        return 0;
    }
    unsafe {
        std::ptr::write_bytes(out, 0, 20);
        *(out as *mut u32) = 1; // MaxCharSize = 1
        *out.add(4) = b'?';
    }
    1
}

fn fill_win32_attr_data(meta: &std::fs::Metadata, out: *mut u8, len: usize) {
    if out.is_null() || len < 36 {
        return;
    }
    let attrs: u32 = if meta.is_dir() { 0x10 } else { 0x80 };
    let size = meta.len();
    let ft: u64 = 133_500_000_000_000_000;
    unsafe {
        std::ptr::write_bytes(out, 0, 36);
        *(out as *mut u32) = attrs;
        *(out.add(4) as *mut u64) = ft;
        *(out.add(12) as *mut u64) = ft;
        *(out.add(20) as *mut u64) = ft;
        *(out.add(28) as *mut u32) = (size >> 32) as u32;
        *(out.add(32) as *mut u32) = size as u32;
    }
}

pub extern "win64" fn GetFileAttributesA(path: *const c_char) -> u32 {
    if path.is_null() {
        return u32::MAX;
    }
    let raw = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    let resolved = resolve_xbox_path(&raw);
    match std::fs::metadata(&resolved) {
        Ok(m) => {
            if m.is_dir() {
                0x10
            } else {
                0x80
            }
        }
        Err(_) => u32::MAX,
    }
}
pub extern "win64" fn GetFileAttributesExW(path: *const u16, _level: u32, out: *mut u8) -> i32 {
    if path.is_null() || out.is_null() {
        return 0;
    }
    let resolved = resolve_xbox_path(&wide_to_string(path));
    match std::fs::metadata(&resolved) {
        Ok(m) => {
            fill_win32_attr_data(&m, out, 36);
            1
        }
        Err(_) => 0,
    }
}

struct FindState {
    entries: Vec<(String, std::fs::Metadata)>,
    idx: usize,
}
static FIND_HANDLES: OnceLock<Mutex<HashMap<isize, FindState>>> = OnceLock::new();
fn find_map() -> &'static Mutex<HashMap<isize, FindState>> {
    FIND_HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}
fn wildcard_match(pat: &str, name: &str) -> bool {
    let p = pat.to_ascii_lowercase();
    let n = name.to_ascii_lowercase();
    if p == "*" || p == "*.*" {
        return true;
    }
    if let Some(ext) = p.strip_prefix("*.") {
        return n.ends_with(&format!(".{ext}"));
    }
    p == n
}
fn write_find_data_w(name: &str, meta: &std::fs::Metadata, out: *mut u8) {
    if out.is_null() {
        return;
    }
    unsafe {
        std::ptr::write_bytes(out, 0, 592);
        fill_win32_attr_data(meta, out, 36);
        let wide: Vec<u16> = name.encode_utf16().take(259).chain([0]).collect();
        std::ptr::copy_nonoverlapping(wide.as_ptr(), out.add(44) as *mut u16, wide.len());
    }
}
pub extern "win64" fn FindFirstFileW(pattern: *const u16, out: *mut u8) -> isize {
    if pattern.is_null() || out.is_null() {
        return -1;
    }
    let raw = wide_to_string(pattern);
    let norm = raw.replace('\\', "/");
    let (dir_part, pat_part) = match norm.rfind('/') {
        Some(i) => (&norm[..=i], &norm[i + 1..]),
        None => ("./", norm.as_str()),
    };
    let dir_path = resolve_xbox_path(dir_part);
    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir_path) {
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().into_owned();
            if wildcard_match(pat_part, &fname) {
                if let Ok(m) = ent.metadata() {
                    entries.push((fname, m));
                }
            }
        }
    }
    if entries.is_empty() {
        return -1;
    }
    write_find_data_w(&entries[0].0, &entries[0].1, out);
    let h = NEXT_HANDLE.fetch_add(4, std::sync::atomic::Ordering::Relaxed);
    find_map()
        .lock()
        .unwrap()
        .insert(h, FindState { entries, idx: 1 });
    h
}
pub extern "win64" fn FindFirstFileExW(
    pattern: *const u16,
    _info_level: u32,
    out: *mut u8,
    _search_op: u32,
    _filter: *mut c_void,
    _flags: u32,
) -> isize {
    FindFirstFileW(pattern, out)
}
pub extern "win64" fn FindNextFileW(h: isize, out: *mut u8) -> i32 {
    let mut map = find_map().lock().unwrap();
    let Some(st) = map.get_mut(&h) else {
        return 0;
    };
    if st.idx >= st.entries.len() {
        return 0;
    }
    let (ref name, ref meta) = st.entries[st.idx];
    write_find_data_w(name, meta, out);
    st.idx += 1;
    1
}
pub extern "win64" fn FindClose(h: isize) -> i32 {
    find_map().lock().unwrap().remove(&h);
    1
}

pub extern "win64" fn RegisterClassExA(_wc: *const c_void) -> u16 {
    1
}
pub extern "win64" fn RegisterClassExW(_wc: *const c_void) -> u16 {
    1
}
pub extern "win64" fn CreateWindowExA(
    _ex: u32,
    _cls: *const c_char,
    _name: *const c_char,
    _style: u32,
    _x: i32,
    _y: i32,
    _w: i32,
    _h: i32,
    _parent: usize,
    _menu: usize,
    _inst: usize,
    _param: *const c_void,
) -> usize {
    0x10010
}
pub extern "win64" fn CreateWindowExW(
    _ex: u32,
    _cls: *const u16,
    _name: *const u16,
    _style: u32,
    _x: i32,
    _y: i32,
    _w: i32,
    _h: i32,
    _parent: usize,
    _menu: usize,
    _inst: usize,
    _param: *const c_void,
) -> usize {
    0x10010
}
pub extern "win64" fn ShowWindow(_hwnd: usize, _cmd: i32) -> i32 {
    1
}
pub extern "win64" fn GetClientRect(_hwnd: isize, rect: *mut [i32; 4]) -> i32 {
    if !rect.is_null() {
        unsafe {
            *rect = [0, 0, 1920, 1080];
        }
    }
    1
}
pub extern "win64" fn GetWindowRect(_hwnd: isize, rect: *mut [i32; 4]) -> i32 {
    if !rect.is_null() {
        unsafe {
            *rect = [0, 0, 1920, 1080];
        }
    }
    1
}
pub extern "win64" fn GetSystemMetrics(index: i32) -> i32 {
    match index {
        0 => 1920,
        1 => 1080,
        _ => 0,
    }
}
pub extern "win64" fn PeekMessageA(
    _msg: *mut c_void,
    _hwnd: usize,
    _min: u32,
    _max: u32,
    _rem: u32,
) -> i32 {
    0
}
pub extern "win64" fn PeekMessageW(
    _msg: *mut c_void,
    _hwnd: usize,
    _min: u32,
    _max: u32,
    _rem: u32,
) -> i32 {
    0
}
pub extern "win64" fn TranslateMessage(_msg: *const c_void) -> i32 {
    0
}
pub extern "win64" fn DispatchMessageA(_msg: *const c_void) -> isize {
    0
}
pub extern "win64" fn DispatchMessageW(_msg: *const c_void) -> isize {
    0
}
pub extern "win64" fn DefWindowProcA(_hwnd: usize, _msg: u32, _w: usize, _l: isize) -> isize {
    0
}
pub extern "win64" fn DefWindowProcW(_hwnd: usize, _msg: u32, _w: usize, _l: isize) -> isize {
    0
}

unsafe extern "win64" fn co_create_instance(
    rclsid: *const u32,
    _outer: *mut c_void,
    _ctx: u32,
    _riid: *const u32,
    out: *mut *mut c_void,
) -> i32 {
    if !rclsid.is_null() && unsafe { *rclsid } == 0xBCDE_0395 {
        return super::wasapi_linux::create_mmdevice_enumerator(out);
    }
    0x8000_4002_u32 as i32
}
pub(crate) fn module() -> HleModule {
    if let Err(error) = thread_spawner() {
        tracing::error!(%error, "failed to initialize the nice-zero Win32 thread spawner");
    }
    HleModule {
        name: "win32_linux",
        dlls: &[
            "api-ms-win-core-localization-l1-2-0.dll",
            "api-ms-win-core-heap-l2-1-0.dll",
            "api-ms-win-core-threadpool-l1-2-0.dll",
            "api-ms-win-core-memory-l1-1-2.dll",
            "api-ms-win-core-memory-l1-1-1.dll",
            "api-ms-win-core-memory-l1-1-0.dll",
            "api-ms-win-core-string-l1-1-0.dll",
            "api-ms-win-core-localization-l1-2-3.dll",
            "api-ms-win-core-processtopology-l1-1-0.dll",
            "api-ms-win-core-processthreads-l1-1-2.dll",
            "api-ms-win-core-processenvironment-l1-1-0.dll",
            "api-ms-win-core-sysinfo-l1-1-0.dll",
            "api-ms-win-core-sysinfo-l1-2-0.dll",
            "advapi32.dll",
            "bcrypt.dll",
            "user32.dll",
            "ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0.dll",
            "ext-ms-win-rtcore-ntuser-window-l1-1-0.dll",
            "ext-ms-win-rtcore-ntuser-message-ansi-l1-1-0.dll",
            "ext-ms-win-rtcore-ntuser-message-l1-1-0.dll",
            "api-ms-win-core-winrt-l1-1-0.dll",
            "api-ms-win-core-winrt-string-l1-1-0.dll",
            "api-ms-win-core-winrt-error-l1-1-0.dll",
            "api-ms-win-core-com-l1-1-0.dll",
            "api-ms-win-crt-locale-l1-1-0.dll",
            "api-ms-win-core-fibers-l1-1-0.dll",
            "api-ms-win-core-util-l1-1-0.dll",
            "api-ms-win-core-rtlsupport-l1-1-0.dll",
            "kernel32.dll",
            "api-ms-win-core-fibers-l1-1-0.dll",
            "api-ms-win-core-util-l1-1-0.dll",
            "api-ms-win-core-rtlsupport-l1-1-0.dll",
            "api-ms-win-crt-utility-l1-1-0.dll",
            "vcruntime140.dll",
            "winhttp.dll",
            "ws2_32.dll",
            "api-ms-win-crt-stdio-l1-1-0.dll",
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "api-ms-win-crt-math-l1-1-0.dll",
            "api-ms-win-crt-heap-l1-1-0.dll",
            "api-ms-win-core-synch-l1-1-0.dll",
            "api-ms-win-core-synch-l1-2-0.dll",
            "api-ms-win-core-synch-l1-2-1.dll",
            "api-ms-win-core-handle-l1-1-0.dll",
            "api-ms-win-core-file-l1-1-0.dll",
            "api-ms-win-core-file-l1-2-0.dll",
            "api-ms-win-core-file-l2-1-0.dll",
            "api-ms-win-core-processthreads-l1-1-0.dll",
        ],
        exports: vec![
            HleExport {
                name: "WaitOnAddress",
                address: WaitOnAddress as *const () as usize,
            },
            HleExport {
                name: "WakeByAddressSingle",
                address: WakeByAddressSingle as *const () as usize,
            },
            HleExport {
                name: "WakeByAddressAll",
                address: WakeByAddressAll as *const () as usize,
            },
            HleExport {
                name: "GetSystemMetrics",
                address: GetSystemMetrics as *const () as usize,
            },
            HleExport {
                name: "GetClientRect",
                address: GetClientRect as *const () as usize,
            },
            HleExport {
                name: "GetWindowRect",
                address: GetWindowRect as *const () as usize,
            },
            HleExport {
                name: "GetDesktopWindow",
                address: GetDesktopWindow as *const () as usize,
            },
            HleExport {
                name: "GetForegroundWindow",
                address: GetDesktopWindow as *const () as usize,
            },
            HleExport {
                name: "GetActiveWindow",
                address: GetDesktopWindow as *const () as usize,
            },
            HleExport {
                name: "MonitorFromWindow",
                address: MonitorFromWindow as *const () as usize,
            },
            HleExport {
                name: "GetMonitorInfoW",
                address: GetMonitorInfoW as *const () as usize,
            },
            HleExport {
                name: "GetMonitorInfoA",
                address: GetMonitorInfoA as *const () as usize,
            },
            HleExport {
                name: "RegisterClassExA",
                address: RegisterClassExA as *const () as usize,
            },
            HleExport {
                name: "RegisterClassExW",
                address: RegisterClassExW as *const () as usize,
            },
            HleExport {
                name: "CreateWindowExA",
                address: CreateWindowExA as *const () as usize,
            },
            HleExport {
                name: "CreateWindowExW",
                address: CreateWindowExW as *const () as usize,
            },
            HleExport {
                name: "ShowWindow",
                address: ShowWindow as *const () as usize,
            },
            HleExport {
                name: "PeekMessageA",
                address: PeekMessageA as *const () as usize,
            },
            HleExport {
                name: "PeekMessageW",
                address: PeekMessageW as *const () as usize,
            },
            HleExport {
                name: "TranslateMessage",
                address: TranslateMessage as *const () as usize,
            },
            HleExport {
                name: "DispatchMessageA",
                address: DispatchMessageA as *const () as usize,
            },
            HleExport {
                name: "DispatchMessageW",
                address: DispatchMessageW as *const () as usize,
            },
            HleExport {
                name: "DefWindowProcA",
                address: DefWindowProcA as *const () as usize,
            },
            HleExport {
                name: "DefWindowProcW",
                address: DefWindowProcW as *const () as usize,
            },
            HleExport {
                name: "GetFileAttributesA",
                address: GetFileAttributesA as *const () as usize,
            },
            HleExport {
                name: "GetFileAttributesExW",
                address: GetFileAttributesExW as *const () as usize,
            },
            HleExport {
                name: "FindFirstFileW",
                address: FindFirstFileW as *const () as usize,
            },
            HleExport {
                name: "FindFirstFileExW",
                address: FindFirstFileExW as *const () as usize,
            },
            HleExport {
                name: "FindNextFileW",
                address: FindNextFileW as *const () as usize,
            },
            HleExport {
                name: "FindClose",
                address: FindClose as *const () as usize,
            },
            HleExport {
                name: "InitOnceExecuteOnce",
                address: InitOnceExecuteOnce as *const () as usize,
            },
            HleExport {
                name: "WaitForSingleObjectEx",
                address: WaitForSingleObjectEx as *const () as usize,
            },
            HleExport {
                name: "TryAcquireSRWLockExclusive",
                address: TryAcquireSRWLockExclusive as *const () as usize,
            },
            HleExport {
                name: "TryEnterCriticalSection",
                address: TryEnterCriticalSection as *const () as usize,
            },
            HleExport {
                name: "SwitchToThread",
                address: SwitchToThread as *const () as usize,
            },
            HleExport {
                name: "LocalFree",
                address: LocalFree as *const () as usize,
            },
            HleExport {
                name: "CreateThreadpoolWork",
                address: CreateThreadpoolWork as *const () as usize,
            },
            HleExport {
                name: "SubmitThreadpoolWork",
                address: SubmitThreadpoolWork as *const () as usize,
            },
            HleExport {
                name: "CloseThreadpoolWork",
                address: CloseThreadpoolWork as *const () as usize,
            },
            HleExport {
                name: "CreateThreadpoolTimer",
                address: CreateThreadpoolTimer as *const () as usize,
            },
            HleExport {
                name: "SetThreadpoolTimer",
                address: SetThreadpoolTimer as *const () as usize,
            },
            HleExport {
                name: "CloseThreadpoolTimer",
                address: CloseThreadpoolTimer as *const () as usize,
            },
            HleExport {
                name: "WaitForThreadpoolTimerCallbacks",
                address: WaitForThreadpoolTimerCallbacks as *const () as usize,
            },
            HleExport {
                name: "CallbackMayRunLong",
                address: CallbackMayRunLong as *const () as usize,
            },
            HleExport {
                name: "WaitForThreadpoolWorkCallbacks",
                address: WaitForThreadpoolWorkCallbacks as *const () as usize,
            },
            HleExport {
                name: "CreateThreadpoolWait",
                address: CreateThreadpoolWait as *const () as usize,
            },
            HleExport {
                name: "SetThreadpoolWait",
                address: SetThreadpoolWait as *const () as usize,
            },
            HleExport {
                name: "CloseThreadpoolWait",
                address: CloseThreadpoolWait as *const () as usize,
            },
            HleExport {
                name: "WaitForThreadpoolWaitCallbacks",
                address: WaitForThreadpoolWaitCallbacks as *const () as usize,
            },
            HleExport {
                name: "RegisterWaitForSingleObject",
                address: RegisterWaitForSingleObject as *const () as usize,
            },
            HleExport {
                name: "CreateFile2",
                address: CreateFile2 as *const () as usize,
            },
            HleExport {
                name: "GetFileTime",
                address: GetFileTime as *const () as usize,
            },
            HleExport {
                name: "FileTimeToLocalFileTime",
                address: FileTimeToLocalFileTime as *const () as usize,
            },
            HleExport {
                name: "GetCPInfo",
                address: GetCPInfo as *const () as usize,
            },
            HleExport {
                name: "VirtualAlloc",
                address: VirtualAlloc as *const () as usize,
            },
            HleExport {
                name: "VirtualFree",
                address: VirtualFree as *const () as usize,
            },
            HleExport {
                name: "VirtualProtect",
                address: VirtualProtect as *const () as usize,
            },
            HleExport {
                name: "VirtualQueryEx",
                address: VirtualQueryEx as *const () as usize,
            },
            HleExport {
                name: "VirtualQuery",
                address: VirtualQueryEx as *const () as usize,
            },
            HleExport {
                name: "GetLogicalDrives",
                address: GetLogicalDrives as *const () as usize,
            },
            HleExport {
                name: "GetDriveTypeW",
                address: GetDriveTypeW as *const () as usize,
            },
            HleExport {
                name: "GetDriveTypeA",
                address: GetDriveTypeA as *const () as usize,
            },
            HleExport {
                name: "GetVolumeInformationW",
                address: GetVolumeInformationW as *const () as usize,
            },
            HleExport {
                name: "_wfopen",
                address: c_wfopen as *const () as usize,
            },
            HleExport {
                name: "fopen",
                address: c_fopen as *const () as usize,
            },
            HleExport {
                name: "strrchr",
                address: c_strrchr as *const () as usize,
            },
            HleExport {
                name: "GetLocalTime",
                address: GetLocalTime as *const () as usize,
            },
            HleExport {
                name: "#57",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "MultiByteToWideChar",
                address: MultiByteToWideChar as *const () as usize,
            },
            HleExport {
                name: "WideCharToMultiByte",
                address: WideCharToMultiByte as *const () as usize,
            },
            HleExport {
                name: "wcslen",
                address: c_wcslen as *const () as usize,
            },
            HleExport {
                name: "strchr",
                address: c_strchr as *const () as usize,
            },
            HleExport {
                name: "strtok_s",
                address: c_strtok_s as *const () as usize,
            },
            HleExport {
                name: "GetUserDefaultGeoName",
                address: GetUserDefaultGeoName as *const () as usize,
            },
            HleExport {
                name: "GetThreadGroupAffinity",
                address: GetThreadGroupAffinity as *const () as usize,
            },
            HleExport {
                name: "SetThreadGroupAffinity",
                address: SetThreadGroupAffinity as *const () as usize,
            },
            HleExport {
                name: "OpenThread",
                address: new_sync_handle as *const () as usize,
            },
            HleExport {
                name: "SetProcessPriorityBoost",
                address: sync_true as *const () as usize,
            },
            HleExport {
                name: "GetSystemTimePreciseAsFileTime",
                address: super::ucrt_linux::GetSystemTimeAsFileTime as *const () as usize,
            },
            HleExport {
                name: "_get_narrow_winmain_command_line",
                address: get_narrow_winmain_command_line as *const () as usize,
            },
            HleExport {
                name: "_register_thread_local_exe_atexit_callback",
                address: ro_void as *const () as usize,
            },
            HleExport {
                name: "GetStartupInfoW",
                address: GetStartupInfoW as *const () as usize,
            },
            HleExport {
                name: "CreateMutexA",
                address: CreateMutexA as *const () as usize,
            },
            HleExport {
                name: "_time64",
                address: c_time64 as *const () as usize,
            },
            HleExport {
                name: "rand_s",
                address: c_rand_s as *const () as usize,
            },
            HleExport {
                name: "_strnicmp",
                address: c_strnicmp as *const () as usize,
            },
            HleExport {
                name: "exp2f",
                address: c_exp2f as *const () as usize,
            },
            HleExport {
                name: "log10f",
                address: c_log10f as *const () as usize,
            },
            HleExport {
                name: "powf",
                address: c_powf as *const () as usize,
            },
            HleExport {
                name: "#115",
                address: wsa_startup as *const () as usize,
            },
            HleExport {
                name: "#116",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "#111",
                address: wsa_err as *const () as usize,
            },
            HleExport {
                name: "#3",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "#4",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "#23",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "GetCommandLineA",
                address: GetCommandLineA as *const () as usize,
            },
            HleExport {
                name: "GetCommandLineW",
                address: GetCommandLineW as *const () as usize,
            },
            HleExport {
                name: "GetEnvironmentStringsW",
                address: GetEnvironmentStringsW as *const () as usize,
            },
            HleExport {
                name: "FreeEnvironmentStringsW",
                address: FreeEnvironmentStringsW as *const () as usize,
            },
            HleExport {
                name: "tanf",
                address: c_tanf as *const () as usize,
            },
            HleExport {
                name: "sinf",
                address: c_sinf as *const () as usize,
            },
            HleExport {
                name: "cosf",
                address: c_cosf as *const () as usize,
            },
            HleExport {
                name: "sqrtf",
                address: c_sqrtf as *const () as usize,
            },
            HleExport {
                name: "atan2f",
                address: c_atan2f as *const () as usize,
            },
            HleExport {
                name: "acosf",
                address: c_acosf as *const () as usize,
            },
            HleExport {
                name: "asinf",
                address: c_asinf as *const () as usize,
            },
            HleExport {
                name: "expf",
                address: c_expf as *const () as usize,
            },
            HleExport {
                name: "fmodf",
                address: c_fmodf as *const () as usize,
            },
            HleExport {
                name: "GetLogicalProcessorInformation",
                address: GetLogicalProcessorInformation as *const () as usize,
            },
            HleExport {
                name: "GetSystemInfo",
                address: GetSystemInfo as *const () as usize,
            },
            HleExport {
                name: "GetNativeSystemInfo",
                address: GetSystemInfo as *const () as usize,
            },
            HleExport {
                name: "GlobalMemoryStatusEx",
                address: GlobalMemoryStatusEx as *const () as usize,
            },
            HleExport {
                name: "CreateSemaphoreW",
                address: CreateSemaphoreW as *const () as usize,
            },
            HleExport {
                name: "CreateSemaphoreA",
                address: CreateSemaphoreA as *const () as usize,
            },
            HleExport {
                name: "CreateSemaphoreExW",
                address: CreateSemaphoreExW as *const () as usize,
            },
            HleExport {
                name: "OpenSemaphoreW",
                address: OpenSemaphoreW as *const () as usize,
            },
            HleExport {
                name: "ReleaseSemaphore",
                address: ReleaseSemaphore as *const () as usize,
            },
            HleExport {
                name: "CreateMutexW",
                address: CreateMutexW as *const () as usize,
            },
            HleExport {
                name: "CreateMutexExW",
                address: CreateMutexExW as *const () as usize,
            },
            HleExport {
                name: "OpenMutexW",
                address: OpenMutexW as *const () as usize,
            },
            HleExport {
                name: "ReleaseMutex",
                address: ReleaseMutex as *const () as usize,
            },
            HleExport {
                name: "OpenEventW",
                address: OpenEventW as *const () as usize,
            },
            HleExport {
                name: "OpenEventA",
                address: OpenEventA as *const () as usize,
            },
            HleExport {
                name: "RegOpenKeyW",
                address: reg_not_found as *const () as usize,
            },
            HleExport {
                name: "RegOpenKeyA",
                address: reg_not_found as *const () as usize,
            },
            HleExport {
                name: "RegOpenKeyExW",
                address: reg_not_found as *const () as usize,
            },
            HleExport {
                name: "RegOpenKeyExA",
                address: reg_not_found as *const () as usize,
            },
            HleExport {
                name: "RegQueryValueExW",
                address: reg_not_found as *const () as usize,
            },
            HleExport {
                name: "RegQueryValueExA",
                address: reg_not_found as *const () as usize,
            },
            HleExport {
                name: "RegCloseKey",
                address: reg_ok as *const () as usize,
            },
            HleExport {
                name: "CryptAcquireContextW",
                address: reg_ok as *const () as usize,
            },
            HleExport {
                name: "CryptReleaseContext",
                address: reg_ok as *const () as usize,
            },
            HleExport {
                name: "CryptGenRandom",
                address: crypt_gen_random as *const () as usize,
            },
            HleExport {
                name: "BCryptGenRandom",
                address: reg_ok as *const () as usize,
            },
            HleExport {
                name: "GetUserNameW",
                address: get_user_name_w as *const () as usize,
            },
            HleExport {
                name: "RoInitialize",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "RoUninitialize",
                address: ro_void as *const () as usize,
            },
            HleExport {
                name: "RoGetActivationFactory",
                address: ro_nointerface as *const () as usize,
            },
            HleExport {
                name: "RoActivateInstance",
                address: ro_nointerface as *const () as usize,
            },
            HleExport {
                name: "RoRegisterActivationFactories",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "RoRevokeActivationFactories",
                address: ro_void as *const () as usize,
            },
            HleExport {
                name: "RoGetApartmentIdentifier",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "RoRegisterForApartmentShutdown",
                address: ro_nointerface as *const () as usize,
            },
            HleExport {
                name: "WindowsCreateStringReference",
                address: win_create_string_ref as *const () as usize,
            },
            HleExport {
                name: "WindowsCreateString",
                address: win_create_string as *const () as usize,
            },
            HleExport {
                name: "WindowsDeleteString",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "WindowsGetStringRawBuffer",
                address: win_get_string_raw as *const () as usize,
            },
            HleExport {
                name: "WindowsIsStringEmpty",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "WindowsStringHasEmbeddedNull",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "WindowsCompareStringOrdinal",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "WindowsDuplicateString",
                address: win_create_string as *const () as usize,
            },
            HleExport {
                name: "RoOriginateError",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "RoOriginateErrorW",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "RoTransformError",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "SetRestrictedErrorInfo",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "CoInitializeEx",
                address: ro_ok as *const () as usize,
            },
            HleExport {
                name: "CoUninitialize",
                address: ro_void as *const () as usize,
            },
            HleExport {
                name: "CoCreateInstance",
                address: co_create_instance as *const () as usize,
            },
            HleExport {
                name: "CoCreateFreeThreadedMarshaler",
                address: ro_nointerface as *const () as usize,
            },
            HleExport {
                name: "CoTaskMemAlloc",
                address: co_task_mem_alloc as *const () as usize,
            },
            HleExport {
                name: "CoTaskMemRealloc",
                address: co_task_mem_realloc as *const () as usize,
            },
            HleExport {
                name: "CoTaskMemFree",
                address: co_task_mem_free as *const () as usize,
            },
            HleExport {
                name: "__p__commode",
                address: p_commode as *const () as usize,
            },
            HleExport {
                name: "__p__fmode",
                address: p_fmode as *const () as usize,
            },
            HleExport {
                name: "_set_app_type",
                address: set_app_type as *const () as usize,
            },
            HleExport {
                name: "_set_fmode",
                address: set_fmode as *const () as usize,
            },
            HleExport {
                name: "__p___argc",
                address: p_argc as *const () as usize,
            },
            HleExport {
                name: "__p___argv",
                address: p_argv as *const () as usize,
            },
            HleExport {
                name: "_get_initial_narrow_environment",
                address: get_initial_narrow_environment as *const () as usize,
            },
            HleExport {
                name: "_configthreadlocale",
                address: configthreadlocale as *const () as usize,
            },
            HleExport {
                name: "__pctype_func",
                address: pctype_func as *const () as usize,
            },
            HleExport {
                name: "___lc_codepage_func",
                address: lc_codepage_func as *const () as usize,
            },
            HleExport {
                name: "___lc_collate_cp_func",
                address: lc_collate_cp_func as *const () as usize,
            },
            HleExport {
                name: "___lc_locale_name_func",
                address: lc_locale_name_func as *const () as usize,
            },
            HleExport {
                name: "___mb_cur_max_func",
                address: mb_cur_max_func as *const () as usize,
            },
            HleExport {
                name: "setlocale",
                address: c_setlocale as *const () as usize,
            },
            HleExport {
                name: "localeconv",
                address: c_localeconv as *const () as usize,
            },
            HleExport {
                name: "_lock_locales",
                address: lock_locales as *const () as usize,
            },
            HleExport {
                name: "_unlock_locales",
                address: unlock_locales as *const () as usize,
            },
            HleExport {
                name: "FlsAlloc",
                address: FlsAlloc as *const () as usize,
            },
            HleExport {
                name: "FlsGetValue",
                address: FlsGetValue as *const () as usize,
            },
            HleExport {
                name: "FlsSetValue",
                address: FlsSetValue as *const () as usize,
            },
            HleExport {
                name: "FlsFree",
                address: FlsFree as *const () as usize,
            },
            HleExport {
                name: "EncodePointer",
                address: EncodePointer as *const () as usize,
            },
            HleExport {
                name: "DecodePointer",
                address: DecodePointer as *const () as usize,
            },
            HleExport {
                name: "RtlPcToFileHeader",
                address: RtlPcToFileHeader as *const () as usize,
            },
            HleExport {
                name: "RtlUnwindEx",
                address: RtlUnwindEx as *const () as usize,
            },
            HleExport {
                name: "CreateFileW",
                address: CreateFileW as *const () as usize,
            },
            HleExport {
                name: "CreateFileA",
                address: CreateFileA as *const () as usize,
            },
            HleExport {
                name: "ReadFile",
                address: ReadFile as *const () as usize,
            },
            HleExport {
                name: "GetOverlappedResult",
                address: GetOverlappedResult as *const () as usize,
            },
            HleExport {
                name: "WriteFile",
                address: WriteFile as *const () as usize,
            },
            HleExport {
                name: "SetFilePointerEx",
                address: SetFilePointerEx as *const () as usize,
            },
            HleExport {
                name: "GetFileSizeEx",
                address: GetFileSizeEx as *const () as usize,
            },
            HleExport {
                name: "CloseHandle",
                address: CloseHandle as *const () as usize,
            },
            HleExport {
                name: "GetFileAttributesW",
                address: GetFileAttributesW as *const () as usize,
            },
            HleExport {
                name: "CreateDirectoryW",
                address: CreateDirectoryW as *const () as usize,
            },
            HleExport {
                name: "Sleep",
                address: Sleep as *const () as usize,
            },
            HleExport {
                name: "RaiseException",
                address: RaiseException as *const () as usize,
            },
            HleExport {
                name: "RtlRaiseException",
                address: RaiseException as *const () as usize,
            },
            HleExport {
                name: "InitializeConditionVariable",
                address: InitializeConditionVariable as *const () as usize,
            },
            HleExport {
                name: "WakeAllConditionVariable",
                address: WakeAllConditionVariable as *const () as usize,
            },
            HleExport {
                name: "SleepConditionVariableCS",
                address: SleepConditionVariableCS as *const () as usize,
            },
            HleExport {
                name: "WakeConditionVariable",
                address: WakeConditionVariable as *const () as usize,
            },
            HleExport {
                name: "SleepConditionVariableSRW",
                address: SleepConditionVariableSRW as *const () as usize,
            },
            HleExport {
                name: "CreateEventW",
                address: CreateEventW as *const () as usize,
            },
            HleExport {
                name: "CreateEventA",
                address: CreateEventA as *const () as usize,
            },
            HleExport {
                name: "CreateEventExW",
                address: CreateEventExW as *const () as usize,
            },
            HleExport {
                name: "CreateEventExA",
                address: CreateEventExA as *const () as usize,
            },
            HleExport {
                name: "SetEvent",
                address: SetEvent as *const () as usize,
            },
            HleExport {
                name: "ResetEvent",
                address: ResetEvent as *const () as usize,
            },
            HleExport {
                name: "WaitForSingleObject",
                address: WaitForSingleObject as *const () as usize,
            },
            HleExport {
                name: "WaitForMultipleObjects",
                address: WaitForMultipleObjects as *const () as usize,
            },
            HleExport {
                name: "TlsAlloc",
                address: TlsAlloc as *const () as usize,
            },
            HleExport {
                name: "TlsGetValue",
                address: TlsGetValue as *const () as usize,
            },
            HleExport {
                name: "TlsSetValue",
                address: TlsSetValue as *const () as usize,
            },
            HleExport {
                name: "TlsFree",
                address: TlsFree as *const () as usize,
            },
            HleExport {
                name: "CreateThread",
                address: CreateThread as *const () as usize,
            },
            HleExport {
                name: "ResumeThread",
                address: ResumeThread as *const () as usize,
            },
            HleExport {
                name: "SuspendThread",
                address: SuspendThread as *const () as usize,
            },
            HleExport {
                name: "pow",
                address: c_pow as *const () as usize,
            },
            HleExport {
                name: "fseek",
                address: c_fseek as *const () as usize,
            },
            HleExport {
                name: "__current_exception",
                address: current_exception as *const () as usize,
            },
            HleExport {
                name: "__current_exception_context",
                address: current_exception_context as *const () as usize,
            },
            HleExport {
                name: "__std_terminate",
                address: std_terminate as *const () as usize,
            },
            HleExport {
                name: "__std_exception_copy",
                address: std_exception_copy as *const () as usize,
            },
            HleExport {
                name: "__std_exception_destroy",
                address: std_exception_destroy as *const () as usize,
            },
            HleExport {
                name: "__std_type_info_compare",
                address: std_type_info_compare as *const () as usize,
            },
            HleExport {
                name: "_CxxThrowException",
                address: cxx_throw_exception as *const () as usize,
            },
            HleExport {
                name: "__CxxFrameHandler3",
                address: cxx_frame_handler3 as *const () as usize,
            },
            HleExport {
                name: "__RTDynamicCast",
                address: rt_dynamic_cast as *const () as usize,
            },
            HleExport {
                name: "_purecall",
                address: purecall as *const () as usize,
            },
            HleExport {
                name: "memchr",
                address: c_memchr as *const () as usize,
            },
            HleExport {
                name: "wcsrchr",
                address: c_wcsrchr as *const () as usize,
            },
            HleExport {
                name: "_crt_atexit",
                address: crt_atexit as *const () as usize,
            },
            HleExport {
                name: "_invalid_parameter_noinfo",
                address: invalid_parameter_noinfo as *const () as usize,
            },
            HleExport {
                name: "_callnewh",
                address: callnewh as *const () as usize,
            },
            HleExport {
                name: "WinHttpOpen",
                address: winhttp_open as *const () as usize,
            },
            HleExport {
                name: "WinHttpConnect",
                address: winhttp_connect as *const () as usize,
            },
            HleExport {
                name: "WinHttpOpenRequest",
                address: winhttp_connect as *const () as usize,
            },
            HleExport {
                name: "WinHttpSendRequest",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "WinHttpReceiveResponse",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "WinHttpQueryHeaders",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "WinHttpQueryDataAvailable",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "WinHttpReadData",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "WinHttpWriteData",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "WinHttpSetOption",
                address: winhttp_one as *const () as usize,
            },
            HleExport {
                name: "WinHttpSetTimeouts",
                address: winhttp_one as *const () as usize,
            },
            HleExport {
                name: "WinHttpSetStatusCallback",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "WinHttpAddRequestHeaders",
                address: winhttp_one as *const () as usize,
            },
            HleExport {
                name: "WinHttpCloseHandle",
                address: winhttp_one as *const () as usize,
            },
            HleExport {
                name: "WSAStartup",
                address: wsa_startup as *const () as usize,
            },
            HleExport {
                name: "WSACleanup",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "WSAGetLastError",
                address: wsa_err as *const () as usize,
            },
            HleExport {
                name: "socket",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "closesocket",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "connect",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "send",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "recv",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "sendto",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "recvfrom",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "bind",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "listen",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "accept",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "select",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "ioctlsocket",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "setsockopt",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "getsockopt",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "getaddrinfo",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "freeaddrinfo",
                address: winhttp_zero as *const () as usize,
            },
        ],
    }
}

#[repr(C)]
pub struct FileTime {
    pub lo: u32,
    pub hi: u32,
}
pub extern "win64" fn GetFileTime(
    _h: isize,
    c: *mut FileTime,
    a: *mut FileTime,
    w: *mut FileTime,
) -> i32 {
    let ft = FileTime {
        lo: 0x80000000,
        hi: 0x01db0000,
    };
    unsafe {
        if !c.is_null() {
            *c = FileTime { ..ft };
        }
        if !a.is_null() {
            *a = FileTime { ..ft };
        }
        if !w.is_null() {
            *w = ft;
        }
    }
    1
}
pub extern "win64" fn FileTimeToLocalFileTime(src: *const FileTime, dst: *mut FileTime) -> i32 {
    if !src.is_null() && !dst.is_null() {
        unsafe {
            *dst = FileTime {
                lo: (*src).lo,
                hi: (*src).hi,
            };
        }
    }
    1
}
#[repr(C)]
pub struct CreateFile2Ext {
    pub sz: u32,
    pub attr: u32,
    pub flags: u32,
    pub qos: u32,
    pub sec: *mut c_void,
    pub tmpl: isize,
}
pub extern "win64" fn CreateFile2(
    name: *const u16,
    access: u32,
    share: u32,
    disp: u32,
    ext: *const CreateFile2Ext,
) -> isize {
    let (fl, tmpl) = unsafe { ext.as_ref() }
        .map(|e| (e.attr | e.flags, e.tmpl))
        .unwrap_or((0, 0));
    CreateFileW(name, access, share, std::ptr::null_mut(), disp, fl, tmpl)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};

    struct ThreadGate {
        started: Sender<()>,
        release: Receiver<()>,
    }

    static WORK_CALLBACK_FINISHED: AtomicBool = AtomicBool::new(false);

    #[test]
    fn windows_thread_priorities_map_across_linux_nice_range() {
        let cases = [(-15, 19), (-1, 15), (0, 13), (1, 12), (2, 10), (15, 0)];
        for (priority, nice) in cases {
            assert_eq!(linux_nice_for_priority(priority), nice);
        }
        assert_eq!(linux_nice_for_priority(16), 0);
        assert_eq!(linux_nice_for_priority(-20), 19);
        assert_eq!(linux_policy_for_priority(-15), libc::SCHED_IDLE);
        assert_eq!(linux_policy_for_priority(-10), libc::SCHED_BATCH);
        assert_eq!(linux_policy_for_priority(-9), libc::SCHED_OTHER);
    }

    #[test]
    fn suspended_new_threads_apply_requested_priority_before_running() {
        let (sender, receiver) = mpsc::channel::<i32>();
        let handle = CreateThread(
            std::ptr::null_mut(),
            0,
            report_thread_nice as usize,
            Box::into_raw(Box::new(sender)) as usize,
            0x4,
            std::ptr::null_mut(),
        );
        assert_ne!(handle, 0);
        assert_eq!(set_thread_priority(handle as *mut c_void, 1), 1);
        assert_eq!(ResumeThread(handle), 1);
        assert_eq!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            linux_nice_for_priority(1)
        );
        assert_eq!(WaitForSingleObject(handle, u32::MAX), 0);
    }

    #[test]
    fn lowered_parent_spawns_time_critical_thread_at_nice_zero() {
        thread_spawner().expect("initialize the nice-zero thread spawner");

        std::thread::spawn(|| {
            let parent_tid = unsafe { libc::syscall(libc::SYS_gettid) as libc::id_t };
            let parent_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, parent_tid) };
            if parent_nice < 12 {
                assert_eq!(
                    unsafe { libc::setpriority(libc::PRIO_PROCESS, parent_tid, 12) },
                    0,
                    "lower test parent priority"
                );
            }
            let parent_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, parent_tid) };
            assert!(parent_nice > 0);
            assert_eq!(set_thread_priority((-2isize) as *mut c_void, 15), 1);
            assert_eq!(
                unsafe { libc::getpriority(libc::PRIO_PROCESS, parent_tid) },
                parent_nice
            );

            let (sender, receiver) = mpsc::channel::<i32>();
            let handle = CreateThread(
                std::ptr::null_mut(),
                0,
                report_thread_nice as usize,
                Box::into_raw(Box::new(sender)) as usize,
                0x4,
                std::ptr::null_mut(),
            );
            assert_ne!(handle, 0);
            let priority_result = set_thread_priority(handle as *mut c_void, 15);
            assert_eq!(ResumeThread(handle), 1);
            let child_nice = receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert_eq!(WaitForSingleObject(handle, u32::MAX), 0);

            assert_eq!(priority_result, 1);
            assert_eq!(child_nice, 0);
        })
        .join()
        .expect("lower-priority parent thread test");
    }

    unsafe extern "win64" fn gated_thread(param: usize) -> u32 {
        let gate = unsafe { Box::from_raw(param as *mut ThreadGate) };
        gate.started.send(()).unwrap();
        gate.release.recv().unwrap();
        0
    }

    unsafe extern "win64" fn report_thread_nice(param: usize) -> u32 {
        let sender = unsafe { Box::from_raw(param as *mut Sender<i32>) };
        let tid = unsafe { libc::syscall(libc::SYS_gettid) as u32 };
        let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) };
        sender.send(nice).unwrap();
        0
    }

    unsafe extern "win64" fn slow_work_callback(
        _instance: *mut c_void,
        _context: *mut c_void,
        _work: *mut c_void,
    ) {
        std::thread::sleep(std::time::Duration::from_millis(50));
        WORK_CALLBACK_FINISHED.store(true, Ordering::Release);
    }

    #[test]
    fn wait_for_threadpool_work_callbacks_waits_for_completion() {
        WORK_CALLBACK_FINISHED.store(false, Ordering::Release);
        let work = CreateThreadpoolWork(
            Some(slow_work_callback),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        SubmitThreadpoolWork(work);
        WaitForThreadpoolWorkCallbacks(work, 0);
        assert!(WORK_CALLBACK_FINISHED.load(Ordering::Acquire));
        CloseThreadpoolWork(work);
    }

    #[test]
    fn thread_handles_wait_for_thread_completion() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let param = Box::into_raw(Box::new(ThreadGate {
            started: started_tx,
            release: release_rx,
        })) as usize;
        let handle = CreateThread(
            std::ptr::null_mut(),
            0,
            gated_thread as usize,
            param,
            0,
            std::ptr::null_mut(),
        );
        assert_ne!(handle, 0);

        assert!(
            started_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok()
        );
        assert_eq!(SuspendThread(handle), u32::MAX);
        assert_eq!(super::super::ucrt_linux::GetLastError(), 50);
        assert_eq!(WaitForSingleObject(handle, 0), 0x102);
        let handles = [handle];
        assert_eq!(WaitForMultipleObjects(1, handles.as_ptr(), 0, 0), 0x102);

        release_tx.send(()).unwrap();
        assert_eq!(WaitForSingleObject(handle, u32::MAX), 0);
        assert_eq!(WaitForMultipleObjects(1, handles.as_ptr(), 1, u32::MAX), 0);
    }

    #[test]
    fn unknown_wait_handles_fail_instead_of_signaling() {
        let handle = isize::MIN + 0x1234;
        assert_eq!(WaitForSingleObject(handle, u32::MAX), u32::MAX);
        assert_eq!(super::super::ucrt_linux::GetLastError(), 6);

        let handles = [handle];
        assert_eq!(
            WaitForMultipleObjects(1, handles.as_ptr(), 0, u32::MAX),
            u32::MAX
        );
    }

    #[test]
    fn unknown_thread_handles_fail_explicitly() {
        let handle = isize::MIN + 0x5678;
        assert_eq!(SuspendThread(handle), u32::MAX);
        assert_eq!(super::super::ucrt_linux::GetLastError(), 6);
        assert_eq!(ResumeThread(handle), u32::MAX);
        assert_eq!(super::super::ucrt_linux::GetLastError(), 6);
    }
}
