//! Vulkan 1.3 renderer: uploads a console's frames, decodes them with a compute shader and
//! scales them into a swapchain image (or an offscreen image for tests and screenshots).
//!
//! Per frame:
//! 1. copy the `u16` frame from a persistently mapped staging buffer into an `R16_UINT`
//!    image,
//! 2. compute pass: look every pixel up in the palette, into an `RGBA8` storage image, unless
//!    the frame holds colours itself,
//! 3. graphics pass (dynamic rendering): full-screen triangle into the letterboxed viewport,
//!    nearest or sharp-bilinear sampling,
//! 4. present.
//!
//! Two frames are in flight; each has its own command buffer, fence, acquire semaphore and
//! staging buffer. Shared images are guarded by pipeline barriers.

use std::ffi::{CStr, c_char};

use ash::vk;
use thiserror::Error;

use crate::layout::{Rect, Scale, View, picture_rect};

const FRAMES_IN_FLIGHT: usize = 2;
/// Size of the present shader's immediate parameters (`Params` in present.wgsl).
const PUSH_BYTES: usize = 40;
/// Entries of the palette: one for every value a pixel can have.
pub const PALETTE_ENTRIES: usize = 1 << 16;

static DECODE_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/decode.spv"));
static PRESENT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/present.spv"));

/// Renderer errors.
#[derive(Debug, Error)]
pub enum GfxError {
    #[error("cannot load the Vulkan library: {0}")]
    Loading(#[from] ash::LoadingError),
    #[error("Vulkan error: {0}")]
    Vulkan(#[from] vk::Result),
    #[error("no Vulkan 1.3 device with dynamic rendering, synchronization2 and the required queues")]
    NoDevice,
    #[error("surface creation failed: {0}")]
    Surface(String),
    #[error("{0}")]
    Other(&'static str),
}

/// Texture filtering when scaling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    Nearest,
    /// Nearest-neighbour look with anti-aliased texel edges at non-integer scales.
    #[default]
    SharpBilinear,
}

/// Presentation pacing.
///
/// The emulation thread keeps the console's frame rate, which is seldom the display's. When
/// it is slightly faster (60.0988 Hz on a 60 Hz display), FIFO's queue fills up and every
/// frame waits behind the ones queued before it. Mailbox shows the newest frame at each
/// vblank instead, which is why it is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PresentMode {
    /// Queue frames and show one per vblank (always available).
    Fifo,
    /// Show the newest frame at each vblank: no tearing, lowest latency without it. Falls
    /// back to FIFO where unsupported.
    #[default]
    Mailbox,
    /// No waiting, may tear (falls back to FIFO).
    Immediate,
}

impl PresentMode {
    /// Lower-case name, as the `--present` option spells it.
    pub fn name(self) -> &'static str {
        match self {
            PresentMode::Fifo => "fifo",
            PresentMode::Mailbox => "mailbox",
            PresentMode::Immediate => "immediate",
        }
    }
}

/// The pictures a renderer draws: `width`×`height` pixels of 16 bits, each an index into the
/// palette (see [`Renderer::set_palette`]). A console with up to 16 bits of colour per pixel
/// fills the palette with its colour space; one with fewer colours than that, with those.
///
/// A picture can also have its columns and its lines each a whole number of times as many, up
/// to `max_scale`, for a console that draws some frames finer than others: the view stays in
/// the pixels of `width`×`height`, and a finer picture fills the same area of the output, as
/// does one with another number of columns, one of `other_widths`, or of lines, one of
/// `other_heights`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source {
    pub width: u32,
    pub height: u32,
    /// At most how many times as many columns and lines a picture has.
    pub max_scale: [u32; 2],
    /// Other counts of columns that a picture can have, none above those of the largest above.
    pub other_widths: &'static [u32],
    /// Other counts of lines, more or fewer.
    pub other_heights: &'static [u32],
    /// Frames can be deep ([`Frame::deep`]).
    pub deep: bool,
}

/// A picture to draw.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    /// Its lines, one after another: an index into the palette for each pixel.
    pub pixels: &'a [u16],
    pub width: u32,
    pub height: u32,
    /// The pixels are colours of 24 bits instead, of two words each: red in the low byte of the
    /// first, green in its high byte, blue in the low byte of the second.
    pub deep: bool,
}

impl Frame<'_> {
    /// The words of a line.
    fn line_words(self) -> u32 {
        if self.deep { 2 * self.width } else { self.width }
    }
}

impl Source {
    /// Pictures of `width`×`height` pixels, all of them.
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height, max_scale: [1, 1], other_widths: &[], other_heights: &[], deep: false }
    }

    /// The size of the largest picture.
    fn max_size(self) -> (u32, u32) {
        let lines = self.height * self.max_scale[1];
        (self.width * self.max_scale[0], self.other_heights.iter().copied().fold(lines, u32::max))
    }

    /// The words of the longest line of a picture.
    fn max_line_words(self) -> u32 {
        self.max_size().0 * if self.deep { 2 } else { 1 }
    }

    /// Whether a picture is one of the source's.
    fn allows(self, Frame { width, height, deep, .. }: Frame<'_>) -> bool {
        let fits = |n: u32, of: u32, max: u32| n.is_multiple_of(of) && (1..=max).contains(&(n / of));
        (fits(width, self.width, self.max_scale[0]) || self.other_widths.contains(&width))
            && (fits(height, self.height, self.max_scale[1]) || self.other_heights.contains(&height))
            && (self.deep || !deep)
    }
}

/// Renderer options.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RendererConfig {
    pub present_mode: PresentMode,
    pub filter: Filter,
    pub scale: Scale,
    /// The part of the source that is shown, and the shape of its pixels.
    pub view: View,
    /// Enable `VK_LAYER_KHRONOS_validation` if it is installed.
    pub validation: bool,
}

impl RendererConfig {
    /// The default options, showing `view`.
    pub fn new(view: View) -> Self {
        Self {
            present_mode: PresentMode::Mailbox,
            filter: Filter::SharpBilinear,
            scale: Scale::Fit,
            view,
            validation: std::env::var_os("OK_EMU_VK_VALIDATION").is_some(),
        }
    }
}

struct Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: *mut u8,
}

struct Image {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

struct FrameRes {
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    acquired: vk::Semaphore,
    staging: Buffer,
}

struct Swapchain {
    loader: ash::khr::swapchain::Device,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    views: Vec<vk::ImageView>,
    /// One per swapchain image (signalled by the submit, waited on by present).
    rendered: Vec<vk::Semaphore>,
    format: vk::Format,
    extent: vk::Extent2D,
}

struct Offscreen {
    image: Image,
    readback: Buffer,
    extent: vk::Extent2D,
}

enum Target {
    Window { surface_loader: ash::khr::surface::Instance, surface: vk::SurfaceKHR, swapchain: Option<Swapchain> },
    Offscreen(Offscreen),
}

/// The renderer. Create it on the thread that owns the window.
pub struct Renderer {
    _entry: ash::Entry,
    instance: ash::Instance,
    pdev: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    queue_family: u32,
    memory_props: vk::PhysicalDeviceMemoryProperties,
    device_name: String,
    source: Source,
    /// The size of the frame being drawn, and whether it is deep.
    picture: (u32, u32),
    deep: bool,
    config: RendererConfig,

    cmd_pool: vk::CommandPool,
    frames: Vec<FrameRes>,
    frame: usize,

    index_image: Image,
    decoded_image: Image,
    palette: Buffer,
    nearest: vk::Sampler,
    linear: vk::Sampler,

    desc_pool: vk::DescriptorPool,
    decode_layout: vk::DescriptorSetLayout,
    present_layout: vk::DescriptorSetLayout,
    decode_set: vk::DescriptorSet,
    present_set: vk::DescriptorSet,
    decode_pipeline_layout: vk::PipelineLayout,
    present_pipeline_layout: vk::PipelineLayout,
    decode_pipeline: vk::Pipeline,
    present_pipeline: vk::Pipeline,
    present_format: vk::Format,

    target: Target,
    window_size: (u32, u32),
    swapchain_dirty: bool,
    /// Present mode of the current swapchain.
    present_mode: Option<PresentMode>,
}

impl std::fmt::Debug for Renderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Renderer").field("device", &self.device_name).finish_non_exhaustive()
    }
}

// SAFETY: the renderer owns all of its Vulkan objects; the raw mapped pointers are only
// dereferenced through `&mut self`.
unsafe impl Send for Renderer {}

impl Renderer {
    /// Create a renderer presenting to a window surface of `width`×`height` pixels.
    ///
    /// `instance_extensions` are the extensions the window system needs (from the UI
    /// backend); `create_surface` creates the surface for the new instance.
    pub fn new_windowed(
        instance_extensions: &[*const c_char],
        create_surface: impl FnOnce(&ash::Entry, &ash::Instance) -> Result<vk::SurfaceKHR, String>,
        width: u32,
        height: u32,
        source: Source,
        config: RendererConfig,
    ) -> Result<Self, GfxError> {
        let entry = load_entry()?;
        let instance = create_instance(&entry, instance_extensions, config.validation)?;
        let surface = match create_surface(&entry, &instance) {
            Ok(s) => s,
            Err(e) => {
                // SAFETY: nothing else was created from this instance yet.
                unsafe { instance.destroy_instance(None) };
                return Err(GfxError::Surface(e));
            }
        };
        let surface_loader = ash::khr::surface::Instance::new(&entry, &instance);
        let target = Target::Window { surface_loader, surface, swapchain: None };
        let mut r = Self::with_target(entry, instance, target, (width, height), source, config)?;
        r.recreate_swapchain()?;
        Ok(r)
    }

    /// Create a renderer drawing into an offscreen `width`×`height` RGBA8 image.
    pub fn new_offscreen(width: u32, height: u32, source: Source, config: RendererConfig) -> Result<Self, GfxError> {
        let entry = load_entry()?;
        let instance = create_instance(&entry, &[], config.validation)?;
        // The offscreen image is created once the device exists.
        let placeholder = Target::Offscreen(Offscreen {
            image: Image { image: vk::Image::null(), memory: vk::DeviceMemory::null(), view: vk::ImageView::null() },
            readback: Buffer {
                buffer: vk::Buffer::null(),
                memory: vk::DeviceMemory::null(),
                mapped: std::ptr::null_mut(),
            },
            extent: vk::Extent2D { width, height },
        });
        let mut r = Self::with_target(entry, instance, placeholder, (width, height), source, config)?;
        let image = r.create_image(
            width,
            height,
            vk::Format::R8G8B8A8_UNORM,
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        )?;
        let readback = r.create_buffer(
            u64::from(width) * u64::from(height) * 4,
            vk::BufferUsageFlags::TRANSFER_DST,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        r.target = Target::Offscreen(Offscreen { image, readback, extent: vk::Extent2D { width, height } });
        Ok(r)
    }

    fn with_target(
        entry: ash::Entry,
        instance: ash::Instance,
        target: Target,
        window_size: (u32, u32),
        source: Source,
        config: RendererConfig,
    ) -> Result<Self, GfxError> {
        check_view(source, &config.view);
        let surface = match &target {
            Target::Window { surface_loader, surface, .. } => Some((surface_loader, *surface)),
            Target::Offscreen(_) => None,
        };
        let (pdev, queue_family) = pick_device(&instance, surface)?;
        // SAFETY: `pdev` was enumerated from `instance`.
        let (props, memory_props) = unsafe {
            (instance.get_physical_device_properties(pdev), instance.get_physical_device_memory_properties(pdev))
        };
        let device_name = props.device_name_as_c_str().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        tracing::info!(device = %device_name, "Vulkan device selected");

        let priorities = [1.0f32];
        let queue_info =
            [vk::DeviceQueueCreateInfo::default().queue_family_index(queue_family).queue_priorities(&priorities)];
        let mut extensions: Vec<*const c_char> = Vec::new();
        if surface.is_some() {
            extensions.push(ash::khr::swapchain::NAME.as_ptr());
        }
        let mut features13 =
            vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true).synchronization2(true);
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_info)
            .enabled_extension_names(&extensions)
            .push_next(&mut features13);
        // SAFETY: valid create info; features were checked in `pick_device`.
        let device = unsafe { instance.create_device(pdev, &device_info, None)? };
        // SAFETY: the queue family was requested above.
        let queue = unsafe { device.get_device_queue(queue_family, 0) };

        let mut r = Renderer {
            _entry: entry,
            instance,
            pdev,
            device,
            queue,
            queue_family,
            memory_props,
            device_name,
            source,
            picture: (source.width, source.height),
            deep: false,
            config,
            cmd_pool: vk::CommandPool::null(),
            frames: Vec::new(),
            frame: 0,
            index_image: Image {
                image: vk::Image::null(),
                memory: vk::DeviceMemory::null(),
                view: vk::ImageView::null(),
            },
            decoded_image: Image {
                image: vk::Image::null(),
                memory: vk::DeviceMemory::null(),
                view: vk::ImageView::null(),
            },
            palette: Buffer {
                buffer: vk::Buffer::null(),
                memory: vk::DeviceMemory::null(),
                mapped: std::ptr::null_mut(),
            },
            nearest: vk::Sampler::null(),
            linear: vk::Sampler::null(),
            desc_pool: vk::DescriptorPool::null(),
            decode_layout: vk::DescriptorSetLayout::null(),
            present_layout: vk::DescriptorSetLayout::null(),
            decode_set: vk::DescriptorSet::null(),
            present_set: vk::DescriptorSet::null(),
            decode_pipeline_layout: vk::PipelineLayout::null(),
            present_pipeline_layout: vk::PipelineLayout::null(),
            decode_pipeline: vk::Pipeline::null(),
            present_pipeline: vk::Pipeline::null(),
            present_format: vk::Format::UNDEFINED,
            target,
            window_size,
            swapchain_dirty: false,
            present_mode: None,
        };
        r.create_resources()?;
        Ok(r)
    }

    /// Name of the Vulkan device in use.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Present mode of the current swapchain: the configured one, or FIFO if the surface does
    /// not support it. `None` without a swapchain (offscreen, or a window minimized since
    /// creation).
    pub fn present_mode(&self) -> Option<PresentMode> {
        self.present_mode
    }

    /// Upload the colours of the pixel values from 0 on, at most [`PALETTE_ENTRIES`] of them.
    /// Values past them keep the colours they had.
    pub fn set_palette(&mut self, palette: &[[u8; 3]]) {
        assert!(palette.len() <= PALETTE_ENTRIES);
        for (i, &[r, g, b]) in palette.iter().enumerate() {
            let word = u32::from_le_bytes([r, g, b, 0xFF]);
            // SAFETY: the palette buffer is persistently mapped and holds PALETTE_ENTRIES words.
            unsafe { (self.palette.mapped as *mut u32).add(i).write(word) };
        }
    }

    /// Bytes of the largest frame.
    fn frame_bytes(&self) -> usize {
        (self.source.max_line_words() * self.source.max_size().1) as usize * 2
    }

    /// Change scaling options.
    pub fn set_config(&mut self, config: RendererConfig) {
        check_view(self.source, &config.view);
        let present_changed = config.present_mode != self.config.present_mode;
        self.config = config;
        if present_changed {
            self.swapchain_dirty = true;
        }
    }

    pub fn config(&self) -> RendererConfig {
        self.config
    }

    /// The window was resized (size in pixels).
    pub fn resize(&mut self, width: u32, height: u32) {
        if (width, height) != self.window_size {
            self.window_size = (width, height);
            self.swapchain_dirty = true;
        }
    }

    // ------------------------------------------------------------------ resources

    fn find_memory(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32, GfxError> {
        (0..self.memory_props.memory_type_count)
            .find(|&i| {
                bits & (1 << i) != 0 && self.memory_props.memory_types[i as usize].property_flags.contains(flags)
            })
            .ok_or(GfxError::Other("no suitable memory type"))
    }

    fn create_buffer(
        &self,
        size: u64,
        usage: vk::BufferUsageFlags,
        flags: vk::MemoryPropertyFlags,
    ) -> Result<Buffer, GfxError> {
        let d = &self.device;
        // SAFETY: plain resource creation on our device; the memory is bound and mapped once.
        unsafe {
            let buffer = d.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)?;
            let req = d.get_buffer_memory_requirements(buffer);
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(self.find_memory(req.memory_type_bits, flags)?);
            let memory = d.allocate_memory(&alloc, None)?;
            d.bind_buffer_memory(buffer, memory, 0)?;
            let mapped = if flags.contains(vk::MemoryPropertyFlags::HOST_VISIBLE) {
                d.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? as *mut u8
            } else {
                std::ptr::null_mut()
            };
            Ok(Buffer { buffer, memory, mapped })
        }
    }

    fn create_image(&self, w: u32, h: u32, format: vk::Format, usage: vk::ImageUsageFlags) -> Result<Image, GfxError> {
        let d = &self.device;
        // SAFETY: plain resource creation on our device.
        unsafe {
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(format)
                .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(usage)
                .initial_layout(vk::ImageLayout::UNDEFINED);
            let image = d.create_image(&info, None)?;
            let req = d.get_image_memory_requirements(image);
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(self.find_memory(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?);
            let memory = d.allocate_memory(&alloc, None)?;
            d.bind_image_memory(image, memory, 0)?;
            let view = d.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(color_range()),
                None,
            )?;
            Ok(Image { image, memory, view })
        }
    }

    fn create_resources(&mut self) -> Result<(), GfxError> {
        let d = self.device.clone();
        // Per-frame resources.
        // SAFETY: plain object creation on our device.
        unsafe {
            self.cmd_pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(self.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let cmds = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(FRAMES_IN_FLIGHT as u32),
            )?;
            for cmd in cmds {
                let fence =
                    d.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)?;
                let acquired = d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                let staging = self.create_buffer(
                    self.frame_bytes() as u64,
                    vk::BufferUsageFlags::TRANSFER_SRC,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )?;
                self.frames.push(FrameRes { cmd, fence, acquired, staging });
            }
        }

        // Shared images and buffers, of the size of the largest frame.
        let (w, h) = self.source.max_size();
        self.index_image = self.create_image(
            self.source.max_line_words(),
            h,
            vk::Format::R16_UINT,
            vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED,
        )?;
        self.decoded_image = self.create_image(
            w,
            h,
            vk::Format::R8G8B8A8_UNORM,
            vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::SAMPLED,
        )?;
        self.palette = self.create_buffer(
            (PALETTE_ENTRIES * 4) as u64,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        // A neutral gray ramp until a real palette is uploaded.
        let ramp: Vec<[u8; 3]> = (0..PALETTE_ENTRIES).map(|i| [(i * 4) as u8; 3]).collect();
        self.set_palette(&ramp);

        // SAFETY: plain object creation on our device.
        unsafe {
            let sampler = |filter: vk::Filter| {
                vk::SamplerCreateInfo::default()
                    .mag_filter(filter)
                    .min_filter(filter)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            };
            self.nearest = d.create_sampler(&sampler(vk::Filter::NEAREST), None)?;
            self.linear = d.create_sampler(&sampler(vk::Filter::LINEAR), None)?;

            // Descriptor layouts.
            let decode_bindings = [
                layout_binding(0, vk::DescriptorType::SAMPLED_IMAGE, vk::ShaderStageFlags::COMPUTE),
                layout_binding(1, vk::DescriptorType::STORAGE_BUFFER, vk::ShaderStageFlags::COMPUTE),
                layout_binding(2, vk::DescriptorType::STORAGE_IMAGE, vk::ShaderStageFlags::COMPUTE),
            ];
            let present_bindings = [
                layout_binding(0, vk::DescriptorType::SAMPLED_IMAGE, vk::ShaderStageFlags::FRAGMENT),
                layout_binding(1, vk::DescriptorType::SAMPLER, vk::ShaderStageFlags::FRAGMENT),
                layout_binding(2, vk::DescriptorType::SAMPLER, vk::ShaderStageFlags::FRAGMENT),
            ];
            self.decode_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&decode_bindings),
                None,
            )?;
            self.present_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&present_bindings),
                None,
            )?;
            let sizes = [
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 2 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_IMAGE, descriptor_count: 1 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLER, descriptor_count: 2 },
            ];
            self.desc_pool = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default().max_sets(2).pool_sizes(&sizes),
                None,
            )?;
            let layouts = [self.decode_layout, self.present_layout];
            let sets = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.desc_pool).set_layouts(&layouts),
            )?;
            self.decode_set = sets[0];
            self.present_set = sets[1];

            let index_info = [vk::DescriptorImageInfo::default()
                .image_view(self.index_image.view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let palette_info = [vk::DescriptorBufferInfo::default().buffer(self.palette.buffer).range(vk::WHOLE_SIZE)];
            let storage_info = [vk::DescriptorImageInfo::default()
                .image_view(self.decoded_image.view)
                .image_layout(vk::ImageLayout::GENERAL)];
            let decoded_info = [vk::DescriptorImageInfo::default()
                .image_view(self.decoded_image.view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let nearest_info = [vk::DescriptorImageInfo::default().sampler(self.nearest)];
            let linear_info = [vk::DescriptorImageInfo::default().sampler(self.linear)];
            let write = |set, binding, ty| {
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(binding).descriptor_type(ty)
            };
            d.update_descriptor_sets(
                &[
                    write(self.decode_set, 0, vk::DescriptorType::SAMPLED_IMAGE).image_info(&index_info),
                    write(self.decode_set, 1, vk::DescriptorType::STORAGE_BUFFER).buffer_info(&palette_info),
                    write(self.decode_set, 2, vk::DescriptorType::STORAGE_IMAGE).image_info(&storage_info),
                    write(self.present_set, 0, vk::DescriptorType::SAMPLED_IMAGE).image_info(&decoded_info),
                    write(self.present_set, 1, vk::DescriptorType::SAMPLER).image_info(&nearest_info),
                    write(self.present_set, 2, vk::DescriptorType::SAMPLER).image_info(&linear_info),
                ],
                &[],
            );

            // Compute pipeline.
            let decode_module = shader_module(&d, DECODE_SPV)?;
            let push = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::COMPUTE).size(4)];
            self.decode_pipeline_layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&self.decode_layout))
                    .push_constant_ranges(&push),
                None,
            )?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(decode_module)
                .name(c"main");
            let pipelines = d
                .create_compute_pipelines(
                    vk::PipelineCache::null(),
                    &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(self.decode_pipeline_layout)],
                    None,
                )
                .map_err(|(_, e)| e)?;
            self.decode_pipeline = pipelines[0];
            d.destroy_shader_module(decode_module, None);

            let push =
                [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::FRAGMENT).size(PUSH_BYTES as u32)];
            self.present_pipeline_layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&self.present_layout))
                    .push_constant_ranges(&push),
                None,
            )?;
        }
        Ok(())
    }

    /// (Re)create the graphics pipeline for the current output format.
    fn ensure_present_pipeline(&mut self, format: vk::Format) -> Result<(), GfxError> {
        if self.present_format == format && self.present_pipeline != vk::Pipeline::null() {
            return Ok(());
        }
        let d = &self.device;
        // SAFETY: the device is idle when the output format changes (swapchain recreation or
        // creation); plain pipeline creation otherwise.
        unsafe {
            if self.present_pipeline != vk::Pipeline::null() {
                d.destroy_pipeline(self.present_pipeline, None);
            }
            let module = shader_module(d, PRESENT_SPV)?;
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(module)
                    .name(c"vs_main"),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(module)
                    .name(c"fs_main"),
            ];
            let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
            let assembly =
                vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let viewport = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
            let raster = vk::PipelineRasterizationStateCreateInfo::default()
                .polygon_mode(vk::PolygonMode::FILL)
                .cull_mode(vk::CullModeFlags::NONE)
                .line_width(1.0);
            let multisample =
                vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let attachments =
                [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
            let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
            let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
            let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
            let formats = [format];
            let mut rendering = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vertex_input)
                .input_assembly_state(&assembly)
                .viewport_state(&viewport)
                .rasterization_state(&raster)
                .multisample_state(&multisample)
                .color_blend_state(&blend)
                .dynamic_state(&dynamic)
                .layout(self.present_pipeline_layout)
                .push_next(&mut rendering);
            let pipelines =
                d.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None).map_err(|(_, e)| e)?;
            d.destroy_shader_module(module, None);
            self.present_pipeline = pipelines[0];
            self.present_format = format;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ swapchain

    fn recreate_swapchain(&mut self) -> Result<(), GfxError> {
        let Target::Window { surface_loader, surface, swapchain } = &mut self.target else {
            return Ok(());
        };
        let surface = *surface;
        // SAFETY: waiting for the device before destroying swapchain resources.
        unsafe { self.device.device_wait_idle()? };
        // SAFETY: queries on our physical device and surface.
        let (caps, formats, modes) = unsafe {
            (
                surface_loader.get_physical_device_surface_capabilities(self.pdev, surface)?,
                surface_loader.get_physical_device_surface_formats(self.pdev, surface)?,
                surface_loader.get_physical_device_surface_present_modes(self.pdev, surface)?,
            )
        };
        let format = formats
            .iter()
            .find(|f| {
                matches!(f.format, vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM)
                    && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
            })
            .or_else(|| formats.first())
            .copied()
            .ok_or(GfxError::Other("surface has no formats"))?;
        let wanted = match self.config.present_mode {
            PresentMode::Fifo => vk::PresentModeKHR::FIFO,
            PresentMode::Mailbox => vk::PresentModeKHR::MAILBOX,
            PresentMode::Immediate => vk::PresentModeKHR::IMMEDIATE,
        };
        let (mode, present_mode) = if modes.contains(&wanted) {
            (wanted, self.config.present_mode)
        } else {
            (vk::PresentModeKHR::FIFO, PresentMode::Fifo)
        };
        let extent = if caps.current_extent.width != u32::MAX {
            caps.current_extent
        } else {
            vk::Extent2D {
                width: self.window_size.0.clamp(caps.min_image_extent.width, caps.max_image_extent.width),
                height: self.window_size.1.clamp(caps.min_image_extent.height, caps.max_image_extent.height),
            }
        };
        if extent.width == 0 || extent.height == 0 {
            // Minimized: keep the old swapchain (if any) and try again later.
            self.swapchain_dirty = true;
            return Ok(());
        }
        let mut count = caps.min_image_count + 1;
        if caps.max_image_count > 0 {
            count = count.min(caps.max_image_count);
        }
        let old = swapchain.take();
        let loader = match &old {
            Some(sc) => sc.loader.clone(),
            None => ash::khr::swapchain::Device::new(&self.instance, &self.device),
        };
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count(count)
            .image_format(format.format)
            .image_color_space(format.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(mode)
            .clipped(true)
            .old_swapchain(old.as_ref().map_or(vk::SwapchainKHR::null(), |s| s.swapchain));
        // SAFETY: valid create info; the old swapchain is retired after the new one exists.
        let new_sc = unsafe { loader.create_swapchain(&info, None)? };
        if let Some(old) = old {
            destroy_swapchain(&self.device, old);
        }
        // SAFETY: images belong to the swapchain just created.
        let images = unsafe { loader.get_swapchain_images(new_sc)? };
        let mut views = Vec::new();
        let mut rendered = Vec::new();
        for &image in &images {
            // SAFETY: plain object creation.
            unsafe {
                views.push(
                    self.device.create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(image)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(format.format)
                            .subresource_range(color_range()),
                        None,
                    )?,
                );
                rendered.push(self.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?);
            }
        }
        tracing::info!(
            width = extent.width,
            height = extent.height,
            format = ?format.format,
            mode = ?mode,
            images = images.len(),
            "swapchain created"
        );
        if let Target::Window { swapchain, .. } = &mut self.target {
            *swapchain =
                Some(Swapchain { loader, swapchain: new_sc, images, views, rendered, format: format.format, extent });
        }
        self.present_mode = Some(present_mode);
        self.ensure_present_pipeline(format.format)?;
        self.swapchain_dirty = false;
        Ok(())
    }

    // ------------------------------------------------------------------ drawing

    /// Render one frame, which is one of the source's, and present it.
    pub fn draw(&mut self, frame: Frame<'_>) -> Result<(), GfxError> {
        let (Frame { width, height, deep, .. }, source) = (frame, self.source);
        let kind = if deep { "deep " } else { "" };
        assert!(source.allows(frame), "a {kind}{width}x{height} frame is none of {source:?}");
        assert_eq!(frame.pixels.len(), (frame.line_words() * height) as usize);
        self.picture = (width, height);
        self.deep = deep;
        if self.swapchain_dirty {
            self.recreate_swapchain()?;
            if self.swapchain_dirty {
                return Ok(()); // Minimized.
            }
        }
        if let Target::Offscreen(_) = &self.target {
            self.ensure_present_pipeline(vk::Format::R8G8B8A8_UNORM)?;
        }
        let d = self.device.clone();
        let f = self.frame;
        let fr = &self.frames[f];
        let (cmd, fence, acquired) = (fr.cmd, fr.fence, fr.acquired);
        // SAFETY: the fence belongs to this frame slot.
        unsafe { d.wait_for_fences(&[fence], true, u64::MAX)? };

        // Acquire the output image.
        let (image, view, extent, format, rendered) = match &self.target {
            Target::Window { swapchain: Some(sc), .. } => {
                // SAFETY: the semaphore is unsignalled (its last use was waited on via the fence).
                let acquired_index =
                    unsafe { sc.loader.acquire_next_image(sc.swapchain, u64::MAX, acquired, vk::Fence::null()) };
                let index = match acquired_index {
                    Ok((i, suboptimal)) => {
                        if suboptimal {
                            self.swapchain_dirty = true;
                        }
                        i as usize
                    }
                    Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                        self.swapchain_dirty = true;
                        return Ok(());
                    }
                    Err(e) => return Err(e.into()),
                };
                (sc.images[index], sc.views[index], sc.extent, sc.format, Some((index, sc.rendered[index])))
            }
            Target::Window { swapchain: None, .. } => return Ok(()),
            Target::Offscreen(o) => (o.image.image, o.image.view, o.extent, vk::Format::R8G8B8A8_UNORM, None),
        };

        // Upload the frame.
        // SAFETY: the staging buffer is mapped, holds the largest frame (checked above), and is
        // idle (fence waited).
        unsafe {
            let bytes = frame.pixels.as_ptr() as *const u8;
            std::ptr::copy_nonoverlapping(bytes, self.frames[f].staging.mapped, frame.pixels.len() * 2)
        };
        let c = &self.config;
        let rect = picture_rect(extent.width, extent.height, c.scale, &c.view);
        let srgb_target = matches!(format, vk::Format::B8G8R8A8_SRGB | vk::Format::R8G8B8A8_SRGB);
        self.record(cmd, f, image, view, extent, rect, srgb_target)?;

        // Submit.
        let wait = [vk::SemaphoreSubmitInfo::default()
            .semaphore(acquired)
            .stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)];
        let cmd_info = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
        let signal_sem = rendered.map(|(_, s)| s);
        let signal = [vk::SemaphoreSubmitInfo::default()
            .semaphore(signal_sem.unwrap_or_default())
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let mut submit = vk::SubmitInfo2::default().command_buffer_infos(&cmd_info);
        if rendered.is_some() {
            submit = submit.wait_semaphore_infos(&wait).signal_semaphore_infos(&signal);
        }
        // SAFETY: the command buffer was recorded above; the fence is reset right before use.
        unsafe {
            d.reset_fences(&[fence])?;
            d.queue_submit2(self.queue, &[submit], fence)?;
        }

        // Present.
        if let (Some((index, sem)), Target::Window { swapchain: Some(sc), .. }) = (rendered, &self.target) {
            let swapchains = [sc.swapchain];
            let indices = [index as u32];
            let waits = [sem];
            let info =
                vk::PresentInfoKHR::default().wait_semaphores(&waits).swapchains(&swapchains).image_indices(&indices);
            // SAFETY: presenting the image acquired and rendered above.
            match unsafe { sc.loader.queue_present(self.queue, &info) } {
                Ok(false) => {}
                Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => self.swapchain_dirty = true,
                Err(e) => return Err(e.into()),
            }
        }
        self.frame = (self.frame + 1) % FRAMES_IN_FLIGHT;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        cmd: vk::CommandBuffer,
        f: usize,
        target: vk::Image,
        target_view: vk::ImageView,
        extent: vk::Extent2D,
        rect: Rect,
        srgb_target: bool,
    ) -> Result<(), GfxError> {
        let d = &self.device;
        use vk::{AccessFlags2 as A, ImageLayout as L, PipelineStageFlags2 as S};
        let offscreen = matches!(self.target, Target::Offscreen(_));
        // SAFETY: recording into this frame's idle command buffer; all handles are ours.
        unsafe {
            d.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            // Index image ← staging buffer. Previous contents are discarded (UNDEFINED), but
            // the previous frame's compute reads must finish first.
            barrier(
                d,
                cmd,
                self.index_image.image,
                (S::COMPUTE_SHADER, A::NONE, L::UNDEFINED),
                (S::COPY, A::TRANSFER_WRITE, L::TRANSFER_DST_OPTIMAL),
            );
            let region = vk::BufferImageCopy::default()
                .image_subresource(
                    vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1),
                )
                .image_extent(vk::Extent3D {
                    width: self.picture.0 * if self.deep { 2 } else { 1 },
                    height: self.picture.1,
                    depth: 1,
                });
            d.cmd_copy_buffer_to_image(
                cmd,
                self.frames[f].staging.buffer,
                self.index_image.image,
                L::TRANSFER_DST_OPTIMAL,
                &[region],
            );
            barrier(
                d,
                cmd,
                self.index_image.image,
                (S::COPY, A::TRANSFER_WRITE, L::TRANSFER_DST_OPTIMAL),
                (S::COMPUTE_SHADER, A::SHADER_READ, L::SHADER_READ_ONLY_OPTIMAL),
            );
            barrier(
                d,
                cmd,
                self.decoded_image.image,
                (S::FRAGMENT_SHADER, A::NONE, L::UNDEFINED),
                (S::COMPUTE_SHADER, A::SHADER_STORAGE_WRITE, L::GENERAL),
            );

            // Decode.
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.decode_pipeline);
            d.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.decode_pipeline_layout,
                0,
                &[self.decode_set],
                &[],
            );
            let deep = u32::from(self.deep).to_le_bytes();
            d.cmd_push_constants(cmd, self.decode_pipeline_layout, vk::ShaderStageFlags::COMPUTE, 0, &deep);
            d.cmd_dispatch(cmd, self.picture.0.div_ceil(8), self.picture.1.div_ceil(8), 1);
            barrier(
                d,
                cmd,
                self.decoded_image.image,
                (S::COMPUTE_SHADER, A::SHADER_STORAGE_WRITE, L::GENERAL),
                (S::FRAGMENT_SHADER, A::SHADER_SAMPLED_READ, L::SHADER_READ_ONLY_OPTIMAL),
            );

            // Scale into the target.
            barrier(
                d,
                cmd,
                target,
                (S::COLOR_ATTACHMENT_OUTPUT, A::NONE, L::UNDEFINED),
                (S::COLOR_ATTACHMENT_OUTPUT, A::COLOR_ATTACHMENT_WRITE, L::COLOR_ATTACHMENT_OPTIMAL),
            );
            let attachment = [vk::RenderingAttachmentInfo::default()
                .image_view(target_view)
                .image_layout(L::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } })];
            let area = vk::Rect2D { offset: vk::Offset2D::default(), extent };
            d.cmd_begin_rendering(
                cmd,
                &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&attachment),
            );
            d.cmd_set_viewport(
                cmd,
                0,
                &[vk::Viewport {
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            d.cmd_set_scissor(cmd, 0, &[area]);
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.present_pipeline);
            d.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.present_pipeline_layout,
                0,
                &[self.present_set],
                &[],
            );
            let mut push = [0u8; PUSH_BYTES];
            push[0..4].copy_from_slice(&rect.width.to_le_bytes());
            push[4..8].copy_from_slice(&rect.height.to_le_bytes());
            let filter = match self.config.filter {
                Filter::Nearest => 0u32,
                Filter::SharpBilinear => 1,
            };
            push[8..12].copy_from_slice(&filter.to_le_bytes());
            push[12..16].copy_from_slice(&u32::from(srgb_target).to_le_bytes());
            // Visible part of the frame: first column and line, then column and line counts, in
            // its pixels; then the frame's size.
            let view = &self.config.view;
            let (w, h) = self.picture;
            let x = |n: u32| (n * w) as f32 / self.source.width as f32;
            let y = |n: u32| (n * h) as f32 / self.source.height as f32;
            let visible = [x(view.x), y(view.y), x(view.width), y(view.height), w as f32, h as f32];
            for (chunk, v) in push[16..40].chunks_exact_mut(4).zip(visible) {
                chunk.copy_from_slice(&v.to_le_bytes());
            }
            d.cmd_push_constants(cmd, self.present_pipeline_layout, vk::ShaderStageFlags::FRAGMENT, 0, &push);
            d.cmd_draw(cmd, 3, 1, 0, 0);
            d.cmd_end_rendering(cmd);

            if let Target::Offscreen(o) = &self.target {
                barrier(
                    d,
                    cmd,
                    target,
                    (S::COLOR_ATTACHMENT_OUTPUT, A::COLOR_ATTACHMENT_WRITE, L::COLOR_ATTACHMENT_OPTIMAL),
                    (S::COPY, A::TRANSFER_READ, L::TRANSFER_SRC_OPTIMAL),
                );
                let region = vk::BufferImageCopy::default()
                    .image_subresource(
                        vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1),
                    )
                    .image_extent(vk::Extent3D { width: extent.width, height: extent.height, depth: 1 });
                d.cmd_copy_image_to_buffer(cmd, target, L::TRANSFER_SRC_OPTIMAL, o.readback.buffer, &[region]);
                let host = [vk::BufferMemoryBarrier2::default()
                    .src_stage_mask(S::COPY)
                    .src_access_mask(A::TRANSFER_WRITE)
                    .dst_stage_mask(S::HOST)
                    .dst_access_mask(A::HOST_READ)
                    .buffer(o.readback.buffer)
                    .size(vk::WHOLE_SIZE)];
                d.cmd_pipeline_barrier2(cmd, &vk::DependencyInfo::default().buffer_memory_barriers(&host));
            } else if !offscreen {
                barrier(
                    d,
                    cmd,
                    target,
                    (S::COLOR_ATTACHMENT_OUTPUT, A::COLOR_ATTACHMENT_WRITE, L::COLOR_ATTACHMENT_OPTIMAL),
                    (S::NONE, A::NONE, L::PRESENT_SRC_KHR),
                );
            }
            d.end_command_buffer(cmd)?;
        }
        Ok(())
    }

    /// Wait for the GPU and return the offscreen image as tightly packed RGBA8.
    pub fn read_offscreen(&mut self) -> Result<Vec<u8>, GfxError> {
        let Target::Offscreen(o) = &self.target else {
            return Err(GfxError::Other("not an offscreen renderer"));
        };
        // SAFETY: after the device is idle the readback buffer holds the last frame.
        unsafe {
            self.device.device_wait_idle()?;
            let len = o.extent.width as usize * o.extent.height as usize * 4;
            Ok(std::slice::from_raw_parts(o.readback.mapped, len).to_vec())
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let d = &self.device;
        // SAFETY: everything below was created by this renderer and the device is idle.
        unsafe {
            let _ = d.device_wait_idle();
            match std::mem::replace(
                &mut self.target,
                Target::Offscreen(Offscreen {
                    image: Image {
                        image: vk::Image::null(),
                        memory: vk::DeviceMemory::null(),
                        view: vk::ImageView::null(),
                    },
                    readback: Buffer {
                        buffer: vk::Buffer::null(),
                        memory: vk::DeviceMemory::null(),
                        mapped: std::ptr::null_mut(),
                    },
                    extent: vk::Extent2D::default(),
                }),
            ) {
                Target::Window { surface_loader, surface, swapchain } => {
                    if let Some(sc) = swapchain {
                        destroy_swapchain(d, sc);
                    }
                    surface_loader.destroy_surface(surface, None);
                }
                Target::Offscreen(o) => {
                    destroy_image(d, &o.image);
                    destroy_buffer(d, &o.readback);
                }
            }
            for fr in &self.frames {
                d.destroy_fence(fr.fence, None);
                d.destroy_semaphore(fr.acquired, None);
                destroy_buffer(d, &fr.staging);
            }
            d.destroy_command_pool(self.cmd_pool, None);
            d.destroy_pipeline(self.present_pipeline, None);
            d.destroy_pipeline(self.decode_pipeline, None);
            d.destroy_pipeline_layout(self.present_pipeline_layout, None);
            d.destroy_pipeline_layout(self.decode_pipeline_layout, None);
            d.destroy_descriptor_pool(self.desc_pool, None);
            d.destroy_descriptor_set_layout(self.present_layout, None);
            d.destroy_descriptor_set_layout(self.decode_layout, None);
            d.destroy_sampler(self.nearest, None);
            d.destroy_sampler(self.linear, None);
            destroy_image(d, &self.index_image);
            destroy_image(d, &self.decoded_image);
            destroy_buffer(d, &self.palette);
            d.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

// ---------------------------------------------------------------------- helpers

/// A view shows pixels that the source has.
fn check_view(source: Source, view: &View) {
    assert!(
        view.width > 0
            && view.height > 0
            && view.x + view.width <= source.width
            && view.y + view.height <= source.height,
        "{view:?} is not a part of {source:?}"
    );
}

fn load_entry() -> Result<ash::Entry, GfxError> {
    // SAFETY: loading the system Vulkan loader; the entry is kept alive by the renderer.
    Ok(unsafe { ash::Entry::load()? })
}

fn create_instance(
    entry: &ash::Entry,
    extensions: &[*const c_char],
    validation: bool,
) -> Result<ash::Instance, GfxError> {
    let app = vk::ApplicationInfo::default()
        .application_name(c"ok-emu")
        .engine_name(c"ok-gfx")
        .api_version(vk::API_VERSION_1_3);
    const VALIDATION: &CStr = c"VK_LAYER_KHRONOS_validation";
    let mut layers: Vec<*const c_char> = Vec::new();
    if validation {
        // SAFETY: plain enumeration.
        let available = unsafe { entry.enumerate_instance_layer_properties()? };
        if available.iter().any(|l| l.layer_name_as_c_str() == Ok(VALIDATION)) {
            layers.push(VALIDATION.as_ptr());
            tracing::info!("Vulkan validation enabled");
        } else {
            tracing::warn!("validation requested but VK_LAYER_KHRONOS_validation is not installed");
        }
    }
    let info = vk::InstanceCreateInfo::default()
        .application_info(&app)
        .enabled_extension_names(extensions)
        .enabled_layer_names(&layers);
    // SAFETY: the extension and layer name pointers are valid C strings for this call.
    Ok(unsafe { entry.create_instance(&info, None)? })
}

fn pick_device(
    instance: &ash::Instance,
    surface: Option<(&ash::khr::surface::Instance, vk::SurfaceKHR)>,
) -> Result<(vk::PhysicalDevice, u32), GfxError> {
    // SAFETY: enumeration and property queries on our instance.
    let devices = unsafe { instance.enumerate_physical_devices()? };
    let mut best: Option<(u32, vk::PhysicalDevice, u32)> = None;
    for pdev in devices {
        // SAFETY: as above.
        let props = unsafe { instance.get_physical_device_properties(pdev) };
        if props.api_version < vk::API_VERSION_1_3 {
            continue;
        }
        let mut f13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut f2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut f13);
        // SAFETY: as above.
        unsafe { instance.get_physical_device_features2(pdev, &mut f2) };
        if f13.dynamic_rendering == vk::FALSE || f13.synchronization2 == vk::FALSE {
            continue;
        }
        if surface.is_some() {
            // SAFETY: as above.
            let exts = unsafe { instance.enumerate_device_extension_properties(pdev)? };
            if !exts.iter().any(|e| e.extension_name_as_c_str() == Ok(ash::khr::swapchain::NAME)) {
                continue;
            }
        }
        // SAFETY: as above.
        let families = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
        let family = families.iter().enumerate().position(|(i, q)| {
            let ok = q.queue_flags.contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE);
            let present = match surface {
                // SAFETY: as above.
                Some((loader, s)) => unsafe {
                    loader.get_physical_device_surface_support(pdev, i as u32, s).unwrap_or(false)
                },
                None => true,
            };
            ok && present
        });
        let Some(family) = family else { continue };
        // The first GPU that the system lists: Mesa's device selection layer lists the one
        // the compositor draws with first, unless DRI_PRIME or MESA_VK_DEVICE_SELECT name
        // another. In a laptop that is the integrated GPU, which drives the screen: a
        // discrete one would copy every picture to it, and be kept powered for that. A
        // CPU implementation only when there is nothing else.
        let score = u32::from(props.device_type != vk::PhysicalDeviceType::CPU);
        if best.is_none_or(|(s, _, _)| score > s) {
            best = Some((score, pdev, family as u32));
        }
    }
    best.map(|(_, p, f)| (p, f)).ok_or(GfxError::NoDevice)
}

fn shader_module(d: &ash::Device, spv: &[u8]) -> Result<vk::ShaderModule, GfxError> {
    let words = ash::util::read_spv(&mut std::io::Cursor::new(spv)).map_err(|_| GfxError::Other("bad SPIR-V"))?;
    // SAFETY: valid SPIR-V produced by naga at build time.
    Ok(unsafe { d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)? })
}

fn layout_binding(
    binding: u32,
    ty: vk::DescriptorType,
    stage: vk::ShaderStageFlags,
) -> vk::DescriptorSetLayoutBinding<'static> {
    vk::DescriptorSetLayoutBinding::default()
        .binding(binding)
        .descriptor_type(ty)
        .descriptor_count(1)
        .stage_flags(stage)
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)
}

type Sync = (vk::PipelineStageFlags2, vk::AccessFlags2, vk::ImageLayout);

fn barrier(d: &ash::Device, cmd: vk::CommandBuffer, image: vk::Image, src: Sync, dst: Sync) {
    let b = [vk::ImageMemoryBarrier2::default()
        .src_stage_mask(src.0)
        .src_access_mask(src.1)
        .old_layout(src.2)
        .dst_stage_mask(dst.0)
        .dst_access_mask(dst.1)
        .new_layout(dst.2)
        .image(image)
        .subresource_range(color_range())];
    // SAFETY: recording into a command buffer in the recording state.
    unsafe { d.cmd_pipeline_barrier2(cmd, &vk::DependencyInfo::default().image_memory_barriers(&b)) };
}

fn destroy_swapchain(d: &ash::Device, sc: Swapchain) {
    // SAFETY: the device is idle; these objects belong to the swapchain.
    unsafe {
        for &v in &sc.views {
            d.destroy_image_view(v, None);
        }
        for &s in &sc.rendered {
            d.destroy_semaphore(s, None);
        }
        sc.loader.destroy_swapchain(sc.swapchain, None);
    }
}

fn destroy_image(d: &ash::Device, img: &Image) {
    // SAFETY: the device is idle; null handles are ignored by Vulkan.
    unsafe {
        d.destroy_image_view(img.view, None);
        d.destroy_image(img.image, None);
        d.free_memory(img.memory, None);
    }
}

fn destroy_buffer(d: &ash::Device, b: &Buffer) {
    // SAFETY: the device is idle; null handles are ignored by Vulkan.
    unsafe {
        d.destroy_buffer(b.buffer, None);
        d.free_memory(b.memory, None);
    }
}
