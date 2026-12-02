use anyhow::{Context, Result};
use ash::vk;

use super::VulkanContext;

pub(crate) struct VulkanImage {
    pub(crate) image: vk::Image,
    pub(crate) view: vk::ImageView,
    memory: vk::DeviceMemory,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: vk::Format,
    aspect: vk::ImageAspectFlags,
    array_layers: u32,
    pub(crate) layout: vk::ImageLayout,
}

impl VulkanImage {
    fn readback_pixel_size(format: vk::Format) -> Option<u64> {
        Some(match format {
            vk::Format::R8G8B8A8_UNORM
            | vk::Format::R8G8B8A8_SRGB
            | vk::Format::B8G8R8A8_UNORM
            | vk::Format::B8G8R8A8_SRGB
            | vk::Format::R32_SFLOAT
            | vk::Format::R32_UINT
            | vk::Format::R32_SINT
            | vk::Format::A2B10G10R10_UNORM_PACK32 => 4,
            vk::Format::R8G8_UNORM => 2,
            vk::Format::R8_UNORM => 1,
            vk::Format::R32G32_SFLOAT => 8,
            vk::Format::R32G32B32A32_SFLOAT
            | vk::Format::R32G32B32A32_UINT
            | vk::Format::R32G32B32A32_SINT => 16,
            vk::Format::R16G16B16A16_SFLOAT => 8,
            _ => return None,
        })
    }

    fn half_to_f32(value: u16) -> f32 {
        let sign = if value & 0x8000 == 0 { 1.0 } else { -1.0 };
        let exponent = i32::from((value >> 10) & 0x1f);
        let mantissa = u32::from(value & 0x03ff);
        match exponent {
            0 if mantissa == 0 => sign * 0.0,
            0 => sign * (mantissa as f32) * 2.0f32.powi(-24),
            0x1f if mantissa == 0 => sign * f32::INFINITY,
            0x1f => f32::NAN,
            _ => sign * (1.0 + mantissa as f32 / 1024.0) * 2.0f32.powi(exponent - 15),
        }
    }

    fn rgba8(value: f32) -> u8 {
        if value.is_nan() {
            return 0;
        }
        (value.clamp(0.0, 1.0) * 255.0).round() as u8
    }

    fn linear_srgb8(value: f32) -> u8 {
        let linear = value.clamp(0.0, 1.0);
        let srgb = if linear <= 0.003_130_8 {
            linear * 12.92
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        };
        Self::rgba8(srgb)
    }

    fn rgba_from_readback(format: vk::Format, source: &[u8]) -> Result<Vec<u8>> {
        let pixel_size = Self::readback_pixel_size(format)
            .ok_or_else(|| anyhow::anyhow!("no RGBA readback conversion for {format:?}"))?;
        anyhow::ensure!(
            source.len().is_multiple_of(pixel_size as usize),
            "Vulkan image readback has a partial pixel"
        );
        match format {
            vk::Format::R8G8B8A8_UNORM | vk::Format::R8G8B8A8_SRGB => Ok(source.to_vec()),
            vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB => {
                let mut rgba = source.to_vec();
                for pixel in rgba.chunks_exact_mut(4) {
                    pixel.swap(0, 2);
                }
                Ok(rgba)
            }
            vk::Format::A2B10G10R10_UNORM_PACK32 => {
                let mut rgba = Vec::with_capacity(source.len());
                for pixel in source.chunks_exact(4) {
                    let value = u32::from_le_bytes(pixel.try_into().expect("4-byte pixel"));
                    rgba.push((((value & 0x3ff) * 255 + 511) / 1023) as u8);
                    rgba.push(((((value >> 10) & 0x3ff) * 255 + 511) / 1023) as u8);
                    rgba.push(((((value >> 20) & 0x3ff) * 255 + 511) / 1023) as u8);
                    rgba.push((((value >> 30) & 0x3) * 255 / 3) as u8);
                }
                Ok(rgba)
            }
            vk::Format::R16G16B16A16_SFLOAT => {
                let mut rgba = Vec::with_capacity(source.len() / 2);
                for pixel in source.chunks_exact(8) {
                    let channels = std::array::from_fn::<_, 4, _>(|channel| {
                        let start = channel * 2;
                        Self::half_to_f32(u16::from_le_bytes([
                            pixel[start],
                            pixel[start + 1],
                        ]))
                    });
                    for channel in &channels[..3] {
                        rgba.push(Self::linear_srgb8(*channel));
                    }
                    rgba.push(Self::rgba8(channels[3]));
                }
                Ok(rgba)
            }
            vk::Format::R32G32B32A32_SFLOAT => {
                let mut rgba = Vec::with_capacity(source.len() / 4);
                for pixel in source.chunks_exact(16) {
                    for channel in 0..3 {
                        let start = channel * 4;
                        rgba.push(Self::linear_srgb8(f32::from_le_bytes(
                            pixel[start..start + 4].try_into().expect("4-byte channel"),
                        )));
                    }
                    rgba.push(Self::rgba8(f32::from_le_bytes(
                        pixel[12..16].try_into().expect("4-byte channel"),
                    )));
                }
                Ok(rgba)
            }
            vk::Format::R32G32B32A32_UINT | vk::Format::R32G32B32A32_SINT => {
                let mut rgba = Vec::with_capacity(source.len() / 4);
                for pixel in source.chunks_exact(16) {
                    for channel in pixel.chunks_exact(4) {
                        let bytes = channel.try_into().expect("4-byte channel");
                        let value = if format == vk::Format::R32G32B32A32_UINT {
                            i64::from(u32::from_le_bytes(bytes))
                        } else {
                            i64::from(i32::from_le_bytes(bytes))
                        };
                        rgba.push(value.clamp(0, 255) as u8);
                    }
                }
                Ok(rgba)
            }
            vk::Format::R32G32_SFLOAT => {
                let mut rgba = Vec::with_capacity(source.len() * 2);
                for pixel in source.chunks_exact(8) {
                    for channel in 0..2 {
                        let start = channel * 4;
                        rgba.push(Self::linear_srgb8(f32::from_le_bytes(
                            pixel[start..start + 4].try_into().expect("4-byte channel"),
                        )));
                    }
                    rgba.extend_from_slice(&[0, 255]);
                }
                Ok(rgba)
            }
            vk::Format::R32_SFLOAT => {
                let mut rgba = Vec::with_capacity(source.len() * 4);
                for channel in source.chunks_exact(4) {
                    rgba.extend_from_slice(&[
                        Self::linear_srgb8(f32::from_le_bytes(
                            channel.try_into().expect("4-byte channel"),
                        )),
                        0,
                        0,
                        255,
                    ]);
                }
                Ok(rgba)
            }
            vk::Format::R32_UINT | vk::Format::R32_SINT => {
                let mut rgba = Vec::with_capacity(source.len() * 4);
                for channel in source.chunks_exact(4) {
                    let bytes = channel.try_into().expect("4-byte channel");
                    let value = if format == vk::Format::R32_UINT {
                        i64::from(u32::from_le_bytes(bytes))
                    } else {
                        i64::from(i32::from_le_bytes(bytes))
                    };
                    rgba.extend_from_slice(&[value.clamp(0, 255) as u8, 0, 0, 255]);
                }
                Ok(rgba)
            }
            vk::Format::R8G8_UNORM => {
                let mut rgba = Vec::with_capacity(source.len() * 2);
                for pixel in source.chunks_exact(2) {
                    rgba.extend_from_slice(&[pixel[0], pixel[1], 0, 255]);
                }
                Ok(rgba)
            }
            vk::Format::R8_UNORM => {
                let mut rgba = Vec::with_capacity(source.len() * 4);
                for &channel in source {
                    rgba.extend_from_slice(&[channel, 0, 0, 255]);
                }
                Ok(rgba)
            }
            _ => unreachable!("readback format was checked above"),
        }
    }

    fn is_block_compressed(format: vk::Format) -> bool {
        matches!(
            format,
            vk::Format::BC1_RGBA_UNORM_BLOCK
                | vk::Format::BC1_RGBA_SRGB_BLOCK
                | vk::Format::BC2_UNORM_BLOCK
                | vk::Format::BC2_SRGB_BLOCK
                | vk::Format::BC3_UNORM_BLOCK
                | vk::Format::BC3_SRGB_BLOCK
                | vk::Format::BC4_UNORM_BLOCK
                | vk::Format::BC4_SNORM_BLOCK
                | vk::Format::BC5_UNORM_BLOCK
                | vk::Format::BC5_SNORM_BLOCK
                | vk::Format::BC6H_UFLOAT_BLOCK
                | vk::Format::BC6H_SFLOAT_BLOCK
                | vk::Format::BC7_UNORM_BLOCK
                | vk::Format::BC7_SRGB_BLOCK
        )
    }

    pub(crate) fn new(
        context: &VulkanContext,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> Result<Self> {
        Self::new_texture(
            context,
            width,
            height,
            1,
            1,
            vk::ImageType::TYPE_2D,
            vk::ImageViewType::TYPE_2D,
            format,
        )
    }

    pub(crate) fn new_texture(
        context: &VulkanContext,
        width: u32,
        height: u32,
        depth: u32,
        array_layers: u32,
        image_type: vk::ImageType,
        view_type: vk::ImageViewType,
        format: vk::Format,
    ) -> Result<Self> {
        Self::new_texture_with_flags(
            context,
            width,
            height,
            depth,
            array_layers,
            image_type,
            view_type,
            format,
            vk::ImageCreateFlags::empty(),
        )
    }

    pub(crate) fn new_texture_with_flags(
        context: &VulkanContext,
        width: u32,
        height: u32,
        depth: u32,
        array_layers: u32,
        image_type: vk::ImageType,
        view_type: vk::ImageViewType,
        format: vk::Format,
        flags: vk::ImageCreateFlags,
    ) -> Result<Self> {
        anyhow::ensure!(
            width > 0 && height > 0 && depth > 0 && array_layers > 0,
            "Vulkan image extent or layer count is empty"
        );
        anyhow::ensure!(
            image_type != vk::ImageType::TYPE_3D || array_layers == 1,
            "3D Vulkan images cannot have array layers"
        );
        let aspect = match format {
            vk::Format::D16_UNORM | vk::Format::D32_SFLOAT => vk::ImageAspectFlags::DEPTH,
            vk::Format::D24_UNORM_S8_UINT | vk::Format::D32_SFLOAT_S8_UINT => {
                vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL
            }
            _ => vk::ImageAspectFlags::COLOR,
        };
        let compressed = Self::is_block_compressed(format);
        let usage = if aspect.contains(vk::ImageAspectFlags::DEPTH) {
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST
        } else if compressed {
            vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST
        } else {
            vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST
                | vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::STORAGE
        };
        let info = vk::ImageCreateInfo::default()
            .flags(flags)
            .image_type(image_type)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth,
            })
            .mip_levels(1)
            .array_layers(array_layers)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let image = unsafe { context.device.create_image(&info, None) }
            .context("creating Vulkan 2D image")?;
        let requirements = unsafe { context.device.get_image_memory_requirements(image) };
        let Some(memory_type) = context.find_memory_type(
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        ) else {
            unsafe { context.device.destroy_image(image, None) };
            anyhow::bail!("no device-local memory type for Vulkan image");
        };
        let allocation = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type);
        let memory = match unsafe { context.device.allocate_memory(&allocation, None) } {
            Ok(memory) => memory,
            Err(error) => {
                unsafe { context.device.destroy_image(image, None) };
                return Err(error).context("allocating Vulkan image memory");
            }
        };
        if let Err(error) = unsafe { context.device.bind_image_memory(image, memory, 0) } {
            unsafe {
                context.device.free_memory(memory, None);
                context.device.destroy_image(image, None);
            }
            return Err(error).context("binding Vulkan image memory");
        }
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(view_type)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: aspect,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: array_layers,
            });
        let view = match unsafe { context.device.create_image_view(&view_info, None) } {
            Ok(view) => view,
            Err(error) => {
                unsafe {
                    context.device.free_memory(memory, None);
                    context.device.destroy_image(image, None);
                }
                return Err(error).context("creating Vulkan image view");
            }
        };
        Ok(Self {
            image,
            view,
            memory,
            width,
            height,
            format,
            aspect,
            array_layers,
            layout: vk::ImageLayout::UNDEFINED,
        })
    }

    pub(crate) fn clear_color(
        &mut self,
        context: &VulkanContext,
        color: [f32; 4],
        rects: &[vk::ClearRect],
    ) -> Result<()> {
        anyhow::ensure!(
            self.aspect == vk::ImageAspectFlags::COLOR && !Self::is_block_compressed(self.format),
            "color clear requires an uncompressed color image"
        );
        let old_layout = self.layout;
        context.run_one_shot(|device, cmd| {
            self.transition(
                device,
                cmd,
                old_layout,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
                vk::AccessFlags2::COLOR_ATTACHMENT_READ | vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
            );
            let attachment = [vk::RenderingAttachmentInfo::default()
                .image_view(self.view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(if rects.is_empty() {
                    vk::AttachmentLoadOp::CLEAR
                } else {
                    vk::AttachmentLoadOp::LOAD
                })
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(vk::ClearValue {
                    color: vk::ClearColorValue { float32: color },
                })];
            let rendering = vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D {
                        width: self.width,
                        height: self.height,
                    },
                })
                .layer_count(1)
                .color_attachments(&attachment);
            unsafe { device.cmd_begin_rendering(cmd, &rendering) };
            if !rects.is_empty() {
                let clear = [vk::ClearAttachment {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    color_attachment: 0,
                    clear_value: vk::ClearValue {
                        color: vk::ClearColorValue { float32: color },
                    },
                }];
                unsafe { device.cmd_clear_attachments(cmd, &clear, rects) };
            }
            unsafe { device.cmd_end_rendering(cmd) };
        })?;
        self.layout = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
        Ok(())
    }

    pub(crate) fn clear_zero(&mut self, context: &VulkanContext) -> Result<()> {
        anyhow::ensure!(
            self.aspect == vk::ImageAspectFlags::COLOR && !Self::is_block_compressed(self.format),
            "zero clear requires an uncompressed color image"
        );
        let old_layout = self.layout;
        context.run_one_shot(|device, cmd| {
            self.transition(
                device,
                cmd,
                old_layout,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::PipelineStageFlags2::TRANSFER,
                vk::AccessFlags2::TRANSFER_WRITE,
            );
            unsafe {
                device.cmd_clear_color_image(
                    cmd,
                    self.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &vk::ClearColorValue { float32: [0.0; 4] },
                    &[vk::ImageSubresourceRange {
                        aspect_mask: self.aspect,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: self.array_layers,
                    }],
                )
            };
        })?;
        self.layout = vk::ImageLayout::TRANSFER_DST_OPTIMAL;
        Ok(())
    }

    pub(crate) fn clear_depth(
        &mut self,
        context: &VulkanContext,
        depth: f32,
        stencil: u32,
        flags: u32,
        rects: &[vk::ClearRect],
    ) -> Result<()> {
        anyhow::ensure!(
            self.aspect.contains(vk::ImageAspectFlags::DEPTH),
            "depth clear used with a color image"
        );
        anyhow::ensure!(flags & 3 != 0, "depth clear has no depth or stencil flags");
        let old_layout = self.layout;
        context.run_one_shot(|device, cmd| {
            self.transition(
                device,
                cmd,
                old_layout,
                vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                vk::PipelineStageFlags2::EARLY_FRAGMENT_TESTS
                    | vk::PipelineStageFlags2::LATE_FRAGMENT_TESTS,
                vk::AccessFlags2::DEPTH_STENCIL_ATTACHMENT_READ
                    | vk::AccessFlags2::DEPTH_STENCIL_ATTACHMENT_WRITE,
            );
            let aspect = if flags & 3 == 3 {
                self.aspect
            } else if flags & 1 != 0 {
                vk::ImageAspectFlags::DEPTH
            } else {
                vk::ImageAspectFlags::STENCIL
            };
            let clear = [vk::ClearAttachment {
                aspect_mask: aspect,
                color_attachment: 0,
                clear_value: vk::ClearValue {
                    depth_stencil: vk::ClearDepthStencilValue { depth, stencil },
                },
            }];
            let full = [vk::ClearRect {
                rect: vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D {
                        width: self.width,
                        height: self.height,
                    },
                },
                base_array_layer: 0,
                layer_count: 1,
            }];
            let clear_rects = if rects.is_empty() { &full[..] } else { rects };
            let depth_attachment = vk::RenderingAttachmentInfo::default()
                .image_view(self.view)
                .image_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::LOAD)
                .store_op(vk::AttachmentStoreOp::STORE);
            let rendering = vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D {
                        width: self.width,
                        height: self.height,
                    },
                })
                .layer_count(1)
                .depth_attachment(&depth_attachment);
            let rendering = if self.aspect.contains(vk::ImageAspectFlags::STENCIL) {
                rendering.stencil_attachment(&depth_attachment)
            } else {
                rendering
            };
            unsafe {
                device.cmd_begin_rendering(cmd, &rendering);
                device.cmd_clear_attachments(cmd, &clear, clear_rects);
                device.cmd_end_rendering(cmd);
            }
        })?;
        self.layout = vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL;
        Ok(())
    }

    pub(crate) fn prepare_sampled(&mut self, context: &VulkanContext) -> Result<()> {
        anyhow::ensure!(
            self.aspect == vk::ImageAspectFlags::COLOR,
            "depth images cannot be bound as sampled color images"
        );
        if self.layout == vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL {
            return Ok(());
        }
        let old_layout = self.layout;
        context.run_one_shot(|device, cmd| {
            self.transition(
                device,
                cmd,
                old_layout,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::PipelineStageFlags2::FRAGMENT_SHADER,
                vk::AccessFlags2::SHADER_SAMPLED_READ,
            );
        })?;
        self.layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        Ok(())
    }

    pub(crate) fn prepare_storage(&mut self, context: &VulkanContext) -> Result<()> {
        anyhow::ensure!(
            self.aspect == vk::ImageAspectFlags::COLOR && !Self::is_block_compressed(self.format),
            "depth or block-compressed images cannot be bound as storage images"
        );
        if self.layout == vk::ImageLayout::GENERAL {
            return Ok(());
        }
        let old_layout = self.layout;
        context.run_one_shot(|device, cmd| {
            self.transition(
                device,
                cmd,
                old_layout,
                vk::ImageLayout::GENERAL,
                vk::PipelineStageFlags2::COMPUTE_SHADER | vk::PipelineStageFlags2::FRAGMENT_SHADER,
                vk::AccessFlags2::SHADER_READ | vk::AccessFlags2::SHADER_WRITE,
            );
        })?;
        self.layout = vk::ImageLayout::GENERAL;
        Ok(())
    }

    pub(crate) fn is_color_image(&self) -> bool {
        self.aspect == vk::ImageAspectFlags::COLOR
    }

    pub(crate) fn draw_spirv(
        &mut self,
        context: &VulkanContext,
        vertex_spirv: &[u32],
        pixel_spirv: &[u32],
        descriptors: &[victory_shader::emit::spirv::SpirvDescriptor],
        descriptor_values: &[super::shader::DescriptorValue],
        topology: vk::PrimitiveTopology,
        count: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
        base_vertex: i32,
        index_buffer: Option<(*mut std::ffi::c_void, u64, vk::IndexType)>,
        vertex_buffers: &[(u32, *mut std::ffi::c_void, u64, u32)],
        input_layout: &[crate::pipeline::InputElement],
        push_constants: &[u32],
        viewport: Option<vk::Viewport>,
        scissor: Option<vk::Rect2D>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.aspect == vk::ImageAspectFlags::COLOR && !Self::is_block_compressed(self.format),
            "render targets must use an uncompressed color format"
        );
        let mut bindings = std::collections::BTreeMap::new();
        let mut attributes = Vec::with_capacity(input_layout.len());
        for input in input_layout {
            let format = Self::vertex_format(input.format)
                .with_context(|| format!("unsupported D3D12 vertex format {}", input.format))?;
            let Some((_, _, _, stride)) = vertex_buffers
                .iter()
                .find(|(slot, _, _, _)| *slot == input.slot)
            else {
                anyhow::bail!("D3D12 input slot {} has no vertex buffer", input.slot);
            };
            if input.per_instance && input.step_rate != 1 {
                anyhow::bail!(
                    "D3D12 per-instance step rate {} requires VK_EXT_vertex_attribute_divisor",
                    input.step_rate
                );
            }
            let rate = if input.per_instance {
                vk::VertexInputRate::INSTANCE
            } else {
                vk::VertexInputRate::VERTEX
            };
            if let Some((old_stride, old_rate)) = bindings.insert(input.slot, (*stride, rate)) {
                anyhow::ensure!(
                    old_stride == *stride && old_rate == rate,
                    "inconsistent D3D12 vertex binding slot {}",
                    input.slot
                );
            }
            attributes.push(
                vk::VertexInputAttributeDescription::default()
                    .location(input.location)
                    .binding(input.slot)
                    .format(format)
                    .offset(input.offset),
            );
        }
        let bindings: Vec<_> = bindings
            .into_iter()
            .map(|(binding, (stride, input_rate))| {
                vk::VertexInputBindingDescription::default()
                    .binding(binding)
                    .stride(stride)
                    .input_rate(input_rate)
            })
            .collect();
        let index = index_buffer
            .map(|(ptr, size, kind)| {
                context
                    .import_host_buffer(ptr, size, vk::BufferUsageFlags::INDEX_BUFFER)
                    .map(|buffer| (buffer, kind))
            })
            .transpose()?;
        let mut imported_vertices = Vec::with_capacity(vertex_buffers.len());
        for &(slot, ptr, size, stride) in vertex_buffers {
            match context.import_host_buffer(ptr, size, vk::BufferUsageFlags::VERTEX_BUFFER) {
                Ok(buffer) => imported_vertices.push((slot, stride, buffer)),
                Err(error) => {
                    if let Some((buffer, _)) = index {
                        context.destroy_host_buffer(buffer);
                    }
                    for (_, _, buffer) in imported_vertices.drain(..) {
                        context.destroy_host_buffer(buffer);
                    }
                    return Err(error).context("importing D3D12 vertex buffer");
                }
            }
        }
        let pipeline = match context.create_graphics_pipeline_topology_with_input_and_descriptors(
            vertex_spirv,
            pixel_spirv,
            self.format,
            (push_constants.len() * std::mem::size_of::<u32>()) as u32,
            topology,
            &bindings,
            &attributes,
            descriptors,
        ) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                if let Some((buffer, _)) = index {
                    context.destroy_host_buffer(buffer);
                }
                for (_, _, buffer) in imported_vertices {
                    context.destroy_host_buffer(buffer);
                }
                return Err(error);
            }
        };
        let descriptor_sets = match context.create_descriptor_sets(
            &pipeline.set_layouts,
            descriptors,
            descriptor_values,
        ) {
            Ok(sets) => sets,
            Err(error) => {
                if let Some((buffer, _)) = index {
                    context.destroy_host_buffer(buffer);
                }
                for (_, _, buffer) in imported_vertices {
                    context.destroy_host_buffer(buffer);
                }
                context.destroy_graphics_pipeline(pipeline);
                return Err(error);
            }
        };
        let old_layout = self.layout;
        let result = context.run_one_shot(|device, cmd| {
            self.transition(
                device,
                cmd,
                old_layout,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
                vk::AccessFlags2::COLOR_ATTACHMENT_READ | vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
            );
            let attachments = [vk::RenderingAttachmentInfo::default()
                .image_view(self.view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::LOAD)
                .store_op(vk::AttachmentStoreOp::STORE)];
            let rendering = vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D {
                        width: self.width,
                        height: self.height,
                    },
                })
                .layer_count(1)
                .color_attachments(&attachments);
            unsafe {
                device.cmd_begin_rendering(cmd, &rendering);
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline.pipeline);
                if !descriptor_sets.sets.is_empty() {
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        pipeline.layout,
                        0,
                        &descriptor_sets.sets,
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
                        vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                        0,
                        bytes,
                    );
                }
                device.cmd_set_viewport(
                    cmd,
                    0,
                    &[viewport.unwrap_or(vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: self.width as f32,
                        height: self.height as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    })],
                );
                device.cmd_set_scissor(
                    cmd,
                    0,
                    &[scissor.unwrap_or(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D {
                            width: self.width,
                            height: self.height,
                        },
                    })],
                );
                for (slot, _, buffer) in &imported_vertices {
                    device.cmd_bind_vertex_buffers(cmd, *slot, &[buffer.buffer], &[0]);
                }
                if let Some((buffer, kind)) = &index {
                    device.cmd_bind_index_buffer(cmd, buffer.buffer, 0, *kind);
                    device.cmd_draw_indexed(
                        cmd,
                        count,
                        instances,
                        first,
                        base_vertex,
                        first_instance,
                    );
                } else {
                    device.cmd_draw(cmd, count, instances, first, first_instance);
                }
                device.cmd_end_rendering(cmd);
            }
        });
        if let Some((buffer, _)) = index {
            context.destroy_host_buffer(buffer);
        }
        for (_, _, buffer) in imported_vertices {
            context.destroy_host_buffer(buffer);
        }
        context.destroy_descriptor_sets(descriptor_sets);
        context.destroy_graphics_pipeline(pipeline);
        result?;
        self.layout = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
        Ok(())
    }

    fn vertex_format(format: u32) -> Option<vk::Format> {
        Some(match format {
            2 => vk::Format::R32G32B32A32_SFLOAT,
            3 => vk::Format::R32G32B32A32_UINT,
            4 => vk::Format::R32G32B32A32_SINT,
            6 => vk::Format::R32G32B32_SFLOAT,
            7 => vk::Format::R32G32B32_UINT,
            8 => vk::Format::R32G32B32_SINT,
            10 => vk::Format::R16G16B16A16_SFLOAT,
            11 => vk::Format::R16G16B16A16_UNORM,
            12 => vk::Format::R16G16B16A16_UINT,
            13 => vk::Format::R16G16B16A16_SNORM,
            14 => vk::Format::R16G16B16A16_SINT,
            16 => vk::Format::R32G32_SFLOAT,
            17 => vk::Format::R32G32_UINT,
            18 => vk::Format::R32G32_SINT,
            24 => vk::Format::A2B10G10R10_UNORM_PACK32,
            25 => vk::Format::A2B10G10R10_UINT_PACK32,
            26 => vk::Format::B10G11R11_UFLOAT_PACK32,
            28 => vk::Format::R8G8B8A8_UNORM,
            29 => vk::Format::R8G8B8A8_SRGB,
            30 => vk::Format::R8G8B8A8_UINT,
            31 => vk::Format::R8G8B8A8_SNORM,
            32 => vk::Format::R8G8B8A8_SINT,
            34 => vk::Format::R16G16_SFLOAT,
            35 => vk::Format::R16G16_UNORM,
            36 => vk::Format::R16G16_UINT,
            37 => vk::Format::R16G16_SNORM,
            38 => vk::Format::R16G16_SINT,
            41 => vk::Format::R32_SFLOAT,
            42 => vk::Format::R32_UINT,
            43 => vk::Format::R32_SINT,
            49 => vk::Format::R8G8_UNORM,
            50 => vk::Format::R8G8_UINT,
            51 => vk::Format::R8G8_SNORM,
            52 => vk::Format::R8G8_SINT,
            54 => vk::Format::R16_SFLOAT,
            55 => vk::Format::R16_UNORM,
            56 => vk::Format::R16_UINT,
            57 => vk::Format::R16_SNORM,
            58 => vk::Format::R16_SINT,
            61 => vk::Format::R8_UNORM,
            62 => vk::Format::R8_UINT,
            63 => vk::Format::R8_SNORM,
            64 => vk::Format::R8_SINT,
            85 => vk::Format::B5G6R5_UNORM_PACK16,
            86 => vk::Format::B5G5R5A1_UNORM_PACK16,
            87 => vk::Format::B8G8R8A8_UNORM,
            88 => vk::Format::B8G8R8A8_SRGB,
            _ => return None,
        })
    }

    pub(crate) fn readback_rgba(&mut self, context: &VulkanContext) -> Result<Vec<u8>> {
        let pixel_size = Self::readback_pixel_size(self.format).ok_or_else(|| {
            anyhow::anyhow!("no RGBA readback conversion for Vulkan format {:?}", self.format)
        })?;
        let size = u64::from(self.width)
            .checked_mul(u64::from(self.height))
            .and_then(|pixels| pixels.checked_mul(pixel_size))
            .context("Vulkan image readback size overflow")?;
        let mut source = vec![0u8; size as usize];
        let staging = context.import_host_buffer(
            source.as_mut_ptr().cast(),
            size,
            vk::BufferUsageFlags::TRANSFER_DST,
        )?;
        let old_layout = self.layout;
        let result = context.run_one_shot(|device, cmd| {
            self.transition(
                device,
                cmd,
                old_layout,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::PipelineStageFlags2::TRANSFER,
                vk::AccessFlags2::TRANSFER_READ,
            );
            let region = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: self.width,
                    height: self.height,
                    depth: 1,
                });
            unsafe {
                device.cmd_copy_image_to_buffer(
                    cmd,
                    self.image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    staging.buffer,
                    &[region],
                )
            };
            let barrier = vk::BufferMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::HOST)
                .dst_access_mask(vk::AccessFlags2::HOST_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(staging.buffer)
                .offset(0)
                .size(size);
            unsafe {
                device.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().buffer_memory_barriers(&[barrier]),
                )
            };
        });
        let result = result.and_then(|()| context.readback_host_buffer(&staging, &[(0, size)]));
        context.destroy_host_buffer(staging);
        result?;
        self.layout = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
        Self::rgba_from_readback(self.format, &source)
    }

    pub(crate) fn destroy(self, context: &VulkanContext) {
        unsafe {
            context.device.destroy_image_view(self.view, None);
            context.device.destroy_image(self.image, None);
            context.device.free_memory(self.memory, None);
        }
    }

    fn transition(
        &self,
        device: &ash::Device,
        command: vk::CommandBuffer,
        old_layout: vk::ImageLayout,
        new_layout: vk::ImageLayout,
        destination_stage: vk::PipelineStageFlags2,
        destination_access: vk::AccessFlags2,
    ) {
        let (source_stage, source_access) = if old_layout == vk::ImageLayout::UNDEFINED {
            (
                vk::PipelineStageFlags2::TOP_OF_PIPE,
                vk::AccessFlags2::empty(),
            )
        } else {
            (
                vk::PipelineStageFlags2::ALL_COMMANDS,
                vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE,
            )
        };
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(source_stage)
            .src_access_mask(source_access)
            .dst_stage_mask(destination_stage)
            .dst_access_mask(destination_access)
            .old_layout(old_layout)
            .new_layout(new_layout)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(self.image)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: self.aspect,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: self.array_layers,
            });
        unsafe {
            device.cmd_pipeline_barrier2(
                command,
                &vk::DependencyInfo::default().image_memory_barriers(&[barrier]),
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_packed_and_float_vulkan_readbacks_to_rgba8() {
        assert_eq!(
            VulkanImage::rgba_from_readback(
                vk::Format::A2B10G10R10_UNORM_PACK32,
                &u32::MAX.to_le_bytes()
            )
            .unwrap(),
            [255, 255, 255, 255]
        );
        assert_eq!(
            VulkanImage::rgba_from_readback(
                vk::Format::R16G16B16A16_SFLOAT,
                &[0x00, 0x3c, 0x00, 0x38, 0x00, 0x00, 0x00, 0x3c]
            )
            .unwrap(),
            [255, 188, 0, 255]
        );
        assert_eq!(
            VulkanImage::rgba_from_readback(
                vk::Format::B8G8R8A8_UNORM,
                &[3, 2, 1, 4]
            )
            .unwrap(),
            [1, 2, 3, 4]
        );
    }

    #[test]
    fn converts_added_dxgi_storage_formats_to_rgba8_readbacks() {
        let rgba_f32 = [1.0f32, 0.5, 0.0, 1.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            VulkanImage::rgba_from_readback(vk::Format::R32G32B32A32_SFLOAT, &rgba_f32).unwrap(),
            [255, 188, 0, 255]
        );
        let rgba_u32 = [0u32, 1, 255, 300]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            VulkanImage::rgba_from_readback(vk::Format::R32G32B32A32_UINT, &rgba_u32).unwrap(),
            [0, 1, 255, 255]
        );
        let rgba_i32 = [-1i32, 2, 128, 255]
            .into_iter()
            .flat_map(i32::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            VulkanImage::rgba_from_readback(vk::Format::R32G32B32A32_SINT, &rgba_i32).unwrap(),
            [0, 2, 128, 255]
        );
        let rg_f32 = [1.0f32, 0.5]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            VulkanImage::rgba_from_readback(vk::Format::R32G32_SFLOAT, &rg_f32).unwrap(),
            [255, 188, 0, 255]
        );
        assert_eq!(
            VulkanImage::rgba_from_readback(
                vk::Format::R32_SFLOAT,
                &0.5f32.to_le_bytes()
            )
            .unwrap(),
            [188, 0, 0, 255]
        );
        assert_eq!(
            VulkanImage::rgba_from_readback(vk::Format::R32_UINT, &42u32.to_le_bytes()).unwrap(),
            [42, 0, 0, 255]
        );
        assert_eq!(
            VulkanImage::rgba_from_readback(vk::Format::R32_SINT, &(-42i32).to_le_bytes())
                .unwrap(),
            [0, 0, 0, 255]
        );
        assert_eq!(
            VulkanImage::rgba_from_readback(vk::Format::R8G8_UNORM, &[12, 34]).unwrap(),
            [12, 34, 0, 255]
        );
        assert_eq!(
            VulkanImage::rgba_from_readback(vk::Format::R8_UNORM, &[56]).unwrap(),
            [56, 0, 0, 255]
        );
    }

    #[test]
    fn clears_draws_and_reads_back_a_vulkan_render_target() {
        let Ok(context) = crate::vulkan::context() else {
            eprintln!("Skipping Vulkan render-target test: no Vulkan 1.3 device");
            return;
        };
        let mut image = VulkanImage::new(context, 64, 64, vk::Format::R8G8B8A8_UNORM)
            .expect("creating Vulkan render target");
        image
            .clear_color(context, [0.0, 0.0, 0.0, 1.0], &[])
            .expect("clearing Vulkan render target");
        let vertices = [0.0f32; 12];
        let indices = [0u16, 1, 2];
        let vertex_buffers = [(
            0,
            vertices.as_ptr().cast_mut().cast(),
            std::mem::size_of_val(&vertices) as u64,
            16,
        )];
        let input_layout = [crate::pipeline::InputElement {
            location: 0,
            slot: 0,
            offset: 0,
            format: 2,
            per_instance: false,
            step_rate: 0,
        }];
        let constants = [11u32, 22, 33, 44];
        image
            .draw_spirv(
                context,
                crate::vulkan::demo_shaders::DEMO_VERT_SPIRV,
                crate::vulkan::demo_shaders::DEMO_FRAG_SPIRV,
                &[],
                &[],
                vk::PrimitiveTopology::TRIANGLE_LIST,
                3,
                1,
                0,
                0,
                0,
                Some((
                    indices.as_ptr().cast_mut().cast(),
                    std::mem::size_of_val(&indices) as u64,
                    vk::IndexType::UINT16,
                )),
                &vertex_buffers,
                &input_layout,
                &constants,
                None,
                None,
            )
            .expect("drawing indexed triangle with Vulkan vertex and index buffers");
        image
            .clear_color(
                context,
                [0.0, 1.0, 0.0, 1.0],
                &[vk::ClearRect {
                    rect: vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D {
                            width: 8,
                            height: 8,
                        },
                    },
                    base_array_layer: 0,
                    layer_count: 1,
                }],
            )
            .expect("clearing a Vulkan render-target rectangle");
        let pixels = image.readback_rgba(context).expect("reading back target");
        assert_eq!(&pixels[0..4], &[0, 255, 0, 255]);
        assert!(
            pixels
                .chunks_exact(4)
                .any(|pixel| pixel != [0, 0, 0, 255] && pixel != [0, 255, 0, 255]),
            "the triangle should change pixels in the cleared target"
        );
        image.destroy(context);
    }

    #[test]
    fn samples_a_texture_with_separate_srv_and_sampler_descriptors() {
        use std::{fs, path::Path, process::Command};

        fn assemble(directory: &Path, name: &str, source: &str) -> Vec<u32> {
            let assembly = directory.join(format!("{name}.spvasm"));
            let binary = directory.join(format!("{name}.spv"));
            fs::write(&assembly, source).expect("writing SPIR-V test assembly");
            let status = Command::new("spirv-as")
                .arg("--target-env")
                .arg("vulkan1.3")
                .arg("-o")
                .arg(&binary)
                .arg(&assembly)
                .status()
                .expect("running spirv-as");
            assert!(status.success(), "assembling {name}");
            fs::read(binary)
                .expect("reading assembled shader")
                .chunks_exact(4)
                .map(|word| u32::from_le_bytes(word.try_into().expect("SPIR-V word")))
                .collect()
        }

        let Ok(context) = crate::vulkan::context() else {
            eprintln!("Skipping sampled-texture test: no Vulkan 1.3 device");
            return;
        };
        if Command::new("spirv-as").arg("--version").output().is_err() {
            eprintln!("Skipping sampled-texture test: spirv-as is unavailable");
            return;
        }
        let temp = tempfile::tempdir().expect("creating temporary shader directory");
        let vertex = assemble(
            temp.path(),
            "textured-vertex",
            r#"
                OpCapability Shader
                OpMemoryModel Logical GLSL450
                OpEntryPoint Vertex %main "main" %in_position %in_uv %position %out_uv
                OpDecorate %in_position Location 0
                OpDecorate %in_uv Location 1
                OpDecorate %position BuiltIn Position
                OpDecorate %out_uv Location 0
                %void = OpTypeVoid
                %function = OpTypeFunction %void
                %float = OpTypeFloat 32
                %v2float = OpTypeVector %float 2
                %v4float = OpTypeVector %float 4
                %ptr_input_v2 = OpTypePointer Input %v2float
                %ptr_output_v2 = OpTypePointer Output %v2float
                %ptr_output_v4 = OpTypePointer Output %v4float
                %in_position = OpVariable %ptr_input_v2 Input
                %in_uv = OpVariable %ptr_input_v2 Input
                %position = OpVariable %ptr_output_v4 Output
                %out_uv = OpVariable %ptr_output_v2 Output
                %zero = OpConstant %float 0
                %one = OpConstant %float 1
                %main = OpFunction %void None %function
                %entry = OpLabel
                %p = OpLoad %v2float %in_position
                %uv = OpLoad %v2float %in_uv
                %x = OpCompositeExtract %float %p 0
                %y = OpCompositeExtract %float %p 1
                %clip = OpCompositeConstruct %v4float %x %y %zero %one
                OpStore %position %clip
                OpStore %out_uv %uv
                OpReturn
                OpFunctionEnd
            "#,
        );
        let pixel = assemble(
            temp.path(),
            "textured-pixel",
            r#"
                OpCapability Shader
                OpMemoryModel Logical GLSL450
                OpEntryPoint Fragment %main "main" %in_uv %out_color
                OpExecutionMode %main OriginUpperLeft
                OpDecorate %in_uv Location 0
                OpDecorate %out_color Location 0
                OpDecorate %texture DescriptorSet 0
                OpDecorate %texture Binding 0
                OpDecorate %sampler DescriptorSet 0
                OpDecorate %sampler Binding 1
                %void = OpTypeVoid
                %function = OpTypeFunction %void
                %float = OpTypeFloat 32
                %v2float = OpTypeVector %float 2
                %v4float = OpTypeVector %float 4
                %image_type = OpTypeImage %float 2D 0 0 0 1 Unknown
                %sampler_type = OpTypeSampler
                %sampled_type = OpTypeSampledImage %image_type
                %ptr_input_v2 = OpTypePointer Input %v2float
                %ptr_output_v4 = OpTypePointer Output %v4float
                %ptr_uniform_image = OpTypePointer UniformConstant %image_type
                %ptr_uniform_sampler = OpTypePointer UniformConstant %sampler_type
                %in_uv = OpVariable %ptr_input_v2 Input
                %out_color = OpVariable %ptr_output_v4 Output
                %texture = OpVariable %ptr_uniform_image UniformConstant
                %sampler = OpVariable %ptr_uniform_sampler UniformConstant
                %main = OpFunction %void None %function
                %entry = OpLabel
                %uv = OpLoad %v2float %in_uv
                %image = OpLoad %image_type %texture
                %sampler_value = OpLoad %sampler_type %sampler
                %sampled = OpSampledImage %sampled_type %image %sampler_value
                %color = OpImageSampleImplicitLod %v4float %sampled %uv
                OpStore %out_color %color
                OpReturn
                OpFunctionEnd
            "#,
        );
        let mut texture = VulkanImage::new(context, 2, 2, vk::Format::R8G8B8A8_UNORM)
            .expect("creating sampled Vulkan texture");
        texture
            .clear_color(context, [1.0, 0.0, 1.0, 1.0], &[])
            .expect("initializing sampled texture");
        texture
            .prepare_sampled(context)
            .expect("transitioning sampled texture");
        let sampler = context
            .create_d3d12_sampler([0x15, 3, 3, 3, 0, 1, 0, 0, 0, f32::MAX.to_bits(), 0, 0, 0])
            .expect("creating sampled-texture sampler");
        let descriptors = [
            victory_shader::emit::spirv::SpirvDescriptor {
                site: (0, 0),
                role: victory_shader::resource::Role::Resource,
                static_sampler: false,
                set: 0,
                binding: 0,
                kind: victory_shader::emit::spirv::SpirvDescriptorKind::SampledImage2d,
            },
            victory_shader::emit::spirv::SpirvDescriptor {
                site: (0, 0),
                role: victory_shader::resource::Role::Sampler,
                static_sampler: false,
                set: 0,
                binding: 1,
                kind: victory_shader::emit::spirv::SpirvDescriptorKind::Sampler,
            },
        ];
        let descriptor_values = [
            super::super::shader::DescriptorValue::Image(
                vk::DescriptorImageInfo::default()
                    .image_view(texture.view)
                    .image_layout(texture.layout),
            ),
            super::super::shader::DescriptorValue::Image(
                vk::DescriptorImageInfo::default().sampler(sampler),
            ),
        ];
        let vertices = [
            -1.0f32, -1.0, 0.0, 0.0, 3.0, -1.0, 2.0, 0.0, -1.0, 3.0, 0.0, 2.0,
        ];
        let vertex_buffers = [(
            0,
            vertices.as_ptr().cast_mut().cast(),
            std::mem::size_of_val(&vertices) as u64,
            16,
        )];
        let input_layout = [
            crate::pipeline::InputElement {
                location: 0,
                slot: 0,
                offset: 0,
                format: 16,
                per_instance: false,
                step_rate: 0,
            },
            crate::pipeline::InputElement {
                location: 1,
                slot: 0,
                offset: 8,
                format: 16,
                per_instance: false,
                step_rate: 0,
            },
        ];
        let mut target = VulkanImage::new(context, 32, 32, vk::Format::R8G8B8A8_UNORM)
            .expect("creating textured-draw target");
        target
            .clear_color(context, [0.0, 0.0, 0.0, 1.0], &[])
            .expect("clearing textured-draw target");
        target
            .draw_spirv(
                context,
                &vertex,
                &pixel,
                &descriptors,
                &descriptor_values,
                vk::PrimitiveTopology::TRIANGLE_LIST,
                3,
                1,
                0,
                0,
                0,
                None,
                &vertex_buffers,
                &input_layout,
                &[],
                None,
                None,
            )
            .expect("drawing textured triangle");
        let pixels = target
            .readback_rgba(context)
            .expect("reading textured target");
        let center = (16 * 32 + 16) * 4;
        assert_eq!(&pixels[center..center + 4], &[255, 0, 255, 255]);
        target.destroy(context);
        texture.destroy(context);
        unsafe { context.device.destroy_sampler(sampler, None) };
    }

    #[test]
    fn clears_vulkan_depth_image_when_supported() {
        let Ok(context) = crate::vulkan::context() else {
            eprintln!("Skipping Vulkan depth test: no Vulkan 1.3 device");
            return;
        };
        let properties = unsafe {
            context.instance.get_physical_device_format_properties(
                context.physical_device,
                vk::Format::D32_SFLOAT,
            )
        };
        if !properties
            .optimal_tiling_features
            .contains(vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT)
        {
            eprintln!("Skipping Vulkan depth test: D32_SFLOAT is unsupported");
            return;
        }
        let mut image = VulkanImage::new(context, 16, 16, vk::Format::D32_SFLOAT)
            .expect("creating depth image");
        image
            .clear_depth(context, 0.75, 0, 1, &[])
            .expect("clearing Vulkan depth image");
        image.destroy(context);
    }

    #[test]
    fn creates_supported_bc_texture_formats() {
        let Ok(context) = crate::vulkan::context() else {
            eprintln!("Skipping BC texture test: no Vulkan 1.3 device");
            return;
        };
        let formats = [
            vk::Format::BC1_RGBA_UNORM_BLOCK,
            vk::Format::BC1_RGBA_SRGB_BLOCK,
            vk::Format::BC2_UNORM_BLOCK,
            vk::Format::BC2_SRGB_BLOCK,
            vk::Format::BC3_UNORM_BLOCK,
            vk::Format::BC3_SRGB_BLOCK,
            vk::Format::BC4_UNORM_BLOCK,
            vk::Format::BC4_SNORM_BLOCK,
            vk::Format::BC5_UNORM_BLOCK,
            vk::Format::BC5_SNORM_BLOCK,
            vk::Format::BC6H_UFLOAT_BLOCK,
            vk::Format::BC6H_SFLOAT_BLOCK,
            vk::Format::BC7_UNORM_BLOCK,
            vk::Format::BC7_SRGB_BLOCK,
        ];
        let mut created = 0;
        for format in formats {
            let properties = unsafe {
                context
                    .instance
                    .get_physical_device_format_properties(context.physical_device, format)
            };
            if !properties
                .optimal_tiling_features
                .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
            {
                continue;
            }
            let image = VulkanImage::new(context, 8, 8, format)
                .unwrap_or_else(|error| panic!("creating supported {format:?} texture: {error}"));
            image.destroy(context);
            created += 1;
        }
        if created == 0 {
            eprintln!("Skipping BC texture creation: device supports no BC sampled formats");
        }
    }
}
