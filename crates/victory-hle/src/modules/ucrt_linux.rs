#![allow(non_snake_case, non_camel_case_types, clippy::not_unsafe_ptr_arg_deref)]

use std::cell::Cell;
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::{HleExport, HleModule};

thread_local! {
    static LAST_ERROR: Cell<u32> = const { Cell::new(0) };
    static ERRNO_VAL: Cell<c_int> = const { Cell::new(0) };
}

pub type NewHandler = unsafe extern "win64" fn(usize) -> c_int;
static NEW_HANDLER: AtomicUsize = AtomicUsize::new(0);
static NEW_MODE: AtomicI32 = AtomicI32::new(0);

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
pub extern "win64" fn HeapCreate(
    _options: u32,
    initial_size: usize,
    maximum_size: usize,
) -> *mut c_void {
    if maximum_size != 0 && initial_size > maximum_size {
        return std::ptr::null_mut();
    }
    GetProcessHeap()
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
type Win64Cmp = unsafe extern "win64" fn(*const c_void, *const c_void) -> c_int;
pub extern "win64" fn win64_qsort(base: *mut u8, nmemb: usize, size: usize, cmp: Option<Win64Cmp>) {
    let Some(cmp) = cmp else { return; };
    if base.is_null() || nmemb < 2 || size == 0 { return; }
    let mut idxs: Vec<usize> = (0..nmemb).collect();
    idxs.sort_by(|&a, &b| {
        let r = unsafe { cmp(base.add(a * size).cast(), base.add(b * size).cast()) };
        r.cmp(&0)
    });
    let orig = unsafe { std::slice::from_raw_parts(base, nmemb * size) }.to_vec();
    for (dst_i, &src_i) in idxs.iter().enumerate() {
        unsafe { std::ptr::copy_nonoverlapping(orig.as_ptr().add(src_i * size), base.add(dst_i * size), size); }
    }
}
pub extern "win64" fn win64_bsearch(key: *const c_void, base: *const u8, nmemb: usize, size: usize, cmp: Option<Win64Cmp>) -> *mut c_void {
    let Some(cmp) = cmp else { return std::ptr::null_mut(); };
    if key.is_null() || base.is_null() || nmemb == 0 || size == 0 { return std::ptr::null_mut(); }
    let (mut lo, mut hi) = (0usize, nmemb);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let elem = unsafe { base.add(mid * size) };
        let r = unsafe { cmp(key, elem.cast()) };
        if r == 0 { return elem.cast_mut().cast(); }
        else if r < 0 { hi = mid; }
        else { lo = mid + 1; }
    }
    std::ptr::null_mut()
}
pub extern "win64" fn c_strcpy(dst: *mut c_char, src: *const c_char) -> *mut c_char {
    if !dst.is_null() && !src.is_null() { unsafe { libc::strcpy(dst, src) }; }
    dst
}
pub extern "win64" fn c_strncpy(dst: *mut c_char, src: *const c_char, n: usize) -> *mut c_char {
    if !dst.is_null() && !src.is_null() { unsafe { libc::strncpy(dst, src, n) }; }
    dst
}
pub extern "win64" fn c_strcat(dst: *mut c_char, src: *const c_char) -> *mut c_char {
    if !dst.is_null() && !src.is_null() { unsafe { libc::strcat(dst, src) }; }
    dst
}
pub extern "win64" fn GetUserDefaultLocaleName(out: *mut u16, len: i32) -> i32 {
    let loc: [u16; 6] = [b'e' as u16, b'n' as u16, b'-' as u16, b'U' as u16, b'S' as u16, 0];
    if !out.is_null() && len >= 6 { unsafe { std::ptr::copy_nonoverlapping(loc.as_ptr(), out, 6); } }
    6
}
pub extern "win64" fn c_atoi(p: *const c_char) -> c_int { if p.is_null() { 0 } else { unsafe { libc::atoi(p) } } }
pub extern "win64" fn c_atol(p: *const c_char) -> i32 { if p.is_null() { 0 } else { unsafe { libc::atol(p) as i32 } } }
pub extern "win64" fn c_atoi64(p: *const c_char) -> i64 { if p.is_null() { 0 } else { unsafe { libc::atoll(p) } } }
pub extern "win64" fn c_atof(p: *const c_char) -> f64 { if p.is_null() { 0.0 } else { unsafe { libc::atof(p) } } }
pub extern "win64" fn c_strtol(p: *const c_char, end: *mut *mut c_char, base: c_int) -> i32 { if p.is_null() { 0 } else { unsafe { libc::strtol(p, end, base) as i32 } } }
pub extern "win64" fn c_strtoul(p: *const c_char, end: *mut *mut c_char, base: c_int) -> u32 { if p.is_null() { 0 } else { unsafe { libc::strtoul(p, end, base) as u32 } } }
pub extern "win64" fn c_strtoll(p: *const c_char, end: *mut *mut c_char, base: c_int) -> i64 { if p.is_null() { 0 } else { unsafe { libc::strtoll(p, end, base) } } }
pub extern "win64" fn c_strtoull(p: *const c_char, end: *mut *mut c_char, base: c_int) -> u64 { if p.is_null() { 0 } else { unsafe { libc::strtoull(p, end, base) } } }
pub extern "win64" fn c_strtod(p: *const c_char, end: *mut *mut c_char) -> f64 { if p.is_null() { 0.0 } else { unsafe { libc::strtod(p, end) } } }
pub extern "win64" fn c_strtof(p: *const c_char, end: *mut *mut c_char) -> f32 { if p.is_null() { 0.0 } else { unsafe { libc::strtof(p, end) } } }
pub extern "win64" fn acrt_iob_func(_idx: u32) -> *mut libc::FILE {
    static STD_DUMMY: MsvcFile = MsvcFile { ptr: std::ptr::null_mut(), base: std::ptr::null_mut(), cnt: 0, flags: 2, file: 2, charbuf: 0, bufsiz: 0, _pad: 0, tmpfname: std::ptr::null_mut(), lock: [0; 5], magic: 0x5649_4354_4649_4c45, host: std::ptr::null_mut() };
    &STD_DUMMY as *const MsvcFile as *mut libc::FILE
}
unsafe fn format_win64_va(fmt: *const c_char, mut va: *const u64) -> String {
    if fmt.is_null() { return String::new(); }
    let bytes = unsafe { std::ffi::CStr::from_ptr(fmt) }.to_bytes();
    let mut out = String::with_capacity(bytes.len() + 32);
    let mut i = 0;
    let next_u64 = |va: &mut *const u64| -> u64 {
        if (*va).is_null() { return 0; }
        let v = unsafe { **va };
        *va = unsafe { (*va).add(1) };
        v
    };
    while i < bytes.len() {
        if bytes[i] != b'%' {
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        i += 1;
        if i < bytes.len() && bytes[i] == b'%' { out.push('%'); i += 1; continue; }
        let mut zero_pad = false;
        while i < bytes.len() && matches!(bytes[i], b'-' | b'+' | b' ' | b'#' | b'0') {
            if bytes[i] == b'0' { zero_pad = true; }
            i += 1;
        }
        let mut width: usize = 0;
        if i < bytes.len() && bytes[i] == b'*' { width = next_u64(&mut va) as usize; i += 1; }
        else { while i < bytes.len() && bytes[i].is_ascii_digit() { width = width * 10 + (bytes[i] - b'0') as usize; i += 1; } }
        let mut prec: Option<usize> = None;
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            let mut pr = 0usize;
            if i < bytes.len() && bytes[i] == b'*' { pr = next_u64(&mut va) as usize; i += 1; }
            else { while i < bytes.len() && bytes[i].is_ascii_digit() { pr = pr * 10 + (bytes[i] - b'0') as usize; i += 1; } }
            prec = Some(pr);
        }
        let mut is_long = false;
        let mut is_wide = false;
        while i < bytes.len() && matches!(bytes[i], b'l' | b'h' | b'z' | b'I' | b'w') {
            if bytes[i] == b'l' { is_wide = !is_long; is_long = true; }
            if bytes[i] == b'w' { is_wide = true; }
            if bytes[i] == b'I' && i + 2 < bytes.len() && &bytes[i+1..i+3] == b"64" { is_long = true; i += 2; }
            else if bytes[i] == b'I' && i + 2 < bytes.len() && &bytes[i+1..i+3] == b"32" { i += 2; }
            i += 1;
        }
        if i >= bytes.len() { break; }
        let spec = bytes[i]; i += 1;
        let part = match spec {
            b's' | b'S' => {
                let ptr = next_u64(&mut va);
                if ptr < 0x10000 { "(null)".to_string() }
                else if is_wide || spec == b'S' {
                    let p = ptr as *const u16;
                    let len = (0..4096).take_while(|&k| unsafe { *p.add(k) } != 0).count();
                    let mut st = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) });
                    if let Some(pr) = prec { st.truncate(pr); }
                    st
                } else {
                    let p = ptr as *const u8;
                    let len = (0..4096).take_while(|&k| unsafe { *p.add(k) } != 0).count();
                    let mut st = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(p, len) }).into_owned();
                    if let Some(pr) = prec { st.truncate(pr); }
                    st
                }
            }
            b'd' | b'i' => { let v = next_u64(&mut va); if is_long { format!("{}", v as i64) } else { format!("{}", v as i32) } }
            b'u' => { let v = next_u64(&mut va); if is_long { format!("{}", v) } else { format!("{}", v as u32) } }
            b'x' => { let v = next_u64(&mut va); if is_long { format!("{:x}", v) } else { format!("{:x}", v as u32) } }
            b'X' => { let v = next_u64(&mut va); if is_long { format!("{:X}", v) } else { format!("{:X}", v as u32) } }
            b'p' => format!("{:016X}", next_u64(&mut va)),
            b'f' | b'F' | b'g' | b'G' | b'e' | b'E' => {
                let f = f64::from_bits(next_u64(&mut va));
                format!("{:.*}", prec.unwrap_or(6), f)
            }
            b'c' | b'C' => char::from_u32(next_u64(&mut va) as u32).unwrap_or('?').to_string(),
            _ => { let _ = next_u64(&mut va); String::new() }
        };
        if width > part.len() {
            let pad = if zero_pad { '0' } else { ' ' };
            for _ in 0..(width - part.len()) { out.push(pad); }
        }
        out.push_str(&part);
    }
    out
}
pub extern "win64" fn stdio_common_vsprintf(
    _opts: u64,
    buf: *mut c_char,
    buf_sz: usize,
    fmt: *const c_char,
    _locale: *mut c_void,
    va: *mut c_void,
) -> c_int {
    let formatted = unsafe { format_win64_va(fmt, va.cast::<u64>()) };
    let bytes = formatted.as_bytes();
    if !buf.is_null() && buf_sz > 0 {
        let n = bytes.len().min(buf_sz - 1);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cast::<u8>(), n);
            *buf.add(n) = 0;
        }
    }
    bytes.len() as c_int
}
pub extern "win64" fn stdio_common_vsscanf(
    _opts: u64,
    src: *const c_char,
    src_len: usize,
    fmt: *const c_char,
    _locale: *mut c_void,
    va: *mut c_void,
) -> c_int {
    if src.is_null() || fmt.is_null() { return -1; }
    let src_bytes = if src_len == usize::MAX {
        unsafe { std::ffi::CStr::from_ptr(src) }.to_bytes()
    } else {
        let max_len = (0..src_len).take_while(|&k| unsafe { *src.add(k) } != 0).count();
        unsafe { std::slice::from_raw_parts(src.cast::<u8>(), max_len) }
    };
    let fmt_bytes = unsafe { std::ffi::CStr::from_ptr(fmt) }.to_bytes();
    let (mut si, mut fi, mut assigned) = (0usize, 0usize, 0i32);
    let mut args = va.cast::<usize>();
    let next_ptr = |args: &mut *mut usize| -> usize {
        if (*args).is_null() { return 0; }
        let v = unsafe { **args };
        *args = unsafe { (*args).add(1) };
        v
    };
    while fi < fmt_bytes.len() {
        let fb = fmt_bytes[fi];
        if fb.is_ascii_whitespace() {
            while si < src_bytes.len() && src_bytes[si].is_ascii_whitespace() { si += 1; }
            fi += 1;
            continue;
        }
        if fb != b'%' {
            if si >= src_bytes.len() || src_bytes[si] != fb { break; }
            si += 1; fi += 1;
            continue;
        }
        fi += 1;
        if fi < fmt_bytes.len() && fmt_bytes[fi] == b'%' {
            if si >= src_bytes.len() || src_bytes[si] != b'%' { break; }
            si += 1; fi += 1; continue;
        }
        let mut suppress = false;
        if fi < fmt_bytes.len() && fmt_bytes[fi] == b'*' { suppress = true; fi += 1; }
        let mut max_w = usize::MAX;
        if fi < fmt_bytes.len() && fmt_bytes[fi].is_ascii_digit() {
            max_w = 0;
            while fi < fmt_bytes.len() && fmt_bytes[fi].is_ascii_digit() {
                max_w = max_w * 10 + (fmt_bytes[fi] - b'0') as usize;
                fi += 1;
            }
        }
        let mut is_long = false;
        let mut is_short = false;
        while fi < fmt_bytes.len() && matches!(fmt_bytes[fi], b'l' | b'h' | b'z' | b'I') {
            if fmt_bytes[fi] == b'l' { is_long = true; }
            if fmt_bytes[fi] == b'h' { is_short = true; }
            if fmt_bytes[fi] == b'I' && fi + 2 < fmt_bytes.len() && &fmt_bytes[fi+1..fi+3] == b"64" { is_long = true; fi += 2; }
            fi += 1;
        }
        if fi >= fmt_bytes.len() { break; }
        let spec = fmt_bytes[fi]; fi += 1;
        if spec != b'c' && spec != b'[' {
            while si < src_bytes.len() && src_bytes[si].is_ascii_whitespace() { si += 1; }
        }
        if si >= src_bytes.len() { return if assigned == 0 { -1 } else { assigned }; }
        match spec {
            b'd' | b'i' | b'u' | b'x' | b'X' => {
                let start = si;
                let mut taken = 0;
                if taken < max_w && si < src_bytes.len() && matches!(src_bytes[si], b'+' | b'-') { si += 1; taken += 1; }
                let radix = if matches!(spec, b'x' | b'X') {
                    if taken + 2 <= max_w && si + 1 < src_bytes.len() && src_bytes[si] == b'0' && matches!(src_bytes[si+1], b'x' | b'X') { si += 2; taken += 2; }
                    16
                } else if spec == b'i' && taken + 2 <= max_w && si + 1 < src_bytes.len() && src_bytes[si] == b'0' && matches!(src_bytes[si+1], b'x' | b'X') {
                    si += 2; taken += 2; 16
                } else { 10 };
                let digits_start = si;
                while taken < max_w && si < src_bytes.len() && (src_bytes[si] as char).is_digit(radix) { si += 1; taken += 1; }
                if si == digits_start { break; }
                let tok = std::str::from_utf8(&src_bytes[start..si]).unwrap_or("0");
                let clean = tok.trim_start_matches("0x").trim_start_matches("0X");
                if !suppress {
                    let out = next_ptr(&mut args);
                    if out != 0 {
                        if matches!(spec, b'u' | b'x' | b'X') {
                            let v = u64::from_str_radix(clean, radix).unwrap_or(0);
                            unsafe { if is_long { *(out as *mut u64) = v; } else if is_short { *(out as *mut u16) = v as u16; } else { *(out as *mut u32) = v as u32; } }
                        } else {
                            let v = i64::from_str_radix(clean, radix).unwrap_or(0);
                            unsafe { if is_long { *(out as *mut i64) = v; } else if is_short { *(out as *mut i16) = v as i16; } else { *(out as *mut i32) = v as i32; } }
                        }
                    }
                    assigned += 1;
                }
            }
            b'f' | b'F' | b'g' | b'G' | b'e' | b'E' => {
                let start = si;
                let mut taken = 0;
                while taken < max_w && si < src_bytes.len() && matches!(src_bytes[si], b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E') { si += 1; taken += 1; }
                if si == start { break; }
                let v: f64 = std::str::from_utf8(&src_bytes[start..si]).ok().and_then(|t| t.parse().ok()).unwrap_or(0.0);
                if !suppress {
                    let out = next_ptr(&mut args);
                    if out != 0 { unsafe { if is_long { *(out as *mut f64) = v; } else { *(out as *mut f32) = v as f32; } } }
                    assigned += 1;
                }
            }
            b's' => {
                let start = si;
                let mut taken = 0;
                while taken < max_w && si < src_bytes.len() && !src_bytes[si].is_ascii_whitespace() { si += 1; taken += 1; }
                if si == start { break; }
                if !suppress {
                    let out = next_ptr(&mut args) as *mut u8;
                    let _buf_sz = next_ptr(&mut args);
                    if !out.is_null() {
                        let sl = &src_bytes[start..si];
                        unsafe { std::ptr::copy_nonoverlapping(sl.as_ptr(), out, sl.len()); *out.add(sl.len()) = 0; }
                    }
                    assigned += 1;
                }
            }
            b'c' => {
                let count = if max_w == usize::MAX { 1 } else { max_w };
                if si + count > src_bytes.len() { break; }
                if !suppress {
                    let out = next_ptr(&mut args) as *mut u8;
                    let _buf_sz = next_ptr(&mut args);
                    if !out.is_null() { unsafe { std::ptr::copy_nonoverlapping(src_bytes[si..si+count].as_ptr(), out, count); } }
                    assigned += 1;
                }
                si += count;
            }
            _ => break,
        }
    }
    assigned
}
pub extern "win64" fn stdio_common_vsnprintf_s(opts: u64, buf: *mut c_char, buf_sz: usize, _max: usize, fmt: *const c_char, locale: *mut c_void, va: *mut c_void) -> c_int { stdio_common_vsprintf(opts, buf, buf_sz, fmt, locale, va) }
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
        let (ng, _) = obj.cv.wait_timeout(g, std::time::Duration::from_millis(250)).unwrap_or_else(|e| e.into_inner());
        g = ng;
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
        let (ng, _) = obj.1.wait_timeout(g, std::time::Duration::from_millis(250)).unwrap_or_else(|e| e.into_inner());
        g = ng;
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
pub extern "win64" fn isalnum(c: c_int) -> c_int { unsafe { libc::isalnum(c) } }
pub extern "win64" fn islower(c: c_int) -> c_int { unsafe { libc::islower(c) } }
pub extern "win64" fn isupper(c: c_int) -> c_int { unsafe { libc::isupper(c) } }
pub extern "win64" fn isxdigit(c: c_int) -> c_int { unsafe { libc::isxdigit(c) } }
pub extern "win64" fn iswdigit(c: u16) -> c_int {
    char::from_u32(c as u32).is_some_and(|ch| ch.is_ascii_digit()) as c_int
}
pub extern "win64" fn iswalnum(c: u16) -> c_int {
    char::from_u32(c as u32).is_some_and(char::is_alphanumeric) as c_int
}
pub extern "win64" fn iswspace(c: u16) -> c_int {
    char::from_u32(c as u32).is_some_and(char::is_whitespace) as c_int
}
pub extern "win64" fn iswxdigit(c: u16) -> c_int {
    char::from_u32(c as u32).is_some_and(|ch| ch.is_ascii_hexdigit()) as c_int
}
pub extern "win64" fn wcsnlen(s: *const u16, max: usize) -> usize {
    if s.is_null() { return 0; }
    (0..max).take_while(|&i| unsafe { *s.add(i) } != 0).count()
}
pub extern "win64" fn _wcsdup(s: *const u16) -> *mut u16 {
    if s.is_null() { return std::ptr::null_mut(); }
    let len = c_wcslen(s);
    let Some(bytes) = len.checked_add(1).and_then(|n| n.checked_mul(std::mem::size_of::<u16>())) else {
        return std::ptr::null_mut();
    };
    let copy = unsafe { libc::malloc(bytes) }.cast::<u16>();
    if copy.is_null() { return copy; }
    unsafe { std::ptr::copy_nonoverlapping(s, copy, len + 1) };
    copy
}
pub extern "win64" fn wcscpy_s(dst: *mut u16, dst_sz: usize, src: *const u16) -> c_int {
    if dst.is_null() || src.is_null() || dst_sz == 0 {
        if !dst.is_null() && dst_sz > 0 { unsafe { *dst = 0 }; }
        return 22;
    }
    let len = c_wcslen(src);
    if len >= dst_sz {
        unsafe { *dst = 0; }
        return 34;
    }
    unsafe { std::ptr::copy_nonoverlapping(src, dst, len + 1) };
    0
}
pub extern "win64" fn __strncnt(s: *const c_char, max: usize) -> usize {
    if s.is_null() { return 0; }
    (0..max).take_while(|&i| unsafe { *s.add(i) } != 0).count()
}

pub extern "win64" fn _strtoui64(s: *const c_char, end: *mut *mut c_char, base: c_int) -> u64 {
    if s.is_null() { return 0; }
    unsafe { libc::strtoull(s, end, base) }
}
pub extern "win64" fn _strtoi64(s: *const c_char, end: *mut *mut c_char, base: c_int) -> i64 {
    if s.is_null() { return 0; }
    unsafe { libc::strtoll(s, end, base) }
}
fn wcstox_ascii(s: *const u16, end: *mut *mut u16) -> Option<(Vec<c_char>, usize)> {
    if s.is_null() { return None; }
    let mut bytes = Vec::new();
    let mut units = 0usize;
    loop {
        let c = unsafe { *s.add(units) };
        if c == 0 { break; }
        bytes.push(if c <= 0x7f { c as c_char } else { b'?' as c_char });
        units += 1;
    }
    bytes.push(0);
    if !end.is_null() { unsafe { *end = s.cast_mut() }; }
    Some((bytes, units))
}
pub extern "win64" fn _wcstoui64(s: *const u16, end: *mut *mut u16, base: c_int) -> u64 {
    let Some((bytes, units)) = wcstox_ascii(s, end) else { return 0; };
    let mut byte_end = std::ptr::null_mut();
    let parsed = unsafe { libc::strtoull(bytes.as_ptr(), &mut byte_end, base) };
    if !end.is_null() {
        let consumed = unsafe { byte_end.offset_from(bytes.as_ptr()) as usize };
        unsafe { *end = s.cast_mut().add(consumed.min(units)); }
    }
    parsed
}
pub extern "win64" fn _wcstoi64(s: *const u16, end: *mut *mut u16, base: c_int) -> i64 {
    let Some((bytes, units)) = wcstox_ascii(s, end) else { return 0; };
    let mut byte_end = std::ptr::null_mut();
    let parsed = unsafe { libc::strtoll(bytes.as_ptr(), &mut byte_end, base) };
    if !end.is_null() {
        let consumed = unsafe { byte_end.offset_from(bytes.as_ptr()) as usize };
        unsafe { *end = s.cast_mut().add(consumed.min(units)); }
    }
    parsed
}

pub extern "win64" fn _set_new_handler(handler: Option<NewHandler>) -> Option<NewHandler> {
    let new = handler.map_or(0, |f| f as usize);
    let old = NEW_HANDLER.swap(new, Ordering::SeqCst);
    if old == 0 { None } else { Some(unsafe { std::mem::transmute::<usize, NewHandler>(old) }) }
}
pub extern "win64" fn _query_new_handler() -> Option<NewHandler> {
    let handler = NEW_HANDLER.load(Ordering::SeqCst);
    if handler == 0 { None } else { Some(unsafe { std::mem::transmute::<usize, NewHandler>(handler) }) }
}
pub extern "win64" fn _query_new_mode() -> c_int { NEW_MODE.load(Ordering::SeqCst) }
pub extern "win64" fn _set_new_mode(mode: c_int) -> c_int { NEW_MODE.swap(mode, Ordering::SeqCst) }

fn wide_path(path: *const u16) -> Option<std::path::PathBuf> {
    if path.is_null() { return None; }
    let len = c_wcslen(path);
    let value = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(path, len) });
    Some(value.into())
}
pub extern "win64" fn _wrename(old: *const u16, new: *const u16) -> c_int {
    match (wide_path(old), wide_path(new)) {
        (Some(old), Some(new)) => std::fs::rename(old, new).map_or(-1, |_| 0),
        _ => -1,
    }
}
pub extern "win64" fn _wchdir(path: *const u16) -> c_int {
    wide_path(path).and_then(|p| std::env::set_current_dir(p).ok()).map_or(-1, |_| 0)
}
pub extern "win64" fn _wrmdir(path: *const u16) -> c_int {
    wide_path(path).and_then(|p| std::fs::remove_dir(p).ok()).map_or(-1, |_| 0)
}
pub extern "win64" fn _wremove(path: *const u16) -> c_int {
    wide_path(path).and_then(|p| std::fs::remove_file(p).ok()).map_or(-1, |_| 0)
}

static WIDE_MONTHS: &[u16] = &[
    74,97,110,117,97,114,121,0,70,101,98,114,117,97,114,121,0,77,97,114,99,104,0,65,112,114,105,108,0,
    77,97,121,0,74,117,110,101,0,74,117,108,121,0,65,117,103,117,115,116,0,83,101,112,116,101,109,98,101,114,0,
    79,99,116,111,98,101,114,0,78,111,118,101,109,98,101,114,0,68,101,99,101,109,98,101,114,0,0,
];
static WIDE_DAYS: &[u16] = &[
    83,117,110,100,97,121,0,77,111,110,100,97,121,0,84,117,101,115,100,97,121,0,87,101,100,110,101,115,100,97,121,0,
    84,104,117,114,115,100,97,121,0,70,114,105,100,97,121,0,83,97,116,117,114,100,97,121,0,0,
];
static TIME_NAMES: [u8; 64] = [0; 64];
pub extern "win64" fn _W_Getmonths() -> *const u16 { WIDE_MONTHS.as_ptr() }
pub extern "win64" fn _W_Getdays() -> *const u16 { WIDE_DAYS.as_ptr() }
pub extern "win64" fn _Gettnames() -> *const c_void { TIME_NAMES.as_ptr().cast() }
pub extern "win64" fn _Strftime(
    out: *mut c_char, max: usize, format: *const c_char, time: *const libc::tm, _locale: *mut c_void,
) -> usize {
    if out.is_null() || format.is_null() || time.is_null() { return 0; }
    unsafe { libc::strftime(out, max, format, time) }
}
pub extern "win64" fn _Wcsftime(
    out: *mut u16, max: usize, format: *const u16, time: *const libc::tm, _locale: *mut c_void,
) -> usize {
    if out.is_null() || format.is_null() || time.is_null() || max == 0 { return 0; }
    let format_len = c_wcslen(format);
    let format_utf8 = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(format, format_len) });
    let Ok(format_c) = std::ffi::CString::new(format_utf8) else { return 0; };
    let Some(capacity) = max.checked_mul(4) else { return 0; };
    let mut buf = vec![0u8; capacity];
    let len = unsafe { libc::strftime(buf.as_mut_ptr().cast(), capacity, format_c.as_ptr(), time) };
    if len == 0 { return 0; }
    let Ok(text) = std::str::from_utf8(&buf[..len]) else { return 0; };
    let encoded: Vec<u16> = text.encode_utf16().collect();
    if encoded.len() >= max { return 0; }
    unsafe {
        std::ptr::copy_nonoverlapping(encoded.as_ptr(), out, encoded.len());
        *out.add(encoded.len()) = 0;
    }
    encoded.len()
}

pub extern "win64" fn __processing_throw() {}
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
        let ca = char::from_u32(unsafe { *a.add(i) } as u32).unwrap_or('\0').to_ascii_lowercase() as i32;
        let cb = char::from_u32(unsafe { *b.add(i) } as u32).unwrap_or('\0').to_ascii_lowercase() as i32;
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
"api-ms-win-crt-time-l1-1-0.dll",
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
"api-ms-win-core-localization-l1-2-0.dll",
"api-ms-win-crt-convert-l1-1-0.dll",
],
exports: vec![
HleExport { name: "atoi", address: c_atoi as *const () as usize },
HleExport { name: "atol", address: c_atol as *const () as usize },
HleExport { name: "_atoi64", address: c_atoi64 as *const () as usize },
HleExport { name: "atof", address: c_atof as *const () as usize },
HleExport { name: "strtol", address: c_strtol as *const () as usize },
HleExport { name: "strtoul", address: c_strtoul as *const () as usize },
HleExport { name: "strtoll", address: c_strtoll as *const () as usize },
HleExport { name: "strtoull", address: c_strtoull as *const () as usize },
HleExport { name: "strtod", address: c_strtod as *const () as usize },
HleExport { name: "strtof", address: c_strtof as *const () as usize },

HleExport { name: "qsort", address: win64_qsort as *const () as usize },
HleExport { name: "bsearch", address: win64_bsearch as *const () as usize },
HleExport { name: "strcpy", address: c_strcpy as *const () as usize },
HleExport { name: "strncpy", address: c_strncpy as *const () as usize },
HleExport { name: "strcat", address: c_strcat as *const () as usize },
HleExport { name: "GetUserDefaultLocaleName", address: GetUserDefaultLocaleName as *const () as usize },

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
HleExport { name: "HeapCreate", address: HeapCreate as *const () as usize },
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
HleExport { name: "__stdio_common_vsscanf", address: stdio_common_vsscanf as *const () as usize },
HleExport { name: "__stdio_common_vsnprintf_s", address: stdio_common_vsnprintf_s as *const () as usize },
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
HleExport { name: "strstr", address: crt_strstr as *const () as usize },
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
HleExport { name: "ceilf", address: crt_ceilf as *const () as usize },
HleExport { name: "log", address: crt_log as *const () as usize },
HleExport { name: "log2", address: crt_log2 as *const () as usize },
HleExport { name: "log2f", address: crt_log2f as *const () as usize },
HleExport { name: "logf", address: crt_logf as *const () as usize },
HleExport { name: "exp", address: crt_exp as *const () as usize },
HleExport { name: "exp2", address: crt_exp2 as *const () as usize },
HleExport { name: "sin", address: crt_sin as *const () as usize },
HleExport { name: "cos", address: crt_cos as *const () as usize },
HleExport { name: "tan", address: crt_tan as *const () as usize },
HleExport { name: "asin", address: crt_asin as *const () as usize },
HleExport { name: "acos", address: crt_acos as *const () as usize },
HleExport { name: "atan", address: crt_atan as *const () as usize },
HleExport { name: "atan2", address: crt_atan2 as *const () as usize },
HleExport { name: "atanf", address: crt_atanf as *const () as usize },
HleExport { name: "sinhf", address: crt_sinhf as *const () as usize },
HleExport { name: "cbrtf", address: crt_cbrtf as *const () as usize },
HleExport { name: "erff", address: crt_erff as *const () as usize },
HleExport { name: "fmod", address: crt_fmod as *const () as usize },
HleExport { name: "frexp", address: crt_frexp as *const () as usize },
HleExport { name: "ldexp", address: crt_ldexp as *const () as usize },
HleExport { name: "modf", address: crt_modf as *const () as usize },
HleExport { name: "modff", address: crt_modff as *const () as usize },
HleExport { name: "lroundf", address: crt_lroundf as *const () as usize },
HleExport { name: "nextafterf", address: crt_nextafterf as *const () as usize },
HleExport { name: "nexttowardf", address: crt_nexttowardf as *const () as usize },
HleExport { name: "remainderf", address: crt_remainderf as *const () as usize },
HleExport { name: "_isnan", address: crt_isnan as *const () as usize },
HleExport { name: "_dtest", address: crt_dtest as *const () as usize },
HleExport { name: "_fdtest", address: crt_fdtest as *const () as usize },
HleExport { name: "_fdsign", address: crt_fdsign as *const () as usize },
HleExport { name: "GetCurrentThreadStackLimits", address: GetCurrentThreadStackLimits as *const () as usize },
HleExport { name: "strncat", address: crt_strncat as *const () as usize },
HleExport { name: "strpbrk", address: crt_strpbrk as *const () as usize },
HleExport { name: "strtok", address: crt_strtok as *const () as usize },
HleExport { name: "RtlVirtualUnwind", address: RtlVirtualUnwind as *const () as usize },
HleExport { name: "isalnum", address: isalnum as *const () as usize },
HleExport { name: "islower", address: islower as *const () as usize },
HleExport { name: "isupper", address: isupper as *const () as usize },
HleExport { name: "isxdigit", address: isxdigit as *const () as usize },
HleExport { name: "iswdigit", address: iswdigit as *const () as usize },
HleExport { name: "iswalnum", address: iswalnum as *const () as usize },
HleExport { name: "iswspace", address: iswspace as *const () as usize },
HleExport { name: "iswxdigit", address: iswxdigit as *const () as usize },
HleExport { name: "_wcsdup", address: _wcsdup as *const () as usize },
HleExport { name: "wcscpy_s", address: wcscpy_s as *const () as usize },
HleExport { name: "wcsnlen", address: wcsnlen as *const () as usize },
HleExport { name: "__strncnt", address: __strncnt as *const () as usize },
HleExport { name: "_strtoui64", address: _strtoui64 as *const () as usize },
HleExport { name: "_strtoi64", address: _strtoi64 as *const () as usize },
HleExport { name: "_wcstoui64", address: _wcstoui64 as *const () as usize },
HleExport { name: "_wcstoi64", address: _wcstoi64 as *const () as usize },
HleExport { name: "_set_new_handler", address: _set_new_handler as *const () as usize },
HleExport { name: "_query_new_handler", address: _query_new_handler as *const () as usize },
HleExport { name: "_query_new_mode", address: _query_new_mode as *const () as usize },
HleExport { name: "_set_new_mode", address: _set_new_mode as *const () as usize },
HleExport { name: "_wrename", address: _wrename as *const () as usize },
HleExport { name: "_wchdir", address: _wchdir as *const () as usize },
HleExport { name: "_wrmdir", address: _wrmdir as *const () as usize },
HleExport { name: "_wremove", address: _wremove as *const () as usize },
HleExport { name: "_W_Getmonths", address: _W_Getmonths as *const () as usize },
HleExport { name: "_W_Getdays", address: _W_Getdays as *const () as usize },
HleExport { name: "_Gettnames", address: _Gettnames as *const () as usize },
HleExport { name: "_Strftime", address: _Strftime as *const () as usize },
HleExport { name: "_Wcsftime", address: _Wcsftime as *const () as usize },
HleExport { name: "__processing_throw", address: __processing_throw as *const () as usize },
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

pub extern "win64" fn crt_ceilf(x: f32) -> f32 { x.ceil() }
pub extern "win64" fn crt_log(x: f64) -> f64 { x.ln() }
pub extern "win64" fn crt_log2(x: f64) -> f64 { x.log2() }
pub extern "win64" fn crt_log2f(x: f32) -> f32 { x.log2() }
pub extern "win64" fn crt_logf(x: f32) -> f32 { x.ln() }
pub extern "win64" fn crt_exp(x: f64) -> f64 { x.exp() }
pub extern "win64" fn crt_exp2(x: f64) -> f64 { x.exp2() }
pub extern "win64" fn crt_sin(x: f64) -> f64 { x.sin() }
pub extern "win64" fn crt_cos(x: f64) -> f64 { x.cos() }
pub extern "win64" fn crt_tan(x: f64) -> f64 { x.tan() }
pub extern "win64" fn crt_asin(x: f64) -> f64 { x.asin() }
pub extern "win64" fn crt_acos(x: f64) -> f64 { x.acos() }
pub extern "win64" fn crt_atan(x: f64) -> f64 { x.atan() }
pub extern "win64" fn crt_atan2(y: f64, x: f64) -> f64 { y.atan2(x) }
pub extern "win64" fn crt_atanf(x: f32) -> f32 { x.atan() }
pub extern "win64" fn crt_sinhf(x: f32) -> f32 { x.sinh() }
pub extern "win64" fn crt_cbrtf(x: f32) -> f32 { x.cbrt() }
pub extern "win64" fn crt_erff(x: f32) -> f32 { unsafe { erff(x) } }
pub extern "win64" fn crt_fmod(x: f64, y: f64) -> f64 { x % y }
pub extern "win64" fn crt_frexp(x: f64, e: *mut i32) -> f64 { let mut v = 0; let r = unsafe { frexp(x, &mut v) }; if !e.is_null() { unsafe { *e = v }; } r }
pub extern "win64" fn crt_ldexp(x: f64, e: i32) -> f64 { unsafe { ldexp(x, e) } }
pub extern "win64" fn crt_modf(x: f64, i: *mut f64) -> f64 { let mut v = 0.0; let r = unsafe { modf(x, &mut v) }; if !i.is_null() { unsafe { *i = v }; } r }
pub extern "win64" fn crt_modff(x: f32, i: *mut f32) -> f32 { let mut v = 0.0; let r = unsafe { modff(x, &mut v) }; if !i.is_null() { unsafe { *i = v }; } r }
pub extern "win64" fn crt_lroundf(x: f32) -> i32 { x.round() as i32 }
pub extern "win64" fn crt_nextafterf(x: f32, y: f32) -> f32 { unsafe { nextafterf(x, y) } }
pub extern "win64" fn crt_nexttowardf(x: f32, y: f64) -> f32 { unsafe { nextafterf(x, y as f32) } }
pub extern "win64" fn crt_remainderf(x: f32, y: f32) -> f32 { unsafe { remainderf(x, y) } }
pub extern "win64" fn crt_isnan(x: f64) -> i32 { i32::from(x.is_nan()) }
pub extern "win64" fn crt_dtest(p: *const f64) -> i16 { if p.is_null() { 0 } else { let x = unsafe { *p }; if x.is_nan() { 2 } else if x.is_infinite() { 1 } else if x == 0.0 { 0 } else if x.is_subnormal() { -2 } else { -1 } } }
pub extern "win64" fn crt_fdtest(p: *const f32) -> i16 { if p.is_null() { 0 } else { let x = unsafe { *p }; if x.is_nan() { 2 } else if x.is_infinite() { 1 } else if x == 0.0 { 0 } else if x.is_subnormal() { -2 } else { -1 } } }
pub extern "win64" fn crt_fdsign(x: f32) -> i32 { i32::from(x.is_sign_negative()) }
pub extern "win64" fn GetCurrentThreadStackLimits(lo: *mut usize, hi: *mut usize) {
    let (h, l): (usize, usize);
    unsafe { core::arch::asm!("mov {}, gs:[0x08]", out(reg) h); core::arch::asm!("mov {}, gs:[0x10]", out(reg) l); }
    if !lo.is_null() { unsafe { *lo = l }; }
    if !hi.is_null() { unsafe { *hi = h }; }
}

unsafe extern "C" {
    fn erff(x: f32) -> f32;
    fn frexp(x: f64, e: *mut i32) -> f64;
    fn ldexp(x: f64, e: i32) -> f64;
    fn modf(x: f64, i: *mut f64) -> f64;
    fn modff(x: f32, i: *mut f32) -> f32;
    fn nextafterf(x: f32, y: f32) -> f32;
    fn remainderf(x: f32, y: f32) -> f32;
}

#[cfg(test)]
mod heap_tests {
    use super::*;

    #[test]
    fn created_heaps_use_the_malloc_backed_process_heap() {
        let heap = HeapCreate(0, 0, 0);
        assert_eq!(heap, GetProcessHeap());
        let allocation = HeapAlloc(heap, 0x8, 32);
        assert!(!allocation.is_null());
        assert!(
            unsafe { std::slice::from_raw_parts(allocation.cast::<u8>(), 32) }
                .iter()
                .all(|&byte| byte == 0)
        );
        assert_eq!(HeapFree(heap, 0, allocation), 1);
        assert!(HeapCreate(0, 2, 1).is_null());
    }

    #[test]
    fn ucrt_string_and_conversion_helpers_handle_bounds_and_end_pointers() {
        let wide = [b'h' as u16, b'i' as u16, 0];
        let mut copied = [0u16; 3];
        assert_eq!(wcscpy_s(copied.as_mut_ptr(), copied.len(), wide.as_ptr()), 0);
        assert_eq!(copied, wide);
        assert_eq!(wcsnlen(copied.as_ptr(), 2), 2);
        assert_eq!(wcsnlen(copied.as_ptr(), 3), 2);
        assert_eq!(wcscpy_s(copied.as_mut_ptr(), 2, wide.as_ptr()), 34);
        assert_eq!(copied[0], 0);
        assert_ne!(isalnum(b'7' as c_int), 0);
        assert_ne!(islower(b'a' as c_int), 0);
        assert_ne!(isupper(b'Z' as c_int), 0);
        assert_ne!(isxdigit(b'F' as c_int), 0);
        assert_eq!(iswdigit(b'9' as u16), 1);
        assert_eq!(iswalnum(b'Q' as u16), 1);
        assert_eq!(iswspace(b' ' as u16), 1);
        assert_eq!(iswxdigit(b'c' as u16), 1);
        assert_eq!(__strncnt(c"abc".as_ptr(), 2), 2);
        let duplicate = _wcsdup(wide.as_ptr());
        assert!(!duplicate.is_null());
        assert_eq!(unsafe { std::slice::from_raw_parts(duplicate, 3) }, wide);
        c_free(duplicate.cast());

        let signed = c"-42rest";
        let mut end = std::ptr::null_mut();
        assert_eq!(_strtoi64(signed.as_ptr(), &mut end, 10), -42);
        assert_eq!(unsafe { *end }, b'r' as c_char);
        assert_eq!(_strtoui64(c"0xff!".as_ptr(), &mut end, 0), 255);
        assert_eq!(unsafe { *end }, b'!' as c_char);
        let wide_num = [b'1' as u16, b'2' as u16, b'3' as u16, b'x' as u16, 0];
        let mut wide_end = std::ptr::null_mut();
        assert_eq!(_wcstoui64(wide_num.as_ptr(), &mut wide_end, 10), 123);
        assert_eq!(unsafe { *wide_end }, b'x' as u16);
        assert_eq!(_wcstoi64([b'-' as u16, b'8' as u16, 0].as_ptr(), std::ptr::null_mut(), 10), -8);
    }

    #[test]
    fn ucrt_time_helpers_return_names_and_format_wide_output() {
        assert_eq!(unsafe { *_W_Getmonths() }, b'J' as u16);
        assert_eq!(unsafe { *_W_Getdays() }, b'S' as u16);
        assert!(!_Gettnames().is_null());
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = 124;
        tm.tm_mon = 0;
        tm.tm_mday = 2;
        let format: Vec<u16> = "%Y-%m-%d".encode_utf16().chain([0]).collect();
        let mut output = [0u16; 16];
        assert_eq!(_Wcsftime(output.as_mut_ptr(), output.len(), format.as_ptr(), &tm, std::ptr::null_mut()), 10);
        assert_eq!(String::from_utf16(&output[..10]).unwrap(), "2024-01-02");
    }
}
