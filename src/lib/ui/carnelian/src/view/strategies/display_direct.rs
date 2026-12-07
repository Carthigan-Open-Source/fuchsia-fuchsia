// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::app::strategies::framebuffer::{CoordinatorProxyPtr, DisplayId};
use crate::app::{Config, MessageInternal};
use crate::drawing::DisplayRotation;
use crate::render::generic::{self, Backend};
use crate::render::{Context as RenderContext, ContextInner};
use crate::view::strategies::base::{ViewStrategy, ViewStrategyPtr};
use crate::view::{
    DisplayInfo, UserInputMessage, ViewAssistantContext, ViewAssistantPtr, ViewDetails,
};
use crate::{IntPoint, IntSize, Size, ViewKey, input};
use anyhow::{Context, Error, bail, ensure};
use async_trait::async_trait;
use display_utils::{
    BufferCollectionId, EventId, INVALID_LAYER_ID, ImageId as DisplayImageId, LayerId, PixelFormat,
};
use euclid::size2;
use fidl_fuchsia_hardware_display::{
    ConfigStamp, CoordinatorCommitConfigRequest, CoordinatorListenerRequest, CoordinatorProxy,
    INVALID_CONFIG_STAMP_VALUE, VsyncAckCookie,
};
use fidl_fuchsia_hardware_display_types::{
    INVALID_DISP_ID, ImageBufferUsage, ImageMetadata, PowerMode,
};
use fuchsia_async::{self as fasync};
use fuchsia_framebuffer::sysmem::BufferCollectionAllocator;
use fuchsia_framebuffer::{FrameSet, FrameUsage, ImageId};
use fuchsia_trace::{duration, instant};
use futures::channel::mpsc::UnboundedSender;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use zx::{Event, MonotonicDuration, MonotonicInstant, Status};

type WaitEvents = BTreeMap<ImageId, (Event, EventId)>;

struct BusyImage {
    stamp: ConfigStamp,
    view_key: ViewKey,
    image_id: DisplayImageId,
    collection_id: BufferCollectionId,
}

#[derive(Default)]
struct CollectionIdGenerator {}

impl Iterator for CollectionIdGenerator {
    type Item = BufferCollectionId;

    fn next(&mut self) -> Option<BufferCollectionId> {
        static NEXT_ID_VALUE: AtomicU64 = AtomicU64::new(100);
        // NEXT_ID_VALUE only increments so it only requires atomicity, and we
        // can use Relaxed order.
        let value = NEXT_ID_VALUE.fetch_add(1, Ordering::Relaxed);
        // fetch_add wraps on overflow, which we'll use as a signal
        // that this generator is out of ids.
        if value == 0 { None } else { Some(BufferCollectionId(value)) }
    }
}
fn next_collection_id() -> BufferCollectionId {
    CollectionIdGenerator::default().next().expect("collection_id")
}

#[derive(Default)]
struct ImageIdGenerator {}

impl Iterator for ImageIdGenerator {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        // NEXT_ID only increments so it only requires atomicity, and we can
        // use Relaxed order.
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        // fetch_add wraps on overflow, which we'll use as a signal
        // that this generator is out of ids.
        if id == 0 { None } else { Some(id) }
    }
}
fn next_image_id() -> u64 {
    ImageIdGenerator::default().next().expect("image_id")
}

#[derive(Default)]
struct LayerIdGenerator {}

impl Iterator for LayerIdGenerator {
    type Item = LayerId;

    fn next(&mut self) -> Option<LayerId> {
        static NEXT_ID_VALUE: AtomicU64 = AtomicU64::new(1);
        // NEXT_ID_VALUE only increments so it only requires atomicity, and we
        // can use Relaxed order.
        let value = NEXT_ID_VALUE.fetch_add(1, Ordering::Relaxed);
        // fetch_add wraps on overflow, which we'll use as a signal
        // that this generator is out of ids.
        if value == 0 { None } else { Some(LayerId(value)) }
    }
}
fn next_layer_id() -> LayerId {
    LayerIdGenerator::default().next().expect("layer_id")
}

async fn create_and_import_event(
    coordinator: &CoordinatorProxy,
) -> Result<(Event, EventId), Error> {
    let event = Event::create();

    let their_event = event.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
    let event_id_value = event.koid()?.raw_koid();
    let event_id = EventId(event_id_value);
    coordinator.import_event(their_event, &event_id.into())?;
    Ok((event, event_id))
}

fn size_from_info(info: &fidl_fuchsia_hardware_display::Info, mode_idx: usize) -> IntSize {
    let mode = &info.modes[mode_idx];
    size2(mode.active_area.width, mode.active_area.height).to_i32()
}

fn vsync_interval_from_info(
    info: &fidl_fuchsia_hardware_display::Info,
    mode_idx: usize,
) -> MonotonicDuration {
    info.modes
        .get(mode_idx)
        .filter(|mode| mode.refresh_rate_millihertz > 0)
        .map(|mode| {
            MonotonicDuration::from_nanos(1_000_000_000_000 / mode.refresh_rate_millihertz as i64)
        })
        .unwrap_or_else(|| MonotonicDuration::from_millis(16))
}

#[derive(Debug, Clone)]
pub struct Display {
    pub coordinator: CoordinatorProxyPtr,
    pub display_id: DisplayId,
    pub info: fidl_fuchsia_hardware_display::Info,
    pub layer_id: LayerId,
    pub mode_idx: usize,
}

impl Display {
    pub async fn new(
        coordinator: CoordinatorProxyPtr,
        display_id: DisplayId,
        info: fidl_fuchsia_hardware_display::Info,
    ) -> Result<Self, Error> {
        Ok(Self { coordinator, display_id, info, layer_id: INVALID_LAYER_ID, mode_idx: 0 })
    }

    pub fn set_mode(&mut self, mode_idx: usize) -> Result<(), Error> {
        self.coordinator.set_display_mode(&self.info.id, &self.info.modes[mode_idx])?;
        self.mode_idx = mode_idx;
        Ok(())
    }

    pub async fn create_layer(&mut self) -> Result<(), Error> {
        let layer_id = next_layer_id();
        let result = self.coordinator.create_layer(&layer_id.into()).await?;
        match result {
            Ok(()) => {
                self.layer_id = layer_id.into();
                Ok(())
            }
            Err(status) => {
                bail!("Display::new(): failed to create layer {}", Status::err_from_raw(status))
            }
        }
    }

    pub fn size(&self) -> IntSize {
        size_from_info(&self.info, self.mode_idx)
    }

    pub fn pixel_format(&self) -> PixelFormat {
        self.info.pixel_format[0].into()
    }
}

struct DisplayResources {
    pub frame_set: FrameSet,
    pub image_indexes: BTreeMap<ImageId, u32>,
    pub context: RenderContext,
    pub wait_events: WaitEvents,
    pub busy_images: VecDeque<BusyImage>,
}

const RENDER_FRAME_COUNT: usize = 2;

pub(crate) struct DisplayDirectViewStrategy {
    key: ViewKey,
    display: Display,
    app_sender: UnboundedSender<MessageInternal>,
    display_rotation: DisplayRotation,
    display_resources: Option<DisplayResources>,
    drop_display_resources_task: Option<fasync::Task<()>>,
    display_resource_release_delay: std::time::Duration,
    vsync_phase: MonotonicInstant,
    vsync_interval: MonotonicDuration,
    mouse_cursor_position: Option<IntPoint>,
    pub collection_id: BufferCollectionId,
    render_frame_count: usize,
    last_config_stamp: u64,

    /// ID of the framebuffer that has been prepared for presentation.
    prepared: Option<ImageId>,

    /// ID of the framebuffer submitted in the most recent present call.
    presented: Option<ImageId>,

    /// Last confirmed power mode for this view's hosting display (shared across
    /// views on the same display, and not resynchronized across ownership loss).
    power_mode: PowerMode,

    /// Armed when leaving `PowerMode::Off` so a `request_render()` arriving
    /// before the next `OnVsync2` triggers one immediate render.
    wake_render_pending: bool,
}

impl DisplayDirectViewStrategy {
    pub async fn new(
        key: ViewKey,
        coordinator: CoordinatorProxyPtr,
        app_sender: UnboundedSender<MessageInternal>,
        info: fidl_fuchsia_hardware_display::Info,
        preferred_size: IntSize,
        power_mode: PowerMode,
    ) -> Result<ViewStrategyPtr, Error> {
        let app_config = Config::get();
        let collection_id = next_collection_id();
        let render_frame_count = app_config.buffer_count.unwrap_or(RENDER_FRAME_COUNT);

        // Find first mode with the preferred size. Use preferred mode if not found.
        let mode_idx = info
            .modes
            .iter()
            .position(|mode| {
                let size = size2(mode.active_area.width, mode.active_area.height).to_i32();
                size == preferred_size
            })
            .unwrap_or(0);

        let mut display = Display::new(coordinator, info.id.into(), info).await?;

        if mode_idx != 0 {
            display.set_mode(mode_idx)?;
        }
        display.create_layer().await?;

        let display_resources = Self::allocate_display_resources(
            collection_id,
            display.size(),
            display.pixel_format(),
            render_frame_count,
            &display,
        )
        .await?;

        if power_mode != PowerMode::Off {
            app_sender.unbounded_send(MessageInternal::Render(key)).expect("unbounded_send");
        }
        app_sender.unbounded_send(MessageInternal::Focus(key, true)).expect("unbounded_send");

        let vsync_interval = vsync_interval_from_info(&display.info, display.mode_idx);

        Ok(Box::new(Self {
            key,
            display,
            app_sender,
            display_rotation: app_config.display_rotation,
            display_resources: Some(display_resources),
            drop_display_resources_task: None,
            display_resource_release_delay: app_config.display_resource_release_delay,
            vsync_phase: MonotonicInstant::get(),
            vsync_interval,
            mouse_cursor_position: None,
            collection_id,
            render_frame_count,
            last_config_stamp: INVALID_CONFIG_STAMP_VALUE,
            prepared: None,
            presented: None,
            power_mode,
            wake_render_pending: false,
        }))
    }

    fn apply_display_power_mode(&mut self, power_mode: PowerMode) {
        let was_off = self.power_mode == PowerMode::Off;
        self.power_mode = power_mode;
        if power_mode == PowerMode::Off {
            self.wake_render_pending = false;
        } else if was_off {
            self.wake_render_pending = true;
            self.app_sender
                .unbounded_send(MessageInternal::Render(self.key))
                .expect("unbounded_send");
        }
    }

    fn make_context(
        &mut self,
        view_details: &ViewDetails,
        image_id: Option<ImageId>,
    ) -> ViewAssistantContext {
        let time_now = MonotonicInstant::get();
        // |interval_offset| is the offset from |time_now| to the next multiple
        // of vsync interval after vsync phase, possibly negative if in the past.
        let mut interval_offset = MonotonicDuration::from_nanos(
            (self.vsync_phase.into_nanos() - time_now.into_nanos())
                % self.vsync_interval.into_nanos(),
        );
        // Unless |time_now| is exactly on the interval, adjust forward to the next
        // vsync after |time_now|.
        if interval_offset != MonotonicDuration::from_nanos(0) && self.vsync_phase < time_now {
            interval_offset += self.vsync_interval;
        }

        let display_rotation = self.display_rotation;
        let app_sender = self.app_sender.clone();
        let mouse_cursor_position = self.mouse_cursor_position.clone();
        let (image_index, actual_image_id) = image_id
            .and_then(|available| {
                Some((
                    *self.display_resources().image_indexes.get(&available).expect("image_index"),
                    available,
                ))
            })
            .unwrap_or_default();

        ViewAssistantContext {
            key: view_details.key,
            size: match display_rotation {
                DisplayRotation::Deg0 | DisplayRotation::Deg180 => view_details.physical_size,
                DisplayRotation::Deg90 | DisplayRotation::Deg270 => {
                    size2(view_details.physical_size.height, view_details.physical_size.width)
                }
            },
            metrics: view_details.metrics,
            presentation_time: time_now + interval_offset,
            buffer_count: None,
            image_id: actual_image_id,
            image_index: image_index,
            app_sender,
            mouse_cursor_position,
            display_info: Some(DisplayInfo::from(&self.display.info)),
        }
    }

    async fn allocate_display_resources(
        collection_id: BufferCollectionId,
        size: IntSize,
        pixel_format: display_utils::PixelFormat,
        render_frame_count: usize,
        display: &Display,
    ) -> Result<DisplayResources, Error> {
        let app_config = Config::get();

        let display_rotation = app_config.display_rotation;
        let unsize = size.floor().to_u32();

        let mut buffer_allocator = BufferCollectionAllocator::new(
            unsize.width,
            unsize.height,
            pixel_format.into(),
            FrameUsage::Cpu,
            render_frame_count,
        )?;

        buffer_allocator.set_name(100, "CarnelianDirect")?;

        let context_token = buffer_allocator.duplicate_token().await?;
        let context = RenderContext {
            inner: ContextInner::Forma(generic::Forma::new_context(
                context_token,
                unsize,
                display_rotation,
            )),
        };

        let coordinator_token = buffer_allocator.duplicate_token().await?;
        // Sysmem token channels serve both sysmem(1) and sysmem2, so we can convert here until
        // display has an import_buffer_collection that takes a sysmem2 token.
        display
            .coordinator
            .import_buffer_collection(&collection_id.into(), coordinator_token)
            .await?
            .map_err(zx::Status::err_from_raw)?;
        display
            .coordinator
            .set_buffer_collection_constraints(
                &collection_id.into(),
                &ImageBufferUsage {
                    tiling_type: fidl_fuchsia_hardware_display_types::IMAGE_TILING_TYPE_LINEAR,
                },
            )
            .await?
            .map_err(zx::Status::err_from_raw)?;

        let buffers = buffer_allocator
            .allocate_buffers(true)
            .await
            .context(format!("view: {:?} allocate_buffers", display.display_id))?;

        ensure!(
            buffers.settings.as_ref().unwrap().image_format_constraints.is_some(),
            "No image format constraints"
        );
        ensure!(
            buffers
                .settings
                .as_ref()
                .unwrap()
                .image_format_constraints
                .as_ref()
                .unwrap()
                .pixel_format_modifier
                .is_some(),
            "Sysmem will always set pixel_format_modifier"
        );
        ensure!(
            buffers.buffers.as_ref().unwrap().len() == render_frame_count,
            "Buffers do not match frame count"
        );

        let image_tiling_type = match buffers
            .settings
            .as_ref()
            .unwrap()
            .image_format_constraints
            .as_ref()
            .unwrap()
            .pixel_format_modifier
            .as_ref()
            .unwrap()
        {
            fidl_fuchsia_images2::PixelFormatModifier::IntelI915XTiled => 1,
            fidl_fuchsia_images2::PixelFormatModifier::IntelI915YTiled => 2,
            _ => fidl_fuchsia_hardware_display_types::IMAGE_TILING_TYPE_LINEAR,
        };

        let image_metadata = ImageMetadata {
            dimensions: fidl_fuchsia_math::SizeU { width: unsize.width, height: unsize.height },
            tiling_type: image_tiling_type,
        };

        let mut image_ids = BTreeSet::new();
        let mut image_indexes = BTreeMap::new();
        let mut wait_events = WaitEvents::new();
        let buffer_count = buffers.buffers.as_ref().unwrap().len();
        for index in 0..buffer_count as usize {
            let uindex = index as u32;
            let image_id = next_image_id();
            let display_image_id = DisplayImageId(image_id);
            display
                .coordinator
                .import_image(
                    &image_metadata,
                    &collection_id.into(),
                    uindex,
                    &display_image_id.into(),
                )
                .await
                .context("FIDL coordinator import_image")?
                .map_err(zx::Status::err_from_raw)
                .context("import image error")?;

            image_ids.insert(image_id as u64);
            image_indexes.insert(image_id as u64, uindex);

            let (event, event_id) = create_and_import_event(&display.coordinator).await?;
            wait_events.insert(image_id as ImageId, (event, event_id));
        }

        let frame_set = FrameSet::new(image_ids);

        display.coordinator.set_layer_primary_config(&display.layer_id.into(), &image_metadata)?;

        Ok(DisplayResources {
            frame_set,
            image_indexes,
            context,
            wait_events,
            busy_images: VecDeque::new(),
        })
    }

    async fn maybe_reallocate_display_resources(&mut self) -> Result<(), Error> {
        if self.display_resources.is_none() {
            instant!(
                c"gfx",
                c"DisplayDirectViewStrategy::allocate_display_resources",
                fuchsia_trace::Scope::Process,
                "" => ""
            );
            self.collection_id = next_collection_id();
            self.prepared = None;
            self.presented = None;
            self.display_resources = Some(
                Self::allocate_display_resources(
                    self.collection_id,
                    self.display.size(),
                    self.display.pixel_format(),
                    self.render_frame_count,
                    &self.display,
                )
                .await?,
            );
        }
        Ok(())
    }

    fn display_resources(&mut self) -> &mut DisplayResources {
        self.display_resources.as_mut().expect("display_resources")
    }

    fn update_image(
        &mut self,
        view_details: &ViewDetails,
        view_assistant: &mut ViewAssistantPtr,
        image: u64,
    ) {
        instant!(
            c"gfx",
            c"DisplayDirectViewStrategy::update_image",
            fuchsia_trace::Scope::Process,
            "image" => format!("{}", image).as_str()
        );
        let (event, _) = self.display_resources().wait_events.get(&image).expect("wait event");
        let buffer_ready_event =
            event.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle");
        let direct_context = self.make_context(view_details, Some(image));

        view_assistant
            .render(&mut self.display_resources().context, buffer_ready_event, &direct_context)
            .unwrap_or_else(|e| panic!("Update error: {:?}", e));
    }

    fn acknowledge_vsync(&self, cookie: VsyncAckCookie) {
        if cookie.value != INVALID_DISP_ID {
            self.display.coordinator.acknowledge_vsync(cookie.value).expect("acknowledge_vsync");
        }
    }
}

#[async_trait(?Send)]
impl ViewStrategy for DisplayDirectViewStrategy {
    fn initial_metrics(&self) -> Size {
        size2(1.0, 1.0)
    }

    fn initial_physical_size(&self) -> Size {
        self.display.size().to_f32()
    }

    fn initial_logical_size(&self) -> Size {
        self.display.size().to_f32()
    }

    fn create_view_assistant_context(&self, view_details: &ViewDetails) -> ViewAssistantContext {
        ViewAssistantContext {
            key: view_details.key,
            size: match self.display_rotation {
                DisplayRotation::Deg0 | DisplayRotation::Deg180 => view_details.physical_size,
                DisplayRotation::Deg90 | DisplayRotation::Deg270 => {
                    size2(view_details.physical_size.height, view_details.physical_size.width)
                }
            },
            metrics: view_details.metrics,
            presentation_time: Default::default(),
            buffer_count: None,
            image_id: Default::default(),
            image_index: Default::default(),
            app_sender: self.app_sender.clone(),
            mouse_cursor_position: self.mouse_cursor_position.clone(),
            display_info: Some(DisplayInfo::from(&self.display.info)),
        }
    }

    fn setup(&mut self, view_details: &ViewDetails, view_assistant: &mut ViewAssistantPtr) {
        if let Some(available) = self.display_resources().frame_set.take_image() {
            let direct_context = self.make_context(view_details, Some(available));
            view_assistant
                .setup(&direct_context)
                .unwrap_or_else(|e| panic!("Setup error: {:?}", e));
            self.display_resources().frame_set.return_image(available);
        }
    }

    async fn render(
        &mut self,
        view_details: &ViewDetails,
        view_assistant: &mut ViewAssistantPtr,
    ) -> bool {
        duration!("gfx", "DisplayDirectViewStrategy::update");
        if self.power_mode == PowerMode::Off {
            return false;
        }
        self.maybe_reallocate_display_resources()
            .await
            .expect("maybe_reallocate_display_resources");

        let prepared_image: Option<ImageId> =
            self.display_resources().frame_set.take_image().or_else(|| {
                // If there is only one render framebuffer, we always use that
                // framebuffer, even if it's being presented.
                if self.render_frame_count == 1 { self.presented } else { None }
            });

        if let Some(prepared_image) = prepared_image {
            self.wake_render_pending = false;
            self.update_image(view_details, view_assistant, prepared_image);
            self.prepared = Some(prepared_image);
            true
        } else {
            false
        }
    }

    fn present(&mut self, view_details: &ViewDetails) {
        duration!("gfx", "DisplayDirectViewStrategy::present");

        let image_to_present = self.prepared.take();
        if let Some(image_to_present) = image_to_present {
            instant!(
                c"gfx",
                c"DisplayDirectViewStrategy::present",
                fuchsia_trace::Scope::Process,
                "image_to_present" => format!("{}", image_to_present).as_str()
            );
            let collection_id = self.collection_id;
            let view_key = view_details.key;

            let layers = &[self.display.layer_id.into()];
            if layers.len() as u32 > self.display.info.max_layer_count {
                panic!(
                    "Hardware layer limit ({}) is insufficient for Carnelian (requested {})",
                    self.display.info.max_layer_count,
                    layers.len()
                );
            }

            self.display
                .coordinator
                .set_display_layers(&self.display.display_id.into(), layers)
                .expect("set_display_layers");

            let (_, wait_event_id) =
                *self.display_resources().wait_events.get(&image_to_present).expect("wait event");

            let image_id = DisplayImageId(image_to_present);
            self.display
                .coordinator
                .set_layer_image2(
                    &self.display.layer_id.into(),
                    &image_id.into(),
                    &wait_event_id.into(),
                )
                .expect("Frame::present() set_layer_image2");

            self.last_config_stamp += 1;
            let stamp = ConfigStamp { value: self.last_config_stamp };
            let req = CoordinatorCommitConfigRequest { stamp: Some(stamp), ..Default::default() };

            self.display.coordinator.commit_config(req).expect("Frame::present() commit_config");

            if self.render_frame_count > 1 {
                self.display_resources().busy_images.push_back(BusyImage {
                    stamp,
                    view_key,
                    image_id,
                    collection_id,
                });
            }
            self.presented = Some(image_to_present);
        }
    }

    fn handle_focus(
        &mut self,
        view_details: &ViewDetails,
        view_assistant: &mut ViewAssistantPtr,
        focus: bool,
    ) {
        let mut direct_context = self.make_context(view_details, None);
        view_assistant
            .handle_focus_event(&mut direct_context, focus)
            .unwrap_or_else(|e| panic!("handle_focus error: {:?}", e));
    }

    fn convert_user_input_message(
        &mut self,
        _view_details: &ViewDetails,
        _message: UserInputMessage,
    ) -> Result<Vec<crate::input::Event>, Error> {
        bail!("convert_user_input_message not used for display_direct.")
    }

    fn inspect_event(&mut self, view_details: &ViewDetails, event: &crate::input::Event) {
        match &event.event_type {
            input::EventType::Mouse(mouse_event) => {
                self.mouse_cursor_position = Some(mouse_event.location);
                self.app_sender
                    .unbounded_send(MessageInternal::RequestRender(view_details.key))
                    .expect("unbounded_send");
            }
            _ => (),
        };
    }

    fn image_freed(&mut self, image_id: u64, collection_id: u32) {
        if BufferCollectionId(collection_id as u64) == self.collection_id {
            instant!(
                c"gfx",
                c"DisplayDirectViewStrategy::image_freed",
                fuchsia_trace::Scope::Process,
                "image_freed" => format!("{}", image_id).as_str()
            );
            if let Some(display_resources) = self.display_resources.as_mut() {
                display_resources.frame_set.return_image(image_id);
            }
        }
    }

    fn render_requested(&mut self) {
        if self.power_mode != PowerMode::Off && self.wake_render_pending {
            self.wake_render_pending = false;
            self.app_sender
                .unbounded_send(MessageInternal::Render(self.key))
                .expect("unbounded_send");
        }
    }

    fn ownership_changed(&mut self, owned: bool) {
        if !owned {
            let timer = fasync::Timer::new(fuchsia_async::MonotonicInstant::after(
                self.display_resource_release_delay.into(),
            ));
            let timer_sender = self.app_sender.clone();
            let task = fasync::Task::local(async move {
                timer.await;
                timer_sender
                    .unbounded_send(MessageInternal::DropDisplayResources)
                    .expect("unbounded_send");
            });
            self.drop_display_resources_task = Some(task);
        } else {
            self.drop_display_resources_task = None;
        }
    }

    fn drop_display_resources(&mut self) {
        let task = self.drop_display_resources_task.take();
        if task.is_some() {
            instant!(
                c"gfx",
                c"DisplayDirectViewStrategy::drop_display_resources",
                fuchsia_trace::Scope::Process,
                "" => ""
            );
            self.prepared = None;
            self.presented = None;
            self.display_resources = None;
        }
    }

    async fn handle_display_coordinator_listener_request(
        &mut self,
        event: CoordinatorListenerRequest,
    ) {
        match event {
            CoordinatorListenerRequest::OnConfigLatched { latched_config_stamp, .. } => {
                // Busy images are stamped with monotonically increasing values (because the last
                // stamp added to the deque is always greater than the previous). So when we see a
                // latched config stamp, all images with a *strictly-lesser* stamp are now
                // available for reuse (images with an *equal* stamp are the ones currently
                // displayed on-screen, so can't be reused yet).
                if let Some(display_resources) = self.display_resources.as_mut() {
                    let busy_images = &mut display_resources.busy_images;
                    while !busy_images.is_empty() {
                        let front = &busy_images.front().unwrap();
                        if latched_config_stamp.value <= front.stamp.value {
                            break;
                        }

                        self.app_sender
                            .unbounded_send(MessageInternal::ImageFreed(
                                front.view_key,
                                front.image_id.0,
                                front.collection_id.0 as u32,
                            ))
                            .expect("unbounded_send");

                        busy_images.pop_front();
                    }
                }
            }
            CoordinatorListenerRequest::OnVsync2 { timestamp, cookie, .. } => {
                duration!("gfx", "DisplayDirectViewStrategy::OnVsync");
                self.vsync_phase = timestamp;
                self.acknowledge_vsync(cookie);

                // Stale VSyncs arriving while `PowerMode::Off` must still
                // acknowledge cookies above; only redraw scheduling is
                // suppressed.
                if self.power_mode != PowerMode::Off {
                    self.wake_render_pending = false;
                    self.app_sender
                        .unbounded_send(MessageInternal::Render(self.key))
                        .expect("unbounded_send");
                }
            }
            CoordinatorListenerRequest::OnVsync { cookie, .. } => {
                // Remains only to acknowledge pre-switch buffered legacy `OnVsync` cookies.
                self.acknowledge_vsync(cookie);
            }
            CoordinatorListenerRequest::OnDisplaysChanged { .. } => {
                eprintln!("Carnelian ignoring CoordinatorListenerRequest::OnDisplaysChanged");
            }
            CoordinatorListenerRequest::OnClientOwnershipChange { has_ownership, .. } => {
                eprintln!(
                    "Carnelian ignoring CoordinatorListenerRequest::OnClientOwnershipChange (value: {})",
                    has_ownership
                );
            }
            _ => (),
        }
    }

    async fn set_display_power_mode(&mut self, power_mode: PowerMode) -> Result<(), Status> {
        let result = match self
            .display
            .coordinator
            .set_display_power_mode(&self.display.display_id.into(), power_mode)
            .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(status)) => Err(Status::err_from_raw(status)),
            Err(fidl::Error::ClientChannelClosed { epitaph, .. }) => match epitaph {
                fidl::Epitaph::Explicit(Err(status)) => Err(status),
                fidl::Epitaph::Explicit(Ok(())) | fidl::Epitaph::PeerClosed => {
                    Err(Status::PEER_CLOSED)
                }
            },
            Err(_) => Err(Status::INTERNAL),
        };
        if result.is_ok() {
            self.apply_display_power_mode(power_mode);
        }
        result
    }

    fn display_id(&self) -> Option<DisplayId> {
        Some(self.display.display_id)
    }

    fn handle_display_power_mode_changed(&mut self, power_mode: PowerMode) {
        self.apply_display_power_mode(power_mode);
    }

    fn is_hosted_on_display(&self, display_id: DisplayId) -> bool {
        self.display.display_id == display_id
    }

    fn close(&mut self) {
        self.display
            .coordinator
            .release_buffer_collection(&self.collection_id.into())
            .expect("release_buffer_collection");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{ViewAssistant, ViewController};
    use display_utils::DisplayId;
    use fidl::endpoints::{RequestStream, create_proxy, create_proxy_and_stream};
    use fidl_fuchsia_hardware_display::{
        CoordinatorListenerMarker, CoordinatorMarker, CoordinatorRequest, CoordinatorRequestStream,
    };
    use fidl_fuchsia_hardware_display_types::{Mode, ModeFlags};
    use fidl_fuchsia_math::SizeU;
    use futures::channel::mpsc::{UnboundedReceiver, unbounded};
    use futures::{FutureExt, StreamExt};
    use std::cell::Cell;
    use std::rc::Rc;

    const TEST_VIEW_KEY: ViewKey = ViewKey(11);
    const TEST_DISPLAY_ID: DisplayId = DisplayId(42);
    const TEST_COLLECTION_ID: BufferCollectionId = BufferCollectionId(101);
    const TEST_IMAGE_ID: ImageId = 1;
    const TEST_VSYNC_COOKIE: u64 = 77;
    const TEST_WIDTH: u32 = 800;
    const TEST_HEIGHT: u32 = 600;
    const TEST_REFRESH_RATE_MILLIHERTZ: u32 = 60_000;

    impl DisplayDirectViewStrategy {
        pub(crate) fn new_for_testing(
            key: ViewKey,
            display_id: DisplayId,
            coordinator: CoordinatorProxyPtr,
            app_sender: UnboundedSender<MessageInternal>,
            power_mode: PowerMode,
        ) -> Self {
            let info = fidl_fuchsia_hardware_display::Info {
                id: display_id.into(),
                modes: vec![Mode {
                    active_area: SizeU { width: TEST_WIDTH, height: TEST_HEIGHT },
                    refresh_rate_millihertz: TEST_REFRESH_RATE_MILLIHERTZ,
                    flags: ModeFlags::empty(),
                }],
                mode_vrr_configs: vec![],
                pixel_format: vec![],
                manufacturer_name: String::new(),
                monitor_name: String::new(),
                monitor_serial: String::new(),
                horizontal_size_mm: 0,
                vertical_size_mm: 0,
                using_fallback_size: false,
                max_layer_count: 1,
            };

            let display =
                Display { coordinator, display_id, info, layer_id: LayerId(1), mode_idx: 0 };

            let mut image_ids = BTreeSet::new();
            let mut image_indexes = BTreeMap::new();
            let mut wait_events = WaitEvents::new();
            for index in 0..RENDER_FRAME_COUNT {
                let image_id = TEST_IMAGE_ID + index as u64;
                image_ids.insert(image_id);
                image_indexes.insert(image_id, index as u32);
                wait_events.insert(image_id, (Event::create(), EventId(image_id)));
            }
            let context = RenderContext {
                inner: ContextInner::Forma(generic::Forma::new_context_without_token(
                    size2(TEST_WIDTH, TEST_HEIGHT),
                    DisplayRotation::Deg0,
                )),
            };
            let display_resources = DisplayResources {
                frame_set: FrameSet::new(image_ids),
                image_indexes,
                context,
                wait_events,
                busy_images: VecDeque::new(),
            };

            let vsync_interval = vsync_interval_from_info(&display.info, display.mode_idx);

            Self {
                key,
                display,
                app_sender,
                display_rotation: DisplayRotation::Deg0,
                display_resources: Some(display_resources),
                drop_display_resources_task: None,
                display_resource_release_delay: std::time::Duration::from_secs(5),
                vsync_phase: MonotonicInstant::from_nanos(0),
                vsync_interval,
                mouse_cursor_position: None,
                collection_id: TEST_COLLECTION_ID,
                render_frame_count: RENDER_FRAME_COUNT,
                last_config_stamp: INVALID_CONFIG_STAMP_VALUE,
                prepared: None,
                presented: None,
                power_mode,
                wake_render_pending: false,
            }
        }
    }

    struct CountingViewAssistant {
        render_count: Rc<Cell<usize>>,
    }

    impl ViewAssistant for CountingViewAssistant {
        fn render(
            &mut self,
            _render_context: &mut RenderContext,
            _buffer_ready_event: Event,
            _view_context: &ViewAssistantContext,
        ) -> Result<(), Error> {
            self.render_count.set(self.render_count.get() + 1);
            Ok(())
        }
    }

    fn make_test_view_details() -> ViewDetails {
        let size = size2(TEST_WIDTH as f32, TEST_HEIGHT as f32);
        ViewDetails {
            key: TEST_VIEW_KEY,
            metrics: size2(1.0, 1.0),
            physical_size: size,
            logical_size: size,
        }
    }

    fn make_test_strategy()
    -> (DisplayDirectViewStrategy, CoordinatorRequestStream, UnboundedReceiver<MessageInternal>)
    {
        let (coordinator, coordinator_stream) = create_proxy_and_stream::<CoordinatorMarker>();
        let (app_sender, app_receiver) = unbounded::<MessageInternal>();
        let strategy = DisplayDirectViewStrategy::new_for_testing(
            TEST_VIEW_KEY,
            TEST_DISPLAY_ID,
            Rc::new(coordinator),
            app_sender,
            PowerMode::On,
        );
        (strategy, coordinator_stream, app_receiver)
    }

    async fn serve_set_power_mode(
        coordinator_stream: &mut CoordinatorRequestStream,
        expected_mode: PowerMode,
        reply: Result<(), Status>,
    ) {
        match coordinator_stream.next().await.expect("coordinator request").expect("fidl request") {
            CoordinatorRequest::SetDisplayPowerMode { display_id, power_mode, responder } => {
                assert_eq!(display_id, TEST_DISPLAY_ID.into());
                assert_eq!(power_mode, expected_mode);
                responder.send(reply.map_err(Status::into_raw)).expect("send reply");
            }
            other => panic!("unexpected coordinator request: {other:?}"),
        }
    }

    async fn set_power_mode_with_reply(
        strategy: &mut DisplayDirectViewStrategy,
        coordinator_stream: &mut CoordinatorRequestStream,
        expected_mode: PowerMode,
        reply: Result<(), Status>,
    ) -> Result<(), Status> {
        let (result, ()) = futures::join!(
            strategy.set_display_power_mode(expected_mode),
            serve_set_power_mode(coordinator_stream, expected_mode, reply),
        );
        result
    }

    async fn drain_present_requests(coordinator_stream: &mut CoordinatorRequestStream) {
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::SetDisplayLayers { .. }))
        ));
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::SetLayerImage2 { .. }))
        ));
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::CommitConfig { .. }))
        ));
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_set_display_power_mode_off_suppresses_render_and_vsync_render() {
        let (mut strategy, mut coordinator_stream, mut app_receiver) = make_test_strategy();

        let result = set_power_mode_with_reply(
            &mut strategy,
            &mut coordinator_stream,
            PowerMode::Off,
            Ok(()),
        )
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(strategy.power_mode, PowerMode::Off);
        assert!(app_receiver.try_recv().is_err());

        // Rendering is suppressed while the panel is off.
        let render_count = Rc::new(Cell::new(0));
        let mut assistant: ViewAssistantPtr =
            Box::new(CountingViewAssistant { render_count: render_count.clone() });
        let view_details = make_test_view_details();
        assert!(!strategy.render(&view_details, &mut assistant).await);
        assert_eq!(render_count.get(), 0);
        assert!(strategy.prepared.is_none());

        // Stale latch/VSync events while off still free busy images and acknowledge the cookie,
        // but do not trigger MessageInternal::Render.
        strategy.display_resources().busy_images.push_back(BusyImage {
            stamp: ConfigStamp { value: 1 },
            view_key: TEST_VIEW_KEY,
            image_id: DisplayImageId(TEST_IMAGE_ID),
            collection_id: TEST_COLLECTION_ID,
        });
        let (_listener_proxy, listener_stream) =
            create_proxy_and_stream::<CoordinatorListenerMarker>();
        let on_config_latched = CoordinatorListenerRequest::OnConfigLatched {
            display_id: TEST_DISPLAY_ID.into(),
            timestamp: MonotonicInstant::from_nanos(1_000_000),
            latched_config_stamp: ConfigStamp { value: 2 },
            control_handle: listener_stream.control_handle(),
        };
        strategy.handle_display_coordinator_listener_request(on_config_latched).await;
        let on_vsync2 = CoordinatorListenerRequest::OnVsync2 {
            display_id: TEST_DISPLAY_ID.into(),
            timestamp: MonotonicInstant::from_nanos(1_000_000),
            cookie: VsyncAckCookie { value: TEST_VSYNC_COOKIE },
            control_handle: listener_stream.control_handle(),
        };
        strategy.handle_display_coordinator_listener_request(on_vsync2).await;

        match coordinator_stream
            .next()
            .await
            .expect("acknowledge_vsync request")
            .expect("fidl request")
        {
            CoordinatorRequest::AcknowledgeVsync { cookie, .. } => {
                assert_eq!(cookie, TEST_VSYNC_COOKIE);
            }
            other => panic!("unexpected coordinator request: {other:?}"),
        }
        assert!(strategy.display_resources().busy_images.is_empty());
        assert!(matches!(
            app_receiver.try_recv(),
            Ok(MessageInternal::ImageFreed(
                TEST_VIEW_KEY,
                TEST_IMAGE_ID,
                collection_id
            )) if collection_id == TEST_COLLECTION_ID.0 as u32
        ));
        assert!(app_receiver.try_recv().is_err());

        // When display resources have been dropped while off, render() returns false
        // without attempting sysmem reallocation.
        strategy.display_resources = None;
        assert!(!strategy.render(&view_details, &mut assistant).await);
        assert_eq!(render_count.get(), 0);
        assert!(strategy.display_resources.is_none());
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_set_display_power_mode_on_resumes_rendering() {
        let (mut strategy, mut coordinator_stream, mut app_receiver) = make_test_strategy();

        // Transitioning On -> On calls the coordinator but does not queue an extra render.
        assert_eq!(
            set_power_mode_with_reply(
                &mut strategy,
                &mut coordinator_stream,
                PowerMode::On,
                Ok(()),
            )
            .await,
            Ok(())
        );
        assert_eq!(strategy.power_mode, PowerMode::On);
        assert!(app_receiver.try_recv().is_err());

        assert_eq!(
            set_power_mode_with_reply(
                &mut strategy,
                &mut coordinator_stream,
                PowerMode::Off,
                Ok(()),
            )
            .await,
            Ok(())
        );
        assert_eq!(strategy.power_mode, PowerMode::Off);

        assert_eq!(
            set_power_mode_with_reply(
                &mut strategy,
                &mut coordinator_stream,
                PowerMode::On,
                Ok(()),
            )
            .await,
            Ok(())
        );
        assert_eq!(strategy.power_mode, PowerMode::On);
        assert!(matches!(app_receiver.try_recv(), Ok(MessageInternal::Render(TEST_VIEW_KEY))));

        // Rendering resumes when the display is back on.
        let render_count = Rc::new(Cell::new(0));
        let mut assistant: ViewAssistantPtr =
            Box::new(CountingViewAssistant { render_count: render_count.clone() });
        let view_details = make_test_view_details();
        assert!(strategy.render(&view_details, &mut assistant).await);
        assert_eq!(render_count.get(), 1);
        assert_eq!(strategy.prepared, Some(TEST_IMAGE_ID));

        // Subsequent VSync events resume triggering MessageInternal::Render.
        let (_listener_proxy, listener_stream) =
            create_proxy_and_stream::<CoordinatorListenerMarker>();
        let on_vsync2 = CoordinatorListenerRequest::OnVsync2 {
            display_id: TEST_DISPLAY_ID.into(),
            timestamp: MonotonicInstant::from_nanos(2_000_000),
            cookie: VsyncAckCookie { value: TEST_VSYNC_COOKIE },
            control_handle: listener_stream.control_handle(),
        };
        strategy.handle_display_coordinator_listener_request(on_vsync2).await;
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::AcknowledgeVsync { cookie: TEST_VSYNC_COOKIE, .. }))
        ));
        assert!(matches!(app_receiver.try_recv(), Ok(MessageInternal::Render(TEST_VIEW_KEY))));
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_set_display_power_mode_wake_render_through_view_controller() {
        // Case 1: request_render() arriving after an unused wake Render triggers a one-shot Render.
        let (coordinator, mut coordinator_stream) = create_proxy_and_stream::<CoordinatorMarker>();
        let (app_sender, mut app_receiver) = unbounded::<MessageInternal>();
        let render_count = Rc::new(Cell::new(0));
        let strategy = DisplayDirectViewStrategy::new_for_testing(
            TEST_VIEW_KEY,
            TEST_DISPLAY_ID,
            Rc::new(coordinator),
            app_sender.clone(),
            PowerMode::On,
        );
        let mut view_controller = ViewController::new_with_strategy(
            TEST_VIEW_KEY,
            Box::new(CountingViewAssistant { render_count: render_count.clone() }),
            Box::new(strategy),
            app_sender,
        )
        .await
        .expect("new_with_strategy");

        // Perform initial render so ViewController.render_requested becomes false.
        view_controller.render().await;
        assert_eq!(render_count.get(), 1);
        drain_present_requests(&mut coordinator_stream).await;

        let (result, ()) = futures::join!(
            view_controller.set_display_power_mode(PowerMode::Off),
            serve_set_power_mode(&mut coordinator_stream, PowerMode::Off, Ok(())),
        );
        assert_eq!(result, Ok(()));
        assert!(app_receiver.try_recv().is_err());

        let (result, ()) = futures::join!(
            view_controller.set_display_power_mode(PowerMode::On),
            serve_set_power_mode(&mut coordinator_stream, PowerMode::On, Ok(())),
        );
        assert_eq!(result, Ok(()));
        assert!(matches!(app_receiver.try_recv(), Ok(MessageInternal::Render(TEST_VIEW_KEY))));

        // The immediate wake Render is dropped because render_requested is still false.
        view_controller.render().await;
        assert_eq!(render_count.get(), 1);

        // The first request_render() fires the armed one-shot wake render; a second does not.
        view_controller.request_render();
        assert!(matches!(app_receiver.try_recv(), Ok(MessageInternal::Render(TEST_VIEW_KEY))));
        view_controller.request_render();
        assert!(app_receiver.try_recv().is_err());

        // Processing that Render now draws the frame.
        view_controller.render().await;
        assert_eq!(render_count.get(), 2);
        drain_present_requests(&mut coordinator_stream).await;

        // Case 2: OnVsync2 arriving before request_render() clears the one-shot wake flag.
        let (result, ()) = futures::join!(
            view_controller.set_display_power_mode(PowerMode::Off),
            serve_set_power_mode(&mut coordinator_stream, PowerMode::Off, Ok(())),
        );
        assert_eq!(result, Ok(()));
        let (result, ()) = futures::join!(
            view_controller.set_display_power_mode(PowerMode::On),
            serve_set_power_mode(&mut coordinator_stream, PowerMode::On, Ok(())),
        );
        assert_eq!(result, Ok(()));
        assert!(matches!(app_receiver.try_recv(), Ok(MessageInternal::Render(TEST_VIEW_KEY))));

        let (_listener_proxy, listener_stream) =
            create_proxy_and_stream::<CoordinatorListenerMarker>();
        let on_config_latched = CoordinatorListenerRequest::OnConfigLatched {
            display_id: TEST_DISPLAY_ID.into(),
            timestamp: MonotonicInstant::from_nanos(3_000_000),
            latched_config_stamp: ConfigStamp { value: 2 },
            control_handle: listener_stream.control_handle(),
        };
        view_controller.handle_display_coordinator_listener_request(on_config_latched).await;
        let on_vsync2 = CoordinatorListenerRequest::OnVsync2 {
            display_id: TEST_DISPLAY_ID.into(),
            timestamp: MonotonicInstant::from_nanos(3_000_000),
            cookie: VsyncAckCookie { value: TEST_VSYNC_COOKIE },
            control_handle: listener_stream.control_handle(),
        };
        view_controller.handle_display_coordinator_listener_request(on_vsync2).await;
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::AcknowledgeVsync { cookie: TEST_VSYNC_COOKIE, .. }))
        ));
        // OnConfigLatched with stamp 2 retires the stamp-1 busy image before OnVsync2 schedules
        // Render.
        assert!(matches!(
            app_receiver.try_recv(),
            Ok(MessageInternal::ImageFreed(TEST_VIEW_KEY, TEST_IMAGE_ID, _))
        ));
        assert!(matches!(app_receiver.try_recv(), Ok(MessageInternal::Render(TEST_VIEW_KEY))));
        assert!(app_receiver.try_recv().is_err());

        view_controller.request_render();
        assert!(app_receiver.try_recv().is_err());
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_set_display_power_mode_doze_modes_continue_rendering() {
        for mode in [PowerMode::Doze, PowerMode::DozeSuspend] {
            let (mut strategy, mut coordinator_stream, mut app_receiver) = make_test_strategy();
            assert_eq!(
                set_power_mode_with_reply(
                    &mut strategy,
                    &mut coordinator_stream,
                    PowerMode::Off,
                    Ok(()),
                )
                .await,
                Ok(())
            );
            assert_eq!(
                set_power_mode_with_reply(&mut strategy, &mut coordinator_stream, mode, Ok(()))
                    .await,
                Ok(())
            );
            assert_eq!(strategy.power_mode, mode);
            assert!(matches!(app_receiver.try_recv(), Ok(MessageInternal::Render(TEST_VIEW_KEY))));

            let render_count = Rc::new(Cell::new(0));
            let mut assistant: ViewAssistantPtr =
                Box::new(CountingViewAssistant { render_count: render_count.clone() });
            let view_details = make_test_view_details();
            assert!(strategy.render(&view_details, &mut assistant).await);
            assert_eq!(render_count.get(), 1);

            let (_listener_proxy, listener_stream) =
                create_proxy_and_stream::<CoordinatorListenerMarker>();
            let on_vsync2 = CoordinatorListenerRequest::OnVsync2 {
                display_id: TEST_DISPLAY_ID.into(),
                timestamp: MonotonicInstant::from_nanos(4_000_000),
                cookie: VsyncAckCookie { value: TEST_VSYNC_COOKIE },
                control_handle: listener_stream.control_handle(),
            };
            strategy.handle_display_coordinator_listener_request(on_vsync2).await;
            assert!(matches!(
                coordinator_stream.next().await,
                Some(Ok(CoordinatorRequest::AcknowledgeVsync { cookie: TEST_VSYNC_COOKIE, .. }))
            ));
            assert!(matches!(app_receiver.try_recv(), Ok(MessageInternal::Render(TEST_VIEW_KEY))));
        }
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_set_display_power_mode_errors_preserve_state() {
        let (mut strategy, mut coordinator_stream, mut app_receiver) = make_test_strategy();

        // Coordinator error on Off leaves power_mode as On and does not schedule render.
        assert_eq!(
            set_power_mode_with_reply(
                &mut strategy,
                &mut coordinator_stream,
                PowerMode::Off,
                Err(Status::NOT_SUPPORTED),
            )
            .await,
            Err(Status::NOT_SUPPORTED)
        );
        assert_eq!(strategy.power_mode, PowerMode::On);
        assert!(app_receiver.try_recv().is_err());

        // Transition to Off, then fail On with NOT_CONNECTED: power_mode stays Off.
        assert_eq!(
            set_power_mode_with_reply(
                &mut strategy,
                &mut coordinator_stream,
                PowerMode::Off,
                Ok(()),
            )
            .await,
            Ok(())
        );
        assert_eq!(
            set_power_mode_with_reply(
                &mut strategy,
                &mut coordinator_stream,
                PowerMode::On,
                Err(Status::NOT_CONNECTED),
            )
            .await,
            Err(Status::NOT_CONNECTED)
        );
        assert_eq!(strategy.power_mode, PowerMode::Off);
        assert!(app_receiver.try_recv().is_err());

        // Coordinator channel closed with an explicit error epitaph propagates that status.
        coordinator_stream.control_handle().shutdown_with_epitaph(Status::BAD_STATE);
        drop(coordinator_stream);
        assert_eq!(strategy.set_display_power_mode(PowerMode::On).await, Err(Status::BAD_STATE));
        assert_eq!(strategy.power_mode, PowerMode::Off);
        assert!(app_receiver.try_recv().is_err());

        // Coordinator channel closed without an epitaph maps to PEER_CLOSED.
        let (mut strategy, coordinator_stream, mut app_receiver) = make_test_strategy();
        drop(coordinator_stream);
        assert_eq!(strategy.set_display_power_mode(PowerMode::Off).await, Err(Status::PEER_CLOSED));
        assert_eq!(strategy.power_mode, PowerMode::On);
        assert!(app_receiver.try_recv().is_err());

        // Coordinator channel closed with an explicit ZX_OK epitaph maps to PEER_CLOSED.
        let (mut strategy, coordinator_stream, mut app_receiver) = make_test_strategy();
        coordinator_stream.control_handle().shutdown_with_epitaph(fidl::Epitaph::Explicit(Ok(())));
        drop(coordinator_stream);
        assert_eq!(strategy.set_display_power_mode(PowerMode::Off).await, Err(Status::PEER_CLOSED));
        assert_eq!(strategy.power_mode, PowerMode::On);
        assert!(app_receiver.try_recv().is_err());

        // Malformed coordinator response bytes trigger a non-close FIDL error mapped to INTERNAL.
        let (coordinator, server_end) = create_proxy::<CoordinatorMarker>();
        let (app_sender, mut app_receiver) = unbounded::<MessageInternal>();
        let mut strategy = DisplayDirectViewStrategy::new_for_testing(
            TEST_VIEW_KEY,
            TEST_DISPLAY_ID,
            Rc::new(coordinator),
            app_sender,
            PowerMode::On,
        );
        let server_channel = server_end.into_channel();
        let (result, ()) = futures::join!(strategy.set_display_power_mode(PowerMode::Off), async {
            let mut buf = zx::MessageBuf::new();
            fasync::OnSignals::new(&server_channel, zx::Signals::CHANNEL_READABLE)
                .await
                .expect("channel readable");
            server_channel.read(&mut buf).expect("read request");
            server_channel.write(&[0u8; 4], &mut []).expect("write invalid response");
        });
        drop(server_channel);
        assert_eq!(result, Err(Status::INTERNAL));
        assert_eq!(strategy.power_mode, PowerMode::On);
        assert!(app_receiver.try_recv().is_err());
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_legacy_on_vsync_only_acknowledges_nonzero_cookies() {
        let (mut strategy, mut coordinator_stream, mut app_receiver) = make_test_strategy();
        strategy.display_resources().busy_images.push_back(BusyImage {
            stamp: ConfigStamp { value: 1 },
            view_key: TEST_VIEW_KEY,
            image_id: DisplayImageId(TEST_IMAGE_ID),
            collection_id: TEST_COLLECTION_ID,
        });

        let (_listener_proxy, listener_stream) =
            create_proxy_and_stream::<CoordinatorListenerMarker>();

        // Non-zero cookie: acknowledges cookie, but neither frees busy_images nor schedules Render.
        strategy
            .handle_display_coordinator_listener_request(CoordinatorListenerRequest::OnVsync {
                display_id: TEST_DISPLAY_ID.into(),
                timestamp: MonotonicInstant::from_nanos(1_000_000),
                displayed_config_stamp: ConfigStamp { value: 2 },
                cookie: VsyncAckCookie { value: TEST_VSYNC_COOKIE },
                control_handle: listener_stream.control_handle(),
            })
            .await;
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::AcknowledgeVsync { cookie: TEST_VSYNC_COOKIE, .. }))
        ));
        assert_eq!(strategy.display_resources().busy_images.len(), 1);
        assert!(app_receiver.try_recv().is_err());

        // `INVALID_DISP_ID` (0) cookie: sends no `AcknowledgeVsync`, leaves state untouched.
        strategy
            .handle_display_coordinator_listener_request(CoordinatorListenerRequest::OnVsync {
                display_id: TEST_DISPLAY_ID.into(),
                timestamp: MonotonicInstant::from_nanos(2_000_000),
                displayed_config_stamp: ConfigStamp { value: 3 },
                cookie: VsyncAckCookie { value: INVALID_DISP_ID },
                control_handle: listener_stream.control_handle(),
            })
            .await;
        assert!(coordinator_stream.next().now_or_never().is_none());
        assert_eq!(strategy.display_resources().busy_images.len(), 1);
        assert!(app_receiver.try_recv().is_err());
    }
}
