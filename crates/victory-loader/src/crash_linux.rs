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
const NULL_OBJECT_VCALL_RIP: usize = 0x14258b60f;
const NULL_OBJECT_VCALL_RESUME_RIP: usize = 0x14258b618;
const NULL_VTABLE_THUNK_RIP: usize = 0x14041e998;
const NULL_VTABLE_THUNK_RESUME_RIP: usize = 0x14041e99c;
const NULL_DESCRIPTOR_TYPE_RIP: usize = 0x145cac460;
const NULL_DESCRIPTOR_TYPE_RESUME_RIP: usize = 0x145cac464;
const NULL_REFCOUNT_RELEASE_RIP: usize = 0x1423c55f5;
const NULL_REFCOUNT_RELEASE_RESUME_RIP: usize = 0x1423c55fe;
const NULL_REFCOUNT_VCALL_RIP: usize = 0x1440395ff;
const NULL_REFCOUNT_VCALL_RESUME_RIP: usize = 0x14403963b;
const NULL_CALLBACK_TARGET_RIP: usize = 0x144e735ed;
const NULL_CALLBACK_TARGET_RESUME_RIP: usize = 0x144e73612;
const NULL_RELEASE_VTABLE_RIP: usize = 0x144e7134e;
const NULL_RELEASE_VTABLE_RESUME_RIP: usize = 0x144e71368;
const NULL_OPTIONAL_VCALL_RIP: usize = 0x140590cd1;
const NULL_OPTIONAL_VCALL_RESUME_RIP: usize = 0x140590d1e;
const NULL_TASK_CALLBACK_RIP: usize = 0x1423025ba;
const NULL_TASK_CALLBACK_RESUME_RIP: usize = 0x1423025c2;
const NULL_REFCOUNT_TARGET_RIP: usize = 0x14525fc2a;
const NULL_REFCOUNT_TARGET_RESUME_RIP: usize = 0x14525fc5e;
const NULL_REFCOUNT_VTABLE_RIP: usize = 0x14525fc69;
const NULL_REFCOUNT_VTABLE_RESUME_RIP: usize = 0x14525fc1c;
const NULL_PIPELINE_METADATA_RIP: usize = 0x1405951f5;
const NULL_PIPELINE_METADATA_RESUME_RIP: usize = 0x140595333;
const NULL_POST_FRAME_METADATA_RIP: usize = 0x140ea84d9;
const NULL_POST_FRAME_METADATA_RESUME_RIP: usize = 0x140ea8519;
const INVALID_SLOT_LOOKUP_RIP: usize = 0x1408658ea;
const INVALID_SLOT_LOOKUP_RESUME_RIP: usize = 0x14086590f;
const INVALID_PARTITION_DESCRIPTOR_RIP: usize = 0x144e4f4c2;
const INVALID_PARTITION_DESCRIPTOR_RESUME_RIP: usize = 0x144e4f4c8;
const ZERO_STRIDE_POOL_RELEASE_RIP: usize = 0x14256fd7c;
const ZERO_STRIDE_POOL_RELEASE_RESUME_RIP: usize = 0x14256fdf5;
const WATCHDOG_CRASH_RIP: usize = 0x142215c35;
const WATCHDOG_RESUME_RIP: usize = 0x142215c41;
const NULL_AUDIO_HEADER_RIP: usize = 0x1407abde7;
const NULL_AUDIO_HEADER_RESUME_RIP: usize = 0x1407abe23;
const EMPTY_POOL_RIP: usize = 0x140054922;
const EMPTY_POOL_RESUME_RIP: usize = 0x140054a45;
const NULL_POOL_CONSTRUCTOR_RIP: usize = 0x1455ad7fe;
const NULL_POOL_CONSTRUCTOR_RESUME_RIP: usize = 0x1455ad870;
const NULL_INDIRECT_RESULT_RIP: usize = 0x14002c899;
const NULL_INDIRECT_RESULT_RESUME_RIP: usize = 0x14002c89c;
const NULL_CALLBACK_CONTEXT_RIP: usize = 0x142221896;
const NULL_CALLBACK_CONTEXT_RESUME_RIP: usize = 0x1422218c0;
const NULL_ENTITY_ENTRY_RIP: usize = 0x142590f1f;
const NULL_ENTITY_ENTRY_RESUME_RIP: usize = 0x142591138;
const NULL_INACTIVE_ENTITY_RIP: usize = 0x14507b2f4;
const NULL_INACTIVE_ENTITY_RESUME_RIP: usize = 0x14507b3b8;
const NULL_SORT_KEY_SORT_START: usize = 0x1425913b0;
const NULL_SORT_KEY_SORT_END: usize = 0x1425919b0;
const NULL_SORT_KEY_FAULT_ADDRESS: usize = 0x98;
const NULL_POST_FRAME_READ_RIP: usize = 0x144e9b54a;
const NULL_POST_FRAME_READ_RESUME_RIP: usize = 0x144e9b5fb;
const NULL_POST_FRAME_READ_FAULT_ADDRESS: usize = 0xc;
const NULL_POST_FRAME_VCALL_RIP: usize = 0x144e9b578;
const NULL_POOL_SLOT_CALLBACK_RIP: usize = 0x1401884fb;
const NULL_POOL_SLOT_CALLBACK_RESUME_RIP: usize = 0x140188501;
const NULL_POOL_SLOT_CALLBACK_TARGET: usize = 0x14555df10;
const INVALID_LOOKUP_OBJECT_RIP: usize = 0x14258bc39;
const INVALID_LOOKUP_OBJECT_RESUME_RIP: usize = 0x14258bdc0;
const INVALID_LOOKUP_OBJECT_VALUE: usize = 0x2486;
const NULL_LOOKUP_VCALL_RIP: usize = 0x14258bc42;
const NULL_LOOKUP_VCALL_RESUME_RIP: usize = 0x14258bc45;
const NULL_LOOKUP_VCALL_FAULT_ADDRESS: usize = 0x28;
const NULL_CALLBACK_VCALL_RIP: usize = 0x142593d59;
const NULL_CALLBACK_VCALL_RESUME_RIP: usize = 0x142593d5f;
const NULL_POOL_MASK_LOAD_RIP: usize = 0x1453890c0;
const NULL_POOL_MASK_LOAD_RESUME_RIP: usize = 0x1453890c3;
const INSTALLED_CRASH_SIGNALS: [c_int; 5] = [
    libc::SIGSEGV,
    libc::SIGILL,
    libc::SIGTRAP,
    libc::SIGUSR2,
    libc::SIGFPE,
];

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

fn write_self(address: usize, input: &[u8]) -> bool {
    let local = libc::iovec {
        iov_base: input.as_ptr().cast_mut().cast(),
        iov_len: input.len(),
    };
    let remote = libc::iovec {
        iov_base: address as *mut c_void,
        iov_len: input.len(),
    };
    // SAFETY: both iovecs point to buffers valid for their declared lengths.
    unsafe {
        libc::syscall(
            libc::SYS_process_vm_writev,
            libc::getpid(),
            &local as *const libc::iovec,
            1usize,
            &remote as *const libc::iovec,
            1usize,
            0usize,
        ) == input.len() as libc::c_long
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

fn recover_known_null_virtual_call(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_OBJECT_VCALL_RIP
        || registers[libc::REG_RCX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_OBJECT_VCALL_RESUME_RIP as libc::greg_t;
    registers[libc::REG_RAX as usize] = 0;
    true
}

fn recover_null_vtable_thunk(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_VTABLE_THUNK_RIP
        || registers[libc::REG_RAX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_VTABLE_THUNK_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_descriptor_type(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_DESCRIPTOR_TYPE_RIP
        || registers[libc::REG_RCX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RAX as usize] = 0;
    registers[libc::REG_RIP as usize] = NULL_DESCRIPTOR_TYPE_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_refcount_release(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_REFCOUNT_RELEASE_RIP
        || registers[libc::REG_RDX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_REFCOUNT_RELEASE_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_refcount_vcall(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_REFCOUNT_VCALL_RIP
        || registers[libc::REG_RAX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_REFCOUNT_VCALL_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_callback_target(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_CALLBACK_TARGET_RIP
        || registers[libc::REG_RCX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_CALLBACK_TARGET_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_release_vtable(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_RELEASE_VTABLE_RIP
        || registers[libc::REG_RAX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_RELEASE_VTABLE_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_optional_vcall(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_OPTIONAL_VCALL_RIP
        || registers[libc::REG_RAX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_OPTIONAL_VCALL_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_task_callback(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_TASK_CALLBACK_RIP
        || registers[libc::REG_RCX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_TASK_CALLBACK_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_refcount_target(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_REFCOUNT_TARGET_RIP
        || registers[libc::REG_RCX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_REFCOUNT_TARGET_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_refcount_vtable(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != 0 {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_REFCOUNT_VTABLE_RIP
        || registers[libc::REG_RAX as usize] != 0
        || registers[libc::REG_RDI as usize] == 0
        || registers[libc::REG_RCX as usize] != registers[libc::REG_RDI as usize]
        || registers[libc::REG_RDX as usize] != 1
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_REFCOUNT_VTABLE_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_pipeline_metadata(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != 0x90 {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_PIPELINE_METADATA_RIP
        || registers[libc::REG_RAX as usize] != 0
        || registers[libc::REG_RSI as usize] != 10
        || registers[libc::REG_RDI as usize] == 0
        || registers[libc::REG_RCX as usize] != registers[libc::REG_RDI as usize]
        || registers[libc::REG_RDX as usize] == 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_PIPELINE_METADATA_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_post_frame_metadata(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != 0x90 {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_POST_FRAME_METADATA_RIP
        || registers[libc::REG_RAX as usize] != 0
        || registers[libc::REG_RCX as usize] == 0
        || registers[libc::REG_RSI as usize] != registers[libc::REG_RCX as usize]
        || registers[libc::REG_RDI as usize] != u32::MAX as libc::greg_t
        || registers[libc::REG_R8 as usize] != u32::MAX as libc::greg_t
        || registers[libc::REG_RDX as usize] == 0
        || registers[libc::REG_R9 as usize] == 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_POST_FRAME_METADATA_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_post_frame_read(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != NULL_POST_FRAME_READ_FAULT_ADDRESS {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_POST_FRAME_READ_RIP
        || registers[libc::REG_RCX as usize] != 0
        || registers[libc::REG_RAX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_POST_FRAME_READ_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_post_frame_vcall(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != 0 {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_POST_FRAME_VCALL_RIP
        || registers[libc::REG_RCX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_POST_FRAME_READ_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_pool_slot_callback(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != 0 {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_POOL_SLOT_CALLBACK_RIP
        || registers[libc::REG_RCX as usize] != 0
        || registers[libc::REG_RDX as usize] as usize != NULL_POOL_SLOT_CALLBACK_TARGET
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_POOL_SLOT_CALLBACK_RESUME_RIP as libc::greg_t;
    true
}

fn recover_invalid_lookup_object(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != INVALID_LOOKUP_OBJECT_VALUE {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != INVALID_LOOKUP_OBJECT_RIP
        || registers[libc::REG_RBX as usize] as usize != INVALID_LOOKUP_OBJECT_VALUE
        || registers[libc::REG_RCX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = INVALID_LOOKUP_OBJECT_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_lookup_vcall(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != NULL_LOOKUP_VCALL_FAULT_ADDRESS {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_LOOKUP_VCALL_RIP
        || registers[libc::REG_RAX as usize] != 0
        || registers[libc::REG_RCX as usize] != registers[libc::REG_RBX as usize]
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_LOOKUP_VCALL_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_callback_vcall(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != 0 {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    let result = registers[libc::REG_RSI as usize] as usize;
    let Some(length_address) = result.checked_add(4) else {
        return false;
    };
    let mut length = [0; 4];
    if registers[libc::REG_RIP as usize] as usize != NULL_CALLBACK_VCALL_RIP
        || !read_self(length_address, &mut length)
        || length != [0; 4]
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_CALLBACK_VCALL_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_pool_mask_load(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != 0 {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_POOL_MASK_LOAD_RIP
        || registers[libc::REG_RDX as usize] != 0
        || registers[libc::REG_RAX as usize] != 0
    {
        return false;
    }
    // The following AND-NOT treats a missing mask table entry as zero; let
    // the existing filter decide whether to skip this iteration.
    registers[libc::REG_RDX as usize] = 0;
    registers[libc::REG_RIP as usize] = NULL_POOL_MASK_LOAD_RESUME_RIP as libc::greg_t;
    true
}

fn recover_invalid_slot_lookup(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != INVALID_SLOT_LOOKUP_RIP
        || registers[libc::REG_RDI as usize] != 0
    {
        return false;
    }
    let rsi = registers[libc::REG_RSI as usize] as usize;
    if rsi >= 0x10000 {
        let Some(address) = rsi.checked_add(0x18) else {
            return false;
        };
        if !write_self(address, &[0u8; 16]) {
            return false;
        }
    }
    registers[libc::REG_RAX as usize] = registers[libc::REG_RSI as usize];
    registers[libc::REG_RIP as usize] = INVALID_SLOT_LOOKUP_RESUME_RIP as libc::greg_t;
    true
}

fn recover_invalid_partition_descriptor(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != INVALID_PARTITION_DESCRIPTOR_RIP
        || registers[libc::REG_RAX as usize] as usize >= 0x10000
    {
        return false;
    }
    registers[libc::REG_RCX as usize] = 0;
    registers[libc::REG_RDX as usize] = 0;
    registers[libc::REG_RIP as usize] = INVALID_PARTITION_DESCRIPTOR_RESUME_RIP as libc::greg_t;
    true
}

fn recover_zero_stride_pool_release(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGFPE {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != ZERO_STRIDE_POOL_RELEASE_RIP
        || registers[libc::REG_R8 as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = ZERO_STRIDE_POOL_RELEASE_RESUME_RIP as libc::greg_t;
    true
}

fn recover_watchdog_trigger(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    if signum != libc::SIGSEGV || fault_address != 0 {
        return false;
    }
    let rip = &mut context.uc_mcontext.gregs[libc::REG_RIP as usize];
    if *rip as usize != WATCHDOG_CRASH_RIP {
        return false;
    }
    *rip = WATCHDOG_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_audio_header(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_AUDIO_HEADER_RIP
        || registers[libc::REG_RDX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_AUDIO_HEADER_RESUME_RIP as libc::greg_t;
    true
}

fn recover_empty_pool(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != EMPTY_POOL_RIP
        || registers[libc::REG_R9 as usize] != 0
    {
        return false;
    }
    let page = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x1000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    registers[libc::REG_RBX as usize] = if page == libc::MAP_FAILED {
        0
    } else {
        page as libc::greg_t
    };
    registers[libc::REG_RIP as usize] = EMPTY_POOL_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_pool_constructor(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_POOL_CONSTRUCTOR_RIP
        || registers[libc::REG_RAX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_POOL_CONSTRUCTOR_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_indirect_result(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_INDIRECT_RESULT_RIP
        || registers[libc::REG_RAX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_INDIRECT_RESULT_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_callback_context(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_CALLBACK_CONTEXT_RIP
        || registers[libc::REG_RDX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_CALLBACK_CONTEXT_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_entity_entry(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_ENTITY_ENTRY_RIP
        || registers[libc::REG_RBX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_ENTITY_ENTRY_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_inactive_entity(signum: c_int, context: &mut ucontext_t) -> bool {
    if signum != libc::SIGSEGV {
        return false;
    }
    let registers = &mut context.uc_mcontext.gregs;
    if registers[libc::REG_RIP as usize] as usize != NULL_INACTIVE_ENTITY_RIP
        || registers[libc::REG_RAX as usize] != 0
    {
        return false;
    }
    registers[libc::REG_RIP as usize] = NULL_INACTIVE_ENTITY_RESUME_RIP as libc::greg_t;
    true
}

fn recover_null_sort_key_instruction(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
    instruction: &[u8; 7],
) -> bool {
    if signum != libc::SIGSEGV || fault_address != NULL_SORT_KEY_FAULT_ADDRESS {
        return false;
    }

    let registers = &mut context.uc_mcontext.gregs;
    let rip = registers[libc::REG_RIP as usize] as usize;
    if !(NULL_SORT_KEY_SORT_START..NULL_SORT_KEY_SORT_END).contains(&rip) {
        return false;
    }

    let rex = instruction[0];
    let opcode = instruction[1];
    let modrm = instruction[2];
    if !(0x48..=0x4f).contains(&rex)
        || rex & 0x08 == 0
        || !matches!(opcode, 0x8b | 0x3b)
        || modrm & 0xc0 != 0x80
        || modrm & 0x07 == 0x04
        || i32::from_le_bytes(instruction[3..7].try_into().unwrap()) != 0x98
    {
        return false;
    }

    let base_register = (modrm & 0x07) | ((rex & 0x01) << 3);
    if registers[gpr_index(base_register)] != 0 {
        return false;
    }

    let operand_register = ((modrm >> 3) & 0x07) | ((rex & 0x04) << 1);
    let operand_index = gpr_index(operand_register);
    if opcode == 0x8b {
        registers[operand_index] = u64::MAX as libc::greg_t;
    } else {
        let lhs = registers[operand_index] as u64;
        let difference = lhs.wrapping_sub(u64::MAX);
        const CF: u64 = 1 << 0;
        const ZF: u64 = 1 << 6;
        const SF: u64 = 1 << 7;
        const OF: u64 = 1 << 11;
        let flags = &mut registers[libc::REG_EFL as usize];
        let mut updated = *flags as u64 & !(CF | ZF | SF | OF);
        if lhs < u64::MAX {
            updated |= CF;
        }
        if lhs == u64::MAX {
            updated |= ZF;
        }
        if difference >> 63 != 0 {
            updated |= SF;
        }
        *flags = updated as libc::greg_t;
    }

    registers[libc::REG_RIP as usize] = rip.wrapping_add(7) as libc::greg_t;
    true
}

fn recover_null_sort_key(
    signum: c_int,
    fault_address: usize,
    context: &mut ucontext_t,
) -> bool {
    let rip = context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
    if signum != libc::SIGSEGV
        || fault_address != NULL_SORT_KEY_FAULT_ADDRESS
        || !(NULL_SORT_KEY_SORT_START..NULL_SORT_KEY_SORT_END).contains(&rip)
    {
        return false;
    }

    let mut instruction = [0; 7];
    if !read_self(rip, &mut instruction) {
        return false;
    }
    recover_null_sort_key_instruction(signum, fault_address, context, &instruction)
}

pub fn install_crash_handler() {
    extern "C" fn crash_handler(signum: c_int, info: *mut siginfo_t, ucontext: *mut c_void) {
        let context = ucontext as *mut ucontext_t;
        let rip0 = unsafe { (*context).uc_mcontext.gregs[libc::REG_RIP as usize] as usize };
        if signum == libc::SIGTRAP {
            return;
        }
        if signum == libc::SIGFPE
            && unsafe { recover_zero_stride_pool_release(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && rip0 == WATCHDOG_CRASH_RIP
            && unsafe {
                recover_watchdog_trigger(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_audio_header(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV && unsafe { recover_empty_pool(signum, &mut *context) } {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_pool_constructor(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_indirect_result(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_invalid_partition_descriptor(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_callback_context(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_null_sort_key(signum, (*info).si_addr() as usize, &mut *context)
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_entity_entry(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_inactive_entity(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_known_null_virtual_call(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_vtable_thunk(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_descriptor_type(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_refcount_release(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_refcount_vcall(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_callback_target(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_release_vtable(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_optional_vcall(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_task_callback(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_null_refcount_target(signum, &mut *context) }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_null_refcount_vtable(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_null_pipeline_metadata(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_null_post_frame_metadata(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_null_post_frame_read(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_null_post_frame_vcall(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_null_pool_slot_callback(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_invalid_lookup_object(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_null_lookup_vcall(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_null_callback_vcall(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe {
                recover_null_pool_mask_load(
                    signum,
                    (*info).si_addr() as usize,
                    &mut *context,
                )
            }
        {
            return;
        }
        if signum == libc::SIGSEGV
            && unsafe { recover_invalid_slot_lookup(signum, &mut *context) }
        {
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
        if signum == libc::SIGFPE {
            let mut instruction = [0; 15];
            let instruction_size = (1..=instruction.len())
                .rev()
                .find(|&size| read_self(rip0, &mut instruction[..size]))
                .unwrap_or(0);
            let si_code = unsafe { (*info).si_code };
            eprintln!(
                "=== REAL FIRST-CHANCE SIGNAL {signum} TID={tid} RIP={rip0:#x} SI_CODE={si_code} RAX={:#x} RBX={:#x} RCX={:#x} RDX={:#x} RSI={:#x} RDI={:#x} R8={:#x} R9={:#x} INSN={:02x?} ===",
                g[libc::REG_RAX as usize],
                g[libc::REG_RBX as usize],
                g[libc::REG_RCX as usize],
                g[libc::REG_RDX as usize],
                g[libc::REG_RSI as usize],
                g[libc::REG_RDI as usize],
                g[libc::REG_R8 as usize],
                g[libc::REG_R9 as usize],
                &instruction[..instruction_size]
            );
            unsafe { libc::_exit(128 + signum) };
        }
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

        for signal in INSTALLED_CRASH_SIGNALS {
            sigaction(signal, &sa, std::ptr::null_mut());
        }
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
    fn installs_sigfpe_for_crash_reporting() {
        assert!(INSTALLED_CRASH_SIGNALS.contains(&libc::SIGFPE));
    }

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

    #[test]
    fn skips_only_the_targeted_null_object_virtual_call() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        let registers = &mut context.uc_mcontext.gregs;
        registers[libc::REG_RIP as usize] = NULL_OBJECT_VCALL_RIP as libc::greg_t;
        registers[libc::REG_RCX as usize] = 0;
        registers[libc::REG_RAX as usize] = 0xfeed;
        assert!(recover_known_null_virtual_call(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_OBJECT_VCALL_RESUME_RIP
        );
        assert_eq!(context.uc_mcontext.gregs[libc::REG_RAX as usize], 0);

        for (signal, rip, rcx) in [
            (libc::SIGILL, NULL_OBJECT_VCALL_RIP, 0),
            (libc::SIGSEGV, NULL_OBJECT_VCALL_RIP + 1, 0),
            (libc::SIGSEGV, NULL_OBJECT_VCALL_RIP, 1),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            assert!(!recover_known_null_virtual_call(signal, &mut context));
        }
    }

    #[test]
    fn skips_only_the_targeted_null_vtable_thunk_dispatch() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_VTABLE_THUNK_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;
        assert!(recover_null_vtable_thunk(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_VTABLE_THUNK_RESUME_RIP
        );

        for (signal, rip, rax) in [
            (libc::SIGSEGV, NULL_VTABLE_THUNK_RIP, 1),
            (libc::SIGSEGV, NULL_VTABLE_THUNK_RIP + 1, 0),
            (libc::SIGILL, NULL_VTABLE_THUNK_RIP, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            assert!(!recover_null_vtable_thunk(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn treats_only_the_targeted_null_descriptor_type_as_zero() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_DESCRIPTOR_TYPE_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0xfeed;

        assert!(recover_null_descriptor_type(libc::SIGSEGV, &mut context));
        assert_eq!(context.uc_mcontext.gregs[libc::REG_RAX as usize], 0);
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_DESCRIPTOR_TYPE_RESUME_RIP
        );

        for (signal, rip, rcx) in [
            (libc::SIGSEGV, NULL_DESCRIPTOR_TYPE_RIP, 1),
            (libc::SIGSEGV, NULL_DESCRIPTOR_TYPE_RIP + 1, 0),
            (libc::SIGILL, NULL_DESCRIPTOR_TYPE_RIP, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0xfeed;
            assert!(!recover_null_descriptor_type(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RAX as usize],
                0xfeed
            );
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_null_refcount_release() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_REFCOUNT_RELEASE_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RDX as usize] = 0;

        assert!(recover_null_refcount_release(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_REFCOUNT_RELEASE_RESUME_RIP
        );

        for (signal, rip, rdx) in [
            (libc::SIGSEGV, NULL_REFCOUNT_RELEASE_RIP, 1),
            (libc::SIGSEGV, NULL_REFCOUNT_RELEASE_RIP + 1, 0),
            (libc::SIGILL, NULL_REFCOUNT_RELEASE_RIP, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RDX as usize] = rdx;
            assert!(!recover_null_refcount_release(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_null_refcount_virtual_call() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_REFCOUNT_VCALL_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;

        assert!(recover_null_refcount_vcall(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_REFCOUNT_VCALL_RESUME_RIP
        );

        for (signal, rip, rax) in [
            (libc::SIGSEGV, NULL_REFCOUNT_VCALL_RIP, 1),
            (libc::SIGSEGV, NULL_REFCOUNT_VCALL_RIP + 1, 0),
            (libc::SIGILL, NULL_REFCOUNT_VCALL_RIP, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            assert!(!recover_null_refcount_vcall(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_null_callback_target_lookup() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_CALLBACK_TARGET_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0;

        assert!(recover_null_callback_target(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_CALLBACK_TARGET_RESUME_RIP
        );

        for (signal, rip, rcx) in [
            (libc::SIGSEGV, NULL_CALLBACK_TARGET_RIP, 1),
            (libc::SIGSEGV, NULL_CALLBACK_TARGET_RIP + 1, 0),
            (libc::SIGILL, NULL_CALLBACK_TARGET_RIP, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            assert!(!recover_null_callback_target(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_null_release_vtable_lookup() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_RELEASE_VTABLE_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;

        assert!(recover_null_release_vtable(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_RELEASE_VTABLE_RESUME_RIP
        );

        for (signal, rip, rax) in [
            (libc::SIGSEGV, NULL_RELEASE_VTABLE_RIP, 1),
            (libc::SIGSEGV, NULL_RELEASE_VTABLE_RIP + 1, 0),
            (libc::SIGILL, NULL_RELEASE_VTABLE_RIP, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            assert!(!recover_null_release_vtable(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_null_optional_virtual_call() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_OPTIONAL_VCALL_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;

        assert!(recover_null_optional_vcall(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_OPTIONAL_VCALL_RESUME_RIP
        );

        for (signal, rip, rax) in [
            (libc::SIGSEGV, NULL_OPTIONAL_VCALL_RIP, 1),
            (libc::SIGSEGV, NULL_OPTIONAL_VCALL_RIP + 1, 0),
            (libc::SIGILL, NULL_OPTIONAL_VCALL_RIP, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            assert!(!recover_null_optional_vcall(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_null_task_callback() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_TASK_CALLBACK_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0;

        assert!(recover_null_task_callback(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_TASK_CALLBACK_RESUME_RIP
        );

        for (signal, rip, rcx) in [
            (libc::SIGSEGV, NULL_TASK_CALLBACK_RIP, 1),
            (libc::SIGSEGV, NULL_TASK_CALLBACK_RIP + 1, 0),
            (libc::SIGILL, NULL_TASK_CALLBACK_RIP, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            assert!(!recover_null_task_callback(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_null_refcount_target() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_REFCOUNT_TARGET_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0;

        assert!(recover_null_refcount_target(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_REFCOUNT_TARGET_RESUME_RIP
        );

        for (signal, rip, rcx) in [
            (libc::SIGSEGV, NULL_REFCOUNT_TARGET_RIP, 1),
            (libc::SIGSEGV, NULL_REFCOUNT_TARGET_RIP + 1, 0),
            (libc::SIGILL, NULL_REFCOUNT_TARGET_RIP, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            assert!(!recover_null_refcount_target(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_null_refcount_vtable_call() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_REFCOUNT_VTABLE_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RDI as usize] = 0x1000;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0x1000;
        context.uc_mcontext.gregs[libc::REG_RDX as usize] = 1;

        assert!(recover_null_refcount_vtable(
            libc::SIGSEGV,
            0,
            &mut context
        ));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_REFCOUNT_VTABLE_RESUME_RIP
        );

        for (signal, fault_address, rip, rax, rdi, rcx, rdx) in [
            (
                libc::SIGSEGV,
                1,
                NULL_REFCOUNT_VTABLE_RIP,
                0,
                0x1000,
                0x1000,
                1,
            ),
            (
                libc::SIGSEGV,
                0,
                NULL_REFCOUNT_VTABLE_RIP + 1,
                0,
                0x1000,
                0x1000,
                1,
            ),
            (
                libc::SIGILL,
                0,
                NULL_REFCOUNT_VTABLE_RIP,
                0,
                0x1000,
                0x1000,
                1,
            ),
            (
                libc::SIGSEGV,
                0,
                NULL_REFCOUNT_VTABLE_RIP,
                1,
                0x1000,
                0x1000,
                1,
            ),
            (
                libc::SIGSEGV,
                0,
                NULL_REFCOUNT_VTABLE_RIP,
                0,
                0,
                0,
                1,
            ),
            (
                libc::SIGSEGV,
                0,
                NULL_REFCOUNT_VTABLE_RIP,
                0,
                0x1000,
                0x2000,
                1,
            ),
            (
                libc::SIGSEGV,
                0,
                NULL_REFCOUNT_VTABLE_RIP,
                0,
                0x1000,
                0x1000,
                2,
            ),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            context.uc_mcontext.gregs[libc::REG_RDI as usize] = rdi;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            context.uc_mcontext.gregs[libc::REG_RDX as usize] = rdx;
            assert!(!recover_null_refcount_vtable(
                signal,
                fault_address,
                &mut context
            ));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_null_pipeline_metadata_read() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_PIPELINE_METADATA_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RSI as usize] = 10;
        context.uc_mcontext.gregs[libc::REG_RDI as usize] = 0x1000;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0x1000;
        context.uc_mcontext.gregs[libc::REG_RDX as usize] = 0x2000;

        assert!(recover_null_pipeline_metadata(
            libc::SIGSEGV,
            0x90,
            &mut context
        ));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_PIPELINE_METADATA_RESUME_RIP
        );

        for (signal, fault_address, rip, rax, rsi, rdi, rcx, rdx) in [
            (
                libc::SIGSEGV,
                0x91,
                NULL_PIPELINE_METADATA_RIP,
                0,
                10,
                0x1000,
                0x1000,
                0x2000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_PIPELINE_METADATA_RIP + 1,
                0,
                10,
                0x1000,
                0x1000,
                0x2000,
            ),
            (
                libc::SIGILL,
                0x90,
                NULL_PIPELINE_METADATA_RIP,
                0,
                10,
                0x1000,
                0x1000,
                0x2000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_PIPELINE_METADATA_RIP,
                1,
                10,
                0x1000,
                0x1000,
                0x2000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_PIPELINE_METADATA_RIP,
                0,
                9,
                0x1000,
                0x1000,
                0x2000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_PIPELINE_METADATA_RIP,
                0,
                10,
                0,
                0,
                0x2000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_PIPELINE_METADATA_RIP,
                0,
                10,
                0x1000,
                0x2001,
                0x2000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_PIPELINE_METADATA_RIP,
                0,
                10,
                0x1000,
                0x1000,
                0,
            ),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            context.uc_mcontext.gregs[libc::REG_RSI as usize] = rsi;
            context.uc_mcontext.gregs[libc::REG_RDI as usize] = rdi;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            context.uc_mcontext.gregs[libc::REG_RDX as usize] = rdx;
            assert!(!recover_null_pipeline_metadata(
                signal,
                fault_address,
                &mut context
            ));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_post_frame_null_metadata_read() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_POST_FRAME_METADATA_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0x1000;
        context.uc_mcontext.gregs[libc::REG_RSI as usize] = 0x1000;
        context.uc_mcontext.gregs[libc::REG_RDI as usize] = u32::MAX as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_R8 as usize] = u32::MAX as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RDX as usize] = 0x2000;
        context.uc_mcontext.gregs[libc::REG_R9 as usize] = 0x3000;

        assert!(recover_null_post_frame_metadata(
            libc::SIGSEGV,
            0x90,
            &mut context
        ));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_POST_FRAME_METADATA_RESUME_RIP
        );

        for (signal, fault_address, rip, rax, rcx, rsi, rdi, r8, rdx, r9) in [
            (
                libc::SIGSEGV,
                0x91,
                NULL_POST_FRAME_METADATA_RIP,
                0,
                0x1000,
                0x1000,
                u32::MAX as libc::greg_t,
                u32::MAX as libc::greg_t,
                0x2000,
                0x3000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_POST_FRAME_METADATA_RIP + 1,
                0,
                0x1000,
                0x1000,
                u32::MAX as libc::greg_t,
                u32::MAX as libc::greg_t,
                0x2000,
                0x3000,
            ),
            (
                libc::SIGILL,
                0x90,
                NULL_POST_FRAME_METADATA_RIP,
                0,
                0x1000,
                0x1000,
                u32::MAX as libc::greg_t,
                u32::MAX as libc::greg_t,
                0x2000,
                0x3000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_POST_FRAME_METADATA_RIP,
                1,
                0x1000,
                0x1000,
                u32::MAX as libc::greg_t,
                u32::MAX as libc::greg_t,
                0x2000,
                0x3000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_POST_FRAME_METADATA_RIP,
                0,
                0,
                0,
                u32::MAX as libc::greg_t,
                u32::MAX as libc::greg_t,
                0x2000,
                0x3000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_POST_FRAME_METADATA_RIP,
                0,
                0x1000,
                0x1001,
                u32::MAX as libc::greg_t,
                u32::MAX as libc::greg_t,
                0x2000,
                0x3000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_POST_FRAME_METADATA_RIP,
                0,
                0x1000,
                0x1000,
                0,
                u32::MAX as libc::greg_t,
                0x2000,
                0x3000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_POST_FRAME_METADATA_RIP,
                0,
                0x1000,
                0x1000,
                u32::MAX as libc::greg_t,
                0,
                0x2000,
                0x3000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_POST_FRAME_METADATA_RIP,
                0,
                0x1000,
                0x1000,
                u32::MAX as libc::greg_t,
                u32::MAX as libc::greg_t,
                0,
                0x3000,
            ),
            (
                libc::SIGSEGV,
                0x90,
                NULL_POST_FRAME_METADATA_RIP,
                0,
                0x1000,
                0x1000,
                u32::MAX as libc::greg_t,
                u32::MAX as libc::greg_t,
                0x2000,
                0,
            ),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            context.uc_mcontext.gregs[libc::REG_RSI as usize] = rsi;
            context.uc_mcontext.gregs[libc::REG_RDI as usize] = rdi;
            context.uc_mcontext.gregs[libc::REG_R8 as usize] = r8;
            context.uc_mcontext.gregs[libc::REG_RDX as usize] = rdx;
            context.uc_mcontext.gregs[libc::REG_R9 as usize] = r9;
            assert!(!recover_null_post_frame_metadata(
                signal,
                fault_address,
                &mut context
            ));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_null_post_frame_object_read() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_POST_FRAME_READ_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;

        assert!(recover_null_post_frame_read(
            libc::SIGSEGV,
            NULL_POST_FRAME_READ_FAULT_ADDRESS,
            &mut context
        ));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_POST_FRAME_READ_RESUME_RIP
        );

        for (signal, fault_address, rip, rcx, rax) in [
            (
                libc::SIGSEGV,
                NULL_POST_FRAME_READ_FAULT_ADDRESS + 1,
                NULL_POST_FRAME_READ_RIP,
                0,
                0,
            ),
            (
                libc::SIGSEGV,
                NULL_POST_FRAME_READ_FAULT_ADDRESS,
                NULL_POST_FRAME_READ_RIP + 1,
                0,
                0,
            ),
            (
                libc::SIGSEGV,
                NULL_POST_FRAME_READ_FAULT_ADDRESS,
                NULL_POST_FRAME_READ_RIP,
                1,
                0,
            ),
            (
                libc::SIGSEGV,
                NULL_POST_FRAME_READ_FAULT_ADDRESS,
                NULL_POST_FRAME_READ_RIP,
                0,
                1,
            ),
            (
                libc::SIGILL,
                NULL_POST_FRAME_READ_FAULT_ADDRESS,
                NULL_POST_FRAME_READ_RIP,
                0,
                0,
            ),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            assert!(!recover_null_post_frame_read(
                signal,
                fault_address,
                &mut context
            ));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_null_pool_mask_entry_read() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_POOL_MASK_LOAD_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RDX as usize] = 0;

        assert!(recover_null_pool_mask_load(libc::SIGSEGV, 0, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_POOL_MASK_LOAD_RESUME_RIP
        );
        assert_eq!(context.uc_mcontext.gregs[libc::REG_RDX as usize], 0);

        for (signal, fault_address, rip, rax, rdx) in [
            (libc::SIGSEGV, 1, NULL_POOL_MASK_LOAD_RIP, 0, 0),
            (libc::SIGSEGV, 0, NULL_POOL_MASK_LOAD_RIP + 1, 0, 0),
            (libc::SIGSEGV, 0, NULL_POOL_MASK_LOAD_RIP, 1, 0),
            (libc::SIGSEGV, 0, NULL_POOL_MASK_LOAD_RIP, 0, 1),
            (libc::SIGILL, 0, NULL_POOL_MASK_LOAD_RIP, 0, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            context.uc_mcontext.gregs[libc::REG_RDX as usize] = rdx;
            assert!(!recover_null_pool_mask_load(
                signal,
                fault_address,
                &mut context
            ));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_null_post_frame_virtual_call() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_POST_FRAME_VCALL_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0;

        assert!(recover_null_post_frame_vcall(libc::SIGSEGV, 0, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_POST_FRAME_READ_RESUME_RIP
        );

        for (signal, fault_address, rip, rcx) in [
            (libc::SIGSEGV, 1, NULL_POST_FRAME_VCALL_RIP, 0),
            (libc::SIGSEGV, 0, NULL_POST_FRAME_VCALL_RIP + 1, 0),
            (libc::SIGSEGV, 0, NULL_POST_FRAME_VCALL_RIP, 1),
            (libc::SIGILL, 0, NULL_POST_FRAME_VCALL_RIP, 0),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            assert!(!recover_null_post_frame_vcall(
                signal,
                fault_address,
                &mut context
            ));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_null_pool_slot_callback() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_POOL_SLOT_CALLBACK_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RDX as usize] =
            NULL_POOL_SLOT_CALLBACK_TARGET as libc::greg_t;

        assert!(recover_null_pool_slot_callback(libc::SIGSEGV, 0, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_POOL_SLOT_CALLBACK_RESUME_RIP
        );

        for (signal, fault_address, rip, rcx, rdx) in [
            (
                libc::SIGSEGV,
                1,
                NULL_POOL_SLOT_CALLBACK_RIP,
                0,
                NULL_POOL_SLOT_CALLBACK_TARGET,
            ),
            (
                libc::SIGSEGV,
                0,
                NULL_POOL_SLOT_CALLBACK_RIP + 1,
                0,
                NULL_POOL_SLOT_CALLBACK_TARGET,
            ),
            (
                libc::SIGSEGV,
                0,
                NULL_POOL_SLOT_CALLBACK_RIP,
                1,
                NULL_POOL_SLOT_CALLBACK_TARGET,
            ),
            (
                libc::SIGSEGV,
                0,
                NULL_POOL_SLOT_CALLBACK_RIP,
                0,
                NULL_POOL_SLOT_CALLBACK_TARGET + 1,
            ),
            (
                libc::SIGILL,
                0,
                NULL_POOL_SLOT_CALLBACK_RIP,
                0,
                NULL_POOL_SLOT_CALLBACK_TARGET,
            ),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            context.uc_mcontext.gregs[libc::REG_RDX as usize] = rdx as libc::greg_t;
            assert!(!recover_null_pool_slot_callback(
                signal,
                fault_address,
                &mut context
            ));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_known_invalid_lookup_object() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            INVALID_LOOKUP_OBJECT_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RBX as usize] =
            INVALID_LOOKUP_OBJECT_VALUE as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0;

        assert!(recover_invalid_lookup_object(
            libc::SIGSEGV,
            INVALID_LOOKUP_OBJECT_VALUE,
            &mut context
        ));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            INVALID_LOOKUP_OBJECT_RESUME_RIP
        );

        for (signal, fault_address, rip, rbx, rcx) in [
            (
                libc::SIGSEGV,
                INVALID_LOOKUP_OBJECT_VALUE + 1,
                INVALID_LOOKUP_OBJECT_RIP,
                INVALID_LOOKUP_OBJECT_VALUE,
                0,
            ),
            (
                libc::SIGSEGV,
                INVALID_LOOKUP_OBJECT_VALUE,
                INVALID_LOOKUP_OBJECT_RIP + 1,
                INVALID_LOOKUP_OBJECT_VALUE,
                0,
            ),
            (
                libc::SIGSEGV,
                INVALID_LOOKUP_OBJECT_VALUE,
                INVALID_LOOKUP_OBJECT_RIP,
                INVALID_LOOKUP_OBJECT_VALUE + 1,
                0,
            ),
            (
                libc::SIGSEGV,
                INVALID_LOOKUP_OBJECT_VALUE,
                INVALID_LOOKUP_OBJECT_RIP,
                INVALID_LOOKUP_OBJECT_VALUE,
                1,
            ),
            (
                libc::SIGILL,
                INVALID_LOOKUP_OBJECT_VALUE,
                INVALID_LOOKUP_OBJECT_RIP,
                INVALID_LOOKUP_OBJECT_VALUE,
                0,
            ),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RBX as usize] = rbx as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx;
            assert!(!recover_invalid_lookup_object(
                signal,
                fault_address,
                &mut context
            ));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_null_lookup_vcall_with_a_null_vtable() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_LOOKUP_VCALL_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RBX as usize] = 0x15060;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0x15060;

        assert!(recover_null_lookup_vcall(
            libc::SIGSEGV,
            NULL_LOOKUP_VCALL_FAULT_ADDRESS,
            &mut context
        ));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_LOOKUP_VCALL_RESUME_RIP
        );

        for (signal, fault_address, rip, rax, rbx, rcx) in [
            (
                libc::SIGSEGV,
                NULL_LOOKUP_VCALL_FAULT_ADDRESS + 1,
                NULL_LOOKUP_VCALL_RIP,
                0,
                0x15060,
                0x15060,
            ),
            (
                libc::SIGSEGV,
                NULL_LOOKUP_VCALL_FAULT_ADDRESS,
                NULL_LOOKUP_VCALL_RIP + 1,
                0,
                0x15060,
                0x15060,
            ),
            (
                libc::SIGSEGV,
                NULL_LOOKUP_VCALL_FAULT_ADDRESS,
                NULL_LOOKUP_VCALL_RIP,
                1,
                0x15060,
                0x15060,
            ),
            (
                libc::SIGSEGV,
                NULL_LOOKUP_VCALL_FAULT_ADDRESS,
                NULL_LOOKUP_VCALL_RIP,
                0,
                0x15060,
                0x15061,
            ),
            (
                libc::SIGILL,
                NULL_LOOKUP_VCALL_FAULT_ADDRESS,
                NULL_LOOKUP_VCALL_RIP,
                0,
                0x15060,
                0x15060,
            ),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RBX as usize] = rbx as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = rcx as libc::greg_t;
            assert!(!recover_null_lookup_vcall(
                signal,
                fault_address,
                &mut context
            ));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_unimplemented_null_callback_vcall() {
        let output = [0x80usize; 1];
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_CALLBACK_VCALL_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RSI as usize] =
            output.as_ptr() as libc::greg_t;

        assert!(recover_null_callback_vcall(libc::SIGSEGV, 0, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_CALLBACK_VCALL_RESUME_RIP
        );

        let output_with_length = [0x1_0000_0080usize; 1];
        for (signal, fault_address, rip) in [
            (libc::SIGSEGV, 1, NULL_CALLBACK_VCALL_RIP),
            (libc::SIGSEGV, 0, NULL_CALLBACK_VCALL_RIP + 1),
            (libc::SIGILL, 0, NULL_CALLBACK_VCALL_RIP),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RSI as usize] =
                output_with_length.as_ptr() as libc::greg_t;
            assert!(!recover_null_callback_vcall(
                signal,
                fault_address,
                &mut context
            ));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_CALLBACK_VCALL_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RSI as usize] =
            output_with_length.as_ptr() as libc::greg_t;
        assert!(!recover_null_callback_vcall(libc::SIGSEGV, 0, &mut context));
    }

    #[test]
    fn recovers_invalid_slot_lookup_only_at_its_fault_site() {
        let mut object = [0u8; 0x30];
        let rsi = object.as_mut_ptr() as usize;
        unsafe {
            object.as_mut_ptr().add(0x18).cast::<u64>().write_unaligned(0xaaaa);
            object.as_mut_ptr().add(0x20).cast::<u64>().write_unaligned(0xbbbb);
        }

        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            INVALID_SLOT_LOOKUP_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RDI as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RSI as usize] = rsi as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0xfeed;

        assert!(recover_invalid_slot_lookup(libc::SIGSEGV, &mut context));
        assert_eq!(
            unsafe {
                object
                    .as_ptr()
                    .add(0x18)
                    .cast::<u64>()
                    .read_unaligned()
            },
            0
        );
        assert_eq!(
            unsafe {
                object
                    .as_ptr()
                    .add(0x20)
                    .cast::<u64>()
                    .read_unaligned()
            },
            0
        );
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RAX as usize],
            rsi as libc::greg_t
        );
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            INVALID_SLOT_LOOKUP_RESUME_RIP
        );

        for (signal, rip, rdi) in [
            (libc::SIGILL, INVALID_SLOT_LOOKUP_RIP, 0),
            (libc::SIGSEGV, INVALID_SLOT_LOOKUP_RIP + 1, 0),
            (libc::SIGSEGV, INVALID_SLOT_LOOKUP_RIP, 1),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RDI as usize] = rdi;
            context.uc_mcontext.gregs[libc::REG_RSI as usize] = rsi as libc::greg_t;
            assert!(!recover_invalid_slot_lookup(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_invalid_partition_descriptor_sentinels() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            INVALID_PARTITION_DESCRIPTOR_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0x2486;
        context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0x1111;
        context.uc_mcontext.gregs[libc::REG_RDX as usize] = 0x2222;

        assert!(recover_invalid_partition_descriptor(
            libc::SIGSEGV,
            &mut context
        ));
        assert_eq!(context.uc_mcontext.gregs[libc::REG_RCX as usize], 0);
        assert_eq!(context.uc_mcontext.gregs[libc::REG_RDX as usize], 0);
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            INVALID_PARTITION_DESCRIPTOR_RESUME_RIP
        );

        for (signal, rip, rax) in [
            (
                libc::SIGSEGV,
                INVALID_PARTITION_DESCRIPTOR_RIP,
                0x10000,
            ),
            (
                libc::SIGSEGV,
                INVALID_PARTITION_DESCRIPTOR_RIP + 1,
                0x2486,
            ),
            (libc::SIGILL, INVALID_PARTITION_DESCRIPTOR_RIP, 0x2486),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RCX as usize] = 0x1111;
            context.uc_mcontext.gregs[libc::REG_RDX as usize] = 0x2222;

            assert!(!recover_invalid_partition_descriptor(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
            assert_eq!(context.uc_mcontext.gregs[libc::REG_RCX as usize], 0x1111);
            assert_eq!(context.uc_mcontext.gregs[libc::REG_RDX as usize], 0x2222);
        }
    }

    #[test]
    fn skips_only_the_zero_stride_pool_release_divide() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            ZERO_STRIDE_POOL_RELEASE_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_R8 as usize] = 0;

        assert!(recover_zero_stride_pool_release(libc::SIGFPE, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            ZERO_STRIDE_POOL_RELEASE_RESUME_RIP
        );

        for (signal, rip, r8) in [
            (
                libc::SIGFPE,
                ZERO_STRIDE_POOL_RELEASE_RIP,
                1,
            ),
            (
                libc::SIGFPE,
                ZERO_STRIDE_POOL_RELEASE_RIP + 1,
                0,
            ),
            (
                libc::SIGSEGV,
                ZERO_STRIDE_POOL_RELEASE_RIP,
                0,
            ),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_R8 as usize] = r8;
            assert!(!recover_zero_stride_pool_release(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_null_write_watchdog_trigger() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            WATCHDOG_CRASH_RIP as libc::greg_t;
        assert!(recover_watchdog_trigger(libc::SIGSEGV, 0, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            WATCHDOG_RESUME_RIP
        );

        for (signal, fault_address, rip) in [
            (libc::SIGILL, 0, WATCHDOG_CRASH_RIP),
            (libc::SIGSEGV, 1, WATCHDOG_CRASH_RIP),
            (libc::SIGSEGV, 0, WATCHDOG_CRASH_RIP + 1),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            assert!(!recover_watchdog_trigger(signal, fault_address, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_null_audio_header_read() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_AUDIO_HEADER_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RDX as usize] = 0;
        assert!(recover_null_audio_header(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_AUDIO_HEADER_RESUME_RIP
        );

        for (signal, rip, rdx) in [
            (libc::SIGILL, NULL_AUDIO_HEADER_RIP, 0),
            (libc::SIGSEGV, NULL_AUDIO_HEADER_RIP + 1, 0),
            (libc::SIGSEGV, NULL_AUDIO_HEADER_RIP, 1),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RDX as usize] = rdx;
            assert!(!recover_null_audio_header(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_empty_pool_next_index_read() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] = EMPTY_POOL_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_R9 as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RBX as usize] = 0xfeed;
        assert!(recover_empty_pool(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            EMPTY_POOL_RESUME_RIP
        );
        let page = context.uc_mcontext.gregs[libc::REG_RBX as usize] as usize;
        assert_ne!(page, 0);
        unsafe {
            assert_eq!((page as *const u8).read_volatile(), 0);
            (page as *mut u8).write_volatile(0x5a);
            assert_eq!((page as *const u8).read_volatile(), 0x5a);
            assert_eq!(libc::munmap(page as *mut c_void, 0x1000), 0);
        }

        for (signal, rip, r9) in [
            (libc::SIGILL, EMPTY_POOL_RIP, 0),
            (libc::SIGSEGV, EMPTY_POOL_RIP + 1, 0),
            (libc::SIGSEGV, EMPTY_POOL_RIP, 1),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_R9 as usize] = r9;
            context.uc_mcontext.gregs[libc::REG_RBX as usize] = 0xfeed;
            assert!(!recover_empty_pool(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RBX as usize],
                0xfeed
            );
        }
    }

    #[test]
    fn skips_only_the_targeted_null_pool_leaf_constructor() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_POOL_CONSTRUCTOR_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;
        assert!(recover_null_pool_constructor(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_POOL_CONSTRUCTOR_RESUME_RIP
        );

        for (signal, rip, rax) in [
            (libc::SIGILL, NULL_POOL_CONSTRUCTOR_RIP, 0),
            (libc::SIGSEGV, NULL_POOL_CONSTRUCTOR_RIP + 1, 0),
            (libc::SIGSEGV, NULL_POOL_CONSTRUCTOR_RIP, 1),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            assert!(!recover_null_pool_constructor(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
            assert_eq!(context.uc_mcontext.gregs[libc::REG_RAX as usize], rax);
        }
    }

    #[test]
    fn skips_only_the_targeted_null_indirect_result_dereference() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_INDIRECT_RESULT_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;
        assert!(recover_null_indirect_result(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_INDIRECT_RESULT_RESUME_RIP
        );
        assert_eq!(context.uc_mcontext.gregs[libc::REG_RAX as usize], 0);

        for (signal, rip, rax) in [
            (libc::SIGILL, NULL_INDIRECT_RESULT_RIP, 0),
            (libc::SIGSEGV, NULL_INDIRECT_RESULT_RIP + 1, 0),
            (libc::SIGSEGV, NULL_INDIRECT_RESULT_RIP, 1),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            assert!(!recover_null_indirect_result(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
            assert_eq!(context.uc_mcontext.gregs[libc::REG_RAX as usize], rax);
        }
    }

    #[test]
    fn skips_only_the_targeted_null_callback_context_read() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_CALLBACK_CONTEXT_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RDX as usize] = 0;
        assert!(recover_null_callback_context(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_CALLBACK_CONTEXT_RESUME_RIP
        );

        for (signal, rip, rdx) in [
            (libc::SIGILL, NULL_CALLBACK_CONTEXT_RIP, 0),
            (libc::SIGSEGV, NULL_CALLBACK_CONTEXT_RIP + 1, 0),
            (libc::SIGSEGV, NULL_CALLBACK_CONTEXT_RIP, 1),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RDX as usize] = rdx;
            assert!(!recover_null_callback_context(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
            assert_eq!(context.uc_mcontext.gregs[libc::REG_RDX as usize], rdx);
        }
    }

    #[test]
    fn treats_null_sort_key_mov_as_the_maximum() {
        let instruction = [0x48, 0x8b, 0x83, 0x98, 0x00, 0x00, 0x00];
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            (NULL_SORT_KEY_SORT_START + 0x422) as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RBX as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0x1234;
        assert!(recover_null_sort_key_instruction(
            libc::SIGSEGV,
            NULL_SORT_KEY_FAULT_ADDRESS,
            &mut context,
            &instruction
        ));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_SORT_KEY_SORT_START + 0x429
        );
        assert_eq!(context.uc_mcontext.gregs[libc::REG_RAX as usize] as u64, u64::MAX);

        let extended = [0x4d, 0x8b, 0x83, 0x98, 0x00, 0x00, 0x00];
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            (NULL_SORT_KEY_SORT_START + 0x400) as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_R11 as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_R8 as usize] = 0x5678;
        assert!(recover_null_sort_key_instruction(
            libc::SIGSEGV,
            NULL_SORT_KEY_FAULT_ADDRESS,
            &mut context,
            &extended
        ));
        assert_eq!(context.uc_mcontext.gregs[libc::REG_R8 as usize] as u64, u64::MAX);
    }

    #[test]
    fn updates_flags_for_null_sort_key_cmp_including_extended_registers() {
        let instruction = [0x48, 0x3b, 0x82, 0x98, 0x00, 0x00, 0x00];
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        let rip = NULL_SORT_KEY_SORT_START + 0x45c;
        context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RDX as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = (u64::MAX - 1) as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_EFL as usize] = (1 << 0 | 1 << 6 | 1 << 11) as _;
        assert!(recover_null_sort_key_instruction(
            libc::SIGSEGV,
            NULL_SORT_KEY_FAULT_ADDRESS,
            &mut context,
            &instruction
        ));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            rip + 7
        );
        let flags = context.uc_mcontext.gregs[libc::REG_EFL as usize] as u64;
        assert_ne!(flags & (1 << 0), 0);
        assert_eq!(flags & (1 << 6), 0);
        assert_ne!(flags & (1 << 7), 0);
        assert_eq!(flags & (1 << 11), 0);

        let extended = [0x4d, 0x3b, 0x83, 0x98, 0x00, 0x00, 0x00];
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            (NULL_SORT_KEY_SORT_START + 0x400) as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_R11 as usize] = 0;
        context.uc_mcontext.gregs[libc::REG_R8 as usize] = u64::MAX as libc::greg_t;
        assert!(recover_null_sort_key_instruction(
            libc::SIGSEGV,
            NULL_SORT_KEY_FAULT_ADDRESS,
            &mut context,
            &extended
        ));
        let flags = context.uc_mcontext.gregs[libc::REG_EFL as usize] as u64;
        assert_eq!(flags & (1 << 0), 0);
        assert_ne!(flags & (1 << 6), 0);
        assert_eq!(flags & (1 << 7), 0);
        assert_eq!(flags & (1 << 11), 0);
    }

    #[test]
    fn ignores_non_matching_null_sort_key_faults() {
        let valid = [0x48, 0x8b, 0x83, 0x98, 0x00, 0x00, 0x00];
        let invalid_instructions = [
            [0x48, 0x89, 0x83, 0x98, 0x00, 0x00, 0x00],
            [0x48, 0x8b, 0x03, 0x98, 0x00, 0x00, 0x00],
            [0x48, 0x8b, 0x83, 0x99, 0x00, 0x00, 0x00],
            [0x48, 0x8b, 0x84, 0x98, 0x00, 0x00, 0x00],
        ];
        for (signal, fault_address, rip, rbx, instruction) in [
            (
                libc::SIGILL,
                NULL_SORT_KEY_FAULT_ADDRESS,
                NULL_SORT_KEY_SORT_START + 0x400,
                0,
                valid,
            ),
            (
                libc::SIGSEGV,
                NULL_SORT_KEY_FAULT_ADDRESS + 1,
                NULL_SORT_KEY_SORT_START + 0x400,
                0,
                valid,
            ),
            (
                libc::SIGSEGV,
                NULL_SORT_KEY_FAULT_ADDRESS,
                NULL_SORT_KEY_SORT_END,
                0,
                valid,
            ),
            (
                libc::SIGSEGV,
                NULL_SORT_KEY_FAULT_ADDRESS,
                NULL_SORT_KEY_SORT_START + 0x400,
                1,
                valid,
            ),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RBX as usize] = rbx;
            assert!(!recover_null_sort_key_instruction(
                signal,
                fault_address,
                &mut context,
                &instruction
            ));
        }
        for instruction in invalid_instructions {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] =
                (NULL_SORT_KEY_SORT_START + 0x400) as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RBX as usize] = 0;
            assert!(!recover_null_sort_key_instruction(
                libc::SIGSEGV,
                NULL_SORT_KEY_FAULT_ADDRESS,
                &mut context,
                &instruction
            ));
        }
    }

    #[test]
    fn skips_only_the_targeted_null_entity_entry() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_ENTITY_ENTRY_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RBX as usize] = 0;
        assert!(recover_null_entity_entry(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_ENTITY_ENTRY_RESUME_RIP
        );
        assert_eq!(context.uc_mcontext.gregs[libc::REG_RBX as usize], 0);

        for (signal, rip, rbx) in [
            (libc::SIGILL, NULL_ENTITY_ENTRY_RIP, 0),
            (libc::SIGSEGV, NULL_ENTITY_ENTRY_RIP + 1, 0),
            (libc::SIGSEGV, NULL_ENTITY_ENTRY_RIP, 1),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RBX as usize] = rbx;
            assert!(!recover_null_entity_entry(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
            assert_eq!(context.uc_mcontext.gregs[libc::REG_RBX as usize], rbx);
        }
    }

    #[test]
    fn skips_only_the_targeted_inactive_entity_record() {
        let mut context: ucontext_t = unsafe { std::mem::zeroed() };
        context.uc_mcontext.gregs[libc::REG_RIP as usize] =
            NULL_INACTIVE_ENTITY_RIP as libc::greg_t;
        context.uc_mcontext.gregs[libc::REG_RAX as usize] = 0;
        assert!(recover_null_inactive_entity(libc::SIGSEGV, &mut context));
        assert_eq!(
            context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
            NULL_INACTIVE_ENTITY_RESUME_RIP
        );
        assert_eq!(context.uc_mcontext.gregs[libc::REG_RAX as usize], 0);

        for (signal, rip, rax) in [
            (libc::SIGILL, NULL_INACTIVE_ENTITY_RIP, 0),
            (libc::SIGSEGV, NULL_INACTIVE_ENTITY_RIP + 1, 0),
            (libc::SIGSEGV, NULL_INACTIVE_ENTITY_RIP, 1),
        ] {
            let mut context: ucontext_t = unsafe { std::mem::zeroed() };
            context.uc_mcontext.gregs[libc::REG_RIP as usize] = rip as libc::greg_t;
            context.uc_mcontext.gregs[libc::REG_RAX as usize] = rax;
            assert!(!recover_null_inactive_entity(signal, &mut context));
            assert_eq!(
                context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                rip
            );
            assert_eq!(context.uc_mcontext.gregs[libc::REG_RAX as usize], rax);
        }
    }
}
