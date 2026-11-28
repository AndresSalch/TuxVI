#![allow(non_snake_case, non_camel_case_types, clippy::not_unsafe_ptr_arg_deref)]

use std::cell::Cell;
use std::ffi::{c_char, c_int, c_void};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::{HleExport, HleModule};

thread_local! {
    static LAST_ERROR: Cell<u32> = const { Cell::new(0) };
    static ERRNO_VAL: Cell<c_int> = const { Cell::new(0) };
}

static START_INSTANT: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

// --- Heap & Memory ---
pub extern "win64" fn c_malloc(size: usize) -> *mut c_void {
    unsafe { libc::malloc(size) }
}
pub extern "win64" fn c_free(ptr: *mut c_void) {
    unsafe { libc::free(ptr) }
}
pub extern "win64" fn c_calloc(n: usize, size: usize) -> *mut c_void {
    unsafe { libc::calloc(n, size) }
}
pub extern "win64" fn c_realloc(ptr: *mut c_void, size: usize) -> *mut c_void {
    unsafe { libc::realloc(ptr, size) }
}
pub extern "win64" fn c_aligned_malloc(size: usize, align: usize) -> *mut c_void {
    let mut out = std::ptr::null_mut();
    let a = align.max(std::mem::size_of::<*mut c_void>());
    if unsafe { libc::posix_memalign(&mut out, a, size) } == 0 { out } else { std::ptr::null_mut() }
}
pub extern "win64" fn c_memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    if (dst as usize) >= 0x10000 && (src as usize) >= 0x10000 && n > 0 {
        unsafe { libc::memcpy(dst, src, n) }
    } else {
        dst
    }
}
pub extern "win64" fn c_memmove(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    if (dst as usize) >= 0x10000 && (src as usize) >= 0x10000 && n > 0 {
        unsafe { libc::memmove(dst, src, n) }
    } else {
        dst
    }
}
pub extern "win64" fn c_memset(dst: *mut c_void, val: c_int, n: usize) -> *mut c_void {
    if !dst.is_null() && n > 0 {
        unsafe { libc::memset(dst, val, n) }
    } else {
        dst
    }
}
pub extern "win64" fn c_memcmp(a: *const c_void, b: *const c_void, n: usize) -> c_int {
    if n == 0 { 0 } else { unsafe { libc::memcmp(a, b, n) } }
}
pub extern "win64" fn GetProcessHeap() -> *mut c_void {
    0x1000 as *mut c_void
}
pub extern "win64" fn HeapAlloc(_heap: *mut c_void, flags: u32, size: usize) -> *mut c_void {
    let ptr = unsafe { libc::malloc(size.max(1)) };
    if !ptr.is_null() && (flags & 0x8) != 0 {
        unsafe { libc::memset(ptr, 0, size.max(1)) };
    }
    ptr
}
pub extern "win64" fn HeapReAlloc(_heap: *mut c_void, flags: u32, ptr: *mut c_void, size: usize) -> *mut c_void {
    let out = unsafe { libc::realloc(ptr, size.max(1)) };
    let _ = flags;
    out
}
pub extern "win64" fn HeapFree(_heap: *mut c_void, _flags: u32, ptr: *mut c_void) -> i32 {
    unsafe { libc::free(ptr) };
    1
}

// --- CRT Startup & Runtime ---
pub extern "win64" fn initterm(start: *const usize, end: *const usize) {
    if start.is_null() || end.is_null() { return; }
    let mut cur = start;
    while cur < end {
        let f = unsafe { *cur };
        if f != 0 {
            let func: unsafe extern "win64" fn() = unsafe { std::mem::transmute(f) };
            unsafe { func() };
        }
        cur = unsafe { cur.add(1) };
    }
}
pub extern "win64" fn initterm_e(start: *const usize, end: *const usize) -> c_int {
    if start.is_null() || end.is_null() { return 0; }
    let mut cur = start;
    while cur < end {
        let f = unsafe { *cur };
        if f != 0 {
            let func: unsafe extern "win64" fn() -> c_int = unsafe { std::mem::transmute(f) };
            let rc = unsafe { func() };
            if rc != 0 { eprintln!("VIctory: initterm_e failed at {f:#x} with rc={rc}"); return rc; }
        }
        cur = unsafe { cur.add(1) };
    }
    0
}
pub extern "win64" fn initialize_onexit_table(table: *mut [usize; 3]) -> c_int {
    if !table.is_null() {
        unsafe { *table = [0x1000, 0x1000, 0x1000] };
    }
    0
}
pub extern "win64" fn execute_onexit_table(_table: *mut [usize; 3]) -> c_int { 0 }
pub extern "win64" fn register_onexit_function(_table: *mut [usize; 3], _func: usize) -> c_int { 0 }
pub extern "win64" fn configure_narrow_argv(_mode: c_int) -> c_int { 0 }
pub extern "win64" fn initialize_narrow_environment() -> c_int { 0 }
pub extern "win64" fn seh_filter_dll(_code: u32, _info: *mut c_void) -> c_int { 0 }
pub extern "win64" fn cexit() {}
pub extern "win64" fn c_exit(code: c_int) -> ! {
    eprintln!("=== TITLE CALLED c_exit({code}) ===
{}", std::backtrace::Backtrace::force_capture());
    std::process::exit(code)
}
pub extern "win64" fn c_abort() -> ! { std::process::abort() }
pub extern "win64" fn c_errno() -> *mut c_int {
    ERRNO_VAL.with(|e| e.as_ptr())
}
pub extern "win64" fn std_type_info_destroy_list(_head: *mut c_void) {}
pub extern "win64" fn c_specific_handler() -> i32 { 1 }

// --- Strings & Stdio ---
pub extern "win64" fn c_strlen(s: *const c_char) -> usize {
    if s.is_null() { 0 } else { unsafe { libc::strlen(s) } }
}
pub extern "win64" fn c_strcmp(a: *const c_char, b: *const c_char) -> c_int {
    unsafe { libc::strcmp(a, b) }
}
pub extern "win64" fn c_strncmp(a: *const c_char, b: *const c_char, n: usize) -> c_int {
    unsafe { libc::strncmp(a, b, n) }
}
pub extern "win64" fn c_strcpy_s(dst: *mut c_char, dst_sz: usize, src: *const c_char) -> c_int {
    if dst.is_null() || src.is_null() || dst_sz == 0 { return 22; }
    let len = unsafe { libc::strlen(src) };
    if len + 1 > dst_sz {
        unsafe { *dst = 0 };
        return 34;
    }
    unsafe { libc::memcpy(dst.cast(), src.cast(), len + 1) };
    0
}
pub extern "win64" fn c_isspace(c: c_int) -> c_int { unsafe { libc::isspace(c) } }
pub extern "win64" fn c_isdigit(c: c_int) -> c_int { unsafe { libc::isdigit(c) } }
pub extern "win64" fn c_isalpha(c: c_int) -> c_int { unsafe { libc::isalpha(c) } }
pub extern "win64" fn c_tolower(c: c_int) -> c_int { unsafe { libc::tolower(c) } }
pub extern "win64" fn c_toupper(c: c_int) -> c_int { unsafe { libc::toupper(c) } }

pub extern "win64" fn c_fwrite(ptr: *const c_void, size: usize, nmemb: usize, stream: *mut libc::FILE) -> usize {
    if stream.is_null() { return nmemb; }
    unsafe { libc::fwrite(ptr, size, nmemb, stream) }
}
pub extern "win64" fn c_fread(ptr: *mut c_void, size: usize, nmemb: usize, stream: *mut libc::FILE) -> usize {
    if stream.is_null() { return 0; }
    unsafe { libc::fread(ptr, size, nmemb, stream) }
}
pub extern "win64" fn c_fclose(stream: *mut libc::FILE) -> c_int {
    if stream.is_null() { 0 } else { unsafe { libc::fclose(stream) } }
}
pub extern "win64" fn c_fflush(stream: *mut libc::FILE) -> c_int {
    if stream.is_null() { 0 } else { unsafe { libc::fflush(stream) } }
}
pub extern "win64" fn c_fseeki64(stream: *mut libc::FILE, offset: i64, whence: c_int) -> c_int {
    if stream.is_null() { -1 } else { unsafe { libc::fseeko(stream, offset, whence) } }
}
pub extern "win64" fn c_ftelli64(stream: *mut libc::FILE) -> i64 {
    if stream.is_null() { -1 } else { unsafe { libc::ftello(stream) } }
}
pub extern "win64" fn acrt_iob_func(_idx: u32) -> *mut libc::FILE {
    static STD_DUMMY: MsvcFile = MsvcFile { ptr: std::ptr::null_mut(), base: std::ptr::null_mut(), cnt: 0, flags: 2, file: 2, charbuf: 0, bufsiz: 0, _pad: 0, tmpfname: std::ptr::null_mut(), lock: [0; 5], magic: 0x5649_4354_4649_4c45, host: std::ptr::null_mut() };
    &STD_DUMMY as *const MsvcFile as *mut libc::FILE
}
pub extern "win64" fn stdio_common_vsprintf(
    _opts: u64,
    buf: *mut c_char,
    buf_sz: usize,
    _fmt: *const c_char,
    _locale: *mut c_void,
    _va: *mut c_void,
) -> c_int {
    if !buf.is_null() && buf_sz > 0 {
        unsafe { *buf = 0 };
    }
    0
}
pub extern "win64" fn stdio_common_vsprintf_s(
    opts: u64,
    buf: *mut c_char,
    buf_sz: usize,
    fmt: *const c_char,
    locale: *mut c_void,
    va: *mut c_void,
) -> c_int {
    stdio_common_vsprintf(opts, buf, buf_sz, fmt, locale, va)
}

// --- Core Win32 Timing, Threads, Sync, Errors & Unwind ---
pub extern "win64" fn QueryPerformanceCounter(out: *mut i64) -> i32 {
    let start = START_INSTANT.get_or_init(Instant::now);
    if !out.is_null() {
        unsafe { *out = start.elapsed().as_nanos() as i64 / 100 };
    }
    1
}
pub extern "win64" fn QueryPerformanceFrequency(out: *mut i64) -> i32 {
    if !out.is_null() {
        unsafe { *out = 10_000_000 };
    }
    1
}
pub extern "win64" fn GetSystemTimeAsFileTime(out: *mut u64) {
    if !out.is_null() {
        let unix_100ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64 / 100)
            .unwrap_or(0);
        unsafe { *out = unix_100ns + 116_444_736_000_000_000 };
    }
}
pub extern "win64" fn GetTickCount64() -> u64 {
    START_INSTANT.get_or_init(Instant::now).elapsed().as_millis() as u64
}
pub extern "win64" fn GetCurrentProcessId() -> u32 {
    std::process::id()
}
pub extern "win64" fn GetCurrentThreadId() -> u32 {
    unsafe { libc::syscall(libc::SYS_gettid) as u32 }
}
pub extern "win64" fn GetCurrentProcess() -> isize { -1 }
pub extern "win64" fn GetCurrentThread() -> isize { -2 }
pub extern "win64" fn IsProcessorFeaturePresent(feature: u32) -> i32 {
    match feature {
        // PF_XMMI64_INSTRUCTIONS_AVAILABLE (6), PF_SSE3 (13), PF_XSAVE (17), PF_AVX (28), PF_AVX2 (29)
        6 | 10 | 13 | 17 | 28 | 29 => 1,
        _ => 0,
    }
}
pub extern "win64" fn GetLastError() -> u32 { LAST_ERROR.with(|e| e.get()) }
pub extern "win64" fn SetLastError(err: u32) { LAST_ERROR.with(|e| e.set(err)) }
pub extern "win64" fn IsDebuggerPresent() -> i32 { 0 }
pub extern "win64" fn UnhandledExceptionFilter(_info: *mut c_void) -> i32 { 1 }
pub extern "win64" fn SetUnhandledExceptionFilter(_handler: usize) -> usize { 0 }
pub extern "win64" fn RaiseException(code: u32, _flags: u32, _n: u32, _args: *const usize) {
    tracing::warn!(code = format_args!("{code:#x}"), "title called RaiseException");
}

struct ReentrantCs {
    state: Mutex<(u64, u32)>,
    cv: std::sync::Condvar,
}

fn host_tid() -> u64 {
    unsafe { libc::syscall(libc::SYS_gettid) as u64 }
}

static CS_MAP: std::sync::OnceLock<Mutex<std::collections::HashMap<usize, std::sync::Arc<ReentrantCs>>>> = std::sync::OnceLock::new();
fn get_cs(addr: usize) -> std::sync::Arc<ReentrantCs> {
    let map = CS_MAP.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    g.entry(addr).or_insert_with(|| std::sync::Arc::new(ReentrantCs {
        state: Mutex::new((0, 0)),
        cv: std::sync::Condvar::new(),
    })).clone()
}

pub extern "win64" fn InitializeCriticalSection(cs: *mut usize) {
    if cs.is_null() { return; }
    let _ = get_cs(cs as usize);
}
pub extern "win64" fn InitializeCriticalSectionAndSpinCount(cs: *mut usize, _spin: u32) -> i32 {
    InitializeCriticalSection(cs);
    1
}
pub extern "win64" fn InitializeCriticalSectionEx(cs: *mut usize, _spin: u32, _flags: u32) -> i32 {
    InitializeCriticalSection(cs);
    1
}
pub extern "win64" fn EnterCriticalSection(cs: *mut usize) {
    if cs.is_null() { return; }
    let tid = host_tid();
    let obj = get_cs(cs as usize);
    let mut g = obj.state.lock().unwrap_or_else(|e| e.into_inner());
    while g.0 != 0 && g.0 != tid {
        g = obj.cv.wait(g).unwrap_or_else(|e| e.into_inner());
    }
    g.0 = tid;
    g.1 += 1;
}
pub extern "win64" fn TryEnterCriticalSection(cs: *mut usize) -> i32 {
    if cs.is_null() { return 0; }
    let tid = host_tid();
    let obj = get_cs(cs as usize);
    let mut g = obj.state.lock().unwrap_or_else(|e| e.into_inner());
    if g.0 == 0 || g.0 == tid {
        g.0 = tid;
        g.1 += 1;
        1
    } else {
        0
    }
}
pub extern "win64" fn LeaveCriticalSection(cs: *mut usize) {
    if cs.is_null() { return; }
    let tid = host_tid();
    let obj = get_cs(cs as usize);
    let mut g = obj.state.lock().unwrap_or_else(|e| e.into_inner());
    if g.0 == tid && g.1 > 0 {
        g.1 -= 1;
        if g.1 == 0 {
            g.0 = 0;
            obj.cv.notify_one();
        }
    }
}
pub extern "win64" fn DeleteCriticalSection(cs: *mut usize) {
    if cs.is_null() { return; }
    if let Some(map) = CS_MAP.get() {
        map.lock().unwrap_or_else(|e| e.into_inner()).remove(&(cs as usize));
    }
}

static SRW_MAP: std::sync::OnceLock<Mutex<std::collections::HashMap<usize, std::sync::Arc<(Mutex<i32>, std::sync::Condvar)>>>> = std::sync::OnceLock::new();
fn get_srw(addr: usize) -> std::sync::Arc<(Mutex<i32>, std::sync::Condvar)> {
    let map = SRW_MAP.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    g.entry(addr).or_insert_with(|| std::sync::Arc::new((Mutex::new(0), std::sync::Condvar::new()))).clone()
}
pub extern "win64" fn InitializeSRWLock(lock: *mut usize) {
    if !lock.is_null() { unsafe { *lock = 0 }; }
}
pub extern "win64" fn AcquireSRWLockExclusive(lock: *mut usize) {
    if lock.is_null() { return; }
    let obj = get_srw(lock as usize);
    let mut g = obj.0.lock().unwrap_or_else(|e| e.into_inner());
    while *g != 0 {
        g = obj.1.wait(g).unwrap_or_else(|e| e.into_inner());
    }
    *g = -1;
}
pub extern "win64" fn TryAcquireSRWLockExclusive(lock: *mut usize) -> u8 {
    if lock.is_null() { return 0; }
    let obj = get_srw(lock as usize);
    let mut g = obj.0.lock().unwrap_or_else(|e| e.into_inner());
    if *g == 0 { *g = -1; 1 } else { 0 }
}
pub extern "win64" fn ReleaseSRWLockExclusive(lock: *mut usize) {
    if lock.is_null() { return; }
    let obj = get_srw(lock as usize);
    let mut g = obj.0.lock().unwrap_or_else(|e| e.into_inner());
    if *g == -1 {
        *g = 0;
        obj.1.notify_all();
    }
}
pub extern "win64" fn AcquireSRWLockShared(lock: *mut usize) {
    if lock.is_null() { return; }
    let obj = get_srw(lock as usize);
    let mut g = obj.0.lock().unwrap_or_else(|e| e.into_inner());
    while *g < 0 {
        g = obj.1.wait(g).unwrap_or_else(|e| e.into_inner());
    }
    *g += 1;
}
pub extern "win64" fn ReleaseSRWLockShared(lock: *mut usize) {
    if lock.is_null() { return; }
    let obj = get_srw(lock as usize);
    let mut g = obj.0.lock().unwrap_or_else(|e| e.into_inner());
    if *g > 0 {
        *g -= 1;
        if *g == 0 {
            obj.1.notify_all();
        }
    }
}
pub extern "win64" fn InitializeSListHead(head: *mut [u64; 2]) {
if !head.is_null() { unsafe { *head = [0, 0] }; }
}
pub extern "win64" fn RtlCaptureContext(_ctx: *mut c_void) {}
pub extern "win64" fn RtlLookupFunctionEntry(_pc: usize, _base: *mut usize, _hist: *mut c_void) -> usize { 0 }
pub extern "win64" fn RtlVirtualUnwind(
_handler_type: u32,
_image_base: usize,
_control_pc: usize,
_func_entry: usize,
_context: *mut c_void,
_handler_data: *mut usize,
_establisher_frame: *mut usize,
_nonvolatile_ctx: *mut c_void,
) -> usize {
0
}

pub extern "win64" fn c_wcslen(s: *const u16) -> usize {
    if s.is_null() { 0 } else { (0..).take_while(|&i| unsafe { *s.add(i) } != 0).count() }
}
pub extern "win64" fn c_strchr(s: *const c_char, c: c_int) -> *mut c_char {
    if s.is_null() { std::ptr::null_mut() } else { unsafe { libc::strchr(s, c) } }
}
pub extern "win64" fn c_strtok_s(s: *mut c_char, delim: *const c_char, ctx: *mut *mut c_char) -> *mut c_char {
    if delim.is_null() || ctx.is_null() { return std::ptr::null_mut(); }
    unsafe { libc::strtok_r(s, delim, ctx) }
}


pub extern "win64" fn c_stricmp(a: *const c_char, b: *const c_char) -> c_int {
    if a.is_null() || b.is_null() { return 0; }
    unsafe { libc::strcasecmp(a, b) }
}
pub extern "win64" fn c_wcscmp(a: *const u16, b: *const u16) -> c_int {
    if a.is_null() || b.is_null() { return 0; }
    let mut i = 0usize;
    loop {
        let ca = unsafe { *a.add(i) };
        let cb = unsafe { *b.add(i) };
        if ca != cb || ca == 0 { return (ca as i32) - (cb as i32); }
        i += 1;
    }
}
pub extern "win64" fn c_wcscat_s(dst: *mut u16, dst_sz: usize, src: *const u16) -> c_int {
    if dst.is_null() || src.is_null() || dst_sz == 0 { return 22; }
    let dlen = c_wcslen(dst);
    let slen = c_wcslen(src);
    if dlen + slen + 1 > dst_sz { return 34; }
    unsafe { std::ptr::copy_nonoverlapping(src, dst.add(dlen), slen + 1) };
    0
}
pub extern "win64" fn c_wcsncpy(dst: *mut u16, src: *const u16, n: usize) -> *mut u16 {
    if dst.is_null() || src.is_null() || n == 0 { return dst; }
    let mut i = 0usize;
    while i < n {
        let ch = unsafe { *src.add(i) };
        unsafe { *dst.add(i) = ch };
        i += 1;
        if ch == 0 { break; }
    }
    while i < n {
        unsafe { *dst.add(i) = 0 };
        i += 1;
    }
    dst
}
pub extern "win64" fn stdio_common_vswprintf(
    _opts: u64,
    buf: *mut u16,
    buf_sz: usize,
    fmt: *const u16,
    _locale: *mut c_void,
    va: *const usize,
) -> c_int {
    if fmt.is_null() { return -1; }
    let flen = c_wcslen(fmt);
    let fslice = unsafe { std::slice::from_raw_parts(fmt, flen) };
    let fstr = String::from_utf16_lossy(fslice);
    let mut out = String::new();
    let mut chars = fstr.chars().peekable();
    let mut arg_idx = 0usize;
    let next_arg = |idx: &mut usize| -> usize {
        if va.is_null() { return 0; }
        let v = unsafe { *va.add(*idx) };
        *idx += 1;
        v
    };
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        if chars.peek() == Some(&'%') {
            chars.next();
            out.push('%');
            continue;
        }
        let mut long_mod = false;
        let mut short_mod = false;
        while let Some(&c) = chars.peek() {
            if c.is_ascii_digit() || c == '-' || c == '+' || c == '.' || c == '0' || c == '#' {
                chars.next();
            } else if c == 'l' {
                long_mod = true;
                chars.next();
            } else if c == 'h' {
                short_mod = true;
                chars.next();
            } else if c == 'z' || c == 'I' {
                chars.next();
            } else {
                break;
            }
        }
        let Some(spec) = chars.next() else { break };
        let val = next_arg(&mut arg_idx);
        match spec {
            's' | 'S' => {
                if val > 0x10000 {
                    if (spec == 's' && !short_mod) || (spec == 'S' && long_mod) {
                        let p = val as *const u16;
                        let l = c_wcslen(p);
                        out.push_str(&String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, l) }));
                    } else {
                        let p = val as *const c_char;
                        out.push_str(&unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy());
                    }
                }
            }
            'd' | 'i' => out.push_str(&(val as i64).to_string()),
            'u' => out.push_str(&(val as u64).to_string()),
            'x' => out.push_str(&format!("{:x}", val)),
            'X' => out.push_str(&format!("{:X}", val)),
            'p' => out.push_str(&format!("{:016X}", val)),
            'c' | 'C' => {
                if let Some(c) = char::from_u32(val as u32) { out.push(c); }
            }
            _ => {}
        }
    }
    let utf16: Vec<u16> = out.encode_utf16().collect();
    if !buf.is_null() && buf_sz > 0 {
        let n = utf16.len().min(buf_sz - 1);
        unsafe {
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), buf, n);
            *buf.add(n) = 0;
        }
    }
    utf16.len() as c_int
}


pub extern "win64" fn c_wfsopen(path: *const u16, mode: *const u16, _shflag: c_int) -> *mut libc::FILE {
    super::win32_linux::c_wfopen(path, mode)
}
pub extern "win64" fn c_fsopen(path: *const c_char, mode: *const c_char, _shflag: c_int) -> *mut libc::FILE {
    super::win32_linux::c_fopen(path, mode)
}
pub extern "win64" fn c_wcsnicmp(a: *const u16, b: *const u16, n: usize) -> c_int {
    if a.is_null() || b.is_null() || n == 0 { return 0; }
    for i in 0..n {
        let ca = char::from_u32(unsafe { *a.add(i) } as u32).unwrap_or(' ').to_ascii_lowercase() as i32;
        let cb = char::from_u32(unsafe { *b.add(i) } as u32).unwrap_or(' ').to_ascii_lowercase() as i32;
        if ca != cb || ca == 0 { return ca - cb; }
    }
    0
}
pub extern "win64" fn c_rand() -> c_int { unsafe { libc::rand() & 0x7fff } }
pub extern "win64" fn c_srand(seed: u32) { unsafe { libc::srand(seed) } }


#[repr(C)]
pub struct MsvcFile {
    pub ptr: *mut u8,
    pub base: *mut u8,
    pub cnt: i32,
    pub flags: i32,
    pub file: i32,
    pub charbuf: i32,
    pub bufsiz: i32,
    pub _pad: u32,
    pub tmpfname: *mut u8,
    pub lock: [u64; 5],
    pub magic: u64,
    pub host: *mut libc::FILE,
}
unsafe impl Sync for MsvcFile {}

static mut STREAM_PTRS: [usize; 3] = [0; 3];
static mut FILE_SCRATCH: [u8; 4096] = [0; 4096];
static mut DUMMY_PTR: usize = 0;
static mut DUMMY_BASE: usize = 0;
static mut DUMMY_CNT: i32 = 0;

unsafe fn wrap_host_file(host: *mut libc::FILE) -> *mut libc::FILE {
    if host.is_null() { return std::ptr::null_mut(); }
    let mf = Box::new(MsvcFile {
        ptr: unsafe { (&raw mut FILE_SCRATCH).cast() },
        base: unsafe { (&raw mut FILE_SCRATCH).cast() },
        cnt: 0,
        flags: 0x83,
        file: unsafe { libc::fileno(host) },
        charbuf: 0,
        bufsiz: 4096,
        _pad: 0,
        tmpfname: std::ptr::null_mut(),
        lock: [0; 5],
        magic: 0x5649_4354_4649_4c45,
        host,
    });
    Box::into_raw(mf).cast()
}

unsafe fn unwrap_host_file(stream: *mut libc::FILE) -> *mut libc::FILE {
    if (stream as usize) < 0x10000 { return std::ptr::null_mut(); }
    let mf = stream as *mut MsvcFile;
    if unsafe { (*mf).magic } == 0x5649_4354_4649_4c45 { unsafe { (*mf).host } } else { std::ptr::null_mut() }
}


pub extern "win64" fn msvc_wfopen_s(out: *mut *mut libc::FILE, path: *const u16, mode: *const u16) -> c_int {
    if out.is_null() { return 22; }
    let f = msvc_wfsopen(path, mode, 0);
    unsafe { *out = f };
    if f.is_null() { 2 } else { 0 }
}
pub extern "win64" fn msvc_fopen_s(out: *mut *mut libc::FILE, path: *const c_char, mode: *const c_char) -> c_int {
    if out.is_null() { return 22; }
    let f = msvc_fsopen(path, mode, 0);
    unsafe { *out = f };
    if f.is_null() { 2 } else { 0 }
}

pub extern "win64" fn msvc_wfsopen(path: *const u16, mode: *const u16, _sh: c_int) -> *mut libc::FILE {
    let host = super::win32_linux::c_wfopen(path, mode);
    unsafe { wrap_host_file(host) }
}
pub extern "win64" fn msvc_wfopen(path: *const u16, mode: *const u16) -> *mut libc::FILE {
    msvc_wfsopen(path, mode, 0)
}
pub extern "win64" fn msvc_fsopen(path: *const c_char, mode: *const c_char, _sh: c_int) -> *mut libc::FILE {
    let host = super::win32_linux::c_fopen(path, mode);
    unsafe { wrap_host_file(host) }
}
pub extern "win64" fn msvc_fopen(path: *const c_char, mode: *const c_char) -> *mut libc::FILE {
    msvc_fsopen(path, mode, 0)
}
pub extern "win64" fn msvc_fread(ptr: *mut c_void, size: usize, nmemb: usize, stream: *mut libc::FILE) -> usize {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { 0 } else { unsafe { libc::fread(ptr, size, nmemb, h) } }
}
pub extern "win64" fn msvc_fwrite(ptr: *const c_void, size: usize, nmemb: usize, stream: *mut libc::FILE) -> usize {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { nmemb } else { unsafe { libc::fwrite(ptr, size, nmemb, h) } }
}
pub extern "win64" fn msvc_fgetc(stream: *mut libc::FILE) -> c_int {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { -1 } else { unsafe { libc::fgetc(h) } }
}
pub extern "win64" fn msvc_fgetwc(stream: *mut libc::FILE) -> u16 {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { return 0xFFFF; }
    let mut b = [0u8; 2];
    if unsafe { libc::fread(b.as_mut_ptr().cast(), 1, 2, h) } == 2 {
        u16::from_le_bytes(b)
    } else {
        0xFFFF
    }
}
pub extern "win64" fn msvc_fseek(stream: *mut libc::FILE, offset: i64, whence: c_int) -> c_int {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { -1 } else { unsafe { libc::fseeko(h, offset, whence) } }
}
pub extern "win64" fn msvc_ftell(stream: *mut libc::FILE) -> i64 {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { -1 } else { unsafe { libc::ftello(h) } }
}
pub extern "win64" fn msvc_fclose(stream: *mut libc::FILE) -> c_int {
    if stream.is_null() { return 0; }
    let mf = unsafe { Box::from_raw(stream as *mut MsvcFile) };
    if !mf.host.is_null() { unsafe { libc::fclose(mf.host) } } else { 0 }
}
pub extern "win64" fn msvc_lock_file(_stream: *mut libc::FILE) {}
pub extern "win64" fn msvc_unlock_file(_stream: *mut libc::FILE) {}
pub extern "win64" fn msvc_get_stream_buffer_pointers(
    stream: *mut MsvcFile,
    p_first: *mut usize,
    p_next: *mut usize,
    p_cnt: *mut usize,
) -> *mut usize {
    unsafe {
        let base_ptr = if !stream.is_null() { (stream as usize) + 8 } else { &raw mut DUMMY_BASE as usize };
        let next_ptr = if !stream.is_null() { stream as usize } else { &raw mut DUMMY_PTR as usize };
        let cnt_ptr = if !stream.is_null() { (stream as usize) + 16 } else { &raw mut DUMMY_CNT as usize };
        if !p_first.is_null() { *p_first = base_ptr; }
        if !p_next.is_null() { *p_next = next_ptr; }
        if !p_cnt.is_null() { *p_cnt = cnt_ptr; }
        let p = &raw mut STREAM_PTRS as *mut usize;
        p.write(next_ptr);
        p.add(1).write(base_ptr);
        p.add(2).write(cnt_ptr);
        p
    }
}


pub extern "win64" fn msvc_fflush(stream: *mut libc::FILE) -> c_int {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { 0 } else { unsafe { libc::fflush(h) } }
}
pub extern "win64" fn msvc_feof(stream: *mut libc::FILE) -> c_int {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { 1 } else { unsafe { libc::feof(h) } }
}
pub extern "win64" fn msvc_ferror(stream: *mut libc::FILE) -> c_int {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { 0 } else { unsafe { libc::ferror(h) } }
}
pub extern "win64" fn msvc_clearerr(stream: *mut libc::FILE) {
    let h = unsafe { unwrap_host_file(stream) };
    if !h.is_null() { unsafe { libc::clearerr(h) }; }
}
pub extern "win64" fn msvc_fgets(buf: *mut c_char, n: c_int, stream: *mut libc::FILE) -> *mut c_char {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() || buf.is_null() || n <= 0 { std::ptr::null_mut() } else { unsafe { libc::fgets(buf, n, h) } }
}
pub extern "win64" fn msvc_fputs(s: *const c_char, stream: *mut libc::FILE) -> c_int {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() || s.is_null() { 0 } else { unsafe { libc::fputs(s, h) } }
}
pub extern "win64" fn msvc_fileno(stream: *mut libc::FILE) -> c_int {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { -1 } else { unsafe { libc::fileno(h) } }
}


pub extern "win64" fn msvc_fputc(c: c_int, stream: *mut libc::FILE) -> c_int {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { c } else { unsafe { libc::fputc(c, h) } }
}
pub extern "win64" fn msvc_fputwc(c: u16, stream: *mut libc::FILE) -> u16 {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { return c; }
    let b = c.to_le_bytes();
    if unsafe { libc::fwrite(b.as_ptr().cast(), 1, 2, h) } == 2 { c } else { 0xFFFF }
}
pub extern "win64" fn msvc_ungetc(c: c_int, stream: *mut libc::FILE) -> c_int {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() { -1 } else { unsafe { libc::ungetc(c, h) } }
}
pub extern "win64" fn msvc_ungetwc(c: u16, stream: *mut libc::FILE) -> u16 {
    let h = unsafe { unwrap_host_file(stream) };
    if h.is_null() || c == 0xFFFF { return 0xFFFF; }
    if unsafe { libc::fseeko(h, -2, libc::SEEK_CUR) } == 0 { c } else { 0xFFFF }
}
pub extern "win64" fn msvc_setvbuf(_stream: *mut libc::FILE, _buf: *mut c_char, _mode: c_int, _size: usize) -> c_int { 0 }
pub extern "win64" fn msvc_fgetpos(stream: *mut libc::FILE, pos: *mut i64) -> c_int {
    if pos.is_null() { return -1; }
    let p = msvc_ftell(stream);
    if p < 0 { -1 } else { unsafe { *pos = p }; 0 }
}
pub extern "win64" fn msvc_fsetpos(stream: *mut libc::FILE, pos: *const i64) -> c_int {
    if pos.is_null() { return -1; }
    msvc_fseek(stream, unsafe { *pos }, libc::SEEK_SET)
}
pub extern "win64" fn c_beginthreadex(
    sa: *mut c_void,
    stack: usize,
    start: usize,
    arg: usize,
    flags: u32,
    tid: *mut u32,
) -> isize {
    super::win32_linux::CreateThread(sa, stack, start, arg, flags, tid)
}
pub extern "win64" fn c_endthreadex(code: u32) {
    unsafe { libc::pthread_exit(code as usize as *mut c_void) };
}
pub extern "win64" fn c_adjust_pointer(this_ptr: *mut u8, offset: isize) -> *mut u8 {
    if this_ptr.is_null() { std::ptr::null_mut() } else { unsafe { this_ptr.offset(offset) } }
}
pub extern "win64" fn c_uncaught_exceptions() -> c_int { 0 }

pub(crate) fn module() -> HleModule {
HleModule {
name: "ucrt_linux",
dlls: &[
"kernel32.dll",
"vcruntime140.dll",
"api-ms-win-crt-heap-l1-1-0.dll",
"api-ms-win-crt-runtime-l1-1-0.dll",
"api-ms-win-crt-string-l1-1-0.dll",
"api-ms-win-crt-stdio-l1-1-0.dll",
"api-ms-win-crt-filesystem-l1-1-0.dll",
"api-ms-win-crt-utility-l1-1-0.dll",
"api-ms-win-core-heap-l1-1-0.dll",
"api-ms-win-core-heap-l2-1-0.dll",
"api-ms-win-core-profile-l1-1-0.dll",
"api-ms-win-core-sysinfo-l1-1-0.dll",
"api-ms-win-core-sysinfo-l1-2-0.dll",
"api-ms-win-core-processthreads-l1-1-0.dll",
"api-ms-win-core-processthreads-l1-1-1.dll",
"api-ms-win-core-synch-l1-1-0.dll",
"api-ms-win-core-synch-l1-2-0.dll",
"api-ms-win-core-errorhandling-l1-1-0.dll",
"api-ms-win-core-errorhandling-l1-1-1.dll",
"api-ms-win-core-debug-l1-1-0.dll",
"api-ms-win-core-interlocked-l1-1-0.dll",
"api-ms-win-core-rtlsupport-l1-1-0.dll",
],
exports: vec![
HleExport { name: "_wfopen_s", address: msvc_wfopen_s as *const () as usize },
HleExport { name: "fopen_s", address: msvc_fopen_s as *const () as usize },
HleExport { name: "fputc", address: msvc_fputc as *const () as usize },
HleExport { name: "fputwc", address: msvc_fputwc as *const () as usize },
HleExport { name: "ungetc", address: msvc_ungetc as *const () as usize },
HleExport { name: "ungetwc", address: msvc_ungetwc as *const () as usize },
HleExport { name: "setvbuf", address: msvc_setvbuf as *const () as usize },
HleExport { name: "fgetpos", address: msvc_fgetpos as *const () as usize },
HleExport { name: "fsetpos", address: msvc_fsetpos as *const () as usize },
HleExport { name: "_beginthreadex", address: c_beginthreadex as *const () as usize },
HleExport { name: "_endthreadex", address: c_endthreadex as *const () as usize },
HleExport { name: "__AdjustPointer", address: c_adjust_pointer as *const () as usize },
HleExport { name: "__uncaught_exception", address: c_uncaught_exceptions as *const () as usize },
HleExport { name: "__uncaught_exceptions", address: c_uncaught_exceptions as *const () as usize },
HleExport { name: "_fileno", address: msvc_fileno as *const () as usize },
HleExport { name: "fputs", address: msvc_fputs as *const () as usize },
HleExport { name: "fgets", address: msvc_fgets as *const () as usize },
HleExport { name: "clearerr", address: msvc_clearerr as *const () as usize },
HleExport { name: "ferror", address: msvc_ferror as *const () as usize },
HleExport { name: "feof", address: msvc_feof as *const () as usize },
HleExport { name: "_wfopen", address: msvc_wfopen as *const () as usize },
HleExport { name: "fopen", address: msvc_fopen as *const () as usize },
HleExport { name: "fgetc", address: msvc_fgetc as *const () as usize },
HleExport { name: "fgetwc", address: msvc_fgetwc as *const () as usize },
HleExport { name: "fseek", address: msvc_fseek as *const () as usize },
HleExport { name: "ftell", address: msvc_ftell as *const () as usize },
HleExport { name: "_lock_file", address: msvc_lock_file as *const () as usize },
HleExport { name: "_unlock_file", address: msvc_unlock_file as *const () as usize },
HleExport { name: "_get_stream_buffer_pointers", address: msvc_get_stream_buffer_pointers as *const () as usize },
HleExport { name: "_wfsopen", address: msvc_wfsopen as *const () as usize },
HleExport { name: "_fsopen", address: msvc_fsopen as *const () as usize },
HleExport { name: "_wcsnicmp", address: c_wcsnicmp as *const () as usize },
HleExport { name: "rand", address: c_rand as *const () as usize },
HleExport { name: "srand", address: c_srand as *const () as usize },
HleExport { name: "wcslen", address: c_wcslen as *const () as usize },
HleExport { name: "strchr", address: c_strchr as *const () as usize },
HleExport { name: "strtok_s", address: c_strtok_s as *const () as usize },
HleExport { name: "_stricmp", address: c_stricmp as *const () as usize },
HleExport { name: "wcscmp", address: c_wcscmp as *const () as usize },
HleExport { name: "wcscat_s", address: c_wcscat_s as *const () as usize },
HleExport { name: "wcsncpy", address: c_wcsncpy as *const () as usize },
HleExport { name: "__stdio_common_vswprintf", address: stdio_common_vswprintf as *const () as usize },
HleExport { name: "__stdio_common_vswprintf_s", address: stdio_common_vswprintf as *const () as usize },
HleExport { name: "malloc", address: c_malloc as *const () as usize },
HleExport { name: "free", address: c_free as *const () as usize },
HleExport { name: "calloc", address: c_calloc as *const () as usize },
HleExport { name: "realloc", address: c_realloc as *const () as usize },
HleExport { name: "_aligned_malloc", address: c_aligned_malloc as *const () as usize },
HleExport { name: "_aligned_free", address: c_free as *const () as usize },
HleExport { name: "memcpy", address: c_memcpy as *const () as usize },
HleExport { name: "memmove", address: c_memmove as *const () as usize },
HleExport { name: "memset", address: c_memset as *const () as usize },
HleExport { name: "memcmp", address: c_memcmp as *const () as usize },
HleExport { name: "GetProcessHeap", address: GetProcessHeap as *const () as usize },
HleExport { name: "HeapAlloc", address: HeapAlloc as *const () as usize },
HleExport { name: "HeapReAlloc", address: HeapReAlloc as *const () as usize },
HleExport { name: "HeapFree", address: HeapFree as *const () as usize },
HleExport { name: "_initterm", address: initterm as *const () as usize },
HleExport { name: "_initterm_e", address: initterm_e as *const () as usize },
HleExport { name: "_initialize_onexit_table", address: initialize_onexit_table as *const () as usize },
HleExport { name: "_execute_onexit_table", address: execute_onexit_table as *const () as usize },
HleExport { name: "_register_onexit_function", address: register_onexit_function as *const () as usize },
HleExport { name: "_configure_narrow_argv", address: configure_narrow_argv as *const () as usize },
HleExport { name: "_initialize_narrow_environment", address: initialize_narrow_environment as *const () as usize },
HleExport { name: "_seh_filter_dll", address: seh_filter_dll as *const () as usize },
HleExport { name: "_cexit", address: cexit as *const () as usize },
HleExport { name: "_exit", address: c_exit as *const () as usize },
HleExport { name: "exit", address: c_exit as *const () as usize },
HleExport { name: "abort", address: c_abort as *const () as usize },
HleExport { name: "_errno", address: c_errno as *const () as usize },
HleExport { name: "__std_type_info_destroy_list", address: std_type_info_destroy_list as *const () as usize },
HleExport { name: "__C_specific_handler", address: c_specific_handler as *const () as usize },
HleExport { name: "strlen", address: c_strlen as *const () as usize },
HleExport { name: "strcmp", address: c_strcmp as *const () as usize },
HleExport { name: "strncmp", address: c_strncmp as *const () as usize },
HleExport { name: "strcpy_s", address: c_strcpy_s as *const () as usize },
HleExport { name: "isspace", address: c_isspace as *const () as usize },
HleExport { name: "isdigit", address: c_isdigit as *const () as usize },
HleExport { name: "isalpha", address: c_isalpha as *const () as usize },
HleExport { name: "tolower", address: c_tolower as *const () as usize },
HleExport { name: "toupper", address: c_toupper as *const () as usize },
HleExport { name: "fwrite", address: msvc_fwrite as *const () as usize },
HleExport { name: "fread", address: msvc_fread as *const () as usize },
HleExport { name: "fclose", address: msvc_fclose as *const () as usize },
HleExport { name: "fflush", address: msvc_fflush as *const () as usize },
HleExport { name: "_fseeki64", address: msvc_fseek as *const () as usize },
HleExport { name: "_ftelli64", address: msvc_ftell as *const () as usize },
HleExport { name: "__acrt_iob_func", address: acrt_iob_func as *const () as usize },
HleExport { name: "__stdio_common_vsprintf", address: stdio_common_vsprintf as *const () as usize },
HleExport { name: "__stdio_common_vsprintf_s", address: stdio_common_vsprintf_s as *const () as usize },
HleExport { name: "QueryPerformanceCounter", address: QueryPerformanceCounter as *const () as usize },
HleExport { name: "QueryPerformanceFrequency", address: QueryPerformanceFrequency as *const () as usize },
HleExport { name: "GetSystemTimeAsFileTime", address: GetSystemTimeAsFileTime as *const () as usize },
HleExport { name: "GetTickCount64", address: GetTickCount64 as *const () as usize },
HleExport { name: "GetCurrentProcessId", address: GetCurrentProcessId as *const () as usize },
HleExport { name: "GetCurrentThreadId", address: GetCurrentThreadId as *const () as usize },
HleExport { name: "GetCurrentProcess", address: GetCurrentProcess as *const () as usize },
HleExport { name: "GetCurrentThread", address: GetCurrentThread as *const () as usize },
HleExport { name: "IsProcessorFeaturePresent", address: IsProcessorFeaturePresent as *const () as usize },
HleExport { name: "GetLastError", address: GetLastError as *const () as usize },
HleExport { name: "SetLastError", address: SetLastError as *const () as usize },
HleExport { name: "IsDebuggerPresent", address: IsDebuggerPresent as *const () as usize },
HleExport { name: "UnhandledExceptionFilter", address: UnhandledExceptionFilter as *const () as usize },
HleExport { name: "SetUnhandledExceptionFilter", address: SetUnhandledExceptionFilter as *const () as usize },
HleExport { name: "RaiseException", address: RaiseException as *const () as usize },
HleExport { name: "InitializeCriticalSection", address: InitializeCriticalSection as *const () as usize },
HleExport { name: "InitializeCriticalSectionAndSpinCount", address: InitializeCriticalSectionAndSpinCount as *const () as usize },
HleExport { name: "InitializeCriticalSectionEx", address: InitializeCriticalSectionEx as *const () as usize },
HleExport { name: "EnterCriticalSection", address: EnterCriticalSection as *const () as usize },
HleExport { name: "LeaveCriticalSection", address: LeaveCriticalSection as *const () as usize },
HleExport { name: "DeleteCriticalSection", address: DeleteCriticalSection as *const () as usize },
HleExport { name: "InitializeSRWLock", address: InitializeSRWLock as *const () as usize },
HleExport { name: "AcquireSRWLockExclusive", address: AcquireSRWLockExclusive as *const () as usize },
HleExport { name: "ReleaseSRWLockExclusive", address: ReleaseSRWLockExclusive as *const () as usize },
HleExport { name: "AcquireSRWLockShared", address: AcquireSRWLockShared as *const () as usize },
HleExport { name: "ReleaseSRWLockShared", address: ReleaseSRWLockShared as *const () as usize },
HleExport { name: "InitializeSListHead", address: InitializeSListHead as *const () as usize },
HleExport { name: "RtlCaptureContext", address: RtlCaptureContext as *const () as usize },
HleExport { name: "RtlLookupFunctionEntry", address: RtlLookupFunctionEntry as *const () as usize },
HleExport { name: "strcspn", address: crt_strcspn as *const () as usize },
//HleExport { name: "strstr", address: crt_strstr as *const () as usize },
//HleExport { name: "strcpy", address: crt_strcpy as *const () as usize },
//HleExport { name: "strcat", address: crt_strcat as *const () as usize },
//HleExport { name: "strncpy", address: crt_strncpy as *const () as usize },
//HleExport { name: "strncat", address: crt_strncat as *const () as usize },
//HleExport { name: "strpbrk", address: crt_strpbrk as *const () as usize },
//HleExport { name: "strtok", address: crt_strtok as *const () as usize },
//HleExport { name: "strtol", address: crt_strtol as *const () as usize },
//HleExport { name: "strtoul", address: crt_strtoul as *const () as usize },
//HleExport { name: "strtod", address: crt_strtod as *const () as usize },
//HleExport { name: "strtof", address: crt_strtof as *const () as usize },
HleExport { name: "_strnicmp", address: crt_strnicmp as *const () as usize },
HleExport { name: "RtlVirtualUnwind", address: RtlVirtualUnwind as *const () as usize },
],
}
}

pub extern "win64" fn crt_strnicmp(a:*const i8,b:*const i8,n:usize)->i32{if a.is_null()||b.is_null(){0}else{unsafe{libc::strncasecmp(a,b,n)}}}

pub extern "win64" fn crt_strcspn(s:*const i8,r:*const i8)->usize{if s.is_null()||r.is_null(){0}else{unsafe{libc::strcspn(s,r)}}}
pub extern "win64" fn crt_strstr(h:*const i8,n:*const i8)->*mut i8{if h.is_null()||n.is_null(){std::ptr::null_mut()}else{unsafe{libc::strstr(h,n)}}}
pub extern "win64" fn crt_strcpy(d:*mut i8,s:*const i8)->*mut i8{if d.is_null()||s.is_null(){d}else{unsafe{libc::strcpy(d,s)}}}
pub extern "win64" fn crt_strcat(d:*mut i8,s:*const i8)->*mut i8{if d.is_null()||s.is_null(){d}else{unsafe{libc::strcat(d,s)}}}
pub extern "win64" fn crt_strncpy(d:*mut i8,s:*const i8,n:usize)->*mut i8{if d.is_null()||s.is_null(){d}else{unsafe{libc::strncpy(d,s,n)}}}
pub extern "win64" fn crt_strncat(d:*mut i8,s:*const i8,n:usize)->*mut i8{if d.is_null()||s.is_null(){d}else{unsafe{libc::strncat(d,s,n)}}}
pub extern "win64" fn crt_strpbrk(s:*const i8,a:*const i8)->*mut i8{if s.is_null()||a.is_null(){std::ptr::null_mut()}else{unsafe{libc::strpbrk(s,a)}}}
pub extern "win64" fn crt_strtok(s:*mut i8,d:*const i8)->*mut i8{if d.is_null(){std::ptr::null_mut()}else{thread_local!{static P:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};} P.with(|p|{let mut cur=if s.is_null(){p.get() as *mut i8}else{s};if cur.is_null(){return std::ptr::null_mut();}unsafe{cur=cur.add(libc::strspn(cur,d));if *cur==0{p.set(0);return std::ptr::null_mut();}let end=cur.add(libc::strcspn(cur,d));if *end!=0{*end=0;p.set(end.add(1) as usize);}else{p.set(0);}cur}})}}
pub extern "win64" fn crt_strtol(s:*const i8,e:*mut *mut i8,b:i32)->i32{if s.is_null(){0}else{unsafe{(libc::strtol(s,e,b).clamp(i32::MIN as i64, i32::MAX as i64)) as i32}}}
pub extern "win64" fn crt_strtoul(s:*const i8,e:*mut *mut i8,b:i32)->u32{if s.is_null(){0}else{unsafe{(libc::strtoul(s,e,b).min(u32::MAX as u64)) as u32}}}
pub extern "win64" fn crt_strtod(s:*const i8,e:*mut *mut i8)->f64{if s.is_null(){0.0}else{unsafe{libc::strtod(s,e)}}}
pub extern "win64" fn crt_strtof(s:*const i8,e:*mut *mut i8)->f32{if s.is_null(){0.0}else{unsafe{libc::strtof(s,e)}}}
