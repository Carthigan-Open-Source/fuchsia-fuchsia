// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error, anyhow};
use ash::vk;
use fidl::endpoints::{ClientEnd, Proxy, create_endpoints};
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fidl_fuchsia_ui_composition as ui_comp;
use fuchsia_component::client::connect_to_protocol;
use fuchsia_scenic::flatland::IdGenerator;
use fuchsia_scenic::{
    BufferCollectionTokenPair, duplicate_buffer_collection_import_token,
    duplicate_buffer_collection_token,
};
use fuchsia_trace as ftrace;
use std::ffi::c_char;
use std::fmt::Write as _;

use crate::PresentNeeded;
use crate::debug_font::{
    COLOR_SUBRESOURCE_RANGE, Color, DebugFont, FENCE_WAIT_TIMEOUT_NS,
    FuchsiaBufferCollectionLoader, FuchsiaExternalSemaphoreLoader, GLYPH_WIDTH,
    find_memory_type_index, image_barrier,
};
use crate::overlay::{DIAGNOSTIC_LINE_COUNT, HudLine, OverlayDisplayMode};

/// Width in pixels of the offscreen overlay Vulkan framebuffer.
pub const OVERLAY_BUFFER_WIDTH: u32 = 480;

/// Height in pixels of the offscreen overlay Vulkan framebuffer.
pub const OVERLAY_BUFFER_HEIGHT: u32 = 276;

/// Minimum allowed overlay opacity (`10%`), keeping the HUD legible when faded.
pub const MIN_OVERLAY_OPACITY: f32 = 0.10;

/// Maximum allowed overlay opacity (`100%`, fully opaque).
pub const MAX_OVERLAY_OPACITY: f32 = 1.00;

/// Default overlay opacity (`100%`, fully opaque) when first shown.
pub const DEFAULT_OVERLAY_OPACITY: f32 = 1.00;

const OVERLAY_BUFFER_WIDTH_I32: i32 = OVERLAY_BUFFER_WIDTH as i32;
const OVERLAY_BUFFER_HEIGHT_I32: i32 = OVERLAY_BUFFER_HEIGHT as i32;

/// Height of the top header bar inside the `480x276` overlay buffer.
pub(crate) const HEADER_BUF_HEIGHT: i32 = 46;

/// Visual rectangle of the `[X]` close button inside the `480x276` overlay buffer.
pub(crate) const CLOSE_BUTTON_BUF_X: i32 = 434;
pub(crate) const CLOSE_BUTTON_BUF_Y: i32 = 5;
pub(crate) const CLOSE_BUTTON_BUF_W: i32 = 40;
pub(crate) const CLOSE_BUTTON_BUF_H: i32 = 36;

/// Secondary close-confirmation dialog button rectangles inside the `480x276` overlay buffer.
pub(crate) const CONFIRM_CLOSE_BTN_BUF_X: i32 = 64;
pub(crate) const CONFIRM_CANCEL_BTN_BUF_X: i32 = 256;
pub(crate) const CONFIRM_BTN_BUF_Y: i32 = 132;
pub(crate) const CONFIRM_BTN_BUF_W: i32 = 160;
pub(crate) const CONFIRM_BTN_BUF_H: i32 = 56;

/// Bottom bar geometry inside the `480x276` overlay buffer.
pub(crate) const BOTTOM_BAR_BUF_Y: i32 = 232;
pub(crate) const BOTTOM_BAR_BUF_H: i32 = 44;

/// Visual slider track and thumb geometry inside the bottom bar.
pub(crate) const SLIDER_TRACK_BUF_X: i32 = 92;
pub(crate) const SLIDER_TRACK_BUF_Y: i32 = 250;
pub(crate) const SLIDER_TRACK_BUF_W: i32 = 324;
pub(crate) const SLIDER_TRACK_BUF_H: i32 = 8;
pub(crate) const SLIDER_THUMB_BUF_W: i32 = 16;
pub(crate) const SLIDER_THUMB_BUF_H: i32 = 24;

const HEADER_TEXT_X: i32 = 10;
const HEADER_TITLE_Y: i32 = 6;
const HEADER_SUBTITLE_Y: i32 = 30;

const CONFIRM_PROMPT_X: i32 = 130;
const CONFIRM_PROMPT_LINE1_Y: i32 = 68;
const CONFIRM_PROMPT_LINE2_Y: i32 = 94;

const BODY_TEXT_X: i32 = 12;
const BODY_TEXT_START_Y: i32 = 54;
const BODY_TEXT_LINE_STEP_Y: i32 = 22;
const BODY_TEXT_BOTTOM_MARGIN: i32 = 4;
const BODY_TEXT_MIN_VISIBLE_H: i32 = 14;

const BOTTOM_BAR_ACCENT_BORDER_H: i32 = 2;
const OPACITY_LABEL_X: i32 = 12;
const BOTTOM_BAR_TEXT_OFFSET_Y: i32 = 15;

const SLIDER_THUMB_OFFSET_Y: i32 = 10;
const SLIDER_PCT_LABEL_X: i32 = 432;
const SLIDER_PCT_LABEL_MAX_CHARS: i32 = 4;
const SLIDER_STRIP_PAD_X: i32 = 4;
const SLIDER_STRIP_PAD_Y: i32 = 2;

/// Dirty strip cleared and redrawn on slider-only opacity updates, derived from the slider thumb's
/// leftmost overhang (`SLIDER_TRACK_BUF_X - SLIDER_THUMB_BUF_W / 2`) and the `"100%"` percentage
/// label's right edge (`SLIDER_PCT_LABEL_X + 4 * GLYPH_WIDTH`).
const SLIDER_STRIP_BUF_X: i32 = SLIDER_TRACK_BUF_X - SLIDER_THUMB_BUF_W / 2 - SLIDER_STRIP_PAD_X;
const SLIDER_STRIP_BUF_Y: i32 = BOTTOM_BAR_BUF_Y + SLIDER_THUMB_OFFSET_Y - SLIDER_STRIP_PAD_Y;
const SLIDER_STRIP_BUF_W: i32 =
    (SLIDER_PCT_LABEL_X + SLIDER_PCT_LABEL_MAX_CHARS * (GLYPH_WIDTH as i32) + 8)
        - SLIDER_STRIP_BUF_X;
const SLIDER_STRIP_BUF_H: i32 = SLIDER_THUMB_BUF_H + 2 * SLIDER_STRIP_PAD_Y;

const _: () = assert!(SLIDER_STRIP_BUF_X == 80);
const _: () = assert!(SLIDER_STRIP_BUF_Y == 240);
const _: () = assert!(SLIDER_STRIP_BUF_W == 388);
const _: () = assert!(SLIDER_STRIP_BUF_H == 28);
const _: () = assert!(
    SLIDER_STRIP_BUF_X <= SLIDER_TRACK_BUF_X - SLIDER_THUMB_BUF_W / 2
        && SLIDER_STRIP_BUF_X + SLIDER_STRIP_BUF_W
            >= SLIDER_TRACK_BUF_X + SLIDER_TRACK_BUF_W + SLIDER_THUMB_BUF_W / 2
        && SLIDER_STRIP_BUF_X + SLIDER_STRIP_BUF_W
            >= SLIDER_PCT_LABEL_X + SLIDER_PCT_LABEL_MAX_CHARS * (GLYPH_WIDTH as i32)
);

/// Clamps finite opacity values into `[MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY]`, falling back
/// to [`DEFAULT_OVERLAY_OPACITY`] for non-finite inputs (`NaN` / infinity).
#[inline]
pub(crate) fn sanitize_opacity(opacity: f32) -> f32 {
    if opacity.is_finite() {
        opacity.clamp(MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY)
    } else {
        DEFAULT_OVERLAY_OPACITY
    }
}

/// Triple-buffered sysmem image count: one buffer displayed by Scenic, one in flight in a pending
/// `Flatland::Present`, and one free for the next render (e.g. during interactive opacity slider
/// drags).
const IMAGE_COUNT: usize = 3;
const VK_API_VERSION: u32 = vk::make_api_version(0, 1, 1, 0);
const FRAMEBUFFER_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenderedFrameKey {
    pub mode: OverlayDisplayMode,
    pub confirm_close: bool,
    pub hud_generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BufferSlotState {
    pub rendered_frame: Option<RenderedFrameKey>,
    pub rendered_opacity_pct: Option<u8>,
    pub release_fence_pending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BufferAction {
    /// The currently bound buffer already holds the requested frame and opacity.
    Skip { buf_idx: usize },
    /// The next buffer already holds the requested frame and opacity (and its Scenic release fence
    /// has signaled), so re-bind it without re-recording GPU commands.
    Rebind { buf_idx: usize },
    /// Redraw only the dynamic slider control strip in `buf_idx` (preserving existing contents).
    SliderOnly { buf_idx: usize },
    /// Clear and redraw the entire overlay into `buf_idx`.
    Full { buf_idx: usize },
    /// The next buffer's Scenic release fence has not signaled yet; defer rendering until it
    /// signals.
    Defer { buf_idx: usize },
}

/// Selects the target buffer and render action for `(frame_key, opacity_pct)`.
///
/// If the currently bound buffer already matches both `frame_key` and `opacity_pct`, it is reused
/// as-is (`Skip`). Otherwise we advance to the next ring slot so we never overwrite a buffer
/// Scenic may still be reading. If that slot's Scenic release fence has not signaled yet, rendering
/// is deferred (`Defer`) until an async fence wait wakes the controller. Once free, a slot whose
/// contents already match `frame_key` and `opacity_pct` is rebound directly (`Rebind`), a slot
/// matching `frame_key` at a different opacity gets an in-place slider redraw (`SliderOnly`), and
/// any other slot gets a full clear and redraw (`Full`).
pub(crate) fn select_buffer<const N: usize>(
    slots: &[BufferSlotState; N],
    current_idx: usize,
    is_bound: bool,
    frame_key: RenderedFrameKey,
    opacity_pct: u8,
) -> BufferAction {
    let cur = current_idx % N;
    if is_bound
        && slots[cur].rendered_frame == Some(frame_key)
        && slots[cur].rendered_opacity_pct == Some(opacity_pct)
    {
        return BufferAction::Skip { buf_idx: cur };
    }

    let next = if is_bound { (cur + 1) % N } else { cur };
    if slots[next].release_fence_pending {
        return BufferAction::Defer { buf_idx: next };
    }

    if slots[next].rendered_frame == Some(frame_key) {
        if slots[next].rendered_opacity_pct == Some(opacity_pct) {
            BufferAction::Rebind { buf_idx: next }
        } else {
            BufferAction::SliderOnly { buf_idx: next }
        }
    } else {
        BufferAction::Full { buf_idx: next }
    }
}

/// Outcome of a renderer frame update attempt.
pub(crate) enum RenderOutcome {
    /// Rendering completed (or was skipped because cached pixels were up to date);
    /// `present_needed` indicates whether Flatland commands were enqueued and require a
    /// `Flatland::Present`.
    Rendered { present_needed: PresentNeeded },
    /// The next framebuffer's Scenic release fence has not signaled yet; caller should wait
    /// asynchronously on `release_fence` and retry once signaled.
    Deferred { release_fence: zx::Event },
}

/// Renderer abstraction implemented by [`FlatlandOverlayRenderer`] and test fakes.
pub(crate) trait OverlayRenderer {
    fn render_and_attach(
        &mut self,
        flatland: &ui_comp::FlatlandProxy,
        overlay_transform_id: &ui_comp::TransformId,
        overlay_layer_id: &ui_comp::LayerId,
        params: &OverlayRenderParams<'_>,
    ) -> Result<RenderOutcome, Error>;

    fn release(self: Box<Self>, flatland: &ui_comp::FlatlandProxy) -> Result<(), Error>;
}

struct SysmemBufferCollection {
    vulkan_token: ClientEnd<fsysmem2::BufferCollectionTokenMarker>,
    import_token: ui_comp::BufferCollectionImportToken,
}

struct ImageMemory {
    image: vk::Image,
    device_memory: vk::DeviceMemory,
    command_fence: vk::Fence,
    fence_in_flight: bool,
    signal_semaphore: vk::Semaphore,
    acquire_fence: Option<zx::Event>,
    scenic_release_fence: Option<zx::Event>,
    rendered_frame: Option<RenderedFrameKey>,
    rendered_opacity_pct: Option<u8>,
}

impl ImageMemory {
    const fn null() -> Self {
        Self {
            image: vk::Image::null(),
            device_memory: vk::DeviceMemory::null(),
            command_fence: vk::Fence::null(),
            fence_in_flight: false,
            signal_semaphore: vk::Semaphore::null(),
            acquire_fence: None,
            scenic_release_fence: None,
            rendered_frame: None,
            rendered_opacity_pct: None,
        }
    }
}

/// Manages triple-buffered Vulkan sysmem-backed `vk::Image`s and renders the diagnostic overlay HUD
/// on the GPU using `DebugFont` (`vkCmdClearColorImage` + `vkCmdBlitImage`).
pub(crate) struct FlatlandOverlayRenderer {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    queue: vk::Queue,
    queue_family_index: u32,
    semaphore_loader: FuchsiaExternalSemaphoreLoader,
    command_pool: vk::CommandPool,
    command_buffers: Vec<vk::CommandBuffer>,
    framebuffers: Vec<ImageMemory>,
    debug_font: DebugFont,
    image_ids: [ui_comp::ImageId; IMAGE_COUNT],
    current_buffer_index: usize,
    cached_base_frame: Option<RenderedFrameKey>,
    cached_base_blits: Vec<vk::ImageBlit>,
    blit_scratch: Vec<vk::ImageBlit>,
    layer_configured: bool,
    last_dest_size: Option<(u32, u32)>,
    last_translation: Option<(i32, i32)>,
    last_applied_opacity: Option<u8>,
    last_blend_is_opaque: Option<bool>,
    last_bound_buffer_index: Option<usize>,
}

impl Drop for FlatlandOverlayRenderer {
    fn drop(&mut self) {
        let command_fences: Vec<vk::Fence> = self
            .framebuffers
            .iter()
            .filter(|fb| fb.fence_in_flight && fb.command_fence != vk::Fence::null())
            .map(|fb| fb.command_fence)
            .collect();
        if !command_fences.is_empty() {
            // SAFETY: Every fence in `command_fences` is an in-flight `vk::Fence` created on
            // `self.device` and not destroyed until `destroy_framebuffers` below. We use a
            // bounded wait (`FENCE_WAIT_TIMEOUT_NS`) rather than unbounded `device_wait_idle()` so
            // a stalled GPU never hangs the host event loop; on timeout we leak the Vulkan device
            // rather than destroying in-use resources.
            let wait_res = unsafe {
                self.device.wait_for_fences(&command_fences, true, FENCE_WAIT_TIMEOUT_NS)
            };
            if let Err(e) = wait_res {
                log::warn!(
                    "Timed out or failed waiting for overlay command fences during drop ({e:?}); \
                     skipping Vulkan resource destruction to avoid blocking or destroying live work"
                );
                return;
            }
        }
        // SAFETY: All submitted GPU command buffers referencing `debug_font`, `framebuffers`, and
        // `command_pool` have signaled their `command_fence`s above (or never submitted when
        // `fence_in_flight` is false), and `Drop` runs at most once.
        unsafe {
            self.debug_font.destroy(&self.device);
            Self::destroy_framebuffers(&self.device, &self.framebuffers);
            if !self.command_buffers.is_empty() {
                self.device.free_command_buffers(self.command_pool, &self.command_buffers);
            }
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

impl OverlayRenderer for FlatlandOverlayRenderer {
    fn render_and_attach(
        &mut self,
        flatland: &ui_comp::FlatlandProxy,
        overlay_transform_id: &ui_comp::TransformId,
        overlay_layer_id: &ui_comp::LayerId,
        params: &OverlayRenderParams<'_>,
    ) -> Result<RenderOutcome, Error> {
        FlatlandOverlayRenderer::render_and_attach(
            self,
            flatland,
            overlay_transform_id,
            overlay_layer_id,
            params,
        )
    }

    fn release(self: Box<Self>, flatland: &ui_comp::FlatlandProxy) -> Result<(), Error> {
        FlatlandOverlayRenderer::release(*self, flatland)
    }
}

impl FlatlandOverlayRenderer {
    /// Initializes a Vulkan instance/device, uploads the `DebugFont` atlas, allocates a
    /// triple-buffered sysmem2 collection shared with Scenic, and registers the Flatland2 images.
    ///
    /// # Errors
    ///
    /// Returns an error if `fuchsia.sysmem2.Allocator` / `fuchsia.ui.composition.Allocator`
    /// buffer collection negotiation fails, Vulkan instance/device creation fails, no graphics
    /// queue family supports blitting into `R8G8B8A8_UNORM`, `DebugFont` atlas upload fails, or
    /// `Flatland::CreateImage2` fails.
    pub(crate) async fn new(
        flatland: &ui_comp::FlatlandProxy,
        id_generator: &mut IdGenerator,
    ) -> Result<Self, Error> {
        ftrace::duration!(c"gfx", c"FlatlandOverlayRenderer::new");
        // Negotiate the shared sysmem2 token with Scenic before creating bare Vulkan handles so
        // dropping this future at an `.await` never leaks live Vulkan objects.
        let sysmem_collection = Self::create_sysmem_buffer_collection(IMAGE_COUNT).await?;
        // Fuchsia's `libvulkan.so` loader defers connecting to `fuchsia.vulkan.loader.Loader` and
        // loading an ICD until `vkCreateInstance()` runs below.
        let entry = ash::Entry::linked();
        let instance = Self::create_instance(&entry)?;
        let init_res =
            Self::init_with_instance(entry, &instance, flatland, id_generator, sysmem_collection);
        if init_res.is_err() {
            // SAFETY: `init_with_instance` only constructs `Self` (which owns `instance`) on
            // `Ok`, so on `Err` `instance` has no other owner and no live child `VkDevice`.
            unsafe {
                instance.destroy_instance(None);
            }
        }
        init_res
    }

    fn init_with_instance(
        entry: ash::Entry,
        instance: &ash::Instance,
        flatland: &ui_comp::FlatlandProxy,
        id_generator: &mut IdGenerator,
        sysmem_collection: SysmemBufferCollection,
    ) -> Result<Self, Error> {
        let (physical_device, queue_family_index) = Self::find_suitable_physical_device(instance)?;
        let (device, queue) = Self::create_device(instance, physical_device, queue_family_index)?;
        let device_res = Self::init_with_device(
            entry,
            instance.clone(),
            device.clone(),
            physical_device,
            queue,
            queue_family_index,
            flatland,
            id_generator,
            sysmem_collection,
        );
        if device_res.is_err() {
            // SAFETY: Pre-submit failures leave no in-flight GPU work on `device` (and
            // `DebugFont::new` already waited for its upload fence or timed out after 10s), so we
            // destroy `device` once without an unbounded `device_wait_idle()`.
            unsafe {
                device.destroy_device(None);
            }
        }
        device_res
    }

    #[allow(clippy::too_many_arguments)]
    fn init_with_device(
        entry: ash::Entry,
        instance: ash::Instance,
        device: ash::Device,
        physical_device: vk::PhysicalDevice,
        queue: vk::Queue,
        queue_family_index: u32,
        flatland: &ui_comp::FlatlandProxy,
        id_generator: &mut IdGenerator,
        sysmem_collection: SysmemBufferCollection,
    ) -> Result<Self, Error> {
        let semaphore_loader = FuchsiaExternalSemaphoreLoader::new(&instance, &device);
        // SAFETY: `instance` and `physical_device` are valid handles from `create_instance` and
        // `find_suitable_physical_device`.
        let mem_props = unsafe { instance.get_physical_device_memory_properties(physical_device) };
        let (command_pool, command_buffers) =
            Self::create_command_buffers(&device, queue_family_index, (IMAGE_COUNT + 1) as u32)?;

        let cleanup_command_pool = |dev: &ash::Device| {
            // SAFETY: No command buffers from `command_pool` are in flight when initialization
            // fails before `Self` is returned.
            unsafe {
                dev.free_command_buffers(command_pool, &command_buffers);
                dev.destroy_command_pool(command_pool, None);
            }
        };

        let upload_fence_info = vk::FenceCreateInfo::default();
        // SAFETY: `device` is a live `ash::Device` and `upload_fence_info` has no `p_next` chain.
        let upload_fence = match unsafe { device.create_fence(&upload_fence_info, None) } {
            Ok(fence) => fence,
            Err(e) => {
                cleanup_command_pool(&device);
                return Err(anyhow!("create Vulkan upload fence failed: {e:?}"));
            }
        };

        let debug_font_res =
            DebugFont::new(&device, &mem_props, queue, command_buffers[IMAGE_COUNT], upload_fence);
        let mut debug_font = match debug_font_res {
            Ok(font) => {
                // SAFETY: `DebugFont::new` waited for `upload_fence` to signal, and `upload_fence`
                // is not used again.
                unsafe {
                    device.destroy_fence(upload_fence, None);
                }
                font
            }
            Err(e) => {
                cleanup_command_pool(&device);
                return Err(e.context("initialize Vulkan DebugFont atlas"));
            }
        };

        let import_token = sysmem_collection.import_token;
        let framebuffers = match Self::allocate_vulkan_framebuffers(
            &instance,
            &device,
            &mem_props,
            OVERLAY_BUFFER_WIDTH,
            OVERLAY_BUFFER_HEIGHT,
            IMAGE_COUNT,
            sysmem_collection.vulkan_token,
        ) {
            Ok(fbs) => fbs,
            Err(e) => {
                // SAFETY: `debug_font` upload completed before `DebugFont::new` returned `Ok`, and
                // no work has been submitted against it since.
                unsafe {
                    debug_font.destroy(&device);
                }
                cleanup_command_pool(&device);
                return Err(e.context("allocate sysmem-backed Vulkan framebuffers"));
            }
        };

        // Perform all fallible Flatland2 image creations before constructing `Self` so `Drop`
        // never runs on a partially initialized renderer.
        let image_ids: [ui_comp::ImageId; IMAGE_COUNT] = std::array::from_fn(|_| {
            ui_comp::ImageId { value: id_generator.next_content_id().value }
        });
        let image_props = ui_comp::ImageProperties {
            size: Some(fmath::SizeU { width: OVERLAY_BUFFER_WIDTH, height: OVERLAY_BUFFER_HEIGHT }),
            ..Default::default()
        };
        for (idx, image_id) in image_ids.iter().enumerate() {
            let create_res = (|| -> Result<(), Error> {
                let dup_token = duplicate_buffer_collection_import_token(&import_token)?;
                flatland
                    .create_image2(image_id, dup_token, idx as u32, &image_props)
                    .context("Flatland::CreateImage2")
            })();
            if let Err(e) = create_res {
                for prev_id in &image_ids[..idx] {
                    let _ = flatland.release_image2(prev_id);
                }
                Self::destroy_framebuffers(&device, &framebuffers);
                // SAFETY: `debug_font` has no in-flight GPU work and `Self` will not be constructed.
                unsafe {
                    debug_font.destroy(&device);
                }
                cleanup_command_pool(&device);
                return Err(e);
            }
        }

        Ok(Self {
            _entry: entry,
            instance,
            device,
            queue,
            queue_family_index,
            semaphore_loader,
            command_pool,
            command_buffers,
            framebuffers,
            debug_font,
            image_ids,
            current_buffer_index: 0,
            cached_base_frame: None,
            cached_base_blits: Vec::with_capacity(512),
            blit_scratch: Vec::with_capacity(512),
            layer_configured: false,
            last_dest_size: None,
            last_translation: None,
            last_applied_opacity: None,
            last_blend_is_opaque: None,
            last_bound_buffer_index: None,
        })
    }

    fn create_instance(entry: &ash::Entry) -> Result<ash::Instance, Error> {
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"diagnostic_overlay")
            .application_version(vk::make_api_version(0, 1, 0, 0))
            .engine_name(c"escher_debug_font_rs")
            .engine_version(vk::make_api_version(0, 1, 0, 0))
            .api_version(VK_API_VERSION);

        let ext_names: [*const c_char; 2] = [
            vk::KHR_EXTERNAL_MEMORY_CAPABILITIES_NAME.as_ptr(),
            vk::KHR_EXTERNAL_SEMAPHORE_CAPABILITIES_NAME.as_ptr(),
        ];

        let create_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&ext_names);

        // SAFETY: `app_info` and `ext_names` remain valid for the duration of `create_instance`,
        // and all extension name pointers are valid static NUL-terminated C strings.
        unsafe {
            entry
                .create_instance(&create_info, None)
                .map_err(|e| anyhow!("vkCreateInstance failed: {e:?}"))
        }
    }

    fn find_suitable_physical_device(
        instance: &ash::Instance,
    ) -> Result<(vk::PhysicalDevice, u32), Error> {
        // SAFETY: `instance` is a live `ash::Instance` created by `create_instance`.
        let physical_devices = unsafe {
            instance
                .enumerate_physical_devices()
                .map_err(|e| anyhow!("vkEnumeratePhysicalDevices failed: {e:?}"))?
        };

        for &pd in &physical_devices {
            // SAFETY: `pd` was returned by `enumerate_physical_devices` on `instance`.
            let queue_families =
                unsafe { instance.get_physical_device_queue_family_properties(pd) };
            // `vkCmdBlitImage` requires a queue family with `VK_QUEUE_GRAPHICS_BIT`.
            let Some(qfi) = queue_families
                .iter()
                .position(|qf| {
                    qf.queue_count > 0 && qf.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                })
                .map(|idx| idx as u32)
            else {
                continue;
            };

            // SAFETY: `pd` is a valid physical device on `instance`.
            let fmt_props =
                unsafe { instance.get_physical_device_format_properties(pd, FRAMEBUFFER_FORMAT) };
            let required_features = vk::FormatFeatureFlags::TRANSFER_SRC
                | vk::FormatFeatureFlags::BLIT_SRC
                | vk::FormatFeatureFlags::TRANSFER_DST
                | vk::FormatFeatureFlags::BLIT_DST;
            if fmt_props.optimal_tiling_features.contains(required_features) {
                return Ok((pd, qfi));
            }
        }

        Err(anyhow!("No suitable Vulkan physical device found for diagnostic_overlay"))
    }

    fn create_device(
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
        queue_family_index: u32,
    ) -> Result<(ash::Device, vk::Queue), Error> {
        let priorities = [1.0_f32];
        let queue_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family_index)
            .queue_priorities(&priorities)];

        let ext_names: [*const c_char; 6] = [
            vk::EXT_QUEUE_FAMILY_FOREIGN_NAME.as_ptr(),
            vk::FUCHSIA_BUFFER_COLLECTION_NAME.as_ptr(),
            vk::FUCHSIA_EXTERNAL_MEMORY_NAME.as_ptr(),
            vk::FUCHSIA_EXTERNAL_SEMAPHORE_NAME.as_ptr(),
            vk::KHR_EXTERNAL_MEMORY_NAME.as_ptr(),
            vk::KHR_EXTERNAL_SEMAPHORE_NAME.as_ptr(),
        ];

        let create_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_info)
            .enabled_extension_names(&ext_names);

        // SAFETY: `physical_device` is a valid device on `instance`, `queue_family_index` was
        // validated in `find_suitable_physical_device`, and `queue_info`/`ext_names` outlive the
        // call.
        let device = unsafe {
            instance
                .create_device(physical_device, &create_info, None)
                .map_err(|e| anyhow!("vkCreateDevice failed: {e:?}"))?
        };
        // SAFETY: `device` was just created with 1 queue at `(queue_family_index, 0)`.
        let queue = unsafe { device.get_device_queue(queue_family_index, 0) };
        Ok((device, queue))
    }

    fn create_command_buffers(
        device: &ash::Device,
        queue_family_index: u32,
        count: u32,
    ) -> Result<(vk::CommandPool, Vec<vk::CommandBuffer>), Error> {
        let pool_info =
            vk::CommandPoolCreateInfo::default().queue_family_index(queue_family_index).flags(
                vk::CommandPoolCreateFlags::TRANSIENT
                    | vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER,
            );
        // SAFETY: `device` is a live `ash::Device` and `queue_family_index` is valid on `device`.
        let pool = unsafe {
            device
                .create_command_pool(&pool_info, None)
                .map_err(|e| anyhow!("vkCreateCommandPool failed: {e:?}"))?
        };
        let alloc_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(count);
        // SAFETY: `pool` is a valid command pool on `device` and `count > 0`.
        let cbs = match unsafe { device.allocate_command_buffers(&alloc_info) } {
            Ok(cbs) => cbs,
            Err(e) => {
                // SAFETY: `pool` has no allocated command buffers because allocation failed.
                unsafe {
                    device.destroy_command_pool(pool, None);
                }
                return Err(anyhow!("vkAllocateCommandBuffers failed: {e:?}"));
            }
        };
        Ok((pool, cbs))
    }

    async fn create_sysmem_buffer_collection(
        image_count: usize,
    ) -> Result<SysmemBufferCollection, Error> {
        ftrace::duration!(c"gfx", c"FlatlandOverlayRenderer::create_sysmem_buffer_collection");
        let _ = image_count;
        let sysmem_allocator = connect_to_protocol::<fsysmem2::AllocatorMarker>()
            .context("connect to fuchsia.sysmem2.Allocator")?;
        let _ =
            sysmem_allocator.set_debug_client_info(&fsysmem2::AllocatorSetDebugClientInfoRequest {
                name: Some("diagnostic_overlay_vk".to_string()),
                id: Some(fuchsia_runtime::process_self().koid()?.raw_koid()),
                ..Default::default()
            });

        let (token_client, token_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        sysmem_allocator.allocate_shared_collection(
            fsysmem2::AllocatorAllocateSharedCollectionRequest {
                token_request: Some(token_server),
                ..Default::default()
            },
        )?;

        let mut token_proxy = token_client.into_proxy();
        let vulkan_token = duplicate_buffer_collection_token(&mut token_proxy)
            .await
            .context("duplicate sysmem token for Vulkan")?;

        let scenic_token = ClientEnd::<fsysmem2::BufferCollectionTokenMarker>::new(
            token_proxy
                .into_channel()
                .map_err(|_| anyhow!("into_channel failed"))?
                .into_zx_channel(),
        );

        let import_export_tokens = BufferCollectionTokenPair::new();
        let scenic_allocator = connect_to_protocol::<ui_comp::AllocatorMarker>()
            .context("connect to fuchsia.ui.composition.Allocator")?;
        scenic_allocator
            .register_buffer_collection(ui_comp::RegisterBufferCollectionArgs {
                export_token: Some(import_export_tokens.export_token),
                buffer_collection_token2: Some(scenic_token),
                ..Default::default()
            })
            .await
            .context("register_buffer_collection FIDL")?
            .map_err(|e| anyhow!("register_buffer_collection failed: {e:?}"))?;

        Ok(SysmemBufferCollection { vulkan_token, import_token: import_export_tokens.import_token })
    }

    fn allocate_vulkan_framebuffers(
        instance: &ash::Instance,
        device: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        width: u32,
        height: u32,
        image_count: usize,
        vulkan_token: ClientEnd<fsysmem2::BufferCollectionTokenMarker>,
    ) -> Result<Vec<ImageMemory>, Error> {
        ftrace::duration!(c"gfx", c"FlatlandOverlayRenderer::allocate_vulkan_framebuffers");
        let vk_image_create_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(FRAMEBUFFER_FORMAT)
            .extent(vk::Extent3D { width, height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        let color_spaces = [vk::SysmemColorSpaceFUCHSIA::default()
            .color_space(fimages2::ColorSpace::Srgb.into_primitive())];

        let format_constraints = [vk::ImageFormatConstraintsInfoFUCHSIA::default()
            .image_create_info(vk_image_create_info)
            .required_format_features(
                vk::FormatFeatureFlags::TRANSFER_DST | vk::FormatFeatureFlags::BLIT_DST,
            )
            .sysmem_pixel_format(0)
            .color_spaces(&color_spaces)];

        // Omit `max_buffer_count` so sysmem can satisfy any additional camping buffers requested
        // by Scenic or the display controller without failing collection allocation.
        let image_constraints = vk::ImageConstraintsInfoFUCHSIA::default()
            .format_constraints(&format_constraints)
            .buffer_collection_constraints(
                vk::BufferCollectionConstraintsInfoFUCHSIA::default()
                    .min_buffer_count(image_count as u32),
            );

        let collection_create_info = vk::BufferCollectionCreateInfoFUCHSIA {
            collection_token: vulkan_token.into_channel().into_raw(),
            ..Default::default()
        };

        let loader = FuchsiaBufferCollectionLoader::new(instance, device);
        // SAFETY: `device` is a live `ash::Device` and `collection_create_info` holds a valid
        // Zircon sysmem2 token handle transferred from `vulkan_token`.
        let vk_collection =
            unsafe { loader.create_buffer_collection(&collection_create_info, None) }
                .map_err(|e| anyhow!("vkCreateBufferCollectionFUCHSIA failed: {e:?}"))?;

        let alloc_res = (|| -> Result<Vec<ImageMemory>, Error> {
            // SAFETY: `vk_collection` is a valid buffer collection on `device` and
            // `image_constraints` borrows `format_constraints` and `color_spaces` for this call.
            unsafe {
                loader.set_buffer_collection_image_constraints(vk_collection, &image_constraints)
            }
            .map_err(|e| anyhow!("vkSetBufferCollectionImageConstraintsFUCHSIA failed: {e:?}"))?;

            // SAFETY: `vk_collection` is a valid collection with constraints set above.
            let collection_props =
                unsafe { loader.get_buffer_collection_properties(vk_collection) }
                    .map_err(|e| anyhow!("vkGetBufferCollectionPropertiesFUCHSIA failed: {e:?}"))?;

            let memory_type_index = find_memory_type_index(
                mem_props,
                collection_props.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
            )
            .ok_or_else(|| anyhow!("no valid memory type for sysmem buffer collection"))?;

            let mut framebuffers = Vec::with_capacity(image_count);
            for index in 0..image_count as u32 {
                // Push a null-initialized slot before populating handles so a single
                // `destroy_framebuffers` call cleans up any partial failure cleanly.
                framebuffers.push(ImageMemory::null());
                let slot = framebuffers.last_mut().expect("just pushed framebuffer slot");

                let mut collection_img_info = vk::BufferCollectionImageCreateInfoFUCHSIA::default()
                    .collection(vk_collection)
                    .index(index);
                let img_info = vk_image_create_info.push_next(&mut collection_img_info);
                // SAFETY: `device` is live and `img_info` borrows `collection_img_info` for a
                // valid `vk_collection` and buffer `index`.
                slot.image = match unsafe { device.create_image(&img_info, None) } {
                    Ok(img) => img,
                    Err(e) => {
                        Self::destroy_framebuffers(device, &framebuffers);
                        return Err(anyhow!(
                            "vkCreateImage for sysmem buffer {index} failed: {e:?}"
                        ));
                    }
                };
                // SAFETY: `slot.image` was just created on `device`.
                let alloc_size = unsafe { device.get_image_memory_requirements(slot.image).size };

                let mut import_mem = vk::ImportMemoryBufferCollectionFUCHSIA::default()
                    .collection(vk_collection)
                    .index(index);
                let alloc_info = vk::MemoryAllocateInfo::default()
                    .push_next(&mut import_mem)
                    .allocation_size(alloc_size)
                    .memory_type_index(memory_type_index);
                // SAFETY: `alloc_info` borrows `import_mem` for a valid `vk_collection` and
                // `index`, and `memory_type_index` was validated against `collection_props`.
                slot.device_memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
                    Ok(mem) => mem,
                    Err(e) => {
                        Self::destroy_framebuffers(device, &framebuffers);
                        return Err(anyhow!(
                            "vkAllocateMemory for sysmem buffer {index} failed: {e:?}"
                        ));
                    }
                };
                // SAFETY: `slot.image` and `slot.device_memory` are valid unbound handles
                // imported from the same sysmem collection index.
                if let Err(e) =
                    unsafe { device.bind_image_memory(slot.image, slot.device_memory, 0) }
                {
                    Self::destroy_framebuffers(device, &framebuffers);
                    return Err(anyhow!(
                        "vkBindImageMemory for sysmem buffer {index} failed: {e:?}"
                    ));
                }
                let fence_info = vk::FenceCreateInfo::default();
                // SAFETY: `device` is a live `ash::Device`.
                slot.command_fence = match unsafe { device.create_fence(&fence_info, None) } {
                    Ok(f) => f,
                    Err(e) => {
                        Self::destroy_framebuffers(device, &framebuffers);
                        return Err(anyhow!("vkCreateFence for buffer {index} failed: {e:?}"));
                    }
                };
                let sem_info = vk::SemaphoreCreateInfo::default();
                // SAFETY: `device` is a live `ash::Device`.
                slot.signal_semaphore = match unsafe { device.create_semaphore(&sem_info, None) } {
                    Ok(s) => s,
                    Err(e) => {
                        Self::destroy_framebuffers(device, &framebuffers);
                        return Err(anyhow!("vkCreateSemaphore (signal) {index} failed: {e:?}"));
                    }
                };
            }
            Ok(framebuffers)
        })();

        // SAFETY: `vk_collection` is no longer needed once all images and memories are bound,
        // and is destroyed exactly once here.
        unsafe {
            loader.destroy_buffer_collection(vk_collection, None);
        }

        alloc_res
    }

    fn destroy_framebuffers(device: &ash::Device, framebuffers: &[ImageMemory]) {
        // SAFETY: Callers ensure all GPU work referencing `framebuffers` has completed (or
        // failed before submission), and null handles are skipped so partially initialized slots
        // clean up safely.
        unsafe {
            for fb in framebuffers {
                if fb.signal_semaphore != vk::Semaphore::null() {
                    device.destroy_semaphore(fb.signal_semaphore, None);
                }
                if fb.command_fence != vk::Fence::null() {
                    device.destroy_fence(fb.command_fence, None);
                }
                if fb.image != vk::Image::null() {
                    device.destroy_image(fb.image, None);
                }
                if fb.device_memory != vk::DeviceMemory::null() {
                    device.free_memory(fb.device_memory, None);
                }
            }
        }
    }

    /// Releases all Flatland2 `ImageId`s owned by this renderer so `Self` can be dropped when the
    /// overlay is dismissed, freeing all sysmem VMOs and Vulkan resources.
    pub(crate) fn release(self, flatland: &ui_comp::FlatlandProxy) -> Result<(), Error> {
        for image_id in &self.image_ids {
            flatland.release_image2(image_id).context("release diagnostic overlay image")?;
        }
        Ok(())
    }

    fn poll_slot_release_fence(fb: &mut ImageMemory, buf_idx: usize) -> Result<(), Error> {
        if let Some(event) = &fb.scenic_release_fence {
            match event.wait_one(zx::Signals::EVENT_SIGNALED, zx::MonotonicInstant::INFINITE_PAST) {
                zx::WaitResult::Ok(_) => {
                    fb.scenic_release_fence = None;
                }
                zx::WaitResult::TimedOut(_) => {}
                zx::WaitResult::Canceled(_) => {
                    return Err(anyhow!(
                        "poll Scenic release fence for buffer {buf_idx}: handle canceled"
                    ));
                }
                zx::WaitResult::Err(status) => {
                    return Err(anyhow!(
                        "poll Scenic release fence for buffer {buf_idx}: {status}"
                    ));
                }
            }
        }
        Ok(())
    }

    fn take_unsignaled_wait_fence(
        acquire_fence: &mut Option<zx::Event>,
        buf_idx: usize,
    ) -> Result<Option<ui_comp::WaitFence>, Error> {
        let Some(event) = acquire_fence.as_ref() else {
            return Ok(None);
        };
        match event.wait_one(zx::Signals::EVENT_SIGNALED, zx::MonotonicInstant::INFINITE_PAST) {
            zx::WaitResult::Ok(_) => {
                *acquire_fence = None;
                Ok(None)
            }
            zx::WaitResult::TimedOut(_) => {
                let dup = event
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .context("duplicate acquire fence event")?;
                Ok(Some(ui_comp::WaitFence::Basic(dup.into_handle())))
            }
            zx::WaitResult::Canceled(_) => {
                Err(anyhow!("poll GPU acquire fence for buffer {buf_idx}: handle canceled"))
            }
            zx::WaitResult::Err(status) => {
                Err(anyhow!("poll GPU acquire fence for buffer {buf_idx}: {status}"))
            }
        }
    }

    fn record_and_submit_frame(
        &mut self,
        buf_idx: usize,
        frame_key: RenderedFrameKey,
        clamped_opacity: f32,
        hud_lines: &[HudLine; DIAGNOSTIC_LINE_COUNT],
        slider_only: bool,
    ) -> Result<(), Error> {
        ftrace::duration!(c"gfx", c"FlatlandOverlayRenderer::record_and_submit_frame", "slider_only" => slider_only);
        if slider_only {
            build_slider_control_blit_regions(
                &mut self.blit_scratch,
                frame_key.mode,
                clamped_opacity,
            );
        } else {
            if self.cached_base_frame != Some(frame_key) {
                let lines: &[HudLine] =
                    if frame_key.confirm_close { &[] } else { hud_lines.as_slice() };
                build_overlay_base_blit_regions(
                    &mut self.cached_base_blits,
                    frame_key.mode,
                    frame_key.confirm_close,
                    lines,
                );
                self.cached_base_frame = Some(frame_key);
            }
            self.blit_scratch.clear();
            self.blit_scratch.extend_from_slice(&self.cached_base_blits);
            append_slider_widgets_blits(
                &mut self.blit_scratch,
                BOTTOM_BAR_BUF_Y,
                mode_accent(frame_key.mode),
                clamped_opacity,
            );
        }

        let cb = self.command_buffers[buf_idx];
        let (image, command_fence, fence_in_flight, signal_semaphore) = {
            let fb = &self.framebuffers[buf_idx];
            (fb.image, fb.command_fence, fb.fence_in_flight, fb.signal_semaphore)
        };

        if fence_in_flight {
            // SAFETY: `command_fence` is an in-flight fence on `self.device` from the prior
            // submission into `buf_idx`.
            unsafe {
                self.device
                    .wait_for_fences(&[command_fence], true, FENCE_WAIT_TIMEOUT_NS)
                    .map_err(|e| anyhow!("vkWaitForFences failed: {e:?}"))?;
            }
            self.framebuffers[buf_idx].fence_in_flight = false;
            self.framebuffers[buf_idx].acquire_fence = None;
        }

        // `release_barrier` transitions every rendered image to `GENERAL` before handing it to
        // Scenic, so a `SliderOnly` update can start from `GENERAL` and preserve existing pixels
        // outside the slider strip.
        let old_layout =
            if slider_only { vk::ImageLayout::GENERAL } else { vk::ImageLayout::UNDEFINED };
        let acquire_barrier = image_barrier(
            image,
            old_layout,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
            vk::QUEUE_FAMILY_FOREIGN_EXT,
            self.queue_family_index,
        );
        let release_barrier = image_barrier(
            image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::GENERAL,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::empty(),
            self.queue_family_index,
            vk::QUEUE_FAMILY_FOREIGN_EXT,
        );

        let clear_rgba = Color::BodyBg.rgba();
        let clear_color = vk::ClearColorValue { float32: clear_rgba.map(|c| c as f32 / 255.0) };
        let begin_info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);

        // SAFETY: Any prior submission into `buf_idx` completed above so `cb` and `image` are
        // idle, `cb` was allocated with `RESET_COMMAND_BUFFER`, and `self.debug_font` holds a
        // valid `TRANSFER_SRC_OPTIMAL` atlas image.
        unsafe {
            self.device
                .begin_command_buffer(cb, &begin_info)
                .map_err(|e| anyhow!("vkBeginCommandBuffer failed: {e:?}"))?;
            self.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[acquire_barrier],
            );
            if !slider_only {
                self.device.cmd_clear_color_image(
                    cb,
                    image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &clear_color,
                    &[COLOR_SUBRESOURCE_RANGE],
                );
            }
            self.debug_font.submit_blit_regions(&self.device, cb, image, &self.blit_scratch);
            self.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[release_barrier],
            );
            self.device
                .end_command_buffer(cb)
                .map_err(|e| anyhow!("vkEndCommandBuffer failed: {e:?}"))?;
        }

        let acquire_event = zx::Event::create();
        let sem_event = acquire_event
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .context("duplicate acquire fence event")?;
        // SAFETY: Any prior submission completed above so `signal_semaphore` is idle, and
        // `sem_event` is a valid `zx::Event` handle consumed by `import_event`.
        unsafe {
            self.semaphore_loader.import_event(signal_semaphore, sem_event)?;
        }

        let cbs = [cb];
        let sig_sems = [signal_semaphore];
        let submit = vk::SubmitInfo::default().command_buffers(&cbs).signal_semaphores(&sig_sems);

        // SAFETY: `command_fence` is idle, `cb` is in the executable state, `signal_semaphore` is
        // a valid semaphore on `self.device`, and `self.queue` is a graphics queue on
        // `self.device`. Only set `fence_in_flight = true` after `queue_submit` succeeds so `Drop`
        // never waits on a never-submitted fence.
        unsafe {
            self.device
                .reset_fences(&[command_fence])
                .map_err(|e| anyhow!("vkResetFences failed: {e:?}"))?;
            if let Err(e) = self.device.queue_submit(self.queue, &[submit], command_fence) {
                self.framebuffers[buf_idx].rendered_frame = None;
                self.framebuffers[buf_idx].rendered_opacity_pct = None;
                return Err(anyhow!("vkQueueSubmit failed: {e:?}"));
            }
        }
        self.framebuffers[buf_idx].fence_in_flight = true;
        self.framebuffers[buf_idx].acquire_fence = Some(acquire_event);

        Ok(())
    }

    fn apply_placement(
        &mut self,
        flatland: &ui_comp::FlatlandProxy,
        overlay_transform_id: &ui_comp::TransformId,
        x: i32,
        y: i32,
    ) -> Result<PresentNeeded, Error> {
        if self.last_translation != Some((x, y)) {
            flatland
                .set_translation(overlay_transform_id, &fmath::Vec_ { x, y })
                .context("set diagnostic overlay translation")?;
            self.last_translation = Some((x, y));
            Ok(PresentNeeded::Yes)
        } else {
            Ok(PresentNeeded::No)
        }
    }

    /// Renders the overlay frame on the GPU into the next triple-buffered sysmem `vk::Image` and
    /// attaches it to `overlay_layer_id` via Flatland2 `SetLayerProperties` + `SetLayerImage`.
    pub(crate) fn render_and_attach(
        &mut self,
        flatland: &ui_comp::FlatlandProxy,
        overlay_transform_id: &ui_comp::TransformId,
        overlay_layer_id: &ui_comp::LayerId,
        params: &OverlayRenderParams<'_>,
    ) -> Result<RenderOutcome, Error> {
        ftrace::duration!(c"gfx", c"FlatlandOverlayRenderer::render_and_attach");
        let clamped_opacity = sanitize_opacity(params.opacity);
        let opacity_pct = (clamped_opacity * 100.0).round() as u8;
        let hud_generation = if params.confirm_close { 0 } else { params.hud_generation };
        let frame_key = RenderedFrameKey {
            mode: params.mode,
            confirm_close: params.confirm_close,
            hud_generation,
        };

        let is_bound = self.last_bound_buffer_index.is_some();
        let cur = self.current_buffer_index % IMAGE_COUNT;
        let cur_matches = is_bound
            && self.framebuffers[cur].rendered_frame == Some(frame_key)
            && self.framebuffers[cur].rendered_opacity_pct == Some(opacity_pct);
        if !cur_matches {
            let next = if is_bound { (cur + 1) % IMAGE_COUNT } else { cur };
            Self::poll_slot_release_fence(&mut self.framebuffers[next], next)?;
        }

        let slots: [BufferSlotState; IMAGE_COUNT] = std::array::from_fn(|idx| BufferSlotState {
            rendered_frame: self.framebuffers[idx].rendered_frame,
            rendered_opacity_pct: self.framebuffers[idx].rendered_opacity_pct,
            release_fence_pending: self.framebuffers[idx].scenic_release_fence.is_some(),
        });

        let action =
            select_buffer(&slots, self.current_buffer_index, is_bound, frame_key, opacity_pct);
        let (buf_idx, bind_image) = match action {
            BufferAction::Defer { buf_idx } => {
                let release_fence = self.framebuffers[buf_idx]
                    .scenic_release_fence
                    .as_ref()
                    .ok_or_else(|| anyhow!("missing release fence for deferred buffer {buf_idx}"))?
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .context("duplicate Scenic release fence for async wait")?;
                return Ok(RenderOutcome::Deferred { release_fence });
            }
            BufferAction::Skip { buf_idx } => (buf_idx, false),
            BufferAction::Rebind { buf_idx } => (buf_idx, true),
            BufferAction::SliderOnly { buf_idx } => {
                self.record_and_submit_frame(
                    buf_idx,
                    frame_key,
                    clamped_opacity,
                    params.hud_lines,
                    true,
                )?;
                self.framebuffers[buf_idx].rendered_frame = Some(frame_key);
                self.framebuffers[buf_idx].rendered_opacity_pct = Some(opacity_pct);
                (buf_idx, true)
            }
            BufferAction::Full { buf_idx } => {
                self.record_and_submit_frame(
                    buf_idx,
                    frame_key,
                    clamped_opacity,
                    params.hud_lines,
                    false,
                )?;
                self.framebuffers[buf_idx].rendered_frame = Some(frame_key);
                self.framebuffers[buf_idx].rendered_opacity_pct = Some(opacity_pct);
                (buf_idx, true)
            }
        };
        self.current_buffer_index = buf_idx;

        let mut present_needed = PresentNeeded::No;
        let (x, y, dest_w, dest_h) =
            compute_overlay_placement(params.display_size, params.custom_origin);

        let is_opaque = opacity_pct >= 100;
        let applied_opacity = f32::from(opacity_pct) / 100.0;
        let mut layer_props = ui_comp::LayerProperties::default();
        let mut update_layer_props = false;
        if !self.layer_configured {
            layer_props.composition_mode = Some(ui_comp::CompositionMode::Image);
            self.layer_configured = true;
            update_layer_props = true;
        }
        if self.last_dest_size != Some((dest_w, dest_h)) {
            layer_props.display_rect =
                Some(fmath::RectU { x: 0, y: 0, width: dest_w, height: dest_h });
            self.last_dest_size = Some((dest_w, dest_h));
            update_layer_props = true;
        }
        if self.last_applied_opacity != Some(opacity_pct) {
            layer_props.opacity = Some(applied_opacity);
            self.last_applied_opacity = Some(opacity_pct);
            update_layer_props = true;
        }
        if self.last_blend_is_opaque != Some(is_opaque) {
            layer_props.blend_mode = Some(if is_opaque {
                ui_comp::BlendMode2::Replace
            } else {
                ui_comp::BlendMode2::StraightAlpha
            });
            self.last_blend_is_opaque = Some(is_opaque);
            update_layer_props = true;
        }
        if update_layer_props {
            flatland
                .set_layer_properties(overlay_layer_id, &layer_props)
                .context("set diagnostic overlay layer properties")?;
            present_needed = PresentNeeded::Yes;
        }

        if bind_image {
            let wait_fence = Self::take_unsignaled_wait_fence(
                &mut self.framebuffers[buf_idx].acquire_fence,
                buf_idx,
            )?;
            let release_event = zx::Event::create();
            let for_scenic = release_event
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .context("duplicate release fence event")?;
            let signal_fence = Some(ui_comp::SignalFence::Basic(for_scenic.into_handle()));
            flatland
                .set_layer_image(
                    overlay_layer_id,
                    &self.image_ids[buf_idx],
                    wait_fence,
                    signal_fence,
                )
                .context("set diagnostic overlay layer image")?;
            self.framebuffers[buf_idx].scenic_release_fence = Some(release_event);
            self.last_bound_buffer_index = Some(buf_idx);
            present_needed = PresentNeeded::Yes;
        }

        if self.apply_placement(flatland, overlay_transform_id, x, y)?.is_yes() {
            present_needed = PresentNeeded::Yes;
        }
        Ok(RenderOutcome::Rendered { present_needed })
    }
}

/// Parameters describing the HUD frame state and placement for [`FlatlandOverlayRenderer`].
pub(crate) struct OverlayRenderParams<'a> {
    /// Logical display size in pixels used to compute clamped overlay placement.
    pub display_size: fmath::SizeU,
    /// Optional user-dragged top-left origin in logical display coordinates (`None` centers near
    /// the top of the screen).
    pub custom_origin: Option<(i32, i32)>,
    /// Current [`OverlayDisplayMode`] controlling the header banner color, title, and subtitle.
    pub mode: OverlayDisplayMode,
    /// When `true`, renders the close-confirmation dialog instead of `hud_lines`.
    pub confirm_close: bool,
    /// Requested overlay opacity in `[MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY]`.
    pub opacity: f32,
    /// Monotonic generation counter for `hud_lines`; callers must increment this whenever
    /// `hud_lines` changes so cached base blits are invalidated (ignored while `confirm_close` is
    /// `true`).
    pub hud_generation: u64,
    /// Diagnostic text lines rendered in the card body when `confirm_close` is `false`.
    pub hud_lines: &'a [HudLine; DIAGNOSTIC_LINE_COUNT],
}

/// Computes the clamped logical placement `(x, y, dest_w, dest_h)` of the HUD card inside
/// `display_size`.
pub fn compute_overlay_placement(
    display_size: fmath::SizeU,
    custom_origin: Option<(i32, i32)>,
) -> (i32, i32, u32, u32) {
    // Enforce a `320x240` floor so uninitialized `0x0` display sizes still produce a legible
    // `280x160` card, and cap at `i32::MAX` so coordinate casts never wrap negative.
    let disp_w = display_size.width.clamp(320, i32::MAX as u32);
    let disp_h = display_size.height.clamp(240, i32::MAX as u32);
    let margin_x = (disp_w / 16).max(12);
    let dest_w = disp_w.saturating_sub(margin_x * 2).max(280);
    let dest_h =
        ((dest_w as u64 * OVERLAY_BUFFER_HEIGHT as u64) / OVERLAY_BUFFER_WIDTH as u64) as u32;
    let dest_h = dest_h.min(disp_h.saturating_sub(24)).max(160);

    let max_x = disp_w.saturating_sub(dest_w) as i32;
    let max_y = disp_h.saturating_sub(dest_h) as i32;
    let (x, y) = match custom_origin {
        Some((cx, cy)) => (cx.clamp(0, max_x), cy.clamp(0, max_y)),
        None => {
            let default_x = ((disp_w.saturating_sub(dest_w)) / 2) as i32;
            let default_y = (disp_h / 12).min(disp_h.saturating_sub(dest_h) / 2).max(12) as i32;
            (default_x.clamp(0, max_x), default_y.clamp(0, max_y))
        }
    };

    (x, y, dest_w, dest_h)
}

#[inline]
pub(crate) const fn mode_accent(mode: OverlayDisplayMode) -> Color {
    match mode {
        OverlayDisplayMode::ActiveCountdown { remaining_presses: 1, .. } => Color::AccentRed,
        OverlayDisplayMode::ActiveCountdown { .. } => Color::AccentOrange,
        OverlayDisplayMode::Rebooting => Color::AccentReboot,
        OverlayDisplayMode::DiagnosticsIdle | OverlayDisplayMode::Hidden => Color::AccentIdle,
    }
}

/// Populates `regions` with all base `vk::ImageBlit` commands required to render the HUD card
/// into the fixed `480x276` (`OVERLAY_BUFFER_WIDTH x OVERLAY_BUFFER_HEIGHT`) buffer, excluding the
/// dynamic opacity slider widgets.
pub(crate) fn build_overlay_base_blit_regions(
    regions: &mut Vec<vk::ImageBlit>,
    mode: OverlayDisplayMode,
    confirm_close: bool,
    lines: &[HudLine],
) {
    regions.clear();
    let accent = mode_accent(mode);

    DebugFont::append_rect_blit(regions, 0, 0, OVERLAY_BUFFER_WIDTH_I32, HEADER_BUF_HEIGHT, accent);

    let (title, subtitle) = if confirm_close {
        ("Close diagnostic overlay?", "Confirm below to close or cancel to keep open")
    } else {
        (mode.banner_title(), mode.banner_subtitle())
    };
    DebugFont::append_text_blit_regions(
        regions,
        title,
        vk::Offset2D { x: HEADER_TEXT_X, y: HEADER_TITLE_Y },
        1,
        2,
        Color::White,
        accent,
    );
    DebugFont::append_text_blit_regions(
        regions,
        subtitle,
        vk::Offset2D { x: HEADER_TEXT_X, y: HEADER_SUBTITLE_Y },
        1,
        1,
        Color::Cream,
        accent,
    );

    DebugFont::append_button_blits(
        regions,
        CLOSE_BUTTON_BUF_X,
        CLOSE_BUTTON_BUF_Y,
        CLOSE_BUTTON_BUF_W,
        CLOSE_BUTTON_BUF_H,
        Color::CloseBtnBg,
        Color::White,
        Color::White,
        "X",
    );

    if confirm_close {
        for (y, prompt) in [
            (CONFIRM_PROMPT_LINE1_Y, "Are you sure you want to close"),
            (CONFIRM_PROMPT_LINE2_Y, "the diagnostic overlay window?"),
        ] {
            DebugFont::append_text_blit_regions(
                regions,
                prompt,
                vk::Offset2D { x: CONFIRM_PROMPT_X, y },
                1,
                2,
                Color::White,
                Color::BodyBg,
            );
        }
        DebugFont::append_button_blits(
            regions,
            CONFIRM_CLOSE_BTN_BUF_X,
            CONFIRM_BTN_BUF_Y,
            CONFIRM_BTN_BUF_W,
            CONFIRM_BTN_BUF_H,
            Color::ConfirmYesBg,
            Color::White,
            Color::White,
            "Close",
        );
        DebugFont::append_button_blits(
            regions,
            CONFIRM_CANCEL_BTN_BUF_X,
            CONFIRM_BTN_BUF_Y,
            CONFIRM_BTN_BUF_W,
            CONFIRM_BTN_BUF_H,
            Color::ConfirmNoBg,
            Color::White,
            Color::White,
            "Cancel",
        );
    } else {
        let mut y = BODY_TEXT_START_Y;
        let glyph_w = GLYPH_WIDTH as i32;
        for line in lines {
            if y + BODY_TEXT_MIN_VISIBLE_H > BOTTOM_BAR_BUF_Y - BODY_TEXT_BOTTOM_MARGIN {
                break;
            }
            let s = line.as_str();
            let (prefix, rest) = s.find(':').map_or(("", s), |idx| s.split_at(idx + 1));
            DebugFont::append_text_blit_regions(
                regions,
                prefix,
                vk::Offset2D { x: BODY_TEXT_X, y },
                1,
                2,
                Color::Cyan,
                Color::BodyBg,
            );
            DebugFont::append_text_blit_regions(
                regions,
                rest,
                vk::Offset2D { x: BODY_TEXT_X + (prefix.len() as i32) * glyph_w, y },
                1,
                2,
                Color::BodyText,
                Color::BodyBg,
            );
            y += BODY_TEXT_LINE_STEP_Y;
        }
    }

    DebugFont::append_rect_blit(
        regions,
        0,
        BOTTOM_BAR_BUF_Y,
        OVERLAY_BUFFER_WIDTH_I32,
        BOTTOM_BAR_BUF_H,
        Color::BottomBarBg,
    );
    DebugFont::append_rect_blit(
        regions,
        0,
        BOTTOM_BAR_BUF_Y,
        OVERLAY_BUFFER_WIDTH_I32,
        BOTTOM_BAR_ACCENT_BORDER_H,
        accent,
    );
    DebugFont::append_text_blit_regions(
        regions,
        "Opacity:",
        vk::Offset2D { x: OPACITY_LABEL_X, y: BOTTOM_BAR_BUF_Y + BOTTOM_BAR_TEXT_OFFSET_Y },
        1,
        2,
        Color::Cyan,
        Color::BottomBarBg,
    );

    DebugFont::append_border_blits(
        regions,
        0,
        0,
        OVERLAY_BUFFER_WIDTH_I32,
        OVERLAY_BUFFER_HEIGHT_I32,
        accent,
    );
}

pub(crate) fn append_slider_widgets_blits(
    regions: &mut Vec<vk::ImageBlit>,
    bar_y: i32,
    accent: Color,
    clamped_opacity: f32,
) {
    let pct = (clamped_opacity * 100.0).round().clamp(0.0, 100.0) as u32;
    let mut pct_line = HudLine::new();
    let _ = write!(&mut pct_line, "{pct:3}%");
    DebugFont::append_text_blit_regions(
        regions,
        pct_line.as_str(),
        vk::Offset2D { x: SLIDER_PCT_LABEL_X, y: bar_y + BOTTOM_BAR_TEXT_OFFSET_Y },
        1,
        2,
        Color::White,
        Color::BottomBarBg,
    );

    let norm_t = ((clamped_opacity - MIN_OVERLAY_OPACITY)
        / (MAX_OVERLAY_OPACITY - MIN_OVERLAY_OPACITY))
        .clamp(0.0, 1.0);
    let fill_w = ((SLIDER_TRACK_BUF_W as f32) * norm_t).round() as i32;
    DebugFont::append_rect_blit(
        regions,
        SLIDER_TRACK_BUF_X,
        SLIDER_TRACK_BUF_Y,
        SLIDER_TRACK_BUF_W,
        SLIDER_TRACK_BUF_H,
        Color::SliderTrackBg,
    );
    DebugFont::append_rect_blit(
        regions,
        SLIDER_TRACK_BUF_X,
        SLIDER_TRACK_BUF_Y,
        fill_w,
        SLIDER_TRACK_BUF_H,
        Color::SliderTrackFill,
    );

    let thumb_x = (SLIDER_TRACK_BUF_X + fill_w - SLIDER_THUMB_BUF_W / 2).max(0);
    DebugFont::append_bordered_box_blits(
        regions,
        thumb_x,
        bar_y + SLIDER_THUMB_OFFSET_Y,
        SLIDER_THUMB_BUF_W,
        SLIDER_THUMB_BUF_H,
        Color::SliderThumbBg,
        accent,
    );
}

/// Populates `regions` with the at most 12 `vk::ImageBlit` commands needed to update the dynamic
/// slider control strip (`SLIDER_STRIP_BUF_X..SLIDER_STRIP_BUF_X + SLIDER_STRIP_BUF_W`,
/// `SLIDER_STRIP_BUF_Y..SLIDER_STRIP_BUF_Y + SLIDER_STRIP_BUF_H`) in-place inside the fixed
/// `480x276` buffer when only the slider opacity percentage has changed.
pub(crate) fn build_slider_control_blit_regions(
    regions: &mut Vec<vk::ImageBlit>,
    mode: OverlayDisplayMode,
    opacity: f32,
) {
    regions.clear();
    let clamped_opacity = sanitize_opacity(opacity);

    DebugFont::append_rect_blit(
        regions,
        SLIDER_STRIP_BUF_X,
        SLIDER_STRIP_BUF_Y,
        SLIDER_STRIP_BUF_W,
        SLIDER_STRIP_BUF_H,
        Color::BottomBarBg,
    );

    append_slider_widgets_blits(regions, BOTTOM_BAR_BUF_Y, mode_accent(mode), clamped_opacity);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug_font::{ATLAS_HEIGHT, ATLAS_WIDTH};
    use crate::overlay::MAX_DIAGNOSTIC_LINE_CHARS;

    /// Nearest-neighbor CPU reference blitter applying `regions` from `atlas_pixels`
    /// (`ATLAS_WIDTH x ATLAS_HEIGHT`) into `dst_pixels` (`OVERLAY_BUFFER_WIDTH x
    /// OVERLAY_BUFFER_HEIGHT`).
    fn cpu_blit_nearest(atlas_pixels: &[u8], dst_pixels: &mut [u8], regions: &[vk::ImageBlit]) {
        let atlas_w = ATLAS_WIDTH as i32;
        let atlas_h = ATLAS_HEIGHT as i32;
        let dst_buf_w = OVERLAY_BUFFER_WIDTH_I32;
        let dst_buf_h = OVERLAY_BUFFER_HEIGHT_I32;
        for r in regions {
            let sx0 = r.src_offsets[0].x;
            let sy0 = r.src_offsets[0].y;
            let sw = r.src_offsets[1].x - sx0;
            let sh = r.src_offsets[1].y - sy0;
            let dx0 = r.dst_offsets[0].x;
            let dy0 = r.dst_offsets[0].y;
            let dw = r.dst_offsets[1].x - dx0;
            let dh = r.dst_offsets[1].y - dy0;
            assert!(sx0 >= 0 && sx0 + sw <= atlas_w && sw > 0);
            assert!(sy0 >= 0 && sy0 + sh <= atlas_h && sh > 0);
            assert!(dx0 >= 0 && dx0 + dw <= dst_buf_w && dw > 0);
            assert!(dy0 >= 0 && dy0 + dh <= dst_buf_h && dh > 0);

            for dy in 0..dh {
                let sy = sy0 + (dy * sh) / dh;
                for dx in 0..dw {
                    let sx = sx0 + (dx * sw) / dw;
                    let src_idx = ((sy * atlas_w + sx) * 4) as usize;
                    let dst_idx = (((dy0 + dy) * dst_buf_w + (dx0 + dx)) * 4) as usize;
                    dst_pixels[dst_idx..dst_idx + 4]
                        .copy_from_slice(&atlas_pixels[src_idx..src_idx + 4]);
                }
            }
        }
    }

    fn dst_pixel(dst_pixels: &[u8], x: i32, y: i32) -> [u8; 4] {
        let idx = ((y * OVERLAY_BUFFER_WIDTH_I32 + x) * 4) as usize;
        dst_pixels[idx..idx + 4].try_into().expect("4 RGBA bytes")
    }

    fn assert_regions_in_bounds(regions: &[vk::ImageBlit], case_name: &str) {
        for (idx, r) in regions.iter().enumerate() {
            assert!(
                r.src_offsets[0].x >= 0
                    && r.src_offsets[0].x < r.src_offsets[1].x
                    && r.src_offsets[1].x <= ATLAS_WIDTH as i32,
                "{case_name}: region {idx} src x out of bounds: ({}, {})..({}, {})",
                r.src_offsets[0].x,
                r.src_offsets[0].y,
                r.src_offsets[1].x,
                r.src_offsets[1].y
            );
            assert!(
                r.src_offsets[0].y >= 0
                    && r.src_offsets[0].y < r.src_offsets[1].y
                    && r.src_offsets[1].y <= ATLAS_HEIGHT as i32,
                "{case_name}: region {idx} src y out of bounds: ({}, {})..({}, {})",
                r.src_offsets[0].x,
                r.src_offsets[0].y,
                r.src_offsets[1].x,
                r.src_offsets[1].y
            );
            assert!(
                r.dst_offsets[0].x >= 0
                    && r.dst_offsets[0].x < r.dst_offsets[1].x
                    && r.dst_offsets[1].x <= OVERLAY_BUFFER_WIDTH_I32,
                "{case_name}: region {idx} dst x out of bounds: ({}, {})..({}, {})",
                r.dst_offsets[0].x,
                r.dst_offsets[0].y,
                r.dst_offsets[1].x,
                r.dst_offsets[1].y
            );
            assert!(
                r.dst_offsets[0].y >= 0
                    && r.dst_offsets[0].y < r.dst_offsets[1].y
                    && r.dst_offsets[1].y <= OVERLAY_BUFFER_HEIGHT_I32,
                "{case_name}: region {idx} dst y out of bounds: ({}, {})..({}, {})",
                r.dst_offsets[0].x,
                r.dst_offsets[0].y,
                r.dst_offsets[1].x,
                r.dst_offsets[1].y
            );
        }
    }

    #[fuchsia::test]
    fn test_cpu_blitter_rect_scaled_glyph_and_button() {
        let atlas_pixels = DebugFont::atlas_pixels();
        let mut dst =
            Color::BodyBg.rgba().repeat((OVERLAY_BUFFER_WIDTH * OVERLAY_BUFFER_HEIGHT) as usize);

        // 1. `append_rect_blit()` fills exact rectangle and leaves neighbors untouched.
        let mut regions = Vec::new();
        DebugFont::append_rect_blit(&mut regions, 10, 20, 6, 4, Color::AccentOrange);
        cpu_blit_nearest(&atlas_pixels, &mut dst, &regions);
        for y in 20..24 {
            for x in 10..16 {
                assert_eq!(dst_pixel(&dst, x, y), Color::AccentOrange.rgba());
            }
        }
        assert_eq!(dst_pixel(&dst, 9, 20), Color::BodyBg.rgba());
        assert_eq!(dst_pixel(&dst, 16, 23), Color::BodyBg.rgba());

        // 2. Scale-(1, 2) glyph `'A'` at `(40, 50)`: inner glyph spans x = 41..46 (5px wide) and
        //    y = 52..62 (10px tall, 2x vertical stretch). Top apex pixel `(x=2, y=0)` of `'A'`
        //    maps to `x = 43` and `y = 52..54` (2 rows), while `x = 44` stays `BodyBg` (catches
        //    swapped `scale_x`/`scale_y`).
        regions.clear();
        DebugFont::append_text_blit_regions(
            &mut regions,
            "A",
            vk::Offset2D { x: 40, y: 50 },
            1,
            2,
            Color::White,
            Color::BodyBg,
        );
        cpu_blit_nearest(&atlas_pixels, &mut dst, &regions);
        assert_eq!(dst_pixel(&dst, 43, 52), Color::White.rgba());
        assert_eq!(dst_pixel(&dst, 43, 53), Color::White.rgba());
        assert_eq!(dst_pixel(&dst, 44, 52), Color::BodyBg.rgba());
        assert_eq!(dst_pixel(&dst, 41, 60), Color::White.rgba());
        assert_eq!(dst_pixel(&dst, 41, 61), Color::White.rgba());

        // 3. 2x button label `"X"` centered in a `40x36` button at `(100, 100)`:
        //    `text_w = 1 * 7 * 2 = 14`, `text_h = 7 * 2 = 14`, `text_x = 113`, `text_y = 111`.
        //    Inner `'X'` spans `115..125` x `113..123`; top-left corner `(115, 113)` is `White`
        //    and top-center `(119, 113)` is `CloseBtnBg`.
        regions.clear();
        DebugFont::append_button_blits(
            &mut regions,
            100,
            100,
            40,
            36,
            Color::CloseBtnBg,
            Color::White,
            Color::White,
            "X",
        );
        cpu_blit_nearest(&atlas_pixels, &mut dst, &regions);
        assert_eq!(dst_pixel(&dst, 100, 100), Color::White.rgba());
        assert_eq!(dst_pixel(&dst, 103, 103), Color::CloseBtnBg.rgba());
        assert_eq!(dst_pixel(&dst, 115, 113), Color::White.rgba());
        assert_eq!(dst_pixel(&dst, 119, 113), Color::CloseBtnBg.rgba());
    }

    #[fuchsia::test]
    fn test_overlay_base_blit_regions_all_modes_and_close_button_isolation() {
        let atlas_pixels = DebugFont::atlas_pixels();
        // 9 lines: row 0 has no `':'` (must render in `Color::BodyText` with no `Color::Cyan`),
        // and row 8 exceeds the body height budget and must break before `BOTTOM_BAR_BUF_Y`.
        let mut full_lines = [HudLine::new(); DIAGNOSTIC_LINE_COUNT + 1];
        let _ = write!(full_lines[0], "No colon status row {}", "Y".repeat(30));
        for (i, line) in full_lines.iter_mut().enumerate().skip(1) {
            let _ = write!(line, "Row{i}: {}", "X".repeat(MAX_DIAGNOSTIC_LINE_CHARS - 6));
            assert_eq!(line.as_str().len(), MAX_DIAGNOSTIC_LINE_CHARS);
        }

        let modes = [
            OverlayDisplayMode::ActiveCountdown { remaining_presses: 1 },
            OverlayDisplayMode::ActiveCountdown { remaining_presses: 2 },
            OverlayDisplayMode::Rebooting,
            OverlayDisplayMode::DiagnosticsIdle,
        ];

        for mode in modes {
            for confirm_close in [false, true] {
                let case_name = format!("mode={mode:?}, confirm_close={confirm_close}");
                let mut regions = Vec::new();
                build_overlay_base_blit_regions(&mut regions, mode, confirm_close, &full_lines);
                append_slider_widgets_blits(&mut regions, BOTTOM_BAR_BUF_Y, mode_accent(mode), 1.0);
                assert!(!regions.is_empty(), "{case_name}: expected non-empty blit regions");
                assert_regions_in_bounds(&regions, &case_name);

                let mut dst = Color::BodyBg
                    .rgba()
                    .repeat((OVERLAY_BUFFER_WIDTH * OVERLAY_BUFFER_HEIGHT) as usize);
                cpu_blit_nearest(&atlas_pixels, &mut dst, &regions);

                // Header background pixel matches `mode_accent(mode)`.
                assert_eq!(
                    dst_pixel(&dst, 4, 4),
                    mode_accent(mode).rgba(),
                    "{case_name}: header background mismatch"
                );
                // Bottom bar top border at `BOTTOM_BAR_BUF_Y` is not overwritten by row 9.
                assert_eq!(
                    dst_pixel(&dst, 4, BOTTOM_BAR_BUF_Y),
                    mode_accent(mode).rgba(),
                    "{case_name}: bottom bar accent border overwritten"
                );

                // Verify that no header/body text blit overlaps the `[X]` close button and that
                // every pixel rendered inside the close button belongs exclusively to the button's
                // background (`CloseBtnBg`) or border/label (`White`).
                for y in CLOSE_BUTTON_BUF_Y..CLOSE_BUTTON_BUF_Y + CLOSE_BUTTON_BUF_H {
                    for x in CLOSE_BUTTON_BUF_X..CLOSE_BUTTON_BUF_X + CLOSE_BUTTON_BUF_W {
                        let px = dst_pixel(&dst, x, y);
                        assert!(
                            px == Color::CloseBtnBg.rgba() || px == Color::White.rgba(),
                            "{case_name}: unexpected pixel {px:?} at ({x}, {y}) inside close button"
                        );
                    }
                }

                if confirm_close {
                    // Body line region stays `BodyBg` (no body lines drawn under confirmation) and
                    // confirmation buttons use `ConfirmYesBg` / `ConfirmNoBg`.
                    assert_eq!(
                        dst_pixel(&dst, BODY_TEXT_X + 2, BODY_TEXT_START_Y + 2),
                        Color::BodyBg.rgba(),
                        "{case_name}: body text should be suppressed when confirm_close=true"
                    );
                    assert_eq!(
                        dst_pixel(&dst, CONFIRM_CLOSE_BTN_BUF_X + 4, CONFIRM_BTN_BUF_Y + 4),
                        Color::ConfirmYesBg.rgba(),
                        "{case_name}: Close button background mismatch"
                    );
                    assert_eq!(
                        dst_pixel(&dst, CONFIRM_CANCEL_BTN_BUF_X + 4, CONFIRM_BTN_BUF_Y + 4),
                        Color::ConfirmNoBg.rgba(),
                        "{case_name}: Cancel button background mismatch"
                    );
                } else {
                    // Colon-less row 0 renders in `BodyText` with zero `Cyan` prefix pixels.
                    let mut saw_body_text = false;
                    for y in BODY_TEXT_START_Y..BODY_TEXT_START_Y + 12 {
                        for x in BODY_TEXT_X..BODY_TEXT_X + (GLYPH_WIDTH as i32) * 8 {
                            let px = dst_pixel(&dst, x, y);
                            assert_ne!(
                                px,
                                Color::Cyan.rgba(),
                                "{case_name}: colon-less row 0 should not use Cyan prefix color"
                            );
                            if px == Color::BodyText.rgba() {
                                saw_body_text = true;
                            }
                        }
                    }
                    assert!(
                        saw_body_text,
                        "{case_name}: expected BodyText pixels in colon-less row 0"
                    );
                }
            }
        }
    }

    #[fuchsia::test]
    fn test_slider_control_blit_regions_and_sanitize_opacity() {
        assert_eq!(sanitize_opacity(0.25), 0.25);
        assert_eq!(sanitize_opacity(f32::NAN), DEFAULT_OVERLAY_OPACITY);
        assert_eq!(sanitize_opacity(f32::INFINITY), DEFAULT_OVERLAY_OPACITY);
        assert_eq!(sanitize_opacity(f32::NEG_INFINITY), DEFAULT_OVERLAY_OPACITY);
        assert_eq!(sanitize_opacity(-0.5), MIN_OVERLAY_OPACITY);
        assert_eq!(sanitize_opacity(0.0), MIN_OVERLAY_OPACITY);
        assert_eq!(sanitize_opacity(2.0), MAX_OVERLAY_OPACITY);

        // At `MIN_OVERLAY_OPACITY` (`10%`), `fill_w == 0` omits the fill rect (10 blits); at `0.55`
        // (`55%`), 3 glyphs + non-zero fill gives 11 blits; at `100%`, 4 glyphs gives 12 blits.
        let cases = [
            ("MIN_OVERLAY_OPACITY", MIN_OVERLAY_OPACITY, 10usize),
            ("0.55", 0.55, 11usize),
            ("MAX_OVERLAY_OPACITY", MAX_OVERLAY_OPACITY, 12usize),
            ("f32::NAN", f32::NAN, 12usize),
        ];
        for (name, opacity, expected_count) in cases {
            let mut regions = Vec::new();
            build_slider_control_blit_regions(
                &mut regions,
                OverlayDisplayMode::DiagnosticsIdle,
                opacity,
            );
            assert_eq!(regions.len(), expected_count, "slider blit count for {name} ({opacity})");
            assert_regions_in_bounds(&regions, name);
            for (idx, r) in regions.iter().enumerate() {
                assert!(
                    r.dst_offsets[0].x >= SLIDER_STRIP_BUF_X
                        && r.dst_offsets[1].x <= SLIDER_STRIP_BUF_X + SLIDER_STRIP_BUF_W,
                    "{name}: region {idx} dst x outside slider strip: ({}, {})..({}, {})",
                    r.dst_offsets[0].x,
                    r.dst_offsets[0].y,
                    r.dst_offsets[1].x,
                    r.dst_offsets[1].y
                );
                assert!(
                    r.dst_offsets[0].y >= SLIDER_STRIP_BUF_Y
                        && r.dst_offsets[1].y <= SLIDER_STRIP_BUF_Y + SLIDER_STRIP_BUF_H,
                    "{name}: region {idx} dst y outside slider strip: ({}, {})..({}, {})",
                    r.dst_offsets[0].x,
                    r.dst_offsets[0].y,
                    r.dst_offsets[1].x,
                    r.dst_offsets[1].y
                );
            }
        }

        // Incremental slider update from `1.0` to `0.25` and `MIN_OVERLAY_OPACITY` must match a
        // fresh full render pixel-for-pixel.
        let atlas_pixels = DebugFont::atlas_pixels();
        for target_opacity in [0.25_f32, MIN_OVERLAY_OPACITY] {
            let mut base_plus_incr = Vec::new();
            build_overlay_base_blit_regions(
                &mut base_plus_incr,
                OverlayDisplayMode::DiagnosticsIdle,
                false,
                &[],
            );
            append_slider_widgets_blits(
                &mut base_plus_incr,
                BOTTOM_BAR_BUF_Y,
                mode_accent(OverlayDisplayMode::DiagnosticsIdle),
                1.0,
            );
            let mut incr_dst = Color::BodyBg
                .rgba()
                .repeat((OVERLAY_BUFFER_WIDTH * OVERLAY_BUFFER_HEIGHT) as usize);
            cpu_blit_nearest(&atlas_pixels, &mut incr_dst, &base_plus_incr);

            let mut slider_only = Vec::new();
            build_slider_control_blit_regions(
                &mut slider_only,
                OverlayDisplayMode::DiagnosticsIdle,
                target_opacity,
            );
            cpu_blit_nearest(&atlas_pixels, &mut incr_dst, &slider_only);

            let mut full_fresh = Vec::new();
            build_overlay_base_blit_regions(
                &mut full_fresh,
                OverlayDisplayMode::DiagnosticsIdle,
                false,
                &[],
            );
            append_slider_widgets_blits(
                &mut full_fresh,
                BOTTOM_BAR_BUF_Y,
                mode_accent(OverlayDisplayMode::DiagnosticsIdle),
                target_opacity,
            );
            let mut fresh_dst = Color::BodyBg
                .rgba()
                .repeat((OVERLAY_BUFFER_WIDTH * OVERLAY_BUFFER_HEIGHT) as usize);
            cpu_blit_nearest(&atlas_pixels, &mut fresh_dst, &full_fresh);

            assert_eq!(
                incr_dst, fresh_dst,
                "incremental slider update to {target_opacity} must match full render"
            );
        }
    }

    #[fuchsia::test]
    fn test_select_buffer_table() {
        let key_a = RenderedFrameKey {
            mode: OverlayDisplayMode::ActiveCountdown { remaining_presses: 2 },
            confirm_close: false,
            hud_generation: 1,
        };
        let key_b = RenderedFrameKey {
            mode: OverlayDisplayMode::ActiveCountdown { remaining_presses: 1 },
            confirm_close: false,
            hud_generation: 1,
        };
        let key_c = RenderedFrameKey {
            mode: OverlayDisplayMode::DiagnosticsIdle,
            confirm_close: false,
            hud_generation: 1,
        };
        let empty = BufferSlotState {
            rendered_frame: None,
            rendered_opacity_pct: None,
            release_fence_pending: false,
        };

        // 1. Initial unbound buffer -> `Full` on slot 0.
        assert_eq!(
            select_buffer(&[empty; 3], 0, false, key_a, 100),
            BufferAction::Full { buf_idx: 0 }
        );

        // 2. Unchanged key and opacity on bound buffer -> `Skip`.
        let slot_a_100 = BufferSlotState {
            rendered_frame: Some(key_a),
            rendered_opacity_pct: Some(100),
            release_fence_pending: false,
        };
        assert_eq!(
            select_buffer(&[slot_a_100, empty, empty], 0, true, key_a, 100),
            BufferAction::Skip { buf_idx: 0 }
        );

        // 3. Mode change advances to next buffer -> `Full` on slot 1.
        assert_eq!(
            select_buffer(&[slot_a_100, empty, empty], 0, true, key_b, 100),
            BufferAction::Full { buf_idx: 1 }
        );

        // 4. Opacity-only change where next buffer (`current_idx = 1 -> next = 2`) already holds
        //    `key_a` -> `SliderOnly { buf_idx: 2 }`.
        let slot_b_100 = BufferSlotState {
            rendered_frame: Some(key_b),
            rendered_opacity_pct: Some(100),
            release_fence_pending: false,
        };
        assert_eq!(
            select_buffer(&[empty, slot_b_100, slot_a_100], 1, true, key_a, 55),
            BufferAction::SliderOnly { buf_idx: 2 }
        );
        // When `current_idx == 2`, next slot wraps around to 0 (`slot_a_100`) -> `SliderOnly`.
        assert_eq!(
            select_buffer(&[slot_a_100, slot_b_100, empty], 2, true, key_a, 55),
            BufferAction::SliderOnly { buf_idx: 0 }
        );

        // 5. `A, B, C, A` cycle at constant opacity (100%):
        //    - Call 1 (`A`): unbound -> `Full { buf_idx: 0 }`
        //    - Call 2 (`B`): bound at 0 -> `Full { buf_idx: 1 }`
        //    - Call 3 (`C`): bound at 1 -> `Full { buf_idx: 2 }`
        //    - Call 4 (`A`): bound at 2, wraps to 0 (holding `A` at 100%, release fence signaled)
        //      -> `Rebind { buf_idx: 0 }`.
        let slot_c_100 = BufferSlotState {
            rendered_frame: Some(key_c),
            rendered_opacity_pct: Some(100),
            release_fence_pending: false,
        };
        assert_eq!(
            select_buffer(&[empty, empty, empty], 0, false, key_a, 100),
            BufferAction::Full { buf_idx: 0 }
        );
        assert_eq!(
            select_buffer(&[slot_a_100, empty, empty], 0, true, key_b, 100),
            BufferAction::Full { buf_idx: 1 }
        );
        assert_eq!(
            select_buffer(&[slot_a_100, slot_b_100, empty], 1, true, key_c, 100),
            BufferAction::Full { buf_idx: 2 }
        );
        assert_eq!(
            select_buffer(&[slot_a_100, slot_b_100, slot_c_100], 2, true, key_a, 100),
            BufferAction::Rebind { buf_idx: 0 }
        );

        // 6. Pending unsignaled release fence on next slot -> `Defer`.
        let slot_a_pending = BufferSlotState {
            rendered_frame: Some(key_a),
            rendered_opacity_pct: Some(100),
            release_fence_pending: true,
        };
        assert_eq!(
            select_buffer(&[slot_a_pending, slot_b_100, slot_c_100], 2, true, key_a, 100),
            BufferAction::Defer { buf_idx: 0 }
        );
    }

    #[fuchsia::test]
    fn test_compute_overlay_placement_clamping() {
        // Standard portrait display (`480x800`).
        assert_eq!(
            compute_overlay_placement(fmath::SizeU { width: 480, height: 800 }, None),
            (30, 66, 420, 241)
        );

        // Minimum floor (`320x240`) and uninitialized (`0x0`).
        assert_eq!(
            compute_overlay_placement(fmath::SizeU { width: 320, height: 240 }, None),
            (20, 20, 280, 161)
        );
        assert_eq!(
            compute_overlay_placement(fmath::SizeU { width: 0, height: 0 }, None),
            (20, 20, 280, 161)
        );

        // Wide, short display (`1280x240`) hitting `dest_h` clamp (`240 - 24 = 216`) and
        // `default_y` clamp (`12`).
        assert_eq!(
            compute_overlay_placement(fmath::SizeU { width: 1280, height: 240 }, None),
            (80, 12, 1120, 216)
        );

        // In-bounds and out-of-bounds `custom_origin` clamps into `[0..=max_x, 0..=max_y]`.
        assert_eq!(
            compute_overlay_placement(fmath::SizeU { width: 480, height: 800 }, Some((25, 120))),
            (25, 120, 420, 241)
        );
        assert_eq!(
            compute_overlay_placement(fmath::SizeU { width: 480, height: 800 }, Some((-50, 9999))),
            (0, 559, 420, 241)
        );
        assert_eq!(
            compute_overlay_placement(fmath::SizeU { width: 480, height: 800 }, Some((9999, -50))),
            (60, 0, 420, 241)
        );

        // Extreme dimensions (`u32::MAX`) do not overflow `i32` casts.
        assert_eq!(
            compute_overlay_placement(fmath::SizeU { width: u32::MAX, height: u32::MAX }, None),
            (134_217_727, 178_956_970, 1_879_048_193, 1_080_452_710)
        );
    }

    #[fuchsia::test]
    fn test_take_unsignaled_wait_fence_rebind_and_signaled() {
        let ev = zx::Event::create();
        let ev_signal = ev.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup event");
        let mut acquire_fence = Some(ev);

        // Unsignaled acquire fence produces a duplicated `WaitFence` while keeping `Some`.
        let wait1 = FlatlandOverlayRenderer::take_unsignaled_wait_fence(&mut acquire_fence, 0)
            .expect("poll unsignaled acquire fence");
        assert!(matches!(wait1, Some(ui_comp::WaitFence::Basic(_))));
        assert!(acquire_fence.is_some());

        // Signaling clears `acquire_fence` to `None` and omits `WaitFence`.
        ev_signal.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED).expect("signal event");
        let wait2 = FlatlandOverlayRenderer::take_unsignaled_wait_fence(&mut acquire_fence, 0)
            .expect("poll signaled acquire fence");
        assert!(wait2.is_none());
        assert!(acquire_fence.is_none());
    }
}
