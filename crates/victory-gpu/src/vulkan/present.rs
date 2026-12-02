use super::shader::GraphicsPipeline;
use anyhow::Result;
use ash::vk;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{
    DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::platform::wayland::{EventLoopBuilderExtWayland, WindowAttributesExtWayland};
use winit::platform::x11::{EventLoopBuilderExtX11, WindowAttributesExtX11};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use winit::window::{Window, WindowAttributes, WindowId};

static KEY_DOWN: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];
static MOUSE_BUTTONS: AtomicU8 = AtomicU8::new(0);
static MOUSE_X: AtomicI32 = AtomicI32::new(0);
static MOUSE_Y: AtomicI32 = AtomicI32::new(0);
static MOUSE_DX: AtomicI32 = AtomicI32::new(0);
static MOUSE_DY: AtomicI32 = AtomicI32::new(0);
static MOUSE_WHEEL_X: AtomicI32 = AtomicI32::new(0);
static MOUSE_WHEEL_Y: AtomicI32 = AtomicI32::new(0);
static SWAPCHAIN_EXTENT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn swapchain_extent() -> (u32, u32) {
    let extent = SWAPCHAIN_EXTENT.load(Ordering::Relaxed);
    ((extent >> 32) as u32, extent as u32)
}

pub fn pressed_virtual_keys() -> Vec<u8> {
    (1u8..=254u8)
        .filter(|&vk| KEY_DOWN[vk as usize].load(Ordering::Relaxed))
        .collect()
}
pub fn take_mouse_state() -> (f32, f32, f32, f32, i32, i32, u8) {
    (
        MOUSE_X.load(Ordering::Relaxed) as f32,
        MOUSE_Y.load(Ordering::Relaxed) as f32,
        MOUSE_DX.swap(0, Ordering::Relaxed) as f32 / 100.0,
        MOUSE_DY.swap(0, Ordering::Relaxed) as f32 / 100.0,
        MOUSE_WHEEL_X.swap(0, Ordering::Relaxed),
        MOUSE_WHEEL_Y.swap(0, Ordering::Relaxed),
        MOUSE_BUTTONS.load(Ordering::Relaxed),
    )
}
fn keycode_to_vk(code: KeyCode) -> Option<u8> {
    Some(match code {
        KeyCode::Backspace => 0x08,
        KeyCode::Tab => 0x09,
        KeyCode::Enter | KeyCode::NumpadEnter => 0x0D,
        KeyCode::ShiftLeft | KeyCode::ShiftRight => 0x10,
        KeyCode::ControlLeft | KeyCode::ControlRight => 0x11,
        KeyCode::AltLeft | KeyCode::AltRight => 0x12,
        KeyCode::Escape => 0x1B,
        KeyCode::Space => 0x20,
        KeyCode::ArrowLeft => 0x25,
        KeyCode::ArrowUp => 0x26,
        KeyCode::ArrowRight => 0x27,
        KeyCode::ArrowDown => 0x28,
        KeyCode::Digit0 => b'0',
        KeyCode::Digit1 => b'1',
        KeyCode::Digit2 => b'2',
        KeyCode::Digit3 => b'3',
        KeyCode::Digit4 => b'4',
        KeyCode::Digit5 => b'5',
        KeyCode::Digit6 => b'6',
        KeyCode::Digit7 => b'7',
        KeyCode::Digit8 => b'8',
        KeyCode::Digit9 => b'9',
        KeyCode::KeyA => b'A',
        KeyCode::KeyB => b'B',
        KeyCode::KeyC => b'C',
        KeyCode::KeyD => b'D',
        KeyCode::KeyE => b'E',
        KeyCode::KeyF => b'F',
        KeyCode::KeyG => b'G',
        KeyCode::KeyH => b'H',
        KeyCode::KeyI => b'I',
        KeyCode::KeyJ => b'J',
        KeyCode::KeyK => b'K',
        KeyCode::KeyL => b'L',
        KeyCode::KeyM => b'M',
        KeyCode::KeyN => b'N',
        KeyCode::KeyO => b'O',
        KeyCode::KeyP => b'P',
        KeyCode::KeyQ => b'Q',
        KeyCode::KeyR => b'R',
        KeyCode::KeyS => b'S',
        KeyCode::KeyT => b'T',
        KeyCode::KeyU => b'U',
        KeyCode::KeyV => b'V',
        KeyCode::KeyW => b'W',
        KeyCode::KeyX => b'X',
        KeyCode::KeyY => b'Y',
        KeyCode::KeyZ => b'Z',
        KeyCode::F1 => 0x70,
        KeyCode::F2 => 0x71,
        KeyCode::F3 => 0x72,
        KeyCode::F4 => 0x73,
        KeyCode::F5 => 0x74,
        KeyCode::F6 => 0x75,
        KeyCode::F7 => 0x76,
        KeyCode::F8 => 0x77,
        KeyCode::F9 => 0x78,
        KeyCode::F10 => 0x79,
        KeyCode::F11 => 0x7A,
        KeyCode::F12 => 0x7B,
        _ => return None,
    })
}
struct PresentFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}
enum PresentRequest {
    Rgba(PresentFrame),
    VulkanImage {
        image: vk::Image,
        layout: vk::ImageLayout,
        format: vk::Format,
        width: u32,
        height: u32,
        response: SyncSender<DirectPresentResult>,
    },
}
#[derive(Debug)]
enum PresenterEvent {
    Wake,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectPresentResult {
    NotCopied,
    Presented,
    CopiedButNotPresented,
}

pub(crate) fn warn_present_skip(reason: impl Into<String>) {
    let reason = reason.into();
    static REASONS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let first = {
        let mut reasons = REASONS
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reasons.len() < 32 && reasons.insert(reason.clone())
    };
    if first {
        tracing::warn!(reason = %reason, "Vulkan frame presentation is falling back or being skipped");
    }
}
struct PresenterApp {
    rx: Option<std::sync::mpsc::Receiver<PresentRequest>>,
    demo_mode: bool,
    start: Instant,
    pos_x: f32,
    pos_y: f32,
    window: Option<Window>,
    has_presented_frame: bool,
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    swapchain_format: vk::Format,
    images: Vec<vk::Image>,
    image_views: Vec<vk::ImageView>,
    demo_pipeline: Option<GraphicsPipeline>,
    extent: vk::Extent2D,
    needs_resize: bool,
}
impl PresenterApp {
    fn new(rx: Option<std::sync::mpsc::Receiver<PresentRequest>>, demo_mode: bool) -> Self {
        Self {
            rx,
            demo_mode,
            start: Instant::now(),
            pos_x: 0.0,
            pos_y: 0.0,
            window: None,
            has_presented_frame: false,
            surface: vk::SurfaceKHR::null(),
            swapchain: vk::SwapchainKHR::null(),
            swapchain_format: vk::Format::B8G8R8A8_UNORM,
            images: Vec::new(),
            image_views: Vec::new(),
            demo_pipeline: None,
            extent: vk::Extent2D {
                width: 1280,
                height: 720,
            },
            needs_resize: false,
        }
    }
    fn rebuild_swapchain(&mut self, requested: PhysicalSize<u32>) {
        if self.surface == vk::SurfaceKHR::null() || requested.width == 0 || requested.height == 0 {
            return;
        }
        let Ok(vk) = super::context() else { return };
        let _ = unsafe { vk.device.device_wait_idle() };
        for view in self.image_views.drain(..) {
            unsafe { vk.device.destroy_image_view(view, None) };
        }
        if let Some(p) = self.demo_pipeline.take() {
            vk.destroy_graphics_pipeline(p);
        }
        let surf_loader = ash::khr::surface::Instance::new(&vk.entry, &vk.instance);
        let formats = unsafe {
            surf_loader.get_physical_device_surface_formats(vk.physical_device, self.surface)
        }
        .unwrap_or_default();
        let chosen = formats
            .iter()
            .copied()
            .find(|f| {
                f.format == vk::Format::R8G8B8A8_UNORM || f.format == vk::Format::B8G8R8A8_UNORM
            })
            .or_else(|| formats.first().copied())
            .unwrap_or(vk::SurfaceFormatKHR {
                format: vk::Format::B8G8R8A8_UNORM,
                color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR,
            });
        let caps = unsafe {
            surf_loader.get_physical_device_surface_capabilities(vk.physical_device, self.surface)
        }
        .unwrap_or_default();
        let extent = if caps.current_extent.width != u32::MAX && caps.current_extent.width > 0 {
            caps.current_extent
        } else {
            vk::Extent2D {
                width: requested.width.max(1).clamp(
                    caps.min_image_extent.width.max(1),
                    caps.max_image_extent.width.max(1),
                ),
                height: requested.height.max(1).clamp(
                    caps.min_image_extent.height.max(1),
                    caps.max_image_extent.height.max(1),
                ),
            }
        };
        let min_images = caps
            .min_image_count
            .max(2)
            .min(if caps.max_image_count == 0 {
                8
            } else {
                caps.max_image_count
            });
        let sc_loader = ash::khr::swapchain::Device::new(&vk.instance, &vk.device);
        let old = self.swapchain;
        let sc_info = vk::SwapchainCreateInfoKHR::default()
            .surface(self.surface)
            .min_image_count(min_images)
            .image_format(chosen.format)
            .image_color_space(chosen.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .pre_transform(caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(vk::PresentModeKHR::FIFO)
            .clipped(true)
            .old_swapchain(old);
        if let Ok(swapchain) = unsafe { sc_loader.create_swapchain(&sc_info, None) } {
            if old != vk::SwapchainKHR::null() {
                unsafe { sc_loader.destroy_swapchain(old, None) };
            }
            self.images = unsafe { sc_loader.get_swapchain_images(swapchain) }.unwrap_or_default();
            for &img in &self.images {
                let vi = vk::ImageViewCreateInfo::default()
                    .image(img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(chosen.format)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    });
                if let Ok(v) = unsafe { vk.device.create_image_view(&vi, None) } {
                    self.image_views.push(v);
                }
            }
            if self.demo_mode {
                self.demo_pipeline = vk
                    .create_graphics_pipeline(
                        super::demo_shaders::DEMO_VERT_SPIRV,
                        super::demo_shaders::DEMO_FRAG_SPIRV,
                        chosen.format,
                        16,
                    )
                    .ok();
            }
            self.swapchain = swapchain;
            self.swapchain_format = chosen.format;
            self.extent = extent;
            SWAPCHAIN_EXTENT.store(
                (u64::from(extent.width) << 32) | u64::from(extent.height),
                Ordering::Relaxed,
            );
            self.needs_resize = false;
        }
    }
    fn init_surface(&mut self, win: &Window) {
        let Ok(vk) = super::context() else { return };
        let Ok(dh) = win.display_handle() else { return };
        let Ok(wh) = win.window_handle() else { return };
        if let Ok(surface) = (unsafe {
            ash_window::create_surface(&vk.entry, &vk.instance, dh.as_raw(), wh.as_raw(), None)
        }) {
            self.surface = surface;
            self.rebuild_swapchain(win.inner_size());
        }
    }
    fn acquire_swapchain_image(
        &mut self,
        context: &super::VulkanContext,
        loader: &ash::khr::swapchain::Device,
    ) -> Option<u32> {
        let fence_info = vk::FenceCreateInfo::default();
        let fence = match unsafe { context.device.create_fence(&fence_info, None) } {
            Ok(fence) => fence,
            Err(error) => {
                tracing::error!(%error, "creating swapchain acquisition fence failed");
                return None;
            }
        };
        let acquired = unsafe {
            loader.acquire_next_image(self.swapchain, u64::MAX, vk::Semaphore::null(), fence)
        };
        let image = match acquired {
            Ok((index, suboptimal)) => {
                let waited = unsafe { context.device.wait_for_fences(&[fence], true, u64::MAX) };
                match waited {
                    Ok(()) => {
                        self.needs_resize |= suboptimal;
                        Some(index)
                    }
                    Err(error) => {
                        tracing::error!(%error, "waiting for swapchain acquisition failed");
                        None
                    }
                }
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.needs_resize = true;
                None
            }
            Err(error) => {
                tracing::error!(%error, "acquiring swapchain image failed");
                None
            }
        };
        unsafe { context.device.destroy_fence(fence, None) };
        image
    }

    fn blit_vulkan_image(
        &mut self,
        image: vk::Image,
        old_layout: vk::ImageLayout,
        format: vk::Format,
        width: u32,
        height: u32,
    ) -> DirectPresentResult {
        if self.needs_resize {
            if let Some(window) = &self.window {
                self.rebuild_swapchain(window.inner_size());
            }
        }
        if self.swapchain == vk::SwapchainKHR::null()
            || self.images.is_empty()
            || old_layout == vk::ImageLayout::UNDEFINED
            || width == 0
            || height == 0
        {
            if self.swapchain == vk::SwapchainKHR::null() || self.images.is_empty() {
                warn_present_skip("swapchain is unavailable");
            }
            if old_layout == vk::ImageLayout::UNDEFINED {
                warn_present_skip("present source image layout is UNDEFINED");
            }
            if width == 0 || height == 0 {
                warn_present_skip(format!("present source has empty extent {width}x{height}"));
            }
            return DirectPresentResult::NotCopied;
        }
        let context = match super::context() {
            Ok(context) => context,
            Err(error) => {
                warn_present_skip(format!("Vulkan context unavailable: {error:#}"));
                return DirectPresentResult::NotCopied;
            }
        };
        if width > i32::MAX as u32
            || height > i32::MAX as u32
            || self.extent.width > i32::MAX as u32
            || self.extent.height > i32::MAX as u32
        {
            warn_present_skip(format!(
                "present extent exceeds Vulkan blit bounds: source={width}x{height}, swapchain={}x{}",
                self.extent.width, self.extent.height
            ));
            return DirectPresentResult::NotCopied;
        }
        let format_properties = unsafe {
            context
                .instance
                .get_physical_device_format_properties(context.physical_device, format)
        };
        let swapchain_properties = unsafe {
            context.instance.get_physical_device_format_properties(
                context.physical_device,
                self.swapchain_format,
            )
        };
        let same_extent = width == self.extent.width && height == self.extent.height;
        let same_format = format == self.swapchain_format;
        let copy = same_extent && same_format;
        if !copy
            && (!format_properties
                .optimal_tiling_features
                .contains(vk::FormatFeatureFlags::BLIT_SRC)
                || !swapchain_properties
                    .optimal_tiling_features
                    .contains(vk::FormatFeatureFlags::BLIT_DST))
        {
            warn_present_skip(format!(
                "blit unsupported: source={format:?} swapchain={:?} same_extent={same_extent} same_format={same_format} source_blit_src={} swapchain_blit_dst={}",
                self.swapchain_format,
                format_properties
                    .optimal_tiling_features
                    .contains(vk::FormatFeatureFlags::BLIT_SRC),
                swapchain_properties
                    .optimal_tiling_features
                    .contains(vk::FormatFeatureFlags::BLIT_DST)
            ));
            return DirectPresentResult::NotCopied;
        }
        let loader = ash::khr::swapchain::Device::new(&context.instance, &context.device);
        let Some(index) = self.acquire_swapchain_image(context, &loader) else {
            warn_present_skip("could not acquire a swapchain image");
            return DirectPresentResult::NotCopied;
        };
        let dst = self.images[index as usize];
        let source_range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let destination_range = source_range;
        let recorded = context.run_one_shot(|device, command| {
            let source_barrier = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                .src_access_mask(vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
                .old_layout(old_layout)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(source_range);
            let destination_barrier = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(dst)
                .subresource_range(destination_range);
            let barriers = [source_barrier, destination_barrier];
            unsafe {
                device.cmd_pipeline_barrier2(
                    command,
                    &vk::DependencyInfo::default().image_memory_barriers(&barriers),
                )
            };
            if copy {
                let region = vk::ImageCopy::default()
                    .src_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .dst_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    });
                unsafe {
                    device.cmd_copy_image(
                        command,
                        image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        dst,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[region],
                    )
                };
            } else {
                let region = vk::ImageBlit::default()
                    .src_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .src_offsets([
                        vk::Offset3D { x: 0, y: 0, z: 0 },
                        vk::Offset3D {
                            x: width as i32,
                            y: height as i32,
                            z: 1,
                        },
                    ])
                    .dst_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .dst_offsets([
                        vk::Offset3D { x: 0, y: 0, z: 0 },
                        vk::Offset3D {
                            x: self.extent.width as i32,
                            y: self.extent.height as i32,
                            z: 1,
                        },
                    ]);
                unsafe {
                    device.cmd_blit_image(
                        command,
                        image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        dst,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[region],
                        vk::Filter::NEAREST,
                    )
                };
            }
            let to_present = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::BOTTOM_OF_PIPE)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(dst)
                .subresource_range(destination_range);
            unsafe {
                device.cmd_pipeline_barrier2(
                    command,
                    &vk::DependencyInfo::default()
                        .image_memory_barriers(std::slice::from_ref(&to_present)),
                )
            };
        });
        if let Err(error) = recorded {
            tracing::error!(%error, "copying Vulkan render target to swapchain failed");
            self.needs_resize = true;
            return DirectPresentResult::NotCopied;
        }
        let swapchains = [self.swapchain];
        let indices = [index];
        let present_info = vk::PresentInfoKHR::default()
            .swapchains(&swapchains)
            .image_indices(&indices);
        let _queue = context
            .graphics_queue_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match unsafe { loader.queue_present(context.graphics_queue, &present_info) } {
            Ok(true) => {
                self.needs_resize = true;
                DirectPresentResult::Presented
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.needs_resize = true;
                warn_present_skip("swapchain became out of date before presentation");
                DirectPresentResult::CopiedButNotPresented
            }
            Ok(false) => DirectPresentResult::Presented,
            Err(error) => {
                tracing::error!(%error, "presenting Vulkan render target failed");
                DirectPresentResult::CopiedButNotPresented
            }
        }
    }

    fn blit_frame(&mut self, frame: &PresentFrame) -> bool {
        if self.needs_resize {
            if let Some(w) = &self.window {
                let sz = w.inner_size();
                self.rebuild_swapchain(sz);
            }
        }
        if self.swapchain == vk::SwapchainKHR::null() || self.images.is_empty() {
            warn_present_skip("RGBA frame has no available swapchain");
            return false;
        }
        let vk = match super::context() {
            Ok(vk) => vk,
            Err(error) => {
                warn_present_skip(format!("Vulkan context unavailable for RGBA frame: {error:#}"));
                return false;
            }
        };
        let sc_loader = ash::khr::swapchain::Device::new(&vk.instance, &vk.device);
        let Some(idx) = self.acquire_swapchain_image(vk, &sc_loader) else {
            warn_present_skip("could not acquire a swapchain image for RGBA frame");
            return false;
        };
        let dst_img = self.images[idx as usize];
        let mut converted;
        let upload_bytes: &[u8] = if matches!(
            self.swapchain_format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB
        ) {
            converted = frame.rgba.clone();
            for px in converted.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
            &converted
        } else {
            &frame.rgba
        };
        let staging = match vk.import_host_buffer(
            upload_bytes.as_ptr() as *mut _,
            upload_bytes.len() as u64,
            vk::BufferUsageFlags::TRANSFER_SRC,
        ) {
            Ok(staging) => staging,
            Err(error) => {
                warn_present_skip(format!("could not stage RGBA fallback frame: {error:#}"));
                return false;
            }
        };
        let (w, h) = (
            frame.width.min(self.extent.width),
            frame.height.min(self.extent.height),
        );
        let copied = vk.run_one_shot(|dev, cmd| {
            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);
            let to_dst = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .image(dst_img)
                .subresource_range(range);
            unsafe {
                dev.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default()
                        .image_memory_barriers(std::slice::from_ref(&to_dst)),
                )
            };
            let copy = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: w,
                    height: h,
                    depth: 1,
                });
            unsafe {
                dev.cmd_copy_buffer_to_image(
                    cmd,
                    staging.buffer,
                    dst_img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[copy],
                )
            };
            let to_present = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::BOTTOM_OF_PIPE)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .image(dst_img)
                .subresource_range(range);
            unsafe {
                dev.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default()
                        .image_memory_barriers(std::slice::from_ref(&to_present)),
                )
            };
        });
        vk.destroy_host_buffer(staging);
        if let Err(error) = copied {
            tracing::error!(%error, "copying RGBA frame to the swapchain failed");
            return false;
        }
        let swapchains = [self.swapchain];
        let indices = [idx];
        let present_info = vk::PresentInfoKHR::default()
            .swapchains(&swapchains)
            .image_indices(&indices);
        let _queue = vk
            .graphics_queue_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match unsafe { sc_loader.queue_present(vk.graphics_queue, &present_info) } {
            Ok(suboptimal) => {
                self.has_presented_frame = true;
                if suboptimal {
                    self.needs_resize = true;
                }
                true
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.needs_resize = true;
                false
            }
            Err(error) => {
                tracing::error!(%error, "presenting RGBA frame failed");
                false
            }
        }
    }
    fn present_black_frame(&mut self) {
        let (width, height) = (self.extent.width.max(1), self.extent.height.max(1));
        let Some(byte_len) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            tracing::error!(width, height, "black presenter frame size overflow");
            return;
        };
        let mut rgba = Vec::new();
        if rgba.try_reserve_exact(byte_len).is_err() {
            tracing::error!(width, height, "allocating black presenter frame failed");
            return;
        }
        rgba.resize(byte_len, 0);
        let frame = PresentFrame {
            width,
            height,
            rgba,
        };
        if !self.blit_frame(&frame) {
            warn_present_skip("could not present the startup black frame");
        }
    }
    fn render_demo_frame(&mut self) {
        if self.needs_resize {
            if let Some(w) = &self.window {
                let sz = w.inner_size();
                self.rebuild_swapchain(sz);
            }
        }
        if self.swapchain == vk::SwapchainKHR::null() || self.image_views.is_empty() {
            return;
        }
        let Some((pipe, layout)) = self
            .demo_pipeline
            .as_ref()
            .map(|pipeline| (pipeline.pipeline, pipeline.layout))
        else {
            return;
        };
        let Ok(vk) = super::context() else { return };
        let sc_loader = ash::khr::swapchain::Device::new(&vk.instance, &vk.device);
        let Some(idx) = self.acquire_swapchain_image(vk, &sc_loader) else {
            return;
        };
        if KEY_DOWN[b'A' as usize].load(Ordering::Relaxed) || KEY_DOWN[0x25].load(Ordering::Relaxed)
        {
            self.pos_x = (self.pos_x - 0.02).max(-0.7);
        }
        if KEY_DOWN[b'D' as usize].load(Ordering::Relaxed) || KEY_DOWN[0x27].load(Ordering::Relaxed)
        {
            self.pos_x = (self.pos_x + 0.02).min(0.7);
        }
        if KEY_DOWN[b'W' as usize].load(Ordering::Relaxed) || KEY_DOWN[0x26].load(Ordering::Relaxed)
        {
            self.pos_y = (self.pos_y - 0.02).max(-0.7);
        }
        if KEY_DOWN[b'S' as usize].load(Ordering::Relaxed) || KEY_DOWN[0x28].load(Ordering::Relaxed)
        {
            self.pos_y = (self.pos_y + 0.02).min(0.7);
        }
        let dst_img = self.images[idx as usize];
        let dst_view = self.image_views[idx as usize];
        let ext = self.extent;
        let angle = self.start.elapsed().as_secs_f32() * 1.4;
        let pc = [angle, self.pos_x, self.pos_y, 1.0f32];
        let pc_bytes = unsafe { std::slice::from_raw_parts(pc.as_ptr() as *const u8, 16) };
        let _ = vk.run_one_shot(|dev, cmd| {
            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);
            let to_att = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .image(dst_img)
                .subresource_range(range);
            unsafe {
                dev.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default()
                        .image_memory_barriers(std::slice::from_ref(&to_att)),
                )
            };
            let clear = vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.05, 0.07, 0.14, 1.0],
                },
            };
            let color_att = [vk::RenderingAttachmentInfo::default()
                .image_view(dst_view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(clear)];
            let rend = vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: ext,
                })
                .layer_count(1)
                .color_attachments(&color_att);
            let vp = [vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: ext.width as f32,
                height: ext.height as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }];
            let sc = [vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: ext,
            }];
            unsafe {
                dev.cmd_begin_rendering(cmd, &rend);
                dev.cmd_set_viewport(cmd, 0, &vp);
                dev.cmd_set_scissor(cmd, 0, &sc);
                dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipe);
                dev.cmd_push_constants(
                    cmd,
                    layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    pc_bytes,
                );
                dev.cmd_draw(cmd, 3, 1, 0, 0);
                dev.cmd_end_rendering(cmd);
            }
            let to_present = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                .src_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::BOTTOM_OF_PIPE)
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .image(dst_img)
                .subresource_range(range);
            unsafe {
                dev.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default()
                        .image_memory_barriers(std::slice::from_ref(&to_present)),
                )
            };
        });
        let swapchains = [self.swapchain];
        let indices = [idx];
        let present_info = vk::PresentInfoKHR::default()
            .swapchains(&swapchains)
            .image_indices(&indices);
        let _queue = vk
            .graphics_queue_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match unsafe { sc_loader.queue_present(vk.graphics_queue, &present_info) } {
            Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.needs_resize = true;
            }
            _ => {}
        }
    }

    fn drain_present_requests(&mut self) {
        if let Some(rx) = self.rx.take() {
            while let Ok(request) = rx.try_recv() {
                match request {
                    PresentRequest::Rgba(frame) => {
                        if !self.blit_frame(&frame) {
                            warn_present_skip("RGBA fallback frame could not reach the swapchain");
                        }
                    }
                    PresentRequest::VulkanImage {
                        image,
                        layout,
                        format,
                        width,
                        height,
                        response,
                    } => {
                        let result =
                            self.blit_vulkan_image(image, layout, format, width, height);
                        if result == DirectPresentResult::Presented {
                            self.has_presented_frame = true;
                        }
                        let _ = response.send(result);
                    }
                }
            }
            self.rx = Some(rx);
        }
    }
}
impl ApplicationHandler<PresenterEvent> for PresenterApp {
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: PresenterEvent) {
        self.drain_present_requests();
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = WindowAttributes::default()
            .with_title("TuxVI - Vulkan Presenter")
            .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 720.0));
        let attrs = WindowAttributesExtWayland::with_name(
            attrs,
            "victory".to_owned(),
            "victory".to_owned(),
        );
        let attrs =
            WindowAttributesExtX11::with_name(attrs, "victory".to_owned(), "victory".to_owned());
        let Ok(win) = event_loop.create_window(attrs) else {
            return;
        };
        self.init_surface(&win);
        if self.demo_mode {
            self.render_demo_frame();
        }
        win.request_redraw();
        self.window = Some(win);
    }
    fn device_event(&mut self, _el: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            MOUSE_DX.fetch_add((dx * 100.0) as i32, Ordering::Relaxed);
            MOUSE_DY.fetch_add((dy * 100.0) as i32, Ordering::Relaxed);
        }
    }
    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested if !self.demo_mode => std::process::exit(0),
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Focused(false) => {
                for k in &KEY_DOWN {
                    k.store(false, Ordering::Relaxed);
                }
                MOUSE_BUTTONS.store(0, Ordering::Relaxed);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    if let Some(vk) = keycode_to_vk(code) {
                        let pressed = event.state == ElementState::Pressed;
                        KEY_DOWN[vk as usize].store(pressed, Ordering::Relaxed);
                        if self.demo_mode {
                            tracing::info!(?code, vk, pressed, "window-test: key");
                        }
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                MOUSE_X.store(position.x as i32, Ordering::Relaxed);
                MOUSE_Y.store(position.y as i32, Ordering::Relaxed);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                let (vk, bit) = match button {
                    MouseButton::Left => (Some(0x01), 0x01),
                    MouseButton::Right => (Some(0x02), 0x02),
                    MouseButton::Middle => (Some(0x04), 0x04),
                    MouseButton::Back => (Some(0x05), 0x08),
                    MouseButton::Forward => (Some(0x06), 0x10),
                    _ => (None, 0),
                };
                if let Some(vk) = vk {
                    KEY_DOWN[vk].store(pressed, Ordering::Relaxed);
                }
                if bit != 0 {
                    if pressed {
                        MOUSE_BUTTONS.fetch_or(bit, Ordering::Relaxed);
                    } else {
                        MOUSE_BUTTONS.fetch_and(!bit, Ordering::Relaxed);
                    }
                }
                if self.demo_mode {
                    tracing::info!(?button, pressed, "window-test: mouse button");
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (x, y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        ((x * 120.0).round() as i32, (y * 120.0).round() as i32)
                    }
                    MouseScrollDelta::PixelDelta(position) => {
                        (position.x.round() as i32, position.y.round() as i32)
                    }
                };
                MOUSE_WHEEL_X.fetch_add(x, Ordering::Relaxed);
                MOUSE_WHEEL_Y.fetch_add(y, Ordering::Relaxed);
                if self.demo_mode {
                    tracing::info!(?delta, "window-test: mouse wheel");
                }
            }
            WindowEvent::Resized(new_size) => {
                self.rebuild_swapchain(new_size);
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::RedrawRequested
                if !self.demo_mode && !self.has_presented_frame =>
            {
                self.present_black_frame();
            }
            WindowEvent::RedrawRequested if self.demo_mode => {
                self.render_demo_frame();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            _ => {}
        }
    }
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if !self.demo_mode {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(250),
            ));
            if !self.has_presented_frame && let Some(window) = &self.window {
                window.request_redraw();
            }
        }
        self.drain_present_requests();
        if self.rx.is_none() && self.demo_mode {
            std::thread::sleep(Duration::from_millis(16));
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
    }
}
static PRESENTER: OnceLock<SyncSender<PresentRequest>> = OnceLock::new();
static PRESENTER_PROXY: OnceLock<EventLoopProxy<PresenterEvent>> = OnceLock::new();

fn presenter_sender() -> &'static SyncSender<PresentRequest> {
    PRESENTER.get_or_init(|| {
        let (tx, rx) = sync_channel::<PresentRequest>(2);
        std::thread::Builder::new()
            .name("victory-present".into())
            .spawn(move || {
                let mut b = EventLoop::<PresenterEvent>::with_user_event();
                EventLoopBuilderExtWayland::with_any_thread(&mut b, true);
                EventLoopBuilderExtX11::with_any_thread(&mut b, true);
                match b.build() {
                    Ok(el) => {
                        let _ = PRESENTER_PROXY.set(el.create_proxy());
                        let mut app = PresenterApp::new(Some(rx), false);
                        let _ = el.run_app(&mut app);
                    }
                    Err(error) => {
                        warn_present_skip(format!("could not initialize presenter event loop: {error}"));
                    }
                }
            })
            .expect("spawning victory-present thread");
        tx
    })
}

fn wake_presenter() {
    if let Some(proxy) = PRESENTER_PROXY.get()
        && let Err(error) = proxy.send_event(PresenterEvent::Wake)
    {
        warn_present_skip(format!("could not wake Vulkan presenter event loop: {error}"));
    }
}

pub(crate) fn present_rgba(width: u32, height: u32, rgba: &[u8]) {
    if let Err(error) = presenter_sender().try_send(PresentRequest::Rgba(PresentFrame {
        width,
        height,
        rgba: rgba.to_vec(),
    })) {
        warn_present_skip(format!("could not queue RGBA fallback frame: {error}"));
    } else {
        wake_presenter();
    }
}

pub(crate) fn present_vulkan_image(
    image: vk::Image,
    layout: vk::ImageLayout,
    format: vk::Format,
    width: u32,
    height: u32,
) -> DirectPresentResult {
    let (response, result) = sync_channel(0);
    if presenter_sender()
        .send(PresentRequest::VulkanImage {
            image,
            layout,
            format,
            width,
            height,
            response,
        })
        .is_err()
    {
        warn_present_skip("Vulkan presenter thread is unavailable");
        return DirectPresentResult::NotCopied;
    }
    wake_presenter();
    match result.recv_timeout(Duration::from_millis(250)) {
        Ok(result) => result,
        Err(error) => {
            warn_present_skip(format!("Vulkan presentation response was not received: {error}"));
            DirectPresentResult::NotCopied
        }
    }
}
pub fn run_window_test() -> Result<()> {
    let _ = super::context()?;
    let el = EventLoop::<PresenterEvent>::with_user_event().build()?;
    let mut app = PresenterApp::new(None, true);
    el.run_app(&mut app)?;
    Ok(())
}
