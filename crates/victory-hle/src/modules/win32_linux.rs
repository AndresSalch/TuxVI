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

fn file_time_from_system(time: std::time::SystemTime) -> u64 {
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    time.duration_since(std::time::UNIX_EPOCH)
        .map(|d| {
            EPOCH_DIFF.saturating_add(
                d.as_secs().saturating_mul(10_000_000) + u64::from(d.subsec_nanos() / 100),
            )
        })
        .unwrap_or_else(|e| {
            EPOCH_DIFF.saturating_sub(e.duration().as_secs().saturating_mul(10_000_000))
        })
}

fn write_filetime(out: *mut u8, value: u64) {
    unsafe {
        out.cast::<u64>().write_unaligned(value);
    }
}

pub extern "win64" fn GetDiskFreeSpaceExW(
    path: *const u16,
    available: *mut u64,
    total: *mut u64,
    free: *mut u64,
) -> i32 {
    let path = resolve_xbox_path(&wide_to_string(path));
    let Ok(path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
        return 0;
    };
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return 0;
    }
    let stats = unsafe { stats.assume_init() };
    let block = stats.f_frsize as u64;
    let avail_bytes = (stats.f_bavail as u64).saturating_mul(block);
    let free_bytes = (stats.f_bfree as u64).saturating_mul(block);
    let total_bytes = (stats.f_blocks as u64).saturating_mul(block);
    unsafe {
        if !available.is_null() {
            *available = avail_bytes;
        }
        if !total.is_null() {
            *total = total_bytes;
        }
        if !free.is_null() {
            *free = free_bytes;
        }
    }
    1
}

pub extern "win64" fn GetFileInformationByHandle(handle: isize, output: *mut u8) -> i32 {
    if output.is_null() {
        return 0;
    }
    let map = handles().lock().unwrap_or_else(|e| e.into_inner());
    let Some(file) = map.get(&handle) else {
        return 0;
    };
    let Ok(meta) = file.metadata() else {
        return 0;
    };
    let created = meta
        .created()
        .or_else(|_| meta.modified())
        .unwrap_or(std::time::UNIX_EPOCH);
    let accessed = meta.accessed().unwrap_or(std::time::UNIX_EPOCH);
    let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
    let attrs = if meta.is_dir() { 0x10u32 } else { 0x80u32 };
    let size = meta.len();
    unsafe {
        std::ptr::write_bytes(output, 0, 52);
        output.cast::<u32>().write_unaligned(attrs);
        write_filetime(output.add(4), file_time_from_system(created));
        write_filetime(output.add(12), file_time_from_system(accessed));
        write_filetime(output.add(20), file_time_from_system(modified));
        output.add(28).cast::<u32>().write_unaligned(0);
        output
            .add(32)
            .cast::<u32>()
            .write_unaligned((size >> 32) as u32);
        output.add(36).cast::<u32>().write_unaligned(size as u32);
        output.add(40).cast::<u32>().write_unaligned(1);
    }
    1
}

pub extern "win64" fn SetEndOfFile(handle: isize) -> i32 {
    let mut map = handles().lock().unwrap_or_else(|e| e.into_inner());
    let Some(file) = map.get_mut(&handle) else {
        return 0;
    };
    let Ok(position) = file.stream_position() else {
        return 0;
    };
    i32::from(file.set_len(position).is_ok())
}

pub extern "win64" fn SetFileAttributesW(name: *const u16, attrs: u32) -> i32 {
    let path = resolve_xbox_path(&wide_to_string(name));
    let Ok(metadata) = std::fs::metadata(&path) else {
        return 0;
    };
    let mut permissions = metadata.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = permissions.mode();
        permissions.set_mode(if attrs & 1 != 0 {
            mode & !0o222
        } else {
            mode | 0o200
        });
    }
    std::fs::set_permissions(path, permissions).map_or(0, |_| 1)
}

pub extern "win64" fn SetFileTime(
    handle: isize,
    _creation: *const FileTime,
    access: *const FileTime,
    write: *const FileTime,
) -> i32 {
    use std::os::fd::AsRawFd;
    let map = handles().lock().unwrap_or_else(|e| e.into_inner());
    let Some(file) = map.get(&handle) else {
        return 0;
    };
    let metadata = match file.metadata() {
        Ok(m) => m,
        Err(_) => return 0,
    };
    fn to_timespec(value: *const FileTime, fallback: std::time::SystemTime) -> libc::timespec {
        const EPOCH_DIFF: i128 = 116_444_736_000_000_000;
        let ticks = if value.is_null() {
            file_time_from_system(fallback) as i128
        } else {
            (unsafe { ((*value).hi as u64) << 32 | (*value).lo as u64 }) as i128
        };
        let unix_100ns = ticks - EPOCH_DIFF;
        let secs = unix_100ns.div_euclid(10_000_000);
        let nanos = unix_100ns.rem_euclid(10_000_000) * 100;
        libc::timespec {
            tv_sec: secs as libc::time_t,
            tv_nsec: nanos as libc::c_long,
        }
    }
    let access_time = to_timespec(access, metadata.accessed().unwrap_or(std::time::UNIX_EPOCH));
    let modify_time = to_timespec(write, metadata.modified().unwrap_or(std::time::UNIX_EPOCH));
    let times = [access_time, modify_time];
    i32::from(unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) } == 0)
}

pub extern "win64" fn GetTempPathW(buffer_len: u32, buffer: *mut u16) -> u32 {
    let path: Vec<u16> = "/tmp/".encode_utf16().chain([0]).collect();
    let required = path.len() as u32;
    if buffer.is_null() || buffer_len < required {
        return required;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(path.as_ptr(), buffer, path.len());
    }
    required - 1
}

pub extern "win64" fn CreateHardLinkW(
    new_name: *const u16,
    existing_name: *const u16,
    _security: *mut c_void,
) -> i32 {
    let new = resolve_xbox_path(&wide_to_string(new_name));
    let existing = resolve_xbox_path(&wide_to_string(existing_name));
    i32::from(std::fs::hard_link(existing, new).is_ok())
}

pub extern "win64" fn CreateSymbolicLinkW(
    link_name: *const u16,
    target_name: *const u16,
    _flags: u32,
) -> i32 {
    let link = resolve_xbox_path(&wide_to_string(link_name));
    let target = resolve_xbox_path(&wide_to_string(target_name));
    i32::from(std::os::unix::fs::symlink(target, link).is_ok())
}

pub extern "win64" fn CopyFile2(
    existing_name: *const u16,
    new_name: *const u16,
    params: *const c_void,
) -> i32 {
    let source = resolve_xbox_path(&wide_to_string(existing_name));
    let destination = resolve_xbox_path(&wide_to_string(new_name));
    let flags = if params.is_null() {
        0
    } else {
        unsafe { params.cast::<u32>().add(1).read_unaligned() }
    };
    if flags & 1 != 0 && destination.exists() {
        return 0x8007_0050u32 as i32;
    }
    match std::fs::copy(source, destination) {
        Ok(_) => 0,
        Err(error) => (0x8007_0000u32 | (error.raw_os_error().unwrap_or(1) as u32 & 0xFFFF)) as i32,
    }
}

pub extern "win64" fn CoCreateGuid(pguid: *mut [u8; 16]) -> i32 {
    if pguid.is_null() {
        return 0x8000_4003u32 as i32;
    }

    let mut guid = [0u8; 16];
    if File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut guid))
        .is_err()
    {
        return 0x8000_4005u32 as i32;
    }
    guid[6] = (guid[6] & 0x0f) | 0x40;
    guid[8] = (guid[8] & 0x3f) | 0x80;
    unsafe { pguid.write(guid) };
    0
}

pub extern "win64" fn StringFromGUID2(
    rguid: *const [u8; 16],
    lpsz: *mut u16,
    cch_max: i32,
) -> i32 {
    if rguid.is_null() || lpsz.is_null() || cch_max < 39 {
        return 0;
    }
    let bytes = unsafe { &*rguid };
    let data1 = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let data2 = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
    let data3 = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
    let text = format!(
        "{{{data1:08X}-{data2:04X}-{data3:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    );
    let utf16: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe { std::ptr::copy_nonoverlapping(utf16.as_ptr(), lpsz, utf16.len()) };
    39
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
    thread_exit_codes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&h);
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

static VECTORED_HANDLERS: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
static NEXT_VECTORED_HANDLER: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(1);
fn vectored_handlers() -> &'static Mutex<HashSet<usize>> {
    VECTORED_HANDLERS.get_or_init(|| Mutex::new(HashSet::new()))
}
pub extern "win64" fn AddVectoredExceptionHandler(
    _first: u32,
    _handler: Option<unsafe extern "win64" fn(*mut c_void) -> i32>,
) -> *mut c_void {
    let token = NEXT_VECTORED_HANDLER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    vectored_handlers()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(token);
    token as *mut c_void
}
pub extern "win64" fn RemoveVectoredExceptionHandler(handle: *mut c_void) -> u32 {
    u32::from(
        vectored_handlers()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(handle as usize)),
    )
}
pub extern "win64" fn FreeLibraryWhenCallbackReturns(_instance: *mut c_void, _module: isize) {}

pub extern "win64" fn RtlCaptureStackBackTrace(
    frames_to_skip: u32,
    frames_to_capture: u32,
    backtrace: *mut *mut c_void,
    hash: *mut u32,
) -> u16 {
    if backtrace.is_null() || frames_to_capture == 0 {
        return 0;
    }
    unsafe extern "C" {
        #[link_name = "backtrace"]
        fn capture_stack(buffer: *mut *mut c_void, size: c_int) -> c_int;
    }
    let capacity = frames_to_capture.saturating_add(frames_to_skip).min(256) as usize;
    let mut frames = vec![std::ptr::null_mut(); capacity];
    let count = unsafe { capture_stack(frames.as_mut_ptr(), capacity as c_int) }.max(0) as usize;
    let start = (frames_to_skip as usize + 1).min(count);
    let captured = (count - start).min(frames_to_capture as usize);
    if captured != 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(frames.as_ptr().add(start), backtrace, captured);
        }
    }
    if !hash.is_null() {
        let value = frames[start..start + captured]
            .iter()
            .fold(0u32, |acc, frame| {
                acc.rotate_left(5) ^ (*frame as usize as u32)
            });
        unsafe {
            *hash = value;
        }
    }
    captured as u16
}
static TRACE_SLEEP_ENABLED: OnceLock<bool> = OnceLock::new();
thread_local! {
    static SLEEP_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn trace_sleep_poll(ms: u32) {
    if !*TRACE_SLEEP_ENABLED.get_or_init(|| {
        std::env::var("VICTORY_TRACE_SLEEP").is_ok_and(|value| value == "1")
    }) {
        return;
    }
    let call = SLEEP_CALLS.with(|calls| {
        let next = calls.get().saturating_add(1);
        calls.set(next);
        next
    });
    if call == 200 {
        #[cfg(target_arch = "x86_64")]
        let title_frames: Vec<String> = {
            let rsp: usize;
            unsafe {
                std::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags))
            };
            (0..64)
                .filter_map(|word| {
                    let address = unsafe {
                        (rsp as *const usize).add(word).read_unaligned()
                    };
                    (0x140000000..0x14b000000).contains(&address)
                        .then(|| format!("{address:#x}"))
                })
                .collect()
        };
        #[cfg(not(target_arch = "x86_64"))]
        let title_frames: Vec<String> = Vec::new();
        tracing::info!(ms, ?title_frames, "Sleep poll loop detected");
    }
}

pub extern "win64" fn Sleep(ms: u32) {
    trace_sleep_poll(ms);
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
static THREAD_EXIT_CODES: OnceLock<
    Mutex<HashMap<isize, std::sync::Arc<std::sync::atomic::AtomicU32>>>,
> = OnceLock::new();
fn thread_exit_codes()
-> &'static Mutex<HashMap<isize, std::sync::Arc<std::sync::atomic::AtomicU32>>> {
    THREAD_EXIT_CODES.get_or_init(|| Mutex::new(HashMap::new()))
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

pub extern "win64" fn GetExitCodeThread(handle: isize, code: *mut u32) -> i32 {
    if code.is_null() {
        return 0;
    }
    let done = thread_done_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&handle)
        .cloned();
    let exit_code = thread_exit_codes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&handle)
        .cloned();
    let (Some(done), Some(exit_code)) = (done, exit_code) else {
        super::ucrt_linux::SetLastError(6);
        return 0;
    };
    let is_done = *done.state.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        *code = if is_done {
            exit_code.load(std::sync::atomic::Ordering::Acquire)
        } else {
            259
        };
    }
    1
}

pub extern "win64" fn GetThreadPriority(handle: isize) -> i32 {
    if handle == -2 {
        return 0;
    }
    let tid = thread_suspend_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&handle)
        .map(|control| control.linux_tid.load(std::sync::atomic::Ordering::Acquire));
    let Some(tid) = tid.filter(|&tid| tid != 0) else {
        super::ucrt_linux::SetLastError(6);
        return i32::MAX;
    };
    let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) };
    (-(nice - 10) * 15 / 19).clamp(-15, 15)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ProcessorNumber {
    pub group: u16,
    pub number: u8,
    pub reserved: u8,
}

pub extern "win64" fn SetThreadIdealProcessorEx(
    handle: isize,
    ideal: *const ProcessorNumber,
    previous: *mut ProcessorNumber,
) -> i32 {
    if handle != -2
        && !thread_suspend_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&handle)
    {
        super::ucrt_linux::SetLastError(6);
        return 0;
    }
    if !previous.is_null() {
        unsafe {
            *previous = ProcessorNumber::default();
        }
    }
    if !ideal.is_null()
        && unsafe { (*ideal).group != 0 || (*ideal).number as usize >= libc::CPU_SETSIZE as usize }
    {
        super::ucrt_linux::SetLastError(87);
        return 0;
    }
    1
}

pub extern "win64" fn SetThreadAffinityMask(handle: isize, mask: usize) -> usize {
    let tid = if handle == -2 {
        unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t }
    } else {
        thread_suspend_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .map_or(0, |control| {
                control.linux_tid.load(std::sync::atomic::Ordering::Acquire) as libc::pid_t
            })
    };
    if tid == 0 || mask == 0 {
        super::ucrt_linux::SetLastError(if mask == 0 { 87 } else { 6 });
        return 0;
    }
    let mut previous: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::sched_getaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &mut previous)
    } != 0
    {
        super::ucrt_linux::SetLastError(87);
        return 0;
    }
    let mut selected: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let mut old_mask = 0usize;
    for cpu in 0..libc::CPU_SETSIZE as usize {
        if unsafe { libc::CPU_ISSET(cpu, &previous) } && cpu < usize::BITS as usize {
            old_mask |= 1usize << cpu;
        }
        if cpu < usize::BITS as usize && mask & (1usize << cpu) != 0 {
            unsafe {
                libc::CPU_SET(cpu, &mut selected);
            }
        }
    }
    if unsafe { libc::sched_setaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &selected) }
        != 0
    {
        super::ucrt_linux::SetLastError(87);
        return 0;
    }
    old_mask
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
    let exit_code = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    thread_exit_codes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(h, exit_code.clone());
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
    let child_exit_code = exit_code.clone();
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
            child_exit_code.store(unsafe { func(param) }, std::sync::atomic::Ordering::Release);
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
        thread_exit_codes()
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

pub extern "win64" fn socket(af: i32, ty: i32, protocol: i32) -> isize {
    unsafe { libc::socket(af, ty, protocol) as isize }
}
pub extern "win64" fn accept_socket(s: isize, addr: *mut libc::sockaddr, len: *mut i32) -> isize {
    let mut linux_len = if len.is_null() { 0 } else { (unsafe { *len }) as libc::socklen_t };
    let result = unsafe { libc::accept(s as libc::c_int, addr, &mut linux_len) } as isize;
    if !len.is_null() {
        unsafe { *len = linux_len as i32 };
    }
    result
}
pub extern "win64" fn bind_socket(s: isize, addr: *const libc::sockaddr, len: i32) -> i32 {
    unsafe { libc::bind(s as libc::c_int, addr, len as libc::socklen_t) }
}
pub extern "win64" fn getsockname_socket(s: isize, addr: *mut libc::sockaddr, len: *mut i32) -> i32 {
    if len.is_null() {
        return -1;
    }
    let mut linux_len = unsafe { *len } as libc::socklen_t;
    let result = unsafe { libc::getsockname(s as libc::c_int, addr, &mut linux_len) };
    unsafe { *len = linux_len as i32 };
    result
}
pub extern "win64" fn getsockopt_socket(s: isize, level: i32, name: i32, value: *mut c_void, len: *mut i32) -> i32 {
    if len.is_null() {
        if !value.is_null() { unsafe { std::ptr::write_bytes(value, 0, 4) }; }
        return -1;
    }
    let mut linux_len = unsafe { *len } as libc::socklen_t;
    let result = unsafe { libc::getsockopt(s as libc::c_int, level, name, value, &mut linux_len) };
    unsafe { *len = linux_len as i32 };
    result
}
pub extern "win64" fn htonl(value: u32) -> u32 {
    unsafe { libc::htonl(value) }
}
pub extern "win64" fn htons(value: u16) -> u16 {
    unsafe { libc::htons(value) }
}
pub extern "win64" fn ntohl(value: u32) -> u32 {
    unsafe { libc::ntohl(value) }
}
pub extern "win64" fn ntohs(value: u16) -> u16 {
    unsafe { libc::ntohs(value) }
}
pub extern "win64" fn inet_addr(text: *const c_char) -> u32 {
    if text.is_null() { return u32::MAX; }
    let text = unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy();
    let parts = text.split('.').map(|p| p.parse::<u32>().unwrap_or(256)).collect::<Vec<_>>();
    if parts.len() != 4 || parts.iter().any(|&p| p > 255) { return u32::MAX; }
    parts[0] | (parts[1] << 8) | (parts[2] << 16) | (parts[3] << 24)
}
pub extern "win64" fn listen_socket(s: isize, backlog: i32) -> i32 {
    unsafe { libc::listen(s as libc::c_int, backlog) }
}
pub extern "win64" fn recv_socket(s: isize, buf: *mut c_void, len: i32, flags: i32) -> isize {
    unsafe { libc::recv(s as libc::c_int, buf, len as usize, flags) as isize }
}
pub extern "win64" fn recvfrom_socket(s: isize, buf: *mut c_void, len: i32, flags: i32, addr: *mut libc::sockaddr, addrlen: *mut i32) -> isize {
    let mut linux_len = if addrlen.is_null() { 0 } else { (unsafe { *addrlen }) as libc::socklen_t };
    let result = unsafe { libc::recvfrom(s as libc::c_int, buf, len as usize, flags, addr, &mut linux_len) } as isize;
    if !addrlen.is_null() { unsafe { *addrlen = linux_len as i32 }; }
    result
}
pub extern "win64" fn send_socket(s: isize, buf: *const c_void, len: i32, flags: i32) -> isize {
    unsafe { libc::send(s as libc::c_int, buf, len as usize, flags) as isize }
}
pub extern "win64" fn sendto_socket(s: isize, buf: *const c_void, len: i32, flags: i32, addr: *const libc::sockaddr, addrlen: i32) -> isize {
    unsafe { libc::sendto(s as libc::c_int, buf, len as usize, flags, addr, addrlen as libc::socklen_t) as isize }
}
pub extern "win64" fn shutdown_socket(s: isize, how: i32) -> i32 {
    unsafe { libc::shutdown(s as libc::c_int, how) }
}
pub extern "win64" fn closesocket(s: isize) -> i32 {
    unsafe { libc::close(s as libc::c_int) }
}
pub extern "win64" fn setsockopt_socket(s: isize, level: i32, name: i32, value: *const c_void, len: i32) -> i32 {
    unsafe { libc::setsockopt(s as libc::c_int, level, name, value, len as libc::socklen_t) }
}
#[repr(C)]
#[derive(Copy, Clone)]
pub struct WsaFdSet {
    pub count: u32,
    pub sockets: [usize; 64],
}
pub extern "win64" fn wsa_fd_is_set(fd: isize, set: *mut WsaFdSet) -> i32 {
    if set.is_null() { return 0; }
    let set = unsafe { &*set };
    i32::from((0..set.count as usize).take_while(|&i| i < set.sockets.len()).any(|i| set.sockets[i] as isize == fd))
}
pub extern "win64" fn select_socket(_nfds: i32, read: *mut WsaFdSet, write: *mut WsaFdSet, except: *mut WsaFdSet, timeout: *const libc::timeval) -> i32 {
    fn to_fd_set(set: *mut WsaFdSet) -> (libc::fd_set, i32) {
        let mut linux_set = unsafe { std::mem::MaybeUninit::<libc::fd_set>::zeroed().assume_init() };
        let mut max = -1;
        if !set.is_null() {
            let set = unsafe { &*set };
            for &fd in set.sockets.iter().take(set.count as usize) {
                let fd = fd as i32;
                if fd >= 0 {
                    unsafe { libc::FD_SET(fd, &mut linux_set) };
                    max = max.max(fd);
                }
            }
        }
        (linux_set, max)
    }
    let (mut r, mut rm) = to_fd_set(read);
    let (mut w, mut wm) = to_fd_set(write);
    let (mut e, mut em) = to_fd_set(except);
    let max = rm.max(wm).max(em);
    if max < 0 { return 0; }
    let timeout_ptr = timeout as *mut libc::timeval;
    unsafe { libc::select(max + 1, &mut r, &mut w, &mut e, timeout_ptr) }
}
pub extern "win64" fn gethostbyname(_name: *const c_char) -> *mut c_void {
    std::ptr::null_mut()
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

#[repr(C)]
struct CLocaleConv {
    decimal_point: usize,
    thousands_sep: usize,
    grouping: usize,
    int_curr_symbol: usize,
    currency_symbol: usize,
    mon_decimal_point: usize,
    mon_thousands_sep: usize,
    mon_grouping: usize,
    positive_sign: usize,
    negative_sign: usize,
    int_frac_digits: i8,
    frac_digits: i8,
    p_cs_precedes: i8,
    p_sep_by_space: i8,
    n_cs_precedes: i8,
    n_sep_by_space: i8,
    p_sign_posn: i8,
    n_sign_posn: i8,
    wide_decimal_point: usize,
    wide_thousands_sep: usize,
    wide_grouping: usize,
    wide_int_curr_symbol: usize,
    wide_currency_symbol: usize,
    wide_mon_decimal_point: usize,
    wide_mon_thousands_sep: usize,
    wide_mon_grouping: usize,
    wide_positive_sign: usize,
    wide_negative_sign: usize,
}

static LCONV_BUF: OnceLock<CLocaleConv> = OnceLock::new();
static C_DECIMAL_POINT: &[u8] = b".\0";
static C_EMPTY: &[u8] = b"\0";
static W_DECIMAL_POINT: [u16; 2] = [b'.' as u16, 0];
static W_EMPTY: [u16; 1] = [0];

fn c_localeconv_data() -> CLocaleConv {
    let empty = C_EMPTY.as_ptr() as usize;
    let wide_empty = W_EMPTY.as_ptr() as usize;
    CLocaleConv {
        decimal_point: C_DECIMAL_POINT.as_ptr() as usize,
        thousands_sep: empty,
        grouping: empty,
        int_curr_symbol: empty,
        currency_symbol: empty,
        mon_decimal_point: empty,
        mon_thousands_sep: empty,
        mon_grouping: empty,
        positive_sign: empty,
        negative_sign: empty,
        int_frac_digits: 127,
        frac_digits: 127,
        p_cs_precedes: 127,
        p_sep_by_space: 127,
        n_cs_precedes: 127,
        n_sep_by_space: 127,
        p_sign_posn: 127,
        n_sign_posn: 127,
        wide_decimal_point: W_DECIMAL_POINT.as_ptr() as usize,
        wide_thousands_sep: wide_empty,
        wide_grouping: wide_empty,
        wide_int_curr_symbol: wide_empty,
        wide_currency_symbol: wide_empty,
        wide_mon_decimal_point: wide_empty,
        wide_mon_thousands_sep: wide_empty,
        wide_mon_grouping: wide_empty,
        wide_positive_sign: wide_empty,
        wide_negative_sign: wide_empty,
    }
}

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
    std::ptr::from_ref(LCONV_BUF.get_or_init(c_localeconv_data)).cast()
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

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SystemTime {
    pub year: u16,
    pub month: u16,
    pub day_of_week: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    pub milliseconds: u16,
}

pub extern "win64" fn GetSystemTime(out: *mut SystemTime) {
    if out.is_null() { return; }
    let mut tv = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    unsafe {
        libc::gettimeofday(&mut tv, std::ptr::null_mut());
        libc::gmtime_r(&tv.tv_sec, tm.as_mut_ptr());
        let tm = tm.assume_init();
        *out = SystemTime {
            year: (tm.tm_year + 1900) as u16,
            month: (tm.tm_mon + 1) as u16,
            day_of_week: tm.tm_wday as u16,
            day: tm.tm_mday as u16,
            hour: tm.tm_hour as u16,
            minute: tm.tm_min as u16,
            second: tm.tm_sec as u16,
            milliseconds: (tv.tv_usec / 1000) as u16,
        };
    }
}
pub extern "win64" fn FileTimeToSystemTime(src: *const FileTime, dst: *mut SystemTime) -> i32 {
    if src.is_null() || dst.is_null() { return 0; }
    let ticks = unsafe { ((*src).lo as u64) | ((*src).hi as u64) << 32 };
    if ticks < 116_444_736_000_000_000 { unsafe { *dst = SystemTime::default(); }; return 0; }
    let unix_ns = (ticks - 116_444_736_000_000_000) * 100;
    let sec = (unix_ns / 1_000_000_000) as libc::time_t;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    if unsafe { libc::gmtime_r(&sec, tm.as_mut_ptr()) }.is_null() { return 0; }
    let tm = unsafe { tm.assume_init() };
    unsafe {
        *dst = SystemTime {
            year: (tm.tm_year + 1900) as u16,
            month: (tm.tm_mon + 1) as u16,
            day_of_week: tm.tm_wday as u16,
            day: tm.tm_mday as u16,
            hour: tm.tm_hour as u16,
            minute: tm.tm_min as u16,
            second: tm.tm_sec as u16,
            milliseconds: ((unix_ns / 1_000_000) % 1000) as u16,
        };
    }
    1
}
pub extern "win64" fn SystemTimeToFileTime(src: *const SystemTime, dst: *mut FileTime) -> i32 {
    if src.is_null() || dst.is_null() { return 0; }
    let src = unsafe { &*src };
    let mut tm = unsafe { std::mem::MaybeUninit::<libc::tm>::zeroed().assume_init() };
    tm.tm_year = src.year as c_int - 1900;
    tm.tm_mon = src.month as c_int - 1;
    tm.tm_mday = src.day as c_int;
    tm.tm_hour = src.hour as c_int;
    tm.tm_min = src.minute as c_int;
    tm.tm_sec = src.second as c_int;
    tm.tm_isdst = 0;
    let sec = unsafe { libc::timegm(&mut tm) };
    if sec == -1 { return 0; }
    let ticks = 116_444_736_000_000_000u64
        .saturating_add((sec as u64).saturating_mul(10_000_000))
        .saturating_add(src.milliseconds as u64 * 10_000);
    unsafe { *dst = FileTime { lo: ticks as u32, hi: (ticks >> 32) as u32 } };
    1
}
pub extern "win64" fn LocalFileTimeToFileTime(src: *const FileTime, dst: *mut FileTime) -> i32 {
    if src.is_null() || dst.is_null() { return 0; }
    unsafe { dst.write_unaligned(src.read_unaligned()) };
    1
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

pub extern "win64" fn GetDateFormatEx(
    _locale: *const u16,
    _flags: u32,
    date: *const SystemTime,
    _format: *const u16,
    output: *mut u16,
    capacity: i32,
    _calendar: *const u16,
) -> i32 {
    let date = if date.is_null() {
        let mut now = SystemTime::default();
        GetSystemTime(&mut now);
        now
    } else { unsafe { *date } };
    let text = format!("{:04}-{:02}-{:02}", date.year, date.month, date.day);
    let utf16: Vec<u16> = text.encode_utf16().chain([0]).collect();
    if output.is_null() || capacity < utf16.len() as i32 { return utf16.len() as i32; }
    unsafe { std::ptr::copy_nonoverlapping(utf16.as_ptr(), output, utf16.len()) };
    utf16.len() as i32
}
pub extern "win64" fn GetTimeFormatEx(
    _locale: *const u16,
    _flags: u32,
    time: *const SystemTime,
    _format: *const u16,
    output: *mut u16,
    capacity: i32,
) -> i32 {
    let time = if time.is_null() {
        let mut now = SystemTime::default();
        GetSystemTime(&mut now);
        now
    } else { unsafe { *time } };
    let text = format!("{:02}:{:02}:{:02}", time.hour, time.minute, time.second);
    let utf16: Vec<u16> = text.encode_utf16().chain([0]).collect();
    if output.is_null() || capacity < utf16.len() as i32 { return utf16.len() as i32; }
    unsafe { std::ptr::copy_nonoverlapping(utf16.as_ptr(), output, utf16.len()) };
    utf16.len() as i32
}
pub extern "win64" fn lstrcmpW(a: *const u16, b: *const u16) -> i32 {
    let a = wide_to_string(a);
    let b = wide_to_string(b);
    if a < b { -1 } else if a > b { 1 } else { 0 }
}
pub extern "win64" fn SetNamedPipeHandleState(_pipe: isize, mode: *mut u32, max: *mut u32, timeout: *mut u32) -> i32 {
    if !mode.is_null() { unsafe { *mode = 0 }; }
    if !max.is_null() { unsafe { *max = 0 }; }
    if !timeout.is_null() { unsafe { *timeout = 0 }; }
    1
}
pub extern "win64" fn WaitNamedPipeW(_name: *const u16, _timeout: u32) -> i32 { 0 }
pub extern "win64" fn DeleteFileW(name: *const u16) -> i32 {
    let path = resolve_xbox_path(&wide_to_string(name));
    i32::from(std::fs::remove_file(path).is_ok())
}
pub extern "win64" fn RemoveDirectoryW(name: *const u16) -> i32 {
    let path = resolve_xbox_path(&wide_to_string(name));
    i32::from(std::fs::remove_dir(path).is_ok())
}
pub extern "win64" fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32 {
    let source = resolve_xbox_path(&wide_to_string(from));
    let dest = resolve_xbox_path(&wide_to_string(to));
    if flags & 1 != 0 && dest.exists() { let _ = std::fs::remove_file(&dest); }
    i32::from(std::fs::rename(source, dest).is_ok())
}
pub extern "win64" fn FlushFileBuffers(handle: isize) -> i32 {
    let mut map = handles().lock().unwrap_or_else(|e| e.into_inner());
    match map.get_mut(&handle) {
        Some(file) => i32::from(file.flush().is_ok()),
        None => 0,
    }
}
pub extern "win64" fn GlobalFree(ptr: *mut c_void) -> *mut c_void {
    if ptr.is_null() { return ptr; }
    std::ptr::null_mut()
}
pub extern "win64" fn SetFilePointer(handle: isize, distance: i32, high: *mut i32, method: u32) -> u32 {
    let mut map = handles().lock().unwrap_or_else(|e| e.into_inner());
    let Some(file) = map.get_mut(&handle) else { return u32::MAX };
    let high_value = if high.is_null() { 0 } else { (unsafe { *high }) as i32 };
    let seek = match method {
        0 => SeekFrom::Start((((high_value as u32 as u64) << 32) | (distance as u32 as u64))),
        1 => SeekFrom::Current(distance as i64),
        2 => SeekFrom::End(distance as i64),
        _ => return u32::MAX,
    };
    match file.seek(seek) {
        Ok(pos) => {
            if !high.is_null() { unsafe { *high = (pos >> 32) as i32 }; }
            pos as u32
        }
        Err(_) => u32::MAX,
    }
}
pub extern "win64" fn DisassociateCurrentThreadFromCallback(_context: *mut c_void) {}
pub extern "win64" fn GetProcessId(handle: isize) -> u32 {
    if handle == -1 || handle == -2 { return unsafe { libc::getpid() } as u32; }
    thread_suspend_map().lock().unwrap_or_else(|e| e.into_inner()).get(&handle).map_or(0, |_| unsafe { libc::getpid() } as u32)
}
pub extern "win64" fn GetModuleHandleExW(_flags: u32, name: *const u16, module: *mut isize) -> i32 {
    if module.is_null() { return 0; }
    if name.is_null() {
        unsafe { *module = 0x400000 };
    } else {
        unsafe { *module = 0x400000 };
    }
    1
}
#[repr(C)]
pub struct PropVariant {
    pub vt: u16,
    pub reserved1: u16,
    pub reserved2: u16,
    pub reserved3: u16,
    pub value: u64,
}
pub extern "win64" fn PropVariantClear(value: *mut PropVariant) -> i32 {
    if value.is_null() { return 0x8000_4005u32 as i32; }
    unsafe { std::ptr::write_bytes(value, 0, 1) };
    0
}

pub extern "win64" fn WinHttpQueryOption(_handle: isize, _option: u32, value: *mut c_void, length: *mut u32) -> i32 {
    if !length.is_null() { unsafe { *length = 0 }; }
    if !value.is_null() { unsafe { std::ptr::write_bytes(value, 0, 4) }; }
    0
}
pub extern "win64" fn WinHttpCrackUrl(_url: *const u16, _length: u32, _flags: u32, components: *mut c_void) -> i32 {
    if !components.is_null() { unsafe { std::ptr::write_bytes(components, 0, 60) }; }
    0
}
pub extern "win64" fn CertOpenSystemStoreW(_provider: isize, _name: *const u16) -> isize { 0x30001 }
pub extern "win64" fn CertCloseStore(_store: isize, _flags: u32) -> i32 { 1 }
pub extern "win64" fn CertFindChainInStore(
    _store: isize,
    _encoding: u32,
    _find_flags: u32,
    _find_type: u32,
    _find_param: *const c_void,
    _prev_chain: *mut c_void,
) -> *mut c_void { std::ptr::null_mut() }
pub extern "win64" fn CertFreeCertificateChain(_chain: *mut c_void) {}
pub extern "win64" fn EventRegister(_provider: *const [u8; 16], _callback: usize, _context: *mut c_void, handle: *mut u64) -> u32 {
    if !handle.is_null() { unsafe { *handle = 1 }; }
    0
}
pub extern "win64" fn EventSetInformation(_handle: u64, _class: i32, data: *const c_void, size: u32) -> u32 {
    if data.is_null() && size != 0 { return 87; }
    87
}
pub extern "win64" fn EventWriteTransfer(_handle: u64, _descriptor: *const c_void, activity: *const [u8; 16], related: *const [u8; 16], count: u32, data: *const c_void) -> u32 {
    if count != 0 && (activity.is_null() || related.is_null() || data.is_null()) { return 87; }
    0
}
pub extern "win64" fn EventUnregister(_handle: u64) -> u32 { 0 }
pub extern "win64" fn WerRegisterFile(file: *const u16, _type: u32, flags: u32) -> i32 {
    i32::from(!file.is_null() && flags & 1 == 0)
}
pub extern "win64" fn MFStartup(_version: u32, _flags: u32) -> i32 { 0x8000_4001u32 as i32 }
pub extern "win64" fn MFShutdown() -> i32 { 0 }
pub extern "win64" fn MFCreateAttributes(output: *mut isize, initial: u32) -> i32 {
    if !output.is_null() { unsafe { *output = 0 }; }
    let _ = initial;
    0x8000_4001u32 as i32
}
pub extern "win64" fn MFCreateMediaType(output: *mut isize) -> i32 {
    if !output.is_null() { unsafe { *output = 0 }; }
    0x8000_4001u32 as i32
}
pub extern "win64" fn MFCreateSourceResolver(output: *mut isize) -> i32 {
    if !output.is_null() { unsafe { *output = 0 }; }
    0x8000_4001u32 as i32
}
pub extern "win64" fn MFGetSystemTime() -> u64 {
    file_time_from_system(std::time::SystemTime::now())
}
pub extern "win64" fn MFCreateSourceReaderFromMediaSource(_source: *mut c_void, _config: *mut c_void, output: *mut isize) -> i32 {
    if !output.is_null() { unsafe { *output = 0 }; }
    0x8000_4001u32 as i32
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
            "api-ms-win-core-libraryloader-l1-2-0.dll",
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
            "api-ms-win-core-processthreads-l1-1-1.dll",
            "api-ms-win-core-libraryloader-l1-2-1.dll",
            "api-ms-win-core-libraryloader-l1-2-2.dll",
            "api-ms-win-core-windowserrorreporting-l1-1-0.dll",
            "api-ms-win-core-timezone-l1-1-0.dll",
            "api-ms-win-core-datetime-l1-1-0.dll",
            "api-ms-win-core-datetime-l1-1-1.dll",
            "api-ms-win-core-file-l1-1-1.dll",
            "api-ms-win-core-file-l1-1-2.dll",
            "api-ms-win-core-file-l1-2-1.dll",
            "api-ms-win-core-file-l1-2-2.dll",
            "api-ms-win-core-processthreads-l1-1-2.dll",
            "api-ms-win-core-realtime-l1-1-0.dll",
            "api-ms-win-core-string-l1-1-0.dll",
            "api-ms-win-core-string-obsolete-l1-1-0.dll",
            "api-ms-win-core-namedpipe-l1-1-0.dll",
            "api-ms-win-core-namedpipe-l1-2-0.dll",
            "api-ms-win-core-com-l1-1-1.dll",
            "api-ms-win-core-processtopology-obsolete-l1-1-0.dll",
            "crypt32.dll",
            "mfplat.dll",
            "mfreadwrite.dll",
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
            HleExport { name: "WinHttpQueryOption", address: WinHttpQueryOption as *const () as usize },
            HleExport { name: "WinHttpCrackUrl", address: WinHttpCrackUrl as *const () as usize },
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
                address: socket as *const () as usize,
            },
            HleExport {
                name: "closesocket",
                address: closesocket as *const () as usize,
            },
            HleExport {
                name: "connect",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "send",
                address: send_socket as *const () as usize,
            },
            HleExport {
                name: "recv",
                address: recv_socket as *const () as usize,
            },
            HleExport {
                name: "sendto",
                address: sendto_socket as *const () as usize,
            },
            HleExport {
                name: "recvfrom",
                address: recvfrom_socket as *const () as usize,
            },
            HleExport {
                name: "bind",
                address: bind_socket as *const () as usize,
            },
            HleExport {
                name: "listen",
                address: listen_socket as *const () as usize,
            },
            HleExport {
                name: "accept",
                address: accept_socket as *const () as usize,
            },
            HleExport {
                name: "select",
                address: select_socket as *const () as usize,
            },
            HleExport {
                name: "ioctlsocket",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "setsockopt",
                address: setsockopt_socket as *const () as usize,
            },
            HleExport {
                name: "getsockopt",
                address: getsockopt_socket as *const () as usize,
            },
            HleExport { name: "getsockname", address: getsockname_socket as *const () as usize },
            HleExport { name: "shutdown", address: shutdown_socket as *const () as usize },
            HleExport { name: "htonl", address: htonl as *const () as usize },
            HleExport { name: "htons", address: htons as *const () as usize },
            HleExport { name: "inet_addr", address: inet_addr as *const () as usize },
            HleExport { name: "gethostbyname", address: gethostbyname as *const () as usize },
            HleExport { name: "__WSAFDIsSet", address: wsa_fd_is_set as *const () as usize },
            HleExport { name: "#1", address: accept_socket as *const () as usize },
            HleExport { name: "#2", address: bind_socket as *const () as usize },
            HleExport { name: "#6", address: getsockname_socket as *const () as usize },
            HleExport { name: "#7", address: getsockopt_socket as *const () as usize },
            HleExport { name: "#9", address: htonl as *const () as usize },
            HleExport { name: "#10", address: htons as *const () as usize },
            HleExport { name: "#11", address: inet_addr as *const () as usize },
            HleExport { name: "#13", address: listen_socket as *const () as usize },
            HleExport { name: "#16", address: recv_socket as *const () as usize },
            HleExport { name: "#17", address: recvfrom_socket as *const () as usize },
            HleExport { name: "#18", address: select_socket as *const () as usize },
            HleExport { name: "#19", address: send_socket as *const () as usize },
            HleExport { name: "#20", address: sendto_socket as *const () as usize },
            HleExport { name: "#21", address: setsockopt_socket as *const () as usize },
            HleExport { name: "#22", address: shutdown_socket as *const () as usize },
            HleExport { name: "#52", address: gethostbyname as *const () as usize },
            HleExport { name: "#151", address: wsa_fd_is_set as *const () as usize },
            HleExport {
                name: "getaddrinfo",
                address: wsa_fail as *const () as usize,
            },
            HleExport {
                name: "freeaddrinfo",
                address: winhttp_zero as *const () as usize,
            },
            HleExport {
                name: "RtlCaptureStackBackTrace",
                address: RtlCaptureStackBackTrace as *const () as usize,
            },
            HleExport {
                name: "AddVectoredExceptionHandler",
                address: AddVectoredExceptionHandler as *const () as usize,
            },
            HleExport {
                name: "RemoveVectoredExceptionHandler",
                address: RemoveVectoredExceptionHandler as *const () as usize,
            },
            HleExport {
                name: "FreeLibraryWhenCallbackReturns",
                address: FreeLibraryWhenCallbackReturns as *const () as usize,
            },
            HleExport {
                name: "CompareStringEx",
                address: super::ucrt_linux::CompareStringEx as *const () as usize,
            },
            HleExport {
                name: "GetStringTypeW",
                address: super::ucrt_linux::GetStringTypeW as *const () as usize,
            },
            HleExport {
                name: "LCMapStringEx",
                address: super::ucrt_linux::LCMapStringEx as *const () as usize,
            },
            HleExport {
                name: "GetLocaleInfoEx",
                address: super::ucrt_linux::GetLocaleInfoEx as *const () as usize,
            },
            HleExport {
                name: "LocaleNameToLCID",
                address: super::ucrt_linux::LocaleNameToLCID as *const () as usize,
            },
            HleExport {
                name: "FormatMessageA",
                address: super::ucrt_linux::FormatMessageA as *const () as usize,
            },
            HleExport {
                name: "GetDiskFreeSpaceExW",
                address: GetDiskFreeSpaceExW as *const () as usize,
            },
            HleExport {
                name: "GetFileInformationByHandle",
                address: GetFileInformationByHandle as *const () as usize,
            },
            HleExport {
                name: "SetEndOfFile",
                address: SetEndOfFile as *const () as usize,
            },
            HleExport {
                name: "SetFileAttributesW",
                address: SetFileAttributesW as *const () as usize,
            },
            HleExport {
                name: "SetFileTime",
                address: SetFileTime as *const () as usize,
            },
            HleExport {
                name: "GetTempPathW",
                address: GetTempPathW as *const () as usize,
            },
            HleExport {
                name: "CreateHardLinkW",
                address: CreateHardLinkW as *const () as usize,
            },
            HleExport {
                name: "CoCreateGuid",
                address: CoCreateGuid as *const () as usize,
            },
            HleExport {
                name: "StringFromGUID2",
                address: StringFromGUID2 as *const () as usize,
            },
            HleExport {
                name: "CreateSymbolicLinkW",
                address: CreateSymbolicLinkW as *const () as usize,
            },
            HleExport {
                name: "CopyFile2",
                address: CopyFile2 as *const () as usize,
            },
            HleExport {
                name: "GetExitCodeThread",
                address: GetExitCodeThread as *const () as usize,
            },
            HleExport {
                name: "GetThreadPriority",
                address: GetThreadPriority as *const () as usize,
            },
            HleExport {
                name: "SetThreadIdealProcessorEx",
                address: SetThreadIdealProcessorEx as *const () as usize,
            },
            HleExport {
                name: "SetThreadAffinityMask",
                address: SetThreadAffinityMask as *const () as usize,
            },
            HleExport { name: "FileTimeToSystemTime", address: FileTimeToSystemTime as *const () as usize },
            HleExport { name: "SystemTimeToFileTime", address: SystemTimeToFileTime as *const () as usize },
            HleExport { name: "GetSystemTime", address: GetSystemTime as *const () as usize },
            HleExport { name: "GetDateFormatEx", address: GetDateFormatEx as *const () as usize },
            HleExport { name: "GetTimeFormatEx", address: GetTimeFormatEx as *const () as usize },
            HleExport { name: "lstrcmpW", address: lstrcmpW as *const () as usize },
            HleExport { name: "SetNamedPipeHandleState", address: SetNamedPipeHandleState as *const () as usize },
            HleExport { name: "WaitNamedPipeW", address: WaitNamedPipeW as *const () as usize },
            HleExport { name: "DeleteFileW", address: DeleteFileW as *const () as usize },
            HleExport { name: "FlushFileBuffers", address: FlushFileBuffers as *const () as usize },
            HleExport { name: "LocalFileTimeToFileTime", address: LocalFileTimeToFileTime as *const () as usize },
            HleExport { name: "RemoveDirectoryW", address: RemoveDirectoryW as *const () as usize },
            HleExport { name: "MoveFileExW", address: MoveFileExW as *const () as usize },
            HleExport { name: "GlobalFree", address: GlobalFree as *const () as usize },
            HleExport { name: "SetFilePointer", address: SetFilePointer as *const () as usize },
            HleExport { name: "DisassociateCurrentThreadFromCallback", address: DisassociateCurrentThreadFromCallback as *const () as usize },
            HleExport { name: "GetProcessId", address: GetProcessId as *const () as usize },
            HleExport { name: "GetModuleHandleExW", address: GetModuleHandleExW as *const () as usize },
            HleExport { name: "PropVariantClear", address: PropVariantClear as *const () as usize },
            HleExport { name: "CertOpenSystemStoreW", address: CertOpenSystemStoreW as *const () as usize },
            HleExport { name: "CertCloseStore", address: CertCloseStore as *const () as usize },
            HleExport { name: "CertFindChainInStore", address: CertFindChainInStore as *const () as usize },
            HleExport { name: "CertFreeCertificateChain", address: CertFreeCertificateChain as *const () as usize },
            HleExport { name: "EventRegister", address: EventRegister as *const () as usize },
            HleExport { name: "EventSetInformation", address: EventSetInformation as *const () as usize },
            HleExport { name: "EventWriteTransfer", address: EventWriteTransfer as *const () as usize },
            HleExport { name: "EventUnregister", address: EventUnregister as *const () as usize },
            HleExport { name: "WerRegisterFile", address: WerRegisterFile as *const () as usize },
            HleExport { name: "MFStartup", address: MFStartup as *const () as usize },
            HleExport { name: "MFShutdown", address: MFShutdown as *const () as usize },
            HleExport { name: "MFCreateAttributes", address: MFCreateAttributes as *const () as usize },
            HleExport { name: "MFCreateMediaType", address: MFCreateMediaType as *const () as usize },
            HleExport { name: "MFCreateSourceResolver", address: MFCreateSourceResolver as *const () as usize },
            HleExport { name: "MFGetSystemTime", address: MFGetSystemTime as *const () as usize },
            HleExport { name: "MFCreateSourceReaderFromMediaSource", address: MFCreateSourceReaderFromMediaSource as *const () as usize },
        ],
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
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

    #[test]
    fn localeconv_returns_complete_c_locale_strings() {
        let pointer = c_localeconv();
        assert!(!pointer.is_null());
        let locale = unsafe { &*pointer.cast::<CLocaleConv>() };
        let narrow_fields = [
            (locale.decimal_point, b"." as &[u8]),
            (locale.thousands_sep, b""),
            (locale.grouping, b""),
            (locale.int_curr_symbol, b""),
            (locale.currency_symbol, b""),
            (locale.mon_decimal_point, b""),
            (locale.mon_thousands_sep, b""),
            (locale.mon_grouping, b""),
            (locale.positive_sign, b""),
            (locale.negative_sign, b""),
        ];
        for (field, expected) in narrow_fields {
            assert_ne!(field, 0);
            let value = unsafe { std::ffi::CStr::from_ptr(field as *const c_char) };
            assert_eq!(value.to_bytes(), expected);
        }
        assert_eq!(
            [
                locale.int_frac_digits,
                locale.frac_digits,
                locale.p_cs_precedes,
                locale.p_sep_by_space,
                locale.n_cs_precedes,
                locale.n_sep_by_space,
                locale.p_sign_posn,
                locale.n_sign_posn,
            ],
            [127; 8]
        );

        let wide_fields = [
            (locale.wide_decimal_point, &[b'.' as u16][..]),
            (locale.wide_thousands_sep, &[][..]),
            (locale.wide_grouping, &[][..]),
            (locale.wide_int_curr_symbol, &[][..]),
            (locale.wide_currency_symbol, &[][..]),
            (locale.wide_mon_decimal_point, &[][..]),
            (locale.wide_mon_thousands_sep, &[][..]),
            (locale.wide_mon_grouping, &[][..]),
            (locale.wide_positive_sign, &[][..]),
            (locale.wide_negative_sign, &[][..]),
        ];
        for (field, expected) in wide_fields {
            assert_ne!(field, 0);
            let mut value = Vec::new();
            let mut terminated = false;
            for index in 0..4 {
                let unit = unsafe { (field as *const u16).add(index).read() };
                if unit == 0 {
                    terminated = true;
                    break;
                }
                value.push(unit);
            }
            assert!(terminated, "wide locale string was not NUL-terminated");
            assert_eq!(value.as_slice(), expected);
        }
    }

    struct ThreadGate {
        started: Sender<()>,
        release: Receiver<()>,
    }

    static WORK_CALLBACK_FINISHED: AtomicBool = AtomicBool::new(false);

    unsafe extern "win64" fn return_thread_code(_param: usize) -> u32 {
        42
    }
    unsafe extern "win64" fn ignore_vectored_exception(_info: *mut c_void) -> i32 {
        0
    }

    #[test]
    fn file_helpers_cover_metadata_truncation_links_and_copy() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.bin");
        let copied = dir.path().join("copied.bin");
        let hard = dir.path().join("hard.bin");
        let symbolic = dir.path().join("symbolic.bin");
        let wide = |path: &std::path::Path| {
            path.to_string_lossy()
                .encode_utf16()
                .chain([0])
                .collect::<Vec<_>>()
        };
        let source_w = wide(&source);
        let mut handle = CreateFileW(
            source_w.as_ptr(),
            0x4000_0000,
            0,
            std::ptr::null_mut(),
            2,
            0,
            0,
        );
        assert_ne!(handle, -1);
        let payload = b"hello world";
        assert_eq!(
            WriteFile(
                handle,
                payload.as_ptr(),
                payload.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut()
            ),
            1
        );
        assert_eq!(SetFilePointerEx(handle, 5, std::ptr::null_mut(), 0), 1);
        assert_eq!(SetEndOfFile(handle), 1);
        let mut info = [0u8; 52];
        assert_eq!(GetFileInformationByHandle(handle, info.as_mut_ptr()), 1);
        assert_eq!(u32::from_le_bytes(info[36..40].try_into().unwrap()), 5);
        assert_eq!(
            SetFileTime(handle, std::ptr::null(), std::ptr::null(), std::ptr::null()),
            1
        );
        assert_eq!(CloseHandle(handle), 1);

        assert_eq!(
            GetDiskFreeSpaceExW(
                source_w.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut()
            ),
            1
        );
        let copied_w = wide(&copied);
        let hard_w = wide(&hard);
        let symbolic_w = wide(&symbolic);
        assert_eq!(
            CopyFile2(source_w.as_ptr(), copied_w.as_ptr(), std::ptr::null()),
            0
        );
        assert_eq!(
            CreateHardLinkW(hard_w.as_ptr(), copied_w.as_ptr(), std::ptr::null_mut()),
            1
        );
        assert_eq!(
            CreateSymbolicLinkW(symbolic_w.as_ptr(), copied_w.as_ptr(), 0),
            1
        );
        assert_eq!(SetFileAttributesW(copied_w.as_ptr(), 1), 1);
        assert_eq!(SetFileAttributesW(copied_w.as_ptr(), 0x80), 1);

        let mut temp = [0u16; 32];
        let len = GetTempPathW(temp.len() as u32, temp.as_mut_ptr());
        assert_eq!(String::from_utf16(&temp[..len as usize]).unwrap(), "/tmp/");
    }

    #[test]
    fn guid_helpers_generate_and_format_windows_guids() {
        let known = [
            0x78, 0x56, 0x34, 0x12, 0xbc, 0x9a, 0xf0, 0xde, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
            0x77, 0x88,
        ];
        let mut output = [0u16; 39];
        assert_eq!(StringFromGUID2(&known, output.as_mut_ptr(), 39), 39);
        assert_eq!(
            String::from_utf16(&output[..38]).unwrap(),
            "{12345678-9ABC-DEF0-1122-334455667788}"
        );
        assert_eq!(output[38], 0);
        assert_eq!(StringFromGUID2(&known, output.as_mut_ptr(), 38), 0);
        assert_eq!(CoCreateGuid(std::ptr::null_mut()), 0x8000_4003u32 as i32);

        let mut generated = [0u8; 16];
        assert_eq!(CoCreateGuid(&mut generated), 0);
        assert_eq!(generated[6] & 0xf0, 0x40);
        assert_eq!(generated[8] & 0xc0, 0x80);
        assert_eq!(
            StringFromGUID2(&generated, output.as_mut_ptr(), output.len() as i32),
            39
        );
        assert_eq!(output[0], b'{' as u16);
        assert_eq!(output[38], 0);
    }

    #[test]
    fn thread_and_runtime_helpers_report_state_and_tokens() {
        let thread = CreateThread(
            std::ptr::null_mut(),
            0,
            return_thread_code as usize,
            0,
            0,
            std::ptr::null_mut(),
        );
        assert_ne!(thread, 0);
        assert_eq!(WaitForSingleObject(thread, u32::MAX), 0);
        let mut exit_code = 0;
        assert_eq!(GetExitCodeThread(thread, &mut exit_code), 1);
        assert_eq!(exit_code, 42);
        assert_ne!(GetThreadPriority(thread), i32::MAX);
        assert_eq!(CloseHandle(thread), 1);
        let mut old_processor = ProcessorNumber::default();
        assert_eq!(
            SetThreadIdealProcessorEx(-2, std::ptr::null(), &mut old_processor),
            1
        );
        let mut allowed: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe {
                libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut allowed)
            },
            0
        );
        if let Some(cpu) =
            (0..usize::BITS as usize).find(|&cpu| unsafe { libc::CPU_ISSET(cpu, &allowed) })
        {
            let selected = 1usize << cpu;
            let previous = SetThreadAffinityMask(-2, selected);
            assert_ne!(previous, 0);
            assert_eq!(SetThreadAffinityMask(-2, previous), selected);
            assert_eq!(
                unsafe {
                    libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &allowed)
                },
                0
            );
        }

        let handler = AddVectoredExceptionHandler(1, Some(ignore_vectored_exception));
        assert!(!handler.is_null());
        assert_eq!(RemoveVectoredExceptionHandler(handler), 1);
        assert_eq!(RemoveVectoredExceptionHandler(handler), 0);
        let mut stack = [std::ptr::null_mut(); 8];
        let mut hash = 0;
        assert!(RtlCaptureStackBackTrace(0, stack.len() as u32, stack.as_mut_ptr(), &mut hash) > 0);
    }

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

    #[test]
    fn remaining_exports_include_aliases_ordinals_and_subsystems() {
        let module = module();
        for required in [
            "#1", "#2", "#6", "#7", "#9", "#10", "#11", "#13", "#16", "#17",
            "#18", "#19", "#20", "#21", "#22", "#52", "#151",
            "WinHttpQueryOption", "WinHttpCrackUrl",
            "CertOpenSystemStoreW", "CertCloseStore", "CertFindChainInStore", "CertFreeCertificateChain",
            "EventRegister", "EventSetInformation", "EventWriteTransfer", "EventUnregister",
            "WerRegisterFile", "FileTimeToSystemTime", "SystemTimeToFileTime", "GetSystemTime",
            "GetDateFormatEx", "GetTimeFormatEx", "lstrcmpW",
            "SetNamedPipeHandleState", "WaitNamedPipeW",
            "DeleteFileW", "FlushFileBuffers", "LocalFileTimeToFileTime", "RemoveDirectoryW", "MoveFileExW",
            "GlobalFree", "SetFilePointer", "GetProcessId", "GetModuleHandleExW", "PropVariantClear",
            "MFStartup", "MFShutdown", "MFCreateAttributes", "MFCreateMediaType",
            "MFCreateSourceResolver", "MFGetSystemTime", "MFCreateSourceReaderFromMediaSource",
        ] {
            assert!(module.exports.iter().any(|export| export.name == required), "{required}");
        }
        for alias in [
            "ws2_32.dll", "winhttp.dll", "crypt32.dll", "advapi32.dll", "mfplat.dll", "mfreadwrite.dll",
            "api-ms-win-core-windowserrorreporting-l1-1-0.dll",
            "api-ms-win-core-string-obsolete-l1-1-0.dll",
            "api-ms-win-core-namedpipe-l1-1-0.dll",
        ] {
            assert!(module.dlls.iter().any(|dll| *dll == alias), "{alias}");
        }
    }

    #[test]
    fn winsock_and_time_helpers_have_linux_backed_behavior() {
        assert_eq!(ntohs(htons(0x1234)), 0x1234);
        assert_eq!(ntohl(htonl(0x12345678)), 0x12345678);
        assert_ne!(inet_addr(b"127.0.0.1\0".as_ptr().cast()), u32::MAX);

        let mut now = SystemTime::default();
        GetSystemTime(&mut now);
        assert!(now.year >= 2026);
        let mut ft = FileTime { lo: 0, hi: 0 };
        assert_eq!(SystemTimeToFileTime(&now, &mut ft), 1);
        let mut round_trip = SystemTime::default();
        assert_eq!(FileTimeToSystemTime(&ft, &mut round_trip), 1);
        assert_eq!(round_trip.year, now.year);
        assert_eq!(round_trip.month, now.month);
        assert_eq!(round_trip.day, now.day);
        let a = [b'A' as u16, 0];
        let b = [b'B' as u16, 0];
        assert_eq!(lstrcmpW(a.as_ptr(), b.as_ptr()), -1);
    }
}
