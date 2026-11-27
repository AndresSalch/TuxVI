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

use super::LoadedImage;

/// A title image mapped into this process. A clone names the same mapping
/// (no reference of its own): unload one copy only.
#[derive(Debug, Clone)]
pub struct LoadedImage {
    pub(crate) base: usize,
    pub(crate) size: usize,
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

pub fn load_title_dlls(
    main: &ImageInfo,
    title_dir: &Path,
    cache_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<Vec<(String, LoadedImage)>> {
    let mut loaded = Vec::new();
    map_imports(main, (title_dir, cache_dir), wanted, &mut HashSet::new(), &mut loaded)?;
    Ok(loaded)
}

pub fn load_title_dll(
    name: &str,
    title_dir: &Path,
    cache_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<Vec<(String, LoadedImage)>> {
    let mut loaded = Vec::new();
    map_dll(name, (title_dir, cache_dir), wanted, &mut HashSet::new(), &mut loaded)?;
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
        map_dll(&module.dll, dirs, wanted, seen, loaded)?;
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
    let path = dirs.0.join(&name);
    if !seen.insert(name.clone()) || !wanted(&name) || !path.is_file() {
        return Ok(());
    }
    let original = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let prepared = crate::prepare(&original).with_context(|| format!("preparing {}", path.display()))?;
    let image = LoadedImage::load(&prepared, dirs.1).with_context(|| format!("loading {}", path.display()))?;
    map_imports(&image.info, dirs, wanted, seen, loaded)?;
    loaded.push((name, image));
    Ok(())
}

impl LoadedImage {
    pub fn run_tls_callbacks(&self, reason: u32) {
        if let Some(tls) = &self.info.tls {
            for &rva in &tls.callback_rvas {
                let callback: unsafe extern "win64" fn(*mut c_void, u32, *mut c_void) = unsafe { std::mem::transmute(self.base + rva as usize) };
                unsafe { callback(self.base as *mut c_void, reason, std::ptr::null_mut()) };
            }
        }
    }

    pub fn tls_callbacks(&self, reason: u32, reserved: *mut c_void) {
        if let Some(tls) = &self.info.tls {
            for &rva in &tls.callback_rvas {
                let callback: unsafe extern "win64" fn(*mut c_void, u32, *mut c_void) = unsafe { std::mem::transmute(self.base + rva as usize) };
                unsafe { callback(self.base as *mut c_void, reason, reserved) };
            }
        }
    }

    pub fn attach(&self) -> Result<()> {
        self.run_tls_callbacks(crate::DLL_PROCESS_ATTACH);
        if self.info.is_dll() && self.info.entry_rva != 0 {
            let entry: unsafe extern "win64" fn(*mut c_void) -> i32 = unsafe { std::mem::transmute(self.base + self.info.entry_rva as usize) };
            unsafe { entry(std::ptr::null_mut()) };
        }
        Ok(())
    }

    pub fn detach(&self) {
        self.run_tls_callbacks(crate::DLL_PROCESS_DETACH);
        if self.info.is_dll() && self.info.entry_rva != 0 {
            let entry: unsafe extern "win64" fn(*mut c_void) -> i32 = unsafe { std::mem::transmute(self.base + self.info.entry_rva as usize) };
            unsafe { entry(std::ptr::null_mut()) };
        }
    }

    pub fn notify(
        &self,
        reason: u32,
        dll_main: bool,
        reserved: *mut c_void,
    ) -> Option<i32> {
        self.run_tls_callbacks(reason);
        if dll_main && self.info.is_dll() && self.info.entry_rva != 0 {
            let entry: unsafe extern "win64" fn(*mut c_void, u32, *mut c_void) -> i32 = unsafe { std::mem::transmute(self.base + self.info.entry_rva as usize) };
            Some(unsafe { entry(reserved) })
        } else {
            None
        }
    }

    pub fn spawn_main(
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

    pub fn unload(self) {
        unsafe { munmap(self.base as *mut c_void, self.size) };
    }
}
