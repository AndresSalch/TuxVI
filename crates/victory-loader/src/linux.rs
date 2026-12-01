use std::collections::HashSet;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use victory_pe::{ImageInfo, ImportSymbol};

use crate::thunks::{ImportSite, ThunkBlock, UnimplementedPolicy};
use crate::{
    DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH, ImportResolver, PreparedImage, Provenance, Resolution,
    prepare,
};

#[derive(Debug, Clone)]
pub struct LoadedImage {
    base: usize,
    size: usize,
    path: PathBuf,
    info: ImageInfo,
}

unsafe impl Send for LoadedImage {}
unsafe impl Sync for LoadedImage {}

const DLL_THREAD_ATTACH: u32 = 2;
const DLL_THREAD_DETACH: u32 = 3;
const SCARLETT_IMAGE_BASE: usize = 0x140000000;
const SCARLETT_TLS_ALLOCATOR: usize = 0x71c1560;

#[derive(Clone)]
struct ThreadImage {
    image: LoadedImage,
    attached: bool,
    quiet: bool,
}

static THREAD_IMAGES: Mutex<Vec<ThreadImage>> = Mutex::new(Vec::new());
static THREAD_NOTIFICATION_LOCK: Mutex<()> = Mutex::new(());

pub struct ThreadAttachGuard {
    images: Vec<(LoadedImage, bool)>,
}

impl ThreadAttachGuard {
    pub fn new() -> Self {
        let _serial = THREAD_NOTIFICATION_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let images: Vec<_> = THREAD_IMAGES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|entry| entry.attached)
            .map(|entry| (entry.image.clone(), entry.quiet))
            .collect();
        for (image, quiet) in &images {
            unsafe { image.notify(DLL_THREAD_ATTACH, !quiet, std::ptr::null_mut()) };
        }
        Self { images }
    }
}

impl Drop for ThreadAttachGuard {
    fn drop(&mut self) {
        let _serial = THREAD_NOTIFICATION_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (image, quiet) in self.images.iter().rev() {
            unsafe { image.notify(DLL_THREAD_DETACH, !quiet, std::ptr::null_mut()) };
        }
    }
}

pub fn disable_thread_calls(base: usize) -> Option<bool> {
    let mut images = THREAD_IMAGES.lock().unwrap_or_else(|e| e.into_inner());
    let entry = images.iter_mut().find(|entry| entry.image.base == base)?;
    if entry.image.info.tls.is_some() {
        Some(false)
    } else {
        entry.quiet = true;
        Some(true)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingImport {
    pub dll: String,
    pub symbol: String,
}

#[derive(Debug, Default, Clone)]
pub struct BindReport {
    pub hle: usize,
    pub host: usize,
    pub title: usize,
    pub missing: Vec<MissingImport>,
}

pub fn load(prepared: &PreparedImage, dir: &Path) -> Result<LoadedImage> {
    victory_core::ensure_outside_repo(dir)?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(prepared.file_name());
    crate::publish::write_if_changed(&path, &prepared.bytes)
        .with_context(|| format!("publishing {}", path.display()))?;

    let size = (prepared.info.size_of_image as usize)
        .max(4096)
        .next_multiple_of(4096);
    // SAFETY: reserving anonymous virtual memory for the PE32+ image span.
    let ptr = unsafe {
        libc::mmap(
            prepared.info.image_base as *mut c_void,
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        bail!(
            "mmap({}) failed: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }
    let base = ptr as usize;
    if base != prepared.info.image_base as usize && !prepared.info.has_relocations {
        // SAFETY: unmapping failed non-relocatable reservation.
        unsafe { libc::munmap(ptr, size) };
        bail!(
            "image {} has no relocations and preferred base {:#x} was unavailable",
            path.display(),
            prepared.info.image_base
        );
    }

    let hdr_len = prepared
        .info
        .sections
        .iter()
        .map(|s| s.file_offset as usize)
        .min()
        .unwrap_or(0x400)
        .min(prepared.bytes.len())
        .min(size);
    // SAFETY: `base..base+size` is freshly mapped and writable.
    unsafe { std::ptr::copy_nonoverlapping(prepared.bytes.as_ptr(), base as *mut u8, hdr_len) };

    for sec in &prepared.info.sections {
        let src_off = sec.file_offset as usize;
        let dst_off = sec.rva as usize;
        let len = (sec.file_size as usize)
            .min(prepared.bytes.len().saturating_sub(src_off))
            .min(size.saturating_sub(dst_off));
        if len > 0 {
            // SAFETY: bounds checked against `prepared.bytes` and `size`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    prepared.bytes.as_ptr().add(src_off),
                    (base + dst_off) as *mut u8,
                    len,
                );
            }
        }
    }

    let delta = (base as isize).wrapping_sub(prepared.info.image_base as isize);
    if delta != 0 {
        if let Some(reloc) = prepared.info.sections.iter().find(|s| s.name == ".reloc") {
            let start = reloc.file_offset as usize;
            let end = (start + reloc.file_size as usize).min(prepared.bytes.len());
            let mut cur = &prepared.bytes[start..end];
            while cur.len() >= 8 {
                let page_rva = u32::from_le_bytes(cur[0..4].try_into().unwrap()) as usize;
                let block_size = u32::from_le_bytes(cur[4..8].try_into().unwrap()) as usize;
                if block_size < 8 || block_size > cur.len() {
                    break;
                }
                for chunk in cur[8..block_size].chunks_exact(2) {
                    let entry = u16::from_le_bytes([chunk[0], chunk[1]]);
                    if (entry >> 12) == 10 {
                        let target = (base + page_rva + (entry & 0x0FFF) as usize) as *mut u64;
                        // SAFETY: target lies within mapped relocatable section.
                        unsafe {
                            let val = target.read_unaligned();
                            target.write_unaligned((val as isize).wrapping_add(delta) as u64);
                        }
                    }
                }
                cur = &cur[block_size..];
            }
        }
    }

    for sec in &prepared.info.sections {
        let span = (sec.virtual_size.max(sec.file_size) as usize).max(1);
        let page_start = (base + sec.rva as usize) & !4095;
        let page_end = (base + sec.rva as usize + span + 4095) & !4095;
        let mut prot = libc::PROT_READ;
        if (sec.characteristics & 0x8000_0000) != 0 {
            prot |= libc::PROT_WRITE;
        }
        if (sec.characteristics & 0x2000_0000) != 0 {
            prot |= libc::PROT_EXEC;
        }
        // SAFETY: page-aligned range inside mapped image.
        unsafe { libc::mprotect(page_start as *mut c_void, page_end - page_start, prot) };
    }

    unsafe { crate::resolution::apply_asked(base, size) };
    Ok(LoadedImage {
        base,
        size,
        path,
        info: prepared.info.clone(),
    })
}

pub fn load_title_dlls(
    main: &ImageInfo,
    title_dir: &Path,
    cache_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<Vec<(String, LoadedImage)>> {
    let mut loaded = Vec::new();
    map_imports(
        main,
        (title_dir, cache_dir),
        wanted,
        &mut HashSet::new(),
        &mut loaded,
    )?;
    Ok(loaded)
}

pub fn load_title_dll(
    name: &str,
    title_dir: &Path,
    cache_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<Vec<(String, LoadedImage)>> {
    let mut loaded = Vec::new();
    map_dll(
        name,
        (title_dir, cache_dir),
        wanted,
        &mut HashSet::new(),
        &mut loaded,
    )?;
    Ok(loaded)
}

fn map_imports(
    info: &ImageInfo,
    dirs: (&Path, &Path),
    wanted: &dyn Fn(&str) -> bool,
    seen: &mut HashSet<String>,
    loaded: &mut Vec<(String, LoadedImage)>,
) -> Result<()> {
    for m in info.imports.iter().chain(&info.delay_imports) {
        map_dll(&m.dll, dirs, wanted, seen, loaded)?;
    }
    Ok(())
}

fn map_dll(
    name: &str,
    dirs: (&Path, &Path),
    wanted: &dyn Fn(&str) -> bool,
    seen: &mut HashSet<String>,
    loaded: &mut Vec<(String, LoadedImage)>,
) -> Result<()> {
    let name = name.to_ascii_lowercase();
    let mut path = dirs.0.join(&name);
    if !path.is_file() {
        if let Ok(rd) = std::fs::read_dir(dirs.0) {
            for ent in rd.flatten() {
                if ent
                    .file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&name)
                {
                    path = ent.path();
                    break;
                }
            }
        }
    }
    if !seen.insert(name.clone()) || !wanted(&name) || !path.is_file() {
        return Ok(());
    }
    let original = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let prepared = prepare(&original).with_context(|| format!("preparing {}", path.display()))?;
    let image = load(&prepared, dirs.1).with_context(|| format!("loading {}", path.display()))?;
    map_imports(&image.info, dirs, wanted, seen, loaded)?;
    loaded.push((name, image));
    Ok(())
}

pub struct WithTitleDlls<'a> {
    pub inner: &'a dyn ImportResolver,
    pub dlls: &'a [(String, LoadedImage)],
}

impl ImportResolver for WithTitleDlls<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        let found = self.inner.resolve(dll, symbol);
        if found != Resolution::Missing {
            return found;
        }
        self.dlls
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(dll))
            .and_then(|(_, img)| img.export_symbol(symbol))
            .map_or(Resolution::Missing, |address| Resolution::Found {
                address,
                provenance: Provenance::Title,
            })
    }
}

impl LoadedImage {
    fn initialize_title_tls_block(block: &mut [u8], image_base: usize) {
        if image_base != SCARLETT_IMAGE_BASE || block.len() < 0x13b0 {
            return;
        }
        block[4..8].copy_from_slice(&0x8000_0000u32.to_ne_bytes());
        block[0x13a8..0x13b0]
            .copy_from_slice(&(image_base + SCARLETT_TLS_ALLOCATOR).to_ne_bytes());
    }

    pub fn init_thread_teb(image_base: usize) {
        if image_base == SCARLETT_IMAGE_BASE {
            unsafe {
                let pool0 = *((image_base + 0xaad45b8) as *const usize);
                if pool0 > 0x100000 && pool0 != image_base + SCARLETT_TLS_ALLOCATOR {
                    let g_alloc8 = (image_base + 0xaad45f8) as *mut usize;
                    if *g_alloc8 == image_base + SCARLETT_TLS_ALLOCATOR {
                        *g_alloc8 = pool0;
                    }
                }
                let arena_base = (image_base + 0x75ddbc0) as *mut usize;
                let arena_cap = (image_base + 0x75ddbc8) as *mut usize;
                let arena_off = (image_base + 0x75ddbd0) as *mut usize;
                if *arena_base == 0 && *arena_cap == 0 {
                    let cap = 64 * 1024 * 1024usize;
                    let ptr = libc::mmap(
                        std::ptr::null_mut(),
                        cap,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                        -1,
                        0,
                    );
                    if ptr != libc::MAP_FAILED && !ptr.is_null() {
                        *arena_base = ptr as usize;
                        *arena_cap = cap;
                        *arena_off = 0;
                    }
                }
            }
        }
        unsafe {
            let ss_mem = libc::mmap(
                std::ptr::null_mut(),
                0x100000,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if ss_mem != libc::MAP_FAILED && !ss_mem.is_null() {
                let ss = libc::stack_t {
                    ss_sp: ss_mem,
                    ss_flags: 0,
                    ss_size: 0x100000,
                };
                libc::sigaltstack(&ss, std::ptr::null_mut());
            }
        }
        let teb_size = 0x3000usize;
        let mem = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                teb_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if mem == libc::MAP_FAILED || mem.is_null() {
            return;
        }
        unsafe {
            let teb = mem as *mut u8;
            let mut attr: libc::pthread_attr_t = std::mem::zeroed();
            let mut s_addr = std::ptr::null_mut();
            let mut s_size = 0usize;
            if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) == 0
                && libc::pthread_attr_getstack(&attr, &mut s_addr, &mut s_size) == 0
                && !s_addr.is_null()
                && s_size > 0
            {
                *(teb.add(0x08) as *mut usize) = s_addr as usize + s_size;
                *(teb.add(0x10) as *mut usize) = s_addr as usize;
            } else {
                let sp = &attr as *const _ as usize;
                *(teb.add(0x08) as *mut usize) = (sp + 0x100000) & !0xfff;
                *(teb.add(0x10) as *mut usize) = sp.saturating_sub(0x800000) & !0xfff;
            }
            libc::pthread_attr_destroy(&mut attr);
            *(teb.add(0x30) as *mut usize) = teb as usize;
            // RAGE's recursive locks lazily assign a unique ID when this slot is -1.
            *(teb.add(0x1454) as *mut u32) = u32::MAX;
            let tls_array = teb.add(0x1000);
            *(teb.add(0x58) as *mut usize) = tls_array as usize;
            if image_base > 0x100000 {
                let pe_off = *((image_base + 0x3c) as *const u32) as usize;
                let tls_dir_rva =
                    *((image_base + pe_off + 24 + 112 + 9 * 8) as *const u32) as usize;
                if tls_dir_rva != 0 {
                    let dir = (image_base + tls_dir_rva) as *const u64;
                    let start_va = *dir as usize;
                    let end_va = *dir.add(1) as usize;
                    let zero_fill = *((image_base + tls_dir_rva + 32) as *const u32) as usize;
                    let raw_len = end_va.saturating_sub(start_va);
                    let total_len = (raw_len + zero_fill).max(0x2000);
                    let tls_block = libc::mmap(
                        std::ptr::null_mut(),
                        total_len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                        -1,
                        0,
                    ) as *mut u8;
                    if !tls_block.is_null() && tls_block != libc::MAP_FAILED as *mut u8 {
                        if raw_len > 0 && start_va > 0x100000 {
                            std::ptr::copy_nonoverlapping(
                                start_va as *const u8,
                                tls_block,
                                raw_len,
                            );
                        }
                        *(tls_array as *mut usize) = tls_block as usize;
                        if image_base == SCARLETT_IMAGE_BASE && total_len >= 0x13b0 {
                            let block = std::slice::from_raw_parts_mut(tls_block, total_len);
                            Self::initialize_title_tls_block(block, image_base);
                        }
                    }
                }
            }
            libc::syscall(libc::SYS_arch_prctl, 0x1001usize, teb as usize);
        }
    }

    pub fn base(&self) -> usize {
        self.base
    }
    pub fn info(&self) -> &ImageInfo {
        &self.info
    }

    pub fn export(&self, name: &str) -> Option<usize> {
        self.info
            .exports
            .iter()
            .find(|e| {
                e.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
            .and_then(|e| e.rva.map(|rva| self.base + rva as usize))
    }

    pub fn export_symbol(&self, symbol: &ImportSymbol) -> Option<usize> {
        match symbol {
            ImportSymbol::Name { name, .. } => self.export(name),
            ImportSymbol::Ordinal(o) => self
                .info
                .exports
                .iter()
                .find(|e| e.ordinal == *o)
                .and_then(|e| e.rva.map(|rva| self.base + rva as usize)),
        }
    }

    pub fn bind_imports(
        &self,
        resolver: &dyn ImportResolver,
        policy: UnimplementedPolicy,
    ) -> Result<BindReport> {
        let mut report = BindReport::default();
        let mut slots = Vec::with_capacity(self.info.import_count());
        let mut unresolved = Vec::new();
        for m in self.info.imports.iter().chain(&self.info.delay_imports) {
            for e in &m.entries {
                match resolver.resolve(&m.dll, &e.symbol) {
                    Resolution::Found {
                        address,
                        provenance,
                    } => {
                        match provenance {
                            Provenance::Hle => report.hle += 1,
                            Provenance::Host => report.host += 1,
                            Provenance::Title => report.title += 1,
                        }
                        slots.push((e.iat_slot_rva, address));
                    }
                    Resolution::Missing => unresolved.push((e.iat_slot_rva, &m.dll, &e.symbol)),
                }
            }
        }
        if !unresolved.is_empty() {
            let mut block = ThunkBlock::new(unresolved.len())?;
            for (slot, dll, symbol) in unresolved {
                let site: &'static ImportSite = Box::leak(Box::new(ImportSite {
                    dll: dll.to_owned(),
                    symbol: symbol.to_string(),
                    policy,
                    calls: AtomicU64::new(0),
                }));
                slots.push((slot, block.emit(site)?));
                report.missing.push(MissingImport {
                    dll: site.dll.clone(),
                    symbol: site.symbol.clone(),
                });
            }
            block.seal()?;
        }
        self.write_slots(&slots)?;
        Ok(report)
    }

    fn write_slots(&self, slots: &[(u32, usize)]) -> Result<()> {
        for &(rva, address) in slots {
            let slot = (self.base + rva as usize) as *mut u64;
            // SAFETY: target lies within mapped image.
            unsafe {
                let page = (slot as usize) & !0xfff;
                libc::mprotect(
                    page as *mut c_void,
                    0x2000,
                    libc::PROT_READ | libc::PROT_WRITE,
                );
                slot.write_unaligned(address as u64);
            }
        }
        Ok(())
    }

    pub unsafe fn run_tls_callbacks(&self, reason: u32) {
        unsafe { self.tls_callbacks(reason, std::ptr::null_mut()) }
    }

    unsafe fn tls_callbacks(&self, reason: u32, reserved: *mut c_void) {
        let Some(tls) = &self.info.tls else { return };
        for &rva in &tls.callback_rvas {
            type TlsCallback = unsafe extern "win64" fn(*mut c_void, u32, *mut c_void);
            let cb: TlsCallback = unsafe { std::mem::transmute(self.base + rva as usize) };
            unsafe { cb(self.base as *mut c_void, reason, reserved) };
        }
    }

    pub unsafe fn attach(&self) -> Result<()> {
        if unsafe { self.notify(DLL_PROCESS_ATTACH, true, std::ptr::null_mut()) } == Some(0) {
            bail!("DllMain returned FALSE");
        }
        Ok(())
    }

    pub unsafe fn detach(&self) {
        unsafe { self.notify(DLL_PROCESS_DETACH, true, std::ptr::null_mut()) };
    }

    pub(crate) unsafe fn notify(
        &self,
        reason: u32,
        dll_main: bool,
        reserved: *mut c_void,
    ) -> Option<i32> {
        unsafe { self.tls_callbacks(reason, reserved) };
        if !dll_main || !self.info.is_dll() || self.info.entry_rva == 0 {
            return None;
        }
        type DllMain = unsafe extern "win64" fn(*mut c_void, u32, *mut c_void) -> i32;
        let main: DllMain =
            unsafe { std::mem::transmute(self.base + self.info.entry_rva as usize) };
        Some(unsafe { main(self.base as *mut c_void, reason, reserved) })
    }

    unsafe fn call_entry(&self) -> u32 {
        type Entry = unsafe extern "win64" fn(*mut c_void) -> u32;
        let entry: Entry = unsafe { std::mem::transmute(self.base + self.info.entry_rva as usize) };
        unsafe { entry(std::ptr::null_mut()) }
    }

    pub unsafe fn spawn_main(
        self: Arc<Self>,
        dlls: Vec<(String, LoadedImage)>,
    ) -> Result<std::thread::JoinHandle<Result<u32>>> {
        let stack = (self.info.stack_reserve as usize).max(32 << 20);
        std::thread::Builder::new()
            .name("title-main".into())
            .stack_size(stack)
            .spawn(move || {
                Self::init_thread_teb(self.base);
                let _serial = THREAD_NOTIFICATION_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                {
                    let mut images = THREAD_IMAGES.lock().unwrap_or_else(|e| e.into_inner());
                    images.clear();
                    images.extend(dlls.iter().map(|(_, image)| ThreadImage {
                        image: image.clone(),
                        attached: false,
                        quiet: false,
                    }));
                    images.push(ThreadImage {
                        image: self.as_ref().clone(),
                        attached: false,
                        quiet: false,
                    });
                }
                for (name, dll) in &dlls {
                    unsafe { dll.attach() }.with_context(|| format!("attaching {name}"))?;
                    if let Some(image) = THREAD_IMAGES
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter_mut()
                        .find(|entry| entry.image.base == dll.base)
                    {
                        image.attached = true;
                    }
                }
                unsafe { self.run_tls_callbacks(DLL_PROCESS_ATTACH) };
                if let Some(image) = THREAD_IMAGES
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter_mut()
                    .find(|entry| entry.image.base == self.base)
                {
                    image.attached = true;
                }
                drop(_serial);
                // The CRT entrypoint consumes `.CRT$XCA`..`.CRT$XCZ` via
                // `_initterm`; the loader runs TLS callbacks above, not those
                // constructor tables, so global constructors run exactly once.
                Ok(unsafe { self.call_entry() })
            })
            .context("spawning title main thread")
    }

    pub unsafe fn unload(self) {
        THREAD_IMAGES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|entry| entry.image.base != self.base);
        unsafe { libc::munmap(self.base as *mut c_void, self.size) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use victory_pe::TlsInfo;

    static STARTUP_ORDER: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    static THREAD_NOTIFICATION_ORDER: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

    #[test]
    fn initializes_scarlett_tls_allocator_only_for_complete_title_tls_blocks() {
        let mut block = vec![0u8; 0x13b0];
        LoadedImage::initialize_title_tls_block(&mut block, SCARLETT_IMAGE_BASE);
        assert_eq!(
            u32::from_ne_bytes(block[4..8].try_into().unwrap()),
            0x8000_0000
        );
        assert_eq!(
            usize::from_ne_bytes(block[0x13a8..0x13b0].try_into().unwrap()),
            SCARLETT_IMAGE_BASE + SCARLETT_TLS_ALLOCATOR
        );

        let mut short_block = vec![0xA5; 0x13af];
        LoadedImage::initialize_title_tls_block(&mut short_block, SCARLETT_IMAGE_BASE);
        assert!(short_block.iter().all(|&byte| byte == 0xA5));

        let mut other_image = vec![0x5A; 0x13b0];
        LoadedImage::initialize_title_tls_block(&mut other_image, 0x150000000);
        assert!(other_image.iter().all(|&byte| byte == 0x5A));
    }

    extern "win64" fn thread_tls_callback(_: *mut c_void, reason: u32, _: *mut c_void) {
        THREAD_NOTIFICATION_ORDER
            .lock()
            .unwrap()
            .push(if reason == DLL_THREAD_ATTACH {
                "TLS thread attach"
            } else {
                "TLS thread detach"
            });
    }

    extern "win64" fn thread_dll_entry(_: *mut c_void, reason: u32, _: *mut c_void) -> i32 {
        THREAD_NOTIFICATION_ORDER
            .lock()
            .unwrap()
            .push(if reason == DLL_THREAD_ATTACH {
                "DllMain thread attach"
            } else {
                "DllMain thread detach"
            });
        1
    }

    extern "win64" fn first_tls_callback(_: *mut c_void, reason: u32, reserved: *mut c_void) {
        assert_eq!(reason, DLL_PROCESS_ATTACH);
        assert!(reserved.is_null());
        STARTUP_ORDER.lock().unwrap().push("first TLS callback");
    }

    extern "win64" fn second_tls_callback(_: *mut c_void, reason: u32, reserved: *mut c_void) {
        assert_eq!(reason, DLL_PROCESS_ATTACH);
        assert!(reserved.is_null());
        STARTUP_ORDER.lock().unwrap().push("second TLS callback");
    }

    extern "win64" fn crt_entry(_: *mut c_void) -> u32 {
        let mut order = STARTUP_ORDER.lock().unwrap();
        order.push("CRT global constructors");
        order.push("user entry point");
        0x1234
    }

    #[test]
    fn tls_callbacks_run_in_image_order_before_the_crt_entry() {
        STARTUP_ORDER.lock().unwrap().clear();
        let addresses = [
            first_tls_callback as *const () as usize,
            second_tls_callback as *const () as usize,
            crt_entry as *const () as usize,
        ];
        let base = *addresses.iter().min().unwrap();
        let rva = |address: usize| u32::try_from(address - base).unwrap();
        let entry_rva = rva(addresses[2]);
        let image = LoadedImage {
            base,
            size: entry_rva as usize + 1,
            path: PathBuf::new(),
            info: ImageInfo {
                machine: victory_pe::MACHINE_AMD64,
                characteristics: 0,
                timestamp: 0,
                subsystem: 0,
                dll_characteristics: 0,
                image_base: base as u64,
                size_of_image: entry_rva + 1,
                entry_rva,
                stack_reserve: 0,
                stack_commit: 0,
                sections: Vec::new(),
                imports: Vec::new(),
                delay_imports: Vec::new(),
                exports: Vec::new(),
                tls: Some(TlsInfo {
                    directory_rva: 0,
                    callbacks_va: 0,
                    callback_rvas: vec![rva(addresses[0]), rva(addresses[1])],
                }),
                has_relocations: false,
                has_exception_table: false,
                has_load_config: false,
                codeview: None,
            },
        };

        unsafe {
            image.run_tls_callbacks(DLL_PROCESS_ATTACH);
            assert_eq!(image.call_entry(), 0x1234);
        }
        assert_eq!(
            *STARTUP_ORDER.lock().unwrap(),
            [
                "first TLS callback",
                "second TLS callback",
                "CRT global constructors",
                "user entry point"
            ]
        );
    }

    #[test]
    fn thread_notifications_bracket_the_thread_start_routine() {
        THREAD_NOTIFICATION_ORDER.lock().unwrap().clear();
        let callback = thread_tls_callback as *const () as usize;
        let entry = thread_dll_entry as *const () as usize;
        let base = callback.min(entry) - 1;
        let image = LoadedImage {
            base,
            size: entry.max(callback) - base + 1,
            path: PathBuf::new(),
            info: ImageInfo {
                machine: victory_pe::MACHINE_AMD64,
                characteristics: victory_pe::layout::file_flags::DLL as u16,
                timestamp: 0,
                subsystem: 0,
                dll_characteristics: 0,
                image_base: base as u64,
                size_of_image: (entry.max(callback) - base + 1) as u32,
                entry_rva: u32::try_from(entry - base).unwrap(),
                stack_reserve: 0,
                stack_commit: 0,
                sections: Vec::new(),
                imports: Vec::new(),
                delay_imports: Vec::new(),
                exports: Vec::new(),
                tls: Some(TlsInfo {
                    directory_rva: 0,
                    callbacks_va: callback as u64,
                    callback_rvas: vec![u32::try_from(callback - base).unwrap()],
                }),
                has_relocations: false,
                has_exception_table: false,
                has_load_config: false,
                codeview: None,
            },
        };
        THREAD_IMAGES.lock().unwrap().push(ThreadImage {
            image: image.clone(),
            attached: true,
            quiet: false,
        });

        {
            let _notifications = ThreadAttachGuard::new();
            THREAD_NOTIFICATION_ORDER
                .lock()
                .unwrap()
                .push("thread start routine");
        }

        THREAD_IMAGES
            .lock()
            .unwrap()
            .retain(|registered| registered.image.base != image.base);
        assert_eq!(
            *THREAD_NOTIFICATION_ORDER.lock().unwrap(),
            [
                "TLS thread attach",
                "DllMain thread attach",
                "thread start routine",
                "TLS thread detach",
                "DllMain thread detach",
            ]
        );
    }
}
