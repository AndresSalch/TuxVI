use std::sync::OnceLock;
use std::sync::mpsc::{SyncSender, sync_channel};

use ash::vk;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::platform::wayland::EventLoopBuilderExtWayland;
use winit::platform::x11::EventLoopBuilderExtX11;
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use winit::window::{Window, WindowAttributes, WindowId};

struct PresentFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

struct PresenterApp {
    rx: std::sync::mpsc::Receiver<PresentFrame>,
    window: Option<Window>,
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
}

impl ApplicationHandler for PresenterApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = WindowAttributes::default().with_title("TuxVI");
        let Ok(win) = event_loop.create_window(attrs) else { return };
        let Ok(vk) = super::context() else { return };
        let Ok(dh) = win.display_handle() else { return };
        let Ok(wh) = win.window_handle() else { return };
        // SAFETY: creating Vulkan surface from valid winit display and window handles.
        let Ok(surface) = (unsafe {
            ash_window::create_surface(&vk.entry, &vk.instance, dh.as_raw(), wh.as_raw(), None)
        }) else {
            return;
        };
        let size = win.inner_size();
        let extent = vk::Extent2D {
            width: size.width.max(1),
            height: size.height.max(1),
        };
        let sc_loader = ash::khr::swapchain::Device::new(&vk.instance, &vk.device);
        let sc_info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count(2)
            .image_format(vk::Format::B8G8R8A8_UNORM)
            .image_color_space(vk::ColorSpaceKHR::SRGB_NONLINEAR)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(vk::PresentModeKHR::FIFO)
            .clipped(true);
        // SAFETY: valid SwapchainCreateInfoKHR on initialized surface and device.
        if let Ok(swapchain) = unsafe { sc_loader.create_swapchain(&sc_info, None) } {
            self.images = unsafe { sc_loader.get_swapchain_images(swapchain) }.unwrap_or_default();
            self.swapchain = swapchain;
            self.surface = surface;
            self.extent = extent;
        }
        self.window = Some(win);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if matches!(event, WindowEvent::CloseRequested) {
            event_loop.exit();
        }
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        while let Ok(frame) = self.rx.try_recv() {
            self.blit_frame(&frame);
        }
    }
}

impl PresenterApp {
    fn blit_frame(&self, frame: &PresentFrame) {
        if self.swapchain == vk::SwapchainKHR::null() || self.images.is_empty() {
            return;
        }
        let Ok(vk) = super::context() else { return };
        let sc_loader = ash::khr::swapchain::Device::new(&vk.instance, &vk.device);
        // SAFETY: acquiring next swapchain image.
        let Ok((idx, _)) = (unsafe {
            sc_loader.acquire_next_image(self.swapchain, u64::MAX, vk::Semaphore::null(), vk::Fence::null())
        }) else {
            return;
        };
        let dst_img = self.images[idx as usize];
        let Ok(staging) = vk.import_host_buffer(
            frame.rgba.as_ptr() as *mut _,
            frame.rgba.len() as u64,
            vk::BufferUsageFlags::TRANSFER_SRC,
        ) else {
            return;
        };
        let w = frame.width.min(self.extent.width);
        let h = frame.height.min(self.extent.height);
        let _ = vk.run_one_shot(|dev, cmd| {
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
            let dep1 = vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&to_dst));
            // SAFETY: transitioning swapchain image layout to TRANSFER_DST_OPTIMAL.
            unsafe { dev.cmd_pipeline_barrier2(cmd, &dep1) };

            let copy = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
            // SAFETY: copying RGBA staging buffer to swapchain image.
            unsafe {
                dev.cmd_copy_buffer_to_image(cmd, staging.buffer, dst_img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[copy]);
            }

            let to_present = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::BOTTOM_OF_PIPE)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .image(dst_img)
                .subresource_range(range);
            let dep2 = vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&to_present));
            // SAFETY: transitioning swapchain image layout to PRESENT_SRC_KHR.
            unsafe { dev.cmd_pipeline_barrier2(cmd, &dep2) };
        });
        vk.destroy_host_buffer(staging);

        let swapchains = [self.swapchain];
        let indices = [idx];
        let present_info = vk::PresentInfoKHR::default()
            .swapchains(&swapchains)
            .image_indices(&indices);
        // SAFETY: presenting rendered swapchain image.
        let _ = unsafe { sc_loader.queue_present(vk.graphics_queue, &present_info) };
    }
}

static PRESENTER: OnceLock<SyncSender<PresentFrame>> = OnceLock::new();

pub(crate) fn present_rgba(width: u32, height: u32, rgba: &[u8]) {
    let tx = PRESENTER.get_or_init(|| {
        let (tx, rx) = sync_channel::<PresentFrame>(2);
        std::thread::Builder::new()
            .name("victory-present".into())
            .spawn(move || {
                let mut builder = EventLoop::builder();
                EventLoopBuilderExtWayland::with_any_thread(&mut builder, true);
                EventLoopBuilderExtX11::with_any_thread(&mut builder, true);
                let Ok(el) = builder.build() else { return };
                let mut app = PresenterApp {
                    rx,
                    window: None,
                    surface: vk::SurfaceKHR::null(),
                    swapchain: vk::SwapchainKHR::null(),
                    images: Vec::new(),
                    extent: vk::Extent2D { width: 1280, height: 720 },
                };
                let _ = el.run_app(&mut app);
            })
            .expect("spawning victory-present thread");
        tx
    });
    let _ = tx.try_send(PresentFrame {
        width,
        height,
        rgba: rgba.to_vec(),
    });
}
