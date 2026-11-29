use anyhow::{Context, Result};
use ash::vk;
use super::VulkanContext;

pub(crate) struct ComputePipeline {
    pub(crate) set_layout: vk::DescriptorSetLayout,
    pub(crate) layout: vk::PipelineLayout,
    pub(crate) pipeline: vk::Pipeline,
}
pub(crate) struct GraphicsPipeline {
    pub(crate) layout: vk::PipelineLayout,
    pub(crate) pipeline: vk::Pipeline,
}
impl VulkanContext {
    pub(crate) fn create_compute_pipeline(&self, spirv: &[u32], storage_buffers: u32) -> Result<ComputePipeline> {
        let mod_info = vk::ShaderModuleCreateInfo::default().code(spirv);
        let module = unsafe { self.device.create_shader_module(&mod_info, None) }.context("creating Vulkan compute VkShaderModule")?;
        let bindings: Vec<vk::DescriptorSetLayoutBinding> = (0..storage_buffers).map(|b| vk::DescriptorSetLayoutBinding::default().binding(b).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::COMPUTE)).collect();
        let set_layout = unsafe { self.device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None) }.context("creating compute descriptor set layout")?;
        let set_layouts = [set_layout];
        let layout = unsafe { self.device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts), None) }.context("creating compute pipeline layout")?;
        let stage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(module).name(c"main");
        let pipe_info = vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout);
        let pipelines = unsafe { self.device.create_compute_pipelines(vk::PipelineCache::null(), &[pipe_info], None) }.map_err(|(_, e)| e).context("creating Vulkan compute pipeline")?;
        unsafe { self.device.destroy_shader_module(module, None) };
        Ok(ComputePipeline { set_layout, layout, pipeline: pipelines.into_iter().next().unwrap() })
    }
    pub(crate) fn destroy_compute_pipeline(&self, p: ComputePipeline) {
        unsafe { self.device.destroy_pipeline(p.pipeline, None); self.device.destroy_pipeline_layout(p.layout, None); self.device.destroy_descriptor_set_layout(p.set_layout, None); }
    }
    pub(crate) fn create_graphics_pipeline(&self, vert_spirv: &[u32], frag_spirv: &[u32], color_format: vk::Format, push_constant_bytes: u32) -> Result<GraphicsPipeline> {
        let vs = unsafe { self.device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(vert_spirv), None) }.context("creating vertex shader module")?;
        let fs = unsafe { self.device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(frag_spirv), None) }.context("creating fragment shader module")?;
        let pc_ranges = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT).offset(0).size(push_constant_bytes)];
        let layout_info = if push_constant_bytes > 0 { vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&pc_ranges) } else { vk::PipelineLayoutCreateInfo::default() };
        let layout = unsafe { self.device.create_pipeline_layout(&layout_info, None) }.context("creating graphics pipeline layout")?;
        let stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
        ];
        let vi = vk::PipelineVertexInputStateCreateInfo::default();
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let rs = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL).cull_mode(vk::CullModeFlags::NONE).front_face(vk::FrontFace::CLOCKWISE).line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let att = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
        let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&att);
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
        let formats = [color_format];
        let mut rendering = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
        let info = vk::GraphicsPipelineCreateInfo::default().stages(&stages).vertex_input_state(&vi).input_assembly_state(&ia).viewport_state(&vp).rasterization_state(&rs).multisample_state(&ms).color_blend_state(&cb).dynamic_state(&ds).layout(layout).push_next(&mut rendering);
        let pipes = unsafe { self.device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }.map_err(|(_, e)| e).context("creating Vulkan graphics pipeline")?;
        unsafe { self.device.destroy_shader_module(vs, None); self.device.destroy_shader_module(fs, None); }
        Ok(GraphicsPipeline { layout, pipeline: pipes.into_iter().next().unwrap() })
    }
    pub(crate) fn destroy_graphics_pipeline(&self, p: GraphicsPipeline) {
        unsafe { self.device.destroy_pipeline(p.pipeline, None); self.device.destroy_pipeline_layout(p.layout, None); }
    }
}
