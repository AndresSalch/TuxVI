use super::VulkanContext;
use anyhow::{Context, Result};
use ash::vk;
use victory_shader::emit::spirv::{SpirvDescriptor, SpirvDescriptorKind};

pub(crate) struct ComputePipeline {
    pub(crate) set_layouts: Vec<vk::DescriptorSetLayout>,
    pub(crate) layout: vk::PipelineLayout,
    pub(crate) pipeline: vk::Pipeline,
}
pub(crate) struct GraphicsPipeline {
    pub(crate) set_layouts: Vec<vk::DescriptorSetLayout>,
    pub(crate) layout: vk::PipelineLayout,
    pub(crate) pipeline: vk::Pipeline,
}

pub(crate) struct BufferDescriptorBinding {
    pub(crate) set: u32,
    pub(crate) binding: u32,
    pub(crate) buffer: vk::Buffer,
    pub(crate) offset: u64,
    pub(crate) range: u64,
}

pub(crate) enum DescriptorValue {
    Buffer(vk::DescriptorBufferInfo),
    Image(vk::DescriptorImageInfo),
}

pub(crate) struct DescriptorSets {
    pub(crate) pool: vk::DescriptorPool,
    pub(crate) sets: Vec<vk::DescriptorSet>,
}

fn has_spirv_opcode(words: &[u32], opcode: u16) -> bool {
    let mut cursor = 5;
    while cursor < words.len() {
        let count = (words[cursor] >> 16) as usize;
        if count == 0 || cursor + count > words.len() {
            return false;
        }
        if words[cursor] as u16 == opcode {
            return true;
        }
        cursor += count;
    }
    false
}

fn is_storage_image(kind: SpirvDescriptorKind) -> bool {
    matches!(
        kind,
        SpirvDescriptorKind::StorageImage1d
            | SpirvDescriptorKind::StorageImage2d
            | SpirvDescriptorKind::StorageImage3d
            | SpirvDescriptorKind::StorageImage1dArray
            | SpirvDescriptorKind::StorageImage2dArray
    )
}

impl VulkanContext {
    pub(crate) fn create_d3d12_sampler(&self, description: [u32; 13]) -> Result<vk::Sampler> {
        let [
            filter,
            address_u,
            address_v,
            address_w,
            lod_bias,
            anisotropy,
            comparison,
            border,
            min_lod,
            max_lod,
            ..,
        ] = description;
        let anisotropy_enabled = filter & 0x40 != 0;
        anyhow::ensure!(
            !anisotropy_enabled || self.has_sampler_anisotropy,
            "D3D12 sampler requires unsupported Vulkan anisotropy"
        );
        let max_supported_anisotropy = unsafe {
            self.instance
                .get_physical_device_properties(self.physical_device)
                .limits
                .max_sampler_anisotropy
        };
        let address = |mode| match mode {
            1 => Ok(vk::SamplerAddressMode::REPEAT),
            2 => Ok(vk::SamplerAddressMode::MIRRORED_REPEAT),
            3 | 5 => Ok(vk::SamplerAddressMode::CLAMP_TO_EDGE),
            4 => Ok(vk::SamplerAddressMode::CLAMP_TO_BORDER),
            mode => anyhow::bail!("unsupported D3D12 sampler address mode {mode}"),
        };
        let comparison = match comparison {
            1 => vk::CompareOp::NEVER,
            2 => vk::CompareOp::LESS,
            3 => vk::CompareOp::EQUAL,
            4 => vk::CompareOp::LESS_OR_EQUAL,
            5 => vk::CompareOp::GREATER,
            6 => vk::CompareOp::NOT_EQUAL,
            7 => vk::CompareOp::GREATER_OR_EQUAL,
            8 => vk::CompareOp::ALWAYS,
            0 => vk::CompareOp::ALWAYS,
            value => anyhow::bail!("unsupported D3D12 sampler comparison function {value}"),
        };
        let border = match border {
            0 => vk::BorderColor::FLOAT_TRANSPARENT_BLACK,
            1 => vk::BorderColor::FLOAT_OPAQUE_BLACK,
            2 => vk::BorderColor::FLOAT_OPAQUE_WHITE,
            value => anyhow::bail!("unsupported D3D12 sampler border color {value}"),
        };
        let filter_linear = |shift: u32| (filter >> shift) & 3u32 == 1;
        let create_info = vk::SamplerCreateInfo::default()
            .mag_filter(if filter_linear(2) {
                vk::Filter::LINEAR
            } else {
                vk::Filter::NEAREST
            })
            .min_filter(if filter_linear(4) {
                vk::Filter::LINEAR
            } else {
                vk::Filter::NEAREST
            })
            .mipmap_mode(if filter_linear(0) {
                vk::SamplerMipmapMode::LINEAR
            } else {
                vk::SamplerMipmapMode::NEAREST
            })
            .address_mode_u(address(address_u)?)
            .address_mode_v(address(address_v)?)
            .address_mode_w(address(address_w)?)
            .mip_lod_bias(f32::from_bits(lod_bias))
            .anisotropy_enable(anisotropy_enabled)
            .max_anisotropy(if anisotropy_enabled {
                (anisotropy.max(1) as f32).min(max_supported_anisotropy)
            } else {
                1.0
            })
            .compare_enable(filter & 0x80 != 0)
            .compare_op(comparison)
            .min_lod(f32::from_bits(min_lod))
            .max_lod(f32::from_bits(max_lod))
            .border_color(border)
            .unnormalized_coordinates(false);
        unsafe { self.device.create_sampler(&create_info, None) }
            .context("creating Vulkan sampler from D3D12 description")
    }

    pub(crate) fn create_descriptor_sets(
        &self,
        layouts: &[vk::DescriptorSetLayout],
        descriptors: &[SpirvDescriptor],
        values: &[DescriptorValue],
    ) -> Result<DescriptorSets> {
        anyhow::ensure!(
            descriptors.len() == values.len(),
            "descriptor values do not match shader reflection"
        );
        anyhow::ensure!(
            descriptors
                .iter()
                .all(|descriptor| (descriptor.set as usize) < layouts.len()),
            "shader descriptor set is not present in the pipeline layout"
        );
        for (descriptor, value) in descriptors.iter().zip(values) {
            anyhow::ensure!(
                matches!(
                    (descriptor.kind, value),
                    (
                        SpirvDescriptorKind::UniformBuffer | SpirvDescriptorKind::StorageBuffer,
                        DescriptorValue::Buffer(_)
                    ) | (
                        SpirvDescriptorKind::SampledImage2d
                            | SpirvDescriptorKind::SampledImage3d
                            | SpirvDescriptorKind::SampledImageCube
                            | SpirvDescriptorKind::SampledImage2dArray
                            | SpirvDescriptorKind::StorageImage1d
                            | SpirvDescriptorKind::StorageImage2d
                            | SpirvDescriptorKind::StorageImage3d
                            | SpirvDescriptorKind::StorageImage1dArray
                            | SpirvDescriptorKind::StorageImage2dArray
                            | SpirvDescriptorKind::Sampler,
                        DescriptorValue::Image(_)
                    )
                ),
                "descriptor value does not match shader binding kind"
            );
        }
        if descriptors.is_empty() {
            return Ok(DescriptorSets {
                pool: vk::DescriptorPool::null(),
                sets: Vec::new(),
            });
        }
        let descriptor_type = |kind| match kind {
            SpirvDescriptorKind::UniformBuffer => vk::DescriptorType::UNIFORM_BUFFER,
            SpirvDescriptorKind::StorageBuffer => vk::DescriptorType::STORAGE_BUFFER,
            SpirvDescriptorKind::SampledImage2d
            | SpirvDescriptorKind::SampledImage3d
            | SpirvDescriptorKind::SampledImageCube
            | SpirvDescriptorKind::SampledImage2dArray => vk::DescriptorType::SAMPLED_IMAGE,
            SpirvDescriptorKind::StorageImage1d
            | SpirvDescriptorKind::StorageImage2d
            | SpirvDescriptorKind::StorageImage3d
            | SpirvDescriptorKind::StorageImage1dArray
            | SpirvDescriptorKind::StorageImage2dArray => vk::DescriptorType::STORAGE_IMAGE,
            SpirvDescriptorKind::Sampler => vk::DescriptorType::SAMPLER,
        };
        let types = [
            vk::DescriptorType::UNIFORM_BUFFER,
            vk::DescriptorType::STORAGE_BUFFER,
            vk::DescriptorType::SAMPLED_IMAGE,
            vk::DescriptorType::STORAGE_IMAGE,
            vk::DescriptorType::SAMPLER,
        ];
        let pool_sizes: Vec<_> = types
            .into_iter()
            .filter_map(|ty| {
                let count = descriptors
                    .iter()
                    .filter(|descriptor| descriptor_type(descriptor.kind) == ty)
                    .count() as u32;
                (count > 0).then(|| {
                    vk::DescriptorPoolSize::default()
                        .ty(ty)
                        .descriptor_count(count)
                })
            })
            .collect();
        let pool = unsafe {
            self.device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(layouts.len() as u32)
                    .pool_sizes(&pool_sizes),
                None,
            )
        }
        .context("creating Vulkan descriptor pool")?;
        let sets = match unsafe {
            self.device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool)
                    .set_layouts(layouts),
            )
        } {
            Ok(sets) => sets,
            Err(error) => {
                unsafe { self.device.destroy_descriptor_pool(pool, None) };
                return Err(error).context("allocating Vulkan descriptor sets");
            }
        };

        enum WriteInfo {
            Buffer(usize),
            Image(usize),
        }
        let mut buffer_infos = Vec::new();
        let mut image_infos = Vec::new();
        let mut write_infos = Vec::with_capacity(values.len());
        for value in values {
            match value {
                DescriptorValue::Buffer(info) => {
                    write_infos.push(WriteInfo::Buffer(buffer_infos.len()));
                    buffer_infos.push(*info);
                }
                DescriptorValue::Image(info) => {
                    write_infos.push(WriteInfo::Image(image_infos.len()));
                    image_infos.push(*info);
                }
            }
        }
        let mut writes = Vec::with_capacity(descriptors.len());
        for (index, descriptor) in descriptors.iter().enumerate() {
            let mut write = vk::WriteDescriptorSet::default()
                .dst_set(*sets.get(descriptor.set as usize).ok_or_else(|| {
                    anyhow::anyhow!(
                        "descriptor set {} is not in the pipeline layout",
                        descriptor.set
                    )
                })?)
                .dst_binding(descriptor.binding)
                .descriptor_type(descriptor_type(descriptor.kind));
            match write_infos[index] {
                WriteInfo::Buffer(info) => {
                    write = write.buffer_info(std::slice::from_ref(&buffer_infos[info]));
                }
                WriteInfo::Image(info) => {
                    write = write.image_info(std::slice::from_ref(&image_infos[info]));
                }
            }
            writes.push(write);
        }
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
        Ok(DescriptorSets { pool, sets })
    }

    pub(crate) fn destroy_descriptor_sets(&self, sets: DescriptorSets) {
        if sets.pool != vk::DescriptorPool::null() {
            unsafe { self.device.destroy_descriptor_pool(sets.pool, None) };
        }
    }

    fn create_descriptor_set_layouts(
        &self,
        descriptors: &[SpirvDescriptor],
        stages: vk::ShaderStageFlags,
    ) -> Result<Vec<vk::DescriptorSetLayout>> {
        let Some(set_count) = descriptors.iter().map(|d| d.set).max().map(|set| set + 1) else {
            return Ok(Vec::new());
        };
        let max_sets = unsafe {
            self.instance
                .get_physical_device_properties(self.physical_device)
                .limits
                .max_bound_descriptor_sets
        };
        anyhow::ensure!(
            set_count <= max_sets,
            "shader requires {set_count} descriptor sets, Vulkan supports {max_sets}"
        );
        let mut bindings = vec![Vec::new(); set_count as usize];
        for descriptor in descriptors {
            let descriptor_type = match descriptor.kind {
                SpirvDescriptorKind::UniformBuffer => vk::DescriptorType::UNIFORM_BUFFER,
                SpirvDescriptorKind::StorageBuffer => vk::DescriptorType::STORAGE_BUFFER,
                SpirvDescriptorKind::SampledImage2d
                | SpirvDescriptorKind::SampledImage3d
                | SpirvDescriptorKind::SampledImageCube
                | SpirvDescriptorKind::SampledImage2dArray => vk::DescriptorType::SAMPLED_IMAGE,
                SpirvDescriptorKind::StorageImage1d
                | SpirvDescriptorKind::StorageImage2d
                | SpirvDescriptorKind::StorageImage3d
                | SpirvDescriptorKind::StorageImage1dArray
                | SpirvDescriptorKind::StorageImage2dArray => vk::DescriptorType::STORAGE_IMAGE,
                SpirvDescriptorKind::Sampler => vk::DescriptorType::SAMPLER,
            };
            let set_bindings = &mut bindings[descriptor.set as usize];
            if let Some(existing) =
                set_bindings
                    .iter()
                    .find(|binding: &&vk::DescriptorSetLayoutBinding| {
                        binding.binding == descriptor.binding
                    })
            {
                anyhow::ensure!(
                    existing.descriptor_type == descriptor_type,
                    "shader descriptor set {} binding {} has conflicting types",
                    descriptor.set,
                    descriptor.binding
                );
                continue;
            }
            set_bindings.push(
                vk::DescriptorSetLayoutBinding::default()
                    .binding(descriptor.binding)
                    .descriptor_type(descriptor_type)
                    .descriptor_count(1)
                    .stage_flags(stages),
            );
        }

        let mut layouts = Vec::with_capacity(set_count as usize);
        for set_bindings in &bindings {
            match unsafe {
                self.device.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(set_bindings),
                    None,
                )
            } {
                Ok(layout) => layouts.push(layout),
                Err(error) => {
                    self.destroy_descriptor_set_layouts(&layouts);
                    return Err(error).context("creating Vulkan descriptor set layout");
                }
            }
        }
        Ok(layouts)
    }

    fn destroy_descriptor_set_layouts(&self, layouts: &[vk::DescriptorSetLayout]) {
        unsafe {
            for &layout in layouts {
                self.device.destroy_descriptor_set_layout(layout, None);
            }
        }
    }

    fn check_push_constant_size(&self, bytes: u32) -> Result<()> {
        anyhow::ensure!(
            bytes.is_multiple_of(4),
            "push-constant size is not 4-byte aligned"
        );
        let limits = unsafe {
            self.instance
                .get_physical_device_properties(self.physical_device)
                .limits
        };
        anyhow::ensure!(
            bytes <= limits.max_push_constants_size,
            "root constants exceed Vulkan's {}-byte push-constant limit",
            limits.max_push_constants_size
        );
        Ok(())
    }

    pub(crate) fn dispatch_compute_sync(
        &self,
        spirv: &[u32],
        storage_buffers: u32,
        groups: [u32; 3],
    ) -> Result<()> {
        self.dispatch_compute_sync_with_push_constants(spirv, storage_buffers, groups, &[])
    }

    pub(crate) fn dispatch_compute_sync_with_push_constants(
        &self,
        spirv: &[u32],
        storage_buffers: u32,
        groups: [u32; 3],
        push_constants: &[u32],
    ) -> Result<()> {
        anyhow::ensure!(
            storage_buffers == 0,
            "compute dispatch currently requires descriptor-free SPIR-V"
        );
        anyhow::ensure!(
            groups.iter().all(|&count| count > 0),
            "empty compute dispatch"
        );
        let pipeline = self.create_compute_pipeline_with_push_constants(
            spirv,
            0,
            (push_constants.len() * std::mem::size_of::<u32>()) as u32,
        )?;
        let result = self.run_one_shot(|device, cmd| unsafe {
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline.pipeline);
            if !push_constants.is_empty() {
                let bytes = std::slice::from_raw_parts(
                    push_constants.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(push_constants),
                );
                device.cmd_push_constants(
                    cmd,
                    pipeline.layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    bytes,
                );
            }
            device.cmd_dispatch(cmd, groups[0], groups[1], groups[2]);
        });
        self.destroy_compute_pipeline(pipeline);
        result
    }

    pub(crate) fn dispatch_compute_sync_with_buffer_descriptors(
        &self,
        spirv: &[u32],
        descriptors: &[SpirvDescriptor],
        bindings: &[BufferDescriptorBinding],
        groups: [u32; 3],
        push_constants: &[u32],
    ) -> Result<()> {
        anyhow::ensure!(
            groups.iter().all(|&count| count > 0),
            "empty compute dispatch"
        );
        if descriptors.is_empty() {
            return self.dispatch_compute_sync_with_push_constants(
                spirv,
                0,
                groups,
                push_constants,
            );
        }

        anyhow::ensure!(
            descriptors.iter().all(|descriptor| matches!(
                descriptor.kind,
                SpirvDescriptorKind::UniformBuffer | SpirvDescriptorKind::StorageBuffer
            )),
            "compute dispatch currently supports buffer descriptors only"
        );
        anyhow::ensure!(
            descriptors.len() == bindings.len(),
            "compute descriptor binding count does not match shader reflection"
        );
        for descriptor in descriptors {
            anyhow::ensure!(
                bindings.iter().any(|binding| {
                    binding.set == descriptor.set && binding.binding == descriptor.binding
                }),
                "missing buffer for descriptor set {} binding {}",
                descriptor.set,
                descriptor.binding
            );
        }
        let limits = unsafe {
            self.instance
                .get_physical_device_properties(self.physical_device)
                .limits
        };
        for descriptor in descriptors {
            let binding = bindings
                .iter()
                .find(|binding| {
                    binding.set == descriptor.set && binding.binding == descriptor.binding
                })
                .expect("descriptor presence checked above");
            let limit = match descriptor.kind {
                SpirvDescriptorKind::UniformBuffer => u64::from(limits.max_uniform_buffer_range),
                SpirvDescriptorKind::StorageBuffer => u64::from(limits.max_storage_buffer_range),
                _ => unreachable!("descriptor kinds checked above"),
            };
            anyhow::ensure!(
                binding.range <= limit,
                "buffer descriptor set {} binding {} exceeds Vulkan's {limit}-byte range limit",
                descriptor.set,
                descriptor.binding
            );
        }

        let pipeline = self.create_compute_pipeline_with_descriptors(
            spirv,
            descriptors,
            (push_constants.len() * std::mem::size_of::<u32>()) as u32,
        )?;
        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(
                    descriptors
                        .iter()
                        .filter(|descriptor| descriptor.kind == SpirvDescriptorKind::UniformBuffer)
                        .count() as u32,
                ),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(
                    descriptors
                        .iter()
                        .filter(|descriptor| descriptor.kind == SpirvDescriptorKind::StorageBuffer)
                        .count() as u32,
                ),
        ];
        let pool_sizes: Vec<_> = pool_sizes
            .into_iter()
            .filter(|size| size.descriptor_count > 0)
            .collect();
        let pool = match unsafe {
            self.device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(pipeline.set_layouts.len() as u32)
                    .pool_sizes(&pool_sizes),
                None,
            )
        } {
            Ok(pool) => pool,
            Err(error) => {
                self.destroy_compute_pipeline(pipeline);
                return Err(error).context("creating compute descriptor pool");
            }
        };
        let sets = match unsafe {
            self.device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool)
                    .set_layouts(&pipeline.set_layouts),
            )
        } {
            Ok(sets) => sets,
            Err(error) => {
                unsafe { self.device.destroy_descriptor_pool(pool, None) };
                self.destroy_compute_pipeline(pipeline);
                return Err(error).context("allocating compute descriptor sets");
            }
        };
        let buffer_infos: Vec<_> = descriptors
            .iter()
            .map(|descriptor| {
                let binding = bindings
                    .iter()
                    .find(|binding| {
                        binding.set == descriptor.set && binding.binding == descriptor.binding
                    })
                    .expect("descriptor presence checked above");
                vk::DescriptorBufferInfo::default()
                    .buffer(binding.buffer)
                    .offset(binding.offset)
                    .range(binding.range)
            })
            .collect();
        let writes: Vec<_> = descriptors
            .iter()
            .enumerate()
            .map(|(index, descriptor)| {
                let descriptor_type = match descriptor.kind {
                    SpirvDescriptorKind::UniformBuffer => vk::DescriptorType::UNIFORM_BUFFER,
                    SpirvDescriptorKind::StorageBuffer => vk::DescriptorType::STORAGE_BUFFER,
                    _ => unreachable!("descriptor kinds checked above"),
                };
                vk::WriteDescriptorSet::default()
                    .dst_set(sets[descriptor.set as usize])
                    .dst_binding(descriptor.binding)
                    .descriptor_type(descriptor_type)
                    .buffer_info(std::slice::from_ref(&buffer_infos[index]))
            })
            .collect();
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };

        let result = self.run_one_shot(|device, cmd| unsafe {
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline.pipeline);
            if !sets.is_empty() {
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::COMPUTE,
                    pipeline.layout,
                    0,
                    &sets,
                    &[],
                );
            }
            if !push_constants.is_empty() {
                let bytes = std::slice::from_raw_parts(
                    push_constants.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(push_constants),
                );
                device.cmd_push_constants(
                    cmd,
                    pipeline.layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    bytes,
                );
            }
            device.cmd_dispatch(cmd, groups[0], groups[1], groups[2]);
        });
        unsafe { self.device.destroy_descriptor_pool(pool, None) };
        self.destroy_compute_pipeline(pipeline);
        result
    }

    pub(crate) fn dispatch_compute_sync_with_descriptor_values(
        &self,
        spirv: &[u32],
        descriptors: &[SpirvDescriptor],
        values: &[DescriptorValue],
        groups: [u32; 3],
        push_constants: &[u32],
    ) -> Result<()> {
        anyhow::ensure!(
            groups.iter().all(|&count| count > 0),
            "empty compute dispatch"
        );
        anyhow::ensure!(
            descriptors.iter().all(|descriptor| matches!(
                descriptor.kind,
                SpirvDescriptorKind::UniformBuffer
                    | SpirvDescriptorKind::StorageBuffer
                    | SpirvDescriptorKind::SampledImage2d
                    | SpirvDescriptorKind::SampledImage3d
                    | SpirvDescriptorKind::SampledImageCube
                    | SpirvDescriptorKind::SampledImage2dArray
                    | SpirvDescriptorKind::Sampler
            ) || is_storage_image(descriptor.kind)),
            "compute dispatch uses an unsupported descriptor type"
        );
        if descriptors
            .iter()
            .any(|descriptor| is_storage_image(descriptor.kind))
        {
            anyhow::ensure!(
                self.has_storage_image_write_without_format,
                "Vulkan device does not support storage-image writes without a format"
            );
        }
        if descriptors
            .iter()
            .any(|descriptor| is_storage_image(descriptor.kind))
            && has_spirv_opcode(spirv, 98)
        {
            anyhow::ensure!(
                self.has_storage_image_read_without_format,
                "Vulkan device does not support storage-image reads without a format"
            );
        }
        let pipeline = self.create_compute_pipeline_with_descriptors(
            spirv,
            descriptors,
            (push_constants.len() * std::mem::size_of::<u32>()) as u32,
        )?;
        let sets = match self.create_descriptor_sets(&pipeline.set_layouts, descriptors, values) {
            Ok(sets) => sets,
            Err(error) => {
                self.destroy_compute_pipeline(pipeline);
                return Err(error);
            }
        };
        let result = self.run_one_shot(|device, cmd| unsafe {
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline.pipeline);
            if !sets.sets.is_empty() {
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::COMPUTE,
                    pipeline.layout,
                    0,
                    &sets.sets,
                    &[],
                );
            }
            if !push_constants.is_empty() {
                let bytes = std::slice::from_raw_parts(
                    push_constants.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(push_constants),
                );
                device.cmd_push_constants(
                    cmd,
                    pipeline.layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    bytes,
                );
            }
            device.cmd_dispatch(cmd, groups[0], groups[1], groups[2]);
        });
        self.destroy_descriptor_sets(sets);
        self.destroy_compute_pipeline(pipeline);
        result
    }

    pub(crate) fn create_compute_pipeline(
        &self,
        spirv: &[u32],
        storage_buffers: u32,
    ) -> Result<ComputePipeline> {
        let descriptors = (0..storage_buffers)
            .map(|binding| SpirvDescriptor {
                site: (0, 0),
                role: victory_shader::resource::Role::Resource,
                static_sampler: false,
                set: 0,
                binding,
                kind: SpirvDescriptorKind::StorageBuffer,
            })
            .collect::<Vec<_>>();
        self.create_compute_pipeline_with_descriptors(spirv, &descriptors, 0)
    }

    pub(crate) fn create_compute_pipeline_with_push_constants(
        &self,
        spirv: &[u32],
        storage_buffers: u32,
        push_constant_bytes: u32,
    ) -> Result<ComputePipeline> {
        let descriptors = (0..storage_buffers)
            .map(|binding| SpirvDescriptor {
                site: (0, 0),
                role: victory_shader::resource::Role::Resource,
                static_sampler: false,
                set: 0,
                binding,
                kind: SpirvDescriptorKind::StorageBuffer,
            })
            .collect::<Vec<_>>();
        self.create_compute_pipeline_with_descriptors(spirv, &descriptors, push_constant_bytes)
    }

    pub(crate) fn create_compute_pipeline_with_descriptors(
        &self,
        spirv: &[u32],
        descriptors: &[SpirvDescriptor],
        push_constant_bytes: u32,
    ) -> Result<ComputePipeline> {
        self.check_push_constant_size(push_constant_bytes)?;
        let mod_info = vk::ShaderModuleCreateInfo::default().code(spirv);
        let module = unsafe { self.device.create_shader_module(&mod_info, None) }
            .context("creating Vulkan compute VkShaderModule")?;
        let set_layouts =
            match self.create_descriptor_set_layouts(descriptors, vk::ShaderStageFlags::COMPUTE) {
                Ok(layouts) => layouts,
                Err(error) => {
                    unsafe { self.device.destroy_shader_module(module, None) };
                    return Err(error);
                }
            };
        let pc_ranges = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .offset(0)
            .size(push_constant_bytes)];
        let layout_info = if push_constant_bytes > 0 {
            vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&set_layouts)
                .push_constant_ranges(&pc_ranges)
        } else {
            vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts)
        };
        let layout = match unsafe { self.device.create_pipeline_layout(&layout_info, None) } {
            Ok(layout) => layout,
            Err(error) => {
                unsafe { self.device.destroy_shader_module(module, None) };
                self.destroy_descriptor_set_layouts(&set_layouts);
                return Err(error).context("creating compute pipeline layout");
            }
        };
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"main");
        let pipe_info = vk::ComputePipelineCreateInfo::default()
            .stage(stage)
            .layout(layout);
        let created = {
            let _cache = self
                .pipeline_cache_lock
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            unsafe {
                self.device
                    .create_compute_pipelines(self.pipeline_cache, &[pipe_info], None)
            }
        };
        let pipelines = match created {
            Ok(pipelines) => pipelines,
            Err((_, error)) => {
                unsafe {
                    self.device.destroy_shader_module(module, None);
                    self.device.destroy_pipeline_layout(layout, None);
                }
                self.destroy_descriptor_set_layouts(&set_layouts);
                return Err(error).context("creating Vulkan compute pipeline");
            }
        };
        self.persist_pipeline_cache();
        unsafe { self.device.destroy_shader_module(module, None) };
        Ok(ComputePipeline {
            set_layouts,
            layout,
            pipeline: pipelines.into_iter().next().unwrap(),
        })
    }
    pub(crate) fn destroy_compute_pipeline(&self, p: ComputePipeline) {
        unsafe {
            self.device.destroy_pipeline(p.pipeline, None);
            self.device.destroy_pipeline_layout(p.layout, None);
        }
        self.destroy_descriptor_set_layouts(&p.set_layouts);
    }
    pub(crate) fn create_graphics_pipeline(
        &self,
        vert_spirv: &[u32],
        frag_spirv: &[u32],
        color_format: vk::Format,
        push_constant_bytes: u32,
    ) -> Result<GraphicsPipeline> {
        self.create_graphics_pipeline_topology(
            vert_spirv,
            frag_spirv,
            color_format,
            push_constant_bytes,
            vk::PrimitiveTopology::TRIANGLE_LIST,
        )
    }

    pub(crate) fn create_graphics_pipeline_topology(
        &self,
        vert_spirv: &[u32],
        frag_spirv: &[u32],
        color_format: vk::Format,
        push_constant_bytes: u32,
        topology: vk::PrimitiveTopology,
    ) -> Result<GraphicsPipeline> {
        self.create_graphics_pipeline_topology_with_input(
            vert_spirv,
            frag_spirv,
            color_format,
            push_constant_bytes,
            topology,
            &[],
            &[],
        )
    }

    pub(crate) fn create_graphics_pipeline_topology_with_input(
        &self,
        vert_spirv: &[u32],
        frag_spirv: &[u32],
        color_format: vk::Format,
        push_constant_bytes: u32,
        topology: vk::PrimitiveTopology,
        bindings: &[vk::VertexInputBindingDescription],
        attributes: &[vk::VertexInputAttributeDescription],
    ) -> Result<GraphicsPipeline> {
        self.create_graphics_pipeline_topology_with_input_and_descriptors(
            vert_spirv,
            frag_spirv,
            color_format,
            push_constant_bytes,
            topology,
            bindings,
            attributes,
            &[],
        )
    }

    pub(crate) fn create_graphics_pipeline_topology_with_input_and_descriptors(
        &self,
        vert_spirv: &[u32],
        frag_spirv: &[u32],
        color_format: vk::Format,
        push_constant_bytes: u32,
        topology: vk::PrimitiveTopology,
        bindings: &[vk::VertexInputBindingDescription],
        attributes: &[vk::VertexInputAttributeDescription],
        descriptors: &[SpirvDescriptor],
    ) -> Result<GraphicsPipeline> {
        self.check_push_constant_size(push_constant_bytes)?;
        let vs = unsafe {
            self.device.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(vert_spirv),
                None,
            )
        }
        .context("creating vertex shader module")?;
        let fs = unsafe {
            self.device.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(frag_spirv),
                None,
            )
        }
        .context("creating fragment shader module")?;
        let set_layouts = match self.create_descriptor_set_layouts(
            descriptors,
            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
        ) {
            Ok(layouts) => layouts,
            Err(error) => {
                unsafe {
                    self.device.destroy_shader_module(vs, None);
                    self.device.destroy_shader_module(fs, None);
                }
                return Err(error);
            }
        };
        let pc_ranges = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(push_constant_bytes)];
        let layout_info = if push_constant_bytes > 0 {
            vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&set_layouts)
                .push_constant_ranges(&pc_ranges)
        } else {
            vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts)
        };
        let layout = match unsafe { self.device.create_pipeline_layout(&layout_info, None) } {
            Ok(layout) => layout,
            Err(error) => {
                unsafe {
                    self.device.destroy_shader_module(vs, None);
                    self.device.destroy_shader_module(fs, None);
                }
                self.destroy_descriptor_set_layouts(&set_layouts);
                return Err(error).context("creating graphics pipeline layout");
            }
        };
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vs)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fs)
                .name(c"main"),
        ];
        let vi = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(bindings)
            .vertex_attribute_descriptions(attributes);
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(topology);
        let vp = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rs = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::CLOCKWISE)
            .line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let att = [vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&att);
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
        let formats = [color_format];
        let mut rendering =
            vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vp)
            .rasterization_state(&rs)
            .multisample_state(&ms)
            .color_blend_state(&cb)
            .dynamic_state(&ds)
            .layout(layout)
            .push_next(&mut rendering);
        let created = {
            let _cache = self
                .pipeline_cache_lock
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            unsafe {
                self.device
                    .create_graphics_pipelines(self.pipeline_cache, &[info], None)
            }
        };
        let pipes = match created {
            Ok(pipelines) => pipelines,
            Err((_, error)) => {
                unsafe {
                    self.device.destroy_shader_module(vs, None);
                    self.device.destroy_shader_module(fs, None);
                    self.device.destroy_pipeline_layout(layout, None);
                }
                self.destroy_descriptor_set_layouts(&set_layouts);
                return Err(error).context("creating Vulkan graphics pipeline");
            }
        };
        self.persist_pipeline_cache();
        unsafe {
            self.device.destroy_shader_module(vs, None);
            self.device.destroy_shader_module(fs, None);
        }
        Ok(GraphicsPipeline {
            set_layouts,
            layout,
            pipeline: pipes.into_iter().next().unwrap(),
        })
    }
    pub(crate) fn destroy_graphics_pipeline(&self, p: GraphicsPipeline) {
        unsafe {
            self.device.destroy_pipeline(p.pipeline, None);
            self.device.destroy_pipeline_layout(p.layout, None);
        }
        self.destroy_descriptor_set_layouts(&p.set_layouts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_graphics_pipeline_when_vulkan_is_available() {
        let Ok(vk) = crate::vulkan::context() else {
            eprintln!("Skipping Vulkan pipeline test: no Vulkan 1.3 device");
            return;
        };
        let pipeline = vk
            .create_graphics_pipeline(
                crate::vulkan::demo_shaders::DEMO_VERT_SPIRV,
                crate::vulkan::demo_shaders::DEMO_FRAG_SPIRV,
                ash::vk::Format::R8G8B8A8_UNORM,
                16,
            )
            .expect("creating the demo Vulkan graphics pipeline");
        vk.destroy_graphics_pipeline(pipeline);
    }

    #[test]
    fn compute_storage_buffer_descriptor_writes_to_host_memory_when_vulkan_is_available() {
        use std::{fs, process::Command};

        let Ok(vk) = crate::vulkan::context() else {
            eprintln!("Skipping Vulkan storage-buffer test: no Vulkan 1.3 device");
            return;
        };
        let Ok(assembler) = Command::new("spirv-as").arg("--version").output() else {
            eprintln!("Skipping Vulkan storage-buffer test: spirv-as is unavailable");
            return;
        };
        assert!(assembler.status.success(), "checking spirv-as availability");

        let temp = tempfile::tempdir().expect("creating temporary SPIR-V directory");
        let source = temp.path().join("storage-buffer.comp.spvasm");
        let binary = temp.path().join("storage-buffer.comp.spv");
        fs::write(
            &source,
            r#"
                OpCapability Shader
                OpMemoryModel Logical GLSL450
                OpEntryPoint GLCompute %main "main"
                OpExecutionMode %main LocalSize 1 1 1
                OpDecorate %buffer DescriptorSet 0
                OpDecorate %buffer Binding 0
                OpDecorate %values ArrayStride 4
                OpMemberDecorate %block 0 Offset 0
                OpDecorate %block Block
                %void = OpTypeVoid
                %function = OpTypeFunction %void
                %uint = OpTypeInt 32 0
                %values = OpTypeRuntimeArray %uint
                %block = OpTypeStruct %values
                %block_pointer = OpTypePointer StorageBuffer %block
                %value_pointer = OpTypePointer StorageBuffer %uint
                %buffer = OpVariable %block_pointer StorageBuffer
                %zero = OpConstant %uint 0
                %answer = OpConstant %uint 42
                %main = OpFunction %void None %function
                %entry = OpLabel
                %pointer = OpAccessChain %value_pointer %buffer %zero %zero
                OpStore %pointer %answer
                OpReturn
                OpFunctionEnd
            "#,
        )
        .expect("writing SPIR-V assembly");
        let assembled = Command::new("spirv-as")
            .arg("--target-env")
            .arg("vulkan1.3")
            .arg("-o")
            .arg(&binary)
            .arg(&source)
            .status()
            .expect("running spirv-as");
        assert!(assembled.success(), "assembling the storage-buffer shader");
        let bytes = fs::read(binary).expect("reading assembled storage-buffer shader");
        let words = bytes
            .chunks_exact(4)
            .map(|word| u32::from_le_bytes(word.try_into().expect("4-byte SPIR-V word")))
            .collect::<Vec<_>>();

        let mut output = [0u32];
        let buffer = vk
            .import_host_buffer(
                output.as_mut_ptr().cast(),
                std::mem::size_of_val(&output) as u64,
                vk::BufferUsageFlags::STORAGE_BUFFER,
            )
            .expect("importing output buffer");
        let descriptors = [SpirvDescriptor {
            site: (0, 0),
            role: victory_shader::resource::Role::Resource,
            static_sampler: false,
            set: 0,
            binding: 0,
            kind: SpirvDescriptorKind::StorageBuffer,
        }];
        let bindings = [BufferDescriptorBinding {
            set: 0,
            binding: 0,
            buffer: buffer.buffer,
            offset: 0,
            range: 4,
        }];
        let result = vk.dispatch_compute_sync_with_buffer_descriptors(
            &words,
            &descriptors,
            &bindings,
            [1; 3],
            &[],
        );
        if result.is_ok() {
            vk.readback_host_buffer(&buffer, &[(0, 4)])
                .expect("reading compute output");
            assert_eq!(output[0], 42);
        }
        vk.destroy_host_buffer(buffer);
        result.expect("dispatching descriptor-backed compute shader");
    }

    #[test]
    fn compute_storage_image_write_is_read_back_when_vulkan_supports_it() {
        use std::{fs, process::Command};

        let Ok(context) = crate::vulkan::context() else {
            eprintln!("Skipping Vulkan storage-image test: no Vulkan 1.3 device");
            return;
        };
        if !context.has_storage_image_write_without_format {
            eprintln!("Skipping Vulkan storage-image test: storage-image writes are unsupported");
            return;
        }
        let format_properties = unsafe {
            context.instance.get_physical_device_format_properties(
                context.physical_device,
                vk::Format::R8G8B8A8_UNORM,
            )
        };
        let required = vk::FormatFeatureFlags::STORAGE_IMAGE | vk::FormatFeatureFlags::TRANSFER_SRC;
        if !format_properties.optimal_tiling_features.contains(required) {
            eprintln!("Skipping Vulkan storage-image test: RGBA8 storage is unsupported");
            return;
        }
        if Command::new("spirv-as").arg("--version").output().is_err() {
            eprintln!("Skipping Vulkan storage-image test: spirv-as is unavailable");
            return;
        }
        let temp = tempfile::tempdir().expect("creating temporary SPIR-V directory");
        let source = temp.path().join("storage-image.comp.spvasm");
        let binary = temp.path().join("storage-image.comp.spv");
        fs::write(
            &source,
            r#"
                OpCapability Shader
                OpCapability StorageImageWriteWithoutFormat
                OpMemoryModel Logical GLSL450
                OpEntryPoint GLCompute %main "main"
                OpExecutionMode %main LocalSize 1 1 1
                OpDecorate %image DescriptorSet 0
                OpDecorate %image Binding 0
                %void = OpTypeVoid
                %function = OpTypeFunction %void
                %float = OpTypeFloat 32
                %int = OpTypeInt 32 1
                %v2int = OpTypeVector %int 2
                %v4float = OpTypeVector %float 4
                %image_type = OpTypeImage %float 2D 0 0 0 2 Unknown
                %image_pointer = OpTypePointer UniformConstant %image_type
                %image = OpVariable %image_pointer UniformConstant
                %zero = OpConstant %int 0
                %coord = OpConstantComposite %v2int %zero %zero
                %red = OpConstant %float 1
                %green = OpConstant %float 0.125
                %blue = OpConstant %float 0.25
                %alpha = OpConstant %float 1
                %color = OpConstantComposite %v4float %red %green %blue %alpha
                %main = OpFunction %void None %function
                %entry = OpLabel
                %loaded_image = OpLoad %image_type %image
                OpImageWrite %loaded_image %coord %color
                OpReturn
                OpFunctionEnd
            "#,
        )
        .expect("writing SPIR-V storage-image assembly");
        let assembled = Command::new("spirv-as")
            .args(["--target-env", "vulkan1.3", "-o"])
            .arg(&binary)
            .arg(&source)
            .status()
            .expect("running spirv-as");
        assert!(assembled.success(), "assembling the storage-image shader");
        let bytes = fs::read(binary).expect("reading assembled storage-image shader");
        let words = bytes
            .chunks_exact(4)
            .map(|word| u32::from_le_bytes(word.try_into().expect("4-byte SPIR-V word")))
            .collect::<Vec<_>>();
        let mut image =
            crate::vulkan::image::VulkanImage::new(context, 1, 1, vk::Format::R8G8B8A8_UNORM)
                .expect("creating storage-image test target");
        image
            .prepare_storage(context)
            .expect("transitioning storage-image test target");
        let descriptors = [SpirvDescriptor {
            site: (0, 0),
            role: victory_shader::resource::Role::Resource,
            static_sampler: false,
            set: 0,
            binding: 0,
            kind: SpirvDescriptorKind::StorageImage2d,
        }];
        let values = [DescriptorValue::Image(
            vk::DescriptorImageInfo::default()
                .image_view(image.view)
                .image_layout(image.layout),
        )];
        context
            .dispatch_compute_sync_with_descriptor_values(
                &words,
                &descriptors,
                &values,
                [1; 3],
                &[],
            )
            .expect("dispatching storage-image write");
        let pixels = image
            .readback_rgba(context)
            .expect("reading back storage-image output");
        assert_eq!(&pixels, &[255, 32, 64, 255]);
        image.destroy(context);
    }

    #[test]
    fn executes_descriptor_free_compute_dispatch_when_vulkan_is_available() {
        let Ok(vk) = crate::vulkan::context() else {
            eprintln!("Skipping Vulkan compute test: no Vulkan 1.3 device");
            return;
        };
        let shader = [
            0x0723_0203,
            0x0001_0000,
            0,
            5,
            0,
            0x0002_0011,
            1,
            0x0003_000e,
            0,
            1,
            0x0005_000f,
            5,
            3,
            0x6e69_616d,
            0,
            0x0006_0010,
            3,
            17,
            1,
            1,
            1,
            0x0002_0013,
            1,
            0x0003_0021,
            2,
            1,
            0x0005_0036,
            1,
            3,
            0,
            2,
            0x0002_00f8,
            4,
            0x0001_00fd,
            0x0001_0038,
        ];
        vk.dispatch_compute_sync(&shader, 0, [1, 1, 1])
            .expect("executing descriptor-free Vulkan compute shader");
        vk.dispatch_compute_sync_with_push_constants(&shader, 0, [1, 1, 1], &[5, 6, 7, 8])
            .expect("executing descriptor-free Vulkan compute shader");
    }
}
