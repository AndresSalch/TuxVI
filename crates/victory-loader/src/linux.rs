use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Condvar, Mutex, Once};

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
const TEB_SIZE: usize = 0x4000;
const TLS_ARRAY_OFFSET: usize = 0x1800;
const TLS_ARRAY_CAPACITY: usize = 1024;

thread_local! {
    static CURRENT_TEB: Cell<usize> = const { Cell::new(0) };
}

#[derive(Clone)]
struct ThreadImage {
    image: LoadedImage,
    attached: bool,
    quiet: bool,
}

#[derive(Clone)]
struct TlsModule {
    image: LoadedImage,
    index: usize,
    primary: bool,
}

static THREAD_IMAGES: Mutex<Vec<ThreadImage>> = Mutex::new(Vec::new());
static TLS_MODULES: Mutex<Vec<TlsModule>> = Mutex::new(Vec::new());
static THREAD_NOTIFICATION_LOCK: ReentrantLock = ReentrantLock {
    state: Mutex::new((None, 0)),
    changed: Condvar::new(),
};

struct ReentrantLock {
    state: Mutex<(Option<std::thread::ThreadId>, usize)>,
    changed: Condvar,
}

impl ReentrantLock {
    fn lock(&self) -> ReentrantLockGuard<'_> {
        let current = std::thread::current().id();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &state.0 {
                None => {
                    state.0 = Some(current.clone());
                    state.1 = 1;
                    break;
                }
                Some(owner) if *owner == current => {
                    state.1 += 1;
                    break;
                }
                Some(_) => {
                    state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        ReentrantLockGuard {
            lock: self,
            _not_send: std::marker::PhantomData,
        }
    }
}

struct ReentrantLockGuard<'a> {
    lock: &'a ReentrantLock,
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Drop for ReentrantLockGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.lock.state.lock().unwrap_or_else(|e| e.into_inner());
        state.1 -= 1;
        if state.1 == 0 {
            state.0 = None;
            self.lock.changed.notify_one();
        }
    }
}

pub struct ThreadAttachGuard {
    images: Vec<(LoadedImage, bool)>,
}

impl ThreadAttachGuard {
    pub fn new() -> Self {
        let _serial = THREAD_NOTIFICATION_LOCK.lock();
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
        let _serial = THREAD_NOTIFICATION_LOCK.lock();
        for (image, quiet) in self.images.iter().rev() {
            unsafe { image.notify(DLL_THREAD_DETACH, !quiet, std::ptr::null_mut()) };
        }
    }
}

fn ensure_thread_image(image: &LoadedImage) {
    let mut images = THREAD_IMAGES.lock().unwrap_or_else(|e| e.into_inner());
    if !images.iter().any(|entry| entry.image.base == image.base) {
        images.push(ThreadImage {
            image: image.clone(),
            attached: false,
            quiet: false,
        });
    }
}

fn register_tls_module(image: &LoadedImage) -> Result<()> {
    let primary = !image.info.is_dll();
    let has_tls = image.info.tls.is_some();
    if !primary && !has_tls {
        return Ok(());
    }

    let mut modules = TLS_MODULES.lock().unwrap_or_else(|e| e.into_inner());
    if modules.iter().any(|module| module.image.base == image.base) {
        return Ok(());
    }
    if primary && modules.iter().any(|module| module.primary) {
        bail!("more than one primary image registered for static TLS");
    }

    let index = if primary {
        0
    } else {
        modules.iter().map(|module| module.index).max().unwrap_or(0) + 1
    };
    if index >= TLS_ARRAY_CAPACITY {
        bail!("PE static TLS index capacity ({TLS_ARRAY_CAPACITY}) exceeded");
    }

    if has_tls {
        let directory_rva = image.info.tls.as_ref().unwrap().directory_rva as usize;
        if directory_rva
            .checked_add(40)
            .is_none_or(|end| end > image.size)
        {
            bail!("TLS directory lies outside mapped image at {directory_rva:#x}");
        }
        let directory = (image.base + directory_rva) as *const u64;
        // AddressOfIndex is the relocated VA of the module's `_tls_index`.
        let index_address = unsafe { directory.add(2).read_unaligned() as usize };
        let image_end = image
            .base
            .checked_add(image.size)
            .context("image range overflow")?;
        if index_address < image.base
            || index_address
                .checked_add(std::mem::size_of::<u32>())
                .is_none_or(|end| end > image_end)
        {
            bail!("TLS AddressOfIndex lies outside mapped image at {index_address:#x}");
        }
        // SAFETY: AddressOfIndex was validated to point to a writable index
        // inside this freshly mapped image.
        unsafe { (index_address as *mut u32).write_unaligned(index as u32) };
    }

    modules.push(TlsModule {
        image: image.clone(),
        index,
        primary,
    });
    Ok(())
}

fn unregister_tls_module(base: usize) {
    let removed = {
        let mut modules = TLS_MODULES.lock().unwrap_or_else(|e| e.into_inner());
        modules
            .iter()
            .position(|module| module.image.base == base)
            .map(|index| modules.remove(index))
    };
    if let Some(module) = removed {
        CURRENT_TEB.with(|current| {
            let teb = current.get();
            if teb != 0 {
                // SAFETY: CURRENT_TEB is set only to this thread's mapped TEB.
                unsafe {
                    let tls_array = *((teb + 0x58) as *const *mut usize);
                    if module.index < TLS_ARRAY_CAPACITY {
                        *tls_array.add(module.index) = 0;
                    }
                }
            }
        });
    }
}

unsafe fn initialize_tls_modules(teb: *mut u8) -> Result<()> {
    let tls_array = unsafe { *(teb.add(0x58) as *mut *mut usize) };
    if tls_array.is_null() {
        bail!("TEB has no thread-local storage array");
    }
    let modules = TLS_MODULES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    for module in modules {
        let Some(tls) = &module.image.info.tls else {
            continue;
        };
        if module.index >= TLS_ARRAY_CAPACITY {
            bail!(
                "registered PE TLS index {} exceeds array capacity",
                module.index
            );
        }
        let slot = unsafe { tls_array.add(module.index) };
        if unsafe { slot.read() } != 0 {
            continue;
        }

        let directory_rva = tls.directory_rva as usize;
        if directory_rva
            .checked_add(40)
            .is_none_or(|end| end > module.image.size)
        {
            bail!("TLS directory lies outside mapped image at {directory_rva:#x}");
        }
        let directory = (module.image.base + directory_rva) as *const u64;
        let start = unsafe { directory.read_unaligned() as usize };
        let end = unsafe { directory.add(1).read_unaligned() as usize };
        let zero_fill =
            unsafe { *((module.image.base + directory_rva + 32) as *const u32) as usize };
        if end < start {
            bail!(
                "TLS template end precedes its start for {:#x}",
                module.image.base
            );
        }
        let raw_len = end - start;
        let total_len = raw_len
            .checked_add(zero_fill)
            .context("TLS template size overflow")?
            .max(0x2000);
        let image_end = module
            .image
            .base
            .checked_add(module.image.size)
            .context("image range overflow")?;
        if raw_len > 0
            && (start < module.image.base
                || start.checked_add(raw_len).is_none_or(|end| end > image_end))
        {
            bail!("TLS template lies outside mapped image at {start:#x}");
        }
        let block = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                total_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if block == libc::MAP_FAILED || block.is_null() {
            return Err(std::io::Error::last_os_error()).context("allocating PE TLS block");
        }
        if raw_len > 0 {
            unsafe {
                std::ptr::copy_nonoverlapping(start as *const u8, block.cast(), raw_len);
            }
        }
        if module.image.base == SCARLETT_IMAGE_BASE && total_len >= 0x13b0 {
            let bytes = unsafe { std::slice::from_raw_parts_mut(block.cast::<u8>(), total_len) };
            LoadedImage::initialize_title_tls_block(bytes, module.image.base);
        }
        unsafe { slot.write(block as usize) };
    }
    Ok(())
}

fn initialize_current_thread_tls() -> Result<()> {
    let teb = CURRENT_TEB.with(Cell::get);
    if teb == 0 {
        return Ok(());
    }
    // SAFETY: CURRENT_TEB is set only by `try_init_thread_teb` on this thread.
    unsafe { initialize_tls_modules(teb as *mut u8) }
}

fn set_thread_image_attached(base: usize, attached: bool) {
    if let Some(entry) = THREAD_IMAGES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter_mut()
        .find(|entry| entry.image.base == base)
    {
        entry.attached = attached;
    }
    if attached {
        static REGISTER_PROCESS_DETACH: Once = Once::new();
        REGISTER_PROCESS_DETACH.call_once(|| {
            // SAFETY: the callback has C ABI and remains available for process lifetime.
            if unsafe { atexit(detach_attached_images) } != 0 {
                tracing::error!("failed to register PE DLL process-detach callbacks");
            }
        });
    }
}

unsafe extern "C" {
    fn atexit(callback: extern "C" fn()) -> i32;
}

extern "C" fn detach_attached_images() {
    let _serial = THREAD_NOTIFICATION_LOCK.lock();
    let attached: Vec<_> = {
        let mut images = THREAD_IMAGES.lock().unwrap_or_else(|e| e.into_inner());
        images
            .iter_mut()
            .rev()
            .filter_map(|entry| {
                if entry.attached {
                    entry.attached = false;
                    Some(entry.image.clone())
                } else {
                    None
                }
            })
            .collect()
    };
    let (dlls, exes): (Vec<_>, Vec<_>) =
        attached.into_iter().partition(|image| image.info.is_dll());
    for image in dlls.iter().chain(&exes) {
        // SAFETY: all imports were bound before attach; process exit is notifying initialized images.
        unsafe {
            image.notify(
                DLL_PROCESS_DETACH,
                true,
                std::ptr::without_provenance_mut(1),
            )
        };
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

    let loaded = LoadedImage {
        base,
        size,
        path,
        info: prepared.info.clone(),
    };
    if let Err(error) = register_tls_module(&loaded) {
        // SAFETY: the image has not escaped to a caller.
        unsafe { libc::munmap(base as *mut c_void, size) };
        return Err(error)
            .with_context(|| format!("registering TLS for {}", loaded.path.display()));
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
    Ok(loaded)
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
        block[0x13a8..0x13b0].copy_from_slice(&(image_base + SCARLETT_TLS_ALLOCATOR).to_ne_bytes());
    }

    pub fn init_thread_teb(image_base: usize) {
        if let Err(error) = Self::try_init_thread_teb(image_base) {
            tracing::error!(image_base = format_args!("{image_base:#x}"), %error, "initializing title thread TLS failed");
        }
    }

    fn try_init_thread_teb(image_base: usize) -> Result<()> {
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
        let mem = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                TEB_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if mem == libc::MAP_FAILED || mem.is_null() {
            return Err(std::io::Error::last_os_error()).context("allocating title TEB");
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
            let tls_array = teb.add(TLS_ARRAY_OFFSET);
            *(teb.add(0x58) as *mut usize) = tls_array as usize;
            Self::initialize_tls_modules(teb)?;
            if libc::syscall(libc::SYS_arch_prctl, 0x1001usize, teb as usize) != 0 {
                return Err(std::io::Error::last_os_error()).context("setting title GS base");
            }
            CURRENT_TEB.with(|current| current.set(teb as usize));
        }
        Ok(())
    }

    fn initialize_tls_modules(teb: *mut u8) -> Result<()> {
        // SAFETY: this is the mapped TEB built by `try_init_thread_teb`.
        unsafe { initialize_tls_modules(teb) }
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
        let _serial = THREAD_NOTIFICATION_LOCK.lock();
        unsafe { self.attach_locked() }
    }

    unsafe fn attach_locked(&self) -> Result<()> {
        register_tls_module(self)?;
        initialize_current_thread_tls()?;
        ensure_thread_image(self);
        if THREAD_IMAGES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|entry| entry.image.base == self.base && entry.attached)
        {
            return Ok(());
        }
        if unsafe { self.notify(DLL_PROCESS_ATTACH, true, std::ptr::null_mut()) } == Some(0) {
            bail!("DllMain returned FALSE");
        }
        set_thread_image_attached(self.base, true);
        Ok(())
    }

    pub unsafe fn detach(&self) {
        let _serial = THREAD_NOTIFICATION_LOCK.lock();
        set_thread_image_attached(self.base, false);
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
        let dlls = crate::order_title_dlls(dlls);
        register_tls_module(self.as_ref())?;
        let stack = (self.info.stack_reserve as usize).max(32 << 20);
        std::thread::Builder::new()
            .name("title-main".into())
            .stack_size(stack)
            .spawn(move || {
                Self::try_init_thread_teb(self.base).context("initializing title thread TEB")?;
                let _serial = THREAD_NOTIFICATION_LOCK.lock();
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
                    // SAFETY: this batch holds the notification lock and all
                    // imports were bound before `spawn_main` was called.
                    unsafe { dll.attach_locked() }.with_context(|| format!("attaching {name}"))?;
                }
                ensure_thread_image(&self);
                unsafe { self.run_tls_callbacks(DLL_PROCESS_ATTACH) };
                set_thread_image_attached(self.base, true);
                drop(_serial);
                // The CRT entrypoint consumes `.CRT$XCA`..`.CRT$XCZ` via
                // `_initterm`; the loader runs TLS callbacks above, not those
                // constructor tables, so global constructors run exactly once.
                Ok(unsafe { self.call_entry() })
            })
            .context("spawning title main thread")
    }

    pub unsafe fn unload(self) {
        let _serial = THREAD_NOTIFICATION_LOCK.lock();
        THREAD_IMAGES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|entry| entry.image.base != self.base);
        unregister_tls_module(self.base);
        unsafe { libc::munmap(self.base as *mut c_void, self.size) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use victory_pe::{ExportInfo, ImportEntry, ImportModule, ImportSymbol, TlsInfo};

    static STARTUP_ORDER: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    static THREAD_NOTIFICATION_ORDER: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    static ATTACH_ORDER: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    static ATTACH_IAT_SEEN: AtomicUsize = AtomicUsize::new(0);
    static ATTACH_INITIALIZED: AtomicBool = AtomicBool::new(false);
    static DEPENDENCY_CRT_BASE: AtomicUsize = AtomicUsize::new(0);
    static DEPENDENCY_APP_BASE: AtomicUsize = AtomicUsize::new(0);
    static DEPENDENCY_CRT_INITIALIZED: AtomicBool = AtomicBool::new(false);
    static DEPENDENCY_APP_SAW_CRT: AtomicBool = AtomicBool::new(false);
    static DEPENDENCY_EVENTS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

    extern "win64" fn attach_tls_callback(base: *mut c_void, reason: u32, _: *mut c_void) {
        let import = unsafe { *((base as *const u64).add(0x300 / 8)) } as usize;
        ATTACH_IAT_SEEN.store(import, Ordering::SeqCst);
        ATTACH_ORDER.lock().unwrap().push(match reason {
            DLL_PROCESS_ATTACH => "TLS callback",
            DLL_THREAD_ATTACH => "TLS thread attach",
            DLL_THREAD_DETACH => "TLS thread detach",
            _ => "TLS detach",
        });
    }

    extern "win64" fn attach_dll_entry(
        base: *mut c_void,
        reason: u32,
        reserved: *mut c_void,
    ) -> i32 {
        let import = unsafe { *((base as *const u64).add(0x300 / 8)) } as usize;
        ATTACH_IAT_SEEN.store(import, Ordering::SeqCst);
        ATTACH_INITIALIZED.store(import != 0, Ordering::SeqCst);
        ATTACH_ORDER.lock().unwrap().push(match reason {
            DLL_PROCESS_ATTACH => "DllMain",
            DLL_THREAD_ATTACH => "DllMain thread attach",
            DLL_THREAD_DETACH => "DllMain thread detach",
            _ => "DllMain detach",
        });
        if reserved.is_null() { 1 } else { 0 }
    }

    extern "win64" fn attached_export() -> u32 {
        if ATTACH_INITIALIZED.load(Ordering::SeqCst) {
            42
        } else {
            0
        }
    }

    struct AttachResolver(usize);

    impl ImportResolver for AttachResolver {
        fn resolve(&self, _: &str, _: &ImportSymbol) -> Resolution {
            Resolution::Found {
                address: self.0,
                provenance: Provenance::Hle,
            }
        }
    }

    fn write_jump_stub(base: *mut u8, rva: usize, target: usize) {
        let mut stub = [0u8; 12];
        stub[0..2].copy_from_slice(&[0x48, 0xb8]); // mov rax, imm64
        stub[2..10].copy_from_slice(&(target as u64).to_le_bytes());
        stub[10..12].copy_from_slice(&[0xff, 0xe0]); // jmp rax
        unsafe {
            std::ptr::copy_nonoverlapping(stub.as_ptr(), base.add(rva), stub.len());
        }
    }

    fn write_tls_directory(
        base: *mut u8,
        directory_rva: usize,
        index_rva: usize,
        raw_rva: usize,
        raw_template: &[u8],
        zero_fill: u32,
    ) {
        unsafe {
            std::ptr::copy_nonoverlapping(
                raw_template.as_ptr(),
                base.add(raw_rva),
                raw_template.len(),
            );
            (base.add(index_rva) as *mut u32).write_unaligned(u32::MAX);
            let directory = base.add(directory_rva) as *mut u64;
            directory.write_unaligned(base.add(raw_rva) as u64);
            directory
                .add(1)
                .write_unaligned(base.add(raw_rva + raw_template.len()) as u64);
            directory.add(2).write_unaligned(base.add(index_rva) as u64);
            directory.add(3).write_unaligned(0);
            (base.add(directory_rva + 32) as *mut u32).write_unaligned(zero_fill);
        }
    }

    extern "win64" fn dependency_tls_callback(base: *mut c_void, reason: u32, _: *mut c_void) {
        if reason != DLL_PROCESS_ATTACH {
            return;
        }
        let event = if base as usize == DEPENDENCY_CRT_BASE.load(Ordering::SeqCst) {
            "crt TLS"
        } else {
            "app TLS"
        };
        DEPENDENCY_EVENTS.lock().unwrap().push(event);
    }

    extern "win64" fn dependency_dll_entry(
        base: *mut c_void,
        reason: u32,
        reserved: *mut c_void,
    ) -> i32 {
        if reason != DLL_PROCESS_ATTACH || !reserved.is_null() {
            return 1;
        }
        if base as usize == DEPENDENCY_CRT_BASE.load(Ordering::SeqCst) {
            DEPENDENCY_CRT_INITIALIZED.store(true, Ordering::SeqCst);
            DEPENDENCY_EVENTS.lock().unwrap().push("crt DllMain");
        } else if base as usize == DEPENDENCY_APP_BASE.load(Ordering::SeqCst) {
            DEPENDENCY_APP_SAW_CRT.store(
                DEPENDENCY_CRT_INITIALIZED.load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
            DEPENDENCY_EVENTS.lock().unwrap().push("app DllMain");
        }
        1
    }

    fn synthetic_dependency_dll(imports: Vec<ImportModule>) -> LoadedImage {
        let size = 0x4000;
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED);
        let base = base.cast::<u8>();
        write_tls_directory(base, 0x400, 0x500, 0x600, &[0xA1, 0xA2, 0xA3, 0xA4], 4);
        write_jump_stub(base, 0x2100, dependency_tls_callback as *const () as usize);
        write_jump_stub(base, 0x2120, dependency_dll_entry as *const () as usize);
        LoadedImage {
            base: base as usize,
            size,
            path: PathBuf::new(),
            info: ImageInfo {
                machine: victory_pe::MACHINE_AMD64,
                characteristics: victory_pe::layout::file_flags::DLL as u16,
                timestamp: 0,
                subsystem: 0,
                dll_characteristics: 0,
                image_base: base as u64,
                size_of_image: size as u32,
                entry_rva: 0x2120,
                stack_reserve: 0,
                stack_commit: 0,
                sections: Vec::new(),
                imports,
                delay_imports: Vec::new(),
                exports: Vec::new(),
                tls: Some(TlsInfo {
                    directory_rva: 0x400,
                    callbacks_va: 0,
                    callback_rvas: vec![0x2100],
                }),
                has_relocations: false,
                has_exception_table: false,
                has_load_config: false,
                codeview: None,
            },
        }
    }

    fn synthetic_tls_image(
        is_dll: bool,
        template: &[u8],
        imports: Vec<ImportModule>,
    ) -> LoadedImage {
        let size = 0x4000;
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED);
        let base = base.cast::<u8>();
        write_tls_directory(base, 0x400, 0x500, 0x600, template, 8);
        LoadedImage {
            base: base as usize,
            size,
            path: PathBuf::new(),
            info: ImageInfo {
                machine: victory_pe::MACHINE_AMD64,
                characteristics: if is_dll {
                    victory_pe::layout::file_flags::DLL as u16
                } else {
                    0
                },
                timestamp: 0,
                subsystem: 0,
                dll_characteristics: 0,
                image_base: base as u64,
                size_of_image: size as u32,
                entry_rva: 0,
                stack_reserve: 0,
                stack_commit: 0,
                sections: Vec::new(),
                imports,
                delay_imports: Vec::new(),
                exports: Vec::new(),
                tls: Some(TlsInfo {
                    directory_rva: 0x400,
                    callbacks_va: 0,
                    callback_rvas: Vec::new(),
                }),
                has_relocations: false,
                has_exception_table: false,
                has_load_config: false,
                codeview: None,
            },
        }
    }

    #[test]
    fn static_tls_indices_and_blocks_are_per_image_and_per_thread() {
        let _serial = THREAD_NOTIFICATION_LOCK.lock();
        let main = synthetic_tls_image(false, &[0x11, 0x22, 0x33, 0x44], Vec::new());
        let sidecar = synthetic_tls_image(true, &[0xAA, 0xBB, 0xCC, 0xDD], Vec::new());
        register_tls_module(&main).unwrap();

        assert_eq!(
            unsafe { ((main.base + 0x500) as *const u32).read_unaligned() },
            0
        );

        let mut previous_gs = 0usize;
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_arch_prctl,
                    0x1004usize,
                    &mut previous_gs as *mut usize,
                )
            },
            0
        );
        LoadedImage::try_init_thread_teb(main.base).unwrap();
        let main_teb = CURRENT_TEB.with(Cell::get);
        assert_eq!(
            unsafe {
                let tls_array = *((main_teb + 0x58) as *const *const usize);
                *tls_array.add(1)
            },
            0
        );
        unsafe { sidecar.attach() }.unwrap();
        assert_eq!(
            unsafe { ((sidecar.base + 0x500) as *const u32).read_unaligned() },
            1
        );
        let main_tls = unsafe { read_tls_slots(main_teb) };

        let main_base = main.base;
        let secondary_tls = std::thread::spawn(move || {
            let mut previous_gs = 0usize;
            assert_eq!(
                unsafe {
                    libc::syscall(
                        libc::SYS_arch_prctl,
                        0x1004usize,
                        &mut previous_gs as *mut usize,
                    )
                },
                0
            );
            LoadedImage::try_init_thread_teb(main_base).unwrap();
            let teb = CURRENT_TEB.with(Cell::get);
            let slots = unsafe { read_tls_slots(teb) };
            assert_eq!(
                unsafe { libc::syscall(libc::SYS_arch_prctl, 0x1001usize, previous_gs) },
                0
            );
            CURRENT_TEB.with(|current| current.set(0));
            slots
        })
        .join()
        .unwrap();

        assert_eq!(main_tls.0, [0x11, 0x22, 0x33, 0x44]);
        assert_eq!(main_tls.1, [0xAA, 0xBB, 0xCC, 0xDD]);
        assert_eq!(secondary_tls.0, [0x11, 0x22, 0x33, 0x44]);
        assert_eq!(secondary_tls.1, [0xAA, 0xBB, 0xCC, 0xDD]);
        assert_ne!(main_tls.2, main_tls.3);
        assert_ne!(secondary_tls.2, secondary_tls.3);
        assert_ne!(main_tls.2, secondary_tls.2);
        assert_ne!(main_tls.3, secondary_tls.3);
        assert_eq!(
            unsafe { libc::syscall(libc::SYS_arch_prctl, 0x1001usize, previous_gs) },
            0
        );
        CURRENT_TEB.with(|current| current.set(0));

        for tls_block in [main_tls.2, main_tls.3, secondary_tls.2, secondary_tls.3] {
            unsafe { libc::munmap(tls_block as *mut c_void, 0x2000) };
        }
        unsafe { sidecar.detach() };
        unsafe {
            main.unload();
            sidecar.unload();
        }
        unsafe { libc::munmap(main_teb as *mut c_void, TEB_SIZE) };
        unsafe { libc::munmap(secondary_tls.4 as *mut c_void, TEB_SIZE) };
    }

    unsafe fn read_tls_slots(teb: usize) -> ([u8; 4], [u8; 4], usize, usize, usize) {
        let tls_array = unsafe { *((teb + 0x58) as *const *const usize) };
        let main_block = unsafe { *tls_array };
        let sidecar_block = unsafe { *tls_array.add(1) };
        let read = |block: usize| {
            let bytes = unsafe { std::slice::from_raw_parts(block as *const u8, 4) };
            [bytes[0], bytes[1], bytes[2], bytes[3]]
        };
        (
            read(main_block),
            read(sidecar_block),
            main_block,
            sidecar_block,
            teb,
        )
    }

    #[test]
    fn dependency_dlls_attach_before_dependents_even_if_input_is_reversed() {
        let _serial = THREAD_NOTIFICATION_LOCK.lock();
        DEPENDENCY_EVENTS.lock().unwrap().clear();
        DEPENDENCY_CRT_INITIALIZED.store(false, Ordering::SeqCst);
        DEPENDENCY_APP_SAW_CRT.store(false, Ordering::SeqCst);

        let crt = synthetic_dependency_dll(Vec::new());
        DEPENDENCY_CRT_BASE.store(crt.base, Ordering::SeqCst);
        let app = synthetic_dependency_dll(vec![ImportModule {
            dll: "CRT_DLL.DLL".into(),
            entries: Vec::new(),
        }]);
        DEPENDENCY_APP_BASE.store(app.base, Ordering::SeqCst);

        let ordered = crate::order_title_dlls(vec![
            ("app_dll.dll".into(), app),
            ("crt_dll.dll".into(), crt),
        ]);
        assert_eq!(
            ordered
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["crt_dll.dll", "app_dll.dll"]
        );
        for (_, dll) in &ordered {
            unsafe { dll.attach() }.unwrap();
        }

        assert_eq!(
            *DEPENDENCY_EVENTS.lock().unwrap(),
            ["crt TLS", "crt DllMain", "app TLS", "app DllMain"]
        );
        assert!(DEPENDENCY_APP_SAW_CRT.load(Ordering::SeqCst));

        for (_, dll) in ordered.into_iter().rev() {
            unsafe {
                dll.detach();
                dll.unload();
            }
        }
    }

    #[test]
    fn imports_are_bound_before_dll_attach_and_exports_run_after_it() {
        let _serial = THREAD_NOTIFICATION_LOCK.lock();
        let size = 0x4000;
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED);
        let base = base.cast::<u8>();
        write_tls_directory(base, 0x400, 0x500, 0x600, &[0x31, 0x32, 0x33, 0x34], 0);
        ATTACH_ORDER.lock().unwrap().clear();
        ATTACH_IAT_SEEN.store(0, Ordering::SeqCst);
        ATTACH_INITIALIZED.store(false, Ordering::SeqCst);

        write_jump_stub(base, 0x2100, attach_tls_callback as *const () as usize);
        write_jump_stub(base, 0x2120, attach_dll_entry as *const () as usize);
        write_jump_stub(base, 0x2140, attached_export as *const () as usize);
        let image = LoadedImage {
            base: base as usize,
            size,
            path: PathBuf::new(),
            info: ImageInfo {
                machine: victory_pe::MACHINE_AMD64,
                characteristics: victory_pe::layout::file_flags::DLL as u16,
                timestamp: 0,
                subsystem: 0,
                dll_characteristics: 0,
                image_base: base as u64,
                size_of_image: size as u32,
                entry_rva: 0x2120,
                stack_reserve: 0,
                stack_commit: 0,
                sections: Vec::new(),
                imports: vec![ImportModule {
                    dll: "test-runtime.dll".into(),
                    entries: vec![ImportEntry {
                        symbol: ImportSymbol::Name {
                            hint: 0,
                            name: "test_import".into(),
                        },
                        iat_slot_rva: 0x300,
                    }],
                }],
                delay_imports: Vec::new(),
                exports: vec![ExportInfo {
                    name: Some("test_export".into()),
                    ordinal: 1,
                    rva: Some(0x2140),
                    forward: None,
                }],
                tls: Some(TlsInfo {
                    directory_rva: 0x400,
                    callbacks_va: 0,
                    callback_rvas: vec![0x2100],
                }),
                has_relocations: false,
                has_exception_table: false,
                has_load_config: false,
                codeview: None,
            },
        };
        let resolved = attached_export as *const () as usize;
        let resolver = AttachResolver(resolved);
        image
            .bind_imports(&resolver, UnimplementedPolicy::ReturnZero)
            .unwrap();
        assert_eq!(
            unsafe { *((base as *const u64).add(0x300 / 8)) } as usize,
            resolved
        );
        assert!(ATTACH_ORDER.lock().unwrap().is_empty());

        unsafe { image.attach() }.unwrap();

        assert_eq!(ATTACH_IAT_SEEN.load(Ordering::SeqCst), resolved);
        assert_eq!(*ATTACH_ORDER.lock().unwrap(), ["TLS callback", "DllMain"]);
        let export: extern "win64" fn() -> u32 =
            unsafe { std::mem::transmute(image.export("test_export").unwrap()) };
        assert_eq!(export(), 42);
        {
            let _thread_notifications = ThreadAttachGuard::new();
        }
        assert_eq!(
            *ATTACH_ORDER.lock().unwrap(),
            [
                "TLS callback",
                "DllMain",
                "TLS thread attach",
                "DllMain thread attach",
                "TLS thread detach",
                "DllMain thread detach"
            ]
        );
        assert!(
            THREAD_IMAGES
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry.image.base == image.base && entry.attached)
        );

        unsafe { image.detach() };
        assert_eq!(
            *ATTACH_ORDER.lock().unwrap(),
            [
                "TLS callback",
                "DllMain",
                "TLS thread attach",
                "DllMain thread attach",
                "TLS thread detach",
                "DllMain thread detach",
                "TLS detach",
                "DllMain detach"
            ]
        );
        assert!(
            !THREAD_IMAGES
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry.image.base == image.base && entry.attached)
        );
        THREAD_IMAGES
            .lock()
            .unwrap()
            .retain(|entry| entry.image.base != image.base);
        unsafe { image.unload() };
    }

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
        let _serial = THREAD_NOTIFICATION_LOCK.lock();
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
