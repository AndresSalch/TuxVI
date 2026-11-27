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
}

impl VulkanContext {
    pub(crate) fn new() -> Result<Self> {
        let entry = ash::Entry::new()?;
        let instance = entry.create_instance(
            &vk::InstanceCreateInfo::builder()
                .application_info(&vk::ApplicationInfo::builder()
                    .application_name("victory-gpu")
                    .application_version(vk::make_version(1, 0, 0))
                    .engine_name("None")
                    .engine_version(vk::make_version(1, 0, 0))
                    .api_version(vk::API_VERSION_1_0)
                    .build())
                .enabled_extensions(
                    unsafe { entry.enumerate_instance_extension_properties(None) }
                        .unwrap_or_default()
                        .iter()
                        .filter(|ext| {
                            matches!(
                                ext.extension_name.as_ptr() as *const i8,
                                ash::khr::surface::NAME
                                    | ash::khr::wayland_surface::NAME
                                    | ash::khr::xcb_surface::NAME
                            )
                        })
                        .map(|ext| ext.extension_name.as_ptr())
                        .collect::<Vec<_>>(),
                )
                .build(),
            None,
        )?;
        let physical_device = instance
            .enumerate_physical_devices()?
            .into_iter()
            .find(|&dev| {
                let props = instance.get_physical_device_properties(dev);
                props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU
            })
            .unwrap();
        let device = instance.create_device(
            physical_device,
            &vk::DeviceCreateInfo::builder()
                .enabled_extensions(vec![ash::khr::swapchain::NAME.as_ptr()])
                .build(),
            None,
        )?;
        let graphics_queue = device.get_device_queue(0, 0);
        let graphics_family = 0;
        let memory_props = instance.get_physical_device_memory_properties(physical_device);
        let device_name = instance.get_physical_device_properties(physical_device).device_name;
        let has_external_host_memory = false;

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
        })
    }
}
