use ash::vk;
use ash::{Entry, Instance, PhysicalDevice, Device, Queue, PhysicalDeviceFeatures2, PhysicalDeviceVulkan13Features};
use ash::extensions::ext::external_memory_host;
use once_cell::sync::OnceLock;
use std::sync::Arc;

pub(crate) struct VulkanContext {
    device_name: String,
    has_external_host_memory: bool,
    entry: Entry,
    instance: Instance,
    physical_device: PhysicalDevice,
    device: Device,
    graphics_queue: Queue,
    graphics_family: u32,
    memory_props: vk::PhysicalDeviceMemoryProperties,
}

impl VulkanContext {
    pub(crate) fn context() -> anyhow::Result<&'static VulkanContext> {
        static CONTEXT: OnceLock<VulkanContext> = OnceLock::new();
        CONTEXT.get_or_init(|| VulkanContext::new())
    }

    fn new() -> anyhow::Result<VulkanContext> {
        let entry = Entry::load()?;
        let app_info = vk::ApplicationInfo::builder()
            .application_name("victory-gpu")
            .application_version(vk::make_api_version(0, 1, 0, 0))
            .engine_name("No Engine")
            .engine_version(vk::make_api_version(0, 1, 0, 0))
            .api_version(vk::make_api_version(0, 1, 3, 0))
            .build();

        let create_info = vk::InstanceCreateInfo::builder()
            .application_info(&app_info)
            .enabled_extensions(&[external_memory_host::NAME])
            .build();

        let instance = entry.create_instance(&create_info, None)?;

        let physical_devices = instance.enumerate_physical_devices()?;
        let physical_device = physical_devices
            .iter()
            .find(|&pd| {
                let props = instance.get_physical_device_properties(*pd);
                props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU || props.device_type == vk::PhysicalDeviceType::INTEGRATED_GPU
            })
            .unwrap_or_else(|| physical_devices[0]);

        let queue_family_index = instance
            .get_physical_device_queue_family_properties(physical_device)
            .iter()
            .enumerate()
            .find(|&(_, qf)| qf.queue_flags.contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE))
            .map(|(i, _)| i as u32)
            .unwrap();

        let queue_create_info = vk::DeviceQueueCreateInfo::builder()
            .queue_family_index(queue_family_index)
            .queues(&[1.0])
            .build();

        let mut features13 = PhysicalDeviceVulkan13Features::default();
        features13.dynamic_rendering = true;
        features13.synchronization2 = true;

        let device_create_info = vk::DeviceCreateInfo::builder()
            .queue_create_infos(&[queue_create_info])
            .enabled_features(&PhysicalDeviceFeatures2::builder().features(features13).build())
            .build();

        let device = instance.create_device(physical_device, &device_create_info, None)?;

        let device_name = instance.get_physical_device_properties(physical_device).device_name.to_string_lossy().into_owned();
        let has_external_host_memory = instance
            .enumerate_device_extension_properties(physical_device, None)?
            .iter()
            .any(|ep| ep.extension_name == external_memory_host::NAME);

        let graphics_queue = device.get_device_queue(queue_family_index, 0);
        let memory_props = instance.get_physical_device_memory_properties(physical_device);

        Ok(VulkanContext {
            device_name,
            has_external_host_memory,
            entry,
            instance,
            physical_device,
            device,
            graphics_queue,
            graphics_family: queue_family_index,
            memory_props,
        })
    }
}

impl Drop for VulkanContext {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_vulkan_device() -> anyhow::Result<()> {
        let vk = VulkanContext::context()?;
        println!("Device Name: {}", vk.device_name);
        println!("Has External Host Memory: {}", vk.has_external_host_memory);
        Ok(())
    }
}
