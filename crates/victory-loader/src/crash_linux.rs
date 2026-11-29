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
        let g = unsafe { &(*context).uc_mcontext.gregs };
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        eprintln!("=== REAL FIRST-CHANCE SIGNAL {signum} TID={tid} RIP={rip0:#x} ADDR={addr0:#x} RAX={:#x} RBX={:#x} RCX={:#x} RDX={:#x} RSI={:#x} RDI={:#x} R8={:#x} R9={:#x} ===",
            g[libc::REG_RAX as usize], g[libc::REG_RBX as usize], g[libc::REG_RCX as usize], g[libc::REG_RDX as usize],
            g[libc::REG_RSI as usize], g[libc::REG_RDI as usize], g[libc::REG_R8 as usize], g[libc::REG_R9 as usize]);
        if signum == libc::SIGSEGV {
            for offset in [0x00usize, 0x08, 0x10, 0x18, 0x20, 0x28, 0x30, 0x38, 0x40, 0x48] {
                let value = unsafe { std::ptr::read_volatile((0x1475ddba0 + offset) as *const usize) };
                eprintln!("POOL_OBJECT +{offset:#x}={value:#x}");
            }
            let rsp = unsafe { (*context).uc_mcontext.gregs[libc::REG_RSP as usize] as usize };
            for i in 0..24 {
                let value = unsafe { std::ptr::read_volatile((rsp + i * 8) as *const usize) };
                eprintln!("HASH_FAULT_STACK +{:#x}={value:#x}", i * 8);
            }
            unsafe { libc::_exit(128 + signum) };
        }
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
        if (0x140000000..0x150000000).contains(&rip0) {
            for base in [0x1471c1560usize, 0x1475ddba0] {
                for offset in [0x20usize, 0x28, 0x30, 0x78, 0x80, 0x98, 0x130, 0x138, 0x140, 0x1230, 0x1240, 0x1248, 0x1260, 0x1280] {
                    let value = unsafe { std::ptr::read_volatile((base + offset) as *const usize) };
                    log.push_str(&format!("  [{base:#x}+{offset:#x}] = {value:#x}\n"));
                }
            }
            let root = unsafe { std::ptr::read_volatile(0x1471c27e0 as *const usize) };
            if (0x1000_0000_00..0xf000_0000_00).contains(&root) {
                for offset in (0..0x80).step_by(8) {
                    let value = unsafe { std::ptr::read_volatile((root + offset) as *const usize) };
                    log.push_str(&format!("  [{root:#x}+{offset:#x}] = {value:#x}\n"));
                }
            }
            for base in [0x1471c27e0usize, 0x14aad45b0] {
                for offset in [0usize, 8, 0x10, 0x18, 0x20, 0x28, 0x30, 0x38] {
                    let value = unsafe { std::ptr::read_volatile((base + offset) as *const usize) };
                    log.push_str(&format!("  [{base:#x}+{offset:#x}] = {value:#x}\n"));
                }
            }
        }

        if rip > 0x10000 && locate(rip).contains(" r") {
            let bytes = unsafe { std::slice::from_raw_parts((rip - 16) as *const u8, 32) };
            log.push_str(&format!("Bytes [RIP-16..+16]: {:02x?}
", bytes));
        }

        if rsp > 0x10000 && locate(rsp).contains(" r") {
            let st = unsafe { std::slice::from_raw_parts(rsp as *const usize, 160) };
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
        if signum != libc::SIGUSR2 { unsafe { libc::_exit(128 + signum) }; }
    }

    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    unsafe {
        sigemptyset(&mut sa.sa_mask);
        sa.sa_sigaction = crash_handler as *const () as usize;
        sa.sa_flags = SA_SIGINFO | libc::SA_ONSTACK;

        sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut());
        sigaction(libc::SIGILL, &sa, std::ptr::null_mut());
        sigaction(libc::SIGTRAP, &sa, std::ptr::null_mut());
        sigaction(libc::SIGUSR2, &sa, std::ptr::null_mut());
    }
}

pub fn report_crashes() {}
pub fn save_on_crash() { report_crashes(); }
pub fn note_title_output() {}
