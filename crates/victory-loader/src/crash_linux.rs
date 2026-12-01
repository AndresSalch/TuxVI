use libc::{SA_SIGINFO, c_int, c_void, sigaction, sigemptyset, siginfo_t, ucontext_t};
use std::sync::Mutex;

static CRASH_LOG: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

pub fn log_crashes_to(path: std::path::PathBuf) {
    *CRASH_LOG.lock().unwrap() = Some(path);
    install_crash_handler();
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
        let Some(range) = line.split_whitespace().next() else {
            continue;
        };
        let Some((start, end)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end)) = (
            usize::from_str_radix(start, 16),
            usize::from_str_radix(end, 16),
        ) else {
            continue;
        };
        if start <= address && address < end {
            return format!("{line} (offset {:#x})", address - start);
        }
    }
    "Unknown".to_string()
}

const XBOX_VA_MASK: u64 = 0x0000_00ff_ffff_ffff;

fn read_self(address: usize, output: &mut [u8]) -> bool {
    let mut local = libc::iovec {
        iov_base: output.as_mut_ptr().cast(),
        iov_len: output.len(),
    };
    let remote = libc::iovec {
        iov_base: address as *mut c_void,
        iov_len: output.len(),
    };
    // SAFETY: both iovecs point to buffers valid for their declared lengths.
    unsafe {
        libc::syscall(
            libc::SYS_process_vm_readv,
            libc::getpid(),
            &mut local as *mut libc::iovec,
            1usize,
            &remote as *const libc::iovec,
            1usize,
            0usize,
        ) == output.len() as libc::c_long
    }
}

fn gpr_index(register: u8) -> usize {
    match register {
        0 => libc::REG_RAX as usize,
        1 => libc::REG_RCX as usize,
        2 => libc::REG_RDX as usize,
        3 => libc::REG_RBX as usize,
        4 => libc::REG_RSP as usize,
        5 => libc::REG_RBP as usize,
        6 => libc::REG_RSI as usize,
        7 => libc::REG_RDI as usize,
        8 => libc::REG_R8 as usize,
        9 => libc::REG_R9 as usize,
        10 => libc::REG_R10 as usize,
        11 => libc::REG_R11 as usize,
        12 => libc::REG_R12 as usize,
        13 => libc::REG_R13 as usize,
        14 => libc::REG_R14 as usize,
        _ => libc::REG_R15 as usize,
    }
}

fn cmp_or_mov_memory_operand(code: &[u8]) -> Option<(u8, usize, i64)> {
    let mut i = 0;
    let (mut operand16, mut rex) = (false, 0u8);
    while let Some(&byte) = code.get(i) {
        match byte {
            0x66 => operand16 = true,
            0x67 => return None,
            0xf0 | 0xf2 | 0xf3 | 0x2e | 0x36 | 0x3e | 0x26 | 0x64 | 0x65 => {}
            0x40..=0x4f => {
                rex = byte;
                i += 1;
                continue;
            }
            _ => break,
        }
        i += 1;
    }
    let opcode = *code.get(i)?;
    let width = match opcode {
        0x39 | 0x3b | 0x8b => {
            if operand16 {
                2
            } else if rex & 8 != 0 {
                8
            } else {
                4
            }
        }
        0x38 | 0x3a | 0x8a => 1,
        _ => return None,
    };
    let modrm = *code.get(i + 1)?;
    let (mode, rm) = (modrm >> 6, modrm & 7);
    if mode == 3 || rm == 4 || (mode == 0 && rm == 5) {
        return None;
    }
    let base = rm | ((rex & 1) << 3);
    let displacement_at = i + 2;
    let displacement = match mode {
        0 => 0,
        1 => i64::from(*code.get(displacement_at)? as i8),
        2 => i64::from(i32::from_le_bytes(
            code.get(displacement_at..displacement_at + 4)?
                .try_into()
                .ok()?,
        )),
        _ => return None,
    };
    Some((base, width, displacement))
}

fn recover_tagged_read(context: &mut ucontext_t, info: *mut siginfo_t) -> bool {
    // Non-canonical Xbox VAs fault with si_addr == 0 on Linux. Only retry
    // recognized read-only ModRM operations after validating their target.
    if unsafe { (*info).si_addr() } as usize != 0 {
        return false;
    }
    let rip = context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
    let mut instruction = [0; 15];
    if !read_self(rip, &mut instruction) {
        return false;
    }
    let Some((base_register, width, displacement)) = cmp_or_mov_memory_operand(&instruction) else {
        return false;
    };
    let registers = &mut context.uc_mcontext.gregs;
    let register = &mut registers[gpr_index(base_register)];
    let tagged = *register as u64;
    let upper = tagged >> 48;
    let sign = (tagged >> 47) & 1;
    let is_canonical = (sign == 0 && upper == 0) || (sign == 1 && upper == 0xffff);
    if is_canonical || tagged >> 40 == 0 {
        return false;
    }
    let untagged = tagged & XBOX_VA_MASK;
    if untagged < 0x4000_0000 {
        return false;
    }
    let effective = untagged as i128 + i128::from(displacement);
    if !(0x4000_0000..(1i128 << 40)).contains(&effective) {
        return false;
    }
    let mut probe = [0; 8];
    if !read_self(effective as usize, &mut probe[..width]) {
        return false;
    }
    *register = untagged as libc::greg_t;
    true
}

pub fn install_crash_handler() {
    extern "C" fn crash_handler(signum: c_int, info: *mut siginfo_t, ucontext: *mut c_void) {
        let context = ucontext as *mut ucontext_t;
        let rip0 = unsafe { (*context).uc_mcontext.gregs[libc::REG_RIP as usize] as usize };
        if signum == libc::SIGTRAP {
            return;
        }
        if signum == libc::SIGTRAP {
            return;
        }
        if signum == libc::SIGSEGV && unsafe { recover_tagged_read(&mut *context, info) } {
            return;
        }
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
        let addr0 = if signum == libc::SIGSEGV {
            unsafe { (*info).si_addr() as usize }
        } else {
            rip0
        };
        let g = unsafe { &(*context).uc_mcontext.gregs };
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        eprintln!(
            "=== REAL FIRST-CHANCE SIGNAL {signum} TID={tid} RIP={rip0:#x} ADDR={addr0:#x} RAX={:#x} RBX={:#x} RCX={:#x} RDX={:#x} RSI={:#x} RDI={:#x} R8={:#x} R9={:#x} ===",
            g[libc::REG_RAX as usize],
            g[libc::REG_RBX as usize],
            g[libc::REG_RCX as usize],
            g[libc::REG_RDX as usize],
            g[libc::REG_RSI as usize],
            g[libc::REG_RDI as usize],
            g[libc::REG_R8 as usize],
            g[libc::REG_R9 as usize]
        );
        if signum == libc::SIGSEGV {
            for offset in [
                0x00usize, 0x08, 0x10, 0x18, 0x20, 0x28, 0x30, 0x38, 0x40, 0x48,
            ] {
                let value =
                    unsafe { std::ptr::read_volatile((0x1475ddba0 + offset) as *const usize) };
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
            signum,
            address,
            rip,
            rsp,
            locate(rip)
        );
        if (0x140000000..0x150000000).contains(&rip0) {
            for base in [0x1471c1560usize, 0x1475ddba0] {
                for offset in [
                    0x20usize, 0x28, 0x30, 0x78, 0x80, 0x98, 0x130, 0x138, 0x140, 0x1230, 0x1240,
                    0x1248, 0x1260, 0x1280,
                ] {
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
            log.push_str(&format!(
                "Bytes [RIP-16..+16]: {:02x?}
",
                bytes
            ));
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
                log.push_str(&format!(
                    "  [RSP+{:#x}] = {:#x} ({}){}
",
                    i * 8,
                    v,
                    locate(v),
                    extra
                ));
            }
        }
        log_crash(&log);
        if signum != libc::SIGUSR2 {
            unsafe { libc::_exit(128 + signum) };
        }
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
pub fn save_on_crash() {
    report_crashes();
}
pub fn note_title_output() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_direct_read_operands() {
        assert_eq!(cmp_or_mov_memory_operand(&[0x39, 0x09]), Some((1, 4, 0)));
        assert_eq!(
            cmp_or_mov_memory_operand(&[0x48, 0x8b, 0x51, 0x18]),
            Some((1, 8, 0x18))
        );
        assert_eq!(
            cmp_or_mov_memory_operand(&[0x41, 0x8b, 0x49, 0xfc]),
            Some((9, 4, -4))
        );
        assert_eq!(cmp_or_mov_memory_operand(&[0x8b, 0x04, 0x24]), None);
        assert_eq!(cmp_or_mov_memory_operand(&[0x8b, 0x05, 0, 0, 0, 0]), None);
    }
}
