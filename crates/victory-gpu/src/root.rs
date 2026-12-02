//! Root signatures.
//!
//! Serializing goes to the host's `D3D12SerializeRootSignature` (or its
//! versioned form): the description is laid out as on PC, and the blob it
//! returns works as the console's, whose two methods sit in the same slots.
//! The console's own flags (bit 24 and up) are dropped first.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

use crate::object::{
    self, E_INVALIDARG, E_NOTIMPL, HRESULT, Iid, Object, ROOT_SIGNATURE, Table, This, guid,
};
use crate::resource::PAGEABLE_IIDS;

const ROOT_SIGNATURE_IIDS: [Iid; 3] = [
    guid(
        0xc54a6b66,
        0x72df,
        0x4ee8,
        [0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14],
    ),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

const CONSOLE_FLAGS: u32 = 0xff00_0000;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Desc {
    parameter_count: u32,
    parameters: *const c_void,
    sampler_count: u32,
    samplers: *const c_void,
    flags: u32,
}

/// Every version's description starts with the fields of [`Desc`].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VersionedDesc {
    version: u32,
    desc: Desc,
}

type Serialize =
    unsafe extern "win64" fn(*const Desc, u32, *mut *mut c_void, *mut *mut c_void) -> HRESULT;
type SerializeVersioned =
    unsafe extern "win64" fn(*const VersionedDesc, *mut *mut c_void, *mut *mut c_void) -> HRESULT;

/// An export of the host's `d3d12.dll` in System32, looked up once.
fn host_export(cache: &OnceLock<Option<usize>>, name: &CStr) -> Option<usize> {
    *cache.get_or_init(|| {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::LibraryLoader::{
                GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
            };
            let dll: Vec<u16> = "d3d12.dll".encode_utf16().chain([0]).collect();
            // SAFETY: a NUL-terminated name; System32 only.
            let module = unsafe {
                LoadLibraryExW(
                    dll.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if module.is_null() {
                return None;
            }
            // SAFETY: a loaded module and a NUL-terminated name.
            unsafe { GetProcAddress(module, name.as_ptr().cast()) }.map(|f| f as usize)
        }
        #[cfg(not(windows))]
        None
    })
}

/// The host's serializer refused a description the title made for the
/// console's, whose serializer takes it (a flag the host runtime does not
/// know: Windows 10's in-box runtime refuses the directly indexed heap
/// flags, #168). The title then has a failure and no blob, which its code
/// may not check, so the refusal is logged with the host's reason.
fn note_refusal(hr: HRESULT, flags: u32, error: *mut *mut c_void) {
    if hr >= 0 {
        return;
    }
    // SAFETY: `error` is the title's out pointer, nulled before the host's
    // call; the host put its blob there or left it null.
    let blob = (!error.is_null())
        .then(|| unsafe { *error })
        .filter(|b| !b.is_null());
    #[cfg(windows)]
    let why = blob.and_then(|b| {
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        use windows::core::Interface;
        // SAFETY: the host's blob, alive until the title releases it.
        unsafe { ID3DBlob::from_raw_borrowed(&b) }.map(crate::pipeline::host::blob_text)
    });
    #[cfg(not(windows))]
    let why = blob.map(|_| String::new());
    tracing::warn!(
        hr = format_args!("{hr:#x}"),
        flags = format_args!("{flags:#x}"),
        why = why.as_deref().unwrap_or(""),
        "host refused the title's root signature"
    );
}

/// Nulls the title's error out pointer, so a refusal's blob is the host's.
fn clear(error: *mut *mut c_void) {
    if !error.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *error = std::ptr::null_mut() };
    }
}

fn without_console_flags(desc: Desc) -> Desc {
    if desc.flags & CONSOLE_FLAGS != 0 {
        tracing::debug!(
            flags = format_args!("{:#x}", desc.flags),
            "console root signature flags dropped"
        );
    }
    Desc {
        flags: desc.flags & !CONSOLE_FLAGS,
        ..desc
    }
}

/// `d3d12_xs!D3D12SerializeRootSignature`.
pub extern "win64" fn serialize(
    desc: *const Desc,
    version: u32,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let desc = without_console_flags(desc);
    clear(error);
    #[cfg(not(windows))]
    return native::ser(VersionedDesc { version, desc }, blob);
    static FUNCTION: OnceLock<Option<usize>> = OnceLock::new();
    let Some(address) = host_export(&FUNCTION, c"D3D12SerializeRootSignature") else {
        return E_NOTIMPL;
    };
    // SAFETY: the export has this signature; it takes what the title passed.
    let hr =
        unsafe { std::mem::transmute::<usize, Serialize>(address)(&desc, version, blob, error) };
    note_refusal(hr, desc.flags, error);
    hr
}

/// `d3d12_xs!D3D12SerializeVersionedRootSignature`.
pub extern "win64" fn serialize_versioned(
    desc: *const VersionedDesc,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let desc = VersionedDesc {
        desc: without_console_flags(desc.desc),
        ..desc
    };
    clear(error);
    #[cfg(not(windows))]
    return native::ser(desc, blob);
    static FUNCTION: OnceLock<Option<usize>> = OnceLock::new();
    let Some(address) = host_export(&FUNCTION, c"D3D12SerializeVersionedRootSignature") else {
        return E_NOTIMPL;
    };
    // SAFETY: the export has this signature; it takes what the title passed.
    let hr =
        unsafe { std::mem::transmute::<usize, SerializeVersioned>(address)(&desc, blob, error) };
    note_refusal(hr, desc.desc.flags, error);
    hr
}

type Deserialize =
    unsafe extern "win64" fn(*const u8, usize, *const Iid, *mut *mut c_void) -> HRESULT;

/// `d3d12_xs!D3D12CreateRootSignatureDeserializer`: our blobs are the
/// host's serialization, so the host's deserializer reads them, and its
/// object (IUnknown, then the description getter) is laid out as the
/// console's. The title's upscaler asks with the PC interface id.
pub extern "win64" fn create_deserializer(
    blob: *const u8,
    size: usize,
    iid: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    // The host dereferences the interface id without checking it, so a null
    // one is answered here instead of crashing there; an empty blob is
    // malformed and rejected the same way.
    if blob.is_null() || size == 0 || iid.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    #[cfg(not(windows))]
    return native::deser(unsafe { std::slice::from_raw_parts(blob, size) }, iid, out);
    static FUNCTION: OnceLock<Option<usize>> = OnceLock::new();
    let Some(address) = host_export(&FUNCTION, c"D3D12CreateRootSignatureDeserializer") else {
        tracing::warn!("no host d3d12.dll to deserialize root signatures");
        return E_NOTIMPL;
    };
    // SAFETY: the export has this signature; it takes what the title passed.
    unsafe { std::mem::transmute::<usize, Deserialize>(address)(blob, size, iid, out) }
}

#[repr(C)]
struct RootSignature {
    object: Object,
    /// The serialized form, kept for translating pipelines later.
    blob: Vec<u8>,
}

#[cfg(not(windows))]
pub(crate) struct RootRef(This);

#[cfg(not(windows))]
impl RootRef {
    pub(crate) fn retain(this: This) -> Option<Self> {
        if this.is_null() {
            return None;
        }
        object::add_ref(this);
        Some(Self(this))
    }

    pub(crate) fn this(&self) -> This {
        self.0
    }
}

#[cfg(not(windows))]
impl Clone for RootRef {
    fn clone(&self) -> Self {
        object::add_ref(self.0);
        Self(self.0)
    }
}

#[cfg(not(windows))]
impl Drop for RootRef {
    fn drop(&mut self) {
        object::release_interface(self.0);
    }
}

#[cfg(not(windows))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VulkanRootInfo {
    pub(crate) parameters: Vec<VulkanRootParameter>,
    pub(crate) static_samplers: Vec<VulkanStaticSampler>,
    pub(crate) push_constant_dwords: u32,
    pub(crate) flags: u32,
}

#[cfg(not(windows))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VulkanStaticSampler {
    pub(crate) filter: u32,
    pub(crate) address_u: u32,
    pub(crate) address_v: u32,
    pub(crate) address_w: u32,
    pub(crate) mip_lod_bias: u32,
    pub(crate) max_anisotropy: u32,
    pub(crate) comparison_func: u32,
    pub(crate) border_color: u32,
    pub(crate) min_lod: u32,
    pub(crate) max_lod: u32,
    pub(crate) shader_register: u32,
    pub(crate) register_space: u32,
    pub(crate) visibility: u32,
}

#[cfg(not(windows))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VulkanRootParameter {
    pub(crate) kind: VulkanRootParameterKind,
    pub(crate) visibility: u32,
}

#[cfg(not(windows))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VulkanRootParameterKind {
    Table(Vec<VulkanDescriptorRange>),
    Constants {
        shader_register: u32,
        register_space: u32,
        count: u32,
        push_offset_dwords: u32,
    },
    Cbv {
        shader_register: u32,
        register_space: u32,
    },
    Srv {
        shader_register: u32,
        register_space: u32,
    },
    Uav {
        shader_register: u32,
        register_space: u32,
    },
}

#[cfg(not(windows))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VulkanDescriptorRange {
    pub(crate) kind: u32,
    pub(crate) count: u32,
    pub(crate) base_register: u32,
    pub(crate) register_space: u32,
    pub(crate) offset: u32,
}

#[cfg(not(windows))]
pub(crate) fn vulkan_info(this: This) -> anyhow::Result<VulkanRootInfo> {
    anyhow::ensure!(!this.is_null(), "null D3D12 root signature");
    // SAFETY: the title passes a live object created by `create`.
    let root = unsafe { &*this.cast::<RootSignature>() };
    native::vulkan_info(&root.blob)
}

#[cfg(not(windows))]
pub(crate) fn pack_vulkan_constants(
    root: Option<&RootRef>,
    values: &[[u32; 64]; 32],
) -> anyhow::Result<Vec<u32>> {
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    let info = vulkan_info(root.this())?;
    let mut packed = vec![0; info.push_constant_dwords as usize];
    for (index, parameter) in info.parameters.iter().enumerate() {
        let VulkanRootParameterKind::Constants {
            count,
            push_offset_dwords,
            ..
        } = &parameter.kind
        else {
            continue;
        };
        let start = *push_offset_dwords as usize;
        let end = start + *count as usize;
        anyhow::ensure!(
            end <= packed.len(),
            "root-constant range exceeds its layout"
        );
        packed[start..end].copy_from_slice(&values[index][..*count as usize]);
    }
    Ok(packed)
}

/// Device method.
pub(crate) extern "win64" fn create(
    _: This,
    _nodes: u32,
    blob: *const u8,
    size: usize,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if blob.is_null() || size == 0 {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes `size` bytes.
    let blob = unsafe { std::slice::from_raw_parts(blob, size) }.to_vec();
    tracing::debug!(size, "root signature");
    let root = Box::new(RootSignature {
        object: Object::new(&FUNCTIONS),
        blob,
    });
    object::hand_out(ROOT_SIGNATURE, root, iid, &ROOT_SIGNATURE_IIDS, out)
}

extern "win64" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &ROOT_SIGNATURE_IIDS).then_some(this);
    object::answer(ROOT_SIGNATURE, iid, found, out)
}
extern "win64" fn release(this: This) -> u32 {
    object::release_boxed::<RootSignature>(this)
}

/// IUnknown 3, object 4, device child 1.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<ROOT_SIGNATURE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{E_NOINTERFACE, E_POINTER, S_FALSE, S_OK, slot};

    /// An interface we do not implement.
    const OTHER_IID: Iid = guid(0x5a5a_5a5a, 0x5a5a, 0x5a5a, [0x5a; 8]);

    /// The shim hands the blob to the host unchanged; `create` keeps it, so
    /// any bytes serve.
    const BLOB: [u8; 4] = [0x01, 0x02, 0x03, 0x04];

    fn created(iid: &Iid) -> This {
        let mut out = std::ptr::null();
        let hr = create(
            std::ptr::null(),
            0,
            BLOB.as_ptr(),
            BLOB.len(),
            iid,
            &mut out,
        );
        assert_eq!(hr, S_OK);
        assert!(!out.is_null());
        out
    }

    /// The host's structures, field for field (64-bit layout).
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn descriptions_keep_the_pc_layout() {
        assert_eq!(std::mem::size_of::<Desc>(), 40);
        assert_eq!(std::mem::offset_of!(Desc, parameter_count), 0);
        assert_eq!(std::mem::offset_of!(Desc, parameters), 8);
        assert_eq!(std::mem::offset_of!(Desc, sampler_count), 16);
        assert_eq!(std::mem::offset_of!(Desc, samplers), 24);
        assert_eq!(std::mem::offset_of!(Desc, flags), 32);
        assert_eq!(std::mem::size_of::<VersionedDesc>(), 48);
        assert_eq!(std::mem::offset_of!(VersionedDesc, version), 0);
        assert_eq!(std::mem::offset_of!(VersionedDesc, desc), 8);
    }

    #[test]
    fn console_flags_are_dropped_and_the_rest_kept() {
        assert_eq!(CONSOLE_FLAGS, 0xff00_0000);
        let desc = Desc {
            parameter_count: 2,
            parameters: BLOB.as_ptr().cast(),
            sampler_count: 1,
            samplers: BLOB.as_ptr().cast(),
            flags: 0xffff_ffff,
        };
        let plain = without_console_flags(desc);
        assert_eq!(plain.flags, 0x00ff_ffff);
        assert_eq!((plain.parameter_count, plain.sampler_count), (2, 1));
        assert!(std::ptr::eq(plain.parameters, desc.parameters));
        assert!(std::ptr::eq(plain.samplers, desc.samplers));

        let low = Desc {
            flags: 0x00ab_cdef,
            ..desc
        };
        assert_eq!(without_console_flags(low).flags, 0x00ab_cdef);
        let none = Desc { flags: 0, ..desc };
        assert_eq!(without_console_flags(none).flags, 0);
    }

    #[test]
    fn serializers_reject_a_null_description() {
        let mut blob = std::ptr::null_mut();
        let mut error = std::ptr::null_mut();
        assert_eq!(
            serialize(std::ptr::null(), 1, &mut blob, &mut error),
            E_INVALIDARG
        );
        assert_eq!(
            serialize_versioned(std::ptr::null(), &mut blob, &mut error),
            E_INVALIDARG
        );
        assert!(blob.is_null() && error.is_null());
    }

    /// A null `riid` used to be forwarded to the host, which dereferences it
    /// (an access violation in `d3d12.dll`); an empty blob is malformed.
    #[test]
    fn deserializer_creation_rejects_missing_arguments() {
        let iid = ROOT_SIGNATURE_IIDS[0];
        let mut out = std::ptr::null_mut();
        assert_eq!(
            create_deserializer(std::ptr::null(), BLOB.len(), &iid, &mut out),
            E_INVALIDARG
        );
        assert_eq!(
            create_deserializer(BLOB.as_ptr(), BLOB.len(), std::ptr::null(), &mut out),
            E_INVALIDARG
        );
        assert_eq!(
            create_deserializer(BLOB.as_ptr(), 0, &iid, &mut out),
            E_INVALIDARG
        );
        assert_eq!(
            create_deserializer(BLOB.as_ptr(), BLOB.len(), &iid, std::ptr::null_mut()),
            E_INVALIDARG
        );
        assert!(out.is_null());
    }

    #[test]
    fn creating_a_root_signature_checks_its_arguments() {
        let iid = ROOT_SIGNATURE_IIDS[0];
        let mut out = std::ptr::null();
        assert_eq!(
            create(
                std::ptr::null(),
                0,
                std::ptr::null(),
                BLOB.len(),
                &iid,
                &mut out
            ),
            E_INVALIDARG
        );
        assert_eq!(
            create(std::ptr::null(), 0, BLOB.as_ptr(), 0, &iid, &mut out),
            E_INVALIDARG
        );
        assert!(out.is_null());

        // An unknown interface is dropped, and the answer is null.
        assert_eq!(
            create(
                std::ptr::null(),
                0,
                BLOB.as_ptr(),
                BLOB.len(),
                &OTHER_IID,
                &mut out
            ),
            E_NOINTERFACE
        );
        assert!(out.is_null());
        assert_eq!(
            create(
                std::ptr::null(),
                0,
                BLOB.as_ptr(),
                BLOB.len(),
                std::ptr::null(),
                &mut out
            ),
            E_NOINTERFACE
        );
        assert!(out.is_null());

        // Nowhere to write means the title only asked whether creation works.
        assert_eq!(
            create(
                std::ptr::null(),
                0,
                BLOB.as_ptr(),
                BLOB.len(),
                &iid,
                std::ptr::null_mut()
            ),
            S_FALSE
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn native_root_blobs_preserve_constants_and_descriptor_ranges() {
        let mut blob = b"VRS0".to_vec();
        for value in [1u32, 2, 0, 1] {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        let mut constants = [0u32; 8];
        constants[0] = 1;
        constants[2] = 3;
        constants[3] = 2;
        constants[4] = 4;
        constants[6] = 0;
        for value in constants {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        let mut table = [0u32; 8];
        table[0] = 0;
        table[2] = 1;
        table[6] = 5;
        for value in table {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        for value in [0u32, 8, 4, 2, 0] {
            blob.extend_from_slice(&value.to_le_bytes());
        }

        let parsed = native::vulkan_info(&blob).expect("valid native root signature");
        assert_eq!(parsed.push_constant_dwords, 4);
        assert_eq!(parsed.flags, 1);
        assert_eq!(
            parsed.parameters[0].kind,
            VulkanRootParameterKind::Constants {
                shader_register: 3,
                register_space: 2,
                count: 4,
                push_offset_dwords: 0,
            }
        );
        assert_eq!(parsed.parameters[1].visibility, 5);
        assert_eq!(
            parsed.parameters[1].kind,
            VulkanRootParameterKind::Table(vec![VulkanDescriptorRange {
                kind: 0,
                count: 8,
                base_register: 4,
                register_space: 2,
                offset: 0,
            }])
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn versioned_descriptor_tables_parse_consecutive_range1_entries() {
        let mut blob = b"VRS0".to_vec();
        for value in [2u32, 1, 0, 0] {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        let mut table = [0u32; 8];
        table[0] = 0;
        table[2] = 2;
        blob.extend(table.into_iter().flat_map(u32::to_le_bytes));
        for value in [0u32, 3, 4, 5, 0x10, 6, 2, 7, 8, 9, 0x20, 10] {
            blob.extend_from_slice(&value.to_le_bytes());
        }

        let parsed = native::vulkan_info(&blob).expect("two versioned ranges parse");
        let VulkanRootParameterKind::Table(ranges) = &parsed.parameters[0].kind else {
            panic!("root parameter should be a descriptor table");
        };
        assert_eq!(
            ranges,
            &[
                VulkanDescriptorRange {
                    kind: 0,
                    count: 3,
                    base_register: 4,
                    register_space: 5,
                    offset: 6,
                },
                VulkanDescriptorRange {
                    kind: 2,
                    count: 7,
                    base_register: 8,
                    register_space: 9,
                    offset: 10,
                },
            ]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn root_constants_pack_at_their_vulkan_push_constant_offsets() {
        let mut blob = b"VRS0".to_vec();
        for value in [1u32, 2, 0, 0] {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        let mut first = [0u32; 8];
        first[0] = 1;
        first[2] = 0;
        first[3] = 0;
        first[4] = 2;
        blob.extend(first.into_iter().flat_map(u32::to_le_bytes));
        let mut second = [0u32; 8];
        second[0] = 1;
        second[2] = 1;
        second[4] = 1;
        blob.extend(second.into_iter().flat_map(u32::to_le_bytes));

        let mut root = std::ptr::null();
        assert_eq!(
            create(
                std::ptr::null(),
                0,
                blob.as_ptr(),
                blob.len(),
                &ROOT_SIGNATURE_IIDS[0],
                &mut root,
            ),
            S_OK
        );
        let root_ref = RootRef::retain(root).expect("retained root signature");
        let mut values = [[0u32; 64]; 32];
        values[0][0] = 0x1122_3344;
        values[0][1] = 0x5566_7788;
        values[1][0] = 0xaabb_ccdd;
        assert_eq!(
            pack_vulkan_constants(Some(&root_ref), &values).expect("packed root constants"),
            [0x1122_3344, 0x5566_7788, 0xaabb_ccdd]
        );
        drop(root_ref);
        assert_eq!(object::release(root), 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn console_descriptor_range_kinds_are_accepted_when_packing_constants() {
        let mut blob = b"VRS0".to_vec();
        for value in [1u32, 2, 0, 0] {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        let mut table = [0u32; 8];
        table[0] = 0;
        table[2] = 1;
        blob.extend(table.into_iter().flat_map(u32::to_le_bytes));
        let range_kind_offset = blob.len();
        for value in [247u32, 4, 0, 0, 0] {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        let mut constants = [0u32; 8];
        constants[0] = 1;
        constants[4] = 2;
        blob.extend(constants.into_iter().flat_map(u32::to_le_bytes));

        let parsed = native::vulkan_info(&blob).expect("console range kind is accepted");
        let VulkanRootParameterKind::Table(ranges) = &parsed.parameters[0].kind else {
            panic!("first root parameter should be a descriptor table");
        };
        assert_eq!(ranges[0].kind, 247);

        let mut root = std::ptr::null();
        assert_eq!(
            create(
                std::ptr::null(),
                0,
                blob.as_ptr(),
                blob.len(),
                &ROOT_SIGNATURE_IIDS[0],
                &mut root,
            ),
            S_OK
        );
        let root_ref = RootRef::retain(root).expect("retained root signature");
        let mut values = [[0u32; 64]; 32];
        values[1][0] = 0x1234_5678;
        values[1][1] = 0x9abc_def0;
        assert_eq!(
            pack_vulkan_constants(Some(&root_ref), &values).expect("packed root constants"),
            [0x1234_5678, 0x9abc_def0]
        );
        drop(root_ref);
        assert_eq!(object::release(root), 0);

        let mut corrupt = blob;
        corrupt[range_kind_offset..range_kind_offset + 4]
            .copy_from_slice(&256u32.to_le_bytes());
        assert!(native::vulkan_info(&corrupt).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn unbounded_descriptor_ranges_saturate_and_pack_constants() {
        let mut blob = b"VRS0".to_vec();
        for value in [1u32, 2, 0, 0] {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        let mut table = [0u32; 8];
        table[0] = 0;
        table[2] = 1;
        blob.extend(table.into_iter().flat_map(u32::to_le_bytes));
        for value in [0u32, u32::MAX, 0, 0, 7] {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        let mut constants = [0u32; 8];
        constants[0] = 1;
        constants[4] = 2;
        blob.extend(constants.into_iter().flat_map(u32::to_le_bytes));

        let parsed = native::vulkan_info(&blob).expect("unbounded descriptor range is accepted");
        let VulkanRootParameterKind::Table(ranges) = &parsed.parameters[0].kind else {
            panic!("first root parameter should be a descriptor table");
        };
        assert_eq!(ranges[0].count, u32::MAX);
        assert_eq!(ranges[0].offset, 7);

        let mut root = std::ptr::null();
        assert_eq!(
            create(
                std::ptr::null(),
                0,
                blob.as_ptr(),
                blob.len(),
                &ROOT_SIGNATURE_IIDS[0],
                &mut root,
            ),
            S_OK
        );
        let root_ref = RootRef::retain(root).expect("retained root signature");
        let mut values = [[0u32; 64]; 32];
        values[1][0] = 0x1234_5678;
        values[1][1] = 0x9abc_def0;
        assert_eq!(
            pack_vulkan_constants(Some(&root_ref), &values)
                .expect("packing constants with an unbounded range"),
            [0x1234_5678, 0x9abc_def0]
        );
        drop(root_ref);
        assert_eq!(object::release(root), 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn native_root_parser_rejects_truncated_ranges() {
        let mut blob = b"VRS0".to_vec();
        for value in [1u32, 1, 0, 0] {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        let mut table = [0u32; 8];
        table[0] = 0;
        table[2] = 1;
        blob.extend(table.into_iter().flat_map(u32::to_le_bytes));
        assert!(native::vulkan_info(&blob).is_err());
    }

    #[test]
    fn every_known_interface_creates_a_working_object() {
        let root = created(&ROOT_SIGNATURE_IIDS[0]);
        let query = slot::<extern "win64" fn(This, *const Iid, *mut This) -> HRESULT>(root, 0);
        for iid in &ROOT_SIGNATURE_IIDS {
            let mut out = std::ptr::null();
            assert_eq!(query(root, iid, &mut out), S_OK);
            assert!(std::ptr::eq(out, root));
            assert_eq!(object::release(out), 1, "the original reference remains");
        }
        let mut out = std::ptr::null();
        assert_eq!(query(root, &OTHER_IID, &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        assert_eq!(query(root, std::ptr::null(), &mut out), E_NOINTERFACE);
        assert_eq!(
            query(root, &ROOT_SIGNATURE_IIDS[0], std::ptr::null_mut()),
            E_POINTER
        );
        assert_eq!(object::release(root), 0);
    }

    #[test]
    fn the_table_has_the_object_and_device_child_slots() {
        let root = created(&ROOT_SIGNATURE_IIDS[1]);
        // SetPrivateDataInterface is the one object method left out.
        assert_eq!(
            slot::<extern "win64" fn() -> HRESULT>(root, 0x28)(),
            E_NOTIMPL
        );
        assert_eq!(
            slot::<extern "win64" fn(This, *const u16) -> HRESULT>(root, 0x30)(
                root,
                std::ptr::null()
            ),
            S_OK
        );
        // GetDevice: an unknown interface is answered, not dereferenced.
        let mut device = std::ptr::null();
        let get_device =
            slot::<extern "win64" fn(This, *const Iid, *mut This) -> HRESULT>(root, 0x38);
        assert_eq!(
            get_device(root, std::ptr::null(), &mut device),
            E_NOINTERFACE
        );
        assert!(device.is_null());
        assert_eq!(object::release(root), 0);
    }

    /// One 32-bit constant at b0, serialized by the host, then created.
    #[cfg(windows)]
    #[test]
    fn host_serialized_blobs_create_root_signatures() {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_ROOT_CONSTANTS, D3D12_ROOT_PARAMETER, D3D12_ROOT_PARAMETER_0,
            D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, D3D12_SHADER_VISIBILITY_ALL,
        };
        let parameter = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: 1,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let desc = Desc {
            parameter_count: 1,
            parameters: (&raw const parameter).cast(),
            sampler_count: 0,
            samplers: std::ptr::null(),
            flags: 0x0100_0001,
        };
        let (mut blob, mut error) = (std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(serialize(&desc, 1, &mut blob, &mut error), S_OK);
        let blob = blob.cast_const().cast::<Object>();
        let data = slot::<extern "win64" fn(This) -> *const u8>(blob, 0x18)(blob);
        let size = slot::<extern "win64" fn(This) -> usize>(blob, 0x20)(blob);
        assert!(size > 0);
        let null = std::ptr::null();
        let mut root = null;
        assert_eq!(
            create(null, 0, data, size, &ROOT_SIGNATURE_IIDS[0], &mut root),
            S_OK
        );
        assert_eq!(slot::<extern "win64" fn(This) -> u32>(root, 0x10)(root), 0);
        slot::<extern "win64" fn(This) -> u32>(blob, 0x10)(blob);
    }

    /// The host's deserializer reads our blobs back (the upscaler's call).
    #[cfg(windows)]
    #[test]
    fn our_blobs_deserialize_on_the_host() {
        use windows::Win32::Graphics::Direct3D12::ID3D12RootSignatureDeserializer;
        use windows::core::Interface;
        let desc = VersionedDesc {
            version: 1,
            desc: Desc {
                parameter_count: 0,
                parameters: std::ptr::null(),
                sampler_count: 0,
                samplers: std::ptr::null(),
                flags: 1,
            },
        };
        let (mut blob, mut error) = (std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(serialize_versioned(&desc, &mut blob, &mut error), S_OK);
        let blob = blob.cast_const().cast::<Object>();
        let data = slot::<extern "win64" fn(This) -> *const u8>(blob, 0x18)(blob);
        let size = slot::<extern "win64" fn(This) -> usize>(blob, 0x20)(blob);
        let iid: Iid = ID3D12RootSignatureDeserializer::IID.to_u128().to_be_bytes();
        let iid = guid(
            u32::from_be_bytes(iid[0..4].try_into().unwrap()),
            u16::from_be_bytes(iid[4..6].try_into().unwrap()),
            u16::from_be_bytes(iid[6..8].try_into().unwrap()),
            iid[8..16].try_into().unwrap(),
        );
        let mut out = std::ptr::null_mut();
        assert_eq!(create_deserializer(data, size, &iid, &mut out), S_OK);
        // SAFETY: the host handed out this interface.
        let deserializer = unsafe { ID3D12RootSignatureDeserializer::from_raw(out) };
        // SAFETY: valid while the deserializer lives.
        let read = unsafe { &*deserializer.GetRootSignatureDesc() };
        assert_eq!((read.NumParameters, read.Flags.0), (0, 1));
        slot::<extern "win64" fn(This) -> u32>(blob, 0x10)(blob);
    }

    /// A flag the host runtime does not know: the title gets the host's
    /// failure, no blob and the host's reason, as from Windows 10's in-box
    /// runtime for the directly indexed heap flags (#168).
    #[cfg(windows)]
    #[test]
    fn host_refusals_reach_the_title() {
        use crate::object::E_INVALIDARG;
        let desc = VersionedDesc {
            version: 2,
            desc: Desc {
                parameter_count: 0,
                parameters: std::ptr::null(),
                sampler_count: 0,
                samplers: std::ptr::null(),
                flags: 0x0080_0001,
            },
        };
        let mut blob = std::ptr::null_mut();
        let mut error = std::ptr::dangling_mut::<c_void>();
        assert_eq!(
            serialize_versioned(&desc, &mut blob, &mut error),
            E_INVALIDARG
        );
        assert!(blob.is_null());
        assert!(!error.is_null());
        let error = error.cast_const().cast::<Object>();
        let data = slot::<extern "win64" fn(This) -> *const u8>(error, 0x18)(error);
        let size = slot::<extern "win64" fn(This) -> usize>(error, 0x20)(error);
        // SAFETY: the host's blob, `size` bytes.
        let text = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(data, size) });
        assert!(
            text.contains("Unsupported bit-flag set (root signature flags 800001)"),
            "{text}"
        );
        slot::<extern "win64" fn(This) -> u32>(error, 0x10)(error);
    }

    /// Version 1.0 through the versioned entry point, with a console flag.
    #[cfg(windows)]
    #[test]
    fn versioned_descriptions_serialize_on_the_host() {
        let desc = VersionedDesc {
            version: 1,
            desc: Desc {
                parameter_count: 0,
                parameters: std::ptr::null(),
                sampler_count: 0,
                samplers: std::ptr::null(),
                flags: 0x0200_0001,
            },
        };
        let (mut blob, mut error) = (std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(serialize_versioned(&desc, &mut blob, &mut error), S_OK);
        let blob = blob.cast_const().cast::<Object>();
        assert!(slot::<extern "win64" fn(This) -> usize>(blob, 0x20)(blob) > 0);
        slot::<extern "win64" fn(This) -> u32>(blob, 0x10)(blob);
        assert_eq!(
            serialize_versioned(std::ptr::null(), &mut blob.cast_mut().cast(), &mut error),
            E_INVALIDARG
        );
    }

    /// Truncated and nonsense blobs reach the host, which rejects them
    /// without writing an object.
    #[cfg(windows)]
    #[test]
    fn malformed_blobs_are_rejected_by_the_host() {
        use windows::Win32::Graphics::Direct3D12::ID3D12RootSignatureDeserializer;
        use windows::core::Interface;
        let desc = VersionedDesc {
            version: 1,
            desc: Desc {
                parameter_count: 0,
                parameters: std::ptr::null(),
                sampler_count: 0,
                samplers: std::ptr::null(),
                flags: 1,
            },
        };
        let (mut blob, mut error) = (std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(serialize_versioned(&desc, &mut blob, &mut error), S_OK);
        let blob = blob.cast_const().cast::<Object>();
        let data = slot::<extern "win64" fn(This) -> *const u8>(blob, 0x18)(blob);
        let size = slot::<extern "win64" fn(This) -> usize>(blob, 0x20)(blob);
        let iid: Iid = ID3D12RootSignatureDeserializer::IID.to_u128().to_be_bytes();
        let iid = guid(
            u32::from_be_bytes(iid[0..4].try_into().unwrap()),
            u16::from_be_bytes(iid[4..6].try_into().unwrap()),
            u16::from_be_bytes(iid[6..8].try_into().unwrap()),
            iid[8..16].try_into().unwrap(),
        );
        let mut out = std::ptr::null_mut();
        assert_eq!(
            create_deserializer(data, size - 1, &iid, &mut out),
            E_INVALIDARG
        );
        assert!(out.is_null());
        let garbage = [0xffu8; 64];
        assert_eq!(
            create_deserializer(garbage.as_ptr(), garbage.len(), &iid, &mut out),
            E_INVALIDARG
        );
        assert!(out.is_null());
        slot::<extern "win64" fn(This) -> u32>(blob, 0x10)(blob);
    }
}

#[cfg(not(windows))]
pub(super) mod native {
    use super::*;
    use crate::object::S_OK;

    const BLOB_IIDS: [Iid; 2] = [
        guid(
            0x8ba5fb08,
            0x5195,
            0x40e2,
            [0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a, 0x01, 0x02],
        ),
        PAGEABLE_IIDS[2],
    ];
    const V0_IID: Iid = guid(
        0x34ab647b,
        0x3cc8,
        0x46ac,
        [0x84, 0x1b, 0xc0, 0x96, 0x56, 0x45, 0xc0, 0x46],
    );
    const V1_IID: Iid = guid(
        0x7f91ce67,
        0x090c,
        0x4bb7,
        [0xb7, 0x8e, 0xed, 0x8f, 0xf2, 0xe3, 0x1d, 0xa0],
    );

    #[repr(C)]
    struct RootBlob {
        object: Object,
        data: Vec<u8>,
    }
    extern "win64" fn bq(t: This, i: *const Iid, o: *mut This) -> HRESULT {
        object::answer(ROOT_SIGNATURE, i, object::is(i, &BLOB_IIDS).then_some(t), o)
    }
    extern "win64" fn br(t: This) -> u32 {
        object::release_boxed::<RootBlob>(t)
    }
    extern "win64" fn bp(t: This) -> *mut c_void {
        unsafe { (&*(t.cast::<RootBlob>())).data.as_ptr().cast_mut().cast() }
    }
    extern "win64" fn bs(t: This) -> usize {
        unsafe { (&*(t.cast::<RootBlob>())).data.len() }
    }
    static BLOB_FNS: Table<8> = {
        let mut f = object::missing_table::<ROOT_SIGNATURE, 8>();
        f[0] = bq as _;
        f[2] = br as _;
        f[3] = bp as _;
        f[4] = bs as _;
        Table(f)
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RP {
        kind: u32,
        _p: u32,
        pay: [u64; 2],
        vis: u32,
        _p2: u32,
    }

    pub(crate) fn ser(vd: VersionedDesc, blob: *mut *mut c_void) -> HRESULT {
        if blob.is_null() {
            return E_INVALIDARG;
        }
        let mut out = b"VRS0".to_vec();
        for x in [
            vd.version,
            vd.desc.parameter_count,
            vd.desc.sampler_count,
            vd.desc.flags,
        ] {
            out.extend_from_slice(&x.to_le_bytes());
        }
        let (pc, sc, rs) = (
            vd.desc.parameter_count as usize,
            vd.desc.sampler_count as usize,
            if vd.version >= 2 { 24 } else { 20 },
        );
        if pc > 0 && !vd.desc.parameters.is_null() {
            for p in unsafe { std::slice::from_raw_parts(vd.desc.parameters.cast::<RP>(), pc) } {
                out.extend_from_slice(unsafe {
                    std::slice::from_raw_parts((p as *const RP).cast::<u8>(), 32)
                });
                let rc = (p.pay[0] & 0xffff_ffff) as usize;
                if p.kind == 0 && rc > 0 && p.pay[1] != 0 {
                    out.extend_from_slice(unsafe {
                        std::slice::from_raw_parts(p.pay[1] as *const u8, rc * rs)
                    });
                }
            }
        }
        if sc > 0 && !vd.desc.samplers.is_null() {
            out.extend_from_slice(unsafe {
                std::slice::from_raw_parts(vd.desc.samplers.cast::<u8>(), sc * 52)
            });
        }
        unsafe {
            *blob = Box::into_raw(Box::new(RootBlob {
                object: Object::new(&BLOB_FNS),
                data: out,
            }))
            .cast()
        };
        S_OK
    }

    #[repr(C)]
    struct Deser {
        object: Object,
        v0: bool,
        vd: VersionedDesc,
        params: Vec<RP>,
        ranges: Vec<Vec<u8>>,
        samplers: Vec<u8>,
    }
    extern "win64" fn dq(t: This, i: *const Iid, o: *mut This) -> HRESULT {
        object::answer(
            ROOT_SIGNATURE,
            i,
            object::is(i, &[V0_IID, V1_IID, PAGEABLE_IIDS[2]]).then_some(t),
            o,
        )
    }
    extern "win64" fn dr(t: This) -> u32 {
        object::release_boxed::<Deser>(t)
    }
    extern "win64" fn dg(t: This) -> *const c_void {
        let d = unsafe { &*(t.cast::<Deser>()) };
        if d.v0 {
            (&d.vd.desc as *const Desc).cast()
        } else {
            (&d.vd as *const VersionedDesc).cast()
        }
    }
    extern "win64" fn da(t: This, _: u32, o: *mut *const VersionedDesc) -> HRESULT {
        if o.is_null() {
            return E_INVALIDARG;
        }
        unsafe { *o = &(&*(t.cast::<Deser>())).vd };
        S_OK
    }
    static DESER_FNS: Table<8> = {
        let mut f = object::missing_table::<ROOT_SIGNATURE, 8>();
        f[0] = dq as _;
        f[2] = dr as _;
        f[3] = dg as _;
        f[4] = da as _;
        Table(f)
    };

    pub(crate) fn vulkan_info(b: &[u8]) -> anyhow::Result<VulkanRootInfo> {
        anyhow::ensure!(
            b.len() >= 20 && &b[..4] == b"VRS0",
            "unsupported root-signature blob"
        );
        let u32_at = |offset: usize| -> anyhow::Result<u32> {
            let bytes = b
                .get(
                    offset
                        ..offset.checked_add(4).ok_or_else(|| {
                            anyhow::anyhow!("root-signature field offset overflow")
                        })?,
                )
                .ok_or_else(|| anyhow::anyhow!("truncated root-signature field"))?;
            Ok(u32::from_le_bytes(
                bytes.try_into().expect("four-byte range"),
            ))
        };
        let version = u32_at(4)?;
        anyhow::ensure!(
            (1..=2).contains(&version),
            "unsupported root-signature version {version}"
        );
        let parameter_count = u32_at(8)? as usize;
        let sampler_count = u32_at(12)? as usize;
        let flags = u32_at(16)?;
        anyhow::ensure!(
            parameter_count <= 64,
            "root signature has too many parameters"
        );
        anyhow::ensure!(
            sampler_count <= 2048,
            "root signature has too many static samplers"
        );

        let range_stride = if version >= 2 { 24 } else { 20 };
        let mut cursor = 20usize;
        let mut push_constant_dwords = 0u32;
        let mut parameters = Vec::with_capacity(parameter_count);
        for _ in 0..parameter_count {
            let end = cursor
                .checked_add(32)
                .ok_or_else(|| anyhow::anyhow!("root-signature parameter offset overflow"))?;
            let raw = b
                .get(cursor..end)
                .ok_or_else(|| anyhow::anyhow!("truncated root-signature parameter"))?;
            let get = |offset: usize| {
                u32::from_le_bytes(raw[offset..offset + 4].try_into().expect("four-byte field"))
            };
            let kind = get(0);
            let visibility = get(24);
            anyhow::ensure!(
                visibility <= 7,
                "unsupported root parameter visibility {visibility}"
            );
            let shader_register = get(8);
            let register_space = get(12);
            let parameter_kind = match kind {
                0 => {
                    let range_count = shader_register as usize;
                    anyhow::ensure!(
                        range_count <= 4096,
                        "root table has too many descriptor ranges"
                    );
                    cursor = end;
                    let mut ranges = Vec::with_capacity(range_count);
                    let mut table_offset = 0u32;
                    for _ in 0..range_count {
                        let range_end = cursor.checked_add(range_stride).ok_or_else(|| {
                            anyhow::anyhow!("root descriptor-range offset overflow")
                        })?;
                        let range = b
                            .get(cursor..range_end)
                            .ok_or_else(|| anyhow::anyhow!("truncated root descriptor range"))?;
                        let field = |offset: usize| {
                            u32::from_le_bytes(
                                range[offset..offset + 4]
                                    .try_into()
                                    .expect("four-byte range field"),
                            )
                        };
                        let (offset_index, flags_index) =
                            if version >= 2 { (20, 16) } else { (16, 20) };
                        let raw_offset = field(offset_index);
                        let effective_offset = if raw_offset == u32::MAX {
                            table_offset
                        } else {
                            raw_offset
                        };
                        let descriptor_range = VulkanDescriptorRange {
                            kind: field(0),
                            count: field(4),
                            base_register: field(8),
                            register_space: field(12),
                            offset: effective_offset,
                        };
                        anyhow::ensure!(
                            descriptor_range.kind <= 255,
                            "unsupported descriptor range kind {}",
                            descriptor_range.kind
                        );
                        let _range_flags = (version >= 2).then(|| field(flags_index));
                        table_offset = effective_offset.saturating_add(descriptor_range.count);
                        ranges.push(descriptor_range);
                        cursor = range_end;
                    }
                    VulkanRootParameterKind::Table(ranges)
                }
                1 => {
                    let count = u32_at(cursor + 16)?;
                    anyhow::ensure!(count <= 64, "root parameter has too many 32-bit constants");
                    let push_offset_dwords = push_constant_dwords;
                    push_constant_dwords = push_constant_dwords
                        .checked_add(count)
                        .ok_or_else(|| anyhow::anyhow!("root constants size overflow"))?;
                    anyhow::ensure!(
                        push_constant_dwords <= 64,
                        "root signature exceeds D3D12's 64-dword constant limit"
                    );
                    cursor = end;
                    VulkanRootParameterKind::Constants {
                        shader_register,
                        register_space,
                        count,
                        push_offset_dwords,
                    }
                }
                2 => {
                    cursor = end;
                    VulkanRootParameterKind::Cbv {
                        shader_register,
                        register_space,
                    }
                }
                3 => {
                    cursor = end;
                    VulkanRootParameterKind::Srv {
                        shader_register,
                        register_space,
                    }
                }
                4 => {
                    cursor = end;
                    VulkanRootParameterKind::Uav {
                        shader_register,
                        register_space,
                    }
                }
                other => anyhow::bail!("unsupported root parameter kind {other}"),
            };
            parameters.push(VulkanRootParameter {
                kind: parameter_kind,
                visibility,
            });
        }
        let sampler_bytes = sampler_count
            .checked_mul(52)
            .ok_or_else(|| anyhow::anyhow!("static sampler size overflow"))?;
        anyhow::ensure!(
            cursor
                .checked_add(sampler_bytes)
                .is_some_and(|end| end <= b.len()),
            "truncated static samplers in root signature"
        );
        let mut static_samplers = Vec::with_capacity(sampler_count);
        for sampler in b[cursor..cursor + sampler_bytes].chunks_exact(52) {
            let word = |index: usize| {
                u32::from_le_bytes(
                    sampler[index * 4..index * 4 + 4]
                        .try_into()
                        .expect("four-byte static sampler field"),
                )
            };
            static_samplers.push(VulkanStaticSampler {
                filter: word(0),
                address_u: word(1),
                address_v: word(2),
                address_w: word(3),
                mip_lod_bias: word(4),
                max_anisotropy: word(5),
                comparison_func: word(6),
                border_color: word(7),
                min_lod: word(8),
                max_lod: word(9),
                shader_register: word(10),
                register_space: word(11),
                visibility: word(12),
            });
        }
        Ok(VulkanRootInfo {
            parameters,
            static_samplers,
            push_constant_dwords,
            flags,
        })
    }

    pub(crate) fn deser(b: &[u8], iid: *const Iid, out: *mut *mut c_void) -> HRESULT {
        if b.len() < 20 || &b[0..4] != b"VRS0" {
            return E_INVALIDARG;
        }
        let u = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let (ver, pc, sc, flags) = (u(4), u(8) as usize, u(12) as usize, u(16));
        let (rs, mut cur, mut params, mut ranges) = (
            if ver >= 2 { 32 } else { 24 },
            20,
            Vec::with_capacity(pc),
            Vec::new(),
        );
        for _ in 0..pc {
            if cur + 32 > b.len() {
                return E_INVALIDARG;
            }
            let mut rp: RP = unsafe { std::ptr::read_unaligned(b.as_ptr().add(cur).cast()) };
            cur += 32;
            if rp.kind == 0 {
                let len = (rp.pay[0] & 0xffff_ffff) as usize * rs;
                if cur + len > b.len() {
                    return E_INVALIDARG;
                }
                let rv = b[cur..cur + len].to_vec();
                cur += len;
                rp.pay[1] = if rv.is_empty() { 0 } else { rv.as_ptr() as u64 };
                ranges.push(rv);
            }
            params.push(rp);
        }
        if cur + sc * 52 > b.len() {
            return E_INVALIDARG;
        }
        let samplers = b[cur..cur + sc * 52].to_vec();
        let d = Box::new(Deser {
            object: Object::new(&DESER_FNS),
            v0: unsafe { *iid } == V0_IID,
            vd: VersionedDesc {
                version: ver,
                desc: Desc {
                    parameter_count: pc as u32,
                    parameters: if params.is_empty() {
                        std::ptr::null()
                    } else {
                        params.as_ptr().cast()
                    },
                    sampler_count: sc as u32,
                    samplers: if samplers.is_empty() {
                        std::ptr::null()
                    } else {
                        samplers.as_ptr().cast()
                    },
                    flags,
                },
            },
            params,
            ranges,
            samplers,
        });
        unsafe { *out = Box::into_raw(d).cast() };
        S_OK
    }
}
