//! The table of everything we implement.

use std::sync::LazyLock;

use crate::modules;

/// One function we implement, under the name the title imports (`#n` for an
/// ordinal).
#[derive(Debug, Clone, Copy)]
pub struct HleExport {
    pub name: &'static str,
    pub address: usize,
}

/// A group of implementations and the DLL names they answer for.
#[derive(Debug)]
pub struct HleModule {
    /// Human-readable name, e.g. "kernel".
    pub name: &'static str,
    /// Lower-case DLL names served. A trailing `*` matches a prefix, which
    /// covers versioned API sets (`api-ms-win-core-libraryloader-l1-2-0.dll`).
    pub dlls: &'static [&'static str],
    pub exports: Vec<HleExport>,
}

impl HleModule {
    pub fn serves(&self, dll: &str) -> bool {
        let dll = dll.to_ascii_lowercase();
        self.dlls
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => dll.starts_with(prefix),
                None => dll == *pattern,
            })
    }
}

/// Declares an export whose Rust name equals the imported name.
#[macro_export]
macro_rules! hle_export {
    ($f:ident) => {
        $crate::HleExport {
            name: stringify!($f),
            address: $f as *const () as usize,
        }
    };
}

static REGISTRY: LazyLock<Vec<HleModule>> = LazyLock::new(modules::all);

/// All modules we implement.
pub fn registry() -> &'static [HleModule] {
    &REGISTRY
}

pub(crate) fn lookup(dll: &str, name: &str) -> Option<usize> {
    registry()
        .iter()
        .filter(|m| m.serves(dll))
        .flat_map(|m| m.exports.iter())
        .find(|e| e.name == name)
        .map(|e| e.address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_names_are_unique_per_dll_pattern() {
        for module in registry() {
            let mut names: Vec<_> = module.exports.iter().map(|e| e.name).collect();
            names.sort_unstable();
            let before = names.len();
            names.dedup();
            assert_eq!(
                before,
                names.len(),
                "duplicate export in module {}",
                module.name
            );
        }
    }

    #[test]
    fn api_set_prefix_matching() {
        let m = HleModule {
            name: "t",
            dlls: &["api-ms-win-core-libraryloader-*"],
            exports: vec![],
        };
        assert!(m.serves("API-MS-WIN-CORE-LIBRARYLOADER-L1-2-0.dll"));
        assert!(!m.serves("api-ms-win-core-file-l1-1-0.dll"));
    }

    #[test]
    fn requested_linux_imports_resolve() {
        let imports = [
            ("MFPlat.DLL", "MFStartup"),
            ("MFPlat.DLL", "MFShutdown"),
            ("MFPlat.DLL", "MFCreateAttributes"),
            ("MFPlat.DLL", "MFCreateMediaType"),
            ("MFPlat.DLL", "MFCreateSourceResolver"),
            ("MFPlat.DLL", "MFGetSystemTime"),
            ("MFReadWrite.dll", "MFCreateSourceReaderFromMediaSource"),
            ("XAudio2_9.dll", "XAudio2Create"),
            ("XAudio2_9.dll", "#1"),
            ("WS2_32.dll", "#1"),
            ("WS2_32.dll", "#2"),
            ("WS2_32.dll", "#6"),
            ("WS2_32.dll", "#7"),
            ("WS2_32.dll", "#9"),
            ("WS2_32.dll", "#10"),
            ("WS2_32.dll", "#11"),
            ("WS2_32.dll", "#13"),
            ("WS2_32.dll", "#16"),
            ("WS2_32.dll", "#17"),
            ("WS2_32.dll", "#18"),
            ("WS2_32.dll", "#19"),
            ("WS2_32.dll", "#20"),
            ("WS2_32.dll", "#21"),
            ("WS2_32.dll", "#22"),
            ("WS2_32.dll", "#52"),
            ("WS2_32.dll", "#151"),
            ("WINHTTP.dll", "WinHttpQueryOption"),
            ("WINHTTP.dll", "WinHttpCrackUrl"),
            ("CRYPT32.dll", "CertOpenSystemStoreW"),
            ("CRYPT32.dll", "CertCloseStore"),
            ("CRYPT32.dll", "CertFindChainInStore"),
            ("CRYPT32.dll", "CertFreeCertificateChain"),
            ("ADVAPI32.dll", "EventRegister"),
            ("ADVAPI32.dll", "EventSetInformation"),
            ("ADVAPI32.dll", "EventWriteTransfer"),
            ("ADVAPI32.dll", "EventUnregister"),
            (
                "api-ms-win-core-windowserrorreporting-l1-1-0.dll",
                "WerRegisterFile",
            ),
            ("api-ms-win-core-timezone-l1-1-0.dll", "FileTimeToSystemTime"),
            ("api-ms-win-core-timezone-l1-1-0.dll", "SystemTimeToFileTime"),
            ("api-ms-win-core-sysinfo-l1-1-0.dll", "GetSystemTime"),
            ("api-ms-win-core-datetime-l1-1-1.dll", "GetDateFormatEx"),
            ("api-ms-win-core-datetime-l1-1-1.dll", "GetTimeFormatEx"),
            ("api-ms-win-core-string-obsolete-l1-1-0.dll", "lstrcmpW"),
            (
                "api-ms-win-core-namedpipe-l1-1-0.dll",
                "SetNamedPipeHandleState",
            ),
            ("api-ms-win-core-namedpipe-l1-1-0.dll", "WaitNamedPipeW"),
            ("api-ms-win-core-file-l1-1-0.dll", "DeleteFileW"),
            ("api-ms-win-core-file-l1-1-0.dll", "FlushFileBuffers"),
            ("api-ms-win-core-file-l1-1-0.dll", "LocalFileTimeToFileTime"),
            ("api-ms-win-core-file-l1-1-0.dll", "RemoveDirectoryW"),
            ("api-ms-win-core-file-l1-1-0.dll", "MoveFileExW"),
            ("api-ms-win-core-file-l2-1-0.dll", "DeleteFileW"),
            ("api-ms-win-core-file-l2-1-0.dll", "FlushFileBuffers"),
            ("api-ms-win-core-file-l2-1-0.dll", "LocalFileTimeToFileTime"),
            ("api-ms-win-core-file-l2-1-0.dll", "RemoveDirectoryW"),
            ("api-ms-win-core-file-l2-1-0.dll", "MoveFileExW"),
            ("KERNEL32.dll", "GlobalFree"),
            ("KERNEL32.dll", "SetFilePointer"),
            ("KERNEL32.dll", "DisassociateCurrentThreadFromCallback"),
            ("KERNEL32.dll", "GetProcessId"),
            ("KERNEL32.dll", "GetModuleHandleExW"),
            ("KERNEL32.dll", "PropVariantClear"),
            ("KERNEL32.dll", "AddVectoredExceptionHandler"),
            ("KERNEL32.dll", "RemoveVectoredExceptionHandler"),
            (
                "api-ms-win-core-errorhandling-l1-1-1.dll",
                "AddVectoredExceptionHandler",
            ),
            (
                "api-ms-win-core-errorhandling-l1-1-1.dll",
                "RemoveVectoredExceptionHandler",
            ),
            ("KERNEL32.dll", "SetThreadIdealProcessorEx"),
            ("KERNEL32.dll", "SetThreadAffinityMask"),
            ("VCRUNTIME140.dll", "__intrinsic_setjmp"),
            ("VCRUNTIME140.dll", "longjmp"),
            ("api-ms-win-crt-environment-l1-1-0.dll", "_wgetcwd"),
            ("api-ms-win-crt-filesystem-l1-1-0.dll", "_wopen"),
            ("api-ms-win-crt-filesystem-l1-1-0.dll", "_open"),
            ("api-ms-win-crt-filesystem-l1-1-0.dll", "_read"),
            ("api-ms-win-crt-filesystem-l1-1-0.dll", "_write"),
            ("api-ms-win-crt-filesystem-l1-1-0.dll", "_close"),
            ("api-ms-win-crt-filesystem-l1-1-0.dll", "_lseeki64"),
            ("api-ms-win-crt-string-l1-1-0.dll", "wcstok_s"),
            ("api-ms-win-crt-utility-l1-1-0.dll", "_wtoi"),
            ("api-ms-win-crt-string-l1-1-0.dll", "wcstoull"),
            ("api-ms-win-crt-string-l1-1-0.dll", "wcstombs"),
            ("api-ms-win-crt-convert-l1-1-0.dll", "_itoa"),
            ("api-ms-win-crt-string-l1-1-0.dll", "atoll"),
            ("api-ms-win-crt-runtime-l1-1-0.dll", "_invoke_watson"),
            ("api-ms-win-crt-runtime-l1-1-0.dll", "_wassert"),
            ("api-ms-win-crt-string-l1-1-0.dll", "strerror"),
            ("api-ms-win-crt-runtime-l1-1-0.dll", "_crt_at_quick_exit"),
            ("api-ms-win-crt-runtime-l1-1-0.dll", "_c_exit"),
            ("api-ms-win-crt-runtime-l1-1-0.dll", "_get_errno"),
            ("api-ms-win-crt-runtime-l1-1-0.dll", "_seh_filter_exe"),
            ("api-ms-win-crt-stdio-l1-1-0.dll", "__stdio_common_vfprintf"),
            ("api-ms-win-crt-stdio-l1-1-0.dll", "__stdio_common_vfwprintf"),
            ("api-ms-win-crt-stdio-l1-1-0.dll", "__stdio_common_vsnwprintf_s"),
            ("api-ms-win-crt-stdio-l1-1-0.dll", "__stdio_common_vswscanf"),
            ("api-ms-win-crt-stdio-l1-1-0.dll", "rewind"),
            ("api-ms-win-crt-time-l1-1-0.dll", "_difftime64"),
            ("api-ms-win-crt-time-l1-1-0.dll", "_ftime64"),
            ("api-ms-win-crt-time-l1-1-0.dll", "strftime"),
            ("api-ms-win-crt-math-l1-1-0.dll", "__setusermatherr"),
            ("api-ms-win-crt-filesystem-l1-1-0.dll", "remove"),
            ("api-ms-win-crt-string-l1-1-0.dll", "_wcsicoll"),
            ("api-ms-win-crt-string-l1-1-0.dll", "strcat_s"),
            ("api-ms-win-crt-string-l1-1-0.dll", "wcscoll"),
        ];

        for (dll, name) in imports {
            assert!(
                lookup(dll, name).is_some(),
                "missing HLE import {dll}!{name}"
            );
        }
    }
}
