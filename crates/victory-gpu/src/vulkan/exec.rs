use anyhow::{Context, Result};
use ash::vk;

use super::VulkanContext;

impl VulkanContext {
    pub(crate) fn run_one_shot<F>(&self, record: F) -> Result<()>
    where
        F: FnOnce(&ash::Device, vk::CommandBuffer),
    {
        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(self.graphics_family)
            .flags(vk::CommandPoolCreateFlags::TRANSIENT);
        // SAFETY: valid CommandPoolCreateInfo.
        let pool = unsafe { self.device.create_command_pool(&pool_info, None) }
            .context("creating transient command pool")?;

        let alloc_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: allocating 1 primary command buffer from valid pool.
        let cmd = unsafe { self.device.allocate_command_buffers(&alloc_info) }
            .context("allocating command buffer")?[0];

        let begin_info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: beginning newly allocated command buffer.
        unsafe { self.device.begin_command_buffer(cmd, &begin_info) }
            .context("beginning command buffer")?;

        record(&self.device, cmd);

        // SAFETY: ending command buffer recording.
        unsafe { self.device.end_command_buffer(cmd) }.context("ending command buffer")?;

        let fence_info = vk::FenceCreateInfo::default();
        // SAFETY: creating unsignaled fence.
        let fence = unsafe { self.device.create_fence(&fence_info, None) }
            .context("creating fence")?;

        let cmd_bufs = [cmd];
        let submit = vk::SubmitInfo::default().command_buffers(&cmd_bufs);
        // SAFETY: submitting recorded command buffer to graphics_queue with valid fence.
        unsafe { self.device.queue_submit(self.graphics_queue, &[submit], fence) }
            .context("submitting Vulkan command buffer")?;
        // SAFETY: waiting indefinitely for fence completion.
        unsafe { self.device.wait_for_fences(&[fence], true, u64::MAX) }
            .context("waiting for Vulkan fence")?;

        // SAFETY: cleaning up fence and transient command pool.
        unsafe {
            self.device.destroy_fence(fence, None);
            self.device.destroy_command_pool(pool, None);
        }
        Ok(())
    }

    pub(crate) fn copy_buffer_sync(&self, src: vk::Buffer, dst: vk::Buffer, size: u64) -> Result<()> {
        self.run_one_shot(|device, cmd| {
            let region = [vk::BufferCopy::default().size(size)];
            // SAFETY: recording buffer copy inside active command buffer.
            unsafe { device.cmd_copy_buffer(cmd, src, dst, &region) };
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_reads_and_writes_zero_copy_host_ram() {
        let vk = crate::vulkan::context().expect("Vulkan 1.3 context");
        let len = 65536usize;
        // SAFETY: allocating two 64 KiB page-aligned anonymous RAM buffers.
        let src_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        let dst_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(src_ptr, libc::MAP_FAILED);
        assert_ne!(dst_ptr, libc::MAP_FAILED);

        unsafe {
            *(src_ptr as *mut u64) = 0xDEAD_BEEF_CAFE_BABE;
            *(dst_ptr as *mut u64) = 0;
        }

        let src_buf = vk
            .import_host_buffer(src_ptr, len as u64, vk::BufferUsageFlags::TRANSFER_SRC)
            .expect("import src");
        let dst_buf = vk
            .import_host_buffer(dst_ptr, len as u64, vk::BufferUsageFlags::TRANSFER_DST)
            .expect("import dst");

        vk.copy_buffer_sync(src_buf.buffer, dst_buf.buffer, len as u64)
            .expect("GPU DMA copy failed");

        let readback = unsafe { *(dst_ptr as *const u64) };
        eprintln!("RTX 3070 zero-copy DMA readback: {readback:#018x}");
        assert_eq!(readback, 0xDEAD_BEEF_CAFE_BABE);

        vk.destroy_host_buffer(src_buf);
        vk.destroy_host_buffer(dst_buf);
        unsafe {
            libc::munmap(src_ptr, len);
            libc::munmap(dst_ptr, len);
        }
    }
}
