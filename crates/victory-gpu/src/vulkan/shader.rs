use anyhow::{Context, Result};
use ash::vk;

use super::VulkanContext;

pub(crate) struct ComputePipeline {
    pub(crate) set_layout: vk::DescriptorSetLayout,
    pub(crate) layout: vk::PipelineLayout,
    pub(crate) pipeline: vk::Pipeline,
}

impl VulkanContext {
    pub(crate) fn create_compute_pipeline(
        &self,
        spirv: &[u32],
        storage_buffers: u32,
    ) -> Result<ComputePipeline> {
        let mod_info = vk::ShaderModuleCreateInfo::default().code(spirv);
        // SAFETY: valid SPIR-V slice.
        let module = unsafe { self.device.create_shader_module(&mod_info, None) }
            .context("creating Vulkan compute VkShaderModule")?;

        let bindings: Vec<vk::DescriptorSetLayoutBinding> = (0..storage_buffers)
            .map(|binding| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(binding)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        let set_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: valid DescriptorSetLayoutCreateInfo.
        let set_layout = unsafe { self.device.create_descriptor_set_layout(&set_info, None) }
            .context("creating compute descriptor set layout")?;

        let set_layouts = [set_layout];
        let layout_info = vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
        // SAFETY: valid PipelineLayoutCreateInfo.
        let layout = unsafe { self.device.create_pipeline_layout(&layout_info, None) }
            .context("creating compute pipeline layout")?;

        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"main");
        let pipe_info = vk::ComputePipelineCreateInfo::default()
            .stage(stage)
            .layout(layout);
        // SAFETY: valid ComputePipelineCreateInfo.
        let pipelines = unsafe {
            self.device
                .create_compute_pipelines(vk::PipelineCache::null(), &[pipe_info], None)
        }
        .map_err(|(_, e)| e)
        .context("creating Vulkan compute pipeline")?;

        // SAFETY: shader module is no longer needed after pipeline creation.
        unsafe { self.device.destroy_shader_module(module, None) };

        Ok(ComputePipeline {
            set_layout,
            layout,
            pipeline: pipelines.into_iter().next().unwrap(),
        })
    }

    pub(crate) fn destroy_compute_pipeline(&self, p: ComputePipeline) {
        // SAFETY: destroying pipeline, layout, and descriptor set layout.
        unsafe {
            self.device.destroy_pipeline(p.pipeline, None);
            self.device.destroy_pipeline_layout(p.layout, None);
            self.device.destroy_descriptor_set_layout(p.set_layout, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOOP_COMPUTE_SPIRV: &[u32] = &[
        0x07230203, 0x00010000, 0x00080001, 0x00000006, 0x00000000,
        0x00020011, 0x00000001,
        0x0003000e, 0x00000000, 0x00000001,
        0x0005000f, 0x00000005, 0x00000004, 0x6e69616d, 0x00000000,
        0x00060010, 0x00000004, 0x00000011, 0x00000001, 0x00000001, 0x00000001,
        0x00020013, 0x00000002,
        0x00030021, 0x00000003, 0x00000002,
        0x00050036, 0x00000002, 0x00000004, 0x00000000, 0x00000003,
        0x000200f8, 0x00000005,
        0x000100fd,
        0x00010038,
    ];

    #[test]
    fn compiles_spirv_compute_pipeline_on_rtx3070() {
        let vk = crate::vulkan::context().expect("Vulkan 1.3 context");
        let pipe = vk
            .create_compute_pipeline(NOOP_COMPUTE_SPIRV, 0)
            .expect("create_compute_pipeline failed");
        eprintln!("RTX 3070 compiled SPIR-V compute pipeline successfully!");
        vk.destroy_compute_pipeline(pipe);
    }
}
