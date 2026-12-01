use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use ash::vk;

pub(crate) mod demo_shaders;
pub(crate) mod exec;
pub(crate) mod image;
pub(crate) mod memory;
pub(crate) mod present;
pub(crate) mod shader;

pub(crate) struct VulkanContext {
    pub(crate) entry: ash::Entry,
    pub(crate) instance: ash::Instance,
    pub(crate) physical_device: vk::PhysicalDevice,
    pub(crate) device: ash::Device,
    pub(crate) graphics_queue: vk::Queue,
    pub(crate) graphics_family: u32,
    pub(crate) memory_props: vk::PhysicalDeviceMemoryProperties,
    pub(crate) device_name: String,
    pub(crate) has_external_host_memory: bool,
    pub(crate) has_sampler_anisotropy: bool,
    pub(crate) has_storage_image_write_without_format: bool,
    pub(crate) has_storage_image_read_without_format: bool,
}

impl VulkanContext {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: loading libvulkan.so.1 via ash Entry.
        let entry = unsafe { ash::Entry::load() }.context("loading Vulkan loader")?;
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"TuxIV")
            .application_version(vk::make_api_version(0, 0, 1, 0))
            .engine_name(c"TuxIV")
            .api_version(vk::make_api_version(0, 1, 3, 0));

        // SAFETY: querying available instance extensions.
        let inst_exts =
            unsafe { entry.enumerate_instance_extension_properties(None) }.unwrap_or_default();
        let wanted_inst_exts = [
            ash::khr::surface::NAME,
            ash::khr::wayland_surface::NAME,
            ash::khr::xcb_surface::NAME,
        ];
        let enabled_inst_exts: Vec<*const i8> = wanted_inst_exts
            .iter()
            .filter(|wanted| {
                inst_exts
                    .iter()
                    .any(|ext| ext.extension_name_as_c_str().is_ok_and(|n| n == **wanted))
            })
            .map(|c| c.as_ptr())
            .collect();

        let inst_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&enabled_inst_exts);
        // SAFETY: valid InstanceCreateInfo.
        let instance = unsafe { entry.create_instance(&inst_info, None) }
            .context("creating Vulkan 1.3 instance")?;

        // SAFETY: enumerating physical devices on a valid instance.
        let devices = unsafe { instance.enumerate_physical_devices() }
            .context("enumerating Vulkan physical devices")?;
        if devices.is_empty() {
            bail!("no Vulkan physical devices found");
        }

        let physical_device = devices
            .iter()
            .copied()
            .find(|&pd| {
                // SAFETY: querying properties on a valid physical device.
                let props = unsafe { instance.get_physical_device_properties(pd) };
                props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU
            })
            .unwrap_or_else(|| *devices.first().unwrap());

        // SAFETY: querying properties and extensions on chosen physical device.
        let props = unsafe { instance.get_physical_device_properties(physical_device) };
        let device_name = props
            .device_name_as_c_str()
            .unwrap_or(c"unknown")
            .to_string_lossy()
            .into_owned();
        let memory_props =
            unsafe { instance.get_physical_device_memory_properties(physical_device) };
        let supported_features = unsafe { instance.get_physical_device_features(physical_device) };
        let has_sampler_anisotropy = supported_features.sampler_anisotropy == vk::TRUE;
        let has_storage_image_write_without_format =
            supported_features.shader_storage_image_write_without_format == vk::TRUE;
        let has_storage_image_read_without_format =
            supported_features.shader_storage_image_read_without_format == vk::TRUE;
        let exts = unsafe { instance.enumerate_device_extension_properties(physical_device) }
            .unwrap_or_default();
        let has_external_host_memory = exts.iter().any(|ext| {
            ext.extension_name_as_c_str()
                .is_ok_and(|n| n == ash::ext::external_memory_host::NAME)
        });

        // SAFETY: querying queue families on chosen physical device.
        let families =
            unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
        let graphics_family = families
            .iter()
            .position(|f| {
                f.queue_flags
                    .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
            })
            .unwrap_or(0) as u32;

        let priorities = [1.0_f32];
        let queue_infos = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(graphics_family)
            .queue_priorities(&priorities)];
        let mut enabled_exts: Vec<*const i8> = vec![ash::khr::swapchain::NAME.as_ptr()];
        if has_external_host_memory {
            enabled_exts.push(ash::ext::external_memory_host::NAME.as_ptr());
        }
        let mut features13 = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(true);
        let features = vk::PhysicalDeviceFeatures::default()
            .sampler_anisotropy(has_sampler_anisotropy)
            .shader_storage_image_write_without_format(has_storage_image_write_without_format)
            .shader_storage_image_read_without_format(has_storage_image_read_without_format);
        let dev_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_infos)
            .enabled_extension_names(&enabled_exts)
            .enabled_features(&features)
            .push_next(&mut features13);

        // SAFETY: valid DeviceCreateInfo on chosen physical device.
        let device = unsafe { instance.create_device(physical_device, &dev_info, None) }
            .context("creating Vulkan 1.3 logical device")?;
        // SAFETY: queue 0 was created in `queue_infos`.
        let graphics_queue = unsafe { device.get_device_queue(graphics_family, 0) };

        tracing::info!(
            gpu = %device_name,
            external_host_mem = has_external_host_memory,
            "Vulkan 1.3 device initialized"
        );

        Ok(Self {
            entry,
            instance,
            physical_device,
            device,
            graphics_queue,
            graphics_family,
            memory_props,
            device_name,
            has_external_host_memory,
            has_sampler_anisotropy,
            has_storage_image_write_without_format,
            has_storage_image_read_without_format,
        })
    }
}

impl Drop for VulkanContext {
    fn drop(&mut self) {
        // SAFETY: shutting down Vulkan device and instance on drop.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

static VK: OnceLock<VulkanContext> = OnceLock::new();

pub(crate) fn context() -> Result<&'static VulkanContext> {
    if let Some(vk) = VK.get() {
        return Ok(vk);
    }
    let vk = VulkanContext::new()?;
    let _ = VK.set(vk);
    Ok(VK.get().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_vulkan_device() {
        let Ok(vk) = context() else {
            eprintln!("Skipping Vulkan initialization test: no Vulkan 1.3 device");
            return;
        };
        eprintln!(
            "Vulkan 1.3 initialized on GPU: {} (VK_EXT_external_memory_host={})",
            vk.device_name, vk.has_external_host_memory
        );
        assert!(!vk.device_name.is_empty());
    }
}
