use std::ffi::c_void;

use anyhow::{Context, Result};
use ash::vk;

use super::VulkanContext;

pub(crate) struct HostBuffer {
    pub(crate) buffer: vk::Buffer,
    pub(crate) memory: vk::DeviceMemory,
    pub(crate) size: u64,
    pub(crate) zero_copy: bool,
}

impl VulkanContext {
    pub(crate) fn find_memory_type(
        &self,
        type_bits: u32,
        required: vk::MemoryPropertyFlags,
    ) -> Option<u32> {
        (0..self.memory_props.memory_type_count).find(|&i| {
            (type_bits & (1 << i)) != 0
                && self.memory_props.memory_types[i as usize]
                    .property_flags
                    .contains(required)
        })
    }

    pub(crate) fn import_host_buffer(
        &self,
        host_ptr: *mut c_void,
        size: u64,
        usage: vk::BufferUsageFlags,
    ) -> Result<HostBuffer> {
        let mut ext_buf_info = vk::ExternalMemoryBufferCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT);
        let mut buf_info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        if self.has_external_host_memory {
            buf_info = buf_info.push_next(&mut ext_buf_info);
        }

        // SAFETY: valid BufferCreateInfo.
        let buffer = unsafe { self.device.create_buffer(&buf_info, None) }
            .context("creating VkBuffer")?;
        // SAFETY: querying requirements on valid buffer.
        let reqs = unsafe { self.device.get_buffer_memory_requirements(buffer) };

        if self.has_external_host_memory && (host_ptr as usize).is_multiple_of(4096) && size.is_multiple_of(4096) {
            let ext_mem = ash::ext::external_memory_host::Device::new(&self.instance, &self.device);
            // SAFETY: querying host pointer memory properties on page-aligned pointer.
            let mut hp = vk::MemoryHostPointerPropertiesEXT::default();
            let res = unsafe {
                (ext_mem.fp().get_memory_host_pointer_properties_ext)(
                    self.device.handle(),
                    vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT,
                    host_ptr,
                    &mut hp,
                )
            };
            if res == vk::Result::SUCCESS {
                if let Some(mem_type) = self.find_memory_type(
                    reqs.memory_type_bits & hp.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE,
                ) {
                    let mut import_info = vk::ImportMemoryHostPointerInfoEXT::default()
                        .handle_type(vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT)
                        .host_pointer(host_ptr);
                    let alloc_info = vk::MemoryAllocateInfo::default()
                        .allocation_size(reqs.size)
                        .memory_type_index(mem_type)
                        .push_next(&mut import_info);
                    // SAFETY: importing page-aligned host pointer into Vulkan memory.
                    if let Ok(memory) = unsafe { self.device.allocate_memory(&alloc_info, None) } {
                        // SAFETY: binding imported memory to buffer at offset 0.
                        unsafe { self.device.bind_buffer_memory(buffer, memory, 0) }
                            .context("binding imported host buffer memory")?;
                        return Ok(HostBuffer {
                            buffer,
                            memory,
                            size,
                            zero_copy: true,
                        });
                    }
                }
            }
        }

        let mem_type = self
            .find_memory_type(
                reqs.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .ok_or_else(|| anyhow::anyhow!("no HOST_VISIBLE | HOST_COHERENT memory type"))?;
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type);
        // SAFETY: valid MemoryAllocateInfo.
        let memory = unsafe { self.device.allocate_memory(&alloc_info, None) }
            .context("allocating fallback host buffer memory")?;
        // SAFETY: binding allocated memory to buffer at offset 0.
        unsafe { self.device.bind_buffer_memory(buffer, memory, 0) }
            .context("binding fallback host buffer memory")?;
        if !host_ptr.is_null() && size > 0 {
            // SAFETY: mapping coherent memory and copying initial guest bytes.
            unsafe {
                let dst = self.device.map_memory(memory, 0, size, vk::MemoryMapFlags::empty())?;
                std::ptr::copy_nonoverlapping(host_ptr as *const u8, dst as *mut u8, size as usize);
                self.device.unmap_memory(memory);
            }
        }
        Ok(HostBuffer {
            buffer,
            memory,
            size,
            zero_copy: false,
        })
    }

    pub(crate) fn destroy_host_buffer(&self, buf: HostBuffer) {
        // SAFETY: destroying buffer and freeing its device memory.
        unsafe {
            self.device.destroy_buffer(buf.buffer, None);
            self.device.free_memory(buf.memory, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_host_memory_zero_copy() {
        let vk = crate::vulkan::context().expect("Vulkan 1.3 context");
        let len = 65536usize;
        // SAFETY: allocating a 64 KiB page-aligned anonymous RAM buffer.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        unsafe { *(ptr as *mut u64) = 0xCAFE_BABE_1234_5678 };

        let buf = vk
            .import_host_buffer(
                ptr,
                len as u64,
                vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
            )
            .expect("import_host_buffer failed");
        eprintln!("Imported 64 KiB host RAM into VkBuffer (zero_copy={})", buf.zero_copy);
        assert!(buf.zero_copy, "RTX 3070 should import page-aligned host RAM zero-copy");
        vk.destroy_host_buffer(buf);
        unsafe { libc::munmap(ptr, len) };
    }
}
