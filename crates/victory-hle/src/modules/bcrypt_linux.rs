//! Linux implementation of the subset of Windows CNG used by the CRT.

use std::ffi::c_void;
use std::io::Read;

use crate::{HleExport, HleModule};

const STATUS_SUCCESS: i32 = 0;
const STATUS_INVALID_PARAMETER: i32 = 0xC000_000D_u32 as i32;
const STATUS_NO_MEMORY: i32 = 0xC000_0017_u32 as i32;
const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BB_u32 as i32;
const STATUS_BUFFER_TOO_SMALL: i32 = 0xC000_0023_u32 as i32;
const STATUS_INTERNAL_ERROR: i32 = 0xC000_00E5_u32 as i32;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AlgorithmKind {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
    Md5,
    Rng,
}

#[derive(Clone, Copy)]
struct Algorithm {
    kind: AlgorithmKind,
    digest_len: u32,
    digest: *const c_void,
}

struct Hash {
    ctx: *mut c_void,
    digest_len: u32,
}

#[link(name = "crypto")]
unsafe extern "C" {
    fn EVP_MD_CTX_new() -> *mut c_void;
    fn EVP_MD_CTX_free(ctx: *mut c_void);
    fn EVP_DigestInit_ex(ctx: *mut c_void, digest: *const c_void, engine: *mut c_void) -> i32;
    fn EVP_DigestUpdate(ctx: *mut c_void, data: *const c_void, len: usize) -> i32;
    fn EVP_DigestFinal_ex(ctx: *mut c_void, output: *mut u8, len: *mut u32) -> i32;
    fn EVP_sha1() -> *const c_void;
    fn EVP_sha256() -> *const c_void;
    fn EVP_sha384() -> *const c_void;
    fn EVP_sha512() -> *const c_void;
    fn EVP_md5() -> *const c_void;
}

fn wide_string(ptr: *const u16) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0;
    while unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    Some(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(ptr, len)
    }))
}

fn algorithm(name: &str) -> Option<Algorithm> {
    let (kind, digest_len, digest) = match name.to_ascii_uppercase().as_str() {
        "SHA1" => (AlgorithmKind::Sha1, 20, unsafe { EVP_sha1() }),
        "SHA256" => (AlgorithmKind::Sha256, 32, unsafe { EVP_sha256() }),
        "SHA384" => (AlgorithmKind::Sha384, 48, unsafe { EVP_sha384() }),
        "SHA512" => (AlgorithmKind::Sha512, 64, unsafe { EVP_sha512() }),
        "MD5" => (AlgorithmKind::Md5, 16, unsafe { EVP_md5() }),
        "RNG" => (AlgorithmKind::Rng, 0, std::ptr::null()),
        _ => return None,
    };
    Some(Algorithm {
        kind,
        digest_len,
        digest,
    })
}

fn property_name(ptr: *const u16) -> Option<String> {
    wide_string(ptr)
}

#[allow(non_snake_case, clippy::not_unsafe_ptr_arg_deref)]
pub extern "win64" fn BCryptOpenAlgorithmProvider(
    out: *mut *mut c_void,
    alg_id: *const u16,
    _implementation: *const u16,
    _flags: u32,
) -> i32 {
    if out.is_null() || alg_id.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    unsafe {
        *out = std::ptr::null_mut();
    }
    let Some(name) = wide_string(alg_id) else {
        return STATUS_INVALID_PARAMETER;
    };
    let Some(algorithm) = algorithm(&name) else {
        return STATUS_NOT_SUPPORTED;
    };
    unsafe {
        *out = Box::into_raw(Box::new(algorithm)).cast();
    }
    STATUS_SUCCESS
}

#[allow(non_snake_case, clippy::not_unsafe_ptr_arg_deref)]
pub extern "win64" fn BCryptCloseAlgorithmProvider(handle: *mut c_void, _flags: u32) -> i32 {
    if handle.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    unsafe {
        drop(Box::from_raw(handle.cast::<Algorithm>()));
    }
    STATUS_SUCCESS
}

#[allow(non_snake_case, clippy::not_unsafe_ptr_arg_deref)]
pub extern "win64" fn BCryptGetProperty(
    handle: *mut c_void,
    property: *const u16,
    output: *mut u8,
    output_len: u32,
    result_len: *mut u32,
    _flags: u32,
) -> i32 {
    if handle.is_null() || property.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    let algorithm = unsafe { &*handle.cast::<Algorithm>() };
    let Some(property) = property_name(property) else {
        return STATUS_INVALID_PARAMETER;
    };
    let value = match property.as_str() {
        "ObjectLength" if algorithm.kind != AlgorithmKind::Rng => 256u32,
        "HashDigestLength" if algorithm.kind != AlgorithmKind::Rng => algorithm.digest_len,
        _ => return STATUS_NOT_SUPPORTED,
    };
    let required = std::mem::size_of::<u32>() as u32;
    if !result_len.is_null() {
        unsafe {
            *result_len = required;
        }
    }
    if output.is_null() || output_len < required {
        return STATUS_BUFFER_TOO_SMALL;
    }
    unsafe {
        output.cast::<u32>().write_unaligned(value);
    }
    STATUS_SUCCESS
}

#[allow(non_snake_case, clippy::not_unsafe_ptr_arg_deref)]
pub extern "win64" fn BCryptCreateHash(
    algorithm_handle: *mut c_void,
    out: *mut *mut c_void,
    _object: *mut u8,
    _object_len: u32,
    _secret: *mut u8,
    secret_len: u32,
    _flags: u32,
) -> i32 {
    if algorithm_handle.is_null() || out.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    unsafe {
        *out = std::ptr::null_mut();
    }
    let algorithm = unsafe { &*algorithm_handle.cast::<Algorithm>() };
    if algorithm.kind == AlgorithmKind::Rng || secret_len != 0 {
        return STATUS_NOT_SUPPORTED;
    }
    let ctx = unsafe { EVP_MD_CTX_new() };
    if ctx.is_null() {
        return STATUS_NO_MEMORY;
    }
    if unsafe { EVP_DigestInit_ex(ctx, algorithm.digest, std::ptr::null_mut()) } != 1 {
        unsafe {
            EVP_MD_CTX_free(ctx);
        }
        return STATUS_INTERNAL_ERROR;
    }
    let hash = Box::new(Hash {
        ctx,
        digest_len: algorithm.digest_len,
    });
    unsafe {
        *out = Box::into_raw(hash).cast();
    }
    STATUS_SUCCESS
}

#[allow(non_snake_case, clippy::not_unsafe_ptr_arg_deref)]
pub extern "win64" fn BCryptHashData(
    handle: *mut c_void,
    data: *mut u8,
    data_len: u32,
    _flags: u32,
) -> i32 {
    if handle.is_null() || (data.is_null() && data_len != 0) {
        return STATUS_INVALID_PARAMETER;
    }
    if data_len == 0 {
        return STATUS_SUCCESS;
    }
    let hash = unsafe { &*handle.cast::<Hash>() };
    if unsafe { EVP_DigestUpdate(hash.ctx, data.cast(), data_len as usize) } != 1 {
        return STATUS_INTERNAL_ERROR;
    }
    STATUS_SUCCESS
}

#[allow(non_snake_case, clippy::not_unsafe_ptr_arg_deref)]
pub extern "win64" fn BCryptFinishHash(
    handle: *mut c_void,
    output: *mut u8,
    output_len: u32,
    _flags: u32,
) -> i32 {
    if handle.is_null() || output.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    let hash = unsafe { &*handle.cast::<Hash>() };
    if output_len < hash.digest_len {
        return STATUS_BUFFER_TOO_SMALL;
    }
    let mut actual = 0;
    if unsafe { EVP_DigestFinal_ex(hash.ctx, output, &mut actual) } != 1
        || actual != hash.digest_len
    {
        return STATUS_INTERNAL_ERROR;
    }
    STATUS_SUCCESS
}

#[allow(non_snake_case, clippy::not_unsafe_ptr_arg_deref)]
pub extern "win64" fn BCryptDestroyHash(handle: *mut c_void) -> i32 {
    if handle.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    let hash = unsafe { Box::from_raw(handle.cast::<Hash>()) };
    unsafe {
        EVP_MD_CTX_free(hash.ctx);
    }
    STATUS_SUCCESS
}

#[allow(non_snake_case, clippy::not_unsafe_ptr_arg_deref)]
pub extern "win64" fn BCryptGenRandom(
    algorithm_handle: *mut c_void,
    buffer: *mut u8,
    len: u32,
    flags: u32,
) -> i32 {
    if buffer.is_null() && len != 0 {
        return STATUS_INVALID_PARAMETER;
    }
    if algorithm_handle.is_null() {
        if flags & BCRYPT_USE_SYSTEM_PREFERRED_RNG == 0 {
            return STATUS_INVALID_PARAMETER;
        }
    } else {
        let algorithm = unsafe { &*algorithm_handle.cast::<Algorithm>() };
        if algorithm.kind != AlgorithmKind::Rng {
            return STATUS_INVALID_PARAMETER;
        }
    }
    if len == 0 {
        return STATUS_SUCCESS;
    }
    let target = unsafe { std::slice::from_raw_parts_mut(buffer, len as usize) };
    match std::fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(target)) {
        Ok(()) => STATUS_SUCCESS,
        Err(_) => STATUS_INTERNAL_ERROR,
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "bcrypt_linux",
        dlls: &["bcrypt.dll"],
        exports: vec![
            HleExport {
                name: "BCryptOpenAlgorithmProvider",
                address: BCryptOpenAlgorithmProvider as *const () as usize,
            },
            HleExport {
                name: "BCryptCloseAlgorithmProvider",
                address: BCryptCloseAlgorithmProvider as *const () as usize,
            },
            HleExport {
                name: "BCryptGetProperty",
                address: BCryptGetProperty as *const () as usize,
            },
            HleExport {
                name: "BCryptCreateHash",
                address: BCryptCreateHash as *const () as usize,
            },
            HleExport {
                name: "BCryptHashData",
                address: BCryptHashData as *const () as usize,
            },
            HleExport {
                name: "BCryptFinishHash",
                address: BCryptFinishHash as *const () as usize,
            },
            HleExport {
                name: "BCryptDestroyHash",
                address: BCryptDestroyHash as *const () as usize,
            },
            HleExport {
                name: "BCryptGenRandom",
                address: BCryptGenRandom as *const () as usize,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }

    #[test]
    fn sha256_hash_matches_known_vector_and_random_is_populated() {
        let name = wide("SHA256");
        let mut provider = std::ptr::null_mut();
        assert_eq!(
            BCryptOpenAlgorithmProvider(&mut provider, name.as_ptr(), std::ptr::null(), 0),
            STATUS_SUCCESS
        );
        let mut hash = std::ptr::null_mut();
        assert_eq!(
            BCryptCreateHash(
                provider,
                &mut hash,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                0,
                0
            ),
            STATUS_SUCCESS
        );
        let input = b"abc";
        assert_eq!(
            BCryptHashData(hash, input.as_ptr().cast_mut(), input.len() as u32, 0),
            STATUS_SUCCESS
        );
        let mut digest = [0u8; 32];
        assert_eq!(
            BCryptFinishHash(hash, digest.as_mut_ptr(), digest.len() as u32, 0),
            STATUS_SUCCESS
        );
        assert_eq!(
            digest,
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
        assert_eq!(BCryptDestroyHash(hash), STATUS_SUCCESS);
        assert_eq!(BCryptCloseAlgorithmProvider(provider, 0), STATUS_SUCCESS);

        let mut random = [0u8; 32];
        assert_eq!(
            BCryptGenRandom(
                std::ptr::null_mut(),
                random.as_mut_ptr(),
                random.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG
            ),
            STATUS_SUCCESS
        );
        assert!(random.iter().any(|&byte| byte != 0));
    }
}
