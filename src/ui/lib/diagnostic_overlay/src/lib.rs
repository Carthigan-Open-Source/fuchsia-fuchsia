// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Diagnostic and reboot-countdown HUD overlay library for Flatland2 window managers.
//!
//! # Host Integration Protocol
//!
//! Hosts using [`OverlayController`] must open their Flatland session via
//! `fuchsia.ui.composition.FlatlandFactory/CreateFlatland` with
//! `FlatlandConfig { use_flatland2: Some(true), ..Default::default() }`, and route the protocols
//! declared in `meta/client.shard.cml`.
//!
//! 1. **Initialization:** Call [`OverlayController::new`] once with the host's `FlatlandProxy`,
//!    shared [`IdGenerator`], initial logical display size, `enabled` flag (see
//!    [`is_overlay_enabled`]), and an `UnboundedSender<OverlayEvent>`. When `enabled` is `true`,
//!    attach [`OverlayController::overlay_transform_id`] once to the host root or container
//!    transform above client window transforms. When `enabled` is `false`, zero Flatland
//!    commands, background tasks, or protocol connections are created.
//! 2. **Event loop:** Forward incoming [`OverlayEvent`]s to [`OverlayController::handle_event`].
//!    Whenever `handle_event` returns `Ok(PresentNeeded::Yes)`, Flatland2 commands were enqueued
//!    on `flatland`, so the host should schedule a `Flatland::Present`.
//! 3. **Present-credit deferral (`b/549201450`):** Until Flatland present credits are deprecated,
//!    pass `has_present_credit` to [`OverlayController::handle_event`] and
//!    [`OverlayController::set_display_size`]. When `has_present_credit` is `false`, visible
//!    updates are marked dirty and return `Ok(PresentNeeded::No)` (do not call `Present`); once the
//!    host receives `Flatland::OnNextFrameBegin` credits, call [`OverlayController::flush_pending`]
//!    and `Present` if it returns `Ok(PresentNeeded::Yes)`.
//! 4. **Display resize:** Call [`OverlayController::set_display_size`] whenever the logical
//!    display size changes, and `Present` if it returns `Ok(PresentNeeded::Yes)`.

mod debug_font;
mod overlay;
mod renderer;

use anyhow::{Context, Error};
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_ui_composition as ui_comp;
use fidl_fuchsia_ui_input::MediaButtonsEvent;
use fuchsia_async as fasync;
use fuchsia_scenic::flatland::IdGenerator;
use futures::channel::mpsc::UnboundedSender;
use futures::future::LocalBoxFuture;
use log::{info, warn};

pub use overlay::{
    DIAGNOSTIC_LINE_COUNT, HudLine, MAX_DIAGNOSTIC_LINE_CHARS, MAX_PRESS_INTERVAL_NS,
    OVERLAY_VISIBLE_PRESS_COUNT, OverlayDisplayMode, REQUIRED_PRESS_COUNT, ShortcutTracker,
    default_hud_lines, spawn_media_buttons_listener, spawn_media_buttons_listener_with_registry,
};
pub use renderer::{
    DEFAULT_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY, MIN_OVERLAY_OPACITY, OVERLAY_BUFFER_HEIGHT,
    OVERLAY_BUFFER_WIDTH, compute_overlay_placement,
};

use renderer::{FlatlandOverlayRenderer, OverlayRenderParams, OverlayRenderer, RenderOutcome};

/// Events processed by [`OverlayController`].
#[derive(Debug, PartialEq)]
pub enum OverlayEvent {
    /// Hardware media-button state update from `fuchsia.ui.policy.DeviceListenerRegistry`.
    MediaButtons(MediaButtonsEvent),
    /// Multi-press shortcut timeout tick.
    PressTimeoutTick,
    /// A previously busy framebuffer's Scenic release fence signaled, allowing a deferred render
    /// to proceed.
    ReleaseFenceSignaled,
}

/// Whether Flatland commands were enqueued and the host must call `Flatland::Present`.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentNeeded {
    /// No Flatland commands were enqueued.
    No,
    /// Flatland commands were enqueued; the host should call `Flatland::Present`.
    Yes,
}

impl PresentNeeded {
    /// Returns `true` if `PresentNeeded::Yes`.
    #[inline]
    pub const fn is_yes(self) -> bool {
        matches!(self, Self::Yes)
    }
}

/// Returns `true` when the diagnostic overlay listener should be enabled for the given session
/// configuration flags.
#[inline]
pub fn is_overlay_enabled(enable_debug_shortcut: bool, visual_debugging_level: u8) -> bool {
    enable_debug_shortcut || visual_debugging_level > 0
}

pub(crate) trait OverlayRendererFactory {
    fn create<'a>(
        &'a mut self,
        flatland: &'a ui_comp::FlatlandProxy,
        id_generator: &'a mut IdGenerator,
    ) -> LocalBoxFuture<'a, Result<Box<dyn OverlayRenderer>, Error>>;
}

struct VulkanRendererFactory;

impl OverlayRendererFactory for VulkanRendererFactory {
    fn create<'a>(
        &'a mut self,
        flatland: &'a ui_comp::FlatlandProxy,
        id_generator: &'a mut IdGenerator,
    ) -> LocalBoxFuture<'a, Result<Box<dyn OverlayRenderer>, Error>> {
        Box::pin(async move {
            let renderer = FlatlandOverlayRenderer::new(flatland, id_generator).await?;
            Ok(Box::new(renderer) as Box<dyn OverlayRenderer>)
        })
    }
}

/// Manages the diagnostic overlay transform and Flatland2 layer on a host session.
///
/// See the crate-level documentation for the host call sequence.
pub struct OverlayController {
    enabled: bool,
    overlay_transform_id: ui_comp::TransformId,
    overlay_layer_id: ui_comp::LayerId,
    display_size: fmath::SizeU,
    // TODO(https://fxbug.dev/571154588): Drive `custom_origin` from top-bar drag gestures.
    custom_origin: Option<(i32, i32)>,
    // TODO(https://fxbug.dev/571154588): Drive `opacity` from bottom-bar slider gestures.
    opacity: f32,
    render_dirty: bool,
    shortcut_tracker: ShortcutTracker,
    renderer: Option<Box<dyn OverlayRenderer>>,
    renderer_factory: Box<dyn OverlayRendererFactory>,
    renderer_init_failed: bool,
    event_sender: UnboundedSender<OverlayEvent>,
    timer_task: Option<fasync::Task<()>>,
    release_fence_wait_task: Option<fasync::Task<()>>,
    waiting_release_fence_koid: Option<zx::Koid>,
    _media_listener_task: Option<fasync::Task<()>>,
}

impl std::fmt::Debug for OverlayController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverlayController")
            .field("enabled", &self.enabled)
            .field("overlay_transform_id", &self.overlay_transform_id)
            .field("display_size", &self.display_size)
            .field("custom_origin", &self.custom_origin)
            .field("opacity", &self.opacity)
            .field("mode", &self.shortcut_tracker.mode())
            .field("confirm_close", &self.shortcut_tracker.confirm_close())
            .field("render_dirty", &self.render_dirty)
            .field("has_renderer", &self.renderer.is_some())
            .field("renderer_init_failed", &self.renderer_init_failed)
            .finish_non_exhaustive()
    }
}

impl OverlayController {
    /// Creates an [`OverlayController`] backed by a dedicated Flatland2 transform, layer, and
    /// layer stack on `flatland`.
    ///
    /// When `enabled` is `false`, zero Flatland commands, background tasks, or protocol connections
    /// are created.
    ///
    /// # Errors
    ///
    /// Returns an error if creating or wiring the initial Flatland2 transform, hit regions, layer,
    /// or layer stack fails on `flatland`.
    pub fn new(
        flatland: &ui_comp::FlatlandProxy,
        id_generator: &mut IdGenerator,
        display_size: fmath::SizeU,
        enabled: bool,
        event_sender: UnboundedSender<OverlayEvent>,
    ) -> Result<Self, Error> {
        Self::new_with_factory(
            flatland,
            id_generator,
            display_size,
            enabled,
            enabled,
            event_sender,
            Box::new(VulkanRendererFactory),
        )
    }

    fn new_with_factory(
        flatland: &ui_comp::FlatlandProxy,
        id_generator: &mut IdGenerator,
        display_size: fmath::SizeU,
        enabled: bool,
        spawn_listener: bool,
        event_sender: UnboundedSender<OverlayEvent>,
        renderer_factory: Box<dyn OverlayRendererFactory>,
    ) -> Result<Self, Error> {
        let (overlay_transform_id, overlay_layer_id) = if enabled {
            let transform_id = id_generator.next_transform_id();
            flatland.create_transform(&transform_id)?;
            // Pointer hit-testing is not wired yet; clear hit regions once at initialization so
            // the overlay never intercepts pointer input underneath it.
            flatland.set_hit_regions(&transform_id, &[])?;

            let layer_id = ui_comp::LayerId { value: id_generator.next_content_id().value };
            let layer_stack_id =
                ui_comp::LayerStackId { value: id_generator.next_content_id().value };
            flatland.create_layer(&layer_id)?;
            flatland.create_layer_stack(&layer_stack_id)?;
            flatland.set_stack_layers(&layer_stack_id, &[layer_id])?;
            flatland.set_transform_content(
                &transform_id,
                Some(&ui_comp::TransformContent::LayerStack(layer_stack_id)),
            )?;
            (transform_id, layer_id)
        } else {
            (ui_comp::TransformId { value: 0 }, ui_comp::LayerId { value: 0 })
        };

        let media_listener_task = if enabled && spawn_listener {
            info!("Enabling diagnostic_overlay media buttons listener.");
            spawn_media_buttons_listener(event_sender.clone())
        } else {
            None
        };

        Ok(Self {
            enabled,
            overlay_transform_id,
            overlay_layer_id,
            display_size,
            custom_origin: None,
            opacity: DEFAULT_OVERLAY_OPACITY,
            render_dirty: false,
            shortcut_tracker: ShortcutTracker::new(),
            renderer: None,
            renderer_factory,
            renderer_init_failed: false,
            event_sender,
            timer_task: None,
            release_fence_wait_task: None,
            waiting_release_fence_koid: None,
            _media_listener_task: media_listener_task,
        })
    }

    /// Returns the Flatland [`ui_comp::TransformId`] owned by this overlay.
    #[inline]
    pub fn overlay_transform_id(&self) -> ui_comp::TransformId {
        self.overlay_transform_id
    }

    /// Returns the current [`OverlayDisplayMode`].
    #[inline]
    pub fn mode(&self) -> OverlayDisplayMode {
        self.shortcut_tracker.mode()
    }

    /// Updates the logical display size used for HUD placement and triggers a re-render if the
    /// overlay is currently visible.
    ///
    /// Returns `Ok(PresentNeeded::Yes)` if Flatland2 commands were enqueued on `flatland` and the
    /// host should call `Flatland::Present`.
    ///
    /// # Errors
    ///
    /// Returns an error if issuing Flatland2 placement or layer updates fails.
    pub async fn set_display_size(
        &mut self,
        flatland: &ui_comp::FlatlandProxy,
        id_generator: &mut IdGenerator,
        has_present_credit: bool,
        display_size: fmath::SizeU,
    ) -> Result<PresentNeeded, Error> {
        if !self.enabled || self.display_size == display_size {
            return Ok(PresentNeeded::No);
        }
        self.display_size = display_size;
        if self.shortcut_tracker.mode().is_visible() {
            self.request_sync_overlay(flatland, id_generator, has_present_credit).await
        } else {
            Ok(PresentNeeded::No)
        }
    }

    /// Processes an [`OverlayEvent`] and returns `Ok(PresentNeeded::Yes)` if Flatland2 commands
    /// were enqueued on `flatland` so the caller should schedule a `Flatland::Present`.
    ///
    /// When `has_present_credit` is `false` (until present credits are deprecated in
    /// `b/549201450`), visible updates are marked dirty and `Ok(PresentNeeded::No)` is returned;
    /// call [`OverlayController::flush_pending`] once `Flatland::OnNextFrameBegin` grants credits.
    ///
    /// # Errors
    ///
    /// Returns an error if issuing Flatland2 scene-graph or layer commands fails.
    pub async fn handle_event(
        &mut self,
        flatland: &ui_comp::FlatlandProxy,
        id_generator: &mut IdGenerator,
        has_present_credit: bool,
        event: OverlayEvent,
    ) -> Result<PresentNeeded, Error> {
        if !self.enabled {
            return Ok(PresentNeeded::No);
        }
        match event {
            OverlayEvent::MediaButtons(media_event) => {
                let now_ns = fasync::BootInstant::now().into_nanos();
                let prev_mode = self.shortcut_tracker.mode();
                let prev_count = self.shortcut_tracker.count();
                let prev_confirm = self.shortcut_tracker.confirm_close();
                let mode = self.shortcut_tracker.on_media_buttons_event(&media_event, now_ns);

                // Arm/refresh the timeout timer before any `.await` so async renderer setup latency
                // or early errors never delay or drop the press-interval deadline.
                if mode != prev_mode || self.shortcut_tracker.count() != prev_count {
                    self.rearm_timer(now_ns);
                }
                if mode != prev_mode || self.shortcut_tracker.confirm_close() != prev_confirm {
                    self.request_sync_overlay(flatland, id_generator, has_present_credit).await
                } else {
                    Ok(PresentNeeded::No)
                }
            }
            OverlayEvent::PressTimeoutTick => {
                let now_ns = fasync::BootInstant::now().into_nanos();
                let prev_mode = self.shortcut_tracker.mode();
                let mode = self.shortcut_tracker.on_timer_tick(now_ns);
                self.rearm_timer(now_ns);
                if mode != prev_mode {
                    self.request_sync_overlay(flatland, id_generator, has_present_credit).await
                } else {
                    Ok(PresentNeeded::No)
                }
            }
            OverlayEvent::ReleaseFenceSignaled => {
                self.release_fence_wait_task = None;
                self.waiting_release_fence_koid = None;
                if self.shortcut_tracker.mode().is_visible() {
                    self.request_sync_overlay(flatland, id_generator, has_present_credit).await
                } else {
                    Ok(PresentNeeded::No)
                }
            }
        }
    }

    /// Flushes any deferred overlay render once the host receives `Flatland::OnNextFrameBegin`
    /// present credits (needed until present credits are deprecated in `b/549201450`).
    ///
    /// Returns `Ok(PresentNeeded::Yes)` if Flatland2 commands were enqueued on `flatland` so the
    /// caller should schedule a `Flatland::Present`.
    ///
    /// # Errors
    ///
    /// Returns an error if issuing Flatland2 scene-graph or layer commands fails.
    pub async fn flush_pending(
        &mut self,
        flatland: &ui_comp::FlatlandProxy,
        id_generator: &mut IdGenerator,
    ) -> Result<PresentNeeded, Error> {
        if self.enabled && self.render_dirty {
            self.sync_overlay(flatland, id_generator).await
        } else {
            Ok(PresentNeeded::No)
        }
    }

    /// Syncs overlay rendering and Flatland layer state when present credits are available, or
    /// marks the overlay dirty and returns `Ok(PresentNeeded::No)` to defer until
    /// [`Self::flush_pending`].
    async fn request_sync_overlay(
        &mut self,
        flatland: &ui_comp::FlatlandProxy,
        id_generator: &mut IdGenerator,
        has_present_credit: bool,
    ) -> Result<PresentNeeded, Error> {
        let mode = self.shortcut_tracker.mode();
        // A no-op hide when no renderer or layer image is allocated enqueues zero Flatland
        // commands, so it can clear pending latches immediately without waiting for a credit.
        if has_present_credit || (!mode.is_visible() && self.renderer.is_none()) {
            self.sync_overlay(flatland, id_generator).await
        } else {
            self.render_dirty = true;
            Ok(PresentNeeded::No)
        }
    }

    /// Synchronizes Vulkan rendering and Flatland2 layer commands with the current overlay state,
    /// returning `Ok(PresentNeeded::Yes)` when Flatland commands were enqueued and require a
    /// `Flatland::Present`.
    async fn sync_overlay(
        &mut self,
        flatland: &ui_comp::FlatlandProxy,
        id_generator: &mut IdGenerator,
    ) -> Result<PresentNeeded, Error> {
        let mode = self.shortcut_tracker.mode();

        if !mode.is_visible() {
            // Tear down all overlay rendering state on hide: reset the Flatland2 layer to
            // `CompositionMode::Invisible` (which unbinds its image without mutating the transform
            // or layer-stack graph), release the Flatland2 image IDs, and drop the Vulkan renderer.
            self.render_dirty = false;
            self.renderer_init_failed = false;
            self.release_fence_wait_task = None;
            self.waiting_release_fence_koid = None;
            if let Some(renderer) = self.renderer.take() {
                flatland
                    .reset_layer(&self.overlay_layer_id)
                    .context("reset diagnostic overlay layer")?;
                // Full teardown on hide trades show-time Vulkan/sysmem setup latency on the host
                // loop for zero GPU, sysmem VMO, and ICD memory footprint while hidden/idle.
                renderer.release(flatland)?;
                return Ok(PresentNeeded::Yes);
            }
            return Ok(PresentNeeded::No);
        }

        if self.renderer.is_none() && !self.renderer_init_failed {
            match self.renderer_factory.create(flatland, id_generator).await {
                Ok(renderer) => self.renderer = Some(renderer),
                Err(e) => {
                    warn!("Failed to initialize Flatland diagnostic overlay renderer: {:?}", e);
                    self.render_dirty = false;
                    self.renderer_init_failed = true;
                    return Ok(PresentNeeded::No);
                }
            }
        }
        // Clear `render_dirty` after async initialization succeeds so canceling the future at
        // `.await` preserves the pending show for `flush_pending()`.
        self.render_dirty = false;

        let Some(renderer) = &mut self.renderer else {
            return Ok(PresentNeeded::No);
        };

        let hud_lines = default_hud_lines();
        // TODO(https://fxbug.dev/571154588): Wire live diagnostic lines and increment
        // `hud_generation` on updates.
        let params = OverlayRenderParams {
            display_size: self.display_size,
            custom_origin: self.custom_origin,
            mode,
            confirm_close: self.shortcut_tracker.confirm_close(),
            opacity: self.opacity,
            hud_generation: 0,
            hud_lines: &hud_lines,
        };
        let render_outcome = match renderer.render_and_attach(
            flatland,
            &self.overlay_transform_id,
            &self.overlay_layer_id,
            &params,
        ) {
            Ok(outcome) => outcome,
            Err(e) => {
                // Treat per-frame render/submit failures as fatal for this renderer instance so the
                // next show starts with fresh Vulkan fences and buffers rather than reusing a
                // potentially broken buffer or fence state.
                warn!("Failed to render diagnostic overlay frame: {:?}", e);
                self.release_fence_wait_task = None;
                self.waiting_release_fence_koid = None;
                self.renderer_init_failed = true;
                let broken_renderer = self.renderer.take();
                flatland
                    .reset_layer(&self.overlay_layer_id)
                    .context("reset diagnostic overlay layer after render failure")?;
                if let Some(renderer) = broken_renderer {
                    renderer.release(flatland)?;
                }
                return Ok(PresentNeeded::Yes);
            }
        };

        match render_outcome {
            RenderOutcome::Deferred { release_fence } => {
                let fence_koid = release_fence.koid().ok();
                if self.release_fence_wait_task.is_none()
                    || self.waiting_release_fence_koid != fence_koid
                {
                    self.waiting_release_fence_koid = fence_koid;
                    let sender = self.event_sender.clone();
                    self.release_fence_wait_task = Some(fasync::Task::spawn(async move {
                        let _ = fasync::OnSignals::new(&release_fence, zx::Signals::EVENT_SIGNALED)
                            .await;
                        let _ = sender.unbounded_send(OverlayEvent::ReleaseFenceSignaled);
                    }));
                }
                Ok(PresentNeeded::No)
            }
            RenderOutcome::Rendered { present_needed } => Ok(present_needed),
        }
    }

    fn rearm_timer(&mut self, now_ns: i64) {
        if let Some(delay_ns) = self.shortcut_tracker.next_timer_delay_ns(now_ns) {
            let sender = self.event_sender.clone();
            let deadline = fasync::BootInstant::from_nanos(now_ns.saturating_add(delay_ns));
            self.timer_task = Some(fasync::Task::spawn(async move {
                fasync::Timer::new(deadline).await;
                let _ = sender.unbounded_send(OverlayEvent::PressTimeoutTick);
            }));
        } else {
            self.timer_task = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use fidl::endpoints::create_proxy_and_stream;
    use futures::channel::mpsc::{UnboundedReceiver, unbounded};
    use futures::{FutureExt, StreamExt, TryStreamExt};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::task::Poll;

    /// Connects a `FlatlandProxy` via `FlatlandFactory::CreateFlatland` with
    /// `FlatlandConfig { use_flatland2: Some(true), ..Default::default() }`, verifying the
    /// Flatland2 session opt-in handshake while returning the server `FlatlandRequestStream`.
    async fn create_flatland2_proxy_and_stream()
    -> (ui_comp::FlatlandProxy, ui_comp::FlatlandRequestStream) {
        let (factory_proxy, mut factory_stream) =
            create_proxy_and_stream::<ui_comp::FlatlandFactoryMarker>();
        let (flatland_proxy, flatland_server_end) =
            fidl::endpoints::create_proxy::<ui_comp::FlatlandMarker>();
        let (res, stream) = futures::join!(
            factory_proxy.create_flatland(
                flatland_server_end,
                &ui_comp::FlatlandConfig { use_flatland2: Some(true), ..Default::default() },
            ),
            async {
                let Some(ui_comp::FlatlandFactoryRequest::CreateFlatland {
                    server_end,
                    config,
                    responder,
                }) = factory_stream.try_next().await.expect("CreateFlatland request")
                else {
                    panic!("Expected FlatlandFactory::CreateFlatland");
                };
                assert_eq!(config.use_flatland2, Some(true));
                let stream = server_end.into_stream();
                responder.send(Ok(())).expect("ack CreateFlatland");
                stream
            }
        );
        res.expect("CreateFlatland FIDL call succeeded").expect("CreateFlatland returned Ok");
        (flatland_proxy, stream)
    }

    fn press_event() -> MediaButtonsEvent {
        MediaButtonsEvent { volume_up: Some(true), volume_down: Some(true), ..Default::default() }
    }

    fn release_event() -> MediaButtonsEvent {
        MediaButtonsEvent { volume_up: Some(false), volume_down: Some(false), ..Default::default() }
    }

    #[derive(Default)]
    struct FakeRendererState {
        create_calls: usize,
        fail_create: bool,
        create_delay: Option<zx::BootDuration>,
        fail_render: bool,
        render_calls: usize,
        last_display_size: Option<fmath::SizeU>,
        release_calls: usize,
        deferred_fence: Option<zx::Event>,
    }

    struct FakeRendererFactory {
        state: Rc<RefCell<FakeRendererState>>,
    }

    impl OverlayRendererFactory for FakeRendererFactory {
        fn create<'a>(
            &'a mut self,
            flatland: &'a ui_comp::FlatlandProxy,
            id_generator: &'a mut IdGenerator,
        ) -> LocalBoxFuture<'a, Result<Box<dyn OverlayRenderer>, Error>> {
            let state = self.state.clone();
            Box::pin(async move {
                let delay = {
                    let mut st = state.borrow_mut();
                    st.create_calls += 1;
                    if st.fail_create {
                        return Err(anyhow!("simulated renderer init failure"));
                    }
                    st.create_delay
                };
                if let Some(delay) = delay {
                    fasync::Timer::new(fasync::BootInstant::after(delay)).await;
                }
                let image_id = ui_comp::ImageId { value: id_generator.next_content_id().value };
                let (token_a, _token_b) = zx::EventPair::create();
                flatland.create_image2(
                    &image_id,
                    ui_comp::BufferCollectionImportToken { value: token_a },
                    0,
                    &ui_comp::ImageProperties::default(),
                )?;
                Ok(Box::new(FakeRenderer { state: state.clone(), image_id })
                    as Box<dyn OverlayRenderer>)
            })
        }
    }

    struct FakeRenderer {
        state: Rc<RefCell<FakeRendererState>>,
        image_id: ui_comp::ImageId,
    }

    impl OverlayRenderer for FakeRenderer {
        fn render_and_attach(
            &mut self,
            flatland: &ui_comp::FlatlandProxy,
            _overlay_transform_id: &ui_comp::TransformId,
            overlay_layer_id: &ui_comp::LayerId,
            params: &OverlayRenderParams<'_>,
        ) -> Result<RenderOutcome, Error> {
            let mut st = self.state.borrow_mut();
            st.render_calls += 1;
            st.last_display_size = Some(params.display_size);
            if st.fail_render {
                return Err(anyhow!("simulated render failure"));
            }
            if let Some(fence) = st.deferred_fence.as_ref() {
                if matches!(
                    fence
                        .wait_one(zx::Signals::EVENT_SIGNALED, zx::MonotonicInstant::INFINITE_PAST),
                    zx::WaitResult::TimedOut(_)
                ) {
                    let dup = fence.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
                    return Ok(RenderOutcome::Deferred { release_fence: dup });
                }
                st.deferred_fence = None;
            }
            flatland.set_layer_properties(
                overlay_layer_id,
                &ui_comp::LayerProperties {
                    composition_mode: Some(ui_comp::CompositionMode::Image),
                    ..Default::default()
                },
            )?;
            flatland.set_layer_image(overlay_layer_id, &self.image_id, None, None)?;
            Ok(RenderOutcome::Rendered { present_needed: PresentNeeded::Yes })
        }

        fn release(self: Box<Self>, flatland: &ui_comp::FlatlandProxy) -> Result<(), Error> {
            self.state.borrow_mut().release_calls += 1;
            flatland.release_image2(&self.image_id)?;
            Ok(())
        }
    }

    async fn setup_test_controller() -> (
        OverlayController,
        ui_comp::FlatlandProxy,
        ui_comp::FlatlandRequestStream,
        IdGenerator,
        UnboundedReceiver<OverlayEvent>,
        Rc<RefCell<FakeRendererState>>,
    ) {
        let (flatland, mut stream) = create_flatland2_proxy_and_stream().await;
        let mut id_gen = IdGenerator::new();
        let (tx, rx) = unbounded();
        let state = Rc::new(RefCell::new(FakeRendererState::default()));
        let controller = OverlayController::new_with_factory(
            &flatland,
            &mut id_gen,
            fmath::SizeU { width: 480, height: 800 },
            true,
            false,
            tx,
            Box::new(FakeRendererFactory { state: state.clone() }),
        )
        .expect("create controller");
        for _ in 0..6 {
            let _ = stream.try_next().await.expect("init request");
        }
        (controller, flatland, stream, id_gen, rx, state)
    }

    async fn press_chords(
        controller: &mut OverlayController,
        flatland: &ui_comp::FlatlandProxy,
        id_gen: &mut IdGenerator,
        has_present_credit: bool,
        count: usize,
    ) -> PresentNeeded {
        let mut last = PresentNeeded::No;
        for _ in 0..count {
            last = controller
                .handle_event(
                    flatland,
                    id_gen,
                    has_present_credit,
                    OverlayEvent::MediaButtons(press_event()),
                )
                .await
                .unwrap();
            let rel = controller
                .handle_event(
                    flatland,
                    id_gen,
                    has_present_credit,
                    OverlayEvent::MediaButtons(release_event()),
                )
                .await
                .unwrap();
            if rel.is_yes() {
                last = rel;
            }
        }
        last
    }

    async fn press_power(
        controller: &mut OverlayController,
        flatland: &ui_comp::FlatlandProxy,
        id_gen: &mut IdGenerator,
        has_present_credit: bool,
    ) -> PresentNeeded {
        let power_press = MediaButtonsEvent { power: Some(true), ..Default::default() };
        let power_release = MediaButtonsEvent { power: Some(false), ..Default::default() };
        let press_needed = controller
            .handle_event(
                flatland,
                id_gen,
                has_present_credit,
                OverlayEvent::MediaButtons(power_press),
            )
            .await
            .unwrap();
        let rel_needed = controller
            .handle_event(
                flatland,
                id_gen,
                has_present_credit,
                OverlayEvent::MediaButtons(power_release),
            )
            .await
            .unwrap();
        if press_needed.is_yes() || rel_needed.is_yes() {
            PresentNeeded::Yes
        } else {
            PresentNeeded::No
        }
    }

    async fn assert_flatland2_image_attach(
        stream: &mut ui_comp::FlatlandRequestStream,
        expected_layer_id: u64,
    ) {
        let Some(ui_comp::FlatlandRequest::CreateImage2 { .. }) =
            stream.try_next().await.expect("CreateImage2")
        else {
            panic!("Expected CreateImage2");
        };
        let Some(ui_comp::FlatlandRequest::SetLayerProperties { layer_id, properties, .. }) =
            stream.try_next().await.expect("SetLayerProperties")
        else {
            panic!("Expected SetLayerProperties");
        };
        assert_eq!(layer_id.value, expected_layer_id);
        assert_eq!(properties.composition_mode, Some(ui_comp::CompositionMode::Image));
        let Some(ui_comp::FlatlandRequest::SetLayerImage { layer_id, .. }) =
            stream.try_next().await.expect("SetLayerImage")
        else {
            panic!("Expected SetLayerImage");
        };
        assert_eq!(layer_id.value, expected_layer_id);
        assert!(
            stream.try_next().now_or_never().is_none(),
            "unexpected extra Flatland command (such as AddChild) after SetLayerImage"
        );
    }

    async fn assert_flatland2_layer_teardown(
        stream: &mut ui_comp::FlatlandRequestStream,
        expected_layer_id: u64,
    ) {
        let Some(ui_comp::FlatlandRequest::ResetLayer { layer_id, .. }) =
            stream.try_next().await.expect("ResetLayer")
        else {
            panic!("Expected ResetLayer");
        };
        assert_eq!(layer_id.value, expected_layer_id);
        let Some(ui_comp::FlatlandRequest::ReleaseImage2 { .. }) =
            stream.try_next().await.expect("ReleaseImage2")
        else {
            panic!("Expected ReleaseImage2");
        };
    }

    #[fuchsia::test]
    fn test_is_overlay_enabled() {
        assert!(!is_overlay_enabled(false, 0));
        assert!(is_overlay_enabled(true, 0));
        assert!(is_overlay_enabled(false, 1));
        assert!(is_overlay_enabled(true, 2));
    }

    #[fuchsia::test]
    async fn test_overlay_controller_public_new_debug_and_disabled() {
        // 1. Disabled controller skips all Flatland2 setup calls and ignores events/resizes/flushes.
        let (flatland_disabled, mut disabled_stream) = create_flatland2_proxy_and_stream().await;
        let mut id_gen_disabled = IdGenerator::new();
        let (tx_disabled, _rx_disabled) = unbounded();
        let mut disabled = OverlayController::new(
            &flatland_disabled,
            &mut id_gen_disabled,
            fmath::SizeU { width: 480, height: 800 },
            false,
            tx_disabled,
        )
        .expect("create disabled controller");
        assert!(format!("{disabled:?}").contains("OverlayController"));
        assert!(
            disabled_stream.try_next().now_or_never().is_none(),
            "disabled controller must not enqueue Flatland setup commands"
        );
        assert_eq!(
            disabled
                .set_display_size(
                    &flatland_disabled,
                    &mut id_gen_disabled,
                    true,
                    fmath::SizeU { width: 800, height: 1280 },
                )
                .await
                .unwrap(),
            PresentNeeded::No
        );
        assert_eq!(
            press_chords(&mut disabled, &flatland_disabled, &mut id_gen_disabled, true, 3).await,
            PresentNeeded::No
        );
        assert_eq!(disabled.mode(), OverlayDisplayMode::Hidden);
        assert_eq!(
            disabled.flush_pending(&flatland_disabled, &mut id_gen_disabled).await.unwrap(),
            PresentNeeded::No
        );
        assert!(disabled_stream.try_next().now_or_never().is_none());

        // 2. Enabled public `OverlayController::new()` emits the 6 Flatland2 setup commands.
        let (flatland, mut stream) = create_flatland2_proxy_and_stream().await;
        let mut id_gen = IdGenerator::new();
        let (tx, _rx) = unbounded();
        let enabled = OverlayController::new(
            &flatland,
            &mut id_gen,
            fmath::SizeU { width: 480, height: 800 },
            true,
            tx,
        )
        .expect("create enabled controller");
        assert!(format!("{enabled:?}").contains("OverlayController"));
        for _ in 0..6 {
            assert!(stream.try_next().await.expect("init request").is_some());
        }

        // 3. Unwritable Flatland channel causes `OverlayController::new()` to return `Err`.
        let (client_end, _server_end) = zx::Channel::create();
        let read_only_channel =
            client_end.replace_handle(zx::Rights::READ | zx::Rights::WAIT).unwrap();
        let read_only_flatland =
            ui_comp::FlatlandProxy::new(fidl::AsyncChannel::from_channel(read_only_channel));
        assert!(
            OverlayController::new(
                &read_only_flatland,
                &mut id_gen,
                fmath::SizeU { width: 480, height: 800 },
                true,
                unbounded().0,
            )
            .is_err()
        );
    }

    #[fuchsia::test]
    async fn test_overlay_controller_creates_flatland2_layer_and_defers_without_credit() {
        let (flatland, mut stream) = create_flatland2_proxy_and_stream().await;
        let mut id_gen = IdGenerator::new();
        let (tx, _rx) = unbounded();
        let state = Rc::new(RefCell::new(FakeRendererState::default()));
        let mut controller = OverlayController::new_with_factory(
            &flatland,
            &mut id_gen,
            fmath::SizeU { width: 480, height: 800 },
            true,
            false,
            tx,
            Box::new(FakeRendererFactory { state: state.clone() }),
        )
        .expect("create controller");
        assert_eq!(controller.overlay_transform_id().value, 1);
        assert_eq!(controller.overlay_layer_id.value, 2);
        assert_eq!(controller.mode(), OverlayDisplayMode::Hidden);

        // Verify Flatland2 initialization sequence on `stream`.
        let Some(ui_comp::FlatlandRequest::CreateTransform { transform_id, .. }) =
            stream.try_next().await.expect("CreateTransform")
        else {
            panic!("Expected CreateTransform");
        };
        assert_eq!(transform_id.value, 1);
        let Some(ui_comp::FlatlandRequest::SetHitRegions { transform_id, regions, .. }) =
            stream.try_next().await.expect("SetHitRegions")
        else {
            panic!("Expected SetHitRegions");
        };
        assert_eq!(transform_id.value, 1);
        assert!(regions.is_empty());
        let Some(ui_comp::FlatlandRequest::CreateLayer { layer_id, .. }) =
            stream.try_next().await.expect("CreateLayer")
        else {
            panic!("Expected CreateLayer");
        };
        assert_eq!(layer_id.value, 2);
        let Some(ui_comp::FlatlandRequest::CreateLayerStack { stack_id, .. }) =
            stream.try_next().await.expect("CreateLayerStack")
        else {
            panic!("Expected CreateLayerStack");
        };
        assert_eq!(stack_id.value, 3);
        let Some(ui_comp::FlatlandRequest::SetStackLayers { stack_id, layers, .. }) =
            stream.try_next().await.expect("SetStackLayers")
        else {
            panic!("Expected SetStackLayers");
        };
        assert_eq!(stack_id.value, 3);
        assert_eq!(layers, vec![ui_comp::LayerId { value: 2 }]);
        let Some(ui_comp::FlatlandRequest::SetTransformContent { transform_id, content, .. }) =
            stream.try_next().await.expect("SetTransformContent")
        else {
            panic!("Expected SetTransformContent");
        };
        assert_eq!(transform_id.value, 1);
        assert_eq!(
            content,
            Some(Box::new(ui_comp::TransformContent::LayerStack(ui_comp::LayerStackId {
                value: 3
            })))
        );

        // 1. Uncredited show + Power dismiss BEFORE attach clears `render_dirty` immediately so a
        // subsequent `flush_pending()` is a no-op.
        assert_eq!(
            press_chords(&mut controller, &flatland, &mut id_gen, false, 3).await,
            PresentNeeded::No
        );
        assert!(controller.mode().is_visible());
        assert_eq!(state.borrow().create_calls, 0);
        assert_eq!(
            press_power(&mut controller, &flatland, &mut id_gen, false).await,
            PresentNeeded::No
        );
        assert_eq!(controller.mode(), OverlayDisplayMode::Hidden);
        assert_eq!(
            controller.flush_pending(&flatland, &mut id_gen).await.unwrap(),
            PresentNeeded::No
        );
        assert_eq!(state.borrow().create_calls, 0);
        assert!(stream.try_next().now_or_never().is_none());

        // 2. Three presses without present credit defer rendering (`PresentNeeded::No`), then
        // flush once `flush_pending` is called, and a second `flush_pending()` is a clean no-op.
        assert_eq!(
            press_chords(&mut controller, &flatland, &mut id_gen, false, 3).await,
            PresentNeeded::No
        );
        assert_eq!(
            controller.flush_pending(&flatland, &mut id_gen).await.unwrap(),
            PresentNeeded::Yes
        );
        assert_eq!(state.borrow().create_calls, 1);
        assert_eq!(state.borrow().render_calls, 1);
        assert_flatland2_image_attach(&mut stream, 2).await;

        assert_eq!(
            controller.flush_pending(&flatland, &mut id_gen).await.unwrap(),
            PresentNeeded::No
        );
        assert_eq!(state.borrow().render_calls, 1);

        // 3. `set_display_size()` with `has_present_credit = false` while visible defers until
        // `flush_pending()`.
        assert_eq!(
            controller
                .set_display_size(
                    &flatland,
                    &mut id_gen,
                    false,
                    fmath::SizeU { width: 720, height: 1280 },
                )
                .await
                .unwrap(),
            PresentNeeded::No
        );
        assert_eq!(state.borrow().render_calls, 1);
        assert_eq!(
            controller.flush_pending(&flatland, &mut id_gen).await.unwrap(),
            PresentNeeded::Yes
        );
        assert_eq!(state.borrow().render_calls, 2);
        let _ = stream.try_next().await.expect("SetLayerProperties on resize");
        let _ = stream.try_next().await.expect("SetLayerImage on resize");

        // 4. Power dismiss with `has_present_credit = false` after attach defers `ResetLayer` and
        // `ReleaseImage2` until `flush_pending()`.
        assert_eq!(
            press_power(&mut controller, &flatland, &mut id_gen, false).await,
            PresentNeeded::No
        );
        assert_eq!(state.borrow().release_calls, 0);
        assert_eq!(
            controller.flush_pending(&flatland, &mut id_gen).await.unwrap(),
            PresentNeeded::Yes
        );
        assert_eq!(state.borrow().release_calls, 1);
        assert_flatland2_layer_teardown(&mut stream, 2).await;
    }

    #[fuchsia::test]
    async fn test_overlay_controller_async_release_fence_hide_and_failure_latch() {
        let (mut controller, flatland, mut stream, mut id_gen, mut rx, state) =
            setup_test_controller().await;

        // Start with a failing factory to verify failure latches while visible and resets on hide.
        state.borrow_mut().fail_create = true;
        assert_eq!(
            press_chords(&mut controller, &flatland, &mut id_gen, true, 3).await,
            PresentNeeded::No
        );
        assert_eq!(state.borrow().create_calls, 1);

        // Press 4 while visible does not retry the failed factory.
        assert_eq!(
            press_chords(&mut controller, &flatland, &mut id_gen, true, 1).await,
            PresentNeeded::No
        );
        assert_eq!(state.borrow().create_calls, 1);

        // Hiding resets `renderer_init_failed`.
        assert_eq!(
            press_power(&mut controller, &flatland, &mut id_gen, true).await,
            PresentNeeded::No
        );
        assert_eq!(controller.mode(), OverlayDisplayMode::Hidden);

        // Allow factory creation, but gate the first render behind an unsignaled release fence.
        let release_fence = zx::Event::create();
        let fence_to_signal = release_fence.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        {
            let mut st = state.borrow_mut();
            st.fail_create = false;
            st.deferred_fence = Some(release_fence);
        }

        assert_eq!(
            press_chords(&mut controller, &flatland, &mut id_gen, true, 3).await,
            PresentNeeded::No
        );
        assert_eq!(state.borrow().create_calls, 2);
        assert_eq!(state.borrow().render_calls, 1);

        // A second event while the same `release_fence` is unsignaled deduplicates the waiter so
        // signaling once sends only one `ReleaseFenceSignaled`.
        assert_eq!(
            controller
                .handle_event(
                    &flatland,
                    &mut id_gen,
                    true,
                    OverlayEvent::MediaButtons(release_event()),
                )
                .await
                .unwrap(),
            PresentNeeded::No
        );

        fence_to_signal.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED).unwrap();
        let wake_event = rx.next().await.expect("wake event");
        assert_eq!(wake_event, OverlayEvent::ReleaseFenceSignaled);
        assert!(
            rx.try_recv().is_err(),
            "duplicate ReleaseFenceSignaled should not be queued for the same fence"
        );

        assert_eq!(
            controller.handle_event(&flatland, &mut id_gen, true, wake_event).await.unwrap(),
            PresentNeeded::Yes,
            "render should proceed and enqueue Flatland2 commands once release fence signals"
        );
        assert_eq!(state.borrow().render_calls, 2);
        assert_flatland2_image_attach(&mut stream, 2).await;

        // Hiding after attach sends `ResetLayer` then `ReleaseImage2` (via `renderer.release()`).
        assert_eq!(
            press_power(&mut controller, &flatland, &mut id_gen, true).await,
            PresentNeeded::Yes
        );
        assert_eq!(state.borrow().release_calls, 1);
        assert_flatland2_layer_teardown(&mut stream, 2).await;

        // A stale `ReleaseFenceSignaled` arriving while `Hidden` is a no-op and does not recreate
        // the renderer.
        assert_eq!(
            controller
                .handle_event(&flatland, &mut id_gen, true, OverlayEvent::ReleaseFenceSignaled)
                .await
                .unwrap(),
            PresentNeeded::No
        );
        assert!(controller.renderer.is_none());
        assert_eq!(state.borrow().create_calls, 2);
    }

    #[fuchsia::test]
    fn test_overlay_controller_fake_time_timeout_and_power_dismiss() {
        fn run_ready<F: std::future::Future>(exec: &mut fasync::TestExecutor, fut: F) -> F::Output {
            let mut fut = std::pin::pin!(fut);
            let val = match exec.run_until_stalled(&mut fut) {
                Poll::Ready(val) => val,
                Poll::Pending => panic!("future unexpectedly pending under fake time"),
            };
            // Poll newly spawned background tasks (such as `timer_task`) so their timers
            // register with the executor before the caller advances fake time.
            let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
            val
        }

        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let (flatland, _stream) = run_ready(&mut exec, create_flatland2_proxy_and_stream());
        let mut id_gen = IdGenerator::new();
        let (tx, mut rx) = unbounded();
        let state = Rc::new(RefCell::new(FakeRendererState::default()));
        let mut controller = OverlayController::new_with_factory(
            &flatland,
            &mut id_gen,
            fmath::SizeU { width: 480, height: 800 },
            true,
            false,
            tx,
            Box::new(FakeRendererFactory { state: state.clone() }),
        )
        .expect("create controller");

        // 1. Two presses (mode stays `Hidden`) arm the press-timeout timer; advancing past
        // `MAX_PRESS_INTERVAL_NS` fires `PressTimeoutTick`, returns `PresentNeeded::No`, clears
        // `timer_task`, and resets count so 2 subsequent presses still stay `Hidden`.
        assert_eq!(
            run_ready(&mut exec, press_chords(&mut controller, &flatland, &mut id_gen, true, 2)),
            PresentNeeded::No
        );
        assert!(controller.timer_task.is_some());
        exec.set_fake_time(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_nanos(
            MAX_PRESS_INTERVAL_NS + 1,
        )));
        assert!(exec.wake_expired_timers());
        let Poll::Ready(Some(early_tick)) = exec.run_until_stalled(&mut rx.next()) else {
            panic!("Expected PressTimeoutTick after press 2 timeout");
        };
        assert_eq!(
            run_ready(
                &mut exec,
                controller.handle_event(&flatland, &mut id_gen, true, early_tick),
            )
            .unwrap(),
            PresentNeeded::No
        );
        assert!(controller.timer_task.is_none());
        assert_eq!(
            run_ready(&mut exec, press_chords(&mut controller, &flatland, &mut id_gen, true, 2)),
            PresentNeeded::No
        );
        assert_eq!(controller.mode(), OverlayDisplayMode::Hidden);
        exec.set_fake_time(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_nanos(
            MAX_PRESS_INTERVAL_NS + 1,
        )));
        assert!(exec.wake_expired_timers());
        let Poll::Ready(Some(reset_tick)) = exec.run_until_stalled(&mut rx.next()) else {
            panic!("Expected PressTimeoutTick after second 2-press sequence");
        };
        assert_eq!(
            run_ready(
                &mut exec,
                controller.handle_event(&flatland, &mut id_gen, true, reset_tick),
            )
            .unwrap(),
            PresentNeeded::No
        );

        // 2. Three presses with 120ms async renderer init latency still fire `PressTimeoutTick`
        // at `MAX_PRESS_INTERVAL_NS` from press 3's input timestamp rather than drifting by 120ms.
        state.borrow_mut().create_delay = Some(zx::BootDuration::from_millis(120));
        let show_present = {
            let show_fut = press_chords(&mut controller, &flatland, &mut id_gen, true, 3);
            let mut show_fut = std::pin::pin!(show_fut);
            assert!(exec.run_until_stalled(&mut show_fut).is_pending());
            exec.set_fake_time(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(120),
            ));
            assert!(exec.wake_expired_timers());
            let Poll::Ready(show_present) = exec.run_until_stalled(&mut show_fut) else {
                panic!("Expected show future to finish after 120ms init delay");
            };
            let _ = exec.run_until_stalled(&mut std::future::pending::<()>());
            show_present
        };
        assert_eq!(show_present, PresentNeeded::Yes);
        assert_eq!(controller.mode(), OverlayDisplayMode::ActiveCountdown { remaining_presses: 2 });
        assert!(controller.timer_task.is_some());

        // Advance only the remaining `500ms - 120ms + 1ns` (`380_000_001ns`): timer must expire now!
        exec.set_fake_time(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_nanos(
            MAX_PRESS_INTERVAL_NS - 120_000_000 + 1,
        )));
        assert!(exec.wake_expired_timers());
        let Poll::Ready(Some(tick_event)) = exec.run_until_stalled(&mut rx.next()) else {
            panic!("Expected PressTimeoutTick at exact 500ms deadline despite 120ms init latency");
        };
        assert_eq!(tick_event, OverlayEvent::PressTimeoutTick);

        let needs_present =
            run_ready(&mut exec, controller.handle_event(&flatland, &mut id_gen, true, tick_event))
                .unwrap();
        assert_eq!(needs_present, PresentNeeded::Yes);
        assert_eq!(controller.mode(), OverlayDisplayMode::DiagnosticsIdle);
        assert!(controller.timer_task.is_none());

        // 3. A later Power press transitions to `Hidden` and keeps the timer cleared.
        let hide_present =
            run_ready(&mut exec, press_power(&mut controller, &flatland, &mut id_gen, true));
        assert_eq!(hide_present, PresentNeeded::Yes);
        assert_eq!(controller.mode(), OverlayDisplayMode::Hidden);
        assert!(controller.timer_task.is_none());
    }

    #[fuchsia::test]
    async fn test_overlay_controller_set_display_size_and_render_failure_recovery() {
        let (mut controller, flatland, mut stream, mut id_gen, _rx, state) =
            setup_test_controller().await;

        // Changing display size while hidden does not render.
        assert_eq!(
            controller
                .set_display_size(
                    &flatland,
                    &mut id_gen,
                    true,
                    fmath::SizeU { width: 600, height: 900 },
                )
                .await
                .unwrap(),
            PresentNeeded::No
        );
        assert_eq!(state.borrow().render_calls, 0);

        // Show overlay -> renders with `600x900`.
        assert_eq!(
            press_chords(&mut controller, &flatland, &mut id_gen, true, 3).await,
            PresentNeeded::Yes
        );
        assert_eq!(state.borrow().render_calls, 1);
        assert_eq!(
            state.borrow().last_display_size,
            Some(fmath::SizeU { width: 600, height: 900 })
        );
        assert_flatland2_image_attach(&mut stream, 2).await;

        // Setting the same size while visible is a no-op.
        assert_eq!(
            controller
                .set_display_size(
                    &flatland,
                    &mut id_gen,
                    true,
                    fmath::SizeU { width: 600, height: 900 },
                )
                .await
                .unwrap(),
            PresentNeeded::No
        );
        assert_eq!(state.borrow().render_calls, 1);

        // Changing to a new size while visible triggers a re-render.
        assert_eq!(
            controller
                .set_display_size(
                    &flatland,
                    &mut id_gen,
                    true,
                    fmath::SizeU { width: 800, height: 480 },
                )
                .await
                .unwrap(),
            PresentNeeded::Yes
        );
        assert_eq!(state.borrow().render_calls, 2);
        assert_eq!(
            state.borrow().last_display_size,
            Some(fmath::SizeU { width: 800, height: 480 })
        );
        let _ = stream.try_next().await.expect("SetLayerProperties on resize");
        let _ = stream.try_next().await.expect("SetLayerImage on resize");

        // Simulate a render error: controller drops the broken renderer, latches
        // `renderer_init_failed`, emits `ResetLayer` + `ReleaseImage2`, and returns
        // `PresentNeeded::Yes`.
        state.borrow_mut().fail_render = true;
        assert_eq!(
            controller
                .set_display_size(
                    &flatland,
                    &mut id_gen,
                    true,
                    fmath::SizeU { width: 720, height: 1280 },
                )
                .await
                .unwrap(),
            PresentNeeded::Yes
        );
        assert!(controller.renderer.is_none());
        assert!(controller.renderer_init_failed);
        assert_eq!(state.borrow().release_calls, 1);
        assert_flatland2_layer_teardown(&mut stream, 2).await;

        // Hide and re-show creates a new renderer and attaches cleanly without `AddChild`.
        state.borrow_mut().fail_render = false;
        assert_eq!(
            press_power(&mut controller, &flatland, &mut id_gen, true).await,
            PresentNeeded::No
        );
        assert_eq!(
            press_chords(&mut controller, &flatland, &mut id_gen, true, 3).await,
            PresentNeeded::Yes
        );
        assert_eq!(state.borrow().create_calls, 2);
        assert!(controller.renderer.is_some());
        assert_flatland2_image_attach(&mut stream, 2).await;
    }
}
