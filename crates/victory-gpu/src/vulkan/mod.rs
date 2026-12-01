use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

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
    pub(crate) graphics_queue_lock: Mutex<()>,
    pub(crate) pipeline_cache: vk::PipelineCache,
    pub(crate) pipeline_cache_lock: Mutex<()>,
    pipeline_cache_path: Option<PathBuf>,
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
        let pipeline_cache_path = PIPELINE_CACHE_DIR
            .get()
            .map(|dir| dir.join("vulkan-pipeline.cache"));
        let pipeline_cache = match create_pipeline_cache(&device, pipeline_cache_path.as_deref()) {
            Ok(cache) => cache,
            Err(error) => {
                unsafe {
                    device.destroy_device(None);
                    instance.destroy_instance(None);
                }
                return Err(error);
            }
        };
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
            graphics_queue_lock: Mutex::new(()),
            pipeline_cache,
            pipeline_cache_lock: Mutex::new(()),
            pipeline_cache_path,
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
        }
        self.persist_pipeline_cache();
        // SAFETY: destroying the cache before its device.
        unsafe {
            self.device
                .destroy_pipeline_cache(self.pipeline_cache, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

static PIPELINE_CACHE_DIR: OnceLock<PathBuf> = OnceLock::new();
static CACHE_TEMP_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) fn set_pipeline_cache_dir(dir: PathBuf) {
    if VK.get().is_some() {
        tracing::warn!(
            directory = %dir.display(),
            "Vulkan pipeline cache configured after device initialization; disk cache will take effect next run"
        );
    }
    if let Err(dir) = PIPELINE_CACHE_DIR.set(dir) {
        if PIPELINE_CACHE_DIR.get() != Some(&dir) {
            tracing::warn!(
                directory = %dir.display(),
                "Vulkan pipeline cache directory was already configured"
            );
        }
    }
}

fn create_pipeline_cache(device: &ash::Device, path: Option<&Path>) -> Result<vk::PipelineCache> {
    let data = match path {
        Some(path) => match std::fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                tracing::warn!(path = %path.display(), error = %error, "reading Vulkan pipeline cache failed; starting empty");
                Vec::new()
            }
        },
        None => Vec::new(),
    };
    let info = vk::PipelineCacheCreateInfo::default().initial_data(&data);
    match unsafe { device.create_pipeline_cache(&info, None) } {
        Ok(cache) => Ok(cache),
        Err(error) if !data.is_empty() => {
            tracing::warn!(
                path = %path.map_or_else(|| "<unknown>".to_owned(), |path| path.display().to_string()),
                error = %error,
                "Vulkan rejected pipeline cache data; starting empty"
            );
            let empty = vk::PipelineCacheCreateInfo::default();
            unsafe { device.create_pipeline_cache(&empty, None) }
                .context("creating empty Vulkan pipeline cache")
        }
        Err(error) => Err(error).context("creating Vulkan pipeline cache"),
    }
}

fn write_pipeline_cache(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().context("pipeline cache path has no parent")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("creating pipeline cache directory {}", parent.display()))?;
    let mut staging = None;
    for _ in 0..128 {
        let id = CACHE_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".vulkan-pipeline-{}-{id}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => {
                staging = Some((temp, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating temporary cache file {}", temp.display()));
            }
        }
    }
    let (temp, mut file) = staging.context("could not create a unique Vulkan cache staging file")?;
    let result = (|| {
        file.write_all(data)
            .with_context(|| format!("writing temporary cache file {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing temporary cache file {}", temp.display()))?;
        drop(file);
        std::fs::rename(&temp, path)
            .with_context(|| format!("publishing Vulkan pipeline cache {}", path.display()))?;
        std::fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .with_context(|| format!("syncing pipeline cache directory {}", parent.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

impl VulkanContext {
    fn persist_pipeline_cache(&self) {
        let Some(path) = self.pipeline_cache_path.as_deref() else {
            return;
        };
        let data = {
            let _guard = self
                .pipeline_cache_lock
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match unsafe { self.device.get_pipeline_cache_data(self.pipeline_cache) } {
                Ok(data) => data,
                Err(error) => {
                    tracing::warn!(error = %error, "reading Vulkan pipeline cache data failed");
                    return;
                }
            }
        };
        if let Err(error) = write_pipeline_cache(path, &data) {
            tracing::warn!(path = %path.display(), error = %error, "saving Vulkan pipeline cache failed");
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

pub(crate) fn save_pipeline_cache() {
    if let Some(vk) = VK.get() {
        vk.persist_pipeline_cache();
    }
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

    #[test]
    fn pipeline_cache_data_round_trips_on_disk() {
        let Ok(vk) = context() else {
            eprintln!("Skipping Vulkan pipeline-cache test: no Vulkan 1.3 device");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vulkan-pipeline.cache");
        let cache = create_pipeline_cache(&vk.device, Some(&path)).unwrap();
        let first = unsafe { vk.device.get_pipeline_cache_data(cache).unwrap() };
        write_pipeline_cache(&path, &first).unwrap();
        let loaded = create_pipeline_cache(&vk.device, Some(&path)).unwrap();
        let second = unsafe { vk.device.get_pipeline_cache_data(loaded).unwrap() };
        assert_eq!(first, second);
        unsafe {
            vk.device.destroy_pipeline_cache(loaded, None);
            vk.device.destroy_pipeline_cache(cache, None);
        }
        std::fs::write(&path, b"invalid Vulkan pipeline cache").unwrap();
        let recovered = create_pipeline_cache(&vk.device, Some(&path)).unwrap();
        assert!(!unsafe { vk.device.get_pipeline_cache_data(recovered).unwrap() }.is_empty());
        unsafe { vk.device.destroy_pipeline_cache(recovered, None) };
    }
}
