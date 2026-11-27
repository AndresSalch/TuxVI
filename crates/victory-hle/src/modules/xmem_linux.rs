use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::sync::{OnceLock, Mutex};
use std::ptr::null_mut;
use std::mem::size_of;

use libc::{memfd_create, ftruncate, mmap, munmap, MAP_PRIVATE, MAP_ANONYMOUS, MAP_FIXED, PROT_NONE, PROT_READ, PROT_WRITE, MAP_SHARED, off_t};
use victory_gpu::device;
use victory_gpu::object::{HRESULT, Iid, Object};
use victory_gpu::resource::use_allocator;
use victory_gpu::resource::use_page_mapper;
use victory_gpu::resource::use_many_page_mapper;
use victory_gpu::pipeline::known::flush_on_gpu_failure;
use victory_gpu::title_memory_freed;
use victory_loader::log_crash;
use victory_pe::ImportSymbol;

const PAGE: usize = 65536;

struct XMemState {
    next_page: usize,
    free_pages: Vec<usize>,
    allocs: HashMap<usize, usize>,
}

static MEMFD: OnceLock<RawFd> = OnceLock::new();
static XMEM_STATE: Mutex<XMemState> = Mutex::new(XMemState {
    next_page: 0,
    free_pages: Vec::new(),
    allocs: HashMap::new(),
});

pub extern "win64" fn XMemVirtualAlloc(base: *mut c_void, size: usize, kind: u32, _flags: u64, protect: u32) -> *mut c_void {
    let size = size.next_multiple_of(PAGE);
    let mut state = XMEM_STATE.lock().unwrap();
    let fd = MEMFD.get_or_init(|| unsafe { memfd_create(b"victory-xmem\0".as_ptr() as *const i8, libc::MFD_CLOEXEC) });
    let addr = if base.is_null() {
        unsafe { mmap(null_mut(), size, protect, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) }
    } else if kind & 0x1000 != 0 {
        unsafe { mmap(base, size, protect, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) }
    } else {
        null_mut()
    };
    if addr.is_null() {
        return null_mut();
    }
    state.allocs.insert(addr as usize, size);
    addr
}

pub extern "win64" fn title_virtual_free(address: *mut c_void, size: usize, kind: u32) -> i32 {
    if address.is_null() {
        return 1;
    }
    let mut state = XMEM_STATE.lock().unwrap();
    let len = if size != 0 {
        size
    } else {
        state.allocs.remove(&address as usize).unwrap_or(0)
    };
    if (kind & 0x8000) != 0 {
        title_memory_freed(address as usize, len);
    }
    unsafe { munmap(address, len.max(PAGE)) };
    1
}

pub extern "win64" fn XMemAlloc(size: usize, _attributes: u64) -> *mut c_void {
    XMemVirtualAlloc(null_mut(), size, 0, 0, PROT_READ | PROT_WRITE)
}

pub extern "win64" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    XMemAlloc(size, attributes)
}

pub extern "win64" fn XMemFree(address: *mut c_void, _attributes: u64) -> i32 {
    title_virtual_free(address, 0, 0x8000)
}

pub extern "win64" fn XMemFreeDefault(address: *mut c_void, attributes: u64) -> i32 {
    XMemFree(address, attributes)
}

pub extern "win64" fn XMemAllocatePhysicalPages(_flags: u64, count: *mut usize, pages: *mut usize) -> i32 {
    let mut state = XMEM_STATE.lock().unwrap();
    let fd = MEMFD.get_or_init(|| unsafe { memfd_create(b"victory-xmem\0".as_ptr() as *const i8, libc::MFD_CLOEXEC) });
    let mut n = *count;
    while n > 0 {
        let page = state.next_page;
        state.next_page += 1;
        if let Some(free_page) = state.free_pages.pop() {
            pages.write(free_page as u64).unwrap();
        } else {
            let new_end = state.next_page;
            unsafe { ftruncate(fd, (new_end * PAGE) as off_t) };
            pages.write(page as u64).unwrap();
        }
        n -= 1;
    }
    *count = n;
    1
}

pub extern "win64" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> i32 {
    let mut state = XMEM_STATE.lock().unwrap();
    for i in 0..n {
        let page = unsafe { *pages.add(i) };
        state.free_pages.push(page as usize);
    }
    1
}

pub extern "win64" fn XMemMapPhysicalPages(address: *mut c_void, n: usize, pages: *const usize) -> *mut c_void {
    if pages.is_null() {
        let fd = MEMFD.get_or_init(|| unsafe { memfd_create(b"victory-xmem\0".as_ptr() as *const i8, libc::MFD_CLOEXEC) });
        for i in 0..n {
            let page = unsafe { *pages.add(i) };
            let addr = unsafe { mmap((address as usize + i * PAGE) as *mut c_void, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, fd, (page * PAGE) as off_t) };
            if addr.is_null() {
                return null_mut();
            }
        }
    } else {
        for i in 0..n {
            let page = unsafe { *pages.add(i) };
            let addr = unsafe { mmap((address as usize + i * PAGE) as *mut c_void, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, -1, 0) };
            if addr.is_null() {
                return null_mut();
            }
        }
    }
    address
}

pub extern "win64" fn XMemMapPhysicalPagesScatter(addresses: *const *mut c_void, n: usize, pages: *const usize) -> i32 {
    for i in 0..n {
        let address = unsafe { *addresses.add(i) };
        let page = unsafe { *pages.add(i) };
        let addr = unsafe { mmap(address, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, -1, 0) };
        if addr.is_null() {
            return 0;
        }
    }
    1
}

pub fn map_alias(to: u64, from: u64, len: u64) -> bool {
    let fd = MEMFD.get_or_init(|| unsafe { memfd_create(b"victory-xmem\0".as_ptr() as *const i8, libc::MFD_CLOEXEC) });
    for i in 0..len {
        let addr = unsafe { mmap((to + i) as *mut c_void, 1, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, fd, (from + i) as off_t) };
        if addr.is_null() {
            return false;
        }
    }
    true
}

pub fn map_aliases(ranges: &[(u64, u64, u64)]) -> bool {
    for &(to, from, len) in ranges {
        if !map_alias(to, from, len) {
            return false;
        }
    }
    true
}

pub extern "win64" fn XMemIsToolsMemAvailable() -> i32 {
    0
}

pub extern "win64" fn XMemVirtualQuery(_proc: *mut c_void, _addr: *const c_void, out: *mut c_void) -> i32 {
    if !out.is_null() {
        unsafe { std::ptr::write_bytes(out as *mut u8, 0, 48) };
    }
    1
}

pub extern "win64" fn XMemGetWorkingSetStatistics(_which: u32, _out: *mut c_void) -> i32 {
    0
}

pub extern "win64" fn XMemTransferMemory(_kind: u32, _size: usize) -> i32 {
    1
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "xmem_linux",
        dlls: &["xmem_linux.dll"],
        exports: vec![
            HleExport { name: "VirtualFree", address: title_virtual_free as *const () as usize },
            HleExport { name: "XMemAlloc", address: XMemAlloc as *const () as usize },
            HleExport { name: "XMemFree", address: XMemFree as *const () as usize },
            HleExport { name: "XMemAllocDefault", address: XMemAllocDefault as *const () as usize },
            HleExport { name: "XMemFreeDefault", address: XMemFreeDefault as *const () as usize },
            HleExport { name: "XMemIsToolsMemAvailable", address: XMemIsToolsMemAvailable as *const () as usize },
            HleExport { name: "XMemAllocatePhysicalPages", address: XMemAllocatePhysicalPages as *const () as usize },
            HleExport { name: "XMemFreePhysicalPages", address: XMemFreePhysicalPages as *const () as usize },
            HleExport { name: "XMemMapPhysicalPages", address: XMemMapPhysicalPages as *const () as usize },
            HleExport { name: "XMemMapPhysicalPagesScatter", address: XMemMapPhysicalPagesScatter as *const () as usize },
            HleExport { name: "XMemVirtualAlloc", address: XMemVirtualAlloc as *const () as usize },
            HleExport { name: "XMemVirtualQuery", address: XMemVirtualQuery as *const () as usize },
            HleExport { name: "XMemGetWorkingSetStatistics", address: XMemGetWorkingSetStatistics as *const () as usize },
            HleExport { name: "XMemTransferMemory", address: XMemTransferMemory as *const () as usize },
        ],
    }
}
