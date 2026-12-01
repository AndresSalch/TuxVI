use std::collections::BTreeMap;
use std::ffi::c_void;
use std::os::fd::RawFd;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Instant;

use crate::{HleExport, HleModule};
use libc::{
    MAP_32BIT, MAP_ANONYMOUS, MAP_FAILED, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_NORESERVE,
    MAP_PRIVATE, MAP_SHARED, PROT_NONE, PROT_READ, PROT_WRITE, ftruncate, memfd_create, mmap,
    mprotect, munmap, off_t,
};

const PAGE: usize = 65536;

struct XMemState {
    next_page: usize,
    next_va_32: usize,
    next_va_40: usize,
    free_pages: Vec<usize>,
    allocs: Vec<(usize, usize)>,
    mapped_ranges: BTreeMap<usize, MappedRange>,
}

#[derive(Clone, Copy)]
struct MappedRange {
    len: usize,
    fd_offset: usize,
}

static MEMFD: OnceLock<RawFd> = OnceLock::new();
static XMEM_STATE: LazyLock<Mutex<XMemState>> = LazyLock::new(|| {
    Mutex::new(XMemState {
        next_page: 1,
        next_va_32: 0x3000_0000,
        next_va_40: 0x04_0000_0000,
        free_pages: Vec::new(),
        allocs: Vec::new(),
        mapped_ranges: BTreeMap::new(),
    })
});

type AllocRoutine = extern "win64" fn(usize, u64) -> *mut c_void;
type FreeRoutine = extern "win64" fn(*mut c_void, u64);

static ALLOC_HOOK: AtomicUsize = AtomicUsize::new(0);
static FREE_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn set_allocation_hooks(export: Option<usize>) {
    let hooks = export.map_or([0; 2], |address| {
        // SAFETY: the PE export names an aligned pair of allocation routines.
        unsafe { (address as *const [usize; 2]).read_unaligned() }
    });
    ALLOC_HOOK.store(hooks[0], Ordering::Release);
    FREE_HOOK.store(hooks[1], Ordering::Release);
    tracing::info!(
        found = hooks[0] != 0 && hooks[1] != 0,
        "xmem allocation hooks"
    );
}

fn xmem_fd() -> RawFd {
    *MEMFD.get_or_init(|| unsafe {
        memfd_create(b"victory-xmem\0".as_ptr() as *const i8, libc::MFD_CLOEXEC)
    })
}

pub extern "win64" fn XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    protect: u32,
    flags: u64,
) -> *mut c_void {
    xmem_virtual_alloc(base, size, kind, protect, flags, PAGE)
}

fn round_up(value: usize, alignment: usize) -> Option<usize> {
    value
        .checked_add(alignment.checked_sub(1)?)
        .map(|value| value & !(alignment - 1))
}

fn mmap_aligned(
    hint: *mut c_void,
    size: usize,
    prot: i32,
    flags: i32,
    alignment: usize,
    max_end: Option<usize>,
) -> *mut c_void {
    let Some(map_len) = size.checked_add(alignment - 1) else {
        return MAP_FAILED;
    };
    let mapping = unsafe { mmap(hint, map_len, prot, flags, -1, 0) };
    if mapping == MAP_FAILED || mapping.is_null() {
        return MAP_FAILED;
    }
    let start = mapping as usize;
    let Some(aligned_start) = round_up(start, alignment) else {
        unsafe { munmap(mapping, map_len) };
        return MAP_FAILED;
    };
    let Some(end) = aligned_start.checked_add(size) else {
        unsafe { munmap(mapping, map_len) };
        return MAP_FAILED;
    };
    let Some(mapping_end) = start.checked_add(map_len) else {
        unsafe { munmap(mapping, map_len) };
        return MAP_FAILED;
    };
    if end > mapping_end || max_end.is_some_and(|max_end| end > max_end) {
        unsafe { munmap(mapping, map_len) };
        return MAP_FAILED;
    }
    let prefix = aligned_start - start;
    let suffix = mapping_end - end;
    if prefix > 0 && unsafe { munmap(mapping, prefix) } != 0 {
        unsafe { munmap(mapping, map_len) };
        return MAP_FAILED;
    }
    if suffix > 0 && unsafe { munmap(end as *mut c_void, suffix) } != 0 {
        unsafe { munmap(aligned_start as *mut c_void, size) };
        return MAP_FAILED;
    }
    aligned_start as *mut c_void
}

fn xmem_virtual_alloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    protect: u32,
    flags: u64,
    requested_alignment: usize,
) -> *mut c_void {
    if size == 0 {
        return null_mut();
    }
    let prot: i32 = match protect {
        0x01 => PROT_NONE,
        0x20 => PROT_READ | libc::PROT_EXEC,
        0x40 => PROT_READ | PROT_WRITE | libc::PROT_EXEC,
        _ => PROT_READ | PROT_WRITE,
    };
    // Pure MEM_COMMIT (0x1000) without MEM_RESERVE (0x2000) on existing range: mprotect in-place!
    if !base.is_null() && (kind & 0x2000) == 0 && (kind & 0x1000) != 0 {
        const HOST_PAGE: usize = 4096;
        let address = base as usize;
        let Some(end) = address.checked_add(size).and_then(|end| round_up(end, HOST_PAGE)) else {
            tracing::warn!(base = ?base, size, "XMemVirtualAlloc commit range overflow");
            return null_mut();
        };
        let page_start = address & !(HOST_PAGE - 1);
        if unsafe { mprotect(page_start as *mut c_void, end - page_start, prot) } != 0 {
            tracing::warn!(
                base = ?base,
                size,
                error = %std::io::Error::last_os_error(),
                "XMemVirtualAlloc commit failed"
            );
            return null_mut();
        }
        return base;
    }
    let align = if (kind & 0x2000_0000) != 0 && (kind & 0x40_0000) == 0 {
        2 * 1024 * 1024
    } else {
        requested_alignment.max(PAGE)
    }
    .max(PAGE);
    if !align.is_power_of_two() {
        tracing::warn!(alignment = align, "XMemVirtualAlloc received invalid alignment");
        return null_mut();
    }
    let Some(aligned_size) = round_up(size, align) else {
        tracing::warn!(size, alignment = align, "XMemVirtualAlloc size overflow");
        return null_mut();
    };
    let mut state = XMEM_STATE.lock().unwrap();
    let is_32 = (flags & (3 << 32)) != 0;
    let map_flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE;
    let addr = if !base.is_null() {
        let requested_start = base as usize;
        let Some(requested_end) = requested_start.checked_add(aligned_size) else {
            tracing::warn!(requested = ?base, size = aligned_size, "XMemVirtualAlloc requested range overflow");
            return null_mut();
        };
        if !requested_start.is_multiple_of(align) {
            tracing::warn!(requested = ?base, alignment = align, "XMemVirtualAlloc requested address is misaligned");
            return null_mut();
        }
        let contained = state.allocs.iter().any(|&(start, len)| {
            start <= requested_start && requested_end <= start.saturating_add(len)
        });
        let fixed_flag = if contained && (kind & 0x2000_0000) != 0 {
            MAP_FIXED
        } else {
            MAP_FIXED_NOREPLACE
        };
        let p = unsafe { mmap(base, aligned_size, prot, map_flags | fixed_flag, -1, 0) };
        if p == MAP_FAILED {
            let overlaps: Vec<_> = state
                .allocs
                .iter()
                .copied()
                .filter(|&(start, len)| {
                    start < requested_end && requested_start < start.saturating_add(len)
                })
                .collect();
            tracing::warn!(
                requested = ?base,
                size = aligned_size,
                kind,
                overlapping_xmem_allocations = ?overlaps,
                error = %std::io::Error::last_os_error(),
                "XMemVirtualAlloc could not map requested address"
            );
            return null_mut();
        }
        if p != base {
            unsafe { munmap(p, aligned_size) };
            tracing::warn!(requested = ?base, actual = ?p, size = aligned_size, "XMemVirtualAlloc could not honor requested address");
            return null_mut();
        }
        p
    } else if is_32 {
        let hint = round_up(state.next_va_32, align).unwrap_or(state.next_va_32);
        let mut p = mmap_aligned(
            null_mut(),
            aligned_size,
            prot,
            map_flags | MAP_32BIT,
            align,
            Some(1usize << 32),
        );
        if p == MAP_FAILED {
            p = mmap_aligned(
                hint as *mut c_void,
                aligned_size,
                prot,
                map_flags,
                align,
                Some(1usize << 32),
            );
        }
        if p == MAP_FAILED || p.is_null() {
            return null_mut();
        }
        state.next_va_32 = (p as usize)
            .checked_add(aligned_size)
            .and_then(|end| round_up(end, PAGE))
            .unwrap_or(state.next_va_32);
        p
    } else {
        let hint = round_up(state.next_va_40, align).unwrap_or(state.next_va_40);
        let p = mmap_aligned(
            hint as *mut c_void,
            aligned_size,
            prot,
            map_flags,
            align,
            None,
        );
        if p != MAP_FAILED && !p.is_null() {
            state.next_va_40 = (p as usize)
                .checked_add(aligned_size)
                .and_then(|end| round_up(end, 2 * 1024 * 1024))
                .unwrap_or(state.next_va_40);
        }
        p
    };
    if addr == MAP_FAILED || addr.is_null() {
        return null_mut();
    }
    clear_mapped_range(&mut state, addr as usize, aligned_size);
    if !state.allocs.iter().any(|&(start, len)| {
        start <= addr as usize
            && (addr as usize).saturating_add(aligned_size) <= start.saturating_add(len)
    }) {
        if aligned_size >= (128 << 20) {
            eprintln!(
                "XMEM_BIG base={base:p} size={aligned_size:#x} kind={kind:#x} flags={flags:#x} prot={protect:#x} -> {addr:p}"
            );
        }
        state.allocs.push((addr as usize, aligned_size));
    }
    addr
}

pub extern "win64" fn title_virtual_free(address: *mut c_void, size: usize, kind: u32) -> i32 {
    if address.is_null() {
        return 1;
    }
    if (kind & 0x8000) == 0 {
        // MEM_DECOMMIT (0x4000) only: keep reservation
        return 1;
    }
    let mut state = XMEM_STATE.lock().unwrap();
    if kind & 0x8002 == 0x8002 && size != 0 {
        const HOST_PAGE: usize = 4096;
        let Some(len) = size.checked_add(HOST_PAGE - 1).map(|n| n & !(HOST_PAGE - 1))
        else {
            tracing::warn!(address = ?address, size, kind, "VirtualFree preserve-placeholder size overflow");
            return 0;
        };
        let start = address as usize;
        let Some(end) = start.checked_add(len) else {
            tracing::warn!(address = ?address, size, kind, "VirtualFree preserve-placeholder range overflow");
            return 0;
        };
        let contained = start.is_multiple_of(HOST_PAGE)
            && state.allocs.iter().any(|&(base, allocation_len)| {
                base <= start && end <= base.saturating_add(allocation_len)
            });
        if !contained {
            tracing::warn!(
                address = ?address,
                size = len,
                kind,
                "VirtualFree preserve-placeholder range is not reserved"
            );
            return 0;
        }
        let preserved = unsafe {
            mmap(
                address,
                len,
                PROT_NONE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                -1,
                0,
            )
        };
        if preserved == MAP_FAILED || preserved != address {
            tracing::warn!(
                address = ?address,
                size = len,
                error = %std::io::Error::last_os_error(),
                "VirtualFree could not preserve placeholder reservation"
            );
            return 0;
        }
        clear_mapped_range(&mut state, start, len);
        return 1;
    }
    let len = if size != 0 {
        size
    } else {
        state
            .allocs
            .iter()
            .find(|&&(a, _)| a == address as usize)
            .map_or(0, |(_, l)| *l)
    };
    let len = len.max(PAGE).next_multiple_of(4096);
    if unsafe { munmap(address, len) } == 0 {
        let freed_start = address as usize;
        let freed_end = freed_start.saturating_add(len);
        let mut remaining = Vec::with_capacity(state.allocs.len() + 1);
        for (start, allocation_len) in state.allocs.drain(..) {
            let end = start.saturating_add(allocation_len);
            if freed_end <= start || end <= freed_start {
                remaining.push((start, allocation_len));
            } else {
                if start < freed_start {
                    remaining.push((start, freed_start - start));
                }
                if freed_end < end {
                    remaining.push((freed_end, end - freed_end));
                }
            }
        }
        state.allocs = remaining;
        clear_mapped_range(&mut state, freed_start, freed_end - freed_start);
        state.next_va_40 = state
            .allocs
            .iter()
            .filter(|&&(a, l)| a >= 0x04_0000_0000 && a + l <= 0x0100_0000_0000)
            .map(|&(a, l)| (a + l).next_multiple_of(2 * 1024 * 1024))
            .max()
            .unwrap_or(0x04_0000_0000);
        state.next_va_32 = state
            .allocs
            .iter()
            .filter(|&&(a, l)| a >= 0x4000_0000 && a + l <= 0xffff_ffff)
            .map(|&(a, l)| (a + l).next_multiple_of(PAGE))
            .max()
            .unwrap_or(0x4000_0000);
    }
    1
}

pub extern "win64" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    let hook = ALLOC_HOOK.load(Ordering::Acquire);
    if hook != 0 {
        // SAFETY: loaded from the title's `__XMemAllocationHooks__` export.
        let alloc: AllocRoutine = unsafe { std::mem::transmute(hook) };
        let address = alloc(size, attributes);
        if address.is_null() {
            tracing::warn!(
                size,
                attributes = format_args!("{attributes:#x}"),
                hook = format_args!("{hook:#x}"),
                "title XMem allocation hook returned null"
            );
        }
        return address;
    }
    XMemAllocDefault(size, attributes)
}

pub extern "win64" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    let flags = if (attributes & (1 << 33)) != 0 {
        3 | 4
    } else {
        3
    };
    let shift = ((attributes >> 24) & 0x1f) as u32;
    let align = if shift >= 2 && shift <= 24 {
        1usize << shift
    } else {
        16
    };
    let Some(total) = round_up(size.max(1), align) else {
        tracing::warn!(size, alignment = align, "XMemAllocDefault size overflow");
        return null_mut();
    };
    xmem_virtual_alloc(null_mut(), total, 0x3000, 0x04, flags, align)
}

pub extern "win64" fn XMemFree(address: *mut c_void, attributes: u64) -> i32 {
    let hook = FREE_HOOK.load(Ordering::Acquire);
    if hook != 0 {
        // SAFETY: loaded from the title's `__XMemAllocationHooks__` export.
        let free: FreeRoutine = unsafe { std::mem::transmute(hook) };
        free(address, attributes);
        return 1;
    }
    XMemFreeDefault(address, attributes)
}

pub extern "win64" fn XMemFreeDefault(address: *mut c_void, _attributes: u64) -> i32 {
    title_virtual_free(address, 0, 0x8000)
}

pub extern "win64" fn XMemAllocatePhysicalPages(
    _flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> i32 {
    if count.is_null() || pages.is_null() {
        return 0;
    }
    let requested = unsafe { *count };
    let mut state = XMEM_STATE.lock().unwrap();
    let fd = xmem_fd();
    let initial_next_page = state.next_page;
    let needs_new_pages = state.free_pages.len() < requested;
    let mut reused_pages = Vec::with_capacity(if needs_new_pages {
        state.free_pages.len()
    } else {
        0
    });
    let mut allocated_new_page = false;
    for i in 0..requested {
        let page = if let Some(free_page) = state.free_pages.pop() {
            if needs_new_pages {
                reused_pages.push(free_page);
            }
            free_page
        } else {
            if state.next_page < 16 {
                state.next_page = 16;
            }
            let p = state.next_page;
            state.next_page += 16;
            allocated_new_page = true;
            p
        };
        unsafe { pages.add(i).write(page) };
    }
    if allocated_new_page {
        let Some(file_len) = state.next_page.checked_mul(4096) else {
            state.free_pages.extend(reused_pages);
            state.next_page = initial_next_page;
            unsafe { *count = 0 };
            return 0;
        };
        let Ok(file_len) = off_t::try_from(file_len) else {
            state.free_pages.extend(reused_pages);
            state.next_page = initial_next_page;
            unsafe { *count = 0 };
            return 0;
        };
        if unsafe { ftruncate(fd, file_len) } != 0 {
            tracing::warn!(
                file_len,
                error = %std::io::Error::last_os_error(),
                "XMem backing file growth failed"
            );
            state.free_pages.extend(reused_pages);
            state.next_page = initial_next_page;
            unsafe { *count = 0 };
            return 0;
        }
    }
    unsafe { *count = requested };
    1
}

pub extern "win64" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> i32 {
    if pages.is_null() {
        return 1;
    }
    let mut state = XMEM_STATE.lock().unwrap();
    for i in 0..n {
        let page = unsafe { *pages.add(i) };
        if page != 0 {
            state.free_pages.push(page);
        }
    }
    1
}

pub extern "win64" fn XMemMapPhysicalPages(
    address: *mut c_void,
    n: usize,
    pages: *const usize,
) -> *mut c_void {
    if address.is_null() {
        return null_mut();
    }
    let started = (n >= 10_000).then(Instant::now);
    let fd = xmem_fd();
    let mut state = XMEM_STATE.lock().unwrap();
    let base = address as usize;
    if pages.is_null() {
        if !map_physical_range(&mut state, fd, base, n * PAGE, None) {
            return null_mut();
        }
        log_large_mapping(n, 1, started);
        return address;
    }

    let mut i = 0;
    let mut host_ranges = 0;
    while i < n {
        let first = unsafe { *pages.add(i) };
        let mut run = 1;
        while i + run < n {
            let next = unsafe { *pages.add(i + run) };
            let contiguous = if first == 0 {
                next == 0
            } else {
                first.checked_add(run * 16) == Some(next)
            };
            if !contiguous {
                break;
            }
            run += 1;
        }
        let offset = if first == 0 {
            None
        } else {
            let Some(offset) = first.checked_mul(4096) else {
                return null_mut();
            };
            Some(offset)
        };
        if !map_physical_range(&mut state, fd, base + i * PAGE, run * PAGE, offset) {
            return null_mut();
        }
        host_ranges += 1;
        i += run;
    }
    log_large_mapping(n, host_ranges, started);
    address
}

fn log_large_mapping(pages: usize, host_ranges: usize, started: Option<Instant>) {
    if let Some(started) = started {
        tracing::info!(
            pages,
            host_ranges,
            elapsed_us = started.elapsed().as_micros(),
            "XMem large physical mapping completed"
        );
    }
}

pub extern "win64" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    n: usize,
    pages: *const usize,
) -> i32 {
    if addresses.is_null() {
        return 0;
    }
    let fd = xmem_fd();
    let mut state = XMEM_STATE.lock().unwrap();
    let mut i = 0;
    while i < n {
        let target = unsafe { *addresses.add(i) } as usize;
        if target == 0 {
            i += 1;
            continue;
        }
        let first = if pages.is_null() {
            0
        } else {
            unsafe { *pages.add(i) }
        };
        let mut run = 1;
        while i + run < n {
            let next_target = unsafe { *addresses.add(i + run) } as usize;
            if next_target != target + run * PAGE {
                break;
            }
            let next = if pages.is_null() {
                0
            } else {
                unsafe { *pages.add(i + run) }
            };
            let contiguous = if first == 0 {
                next == 0
            } else {
                first.checked_add(run * 16) == Some(next)
            };
            if !contiguous {
                break;
            }
            run += 1;
        }
        let offset = if first == 0 {
            None
        } else {
            let Some(offset) = first.checked_mul(4096) else {
                return 0;
            };
            Some(offset)
        };
        if !map_physical_range(&mut state, fd, target, run * PAGE, offset) {
            return 0;
        }
        i += run;
    }
    1
}

fn map_physical_range(
    state: &mut XMemState,
    fd: RawFd,
    target: usize,
    len: usize,
    offset: Option<usize>,
) -> bool {
    if len == 0 {
        return true;
    }
    let target_ptr = target as *mut c_void;
    let addr = match offset {
        Some(offset) => unsafe {
            mmap(
                target_ptr,
                len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_FIXED,
                fd,
                offset as off_t,
            )
        },
        None => unsafe {
            mmap(
                target_ptr,
                len,
                PROT_NONE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                -1,
                0,
            )
        },
    };
    if addr == MAP_FAILED || addr.is_null() {
        replace_mapped_range(state, target, len, None);
        tracing::warn!(
            target = ?target_ptr,
            len,
            offset,
            error = %std::io::Error::last_os_error(),
            "XMem physical page mapping failed"
        );
        return false;
    }
    replace_mapped_range(state, target, len, offset)
}

pub(crate) fn map_alias(to: u64, from: u64, size: u64) -> bool {
    if to == 0 || size == 0 {
        return false;
    }
    let len = (size as usize).next_multiple_of(PAGE);
    let fd = xmem_fd();
    let mut state = XMEM_STATE.lock().unwrap();
    if from == 0 {
        return map_physical_range(&mut state, fd, to as usize, len, None);
    }
    let Some(source_ranges) = mapped_source_ranges(&state, from as usize, len) else {
        return false;
    };
    let mut destination = to as usize;
    for (segment_len, fd_offset) in source_ranges {
        if !map_physical_range(&mut state, fd, destination, segment_len, Some(fd_offset)) {
            return false;
        }
        destination += segment_len;
    }
    true
}

fn mapped_source_ranges(
    state: &XMemState,
    source: usize,
    len: usize,
) -> Option<Vec<(usize, usize)>> {
    let end = source.checked_add(len)?;
    let mut at = source;
    let mut segments: Vec<(usize, usize)> = Vec::new();
    while at < end {
        let (&range_start, range) = state.mapped_ranges.range(..=at).next_back()?;
        let range_end = range_start.checked_add(range.len)?;
        if at >= range_end {
            return None;
        }
        let segment_len = (end - at).min(range_end - at);
        let fd_offset = range.fd_offset.checked_add(at - range_start)?;
        if let Some((previous_len, previous_offset)) = segments.last_mut()
            && previous_offset.checked_add(*previous_len) == Some(fd_offset)
        {
            *previous_len += segment_len;
        } else {
            segments.push((segment_len, fd_offset));
        }
        at += segment_len;
    }
    Some(segments)
}

#[cfg(test)]
fn mapped_offset(state: &XMemState, address: usize) -> Option<usize> {
    let (&range_start, range) = state.mapped_ranges.range(..=address).next_back()?;
    let offset = address - range_start;
    (offset < range.len).then(|| range.fd_offset + offset)
}

fn clear_mapped_range(state: &mut XMemState, start: usize, len: usize) {
    if len == 0 {
        return;
    }
    let aligned_start = start & !(PAGE - 1);
    let end = start.saturating_add(len).next_multiple_of(PAGE);
    replace_mapped_range(state, aligned_start, end - aligned_start, None);
}

fn replace_mapped_range(
    state: &mut XMemState,
    start: usize,
    len: usize,
    fd_offset: Option<usize>,
) -> bool {
    if len == 0 {
        return true;
    }
    let Some(end) = start.checked_add(len) else {
        return false;
    };
    let mut overlaps = Vec::new();
    if let Some((&base, range)) = state.mapped_ranges.range(..=start).next_back()
        && base.saturating_add(range.len) > start
    {
        overlaps.push(base);
    }
    overlaps.extend(
        state
            .mapped_ranges
            .range((
                std::ops::Bound::Excluded(start),
                std::ops::Bound::Excluded(end),
            ))
            .map(|(&base, _)| base),
    );
    for base in overlaps {
        let Some(old) = state.mapped_ranges.remove(&base) else {
            continue;
        };
        let old_end = base.saturating_add(old.len);
        if base < start {
            state.mapped_ranges.insert(
                base,
                MappedRange {
                    len: start - base,
                    fd_offset: old.fd_offset,
                },
            );
        }
        if old_end > end {
            state.mapped_ranges.insert(
                end,
                MappedRange {
                    len: old_end - end,
                    fd_offset: old.fd_offset.saturating_add(end - base),
                },
            );
        }
    }
    let Some(mut fd_offset) = fd_offset else {
        return true;
    };
    let mut range_start = start;
    let mut range_len = len;
    if let Some((&previous_start, previous)) = state.mapped_ranges.range(..range_start).next_back()
        && previous_start.saturating_add(previous.len) == range_start
        && previous.fd_offset.saturating_add(previous.len) == fd_offset
    {
        range_start = previous_start;
        range_len = range_len.saturating_add(previous.len);
        fd_offset = previous.fd_offset;
        state.mapped_ranges.remove(&previous_start);
    }
    if let Some((&next_start, next)) = state.mapped_ranges.range(range_start..).next()
        && range_start.saturating_add(range_len) == next_start
        && fd_offset.saturating_add(range_len) == next.fd_offset
    {
        range_len = range_len.saturating_add(next.len);
        state.mapped_ranges.remove(&next_start);
    }
    state.mapped_ranges.insert(
        range_start,
        MappedRange {
            len: range_len,
            fd_offset,
        },
    );
    true
}

pub(crate) fn map_aliases(entries: &[(u64, u64, u64)]) -> bool {
    entries
        .iter()
        .all(|&(va, phys, sz)| map_alias(va, phys, sz))
}

#[repr(C)]
#[derive(Default)]
pub struct WorkingSet {
    pub title_limit: usize,
    pub title_used: usize,
    pub tools_limit: usize,
    pub tools_used: usize,
    pub stack_used: u32,
    pub physical_pages: u32,
    pub gpu_optimal_limit: usize,
    pub gpu_optimal_used: usize,
    pub tools_gpu_optimal_limit: usize,
    pub tools_gpu_optimal_used: usize,
    pub kernel_pool_used: u32,
    pub kernel_pool_limit: u32,
}

#[repr(C)]
#[derive(Default)]
pub struct BasicInformation {
    pub base_address: usize,
    pub allocation_base: usize,
    pub allocation_protect: u32,
    pub partition_id: u16,
    pub _pad1: u16,
    pub region_size: usize,
    pub state: u32,
    pub protect: u32,
    pub mem_type: u32,
    pub _pad2: u32,
    pub flags: u64,
    pub tag_code: u32,
    pub tag: [u8; 4],
}

pub extern "win64" fn XMemGetWorkingSetStatistics(_which: u32, out: *mut WorkingSet) -> i32 {
    if out.is_null() {
        return 0;
    }
    let (gpu_optimal, standard) = victory_gpu::console::current().title_memory();
    let stats = WorkingSet {
        title_limit: gpu_optimal + standard,
        title_used: 256 << 20,
        gpu_optimal_limit: gpu_optimal,
        tools_limit: 256 << 20,
        tools_gpu_optimal_limit: 128 << 20,
        ..Default::default()
    };
    unsafe { out.write(stats) };
    1
}

pub extern "win64" fn XMemVirtualQuery(
    _process: isize,
    address: *const c_void,
    out: *mut BasicInformation,
) -> i32 {
    if out.is_null() {
        return 0;
    }
    let base = (address as usize) & !0xfff;
    let info = BasicInformation {
        base_address: base,
        allocation_base: base,
        allocation_protect: 0x04,
        region_size: PAGE,
        state: 0x1000,     // MEM_COMMIT
        protect: 0x04,     // PAGE_READWRITE
        mem_type: 0x20000, // MEM_PRIVATE
        flags: 0x04,       // GRAPHICS
        ..Default::default()
    };
    unsafe { out.write(info) };
    1
}

pub extern "win64" fn XMemIsToolsMemAvailable() -> i32 {
    1
}
pub extern "win64" fn XMemTransferMemory(_kind: u32, _size: usize) -> i32 {
    1
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "xmem",
        dlls: &[
            "xmem.dll",
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-memory-*",
        ],
        exports: vec![
            HleExport {
                name: "XMemGetWorkingSetStatistics",
                address: XMemGetWorkingSetStatistics as *const () as usize,
            },
            HleExport {
                name: "XMemVirtualQuery",
                address: XMemVirtualQuery as *const () as usize,
            },
            HleExport {
                name: "XMemIsToolsMemAvailable",
                address: XMemIsToolsMemAvailable as *const () as usize,
            },
            HleExport {
                name: "XMemTransferMemory",
                address: XMemTransferMemory as *const () as usize,
            },
            HleExport {
                name: "XMemVirtualAlloc",
                address: XMemVirtualAlloc as *const () as usize,
            },
            HleExport {
                name: "XMemAlloc",
                address: XMemAlloc as *const () as usize,
            },
            HleExport {
                name: "XMemAllocDefault",
                address: XMemAllocDefault as *const () as usize,
            },
            HleExport {
                name: "XMemFree",
                address: XMemFree as *const () as usize,
            },
            HleExport {
                name: "XMemFreeDefault",
                address: XMemFreeDefault as *const () as usize,
            },
            HleExport {
                name: "XMemAllocatePhysicalPages",
                address: XMemAllocatePhysicalPages as *const () as usize,
            },
            HleExport {
                name: "XMemFreePhysicalPages",
                address: XMemFreePhysicalPages as *const () as usize,
            },
            HleExport {
                name: "XMemMapPhysicalPages",
                address: XMemMapPhysicalPages as *const () as usize,
            },
            HleExport {
                name: "XMemMapPhysicalPagesScatter",
                address: XMemMapPhysicalPagesScatter as *const () as usize,
            },
        ],
    }
}

pub(crate) fn map_costs() -> Option<String> {
    None
}
pub(crate) fn pages_shown(_pages: &[usize], _off: usize, _len: usize) -> Vec<(usize, usize)> {
    Vec::new()
}
pub(crate) fn stream_notice() -> bool {
    false
}
pub(crate) fn pages_known(_pages: &[usize], _off: usize, _len: usize) -> bool {
    true
}
pub(crate) struct PageWindow {
    mapping: *mut c_void,
    mapping_len: usize,
    data_offset: usize,
    len: usize,
}

impl PageWindow {
    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the mapping covers this writable byte range until Drop.
        unsafe {
            std::slice::from_raw_parts_mut(
                (self.mapping as *mut u8).add(self.data_offset),
                self.len,
            )
        }
    }
}

impl Drop for PageWindow {
    fn drop(&mut self) {
        if unsafe { munmap(self.mapping, self.mapping_len) } != 0 {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "XMem physical page window unmap failed"
            );
        }
    }
}

pub(crate) fn page_window(pages: &[usize], offset: usize, len: usize) -> Option<PageWindow> {
    if len == 0 {
        return None;
    }
    let end = offset.checked_add(len)?;
    let first = offset / PAGE;
    let last = (end - 1) / PAGE;
    let touched = pages.get(first..=last)?;
    let first_page = *touched.first()?;
    if first_page == 0
        || touched.iter().enumerate().any(|(i, &page)| {
            i.checked_mul(16).and_then(|step| first_page.checked_add(step)) != Some(page)
        })
    {
        return None;
    }

    let file_offset = first_page.checked_mul(4096)?.checked_add(offset % PAGE)?;
    let aligned_offset = file_offset & !4095;
    let data_offset = file_offset - aligned_offset;
    let mapping_len = data_offset.checked_add(len)?.checked_add(4095)? & !4095;
    let aligned_offset = off_t::try_from(aligned_offset).ok()?;
    let mapping = unsafe {
        mmap(
            null_mut(),
            mapping_len,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            xmem_fd(),
            aligned_offset,
        )
    };
    if mapping == MAP_FAILED || mapping.is_null() {
        return None;
    }
    Some(PageWindow {
        mapping,
        mapping_len,
        data_offset,
        len,
    })
}
pub(crate) fn pages_written(_pages: &[usize], _off: usize, _len: usize) {}
pub(crate) fn write_physical(pages: &[usize], offset: usize, data: &[u8]) -> bool {
    const PHYSICAL_PAGE_SIZE: usize = 64 * 1024;
    let fd = xmem_fd();
    let mut done = 0;
    let mut off = offset;
    while done < data.len() {
        let p = off / PHYSICAL_PAGE_SIZE;
        let in_page = off % PHYSICAL_PAGE_SIZE;
        let Some(&phys) = pages.get(p) else {
            return false;
        };
        if phys == 0 {
            return false;
        }
        let Some(file_offset) = phys
            .checked_mul(4096)
            .and_then(|base| base.checked_add(in_page))
            .and_then(|at| off_t::try_from(at).ok())
        else {
            return false;
        };
        let chunk = (PHYSICAL_PAGE_SIZE - in_page).min(data.len() - done);
        let written = unsafe {
            libc::pwrite(
                fd,
                data.as_ptr().add(done).cast(),
                chunk,
                file_offset,
            )
        };
        if written < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if written == 0 {
            return false;
        }
        done += written as usize;
        off += written as usize;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_allocations_handle_zero_size_and_requested_alignment() {
        let zero = XMemAllocDefault(0, 0);
        assert!(!zero.is_null());
        assert_eq!(XMemFreeDefault(zero, 0), 1);

        let alignment = 1usize << 20;
        let aligned = XMemAllocDefault(123, 20 << 24);
        assert!(!aligned.is_null());
        assert_eq!(aligned as usize % alignment, 0);
        unsafe {
            aligned.cast::<u8>().write(0xa5);
            assert_eq!(aligned.cast::<u8>().read(), 0xa5);
        }
        assert_eq!(XMemFreeDefault(aligned, 0), 1);

        assert!(XMemAllocDefault(usize::MAX, 0).is_null());
    }

    #[test]
    fn virtual_allocation_rejects_overflow_and_honors_alignment() {
        assert!(XMemVirtualAlloc(null_mut(), usize::MAX, 0x3000, 0x04, 0).is_null());
        let alignment = 2 * 1024 * 1024;
        let address = XMemVirtualAlloc(null_mut(), 1, 0x2000_3000, 0x04, 0);
        assert!(!address.is_null());
        assert_eq!(address as usize % alignment, 0);
        assert_eq!(title_virtual_free(address, 0, 0x8000), 1);
    }

    #[test]
    fn explicit_xmem_mapping_can_replace_a_contained_large_page_range() {
        let automatic = XMemVirtualAlloc(null_mut(), 0x0b90_0000, 0x3000, 0x04, 1 << 32);
        assert!(!automatic.is_null());
        assert!((automatic as usize) < 1 << 32);
        let fixed_start = automatic as usize + 0x0550_0000;
        let fixed_size = 0x0640_0000;

        let fixed = XMemVirtualAlloc(fixed_start as *mut c_void, fixed_size, 0x2040_0000, 0x04, 0);
        assert_eq!(fixed as usize, fixed_start);

        title_virtual_free(fixed, fixed_size, 0x8000);
        title_virtual_free(automatic, 0x0b90_0000, 0x8000);
    }

    #[test]
    fn aliases_follow_virtual_source_mappings_and_track_unmaps() {
        let mut count = 2;
        let mut pages = [0; 2];
        assert_eq!(
            XMemAllocatePhysicalPages(0, &mut count, pages.as_mut_ptr()),
            1
        );
        let reserve = || XMemVirtualAlloc(null_mut(), 2 * PAGE, 0x2000, 0x04, 0);
        let (source, destination, scatter) = (reserve(), reserve(), reserve());
        assert!(!source.is_null() && !destination.is_null() && !scatter.is_null());
        assert_eq!(XMemMapPhysicalPages(source, 2, pages.as_ptr()), source);
        unsafe {
            source.cast::<u8>().write(0x11);
            source.byte_add(PAGE).cast::<u8>().write(0x22);
        }

        assert!(map_alias(
            destination as u64,
            source as u64 + PAGE as u64,
            PAGE as u64
        ));
        unsafe {
            assert_eq!(destination.cast::<u8>().read(), 0x22);
            destination.cast::<u8>().write(0x33);
            assert_eq!(source.byte_add(PAGE).cast::<u8>().read(), 0x33);
        }

        let addresses = [scatter, scatter.wrapping_byte_add(PAGE)];
        let scatter_pages = [pages[1], 0];
        assert_eq!(
            XMemMapPhysicalPagesScatter(
                addresses.as_ptr(),
                addresses.len(),
                scatter_pages.as_ptr()
            ),
            1
        );
        assert!(map_alias(
            destination.wrapping_byte_add(PAGE) as u64,
            scatter as u64,
            PAGE as u64
        ));
        unsafe {
            assert_eq!(destination.byte_add(PAGE).cast::<u8>().read(), 0x33);
        }

        assert!(map_alias(
            source as u64,
            source as u64 + PAGE as u64,
            PAGE as u64
        ));
        unsafe {
            assert_eq!(source.cast::<u8>().read(), 0x33);
        }
        assert!(map_alias(destination as u64, 0, PAGE as u64));
        assert_eq!(
            mapped_offset(&XMEM_STATE.lock().unwrap(), destination as usize),
            None
        );

        title_virtual_free(source, 2 * PAGE, 0x8000);
        title_virtual_free(destination, 2 * PAGE, 0x8000);
        title_virtual_free(scatter, 2 * PAGE, 0x8000);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    #[test]
    fn adjacent_mapping_ranges_coalesce_and_partial_replacements_split() {
        let mut state = XMemState {
            next_page: 0,
            next_va_32: 0,
            next_va_40: 0,
            free_pages: Vec::new(),
            allocs: Vec::new(),
            mapped_ranges: BTreeMap::new(),
        };
        let base = 0x1000_0000;
        assert!(replace_mapped_range(
            &mut state,
            base,
            PAGE,
            Some(0x20_0000)
        ));
        assert!(replace_mapped_range(
            &mut state,
            base + PAGE,
            PAGE,
            Some(0x20_0000 + PAGE)
        ));
        assert!(replace_mapped_range(
            &mut state,
            base + PAGE * 2,
            PAGE,
            Some(0x20_0000 + PAGE * 2)
        ));
        assert_eq!(state.mapped_ranges.len(), 1);
        assert!(replace_mapped_range(
            &mut state,
            base + PAGE,
            PAGE,
            Some(0x80_0000)
        ));
        assert_eq!(state.mapped_ranges.len(), 3);
        assert_eq!(mapped_offset(&state, base + PAGE), Some(0x80_0000));
        assert_eq!(
            mapped_offset(&state, base + PAGE * 2),
            Some(0x20_0000 + PAGE * 2)
        );
        assert!(replace_mapped_range(&mut state, base + PAGE, PAGE, None));
        assert_eq!(state.mapped_ranges.len(), 2);
        assert_eq!(mapped_offset(&state, base + PAGE), None);
    }
}
