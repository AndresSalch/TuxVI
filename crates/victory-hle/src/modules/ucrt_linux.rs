#![allow(non_snake_case, non_camel_case_types, clippy::not_unsafe_ptr_arg_deref)]

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::{HleExport, HleModule};

thread_local! {
    static LAST_ERROR: Cell<u32> = const { Cell::new(0) };
    static ERRNO_VAL: Cell<c_int> = const { Cell::new(0) };
    static GMTIME64_BUFFER: std::cell::RefCell<libc::tm> =
        std::cell::RefCell::new(unsafe { std::mem::zeroed() });
    static LOCALTIME64_BUFFER: std::cell::RefCell<libc::tm> =
        std::cell::RefCell::new(unsafe { std::mem::zeroed() });
}

pub type NewHandler = unsafe extern "win64" fn(usize) -> c_int;
pub type InvalidParameterHandler = unsafe extern "win64" fn(*const u16, *const u16, *const u16, u32, usize);
pub type PurecallHandler = unsafe extern "win64" fn();
static INVALID_PARAMETER_HANDLER: AtomicUsize = AtomicUsize::new(0);
static PURECALL_HANDLER: AtomicUsize = AtomicUsize::new(0);
static NEW_HANDLER: AtomicUsize = AtomicUsize::new(0);
static NEW_MODE: AtomicI32 = AtomicI32::new(0);
static USER_MATHERR: AtomicUsize = AtomicUsize::new(0);
static QUICK_EXIT_HANDLERS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

static START_INSTANT: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

// --- Heap & Memory ---
const ALLOCATION_MAGIC: u64 = 0x5649_4354_4845_4150;
const MIN_ALLOCATION_ALIGNMENT: usize = 16;

#[repr(C)]
struct AllocationHeader {
    magic: std::sync::atomic::AtomicU64,
    raw_base: usize,
    requested_size: usize,
    align: usize,
}

const ALLOCATION_HEADER_SIZE: usize = std::mem::size_of::<AllocationHeader>();
const _: () = assert!(ALLOCATION_HEADER_SIZE == 32);

static ALLOCATION_REGISTRY: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
static INVALID_ALLOCATION_WARNINGS: AtomicUsize = AtomicUsize::new(0);

fn allocation_registry() -> &'static Mutex<HashSet<usize>> {
    ALLOCATION_REGISTRY.get_or_init(|| Mutex::new(HashSet::new()))
}

fn lock_allocations() -> MutexGuard<'static, HashSet<usize>> {
    allocation_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn warn_invalid_allocation(operation: &str, ptr: *mut c_void) {
    let count = INVALID_ALLOCATION_WARNINGS.fetch_add(1, Ordering::Relaxed);
    if count < 8 || (count.is_power_of_two() && count <= 1024) {
        tracing::warn!(
            operation,
            pointer = format_args!("{:#x}", ptr as usize),
            "ignored an invalid or foreign heap pointer"
        );
    }
}

fn allocate_tagged_with_registry(
    size: usize,
    align: usize,
    zeroed: bool,
    allocations: &mut HashSet<usize>,
) -> *mut c_void {
    let align = align.max(MIN_ALLOCATION_ALIGNMENT);
    if !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let physical_size = size.max(1);
    let Some(total_size) = ALLOCATION_HEADER_SIZE
        .checked_add(align - 1)
        .and_then(|total| total.checked_add(physical_size))
    else {
        return std::ptr::null_mut();
    };
    let raw_base = unsafe { libc::malloc(total_size) };
    if raw_base.is_null() {
        return raw_base;
    }
    let raw_address = raw_base as usize;
    let Some(user_address) = raw_address
        .checked_add(ALLOCATION_HEADER_SIZE)
        .and_then(|address| address.checked_add(align - 1))
        .map(|address| address & !(align - 1))
    else {
        unsafe { libc::free(raw_base) };
        return std::ptr::null_mut();
    };
    let user_ptr = user_address as *mut c_void;
    let header = (user_address - ALLOCATION_HEADER_SIZE) as *mut AllocationHeader;
    unsafe {
        header.write(AllocationHeader {
            magic: std::sync::atomic::AtomicU64::new(ALLOCATION_MAGIC),
            raw_base: raw_address,
            requested_size: size,
            align,
        });
        if zeroed && size > 0 {
            libc::memset(user_ptr, 0, size);
        }
    }
    allocations.insert(user_address);
    user_ptr
}

fn allocate_tagged(size: usize, align: usize, zeroed: bool) -> *mut c_void {
    let mut allocations = lock_allocations();
    allocate_tagged_with_registry(size, align, zeroed, &mut allocations)
}

fn tagged_header(
    user_address: usize,
    allocations: &HashSet<usize>,
) -> Option<*mut AllocationHeader> {
    if user_address < 0x10000
        || user_address & (MIN_ALLOCATION_ALIGNMENT - 1) != 0
        || !allocations.contains(&user_address)
    {
        return None;
    }
    let header = (user_address - ALLOCATION_HEADER_SIZE) as *mut AllocationHeader;
    let header_ref = unsafe { &*header };
    if header_ref.magic.load(Ordering::Acquire) != ALLOCATION_MAGIC
        || header_ref.raw_base == 0
        || !header_ref.align.is_power_of_two()
        || header_ref.align < MIN_ALLOCATION_ALIGNMENT
        || user_address & (header_ref.align - 1) != 0
    {
        return None;
    }
    let Some(offset) = user_address.checked_sub(header_ref.raw_base) else {
        return None;
    };
    if !(ALLOCATION_HEADER_SIZE..ALLOCATION_HEADER_SIZE + header_ref.align).contains(&offset) {
        return None;
    }
    Some(header)
}

fn free_tagged_with_registry(
    ptr: *mut c_void,
    operation: &str,
    allocations: &mut HashSet<usize>,
) -> bool {
    if ptr.is_null() {
        return true;
    }
    let user_address = ptr as usize;
    if user_address < 0x10000 || user_address & (MIN_ALLOCATION_ALIGNMENT - 1) != 0 {
        warn_invalid_allocation(operation, ptr);
        return false;
    }
    let Some(header) = tagged_header(user_address, allocations) else {
        warn_invalid_allocation(operation, ptr);
        return false;
    };
    let header_ref = unsafe { &*header };
    if header_ref
        .magic
        .compare_exchange(
            ALLOCATION_MAGIC,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        allocations.remove(&user_address);
        warn_invalid_allocation(operation, ptr);
        return false;
    }
    let raw_base = header_ref.raw_base as *mut c_void;
    allocations.remove(&user_address);
    unsafe { libc::free(raw_base) };
    true
}

fn realloc_tagged(ptr: *mut c_void, size: usize, zeroed: bool, operation: &str) -> *mut c_void {
    if ptr.is_null() {
        return allocate_tagged(size, MIN_ALLOCATION_ALIGNMENT, zeroed);
    }
    if size == 0 {
        let mut allocations = lock_allocations();
        free_tagged_with_registry(ptr, operation, &mut allocations);
        return std::ptr::null_mut();
    }

    let mut allocations = lock_allocations();
    let user_address = ptr as usize;
    let Some(header) = tagged_header(user_address, &allocations) else {
        warn_invalid_allocation(operation, ptr);
        return allocate_tagged_with_registry(
            size,
            MIN_ALLOCATION_ALIGNMENT,
            zeroed,
            &mut allocations,
        );
    };
    let header_ref = unsafe { &*header };
    let old_size = header_ref.requested_size;
    let align = header_ref.align;
    let raw_base = header_ref.raw_base as *mut c_void;
    let replacement = allocate_tagged_with_registry(size, align, zeroed, &mut allocations);
    if replacement.is_null() {
        return replacement;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), replacement.cast::<u8>(), old_size.min(size));
    }
    if header_ref
        .magic
        .compare_exchange(
            ALLOCATION_MAGIC,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        allocations.remove(&(replacement as usize));
        let replacement_header =
            (replacement as usize - ALLOCATION_HEADER_SIZE) as *mut AllocationHeader;
        unsafe {
            (*replacement_header).magic.store(0, Ordering::Release);
            libc::free((*replacement_header).raw_base as *mut c_void);
        }
        warn_invalid_allocation(operation, ptr);
        return std::ptr::null_mut();
    }
    allocations.remove(&user_address);
    unsafe { libc::free(raw_base) };
    replacement
}

pub extern "win64" fn c_malloc(size: usize) -> *mut c_void {
    allocate_tagged(size, MIN_ALLOCATION_ALIGNMENT, false)
}
pub extern "win64" fn c_free(ptr: *mut c_void) {
    let mut allocations = lock_allocations();
    free_tagged_with_registry(ptr, "free", &mut allocations);
}
pub extern "win64" fn c_calloc(n: usize, size: usize) -> *mut c_void {
    let Some(size) = n.checked_mul(size) else {
        return std::ptr::null_mut();
    };
    allocate_tagged(size, MIN_ALLOCATION_ALIGNMENT, true)
}
pub extern "win64" fn c_realloc(ptr: *mut c_void, size: usize) -> *mut c_void {
    realloc_tagged(ptr, size, false, "realloc")
}
pub extern "win64" fn c_aligned_malloc(size: usize, align: usize) -> *mut c_void {
    allocate_tagged(size, align, false)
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
    allocate_tagged(size, MIN_ALLOCATION_ALIGNMENT, flags & 0x8 != 0)
}
pub extern "win64" fn HeapReAlloc(_heap: *mut c_void, flags: u32, ptr: *mut c_void, size: usize) -> *mut c_void {
    realloc_tagged(ptr, size, flags & 0x8 != 0, "HeapReAlloc")
}
pub extern "win64" fn HeapFree(_heap: *mut c_void, _flags: u32, ptr: *mut c_void) -> i32 {
    let mut allocations = lock_allocations();
    i32::from(free_tagged_with_registry(
        ptr,
        "HeapFree",
        &mut allocations,
    ))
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
    super::kernel::log_exit_diagnostic("ucrt_linux::c_exit", code as u32);
    std::process::exit(code)
}
pub extern "win64" fn c_abort() -> ! {
    super::kernel::log_exit_diagnostic("ucrt_linux::c_abort", 0);
    std::process::abort()
}
pub extern "win64" fn c_errno() -> *mut c_int {
    ERRNO_VAL.with(|e| e.as_ptr())
}
pub extern "win64" fn _set_errno(value: c_int) -> c_int {
    ERRNO_VAL.with(|errno| errno.set(value));
    0
}
pub extern "win64" fn std_type_info_destroy_list(_head: *mut c_void) {}
pub extern "win64" fn c_specific_handler() -> i32 { 1 }

// --- Strings & Stdio ---
pub extern "win64" fn c_strlen(s: *const c_char) -> usize {
    if s.is_null() { 0 } else { unsafe { libc::strlen(s) } }
}
pub extern "win64" fn _strdup(s: *const c_char) -> *mut c_char {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    let Some(size) = c_strlen(s).checked_add(1) else {
        return std::ptr::null_mut();
    };
    let copy = c_malloc(size).cast::<c_char>();
    if !copy.is_null() {
        unsafe { std::ptr::copy_nonoverlapping(s, copy, size) };
    }
    copy
}
pub extern "win64" fn c_strcmp(a: *const c_char, b: *const c_char) -> c_int {
    unsafe { libc::strcmp(a, b) }
}
pub extern "win64" fn strcat_s(dst: *mut c_char, dst_sz: usize, src: *const c_char) -> c_int {
    if dst.is_null() || src.is_null() || dst_sz == 0 {
        if !dst.is_null() && dst_sz > 0 { unsafe { *dst = 0 }; }
        return 22;
    }
    let dlen = unsafe { libc::strnlen(dst, dst_sz) };
    if dlen == dst_sz {
        unsafe { *dst = 0 };
        return 22;
    }
    let slen = unsafe { libc::strlen(src) };
    if dlen.checked_add(slen).and_then(|n| n.checked_add(1)).is_none_or(|n| n > dst_sz) {
        unsafe { *dst = 0 };
        return 34;
    }
    unsafe { std::ptr::copy(src, dst.add(dlen), slen + 1); }
    0
}
pub extern "win64" fn atoll(s: *const c_char) -> i64 {
    if s.is_null() { 0 } else { unsafe { libc::atoll(s) } }
}
pub extern "win64" fn strerror(errnum: c_int) -> *mut c_char {
    unsafe { libc::strerror(errnum) }
}
pub extern "win64" fn _itoa(value: c_int, buffer: *mut c_char, radix: c_int) -> *mut c_char {
    if buffer.is_null() || !(2..=36).contains(&radix) {
        _set_errno(22);
        return std::ptr::null_mut();
    }
    let negative = value < 0 && radix == 10;
    let mut magnitude = if negative { value.unsigned_abs() as u64 } else { value as u32 as u64 };
    let mut digits = [0u8; 33];
    let mut len = 0;
    loop {
        let digit = (magnitude % radix as u64) as u8;
        digits[len] = if digit < 10 { b'0' + digit } else { b'a' + digit - 10 };
        len += 1;
        magnitude /= radix as u64;
        if magnitude == 0 { break; }
    }
    unsafe {
        let mut out = buffer;
        if negative { *out = b'-' as c_char; out = out.add(1); }
        for digit in digits[..len].iter().rev() {
            *out = *digit as c_char;
            out = out.add(1);
        }
        *out = 0;
    }
    buffer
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
pub extern "win64" fn rewind(stream: *mut libc::FILE) {
    if !stream.is_null() { unsafe { libc::rewind(stream) }; }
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
    let copy = c_malloc(bytes).cast::<u16>();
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
pub extern "win64" fn wcstoull(s: *const u16, end: *mut *mut u16, base: c_int) -> u64 {
    _wcstoui64(s, end, base)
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
fn translated_path(path: std::path::PathBuf) -> std::path::PathBuf {
    super::win32_linux::resolve_xbox_path(&path.to_string_lossy())
}

fn crt_open_flags(flags: c_int) -> c_int {
    let mut result = match flags & 3 {
        1 => libc::O_WRONLY,
        2 => libc::O_RDWR,
        _ => libc::O_RDONLY,
    };
    if flags & 0x0008 != 0 { result |= libc::O_APPEND; }
    if flags & 0x0100 != 0 { result |= libc::O_CREAT; }
    if flags & 0x0200 != 0 { result |= libc::O_TRUNC; }
    if flags & 0x0400 != 0 { result |= libc::O_EXCL; }
    if flags & 0x0080 != 0 { result |= libc::O_CLOEXEC; }
    result
}

fn update_errno_from_libc() {
    let value = unsafe { *libc::__errno_location() };
    ERRNO_VAL.with(|errno| errno.set(value));
}

pub extern "win64" fn _open(path: *const c_char, flags: c_int, mode: c_int) -> c_int {
    if path.is_null() {
        _set_errno(22);
        return -1;
    }
    let path_text = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    let translated = super::win32_linux::resolve_xbox_path(&path_text);
    let Ok(path) = std::ffi::CString::new(translated.to_string_lossy().as_bytes()) else {
        _set_errno(22);
        return -1;
    };
    let fd = unsafe { libc::open(path.as_ptr(), crt_open_flags(flags), (mode as u32 & 0o7777) as libc::mode_t) };
    if fd < 0 { update_errno_from_libc(); }
    fd
}

pub extern "win64" fn _wopen(path: *const u16, flags: c_int, mode: c_int) -> c_int {
    let Some(path) = wide_path(path).map(translated_path) else {
        _set_errno(22);
        return -1;
    };
    let Ok(path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
        _set_errno(22);
        return -1;
    };
    let fd = unsafe { libc::open(path.as_ptr(), crt_open_flags(flags), (mode as u32 & 0o7777) as libc::mode_t) };
    if fd < 0 { update_errno_from_libc(); }
    fd
}

pub extern "win64" fn _read(fd: c_int, buffer: *mut c_void, count: u32) -> c_int {
    if buffer.is_null() && count != 0 {
        _set_errno(22);
        return -1;
    }
    let result = unsafe { libc::read(fd, buffer, count as usize) };
    if result < 0 {
        update_errno_from_libc();
        -1
    } else {
        result.min(c_int::MAX as isize) as c_int
    }
}

pub extern "win64" fn _write(fd: c_int, buffer: *const c_void, count: u32) -> c_int {
    if buffer.is_null() && count != 0 {
        _set_errno(22);
        return -1;
    }
    let result = unsafe { libc::write(fd, buffer, count as usize) };
    if result < 0 {
        update_errno_from_libc();
        -1
    } else {
        result.min(c_int::MAX as isize) as c_int
    }
}

pub extern "win64" fn _close(fd: c_int) -> c_int {
    let result = unsafe { libc::close(fd) };
    if result < 0 { update_errno_from_libc(); }
    result
}

pub extern "win64" fn _lseeki64(fd: c_int, offset: i64, origin: c_int) -> i64 {
    if !matches!(origin, libc::SEEK_SET | libc::SEEK_CUR | libc::SEEK_END) {
        _set_errno(22);
        return -1;
    }
    let result = unsafe { libc::lseek(fd, offset, origin) };
    if result < 0 { update_errno_from_libc(); }
    result as i64
}

fn stat64_path(path: Option<std::path::PathBuf>, buf: *mut u8) -> c_int {
    if buf.is_null() {
        _set_errno(22);
        return -1;
    }
    let Some(path) = path else {
        _set_errno(22);
        return -1;
    };
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            let errno = if error.kind() == std::io::ErrorKind::NotFound {
                2
            } else {
                error.raw_os_error().unwrap_or(5)
            };
            _set_errno(errno);
            return -1;
        }
    };

    use std::os::unix::fs::MetadataExt;
    unsafe {
        std::ptr::write_bytes(buf, 0, 56);
        buf.cast::<u32>().write_unaligned(metadata.dev() as u32);
        buf.add(4).cast::<u16>().write_unaligned(metadata.ino() as u16);
        buf.add(6).cast::<u16>().write_unaligned(metadata.mode() as u16);
        buf.add(8).cast::<u16>().write_unaligned(metadata.nlink() as u16);
        buf.add(10).cast::<u16>().write_unaligned(metadata.uid() as u16);
        buf.add(12).cast::<u16>().write_unaligned(metadata.gid() as u16);
        buf.add(16).cast::<u32>().write_unaligned(metadata.rdev() as u32);
        buf.add(24)
            .cast::<i64>()
            .write_unaligned(metadata.size() as i64);
        buf.add(32).cast::<i64>().write_unaligned(metadata.atime());
        buf.add(40).cast::<i64>().write_unaligned(metadata.mtime());
        buf.add(48).cast::<i64>().write_unaligned(metadata.ctime());
    }
    0
}

pub extern "win64" fn _wstat64(path: *const u16, buf: *mut u8) -> c_int {
    stat64_path(wide_path(path).map(translated_path), buf)
}

pub extern "win64" fn _stat64(path: *const c_char, buf: *mut u8) -> c_int {
    let path = if path.is_null() {
        None
    } else {
        let value = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
        Some(super::win32_linux::resolve_xbox_path(&value))
    };
    stat64_path(path, buf)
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
pub extern "win64" fn _W_Gettnames() -> *const c_void {
    _Gettnames()
}
pub extern "win64" fn _Getmonths() -> *const u16 {
    _W_Getmonths()
}
pub extern "win64" fn _Getdays() -> *const u16 {
    _W_Getdays()
}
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

pub extern "win64" fn _wgetcwd(buffer: *mut u16, max: usize) -> *mut u16 {
    let Ok(path) = std::env::current_dir() else {
        return std::ptr::null_mut();
    };
    let text = path.to_string_lossy();
    let encoded: Vec<u16> = text.encode_utf16().collect();
    let allocation = buffer.is_null();
    let out = if allocation {
        let Some(cap) = encoded.len().checked_add(1).and_then(|n| n.checked_mul(2)) else {
            return std::ptr::null_mut();
        };
        if max != 0 && max < encoded.len() + 1 {
            return std::ptr::null_mut();
        }
        c_malloc(cap).cast::<u16>()
    } else {
        if max <= encoded.len() {
            return std::ptr::null_mut();
        }
        buffer
    };
    if out.is_null() {
        return out;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(encoded.as_ptr(), out, encoded.len());
        *out.add(encoded.len()) = 0;
    }
    out
}

pub extern "win64" fn __processing_throw() {}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    r#"
    .global victory_msvc_intrinsic_setjmp
    .type victory_msvc_intrinsic_setjmp,@function
victory_msvc_intrinsic_setjmp:
    mov dword ptr [rcx], ebp
    mov [rcx + 8], rbx
    lea rax, [rsp + 8]
    mov [rcx + 16], rax
    mov [rcx + 24], rbp
    mov [rcx + 32], rsi
    mov [rcx + 40], rdi
    mov [rcx + 48], r12
    mov [rcx + 56], r13
    mov [rcx + 64], r14
    mov [rcx + 72], r15
    mov rax, [rsp]
    mov [rcx + 80], rax
    stmxcsr dword ptr [rcx + 88]
    fnstcw word ptr [rcx + 92]
    movdqu xmmword ptr [rcx + 96], xmm6
    movdqu xmmword ptr [rcx + 112], xmm7
    movdqu xmmword ptr [rcx + 128], xmm8
    movdqu xmmword ptr [rcx + 144], xmm9
    movdqu xmmword ptr [rcx + 160], xmm10
    movdqu xmmword ptr [rcx + 176], xmm11
    movdqu xmmword ptr [rcx + 192], xmm12
    movdqu xmmword ptr [rcx + 208], xmm13
    movdqu xmmword ptr [rcx + 224], xmm14
    movdqu xmmword ptr [rcx + 240], xmm15
    xor eax, eax
    ret
    .size victory_msvc_intrinsic_setjmp, .-victory_msvc_intrinsic_setjmp

    .global victory_msvc_longjmp
    .type victory_msvc_longjmp,@function
victory_msvc_longjmp:
    mov r10, rcx
    mov r11d, edx
    ldmxcsr dword ptr [r10 + 88]
    fldcw word ptr [r10 + 92]
    movdqu xmm6, xmmword ptr [r10 + 96]
    movdqu xmm7, xmmword ptr [r10 + 112]
    movdqu xmm8, xmmword ptr [r10 + 128]
    movdqu xmm9, xmmword ptr [r10 + 144]
    movdqu xmm10, xmmword ptr [r10 + 160]
    movdqu xmm11, xmmword ptr [r10 + 176]
    movdqu xmm12, xmmword ptr [r10 + 192]
    movdqu xmm13, xmmword ptr [r10 + 208]
    movdqu xmm14, xmmword ptr [r10 + 224]
    movdqu xmm15, xmmword ptr [r10 + 240]
    mov rbx, [r10 + 8]
    mov rbp, [r10 + 24]
    mov rsi, [r10 + 32]
    mov rdi, [r10 + 40]
    mov r12, [r10 + 48]
    mov r13, [r10 + 56]
    mov r14, [r10 + 64]
    mov r15, [r10 + 72]
    mov r9, [r10 + 80]
    mov rsp, [r10 + 16]
    mov eax, r11d
    test eax, eax
    jne 1f
    mov eax, 1
1:
    jmp r9
    .size victory_msvc_longjmp, .-victory_msvc_longjmp
"#
);

#[cfg(all(test, target_arch = "x86_64"))]
core::arch::global_asm!(
    r#"
    .global victory_msvc_setjmp_longjmp_test
    .type victory_msvc_setjmp_longjmp_test,@function
victory_msvc_setjmp_longjmp_test:
    sub rsp, 0x128
    lea rcx, [rsp + 32]
    call victory_msvc_intrinsic_setjmp
    test eax, eax
    jne 1f
    lea rcx, [rsp + 32]
    mov edx, 7
    call victory_msvc_longjmp
1:
    add rsp, 0x128
    ret
    .size victory_msvc_setjmp_longjmp_test, .-victory_msvc_setjmp_longjmp_test
"#
);

#[cfg(target_arch = "x86_64")]
unsafe extern "win64" {
    fn victory_msvc_intrinsic_setjmp(buffer: *mut c_void) -> c_int;
    fn victory_msvc_longjmp(buffer: *mut c_void, value: c_int) -> !;
}

#[cfg(all(test, target_arch = "x86_64"))]
unsafe extern "win64" {
    fn victory_msvc_setjmp_longjmp_test() -> c_int;
}

#[cfg(target_arch = "x86_64")]
pub extern "win64" fn __intrinsic_setjmp(buffer: *mut c_void) -> c_int {
    unsafe { victory_msvc_intrinsic_setjmp(buffer) }
}

#[cfg(target_arch = "x86_64")]
pub extern "win64" fn longjmp(buffer: *mut c_void, value: c_int) {
    unsafe { victory_msvc_longjmp(buffer, value) }
}

pub extern "win64" fn strncpy_s(
    dst: *mut c_char,
    dst_sz: usize,
    src: *const c_char,
    count: usize,
) -> c_int {
    if dst.is_null() || src.is_null() || dst_sz == 0 {
        if !dst.is_null() && dst_sz > 0 {
            unsafe { *dst = 0 };
        }
        return 22;
    }

    let src_len = unsafe { libc::strlen(src) };
    let truncate = count == usize::MAX;
    let copy_len = if truncate {
        src_len.min(dst_sz - 1)
    } else {
        src_len.min(count)
    };
    if !truncate && (count >= dst_sz || (src_len >= dst_sz && src_len < count)) {
        unsafe { *dst = 0 };
        return 34;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(src, dst, copy_len);
        *dst.add(copy_len) = 0;
    }
    0
}

pub extern "win64" fn btowc(c: c_int) -> u16 {
    if (0..=0x7f).contains(&c) {
        c as u16
    } else {
        u16::MAX
    }
}
pub extern "win64" fn _time64(out: *mut i64) -> i64 {
    super::win32_linux::c_time64(out)
}

const MAX_TIME64: i64 = 32_536_850_399;

fn checked_time64(time: *const i64) -> Option<libc::time_t> {
    if time.is_null() {
        return None;
    }
    let value = unsafe { *time };
    if !(0..=MAX_TIME64).contains(&value) {
        return None;
    }
    libc::time_t::try_from(value).ok()
}

fn invalid_time_argument() {
    ERRNO_VAL.with(|errno| errno.set(22));
}

pub extern "win64" fn _gmtime64(time: *const i64) -> *mut libc::tm {
    let Some(time) = checked_time64(time) else {
        invalid_time_argument();
        return std::ptr::null_mut();
    };
    GMTIME64_BUFFER.with(|buffer| {
        let out = buffer.as_ptr();
        if unsafe { libc::gmtime_r(&time, out) }.is_null() {
            invalid_time_argument();
            std::ptr::null_mut()
        } else {
            ERRNO_VAL.with(|errno| errno.set(0));
            out
        }
    })
}

pub extern "win64" fn _gmtime64_s(out: *mut libc::tm, time: *const i64) -> c_int {
    if out.is_null() {
        invalid_time_argument();
        return 22;
    }
    let Some(time) = checked_time64(time) else {
        unsafe { std::ptr::write_bytes(out, 0, 1) };
        invalid_time_argument();
        return 22;
    };
    if unsafe { libc::gmtime_r(&time, out) }.is_null() {
        unsafe { std::ptr::write_bytes(out, 0, 1) };
        invalid_time_argument();
        22
    } else {
        ERRNO_VAL.with(|errno| errno.set(0));
        0
    }
}

pub extern "win64" fn _localtime64(time: *const i64) -> *mut libc::tm {
    let Some(time) = checked_time64(time) else {
        invalid_time_argument();
        return std::ptr::null_mut();
    };
    LOCALTIME64_BUFFER.with(|buffer| {
        let out = buffer.as_ptr();
        if unsafe { libc::localtime_r(&time, out) }.is_null() {
            invalid_time_argument();
            std::ptr::null_mut()
        } else {
            ERRNO_VAL.with(|errno| errno.set(0));
            out
        }
    })
}

pub extern "win64" fn _localtime64_s(out: *mut libc::tm, time: *const i64) -> c_int {
    if out.is_null() {
        invalid_time_argument();
        return 22;
    }
    let Some(time) = checked_time64(time) else {
        unsafe { std::ptr::write_bytes(out, 0, 1) };
        invalid_time_argument();
        return 22;
    };
    if unsafe { libc::localtime_r(&time, out) }.is_null() {
        unsafe { std::ptr::write_bytes(out, 0, 1) };
        invalid_time_argument();
        22
    } else {
        ERRNO_VAL.with(|errno| errno.set(0));
        0
    }
}

pub extern "win64" fn _mktime64(time: *mut libc::tm) -> i64 {
    if time.is_null() {
        invalid_time_argument();
        return -1;
    }
    let value = unsafe { libc::mktime(time) as i64 };
    if !(0..=MAX_TIME64).contains(&value) {
        invalid_time_argument();
        -1
    } else {
        ERRNO_VAL.with(|errno| errno.set(0));
        value
    }
}

pub extern "win64" fn _mkgmtime64(time: *mut libc::tm) -> i64 {
    if time.is_null() {
        invalid_time_argument();
        return -1;
    }
    let value = unsafe { libc::timegm(time) as i64 };
    if !(0..=MAX_TIME64).contains(&value) {
        invalid_time_argument();
        -1
    } else {
        ERRNO_VAL.with(|errno| errno.set(0));
        value
    }
}

pub extern "win64" fn _difftime64(later: i64, earlier: i64) -> f64 {
    (later as f64) - (earlier as f64)
}

#[repr(C)]
struct CrtTmPrefix {
    tm_sec: c_int,
    tm_min: c_int,
    tm_hour: c_int,
    tm_mday: c_int,
    tm_mon: c_int,
    tm_year: c_int,
    tm_wday: c_int,
    tm_yday: c_int,
    tm_isdst: c_int,
}

pub extern "win64" fn _ftime64(output: *mut c_void) {
    if output.is_null() {
        _set_errno(22);
        return;
    }
    let mut now: libc::timeval = unsafe { std::mem::zeroed() };
    if unsafe { libc::gettimeofday(&mut now, std::ptr::null_mut()) } != 0 {
        update_errno_from_libc();
        return;
    }
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    let seconds = now.tv_sec as libc::time_t;
    if unsafe { libc::localtime_r(&seconds, &mut local) }.is_null() {
        update_errno_from_libc();
        return;
    }
    unsafe {
        output.cast::<i64>().write_unaligned(now.tv_sec as i64);
        output.cast::<u8>().add(8).cast::<u16>().write_unaligned((now.tv_usec / 1000) as u16);
        output.cast::<u8>().add(10).cast::<i16>().write_unaligned((-local.tm_gmtoff / 60) as i16);
        output.cast::<u8>().add(12).cast::<i16>().write_unaligned(local.tm_isdst as i16);
    }
}

pub extern "win64" fn strftime(
    output: *mut c_char,
    max: usize,
    format: *const c_char,
    time: *const c_void,
) -> usize {
    if output.is_null() || format.is_null() || time.is_null() { return 0; }
    let input = unsafe { &*time.cast::<CrtTmPrefix>() };
    let mut host_tm: libc::tm = unsafe { std::mem::zeroed() };
    host_tm.tm_sec = input.tm_sec;
    host_tm.tm_min = input.tm_min;
    host_tm.tm_hour = input.tm_hour;
    host_tm.tm_mday = input.tm_mday;
    host_tm.tm_mon = input.tm_mon;
    host_tm.tm_year = input.tm_year;
    host_tm.tm_wday = input.tm_wday;
    host_tm.tm_yday = input.tm_yday;
    host_tm.tm_isdst = input.tm_isdst;
    unsafe { libc::strftime(output, max, format, &host_tm) }
}

pub extern "win64" fn _get_errno(output: *mut c_int) -> c_int {
    if output.is_null() {
        _set_errno(22);
        return 22;
    }
    unsafe { *output = ERRNO_VAL.with(Cell::get); }
    0
}

pub extern "win64" fn _seh_filter_exe(_code: u32, _info: *mut c_void) -> c_int {
    1
}

pub extern "win64" fn _crt_at_quick_exit(handler: usize) -> c_int {
    if handler == 0 {
        _set_errno(22);
        return 22;
    }
    QUICK_EXIT_HANDLERS.lock().unwrap_or_else(|e| e.into_inner()).push(handler);
    0
}

pub extern "win64" fn _c_exit() -> ! {
    super::kernel::log_exit_diagnostic("ucrt_linux::_c_exit", 0);
    std::process::exit(0)
}

pub extern "win64" fn _invoke_watson(
    _expression: *const u16,
    _function: *const u16,
    _file: *const u16,
    _line: u32,
    _reserved: usize,
) -> ! {
    super::kernel::log_exit_diagnostic("ucrt_linux::_invoke_watson", 0);
    std::process::abort()
}

pub extern "win64" fn _wassert(_expression: *const u16, _file: *const u16, _line: u32) -> ! {
    super::kernel::log_exit_diagnostic("ucrt_linux::_wassert", 0);
    std::process::abort()
}

pub extern "win64" fn __setusermatherr(handler: usize) {
    USER_MATHERR.store(handler, Ordering::SeqCst);
}

pub extern "win64" fn remove(path: *const c_char) -> c_int {
    if path.is_null() {
        _set_errno(22);
        return -1;
    }
    let original = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    let translated = super::win32_linux::resolve_xbox_path(&original);
    let Ok(path) = std::ffi::CString::new(translated.to_string_lossy().as_bytes()) else {
        _set_errno(22);
        return -1;
    };
    let result = unsafe { libc::remove(path.as_ptr()) };
    if result != 0 { update_errno_from_libc(); }
    result
}

pub extern "win64" fn _set_invalid_parameter_handler(
    handler: Option<InvalidParameterHandler>,
) -> Option<InvalidParameterHandler> {
    let old = INVALID_PARAMETER_HANDLER.swap(handler.map_or(0, |f| f as usize), Ordering::SeqCst);
    if old == 0 {
        None
    } else {
        Some(unsafe { std::mem::transmute::<usize, InvalidParameterHandler>(old) })
    }
}
pub extern "win64" fn _set_purecall_handler(
    handler: Option<PurecallHandler>,
) -> Option<PurecallHandler> {
    let old = PURECALL_HANDLER.swap(handler.map_or(0, |f| f as usize), Ordering::SeqCst);
    if old == 0 {
        None
    } else {
        Some(unsafe { std::mem::transmute::<usize, PurecallHandler>(old) })
    }
}

fn wide_slice<'a>(ptr: *const u16, count: c_int) -> Option<&'a [u16]> {
    if ptr.is_null() || count == 0 {
        return None;
    }
    let len = if count < 0 {
        c_wcslen(ptr)
    } else {
        count as usize
    };
    Some(unsafe { std::slice::from_raw_parts(ptr, len) })
}
fn locale_text(locale: *const u16) -> String {
    if locale.is_null() {
        "en-US".to_owned()
    } else {
        String::from_utf16_lossy(wide_slice(locale, -1).unwrap_or_default())
    }
}
fn compare_locale_strings(a: &[u16], b: &[u16], flags: u32) -> std::cmp::Ordering {
    let a = String::from_utf16_lossy(a);
    let b = String::from_utf16_lossy(b);
    if flags & 1 != 0 {
        a.to_lowercase().cmp(&b.to_lowercase())
    } else {
        a.cmp(&b)
    }
}
pub extern "win64" fn CompareStringEx(
    locale_name: *const u16,
    flags: u32,
    string1: *const u16,
    count1: c_int,
    string2: *const u16,
    count2: c_int,
    _version: *const c_void,
    _reserved: *mut c_void,
    _param: isize,
) -> c_int {
    let _locale = locale_text(locale_name);
    let (Some(a), Some(b)) = (wide_slice(string1, count1), wide_slice(string2, count2)) else {
        SetLastError(87);
        return 0;
    };
    match compare_locale_strings(a, b, flags) {
        std::cmp::Ordering::Less => 1,
        std::cmp::Ordering::Equal => 2,
        std::cmp::Ordering::Greater => 3,
    }
}
pub extern "win64" fn GetStringTypeW(
    info_type: u32,
    source: *const u16,
    count: c_int,
    output: *mut u16,
) -> i32 {
    let Some(source) = wide_slice(source, count) else {
        SetLastError(87);
        return 0;
    };
    if info_type != 1 || output.is_null() {
        SetLastError(87);
        return 0;
    }
    for (index, &unit) in source.iter().enumerate() {
        let ch = char::from_u32(unit as u32).unwrap_or('\u{FFFD}');
        let mut kind = 0u16;
        if ch.is_uppercase() {
            kind |= 0x0001 | 0x0100;
        }
        if ch.is_lowercase() {
            kind |= 0x0002 | 0x0100;
        }
        if ch.is_numeric() {
            kind |= 0x0004;
        }
        if ch.is_whitespace() {
            kind |= 0x0008;
        }
        if ch == ' ' || ch == '\t' {
            kind |= 0x0040;
        }
        if ch.is_control() {
            kind |= 0x0020;
        }
        if ch.is_ascii_punctuation() {
            kind |= 0x0010;
        }
        if ch.is_ascii_hexdigit() {
            kind |= 0x0080;
        }
        unsafe {
            *output.add(index) = kind;
        }
    }
    1
}
pub extern "win64" fn LCMapStringEx(
    locale_name: *const u16,
    flags: u32,
    source: *const u16,
    source_len: c_int,
    destination: *mut u16,
    destination_len: c_int,
    _version: *const c_void,
    _reserved: *mut c_void,
    _param: isize,
) -> c_int {
    let _locale = locale_text(locale_name);
    let Some(source) = wide_slice(source, source_len) else {
        SetLastError(87);
        return 0;
    };
    let text = String::from_utf16_lossy(source);
    let mapped = if flags & 0x100 != 0 {
        text.to_lowercase()
    } else if flags & 0x200 != 0 {
        text.to_uppercase()
    } else {
        text
    };
    let mut result: Vec<u16> = mapped.encode_utf16().collect();
    if source_len < 0 {
        result.push(0);
    }
    if destination.is_null() || destination_len == 0 {
        return result.len() as c_int;
    }
    if destination_len < 0 || (destination_len as usize) < result.len() {
        SetLastError(122);
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(result.as_ptr(), destination, result.len());
    }
    result.len() as c_int
}
pub extern "win64" fn GetLocaleInfoEx(
    locale_name: *const u16,
    locale_type: u32,
    output: *mut u16,
    output_len: c_int,
) -> c_int {
    let locale = locale_text(locale_name);
    let lang = locale.split(['-', '_']).next().unwrap_or("en");
    let value = match locale_type & 0xFFFF {
        0x0002 => match lang {
            "en" => "English (United States)",
            "fr" => "French (France)",
            "de" => "German (Germany)",
            _ => "English (United States)",
        },
        0x0003 => match lang {
            "en" => "ENU",
            "fr" => "FRA",
            "de" => "DEU",
            _ => "ENU",
        },
        0x0006 => match lang {
            "en" => "United States",
            "fr" => "France",
            "de" => "Germany",
            _ => "United States",
        },
        0x0059 => lang,
        0x005A | 0x0007 => match lang {
            "en" => "USA",
            "fr" => "FRA",
            "de" => "DEU",
            _ => "USA",
        },
        0x005C => &locale,
        _ => {
            SetLastError(1004);
            return 0;
        }
    };
    let encoded: Vec<u16> = value.encode_utf16().chain([0]).collect();
    if output.is_null() || output_len == 0 {
        return encoded.len() as c_int;
    }
    if output_len < 0 || (output_len as usize) < encoded.len() {
        SetLastError(122);
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(encoded.as_ptr(), output, encoded.len());
    }
    encoded.len() as c_int
}
pub extern "win64" fn LocaleNameToLCID(locale_name: *const u16, _flags: u32) -> u32 {
    match locale_text(locale_name).to_ascii_lowercase().as_str() {
        "en-us" | "en" => 0x0409,
        "en-gb" => 0x0809,
        "fr-fr" | "fr" => 0x040C,
        "de-de" | "de" => 0x0407,
        "ja-jp" | "ja" => 0x0411,
        "zh-cn" => 0x0804,
        _ => 0,
    }
}
pub extern "win64" fn FormatMessageA(
    flags: u32,
    source: *const c_void,
    message_id: u32,
    _language_id: u32,
    buffer: *mut c_char,
    size: u32,
    _arguments: *mut *mut c_void,
) -> u32 {
    let text = if flags & 0x400 != 0 && !source.is_null() {
        unsafe { std::ffi::CStr::from_ptr(source.cast()) }
            .to_string_lossy()
            .into_owned()
    } else {
        format!("Windows error {message_id}")
    };
    let allocate = flags & 0x100 != 0;
    let capacity = if allocate {
        text.len() + 1
    } else {
        size as usize
    };
    if !allocate && (buffer.is_null() || capacity == 0) {
        SetLastError(87);
        return 0;
    }
    if !allocate && text.len() >= capacity {
        SetLastError(122);
        return 0;
    }
    let out = if allocate {
        if buffer.is_null() {
            SetLastError(87);
            return 0;
        }
        let ptr = c_malloc(capacity).cast::<c_char>();
        unsafe {
            buffer.cast::<*mut c_char>().write(ptr);
        }
        ptr
    } else {
        buffer
    };
    if out.is_null() {
        SetLastError(8);
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), out.cast::<u8>(), text.len());
        *out.add(text.len()) = 0;
    }
    text.len() as u32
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
pub extern "win64" fn wcscoll(a: *const u16, b: *const u16) -> c_int {
    if a.is_null() || b.is_null() { return 0; }
    let left = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(a, c_wcslen(a)) });
    let right = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(b, c_wcslen(b)) });
    match left.cmp(&right) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}
pub extern "win64" fn _wcsicoll(a: *const u16, b: *const u16) -> c_int {
    if a.is_null() || b.is_null() { return 0; }
    let left = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(a, c_wcslen(a)) });
    let right = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(b, c_wcslen(b)) });
    match left.to_lowercase().cmp(&right.to_lowercase()) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}
pub extern "win64" fn wcstok_s(
    string: *mut u16,
    delimiters: *const u16,
    context: *mut *mut u16,
) -> *mut u16 {
    if delimiters.is_null() || context.is_null() { return std::ptr::null_mut(); }
    let mut current = if string.is_null() { unsafe { *context } } else { string };
    if current.is_null() { return std::ptr::null_mut(); }
    unsafe {
        while *current != 0 && c_wcschr(delimiters, *current).is_some() { current = current.add(1); }
        if *current == 0 {
            *context = std::ptr::null_mut();
            return std::ptr::null_mut();
        }
        let token = current;
        while *current != 0 && c_wcschr(delimiters, *current).is_none() { current = current.add(1); }
        if *current == 0 {
            *context = std::ptr::null_mut();
        } else {
            *current = 0;
            *context = current.add(1);
        }
        token
    }
}
fn c_wcschr(string: *const u16, character: u16) -> Option<()> {
    let mut index = 0;
    loop {
        let unit = unsafe { *string.add(index) };
        if unit == character { return Some(()); }
        if unit == 0 { return None; }
        index += 1;
    }
}
pub extern "win64" fn _wtoi(string: *const u16) -> c_int {
    if string.is_null() { return 0; }
    let len = c_wcslen(string);
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(string, len) });
    let text = text.trim_start();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let digits = digits.bytes().take_while(u8::is_ascii_digit).collect::<Vec<_>>();
    if digits.is_empty() { return 0; }
    let value = std::str::from_utf8(&digits).ok().and_then(|s| s.parse::<i64>().ok()).unwrap_or(i64::MAX);
    (if negative { -value } else { value }).clamp(c_int::MIN as i64, c_int::MAX as i64) as c_int
}
pub extern "win64" fn wcstombs(destination: *mut c_char, source: *const u16, max: usize) -> usize {
    if source.is_null() {
        _set_errno(22);
        return usize::MAX;
    }
    let len = c_wcslen(source);
    let units = unsafe { std::slice::from_raw_parts(source, len) };
    let mut encoded: Vec<u8> = Vec::new();
    if destination.is_null() {
        for ch in char::decode_utf16(units.iter().copied()) {
            encoded.extend(ch.unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf8(&mut [0; 4]).as_bytes());
        }
        return encoded.len();
    }
    let mut written = 0usize;
    for ch in char::decode_utf16(units.iter().copied()) {
        let mut bytes = [0u8; 4];
        let bytes = ch.unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf8(&mut bytes).as_bytes();
        if written.checked_add(bytes.len()).is_none_or(|end| end > max) { break; }
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination.cast::<u8>().add(written), bytes.len()); }
        written += bytes.len();
    }
    if written < max { unsafe { *destination.add(written) = 0; } }
    written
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

pub extern "win64" fn __stdio_common_vfprintf(
    _opts: u64,
    stream: *mut libc::FILE,
    format: *const c_char,
    _locale: *mut c_void,
    va: *mut c_void,
) -> c_int {
    if stream.is_null() || format.is_null() { return -1; }
    let text = unsafe { format_win64_va(format, va.cast::<u64>()) };
    let bytes = text.as_bytes();
    let written = unsafe { libc::fwrite(bytes.as_ptr().cast(), 1, bytes.len(), stream) };
    if written != bytes.len() { -1 } else { written.min(c_int::MAX as usize) as c_int }
}

pub extern "win64" fn __stdio_common_vfwprintf(
    opts: u64,
    stream: *mut libc::FILE,
    format: *const u16,
    locale: *mut c_void,
    va: *mut c_void,
) -> c_int {
    if stream.is_null() || format.is_null() { return -1; }
    let length = stdio_common_vswprintf(opts, std::ptr::null_mut(), 0, format, locale, va.cast());
    if length < 0 { return -1; }
    let mut output = vec![0u16; length as usize + 1];
    let actual = stdio_common_vswprintf(opts, output.as_mut_ptr(), output.len(), format, locale, va.cast());
    if actual < 0 { return -1; }
    let text = String::from_utf16_lossy(&output[..(actual as usize).min(length as usize)]);
    let bytes = text.as_bytes();
    let written = unsafe { libc::fwrite(bytes.as_ptr().cast(), 1, bytes.len(), stream) };
    if written != bytes.len() { -1 } else { actual }
}

pub extern "win64" fn __stdio_common_vsnwprintf_s(
    opts: u64,
    output: *mut u16,
    output_size: usize,
    max_count: usize,
    format: *const u16,
    locale: *mut c_void,
    va: *mut c_void,
) -> c_int {
    if output.is_null() || output_size == 0 || format.is_null() {
        _set_errno(22);
        return -1;
    }
    let required = stdio_common_vswprintf(opts, std::ptr::null_mut(), 0, format, locale, va.cast());
    if required < 0 { return -1; }
    if (max_count != usize::MAX && required as usize > max_count) || required as usize >= output_size {
        unsafe { *output = 0; }
        _set_errno(34);
        return -1;
    }
    stdio_common_vswprintf(opts, output, output_size, format, locale, va.cast())
}

pub extern "win64" fn __stdio_common_vswscanf(
    _opts: u64,
    source: *const u16,
    source_len: usize,
    format: *const u16,
    _locale: *mut c_void,
    va: *mut c_void,
) -> c_int {
    if source.is_null() || format.is_null() || va.is_null() { return -1; }
    let source_len = if source_len == usize::MAX {
        c_wcslen(source)
    } else {
        (0..source_len).take_while(|&i| unsafe { *source.add(i) } != 0).count()
    };
    let input = unsafe { std::slice::from_raw_parts(source, source_len) };
    let fmt_len = c_wcslen(format);
    let fmt = unsafe { std::slice::from_raw_parts(format, fmt_len) };
    let (mut si, mut fi, mut assigned) = (0usize, 0usize, 0i32);
    let args = va.cast::<usize>();
    let mut arg_index = 0usize;
    let next_arg = |index: &mut usize| unsafe {
        let value = *args.add(*index);
        *index += 1;
        value
    };
    while fi < fmt.len() {
        let fc = fmt[fi];
        if char::from_u32(fc as u32).is_some_and(char::is_whitespace) {
            while fi < fmt.len() && char::from_u32(fmt[fi] as u32).is_some_and(char::is_whitespace) { fi += 1; }
            while si < input.len() && char::from_u32(input[si] as u32).is_some_and(char::is_whitespace) { si += 1; }
            continue;
        }
        if fc != b'%' as u16 {
            if si >= input.len() || input[si] != fc { break; }
            si += 1;
            fi += 1;
            continue;
        }
        fi += 1;
        if fi < fmt.len() && fmt[fi] == b'%' as u16 {
            if si >= input.len() || input[si] != b'%' as u16 { break; }
            si += 1;
            fi += 1;
            continue;
        }
        let suppress = fi < fmt.len() && fmt[fi] == b'*' as u16;
        if suppress { fi += 1; }
        let mut width = usize::MAX;
        if fi < fmt.len() && (b'0' as u16..=b'9' as u16).contains(&fmt[fi]) {
            width = 0;
            while fi < fmt.len() && (b'0' as u16..=b'9' as u16).contains(&fmt[fi]) {
                width = width.saturating_mul(10).saturating_add((fmt[fi] - b'0' as u16) as usize);
                fi += 1;
            }
        }
        let mut is_long = false;
        let mut is_short = false;
        while fi < fmt.len() && matches!(fmt[fi], 108 | 104 | 73 | 122) {
            is_long |= fmt[fi] == 108 || fmt[fi] == 73 || fmt[fi] == 122;
            is_short |= fmt[fi] == 104;
            fi += 1;
        }
        if fi >= fmt.len() { break; }
        let spec = fmt[fi] as u8;
        fi += 1;
        if !matches!(spec, b'c' | b'[') {
            while si < input.len() && char::from_u32(input[si] as u32).is_some_and(char::is_whitespace) { si += 1; }
        }
        if si >= input.len() { break; }
        let start = si;
        match spec {
            b'd' | b'i' | b'u' | b'x' | b'X' => {
                let signed = matches!(spec, b'd' | b'i');
                if matches!(spec, b'd' | b'i') && matches!(input[si], 43 | 45) { si += 1; }
                let radix = if matches!(spec, b'x' | b'X') { 16 } else { 10 };
                while si < input.len() && si - start < width {
                    let unit = input[si];
                    if unit > 0x7f
                        || !(if radix == 16 {
                            (unit as u8).is_ascii_hexdigit()
                        } else {
                            (unit as u8).is_ascii_digit()
                        })
                    {
                        break;
                    }
                    si += 1;
                }
                if si == start || (si == start + 1 && matches!(input[start], 43 | 45)) { break; }
                let text = String::from_utf16_lossy(&input[start..si]);
                if !suppress {
                    let out = next_arg(&mut arg_index);
                    if out == 0 { break; }
                    if signed {
                        let number = if radix == 16 {
                            i64::from_str_radix(text.trim_start_matches("0x").trim_start_matches("0X"), radix).unwrap_or(0)
                        } else { text.parse::<i64>().unwrap_or(0) };
                        unsafe {
                            if is_long { *(out as *mut i64) = number; }
                            else if is_short { *(out as *mut i16) = number as i16; }
                            else { *(out as *mut i32) = number as i32; }
                        }
                    } else {
                        let number = u64::from_str_radix(text.trim_start_matches("0x").trim_start_matches("0X").trim_start_matches('+'), radix).unwrap_or(0);
                        unsafe {
                            if is_long { *(out as *mut u64) = number; }
                            else if is_short { *(out as *mut u16) = number as u16; }
                            else { *(out as *mut u32) = number as u32; }
                        }
                    }
                    assigned += 1;
                }
            }
            b'f' | b'F' | b'g' | b'G' | b'e' | b'E' => {
                if matches!(input[si], 43 | 45) { si += 1; }
                while si < input.len() && si - start < width
                    && matches!(input[si] as u8, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
                {
                    si += 1;
                }
                let text = String::from_utf16_lossy(&input[start..si]);
                let Some(number) = text.parse::<f64>().ok() else { break; };
                if !suppress {
                    let out = next_arg(&mut arg_index);
                    if out == 0 { break; }
                    unsafe {
                        if is_long { *(out as *mut f64) = number; }
                        else { *(out as *mut f32) = number as f32; }
                    }
                    assigned += 1;
                }
            }
            b's' | b'c' => {
                let count = if spec == b'c' { if width == usize::MAX { 1 } else { width } } else { width };
                if spec == b's' {
                    while si < input.len() && si - start < count && !char::from_u32(input[si] as u32).is_some_and(char::is_whitespace) { si += 1; }
                } else {
                    si = (si + count).min(input.len());
                }
                if si == start { break; }
                if !suppress {
                    let out = next_arg(&mut arg_index) as *mut u16;
                    if out.is_null() { break; }
                    unsafe {
                        std::ptr::copy_nonoverlapping(input[start..si].as_ptr(), out, si - start);
                        if spec == b's' { *out.add(si - start) = 0; }
                    }
                    assigned += 1;
                }
            }
            _ => break,
        }
    }
    if assigned == 0 { -1 } else { assigned }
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
"ucrtbase.dll",
"kernel32.dll",
"vcruntime140.dll",
"api-ms-win-crt-heap-l1-1-0.dll",
"api-ms-win-crt-runtime-l1-1-0.dll",
"api-ms-win-crt-environment-l1-1-0.dll",
"api-ms-win-crt-string-l1-1-0.dll",
"api-ms-win-crt-stdio-l1-1-0.dll",
"api-ms-win-crt-filesystem-l1-1-0.dll",
"api-ms-win-crt-utility-l1-1-0.dll",
"api-ms-win-crt-math-l1-1-0.dll",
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
HleExport { name: "strcat_s", address: strcat_s as *const () as usize },
HleExport { name: "atoll", address: atoll as *const () as usize },
HleExport { name: "strerror", address: strerror as *const () as usize },
HleExport { name: "_itoa", address: _itoa as *const () as usize },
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
HleExport { name: "_strdup", address: _strdup as *const () as usize },
HleExport { name: "strchr", address: c_strchr as *const () as usize },
HleExport { name: "strtok_s", address: c_strtok_s as *const () as usize },
HleExport { name: "_stricmp", address: c_stricmp as *const () as usize },
HleExport { name: "wcscmp", address: c_wcscmp as *const () as usize },
HleExport { name: "wcscoll", address: wcscoll as *const () as usize },
HleExport { name: "_wcsicoll", address: _wcsicoll as *const () as usize },
HleExport { name: "wcstok_s", address: wcstok_s as *const () as usize },
HleExport { name: "_wtoi", address: _wtoi as *const () as usize },
HleExport { name: "wcstombs", address: wcstombs as *const () as usize },
HleExport { name: "wcstoull", address: wcstoull as *const () as usize },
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
HleExport { name: "_seh_filter_exe", address: _seh_filter_exe as *const () as usize },
HleExport { name: "_invoke_watson", address: _invoke_watson as *const () as usize },
HleExport { name: "_wassert", address: _wassert as *const () as usize },
HleExport { name: "_crt_at_quick_exit", address: _crt_at_quick_exit as *const () as usize },
HleExport { name: "_c_exit", address: _c_exit as *const () as usize },
HleExport { name: "_cexit", address: cexit as *const () as usize },
HleExport { name: "_exit", address: c_exit as *const () as usize },
HleExport { name: "exit", address: c_exit as *const () as usize },
HleExport { name: "abort", address: c_abort as *const () as usize },
HleExport { name: "_errno", address: c_errno as *const () as usize },
HleExport { name: "_set_errno", address: _set_errno as *const () as usize },
HleExport { name: "_get_errno", address: _get_errno as *const () as usize },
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
HleExport { name: "rewind", address: rewind as *const () as usize },
HleExport { name: "_fseeki64", address: msvc_fseek as *const () as usize },
HleExport { name: "_ftelli64", address: msvc_ftell as *const () as usize },
HleExport { name: "__acrt_iob_func", address: acrt_iob_func as *const () as usize },
HleExport { name: "__stdio_common_vsprintf", address: stdio_common_vsprintf as *const () as usize },
HleExport { name: "__stdio_common_vsprintf_s", address: stdio_common_vsprintf_s as *const () as usize },
HleExport { name: "__stdio_common_vsscanf", address: stdio_common_vsscanf as *const () as usize },
HleExport { name: "__stdio_common_vsnprintf_s", address: stdio_common_vsnprintf_s as *const () as usize },
HleExport { name: "__stdio_common_vfprintf", address: __stdio_common_vfprintf as *const () as usize },
HleExport { name: "__stdio_common_vfwprintf", address: __stdio_common_vfwprintf as *const () as usize },
HleExport { name: "__stdio_common_vsnwprintf_s", address: __stdio_common_vsnwprintf_s as *const () as usize },
HleExport { name: "__stdio_common_vswscanf", address: __stdio_common_vswscanf as *const () as usize },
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
HleExport { name: "_stat64", address: _stat64 as *const () as usize },
HleExport { name: "_wstat64", address: _wstat64 as *const () as usize },
HleExport { name: "_wchdir", address: _wchdir as *const () as usize },
HleExport { name: "_wrmdir", address: _wrmdir as *const () as usize },
HleExport { name: "_wremove", address: _wremove as *const () as usize },
HleExport { name: "_open", address: _open as *const () as usize },
HleExport { name: "_wopen", address: _wopen as *const () as usize },
HleExport { name: "_read", address: _read as *const () as usize },
HleExport { name: "_write", address: _write as *const () as usize },
HleExport { name: "_close", address: _close as *const () as usize },
HleExport { name: "_lseeki64", address: _lseeki64 as *const () as usize },
HleExport { name: "remove", address: remove as *const () as usize },
HleExport { name: "_W_Getmonths", address: _W_Getmonths as *const () as usize },
HleExport { name: "_W_Getdays", address: _W_Getdays as *const () as usize },
HleExport { name: "_Gettnames", address: _Gettnames as *const () as usize },
HleExport { name: "_Strftime", address: _Strftime as *const () as usize },
HleExport { name: "_Wcsftime", address: _Wcsftime as *const () as usize },
HleExport { name: "__processing_throw", address: __processing_throw as *const () as usize },
HleExport { name: "__intrinsic_setjmp", address: __intrinsic_setjmp as *const () as usize },
HleExport { name: "longjmp", address: longjmp as *const () as usize },
HleExport { name: "strncpy_s", address: strncpy_s as *const () as usize },
HleExport { name: "btowc", address: btowc as *const () as usize },
HleExport { name: "_time64", address: _time64 as *const () as usize },
HleExport { name: "_difftime64", address: _difftime64 as *const () as usize },
HleExport { name: "_ftime64", address: _ftime64 as *const () as usize },
HleExport { name: "strftime", address: strftime as *const () as usize },
HleExport { name: "__setusermatherr", address: __setusermatherr as *const () as usize },
HleExport { name: "_set_invalid_parameter_handler", address: _set_invalid_parameter_handler as *const () as usize },
HleExport { name: "_set_purecall_handler", address: _set_purecall_handler as *const () as usize },
HleExport { name: "_wgetcwd", address: _wgetcwd as *const () as usize },
HleExport { name: "_W_Gettnames", address: _W_Gettnames as *const () as usize },
HleExport { name: "_Getmonths", address: _Getmonths as *const () as usize },
HleExport { name: "_Getdays", address: _Getdays as *const () as usize },
HleExport { name: "_gmtime64", address: _gmtime64 as *const () as usize },
HleExport { name: "_gmtime64_s", address: _gmtime64_s as *const () as usize },
HleExport { name: "_localtime64", address: _localtime64 as *const () as usize },
HleExport { name: "_localtime64_s", address: _localtime64_s as *const () as usize },
HleExport { name: "_mktime64", address: _mktime64 as *const () as usize },
HleExport { name: "_mkgmtime64", address: _mkgmtime64 as *const () as usize },
HleExport { name: "AddVectoredExceptionHandler", address: super::win32_linux::AddVectoredExceptionHandler as *const () as usize },
HleExport { name: "RemoveVectoredExceptionHandler", address: super::win32_linux::RemoveVectoredExceptionHandler as *const () as usize },
HleExport { name: "CompareStringEx", address: CompareStringEx as *const () as usize },
HleExport { name: "GetStringTypeW", address: GetStringTypeW as *const () as usize },
HleExport { name: "LCMapStringEx", address: LCMapStringEx as *const () as usize },
HleExport { name: "GetLocaleInfoEx", address: GetLocaleInfoEx as *const () as usize },
HleExport { name: "LocaleNameToLCID", address: LocaleNameToLCID as *const () as usize },
HleExport { name: "FormatMessageA", address: FormatMessageA as *const () as usize },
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
        let grown = HeapReAlloc(heap, 0, allocation, 64);
        assert!(!grown.is_null());
        assert!(
            unsafe { std::slice::from_raw_parts(grown.cast::<u8>(), 32) }
                .iter()
                .all(|&byte| byte == 0)
        );
        assert_eq!(HeapFree(heap, 0, grown), 1);
        assert!(HeapCreate(0, 2, 1).is_null());
    }

    #[test]
    fn tagged_malloc_and_calloc_allocations_are_aligned_and_freeable() {
        let allocation = c_malloc(24);
        assert!(!allocation.is_null());
        assert_eq!(allocation as usize & 0xf, 0);
        let header = unsafe {
            &*((allocation as *const u8)
                .sub(ALLOCATION_HEADER_SIZE)
                .cast::<AllocationHeader>())
        };
        assert_eq!(header.magic.load(Ordering::Acquire), ALLOCATION_MAGIC);
        assert_eq!(header.requested_size, 24);
        c_free(allocation);

        let duplicate = _strdup(c"owned".as_ptr());
        assert_eq!(unsafe { std::ffi::CStr::from_ptr(duplicate) }.to_bytes(), b"owned");
        c_free(duplicate.cast());

        let zeroed = c_calloc(8, 4);
        assert!(!zeroed.is_null());
        assert!(
            unsafe { std::slice::from_raw_parts(zeroed.cast::<u8>(), 32) }
                .iter()
                .all(|&byte| byte == 0)
        );
        c_free(zeroed);
        assert!(c_calloc(usize::MAX, 2).is_null());
    }

    #[test]
    fn realloc_grows_shrinks_and_accepts_null() {
        let null_allocation = c_realloc(std::ptr::null_mut(), 4);
        assert!(!null_allocation.is_null());
        unsafe {
            null_allocation.cast::<u8>().copy_from_nonoverlapping([1, 2, 3, 4].as_ptr(), 4);
        }

        let grown = c_realloc(null_allocation, 32);
        assert!(!grown.is_null());
        assert_eq!(
            unsafe { std::slice::from_raw_parts(grown.cast::<u8>(), 4) },
            [1, 2, 3, 4]
        );
        let shrunk = c_realloc(grown, 2);
        assert!(!shrunk.is_null());
        assert_eq!(
            unsafe { std::slice::from_raw_parts(shrunk.cast::<u8>(), 2) },
            [1, 2]
        );
        assert!(c_realloc(shrunk, 0).is_null());
    }

    #[test]
    fn aligned_allocations_can_be_freed_by_c_free() {
        let allocation = c_aligned_malloc(80, 64);
        assert!(!allocation.is_null());
        assert_eq!(allocation as usize & 63, 0);
        c_free(allocation);
    }

    #[test]
    fn double_free_and_foreign_pointer_free_are_safe() {
        let allocation = c_malloc(16);
        assert!(!allocation.is_null());
        c_free(allocation);
        c_free(allocation);

        #[repr(align(16))]
        struct StackBytes([u8; 32]);
        let mut stack = StackBytes([0x5a; 32]);
        let stack_ptr = stack.0.as_mut_ptr().cast::<c_void>();
        c_free(stack_ptr);
        assert_eq!(stack.0, [0x5a; 32]);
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
    fn new_ucrt_exports_perform_string_file_and_stdio_operations() {
        let wide_value: Vec<u16> = "-2147483648!".encode_utf16().chain([0]).collect();
        assert_eq!(_wtoi(wide_value.as_ptr()), c_int::MIN);
        assert_eq!(wcstoull([b'4' as u16, b'2' as u16, 0].as_ptr(), std::ptr::null_mut(), 10), 42);
        let wide_text: Vec<u16> = "hé".encode_utf16().chain([0]).collect();
        assert_eq!(wcstombs(std::ptr::null_mut(), wide_text.as_ptr(), 0), 3);
        let mut multibyte = [0i8; 4];
        assert_eq!(wcstombs(multibyte.as_mut_ptr(), wide_text.as_ptr(), multibyte.len()), 3);
        assert_eq!(unsafe { std::ffi::CStr::from_ptr(multibyte.as_ptr()) }.to_bytes(), "hé".as_bytes());
        let mut integer = [0i8; 16];
        assert_eq!(_itoa(-31, integer.as_mut_ptr(), 10), integer.as_mut_ptr());
        assert_eq!(unsafe { std::ffi::CStr::from_ptr(integer.as_ptr()) }.to_bytes(), b"-31");

        let mut tokens: Vec<u16> = "red,blue".encode_utf16().chain([0]).collect();
        let delimiters = [b',' as u16, 0];
        let mut context = std::ptr::null_mut();
        let first = wcstok_s(tokens.as_mut_ptr(), delimiters.as_ptr(), &mut context);
        let second = wcstok_s(std::ptr::null_mut(), delimiters.as_ptr(), &mut context);
        assert_eq!(String::from_utf16(unsafe { std::slice::from_raw_parts(first, c_wcslen(first)) }).unwrap(), "red");
        assert_eq!(String::from_utf16(unsafe { std::slice::from_raw_parts(second, c_wcslen(second)) }).unwrap(), "blue");
        assert_eq!(_wcsicoll([b'A' as u16, 0].as_ptr(), [b'a' as u16, 0].as_ptr()), 0);
        assert!(wcscoll([b'a' as u16, 0].as_ptr(), [b'b' as u16, 0].as_ptr()) < 0);

        let name = c"ucrt-hle-test";
        let fd = unsafe { libc::memfd_create(name.as_ptr(), 0) };
        assert!(fd >= 0);
        assert_eq!(_write(fd, b"data".as_ptr().cast(), 4), 4);
        assert_eq!(_lseeki64(fd, 0, libc::SEEK_SET), 0);
        let mut read = [0u8; 4];
        assert_eq!(_read(fd, read.as_mut_ptr().cast(), 4), 4);
        assert_eq!(&read, b"data");
        assert_eq!(_close(fd), 0);

        let manifest = std::ffi::CString::new(format!("{}/Cargo.toml", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let fd = _open(manifest.as_ptr(), 0, 0);
        assert!(fd >= 0);
        assert!(_read(fd, read.as_mut_ptr().cast(), 1) == 1);
        assert_eq!(_close(fd), 0);
        let wide_manifest: Vec<u16> = manifest.to_string_lossy().encode_utf16().chain([0]).collect();
        let fd = _wopen(wide_manifest.as_ptr(), 0, 0);
        assert!(fd >= 0);
        assert_eq!(_close(fd), 0);

        let format: Vec<u16> = "%d".encode_utf16().chain([0]).collect();
        let args = [37usize];
        let mut formatted = [0u16; 8];
        assert_eq!(
            __stdio_common_vsnwprintf_s(0, formatted.as_mut_ptr(), formatted.len(), usize::MAX, format.as_ptr(), std::ptr::null_mut(), args.as_ptr().cast_mut().cast()),
            2
        );
        assert_eq!(formatted[..3], [b'3' as u16, b'7' as u16, 0]);

        let mut scanned = 0i32;
        let scan_args = [&mut scanned as *mut i32 as usize];
        let input: Vec<u16> = " -19".encode_utf16().chain([0]).collect();
        let scan_format: Vec<u16> = "%d".encode_utf16().chain([0]).collect();
        assert_eq!(__stdio_common_vswscanf(0, input.as_ptr(), usize::MAX, scan_format.as_ptr(), std::ptr::null_mut(), scan_args.as_ptr().cast_mut().cast()), 1);
        assert_eq!(scanned, -19);
        assert_eq!(__stdio_common_vsnwprintf_s(0, formatted.as_mut_ptr(), 2, usize::MAX, format.as_ptr(), std::ptr::null_mut(), args.as_ptr().cast_mut().cast()), -1);
        assert_eq!(formatted[0], 0);
        assert_eq!(_difftime64(19, 7), 12.0);
        let mut timeb = [0u8; 16];
        _ftime64(timeb.as_mut_ptr().cast());
        assert!(unsafe { timeb.as_ptr().cast::<i64>().read_unaligned() } > 0);
        let mut errno = 0;
        assert_eq!(_set_errno(73), 0);
        assert_eq!(_get_errno(&mut errno), 0);
        assert_eq!(errno, 73);
    }

    #[test]
    fn ucrt_module_registers_requested_api_sets_and_exports() {
        let module = module();
        assert!(module.dlls.contains(&"api-ms-win-crt-environment-l1-1-0.dll"));
        for name in [
            "_wgetcwd", "_wopen", "_open", "_read", "_write", "_close", "_lseeki64",
            "wcstok_s", "_wtoi", "wcstoull", "wcstombs", "_itoa", "atoll",
            "_invoke_watson", "_wassert", "strerror", "_crt_at_quick_exit", "_c_exit",
            "_get_errno", "_seh_filter_exe", "__stdio_common_vfprintf",
            "__stdio_common_vfwprintf", "__stdio_common_vsnwprintf_s",
            "__stdio_common_vswscanf", "rewind", "_difftime64", "_ftime64", "strftime",
            "__setusermatherr", "remove", "_wcsicoll", "strcat_s", "wcscoll",
        ] {
            assert!(module.exports.iter().any(|export| export.name == name), "missing export {name}");
        }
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
        let mut narrow_output = [0i8; 16];
        assert_eq!(
            strftime(narrow_output.as_mut_ptr(), narrow_output.len(), c"%Y-%m-%d".as_ptr(), (&tm as *const libc::tm).cast()),
            10
        );
        assert_eq!(unsafe { std::ffi::CStr::from_ptr(narrow_output.as_ptr()) }.to_bytes(), b"2024-01-02");
        let format: Vec<u16> = "%Y-%m-%d".encode_utf16().chain([0]).collect();
        let mut output = [0u16; 16];
        assert_eq!(_Wcsftime(output.as_mut_ptr(), output.len(), format.as_ptr(), &tm, std::ptr::null_mut()), 10);
        assert_eq!(String::from_utf16(&output[..10]).unwrap(), "2024-01-02");
    }

    #[test]
    fn ucrt_stat64_helpers_fill_windows_layout_and_set_errno() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("metadata.bin");
        std::fs::write(&file, b"terrain").unwrap();
        let wide_path: Vec<u16> = file
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        let narrow_path = std::ffi::CString::new(file.to_string_lossy().as_bytes()).unwrap();

        let mut wide_stat = [0u8; 56];
        assert_eq!(_wstat64(wide_path.as_ptr(), wide_stat.as_mut_ptr()), 0);
        assert_eq!(
            unsafe { wide_stat.as_ptr().add(24).cast::<i64>().read_unaligned() },
            7
        );

        let mut narrow_stat = [0u8; 56];
        assert_eq!(_stat64(narrow_path.as_ptr(), narrow_stat.as_mut_ptr()), 0);
        assert_eq!(
            unsafe { narrow_stat.as_ptr().add(24).cast::<i64>().read_unaligned() },
            7
        );

        let missing: Vec<u16> = dir
            .path()
            .join("missing.bin")
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        assert_eq!(_wstat64(missing.as_ptr(), wide_stat.as_mut_ptr()), -1);
        assert_eq!(unsafe { *c_errno() }, 2);

        assert_eq!(_set_errno(123), 0);
        assert_eq!(unsafe { *c_errno() }, 123);
    }

    #[test]
    fn ucrt_time64_conversions_round_trip_and_reject_invalid_values() {
        let epoch = 0i64;
        let gmt = _gmtime64(&epoch);
        assert!(!gmt.is_null());
        let gmt = unsafe { &*gmt };
        assert_eq!((gmt.tm_year, gmt.tm_mon, gmt.tm_mday), (70, 0, 1));
        assert_eq!((gmt.tm_hour, gmt.tm_min, gmt.tm_sec), (0, 0, 0));
        let mut epoch_gmt: libc::tm = unsafe { std::mem::zeroed() };
        assert_eq!(_gmtime64_s(&mut epoch_gmt, &epoch), 0);
        assert_eq!(_mkgmtime64(&mut epoch_gmt), epoch);
        let mut epoch_local: libc::tm = unsafe { std::mem::zeroed() };
        assert_eq!(_localtime64_s(&mut epoch_local, &epoch), 0);
        assert_eq!(_mktime64(&mut epoch_local), epoch);

        let modern = 1_700_000_000i64;
        let mut converted: libc::tm = unsafe { std::mem::zeroed() };
        assert_eq!(_gmtime64_s(&mut converted, &modern), 0);
        assert_eq!(
            (
                converted.tm_year,
                converted.tm_mon,
                converted.tm_mday,
                converted.tm_hour,
                converted.tm_min,
                converted.tm_sec
            ),
            (123, 10, 14, 22, 13, 20)
        );
        assert_eq!(_mkgmtime64(&mut converted), modern);

        let local = _localtime64(&modern);
        assert!(!local.is_null());
        let mut local_copy = unsafe { *local };
        assert_eq!(_mktime64(&mut local_copy), modern);
        let mut local_secure: libc::tm = unsafe { std::mem::zeroed() };
        assert_eq!(_localtime64_s(&mut local_secure, &modern), 0);
        assert_eq!(_mktime64(&mut local_secure), modern);

        assert!(_gmtime64(std::ptr::null()).is_null());
        assert!(_localtime64(std::ptr::null()).is_null());
        let negative = -1i64;
        let too_late = MAX_TIME64 + 1;
        assert!(_gmtime64(&negative).is_null());
        assert!(_localtime64(&negative).is_null());
        assert_eq!(_gmtime64_s(std::ptr::null_mut(), &epoch), 22);
        assert_eq!(_localtime64_s(std::ptr::null_mut(), &epoch), 22);
        for invalid in [
            std::ptr::null(),
            &negative as *const i64,
            &too_late as *const i64,
        ] {
            let mut out: libc::tm = unsafe { std::mem::zeroed() };
            out.tm_year = 1;
            assert_eq!(_gmtime64_s(&mut out, invalid), 22);
            assert_eq!(out.tm_year, 0);
            out.tm_year = 1;
            assert_eq!(_localtime64_s(&mut out, invalid), 22);
            assert_eq!(out.tm_year, 0);
        }
        assert_eq!(_mktime64(std::ptr::null_mut()), -1);
        assert_eq!(_mkgmtime64(std::ptr::null_mut()), -1);
    }

    #[test]
    fn strncpy_s_obeys_bounds_and_truncate_mode() {
        let source = c"abcdef";
        let mut output = [0i8; 5];
        assert_eq!(
            strncpy_s(output.as_mut_ptr(), output.len(), source.as_ptr(), 3),
            0
        );
        assert_eq!(
            unsafe { std::ffi::CStr::from_ptr(output.as_ptr()) }.to_bytes(),
            b"abc"
        );
        assert_eq!(
            strncpy_s(
                output.as_mut_ptr(),
                output.len(),
                source.as_ptr(),
                usize::MAX
            ),
            0
        );
        assert_eq!(
            unsafe { std::ffi::CStr::from_ptr(output.as_ptr()) }.to_bytes(),
            b"abcd"
        );
        assert_eq!(
            strncpy_s(output.as_mut_ptr(), output.len(), source.as_ptr(), 5),
            34
        );
        assert_eq!(output[0], 0);
        assert_eq!(strncpy_s(std::ptr::null_mut(), 0, source.as_ptr(), 1), 22);
        let mut concat = *b"hi\0\0\0";
        assert_eq!(strcat_s(concat.as_mut_ptr().cast(), concat.len(), c"!".as_ptr()), 0);
        assert_eq!(unsafe { std::ffi::CStr::from_ptr(concat.as_ptr().cast()) }.to_bytes(), b"hi!");
        assert_eq!(strcat_s(concat.as_mut_ptr().cast(), concat.len(), c"too long".as_ptr()), 34);
        assert_eq!(concat[0], 0);
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn msvc_setjmp_and_longjmp_restore_the_saved_context() {
        assert_eq!(unsafe { victory_msvc_setjmp_longjmp_test() }, 7);
    }

    #[test]
    fn ucrt_math_locale_and_wide_runtime_helpers_work() {
        assert!((crt_log(std::f64::consts::E) - 1.0).abs() < 1e-12);
        assert!((crt_logf(std::f32::consts::E) - 1.0).abs() < 1e-6);
        let mut exponent = 0;
        assert_eq!(crt_frexp(12.0, &mut exponent), 0.75);
        assert_eq!(exponent, 4);
        assert_eq!(crt_ldexp(0.75, 4), 12.0);
        assert_eq!(btowc(b'A' as c_int), b'A' as u16);
        let mut epoch = 0;
        assert!(_time64(&mut epoch) > 0);
        assert!(epoch > 0);
        let cwd = _wgetcwd(std::ptr::null_mut(), 0);
        assert!(!cwd.is_null());
        c_free(cwd.cast());

        let locale: Vec<u16> = "en-US".encode_utf16().chain([0]).collect();
        let lower: Vec<u16> = "hello".encode_utf16().chain([0]).collect();
        let upper: Vec<u16> = "HELLO".encode_utf16().chain([0]).collect();
        assert_eq!(
            CompareStringEx(
                locale.as_ptr(),
                1,
                lower.as_ptr(),
                -1,
                upper.as_ptr(),
                -1,
                std::ptr::null(),
                std::ptr::null_mut(),
                0
            ),
            2
        );
        let source: Vec<u16> = "Ab9".encode_utf16().chain([0]).collect();
        let mut types = [0u16; 3];
        assert_eq!(GetStringTypeW(1, source.as_ptr(), 3, types.as_mut_ptr()), 1);
        assert_eq!(types, [0x181, 0x182, 0x84]);
        let mut mapped = [0u16; 8];
        assert_eq!(
            LCMapStringEx(
                locale.as_ptr(),
                0x100,
                source.as_ptr(),
                -1,
                mapped.as_mut_ptr(),
                8,
                std::ptr::null(),
                std::ptr::null_mut(),
                0
            ),
            4
        );
        assert_eq!(&mapped[..4], &[b'a' as u16, b'b' as u16, b'9' as u16, 0]);
        let mut locale_name = [0u16; 32];
        assert_eq!(
            GetLocaleInfoEx(locale.as_ptr(), 0x5C, locale_name.as_mut_ptr(), 32),
            6
        );
        assert_eq!(LocaleNameToLCID(locale.as_ptr(), 0), 0x0409);
        let mut formatted = [0i8; 32];
        assert_eq!(
            FormatMessageA(
                0x400,
                c"test message".as_ptr().cast(),
                0,
                0,
                formatted.as_mut_ptr(),
                formatted.len() as u32,
                std::ptr::null_mut()
            ),
            12
        );
        assert_eq!(
            unsafe { std::ffi::CStr::from_ptr(formatted.as_ptr()) }.to_bytes(),
            b"test message"
        );
    }

}
