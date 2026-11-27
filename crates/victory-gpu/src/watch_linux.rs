use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

const PAGE_SIZE: usize = 4096;

struct WatchRegion {
    start: usize,
    end: usize,
    dirty: Vec<AtomicU64>,
}

impl WatchRegion {
    fn new(start: usize, end: usize) -> Self {
        let pages = (end - start).div_ceil(PAGE_SIZE);
        let words = pages.div_ceil(64);
        let dirty = (0..words).map(|_| AtomicU64::new(0)).collect();
        Self { start, end, dirty }
    }

    fn mark_range(&self, at: usize, len: usize) {
        let s = at.max(self.start) & !(PAGE_SIZE - 1);
        let e = (at.saturating_add(len)).min(self.end).next_multiple_of(PAGE_SIZE);
        let mut p = s;
        while p < e {
            let idx = (p - self.start) / PAGE_SIZE;
            if let Some(word) = self.dirty.get(idx / 64) {
                word.fetch_or(1u64 << (idx % 64), Ordering::Release);
            }
            p += PAGE_SIZE;
        }
    }
}

static REGIONS: RwLock<Vec<WatchRegion>> = RwLock::new(Vec::new());
static REMAP_LOCK: RwLock<()> = RwLock::new(());
static PREV_SIGACTION: OnceLock<libc::sigaction> = OnceLock::new();

unsafe extern "C" fn segv_handler(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ucontext: *mut c_void,
) {
    let fault = unsafe { (*info).si_addr() } as usize;
    let fault_page = fault & !(PAGE_SIZE - 1);
    let mut handled = false;
    if let Ok(regions) = REGIONS.try_read() {
        for r in regions.iter() {
            if fault_page >= r.start && fault_page < r.end {
                let idx = (fault_page - r.start) / PAGE_SIZE;
                if let Some(word) = r.dirty.get(idx / 64) {
                    word.fetch_or(1u64 << (idx % 64), Ordering::Release);
                }
                unsafe {
                    libc::mprotect(
                        fault_page as *mut c_void,
                        PAGE_SIZE,
                        libc::PROT_READ | libc::PROT_WRITE,
                    );
                }
                handled = true;
                break;
            }
        }
    }
    if handled {
        return;
    }
    if let Some(prev) = PREV_SIGACTION.get() {
        if (prev.sa_flags & libc::SA_SIGINFO) != 0 && prev.sa_sigaction != 0 {
            type SigInfoFn = unsafe extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut c_void);
            let f: SigInfoFn = unsafe { std::mem::transmute(prev.sa_sigaction) };
            unsafe { f(sig, info, ucontext) };
            return;
        }
        let handler = prev.sa_sigaction;
        if handler != libc::SIG_DFL && handler != libc::SIG_IGN && handler != 0 {
            type SigFn = unsafe extern "C" fn(libc::c_int);
            let f: SigFn = unsafe { std::mem::transmute(handler) };
            unsafe { f(sig) };
            return;
        }
    }
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

fn ensure_handler() {
    PREV_SIGACTION.get_or_init(|| unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_sigaction = segv_handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGSEGV, &sa, &mut old);
        old
    });
}

pub(crate) fn arm_range(start: usize, len: usize) {
    if len == 0 || start == 0 {
        return;
    }
    ensure_handler();
    let page_start = start & !(PAGE_SIZE - 1);
    let page_end = (start + len).next_multiple_of(PAGE_SIZE);
    let mut regions = REGIONS.write().unwrap();
    if !regions.iter().any(|r| r.start <= page_start && r.end >= page_end) {
        regions.push(WatchRegion::new(page_start, page_end));
    }
    for r in regions.iter() {
        if page_end > r.start && page_start < r.end {
            let s = page_start.max(r.start);
            let e = page_end.min(r.end);
            let mut p = s;
            while p < e {
                let idx = (p - r.start) / PAGE_SIZE;
                if let Some(word) = r.dirty.get(idx / 64) {
                    word.fetch_and(!(1u64 << (idx % 64)), Ordering::AcqRel);
                }
                p += PAGE_SIZE;
            }
        }
    }
    unsafe {
        libc::mprotect(page_start as *mut c_void, page_end - page_start, libc::PROT_READ);
    }
}

pub(crate) fn take_dirty_pages(start: usize, len: usize) -> Vec<usize> {
    let mut out = Vec::new();
    if len == 0 || start == 0 {
        return out;
    }
    let page_start = start & !(PAGE_SIZE - 1);
    let page_end = (start + len).next_multiple_of(PAGE_SIZE);
    let regions = REGIONS.read().unwrap();
    for r in regions.iter() {
        if page_end > r.start && page_start < r.end {
            let s = page_start.max(r.start);
            let e = page_end.min(r.end);
            let mut p = s;
            while p < e {
                let idx = (p - r.start) / PAGE_SIZE;
                if let Some(word) = r.dirty.get(idx / 64) {
                    let mask = 1u64 << (idx % 64);
                    if (word.fetch_and(!mask, Ordering::AcqRel) & mask) != 0 {
                        out.push(p);
                    }
                }
                p += PAGE_SIZE;
            }
        }
    }
    out
}

pub struct Remapping(#[allow(dead_code)] RwLockWriteGuard<'static, ()>);
pub struct Reading(#[allow(dead_code)] RwLockReadGuard<'static, ()>);
pub struct KernelWrite(usize, usize);

impl Drop for KernelWrite {
    fn drop(&mut self) {
        writing(self.0, self.1);
    }
}

pub fn title_memory_remapping() -> Remapping {
    Remapping(REMAP_LOCK.write().unwrap())
}

pub fn title_memory_reading() -> Reading {
    Reading(REMAP_LOCK.read().unwrap())
}

pub fn title_memory_reading_now() -> Option<Reading> {
    REMAP_LOCK.try_read().ok().map(Reading)
}

pub fn title_memory_allocated(at: usize, len: usize) {
    if len == 0 || at == 0 {
        return;
    }
    let page_start = at & !(PAGE_SIZE - 1);
    let page_end = (at + len).next_multiple_of(PAGE_SIZE);
    let mut regions = REGIONS.write().unwrap();
    regions.push(WatchRegion::new(page_start, page_end));
}

pub fn title_memory_freed(at: usize, len: usize) {
    let page_start = at & !(PAGE_SIZE - 1);
    let page_end = (at + len).next_multiple_of(PAGE_SIZE);
    let mut regions = REGIONS.write().unwrap();
    regions.retain(|r| !(r.start >= page_start && r.end <= page_end));
}

pub fn title_memory_remapped(at: usize, len: usize) {
    title_memory_allocated(at, len);
}

pub fn title_memory_unmapping(at: usize, len: usize) {
    title_memory_freed(at, len);
}

pub fn title_memory_splitting(_at: usize, _len: usize) {}

pub fn title_memory_written(at: usize, len: usize, _pages: bool) {
    writing(at, len);
}

pub fn writing(at: usize, len: usize) {
    if len == 0 || at == 0 {
        return;
    }
    let regions = REGIONS.read().unwrap();
    for r in regions.iter() {
        if at + len > r.start && at < r.end {
            r.mark_range(at, len);
        }
    }
}

pub fn kernel_writing(at: usize, len: usize) -> KernelWrite {
    writing(at, len);
    KernelWrite(at, len)
}
