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
    pub(crate) base: usize,
    pub(crate) size: usize,
    pub(crate) path: PathBuf,
    pub(crate) info: ImageInfo,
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

pub struct WithTitleDlls<'a> {
    pub inner: &'a dyn ImportResolver,
    pub dlls: &'a [(String, LoadedImage)],
}

impl<'a> ImportResolver for WithTitleDlls<'a> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        self.inner.resolve(dll, symbol)
    }
}

mod crash_linux;
pub use crash_linux::{locate, log_crash, log_crashes_to, note_title_output, report_crashes, save_on_crash};

pub fn load(prepared: &PreparedImage, dir: &Path) -> Result<LoadedImage> {
    victory_core::ensure_outside_repo(dir)?;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(prepared.file_name());
    crate::publish::write_if_changed(&path, &prepared.bytes)?;
    let size = (prepared.info.size_of_image as usize).max(4096).next_multiple_of(4096);
    let ptr = unsafe { libc::mmap(prepared.info.image_base as *mut c_void, size, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0) };
    if ptr == libc::MAP_FAILED {
        bail!("mmap failed");
    }
    let base = ptr as usize;
    if base != prepared.info.image_base as usize && !prepared.info.has_relocations {
        unsafe { libc::munmap(ptr, size) };
        bail!("no relocations");
    }
    let headers_end = prepared.info.sections.iter().map(|s| s.file_offset as usize).min().unwrap_or(0x400).min(prepared.bytes.len()).min(size);
    unsafe {
        libc::memcpy(ptr as *mut c_void, prepared.bytes.as_ptr() as *const c_void, headers_end);
    }
    for sec in prepared.info.sections.iter() {
        let rva = sec.rva as usize;
        let len = (sec.file_size as usize).min(prepared.bytes.len().saturating_sub(sec.file_offset as usize)).min(size.saturating_sub(rva as usize));
        if len > 0 {
            unsafe {
                libc::memcpy((ptr as usize + rva) as *mut c_void, (prepared.bytes.as_ptr() as usize + sec.file_offset as usize) as *const c_void, len);
            }
        }
    }
    if let Some(reloc) = prepared.info.sections.iter().find(|s| s.name == ".reloc") {
        let delta = (base as isize).wrapping_sub(prepared.info.image_base as isize);
        if delta != 0 {
            let data = &prepared.bytes[reloc.file_offset as usize..reloc.file_offset as usize + reloc.file_size as usize];
            for &entry in data.chunks(8) {
                let offset = u64::from_le_bytes(entry);
                if offset != 0 {
                    let addr = (base as u64 + offset) as usize;
                    let value = unsafe { *(addr as *const u64) };
                    let new_value = value.wrapping_add(delta as u64);
                    unsafe { *(addr as *mut u64) = new_value };
                }
            }
        }
    }
    for sec in prepared.info.sections.iter() {
        let prot = if (sec.characteristics & 0x8000_0000) != 0 {
            libc::PROT_READ | libc::PROT_WRITE
        } else if (sec.characteristics & 0x2000_0000) != 0 {
            libc::PROT_READ | libc::PROT_EXEC
        } else {
            libc::PROT_READ
        };
        let page_start = (base + sec.virtual_address as usize) & !(4095);
        let page_len = (sec.virtual_size as usize).max(4096).next_multiple_of(4096);
        unsafe {
            mprotect(page_start as *mut c_void, page_len, prot);
        }
    }
    Ok(LoadedImage {
        base,
        size,
        path,
        info: prepared.info.clone(),
    })
}

pub fn load_title_dlls(title_dir: &Path, resolver: &dyn ImportResolver) -> Result<Vec<LoadedImage>> {
    let mut dlls = Vec::new();
    let mut visited = HashSet::new();
    load_title_dll(title_dir, resolver, &mut dlls, &mut visited)?;
    Ok(dlls)
}

fn load_title_dll(
    dir: &Path,
    resolver: &dyn ImportResolver,
    dlls: &mut Vec<LoadedImage>,
    visited: &mut HashSet<String>,
) -> Result<()> {
    if visited.contains(dir.to_str().unwrap()) {
        return Ok(());
    }
    visited.insert(dir.to_str().unwrap().to_owned());
    let mut entries = std::fs::read_dir(dir)?;
    while let Some(entry) = entries.next() {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            load_title_dll(&path, resolver, dlls, visited)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("dll") {
            let prepared = prepare(&path)?;
            let dll = load(&prepared, dir)?;
            dlls.push(dll);
        }
    }
    Ok(())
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
    pub fn bind_imports(&self, resolver: &dyn ImportResolver, policy: UnimplementedPolicy) -> Result<BindReport> {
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

    pub unsafe fn run_tls_callbacks(&self, reason: u32) {
        let tls_callbacks = self.info.tls_callbacks;
        if tls_callbacks.is_empty() {
            return;
        }
        let tls_data = (self.base + tls_callbacks.data_rva as usize) as *const u64;
        let callback_count = tls_callbacks.callback_count as usize;
        for i in 0..callback_count {
            let callback = (self.base + tls_callbacks.callbacks[i as usize] as usize) as *const unsafe extern "win64" fn(*mut c_void, u32, *mut c_void) -> i32;
            callback(self.base as *mut c_void, reason, tls_data);
        }
    }

    pub unsafe fn attach(&self) -> Result<()> {
        self.run_tls_callbacks(DLL_PROCESS_ATTACH);
        Ok(())
    }

    pub unsafe fn detach(&self) {
        self.run_tls_callbacks(DLL_PROCESS_DETACH);
    }

    pub(crate) unsafe fn notify(&self, reason: u32, dll_main: bool, reserved: *mut c_void) -> Option<i32> {
        let entry_point = self.info.entry_point;
        if entry_point == 0 {
            return None;
        }
        let entry_point = (self.base + entry_point as usize) as *const unsafe extern "win64" fn(*mut c_void, u32, *mut c_void) -> i32;
        entry_point(self.base as *mut c_void, reason, reserved)
    }

    pub unsafe fn spawn_main(self: Arc<Self>, dlls: Vec<(String, LoadedImage)>) -> Result<std::thread::JoinHandle<Result<u32>>> {
        let handle = std::thread::spawn(move || {
            let mut args: Vec<*const c_char> = Vec::new();
            args.push(std::ffi::CString::new("/proc/self/exe").unwrap().as_ptr());
            args.push(std::ffi::CString::new("main").unwrap().as_ptr());
            args.push(std::ptr::null());
            let env: Vec<*const c_char> = Vec::new();
            let env_ptr: *const *const c_char = env.as_ptr();
            let mut status: i32 = 0;
            let pid = unsafe { libc::fork() };
            if pid == -1 {
                bail!("fork failed");
            } else if pid == 0 {
                unsafe {
                    libc::execve("/proc/self/exe", args.as_ptr() as *const *const c_char, env_ptr);
                    libc::exit(1);
                }
            } else {
                let mut wstatus: i32 = 0;
                unsafe {
                    libc::waitpid(pid, &mut wstatus, 0);
                }
                if libc::WIFEXITED(wstatus) {
                    status = libc::WEXITSTATUS(wstatus);
                } else if libc::WIFSIGNALED(wstatus) {
                    status = -libc::WTERMSIG(wstatus);
                }
                Ok(status)
            }
        });
        Ok(handle)
    }

    pub unsafe fn unload(self) {
        unsafe { libc::munmap(self.base as *mut c_void, self.size); }
    }
}
