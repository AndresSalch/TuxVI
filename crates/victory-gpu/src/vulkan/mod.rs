use std::sync::mpsc::SyncSender;

use ash::vk;

pub(crate) mod shader;
pub(crate) mod memory;
pub(crate) mod exec;
pub(crate) mod present;

static VK: OnceLock<VulkanContext> = OnceLock::new();

pub(crate) fn context() -> Result<&'static VulkanContext> {
    if let Some(vk) = VK.get() {
        return Ok(vk);
    }
    let vk = VulkanContext::new()?;
    let _ = VK.set(vk);
    Ok(VK.get().unwrap())
}

pub(crate) fn present_rgba(width: u32, height: u32, rgba: &[u8]) {
    present::present_rgba(width, height, rgba);
}
