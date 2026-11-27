use std::collections::HashSet;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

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

    let size = (prepared.info.size_of_image as usize).max(4096).next_multiple_of(4096);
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
        bail!("mmap({}) failed: {}", path.display(), std::io::Error::last_os_error());
    }
    let base = ptr as usize;
    if base != prepared.info.image_base as usize && !prepared.info.has_relocations {
        // SAFETY: unmapping failed non-relocatable reservation.
        unsafe { libc::munmap(ptr, size) };
        bail!("image {} has no relocations and preferred base {:#x} was unavailable", path.display(), prepared.info.image_base);
    }

    let hdr_len = prepared.info.sections.iter().map(|s| s.file_offset as usize).min().unwrap_or(0x400).min(prepared.bytes.len()).min(size);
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
                std::ptr::copy_nonoverlapping(prepared.bytes.as_ptr().add(src_off), (base + dst_off) as *mut u8, len);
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
                if block_size < 8 || block_size > cur.len() { break; }
                for chunk in cur[8..block_size].chunks_exact(2) {
                    let entry = u16::from_le_bytes([chunk, chunk]);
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
        if (sec.characteristics & 0x8000_0000) != 0 { prot |= libc::PROT_WRITE; }
        if (sec.characteristics & 0x2000_0000) != 0 { prot |= libc::PROT_EXEC; }
        // SAFETY: page-aligned range inside mapped image.
        unsafe { libc::mprotect(page_start as *mut c_void, page_end - page_start, prot) };
    }

    Ok(LoadedImage { base, size, path, info: prepared.info.clone() })
}

pub fn load_title_dlls(main: &ImageInfo, title_dir: &Path, cache_dir: &Path, wanted: &dyn Fn(&str) -> bool) -> Result<Vec<(String, LoadedImage)>> {
    let mut loaded = Vec::new();
    map_imports(main, (title_dir, cache_dir), wanted, &mut HashSet::new(), &mut loaded)?;
    Ok(loaded)
}

pub fn load_title_dll(name: &str, title_dir: &Path, cache_dir: &Path, wanted: &dyn Fn(&str) -> bool) -> Result<Vec<(String, LoadedImage)>> {
    let mut loaded = Vec::new();
    map_dll(name, (title_dir, cache_dir), wanted, &mut HashSet::new(), &mut loaded)?;
    Ok(loaded)
}

fn map_imports(info: &ImageInfo, dirs: (&Path, &Path), wanted: &dyn Fn(&str) -> bool, seen: &mut HashSet<String>, loaded: &mut Vec<(String, LoadedImage)>) -> Result<()> {
    for m in info.imports.iter().chain(&info.delay_imports) {
        map_dll(&m.dll, dirs, wanted, seen, loaded)?;
    }
    Ok(())
}

fn map_dll(name: &str, dirs: (&Path, &Path), wanted: &dyn Fn(&str) -> bool, seen: &mut HashSet<String>, loaded: &mut Vec<(String, LoadedImage)>) -> Result<()> {
    let name = name.to_ascii_lowercase();
    let path = dirs.0.join(&name);
    if !seen.insert(name.clone()) || !wanted(&name) || !path.is_file() { return Ok(()); }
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
        if found != Resolution::Missing { return found; }
        self.dlls.iter().find(|(n, _)| n.eq_ignore_ascii_case(dll))
            .and_then(|(_, img)| img.export_symbol(symbol))
            .map_or(Resolution::Missing, |address| Resolution::Found { address, provenance: Provenance::Title })
    }
}

impl LoadedImage {
    pub fn base(&self) -> usize { self.base }
    pub fn info(&self) -> &ImageInfo { &self.info }

    pub fn export(&self, name: &str) -> Option<usize> {
        self.info.exports.iter()
            .find(|e| e.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name)))
            .and_then(|e| e.rva.map(|rva| self.base + rva as usize))
    }

    pub fn export_symbol(&self, symbol: &ImportSymbol) -> Option<usize> {
        match symbol {
            ImportSymbol::Name { name, .. } => self.export(name),
            ImportSymbol::Ordinal(o) => self.info.exports.iter()
                .find(|e| e.ordinal == *o)
                .and_then(|e| e.rva.map(|rva| self.base + rva as usize)),
        }
    }

    pub fn bind_imports(&self, resolver: &dyn ImportResolver, policy: UnimplementedPolicy) -> Result<BindReport> {
        let mut report = BindReport::default();
        let mut slots = Vec::with_capacity(self.info.import_count());
        let mut unresolved = Vec::new();
        for m in self.info.imports.iter().chain(&self.info.delay_imports) {
            for e in &m.entries {
                match resolver.resolve(&m.dll, &e.symbol) {
                    Resolution::Found { address, provenance } => {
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
                    dll: dll.to_owned(), symbol: symbol.to_string(), policy, calls: AtomicU64::new(0),
                }));
                slots.push((slot, block.emit(site)?));
                report.missing.push(MissingImport { dll: site.dll.clone(), symbol: site.symbol.clone() });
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
                slot.write_unaligned(address as u64);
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
