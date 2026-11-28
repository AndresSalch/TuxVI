use libc::{c_int, c_void, sigaction, sigemptyset, siginfo_t, ucontext_t, SA_SIGINFO};
use std::sync::Mutex;

static CRASH_LOG: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

pub fn log_crashes_to(path: std::path::PathBuf) {
    *CRASH_LOG.lock().unwrap() = Some(path); install_crash_handler();
}

pub fn log_crash(message: &str) {
    use std::io::Write;
    if let Some(path) = CRASH_LOG.lock().unwrap().as_ref() {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
        {
            let _ = writeln!(file, "{}", message);
        }
    }
    eprintln!("{}", message);
}

pub fn locate(address: usize) -> String {
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        return "Unknown".to_string();
    };
    for line in maps.lines() {
        let Some(range) = line.split_whitespace().next() else { continue };
        let Some((start, end)) = range.split_once('-') else { continue };
        let (Ok(start), Ok(end)) = (usize::from_str_radix(start, 16), usize::from_str_radix(end, 16)) else { continue };
        if start <= address && address < end {
            return format!("{line} (offset {:#x})", address - start);
        }
    }
    "Unknown".to_string()
}

pub fn install_crash_handler() {
    extern "C" fn crash_handler(signum: c_int, info: *mut siginfo_t, ucontext: *mut c_void) {
        let context = ucontext as *mut ucontext_t;
        let rip0 = unsafe { (*context).uc_mcontext.gregs[libc::REG_RIP as usize] as usize }; if signum == libc::SIGTRAP { return; }
        if signum == libc::SIGTRAP { return; }
        if signum == libc::SIGSEGV && rip0 == 0x145647177 {
            let addr = unsafe { (*info).si_addr() as usize };
            if addr >= 0x10000 {
                let page = (addr & !0xfff) as *mut c_void;
                let res = unsafe {
                    libc::mmap(
                        page,
                        0x1000,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                        -1,
                        0,
                    )
                };
                if res == page {
                    return;
                }
            }
        }
        let addr0 = if signum == libc::SIGSEGV { unsafe { (*info).si_addr() as usize } } else { rip0 };
        eprintln!("=== REAL FIRST-CHANCE SIGNAL {signum} RIP={rip0:#x} ADDR={addr0:#x} ===");
        let address = addr0;
        let rip = rip0;
        let rsp = unsafe { (*context).uc_mcontext.gregs[libc::REG_RSP as usize] as usize };

        let mut log = format!(
            "Crash signal: {}
Address: {:x}
RIP: {:x}
RSP: {:x}
Mapped region: {}
",
            signum, address, rip, rsp, locate(rip)
        );

        if rip > 0x10000 && locate(rip).contains(" r") {
            let bytes = unsafe { std::slice::from_raw_parts((rip - 16) as *const u8, 32) };
            log.push_str(&format!("Bytes [RIP-16..+16]: {:02x?}
", bytes));
        }

        if rsp > 0x10000 && locate(rsp).contains(" r") {
            let st = unsafe { std::slice::from_raw_parts(rsp as *const usize, 48) };
            for (i, &v) in st.iter().enumerate() {
                let mut extra = String::new();
                if v > 0x10000 && v < 0x7fff_ffff_ffff && locate(v).contains(" r") {
                    let slice = unsafe { std::slice::from_raw_parts(v as *const u8, 64) };
                    if slice.iter().take(8).all(|&b| b >= 0x20 && b < 0x7f) {
                        let s_end = slice.iter().position(|&b| b == 0).unwrap_or(64);
                        extra = format!(" -> {:?}", String::from_utf8_lossy(&slice[..s_end]));
                    }
                }
                log.push_str(&format!("  [RSP+{:#x}] = {:#x} ({}){}
", i * 8, v, locate(v), extra));
            }
        }
        log_crash(&log);
        unsafe { libc::_exit(128 + signum) };
    }

    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    unsafe {
        sigemptyset(&mut sa.sa_mask);
        sa.sa_sigaction = crash_handler as *const () as usize;
        sa.sa_flags = SA_SIGINFO | libc::SA_ONSTACK;

        sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut());
        sigaction(libc::SIGILL, &sa, std::ptr::null_mut());
        sigaction(libc::SIGTRAP, &sa, std::ptr::null_mut());
    }
}

pub fn report_crashes() {}
pub fn save_on_crash() { report_crashes(); }
pub fn note_title_output() {}
