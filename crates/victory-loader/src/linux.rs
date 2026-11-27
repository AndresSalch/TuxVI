use std::collections::HashSet;
use std::ffi::{CString, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use anyhow::{Context, Result, bail};
use libc::{mmap, munmap, mprotect, PROT_READ, PROT_WRITE, PROT_EXEC, MAP_PRIVATE, MAP_ANONYMOUS, MAP_FAILED};
use victory_pe::{ImageInfo, ImportSymbol, ExportInfo};

use crate::thunks::{ImportSite, ThunkBlock, UnimplementedPolicy};
use crate::{
    DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH, ImportResolver, PreparedImage, Provenance, Resolution,
    prepare,
};

/// A title image mapped into this process. A clone names the same mapping
/// (no reference of its own): unload one copy only.
#[derive(Debug, Clone)]
pub struct LoadedImage {
    base: usize,
    size: usize,
    path: PathBuf,
    info: ImageInfo,
}

// SAFETY: base is a process-wide address; using it from any thread is fine.
unsafe impl Send for LoadedImage {}
// SAFETY: as above; `LoadedImage` has no interior mutability.
unsafe impl Sync for LoadedImage {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingImport {
    pub dll: String,
    pub symbol: String,
}

/// Outcome of [`LoadedImage::bind_imports`].
#[derive(Debug, Default, Clone)]
pub struct BindReport {
    pub hle: usize,
    pub host: usize,
    pub title: usize,
    pub missing: Vec<MissingImport>,
}

/// Writes the prepared copy into `dir` and maps it with the Linux loader.
///
/// `dir` receives derived game data, so it must be outside the repository.
pub fn load(prepared: &PreparedImage, dir: &Path) -> Result<LoadedImage> {
    victory_core::ensure_outside_repo(dir)?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(prepared.file_name());
    write_if_changed(&path, &prepared.bytes)?;

    let size = (prepared.info.size_of_image as usize).next_multiple_of(4096);
    let ptr = unsafe {
        mmap(
            prepared.info.image_base as *mut c_void,
            size,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if ptr == MAP_FAILED {
        bail!("mmap failed: {}", std::io::Error::last_os_error());
    }
    let base = ptr as usize;
    if base != prepared.info.image_base as usize && !prepared.info.has_relocations {
        unsafe { munmap(ptr, size) };
        bail!("mmap base mismatch");
    }

    let mut bytes = &prepared.bytes[..];
    if bytes.len() > 0x400 {
        bytes = &bytes[..0x400];
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), base as *mut u8, bytes.len());
    }

    for sec in &prepared.info.sections {
        let len = (sec.file_size as usize).min(bytes.len()).min(size - sec.rva as usize);
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr().add(sec.file_offset as usize),
                (base + sec.rva as usize) as *mut u8,
                len,
            );
        }
    }

    let delta = (base as isize).wrapping_sub(prepared.info.image_base as isize);
    if delta != 0 {
        for sec in &prepared.info.sections {
            let start = sec.rva as usize;
            let end = (start + sec.file_size as usize).min(prepared.bytes.len());
            for page in (start..end).step_by(4096) {
                let page_start = page & !4095;
                let page_end = (page + 4096).min(end);
                let page_len = page_end - page_start;
                let page_ptr = (base + page_start) as *mut u8;
                unsafe {
                    mprotect(page_ptr as *mut c_void, page_len, PROT_READ | PROT_WRITE);
                    std::ptr::copy_nonoverlapping(
                        page_ptr,
                        page_ptr.add(delta as usize),
                        page_len,
                    );
                    mprotect(page_ptr as *mut c_void, page_len, PROT_READ);
                }
            }
        }
    }

    for sec in &prepared.info.sections {
        let prot = if (sec.characteristics & 0x8000_0000) != 0 {
            PROT_READ | PROT_WRITE
        } else {
            PROT_READ
        };
        if (sec.characteristics & 0x2000_0000) != 0 {
            prot |= PROT_EXEC;
        }
        let page_size = 4096;
        let page_start = (base + sec.rva as usize) & !(page_size - 1);
        let page_end = ((base + sec.rva as usize + sec.virtual_size.max(sec.file_size) as usize) + page_size - 1) & !(page_size - 1);
        for page in (page_start..page_end).step_by(page_size) {
            unsafe {
                mprotect(page as *mut c_void, page_size, prot);
            }
        }
    }

    Ok(LoadedImage {
        base,
        size,
        path,
        info: prepared.info.clone(),
    })
}

/// Maps the DLLs the title ships in `title_dir` that `main` imports,
/// directly or through each other, in initialisation order (dependencies
/// first). Only DLL names `wanted` accepts are considered, so DLLs the host
/// or our runtime provide stay with them. Imports are not bound.
pub fn load_title_dlls(
    main: &ImageInfo,
    title_dir: &Path,
    cache_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<Vec<(String, LoadedImage)>> {
    let mut loaded = Vec::new();
    let mut seen = HashSet::new();
    map_dlls(main, title_dir, cache_dir, wanted, &mut seen, &mut loaded)?;
    Ok(loaded)
}

/// Maps the DLL `name` from `title_dir` like [`load_title_dlls`] does, with
/// the title DLLs it imports (dependencies first, `name` last); empty if
/// `wanted` refuses it or the folder has no such file. For DLLs a title
/// loads itself; `wanted` must refuse those already mapped.
pub fn load_title_dll(
    name: &str,
    title_dir: &Path,
    cache_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<Vec<(String, LoadedImage)>> {
    let mut loaded = Vec::new();
    let mut seen = HashSet::new();
    map_dll(name, title_dir, cache_dir, wanted, &mut seen, &mut loaded)?;
    Ok(loaded)
}

fn map_imports(
    info: &ImageInfo,
    dirs: (&Path, &Path),
    wanted: &dyn Fn(&str) -> bool,
    seen: &mut HashSet<String>,
    loaded: &mut Vec<(String, LoadedImage)>,
) -> Result<()> {
    for module in info.imports.iter().chain(&info.delay_imports) {
        for entry in &module.entries {
            if !wanted(&module.dll) {
                continue;
            }
            if seen.contains(&module.dll) {
                continue;
            }
            seen.insert(module.dll.clone());
            let original = crate::prepare(&module.dll)?;
            let prepared = load(&original, dirs.1)?;
            map_imports(&prepared.info, dirs, wanted, seen, loaded)?;
            map_dll(&module.dll, dirs, wanted, seen, loaded)?;
        }
    }
    Ok(())
}

fn map_dll(
    name: &str,
    title_dir: &Path,
    cache_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
    seen: &mut HashSet<String>,
    loaded: &mut Vec<(String, LoadedImage)>,
) -> Result<()> {
    if !wanted(name) {
        return Ok(());
    }
    if seen.contains(name) {
        return Ok(());
    }
    seen.insert(name.clone());
    let path = title_dir.join(name);
    if !path.exists() {
        return Ok(());
    }
    let bytes = std::fs::read(&path)?;
    let original = crate::prepare(&name)?;
    let prepared = load(&original, cache_dir)?;
    loaded.push((name.to_string(), prepared));
    map_imports(&prepared.info, (title_dir, cache_dir), wanted, seen, loaded)?;
    Ok(())
}

/// Resolves through `inner`, then through the exports of the title's DLLs.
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
            .find(|(name, _)| name.eq_ignore_ascii_case(dll))
            .and_then(|(_, image)| image.export_symbol(symbol))
            .map_or(Resolution::Missing, |address| Resolution::Found {
            address,
            provenance: Provenance::Title,
        })
    }
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<()> {
    crate::publish::write_if_changed(path, bytes)
        .with_context(|| format!("publishing {}", path.display()))
}

impl LoadedImage {
    pub fn base(&self) -> usize {
        self.base
    }

    /// Parsed from the original image (imports, entry point, TLS callbacks).
    pub fn info(&self) -> &ImageInfo {
        &self.info
    }

    /// Address of an export of the image, if it has one by that name.
    pub fn export(&self, name: &str) -> Option<usize> {
        self.info.exports.iter().find(|exp| exp.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name))).map(|exp| self.base + exp.rva.unwrap() as usize)
    }

    /// Address of an export, by name or ordinal.
    pub fn export_symbol(&self, symbol: &ImportSymbol) -> Option<usize> {
        match symbol {
            ImportSymbol::Name { name, .. } => self.export(name),
            ImportSymbol::Ordinal(o) => self.info.exports.iter().find(|exp| exp.ordinal == *o).map(|exp| self.base + exp.rva.unwrap() as usize),
        }
    }

    /// Fills every IAT slot of the image.
    ///
    /// Each import goes to `resolver`; whatever it cannot resolve gets an
    /// unimplemented-import stub that behaves according to `policy`.
    pub fn bind_imports(
        &self,
        resolver: &dyn ImportResolver,
        policy: UnimplementedPolicy,
    ) -> Result<BindReport> {
        let mut report = BindReport::default();
        let mut slots: Vec<(u32, usize)> = Vec::with_capacity(self.info.import_count());
        let mut unresolved: Vec<(u32, &str, &ImportSymbol)> = Vec::new();

        for module in self.info.imports.iter().chain(&self.info.delay_imports) {
            for entry in &module.entries {
                match resolver.resolve(&module.dll, &entry.symbol) {
                    Resolution::Found {
                        address,
                        provenance,
                    } => {
                        match provenance {
                            Provenance::Hle => report.hle += 1,
                            Provenance::Host => report.host += 1,
                            Provenance::Title => report.title += 1,
                        }
                        slots.push((entry.iat_slot_rva, address));
                    }
                    Resolution::Missing => {
                        unresolved.push((entry.iat_slot_rva, &module.dll, &entry.symbol));
                    }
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

    /// Protects and restores each slot on its own: import tables can sit in
    /// sections with different protections (delay-load tables in `.didat`).
    fn write_slots(&self, slots: &[(u32, usize)]) -> Result<()> {
        for &(rva, address) in slots {
            let slot = (self.base + rva as usize) as *mut u64;
            unsafe {
                mprotect(slot as *mut c_void, 4096, PROT_READ | PROT_WRITE);
                slot.write_volatile(address as u64);
                mprotect(slot as *mut c_void, 4096, PROT_READ);
            }
        }
        Ok(())
    }

    /// Calls the image's TLS callbacks with `reason` (e.g. `DLL_PROCESS_ATTACH`).
    ///
    /// # Safety
    /// Runs title code. Imports must be bound first.
    pub unsafe fn run_tls_callbacks(&self, reason: u32) {
        for &rva in &self.info.tls.callback_rvas {
            let callback: unsafe extern "win64" fn(*mut c_void, u32, *mut c_void) = unsafe { std::mem::transmute(self.base + rva as usize) };
            callback(std::ptr::null_mut(), reason, std::ptr::null_mut());
        }
    }

    /// # Safety
    /// See [`Self::run_tls_callbacks`].
    unsafe fn tls_callbacks(&self, reason: u32, reserved: *mut c_void) {
        for &rva in &self.info.tls.callback_rvas {
            let callback: unsafe extern "win64" fn(*mut c_void, u32, *mut c_void) = unsafe { std::mem::transmute(self.base + rva as usize) };
            callback(std::ptr::null_mut(), reason, reserved);
        }
    }

    /// Initialises a DLL as the Windows loader would: its TLS callbacks,
    /// then `DllMain(DLL_PROCESS_ATTACH)`. From then on it hears of every
    /// thread start and end (see `threads`).
    ///
    /// # Safety
    /// Runs title code. Imports must be bound first, and the DLLs this one
    /// depends on attached.
    pub unsafe fn attach(&self) -> Result<()> {
        self.run_tls_callbacks(crate::DLL_PROCESS_ATTACH);
        if self.info.is_dll() && self.info.entry_rva != 0 {
            let entry: unsafe extern "win64" fn(*mut c_void) -> i32 = unsafe { std::mem::transmute(self.base + self.info.entry_rva as usize) };
            entry(std::ptr::null_mut());
        }
        Ok(())
    }

    /// `DLL_PROCESS_DETACH` as `FreeLibrary` sends it (TLS callbacks, then
    /// `DllMain`); the image hears of no more threads.
    ///
    /// # Safety
    /// Runs title code. The image must have been attached (or its attach
    /// failed), and no other thread may be using it.
    pub unsafe fn detach(&self) {
        self.run_tls_callbacks(crate::DLL_PROCESS_DETACH);
        if self.info.is_dll() && self.info.entry_rva != 0 {
            let entry: unsafe extern "win64" fn(*mut c_void) -> i32 = unsafe { std::mem::transmute(self.base + self.info.entry_rva as usize) };
            entry(std::ptr::null_mut());
        }
    }

    /// Runs the image's TLS callbacks with `reason`, then, if `dll_main` and
    /// the image is a DLL with an entry point, its `DllMain`, whose result
    /// is returned. `reserved` is the entry points' third argument.
    ///
    /// # Safety
    /// Runs title code. Imports must be bound first.
    pub(crate) unsafe fn notify(
        &self,
        reason: u32,
        dll_main: bool,
        reserved: *mut c_void,
    ) -> Option<i32> {
        self.run_tls_callbacks(reason);
        if dll_main && self.info.is_dll() && self.info.entry_rva != 0 {
            let entry: unsafe extern "win64" fn(*mut c_void, u32, *mut c_void) -> i32 = unsafe { std::mem::transmute(self.base + self.info.entry_rva as usize) };
            Some(entry(reserved))
        } else {
            None
        }
    }

    /// Starts the title: on a new thread with the stack size from the image
    /// header, attaches `dlls` in order (see [`Self::attach`]), runs the
    /// image's TLS callbacks (`DLL_PROCESS_ATTACH`), then its original entry
    /// point. Returns the thread so the caller can join it.
    ///
    /// # Safety
    /// Runs title code. Imports of the image and of `dlls` must be bound.
    pub unsafe fn spawn_main(
        self: Arc<Self>,
        dlls: Vec<(String, LoadedImage)>,
    ) -> Result<std::thread::JoinHandle<Result<u32>>> {
        let mut handle = std::thread::Builder::new().name("title-main".into()).stack_size(self.info.stack_reserve.max(1 << 20) as usize).spawn(move || {
            for (name, dll) in dlls {
                unsafe { dll.attach() }.with_context(|| format!("attaching {name}"))?;
            }
            unsafe { self.run_tls_callbacks(crate::DLL_PROCESS_ATTACH) };
            let entry: unsafe extern "win64" fn(*mut c_void) -> u32 = unsafe { std::mem::transmute(self.base + self.info.entry_rva as usize) };
            Ok(unsafe { entry(std::ptr::null_mut()) })
        }).context("spawning title main thread")?;
        Ok(handle)
    }

    /// Unmaps the image.
    ///
    /// # Safety
    /// No title code may be running or run later, and no pointer into the
    /// image may be used afterwards.
    pub unsafe fn unload(self) {
        unsafe { munmap(self.base as *mut c_void, self.size) };
    }
}
