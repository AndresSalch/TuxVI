use libc::{c_int, c_void, sigaction, sigemptyset, sigfillset, siginfo_t, sigset_t, ucontext_t, SA_SIGINFO};
use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::ptr::null_mut;
use std::sync::Mutex;

static CRASH_LOG: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

pub fn log_crashes_to(path: std::path::PathBuf) {
    *CRASH_LOG.lock().unwrap() = Some(path);
}

pub fn log_crash(message: &str) {
    use std::io::Write;
    if let Some(path) = CRASH_LOG.lock().unwrap().as_ref() {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
        {
            if let Err(e) = writeln!(file, "{}", message) {
                eprintln!("Failed to write to crash log: {}", e);
            }
        }
    }
    eprintln!("{}", message);
}

pub fn locate(address: usize) -> String {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    for line in maps.lines() {
        if let Some((start, end)) = line.split_once('-') {
            let start = if start.starts_with("0x") {
                usize::from_str_radix(start.trim_start_matches("0x"), 16).unwrap()
            } else {
                usize::from_str_radix(start, 16).unwrap()
            };
            let end = usize::from_str_radix(end.trim_end_matches(' '), 16).unwrap();
            if start <= address && address < end {
                return line.to_string();
            }
        }
    }
    "Unknown".to_string()
}

pub fn report_crashes() {
    unsafe extern "C" fn crash_handler(signum: c_int, info: *mut siginfo_t, context: *mut ucontext_t) {
        let address = if signum == libc::SIGSEGV {
            (*info).si_addr as usize
        } else {
            (*context).uc_mcontext.gregs[libc::REG_RIP as usize] as usize
        };
        let rip = (*context).uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
        let rsp = (*context).uc_mcontext.gregs[libc::REG_RSP as usize] as usize;

        let mut log = String::new();
        log.push_str(&format!("Crash signal: {}\n", signum));
        log.push_str(&format!("Address: {:x}\n", address));
        log.push_str(&format!("RIP: {:x}\n", rip));
        log.push_str(&format!("RSP: {:x}\n", rsp));
        log.push_str(&format!("Mapped region: {}\n", locate(address)));

        log_crash(&log);
    }

    let mut sa = sigaction {
        sa_flags: SA_SIGINFO,
        sa_sigaction: crash_handler as usize,
        sa_mask: sigset_t::default(),
        sa_user_handler: null_mut(),
        sa_restorer: null_mut(),
    };

    sigemptyset(&mut sa.sa_mask);
    sigfillset(&mut sa.sa_mask);

    unsafe {
        sigaction(libc::SIGSEGV, &sa, null_mut());
        sigaction(libc::SIGILL, &sa, null_mut());
        sigaction(libc::SIGTRAP, &sa, null_mut());
    }
}

pub fn save_on_crash() {
    report_crashes();
}

pub fn note_title_output() {
    // Placeholder for title output handling
}
