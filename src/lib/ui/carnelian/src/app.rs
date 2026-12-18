// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::IdGenerator2;
use crate::app::strategies::base::{AppStrategyPtr, create_app_strategy};
use crate::app::strategies::framebuffer::DisplayId;
use crate::drawing::DisplayRotation;
use crate::geometry::Size;
use crate::input::{DeviceId, UserInputMessage};
use crate::message::Message;
use crate::scene::facets::FacetId;
use crate::view::strategies::base::ViewStrategyParams;
use crate::view::{ViewAssistantPtr, ViewController, ViewKey};
use anyhow::{Context as _, Error, bail, format_err};
use fidl_fuchsia_hardware_display::{
    ClientPriorityValue, CoordinatorListenerRequest, ProviderProxy,
};
use fidl_fuchsia_hardware_display_types::PowerMode;
use fidl_fuchsia_input_report as fidl_input_report;
use fuchsia_async::{self as fasync, DurationExt, Timer};
use fuchsia_component::{self as component};
use fuchsia_trace::duration;

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use futures::channel::oneshot;
use futures::future::{Either, Future};
use serde::Deserialize;
use std::any::Any;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs;
use std::path::PathBuf;
use std::pin::{Pin, pin};
use std::sync::OnceLock;

pub(crate) mod strategies;

/// Type alias for a non-sync future
pub type LocalBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

const fn keyboard_autorepeat_default() -> bool {
    true
}

fn duration_from_millis(time_in_millis: u64) -> Result<std::time::Duration, Error> {
    Ok(std::time::Duration::from_millis(time_in_millis))
}

fn deserialize_millis<'de, D>(deserializer: D) -> Result<std::time::Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let ms = u64::deserialize(deserializer)?;
    duration_from_millis(ms).map_err(serde::de::Error::custom)
}

const fn keyboard_autorepeat_slow_interval_default() -> std::time::Duration {
    const KEYBOARD_AUTOREPEAT_SLOW_INTERVAL: std::time::Duration =
        std::time::Duration::from_millis(250);
    KEYBOARD_AUTOREPEAT_SLOW_INTERVAL
}

const fn keyboard_autorepeat_fast_interval_default() -> std::time::Duration {
    const KEYBOARD_AUTOREPEAT_FAST_INTERVAL: std::time::Duration =
        std::time::Duration::from_millis(50);
    KEYBOARD_AUTOREPEAT_FAST_INTERVAL
}

const fn display_resource_release_delay_default() -> std::time::Duration {
    const DISPLAY_RESOURCE_RELEASE_DELAY_DEFAULT: std::time::Duration =
        std::time::Duration::from_secs(5);
    DISPLAY_RESOURCE_RELEASE_DELAY_DEFAULT
}

const fn startup_delay_default() -> std::time::Duration {
    const STARTUP_DELAY_DEFAULT: std::time::Duration = std::time::Duration::from_secs(0);
    STARTUP_DELAY_DEFAULT
}

/// Enum used by Config to control what sort of views
/// will be used.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewMode {
    /// Choose automatically based on the environment
    Auto,
    /// Only create views hosted by Scenic.
    Hosted,
    /// Only create views directly running directly on the display coordinator.
    Direct,
}

impl Default for ViewMode {
    fn default() -> Self {
        Self::Auto
    }
}

/// Grab-bag of configuration options for Carnelian apps.
#[derive(Debug, Deserialize)]
pub struct Config {
    #[serde(default = "keyboard_autorepeat_default")]
    /// Whether, when running without Scenic, this application should
    /// receive keyboard repeat events.
    pub keyboard_autorepeat: bool,
    #[serde(
        default = "keyboard_autorepeat_slow_interval_default",
        deserialize_with = "deserialize_millis"
    )]
    /// The initial and maximum interval between keyboard repeat events, in
    /// milliseconds, when running without Scenic.
    pub keyboard_autorepeat_slow_interval: std::time::Duration,
    #[serde(
        default = "keyboard_autorepeat_fast_interval_default",
        deserialize_with = "deserialize_millis"
    )]
    /// The minimum interval between keyboard repeat events, in
    /// milliseconds, when running without Scenic.
    pub keyboard_autorepeat_fast_interval: std::time::Duration,
    /// Client priority when connecting to the display coordinator. If not set,
    /// the client will use the priority value for primary clients.
    #[serde(default)]
    pub client_priority: Option<ClientPriorityValue>,
    /// What sort of view system to use.
    #[serde(default)]
    pub view_mode: ViewMode,
    #[serde(default)]
    /// Application option to exercise transparent rotation.
    pub display_rotation: DisplayRotation,
    #[serde(default)]
    /// Application option to select keymap. If named keymap is not found
    /// the fallback is US QWERTY.
    pub keymap_name: Option<String>,
    #[serde(
        default = "display_resource_release_delay_default",
        deserialize_with = "deserialize_millis"
    )]
    /// How long should carnelian wait before releasing display resources when
    /// it loses ownership of the display while running directly on the display. The default
    /// value is five seconds, so that the resource will not be rapidly allocated
    /// and deallocated when switching quickly between virtcon and the regular display.
    pub display_resource_release_delay: std::time::Duration,
    #[serde(default)]
    /// In a bringup build the display coordinator might not support multiple
    /// buffers so Carnelian might have to run with only a
    /// single buffer. This configuration option is to allow testing rendering
    /// with a single buffer even in build that supports multiple.
    pub buffer_count: Option<usize>,
    #[serde(default)]
    /// Whether input events are needed.
    pub input: bool,
    #[serde(default)]
    /// Whether output can be translucent and needs blending.
    pub needs_blending: bool,
    #[serde(default = "startup_delay_default", deserialize_with = "deserialize_millis")]
    /// How long to wait before entering event loop.
    pub startup_delay: std::time::Duration,
    #[serde(default)]
    /// When running directly on the display coordinator, only create a view
    /// for the primary (first connected) display and ignore secondary displays.
    pub primary_display_only: bool,
}

impl Config {
    pub(crate) fn get() -> &'static Config {
        // Some input tests access the config. Rather than requiring setup everywhere,
        // default the config values for testing purposes.
        CONFIG.get_or_init(|| Config::default())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            keyboard_autorepeat: keyboard_autorepeat_default(),
            keyboard_autorepeat_slow_interval: keyboard_autorepeat_slow_interval_default(),
            keyboard_autorepeat_fast_interval: keyboard_autorepeat_fast_interval_default(),
            client_priority: None,
            view_mode: ViewMode::default(),
            display_rotation: DisplayRotation::Deg0,
            keymap_name: None,
            display_resource_release_delay: display_resource_release_delay_default(),
            buffer_count: None,
            input: true,
            needs_blending: false,
            startup_delay: Default::default(),
            primary_display_only: false,
        }
    }
}

pub(crate) static CONFIG: OnceLock<Config> = OnceLock::new();

pub(crate) type InternalSender = UnboundedSender<MessageInternal>;

/// Target of a Any-based message
#[derive(Debug, Clone, Copy)]
pub enum MessageTarget {
    /// target a facet in a view
    Facet(ViewKey, FacetId),
    /// target the view assistant in a view.
    View(ViewKey),
    /// targe the application assistant.
    Application,
}

/// Options when creating a view.
pub type CreateViewOptions = Box<dyn Any>;

/// Context struct passed to the application assistant creator
// function.
#[derive(Clone)]
pub struct AppSender {
    sender: InternalSender,
}

impl AppSender {
    /// Send a message to a view controller.
    pub fn queue_message(&self, target: MessageTarget, message: Message) {
        self.sender
            .unbounded_send(MessageInternal::TargetedMessage(target, message))
            .expect("AppSender::queue_message - unbounded_send");
    }

    /// Request that a frame be rendered at the next appropriate time.
    pub fn request_render(&self, target: ViewKey) {
        self.sender
            .unbounded_send(MessageInternal::RequestRender(target))
            .expect("AppSender::request_render - unbounded_send");
    }

    /// Request that the display hosting `target` transition to `power_mode`.
    ///
    /// Only supported for views running directly on the display coordinator.
    /// Returns a receiver that resolves with the coordinator's result once the
    /// request completes.
    ///
    /// Rendering and VSync redraw suppression occur **only** while in
    /// [`PowerMode::Off`]: non-`Off` modes (including [`PowerMode::Doze`] and
    /// [`PowerMode::DozeSuspend`]) continue rendering even though `DozeSuspend`
    /// allows display hardware not to latch newly committed configs. While in
    /// `PowerMode::Off`, [`AppSender::request_render()`] stays pending without
    /// rendering; leaving `PowerMode::Off` for any non-`Off` mode queues a
    /// render and arms a one-shot wake render if `request_render()` arrives
    /// before the next render or `OnVsync2`.
    ///
    /// Requests are **not** deduplicated, matching the non-idempotent
    /// `fuchsia.hardware.display.Coordinator.SetDisplayPowerMode` FIDL method.
    /// Execution is serialized FIFO inside [`App`]'s single-threaded message
    /// loop, awaiting the coordinator RPC inline (blocking other `App` message
    /// handling, including `OnVsync2`/`Render` on other displays, `InputReport`,
    /// and targeted messages such as suspend-blocker notifications, until the
    /// RPC completes).
    /// Dropping the returned receiver does **not** cancel the queued request.
    ///
    /// The initial tracked mode for each display is [`PowerMode::On`]. Confirmed
    /// transitions are shared across all views hosted on the same `DisplayId`
    /// (including subsequently created views on that display) and are retained
    /// across `ownership_changed()` handoffs without resynchronization, because
    /// `Coordinator` exposes no power-mode query or change notification.
    ///
    /// # Errors
    ///
    /// The returned receiver resolves to `Ok(Ok(()))` on success, or to:
    /// * `Ok(Err(zx::Status::NOT_FOUND))` if `target` does not exist, or if the
    ///   hosting display was removed.
    /// * `Ok(Err(zx::Status::NOT_SUPPORTED))` for views without direct display
    ///   control (such as Flatland) or unsupported display engines/modes.
    /// * `Ok(Err(zx::Status::NOT_CONNECTED))` under current display coordinator
    ///   behavior when this client does not hold display ownership (note this is
    ///   current coordinator behavior rather than a guaranteed FIDL contract).
    /// * `Ok(Err(status))` passing through any other `zx::Status` returned by
    ///   `Coordinator.SetDisplayPowerMode` (with raw status `0` mapped to
    ///   [`zx::Status::INTERNAL`] via [`zx::Status::err_from_raw()`]).
    /// * `Ok(Err(zx::Status::PEER_CLOSED))` if the coordinator channel closes
    ///   with `PeerClosed` or `fidl::Epitaph::Explicit(Ok(()))`, while explicit
    ///   error epitaphs preserve their `zx::Status`.
    /// * `Ok(Err(zx::Status::INTERNAL))` for other FIDL transport errors.
    /// * `Err(oneshot::Canceled)` if [`App`] stops after enqueueing the request
    ///   and before handling it.
    ///
    /// # Panics
    ///
    /// Panics if called after [`App`] has already stopped and dropped its
    /// internal message receiver (in contrast to `Err(oneshot::Canceled)`, which
    /// occurs when `App` stops after the request is already queued).
    pub fn set_display_power_mode(
        &self,
        target: ViewKey,
        power_mode: PowerMode,
    ) -> oneshot::Receiver<Result<(), zx::Status>> {
        let (responder, receiver) = oneshot::channel();
        self.sender
            .unbounded_send(MessageInternal::SetDisplayPowerMode(target, power_mode, responder))
            .expect("AppSender::set_display_power_mode - unbounded_send");
        receiver
    }

    /// Request the creation of an additional view.
    pub fn create_additional_view(&self, options: Option<CreateViewOptions>) -> ViewKey {
        let view_key = IdGenerator2::<ViewKey>::next().expect("view_key");
        self.sender
            .unbounded_send(MessageInternal::CreateAdditionalView(view_key, options))
            .expect("AppSender::create_additional_view - unbounded_send");
        view_key
    }

    /// Close an additional view. It is a fatal error to attempt to close a view that
    /// was not created with `create_additional_view()`.
    pub fn close_additional_view(&self, view_key: ViewKey) {
        self.sender
            .unbounded_send(MessageInternal::CloseAdditionalView(view_key))
            .expect("AppSender::close_additional_view - unbounded_send");
    }

    /// Create an futures mpsc sender and a task to poll the receiver and
    /// forward the message to the app sender. This setup works around the problem
    /// that dyn Any references cannot be `Send` at the cost of an extra trip through
    /// the executor.
    /// The 'static trait bounds here means that messages send across thread may not
    /// contain any non-static references. The data in the messages must be owned, but
    /// no not themselves need to be static.
    pub fn create_cross_thread_sender<T: 'static + Send>(
        &self,
        target: MessageTarget,
    ) -> UnboundedSender<T> {
        let (sender, mut receiver) = unbounded::<T>();
        let app_sender = self.sender.clone();
        let f = async move {
            while let Some(message) = receiver.next().await {
                app_sender
                    .unbounded_send(MessageInternal::TargetedMessage(target, Box::new(message)))
                    .expect("unbounded_send");
            }
        };
        // This task can be detached as it will exit when the unbounded sender
        // it provides is dropped.
        fasync::Task::local(f).detach();
        sender
    }

    /// Create an context for testing things that need an app context.
    pub fn new_for_testing_purposes_only() -> AppSender {
        let (internal_sender, _) = unbounded::<MessageInternal>();
        AppSender { sender: internal_sender }
    }
}

fn make_app_assistant_fut<T: AppAssistant + Default + 'static>(
    _: &AppSender,
) -> LocalBoxFuture<'_, Result<AppAssistantPtr, Error>> {
    let f = async move {
        let assistant = Box::new(T::default());
        Ok::<AppAssistantPtr, Error>(assistant)
    };
    Box::pin(f)
}

/// Convenience function to create an application assistant that implements Default.
pub fn make_app_assistant<T: AppAssistant + Default + 'static>() -> AssistantCreatorFunc {
    Box::new(make_app_assistant_fut::<T>)
}

/// Parameter struction for view creation
pub struct ViewCreationParameters {
    /// ViewKey for the new view.
    pub view_key: ViewKey,
    /// App sender that might be of use to the new view assistant.
    pub app_sender: AppSender,
    /// Display ID of the hosting display for views running directly
    /// on the display coordinator.
    pub display_id: Option<DisplayId>,
    /// Options passed to `create_additional_view()`, if this view is being created
    /// by that function and if the caller passed any.
    pub options: Option<Box<dyn Any>>,
}

impl Debug for ViewCreationParameters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewCreationParameters")
            .field("view_key", &self.view_key)
            .field("display_id", &self.display_id)
            .field("options", &self.options)
            .finish()
    }
}

/// Trait that an app author must implement. Responsible for creating a view
/// assistant when Carnelian creates a view at startup (in hosted mode), per
/// connected display (in direct mode), or when requested via
/// `AppSender::create_additional_view()`.
pub trait AppAssistant {
    /// This method is responsible for setting up the AppAssistant implementation.
    /// _It's not clear if this is going to so useful, as anything that isn't
    /// initialized in the creation of the structure implementing AppAssistant
    /// is going to have to be represented as an `Option`, which is awkward._
    fn setup(&mut self) -> Result<(), Error>;

    /// Called when Carnelian creates a view at startup in hosted mode, for each
    /// display in direct mode, or when `AppSender::create_additional_view()` is called.
    fn create_view_assistant(&mut self, _: ViewKey) -> Result<ViewAssistantPtr, Error> {
        todo!("Must implement create_view_assistant_with_parameters or create_view_assistant");
    }

    /// Called when Carnelian creates a view. Provides parameters for view creation,
    /// including the view key, optional display ID, `AppSender`, and any options passed
    /// to `AppSender::create_additional_view()`.
    fn create_view_assistant_with_parameters(
        &mut self,
        params: ViewCreationParameters,
    ) -> Result<ViewAssistantPtr, Error> {
        self.create_view_assistant(params.view_key)
    }

    /// Return the list of names of services this app wants to provide
    fn outgoing_services_names(&self) -> Vec<&'static str> {
        Vec::new()
    }

    /// Handle a request to connect to a service provided by this app
    fn handle_service_connection_request(
        &mut self,
        _service_name: &str,
        _channel: fasync::Channel,
    ) -> Result<(), Error> {
        return Err(format_err!("handle_service_connection_request not implemented"));
    }

    /// Filter Carnelian configuration at runtime, if needed.
    fn filter_config(&mut self, _config: &mut Config) {}

    /// This method is called when `App::queue_message` is called with `Application`
    /// as target.
    #[allow(unused_variables)]
    fn handle_message(&mut self, message: Message) {}
}

/// Reference to an application assistant.
pub type AppAssistantPtr = Box<dyn AppAssistant>;

/// Struct that implements module-wide responsibilities, currently limited
/// to creating views on request.
pub struct App {
    strategy: AppStrategyPtr,
    view_controllers: BTreeMap<ViewKey, ViewController>,
    assistant: AppAssistantPtr,
    messages: Vec<(ViewKey, Message)>,
    sender: InternalSender,
    _inspect_server: Option<inspect_runtime::PublishedInspectController>,
}

#[derive(Debug)]
pub(crate) enum MessageInternal {
    ServiceConnection(zx::Channel, &'static str),
    CreateView(ViewStrategyParams),
    CreateAdditionalView(ViewKey, Option<CreateViewOptions>),
    CloseAdditionalView(ViewKey),
    MetricsChanged(ViewKey, Size),
    SizeChanged(ViewKey, Size),
    Focus(ViewKey, bool),
    CloseViewsOnDisplay(DisplayId),
    RequestRender(ViewKey),
    SetDisplayPowerMode(ViewKey, PowerMode, oneshot::Sender<Result<(), zx::Status>>),
    Render(ViewKey),
    ImageFreed(ViewKey, u64, u32),
    TargetedMessage(MessageTarget, Message),
    RegisterDevice(DeviceId, Box<fidl_input_report::DeviceDescriptor>),
    InputReport(DeviceId, Box<fidl_input_report::InputReport>),
    KeyboardAutoRepeat(DeviceId),
    OwnershipChanged(bool),
    DropDisplayResources,
    FlatlandOnNextFrameBegin(ViewKey, fidl_fuchsia_ui_composition::OnNextFrameBeginValues),
    FlatlandOnFramePresented(ViewKey, fidl_fuchsia_scenic_scheduling::FramePresentedInfo),
    FlatlandOnError(ViewKey, fuchsia_scenic::flatland::FlatlandError),
    NewDisplayCoordinator(ProviderProxy),
    DisplayCoordinatorListenerRequest(CoordinatorListenerRequest),

    UserInputMessage(ViewKey, UserInputMessage),
}

/// Future that returns an application assistant.
pub type AssistantCreator<'a> = LocalBoxFuture<'a, Result<AppAssistantPtr, Error>>;
/// Function that creates an AssistantCreator future.
pub type AssistantCreatorFunc = Box<dyn FnOnce(&AppSender) -> AssistantCreator<'_>>;

impl App {
    fn new(sender: InternalSender, strategy: AppStrategyPtr, assistant: AppAssistantPtr) -> App {
        App {
            strategy,
            view_controllers: BTreeMap::new(),
            assistant,
            messages: Vec::new(),
            sender,
            _inspect_server: inspect_runtime::publish(
                fuchsia_inspect::component::inspector(),
                inspect_runtime::PublishOptions::default(),
            ),
        }
    }

    fn load_and_filter_config(assistant: &mut AppAssistantPtr) -> Result<(), Error> {
        let mut config = Self::load_config()?;
        assistant.filter_config(&mut config);
        CONFIG.set(config).expect("config set");
        Ok(())
    }

    /// Starts an application based on Carnelian. The `assistant` parameter will
    /// be used to create views when Carnelian initiates view creation at startup,
    /// per display in direct mode, or via `AppSender::create_additional_view()`.
    pub fn run(assistant_creator_func: AssistantCreatorFunc) -> Result<(), Error> {
        let mut executor = fasync::LocalExecutor::default();
        let (internal_sender, mut internal_receiver) = unbounded::<MessageInternal>();
        let f = async {
            let app_sender = AppSender { sender: internal_sender.clone() };
            let assistant_creator = assistant_creator_func(&app_sender);
            let mut assistant = assistant_creator.await?;
            Self::load_and_filter_config(&mut assistant)?;
            let strat = create_app_strategy(&internal_sender).await?;
            let mut app = App::new(internal_sender, strat, assistant);
            app.app_init_common().await?;
            let startup_delay = Config::get().startup_delay;
            if !startup_delay.is_zero() {
                duration!("gfx", "App::run-startup-delay");
                std::thread::sleep(Config::get().startup_delay);
            }
            while let Some(message) = internal_receiver.next().await {
                app.handle_message(message).await?;
            }
            Ok::<(), Error>(())
        };
        executor.run_singlethreaded(f)?;
        Ok(())
    }

    async fn handle_message(&mut self, message: MessageInternal) -> Result<(), Error> {
        match message {
            MessageInternal::ServiceConnection(channel, service_name) => {
                let channel = fasync::Channel::from_channel(channel);
                self.assistant
                    .handle_service_connection_request(service_name, channel)
                    .unwrap_or_else(|e| {
                        eprintln!("error running {} server: {:?}", service_name, e)
                    });
            }
            MessageInternal::CreateView(params) => {
                self.create_view_with_params(params, None).await?
            }
            MessageInternal::CreateAdditionalView(view_key, options) => {
                self.create_additional_view(view_key, options).await?
            }
            MessageInternal::CloseAdditionalView(view_key) => {
                self.close_additional_view(view_key)?;
            }
            MessageInternal::MetricsChanged(view_id, metrics) => {
                if let Ok(view) = self.get_view(view_id) {
                    view.handle_metrics_changed(metrics);
                }
            }
            MessageInternal::SizeChanged(view_id, new_size) => {
                if let Ok(view) = self.get_view(view_id) {
                    view.handle_size_changed(new_size);
                }
            }
            MessageInternal::Focus(view_id, focused) => {
                if let Ok(view) = self.get_view(view_id) {
                    view.focus(focused);
                }
            }
            MessageInternal::RequestRender(view_id) => {
                if let Ok(view) = self.get_view(view_id) {
                    view.request_render();
                }
            }
            MessageInternal::SetDisplayPowerMode(view_id, power_mode, responder) => {
                // Intentionally await inline on `App`'s single-threaded loop so
                // `SetDisplayPowerMode` is strictly serialized with `Render`,
                // `OnVsync2`, and targeted messages (such as suspend-blocker
                // notifications). See `AppSender::set_display_power_mode()`.
                let (result, display_id) = if let Ok(view) = self.get_view(view_id) {
                    let display_id = view.display_id();
                    (view.set_display_power_mode(power_mode).await, display_id)
                } else {
                    (Err(zx::Status::NOT_FOUND), None)
                };
                if result.is_ok() {
                    if let Some(display_id) = display_id {
                        self.strategy.handle_display_power_mode_changed(display_id, power_mode);
                        for sibling_key in self.get_view_keys_for_display(display_id) {
                            if sibling_key != view_id {
                                if let Ok(sibling) = self.get_view(sibling_key) {
                                    sibling.handle_display_power_mode_changed(power_mode);
                                }
                            }
                        }
                    }
                }
                let _ = responder.send(result);
            }
            MessageInternal::Render(view_id) => {
                if let Ok(view) = self.get_view(view_id) {
                    view.render().await;
                }
            }
            MessageInternal::CloseViewsOnDisplay(display_id) => {
                let view_keys = self.get_view_keys_for_display(display_id);
                for view_key in view_keys.into_iter() {
                    self.close_view(view_key);
                }
            }
            MessageInternal::ImageFreed(view_id, image_id, collection_id) => {
                self.image_freed(view_id, image_id, collection_id)
            }
            MessageInternal::TargetedMessage(target, message) => match target {
                MessageTarget::Facet(view_id, facet_id) => {
                    if let Ok(view) = self.get_view(view_id) {
                        view.send_facet_message(facet_id, message).context("TargetedMessage")?;
                    }
                }
                MessageTarget::View(view_id) => {
                    if let Ok(view) = self.get_view(view_id) {
                        view.send_message(message);
                    }
                }
                MessageTarget::Application => {
                    self.assistant.handle_message(message);
                }
            },
            MessageInternal::RegisterDevice(device_id, device_descriptor) => {
                self.strategy.handle_register_input_device(&device_id, &device_descriptor);
            }
            MessageInternal::InputReport(device_id, input_report) => {
                let input_events = self.strategy.handle_input_report(&device_id, &input_report);
                if let Some(focused_view_key) = self.get_focused_view_key() {
                    let view = self.get_view(focused_view_key).context("InputReport")?;
                    view.handle_input_events(input_events).context("InputReport")?;
                } else {
                    eprintln!("dropping input report due to no focused view");
                }
            }
            MessageInternal::KeyboardAutoRepeat(device_id) => {
                let input_events = self.strategy.handle_keyboard_autorepeat(&device_id);
                if let Some(focused_view_key) = self.get_focused_view_key() {
                    let view = self.get_view(focused_view_key).context("KeyboardAutoRepeat")?;
                    view.handle_input_events(input_events).context("KeyboardAutoRepeat")?;
                } else {
                    eprintln!("dropping keyboard auto repeat due to no focused view");
                }
            }
            MessageInternal::UserInputMessage(view_id, user_input_message) => {
                if let Ok(view) = self.get_view(view_id) {
                    view.handle_user_input_message(user_input_message)?;
                }
            }
            MessageInternal::OwnershipChanged(owned) => {
                self.ownership_changed(owned);
            }
            MessageInternal::DropDisplayResources => {
                self.drop_display_resources();
            }
            MessageInternal::FlatlandOnNextFrameBegin(view_id, info) => {
                if let Ok(view) = self.get_view(view_id) {
                    view.handle_on_next_frame_begin(&info);
                }
            }
            MessageInternal::FlatlandOnFramePresented(view_id, info) => {
                if let Ok(view) = self.get_view(view_id) {
                    view.present_done(info);
                }
            }
            MessageInternal::FlatlandOnError(view_id, error) => {
                eprintln!("flatland error view: {}, error: {:#?}", view_id, error);
            }
            MessageInternal::NewDisplayCoordinator(provider) => {
                self.strategy.handle_new_display_coordinator(provider).await;
            }
            MessageInternal::DisplayCoordinatorListenerRequest(request) => match request {
                CoordinatorListenerRequest::OnVsync { display_id, .. }
                | CoordinatorListenerRequest::OnVsync2 { display_id, .. }
                | CoordinatorListenerRequest::OnConfigLatched { display_id, .. } => {
                    if let Some(view_key) =
                        self.strategy.get_visible_view_key_for_display(display_id.into())
                    {
                        if let Ok(view) = self.get_view(view_key) {
                            view.handle_display_coordinator_listener_request(request).await;
                            return Ok(());
                        }
                        // We seem to get two vsyncs after the display is removed.
                        // Log it to help run down why that is.
                        eprintln!("vsync for display {:?} with no view", display_id);
                    }
                    match request {
                        CoordinatorListenerRequest::OnVsync { cookie, .. }
                        | CoordinatorListenerRequest::OnVsync2 { cookie, .. }
                            if cookie.value
                                != fidl_fuchsia_hardware_display_types::INVALID_DISP_ID =>
                        {
                            self.strategy.acknowledge_vsync(cookie.value);
                        }
                        _ => {}
                    }
                }

                _ => self.strategy.handle_display_coordinator_event(request),
            },
        }
        Ok(())
    }

    async fn app_init_common(&mut self) -> Result<(), Error> {
        self.assistant.setup().context("app setup")?;
        self.start_services()?;
        Ok(())
    }

    /// Tests an application based on Carnelian. The `assistant` parameter will
    /// be used to create a single new view for testing. The test will run until the
    /// first update call, or until a five second timeout. The Result returned is the
    /// result of the test, an Ok(()) result means the test passed.
    pub fn test(assistant_creator_func: AssistantCreatorFunc) -> Result<(), Error> {
        let mut executor = fasync::LocalExecutor::default();
        let (internal_sender, mut internal_receiver) = unbounded::<MessageInternal>();
        let f = async {
            let app_sender = AppSender { sender: internal_sender.clone() };
            let assistant_creator = assistant_creator_func(&app_sender);
            let mut assistant = assistant_creator.await?;
            Self::load_and_filter_config(&mut assistant)?;
            let strat = create_app_strategy(&internal_sender).await?;
            let mut app = App::new(internal_sender, strat, assistant);
            let mut frame_count = 0;
            app.app_init_common().await?;
            loop {
                let timeout =
                    pin!(Timer::new(zx::MonotonicDuration::from_millis(500_i64).after_now()));
                let either = futures::future::select(timeout, internal_receiver.next());
                let resolved = either.await;
                match resolved {
                    Either::Left(_) => {
                        return Err(format_err!(
                            "Carnelian test got timeout before seeing 10 frames"
                        ));
                    }
                    Either::Right((right_result, _)) => {
                        let message = right_result.expect("message");
                        match message {
                            MessageInternal::Render(_) => {
                                frame_count += 1;
                            }
                            _ => (),
                        }
                        app.handle_message(message).await.expect("handle_message failed");
                        if frame_count > 10 {
                            break;
                        }
                    }
                }
            }
            Ok::<(), Error>(())
        };

        executor.run_singlethreaded(f)?;

        Ok(())
    }

    fn get_focused_view_key(&self) -> Option<ViewKey> {
        self.strategy.get_focused_view_key()
    }

    fn get_view(&mut self, view_key: ViewKey) -> Result<&mut ViewController, Error> {
        if let Some(view) = self.view_controllers.get_mut(&view_key) {
            Ok(view)
        } else {
            bail!("Could not find view controller for {}", view_key);
        }
    }

    fn get_view_keys_for_display(&mut self, display_id: DisplayId) -> Vec<ViewKey> {
        self.view_controllers
            .iter()
            .filter_map(|(view_key, view_controller)| {
                view_controller.is_hosted_on_display(display_id).then_some(*view_key)
            })
            .collect()
    }

    fn close_view(&mut self, view_key: ViewKey) {
        let view = self.view_controllers.remove(&view_key);
        if let Some(mut view) = view {
            view.close();
        }
        self.strategy.handle_view_closed(view_key);
    }

    fn ownership_changed(&mut self, owned: bool) {
        for (_, view_controller) in &mut self.view_controllers {
            view_controller.ownership_changed(owned);
        }
    }

    fn drop_display_resources(&mut self) {
        for (_, view_controller) in &mut self.view_controllers {
            view_controller.drop_display_resources();
        }
    }

    /// Send a message to a specific view controller. Messages not handled by the ViewController
    /// will be forwarded to the `ViewControllerAssistant`.
    pub fn queue_message(&mut self, target: ViewKey, msg: Message) {
        self.messages.push((target, msg));
    }

    // Creates a view assistant for views that are using the render view mode feature, either
    // in hosted or direct mode.
    fn create_view_assistant(
        &mut self,
        view_key: ViewKey,
        display_id: Option<DisplayId>,
        options: Option<CreateViewOptions>,
    ) -> Result<ViewAssistantPtr, Error> {
        Ok(self.assistant.create_view_assistant_with_parameters(ViewCreationParameters {
            view_key,
            display_id,
            app_sender: AppSender { sender: self.sender.clone() },
            options,
        })?)
    }

    async fn create_view_with_params(
        &mut self,
        params: ViewStrategyParams,
        options: Option<CreateViewOptions>,
    ) -> Result<(), Error> {
        let view_key = if let Some(view_key) = params.view_key() {
            view_key
        } else {
            IdGenerator2::<ViewKey>::next().expect("view_key")
        };
        let view_assistant = self
            .create_view_assistant(view_key, params.display_id(), options)
            .context("create_view_assistant")?;
        let sender = &self.sender;
        let view_strat = {
            let view_strat = self
                .strategy
                .create_view_strategy(view_key, sender.clone(), params)
                .await
                .context("create_view_strategy")?;
            self.strategy.post_setup(sender).await.context("post_setup")?;
            view_strat
        };
        let view_controller =
            ViewController::new_with_strategy(view_key, view_assistant, view_strat, sender.clone())
                .await
                .context("new_with_strategy")?;

        self.view_controllers.insert(view_key, view_controller);
        Ok(())
    }

    async fn create_additional_view(
        &mut self,
        view_key: ViewKey,
        options: Option<CreateViewOptions>,
    ) -> Result<(), Error> {
        let params = self.strategy.create_view_strategy_params_for_additional_view(view_key);
        self.create_view_with_params(params, options).await
    }

    fn close_additional_view(&mut self, view_key: ViewKey) -> Result<(), Error> {
        self.close_view(view_key);
        Ok(())
    }

    fn start_services(self: &mut App) -> Result<(), Error> {
        let mut fs = component::server::ServiceFs::new_local();

        self.strategy.start_services(self.sender.clone(), &mut fs)?;

        let outgoing_services_names = self.assistant.outgoing_services_names();
        let mut public = fs.dir("svc");
        for name in outgoing_services_names {
            let sender = self.sender.clone();
            public.add_service_at(name, move |channel| {
                sender
                    .unbounded_send(MessageInternal::ServiceConnection(channel, name))
                    .expect("unbounded_send");
                None
            });
        }

        match fs.take_and_serve_directory_handle() {
            Err(e) => eprintln!("Error publishing services: {:#}", e),
            Ok(_) => (),
        }

        fasync::Task::local(fs.collect()).detach();
        Ok(())
    }

    pub(crate) fn image_freed(&mut self, view_id: ViewKey, image_id: u64, collection_id: u32) {
        if let Ok(view) = self.get_view(view_id) {
            view.image_freed(image_id, collection_id);
        }
    }

    fn load_config() -> Result<Config, Error> {
        const CARNELIAN_CONFIG_PATH: &str = "/pkg/data/config/carnelian.toml";
        let config_path = PathBuf::from(CARNELIAN_CONFIG_PATH);
        if !config_path.exists() {
            return Ok(Config::default());
        }
        let config_contents = fs::read_to_string(config_path)?;
        let config = toml::from_str(&config_contents)?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::strategies::base::AppStrategy;
    use crate::app::strategies::framebuffer::{DisplayCoordinator, DisplayDirectAppStrategy};
    use crate::render::Context as RenderContext;
    use crate::view::strategies::base::{
        DisplayDirectParams, FlatlandParams, ViewStrategy, ViewStrategyPtr,
    };
    use crate::view::strategies::display_direct::DisplayDirectViewStrategy;
    use crate::view::{ViewAssistant, ViewAssistantContext, ViewDetails};
    use async_trait::async_trait;
    use display_utils::DisplayId;
    use fidl::endpoints::{RequestStream, create_proxy_and_stream};
    use fidl_fuchsia_hardware_display::{
        ConfigStamp, CoordinatorListenerMarker, CoordinatorMarker, CoordinatorRequest,
        VsyncAckCookie,
    };
    use fidl_fuchsia_hardware_display_types::{INVALID_DISP_ID, Mode, ModeFlags};
    use fidl_fuchsia_math::SizeU;
    use futures::FutureExt;
    use keymaps::US_QWERTY;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    struct FakeViewAssistant;

    impl ViewAssistant for FakeViewAssistant {}

    struct CountingViewAssistant {
        render_count: Rc<Cell<usize>>,
    }

    impl ViewAssistant for CountingViewAssistant {
        fn render(
            &mut self,
            _render_context: &mut RenderContext,
            _buffer_ready_event: zx::Event,
            _view_context: &ViewAssistantContext,
        ) -> Result<(), Error> {
            self.render_count.set(self.render_count.get() + 1);
            Ok(())
        }
    }

    struct RecordingPowerModeViewStrategy {
        recorded_modes: Rc<RefCell<Vec<PowerMode>>>,
    }

    #[async_trait(?Send)]
    impl ViewStrategy for RecordingPowerModeViewStrategy {
        fn create_view_assistant_context(
            &self,
            _view_details: &ViewDetails,
        ) -> ViewAssistantContext {
            ViewAssistantContext::new_for_testing()
        }

        fn setup(&mut self, _view_details: &ViewDetails, _view_assistant: &mut ViewAssistantPtr) {}

        async fn render(
            &mut self,
            _view_details: &ViewDetails,
            _view_assistant: &mut ViewAssistantPtr,
        ) -> bool {
            false
        }

        fn present(&mut self, _view_details: &ViewDetails) {}

        fn convert_user_input_message(
            &mut self,
            _view_details: &ViewDetails,
            _: UserInputMessage,
        ) -> Result<Vec<crate::input::Event>, Error> {
            Ok(Vec::new())
        }

        fn handle_focus(
            &mut self,
            _view_details: &ViewDetails,
            _view_assistant: &mut ViewAssistantPtr,
            _: bool,
        ) {
        }

        async fn set_display_power_mode(
            &mut self,
            power_mode: PowerMode,
        ) -> Result<(), zx::Status> {
            self.recorded_modes.borrow_mut().push(power_mode);
            Ok(())
        }
    }

    struct FakeViewStrategy {
        closed: Rc<Cell<bool>>,
    }

    #[async_trait(?Send)]
    impl ViewStrategy for FakeViewStrategy {
        fn create_view_assistant_context(
            &self,
            _view_details: &ViewDetails,
        ) -> ViewAssistantContext {
            ViewAssistantContext::new_for_testing()
        }

        fn setup(&mut self, _view_details: &ViewDetails, _view_assistant: &mut ViewAssistantPtr) {}

        async fn render(
            &mut self,
            _view_details: &ViewDetails,
            _view_assistant: &mut ViewAssistantPtr,
        ) -> bool {
            false
        }

        fn present(&mut self, _view_details: &ViewDetails) {}

        fn convert_user_input_message(
            &mut self,
            _view_details: &ViewDetails,
            _: UserInputMessage,
        ) -> Result<Vec<crate::input::Event>, Error> {
            Ok(Vec::new())
        }

        fn handle_focus(
            &mut self,
            _view_details: &ViewDetails,
            _view_assistant: &mut ViewAssistantPtr,
            _: bool,
        ) {
        }

        fn close(&mut self) {
            self.closed.set(true);
        }
    }

    struct FakeAppStrategy {
        closed: Rc<Cell<bool>>,
    }

    #[async_trait(?Send)]
    impl AppStrategy for FakeAppStrategy {
        async fn create_view_strategy(
            &mut self,
            _key: ViewKey,
            _app_sender: UnboundedSender<MessageInternal>,
            _strategy_params: ViewStrategyParams,
        ) -> Result<ViewStrategyPtr, Error> {
            Ok(Box::new(FakeViewStrategy { closed: self.closed.clone() }))
        }

        fn supports_scenic(&self) -> bool {
            true
        }

        fn create_view_strategy_params_for_additional_view(
            &mut self,
            view_key: ViewKey,
        ) -> ViewStrategyParams {
            ViewStrategyParams::Flatland(FlatlandParams {
                view_key: Some(view_key),
                debug_name: None,
            })
        }

        async fn post_setup(&mut self, _internal_sender: &InternalSender) -> Result<(), Error> {
            Ok(())
        }
    }

    struct FakeAppAssistant;

    impl AppAssistant for FakeAppAssistant {
        fn setup(&mut self) -> Result<(), Error> {
            Ok(())
        }

        fn create_view_assistant(&mut self, _: ViewKey) -> Result<ViewAssistantPtr, Error> {
            Ok(Box::new(FakeViewAssistant))
        }
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_close_additional_view_and_stale_view_messages() {
        let (sender, _receiver) = unbounded::<MessageInternal>();
        let closed = Rc::new(Cell::new(false));
        let strategy = Box::new(FakeAppStrategy { closed: closed.clone() });
        let assistant = Box::new(FakeAppAssistant);
        let mut app = App::new(sender, strategy, assistant);

        let view_key = ViewKey(42);
        app.create_additional_view(view_key, None).await.expect("create_additional_view");
        assert!(app.get_view(view_key).is_ok());

        app.close_additional_view(view_key).expect("close_additional_view");
        assert!(closed.get());
        assert!(app.get_view(view_key).is_err());

        // Messages targeting the closed view key must be ignored without returning an error.
        let unknown_key = ViewKey(999);
        app.handle_message(MessageInternal::FlatlandOnNextFrameBegin(
            unknown_key,
            fidl_fuchsia_ui_composition::OnNextFrameBeginValues::default(),
        ))
        .await
        .expect("FlatlandOnNextFrameBegin");
        app.handle_message(MessageInternal::FlatlandOnFramePresented(
            unknown_key,
            fidl_fuchsia_scenic_scheduling::FramePresentedInfo {
                actual_presentation_time: 0,
                num_presents_allowed: 1,
                presentation_infos: Vec::new(),
            },
        ))
        .await
        .expect("FlatlandOnFramePresented");
        app.handle_message(MessageInternal::UserInputMessage(
            unknown_key,
            UserInputMessage::FlatlandMouseEvents(Vec::new()),
        ))
        .await
        .expect("UserInputMessage");
        app.handle_message(MessageInternal::TargetedMessage(
            MessageTarget::View(unknown_key),
            Box::new(()),
        ))
        .await
        .expect("TargetedMessage::View");
        app.handle_message(MessageInternal::TargetedMessage(
            MessageTarget::Facet(unknown_key, FacetId::new()),
            Box::new(()),
        ))
        .await
        .expect("TargetedMessage::Facet");
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_set_display_power_mode_routing() {
        let (sender, mut receiver) = unbounded::<MessageInternal>();
        let app_sender = AppSender { sender: sender.clone() };
        let closed = Rc::new(Cell::new(false));
        let strategy = Box::new(FakeAppStrategy { closed });
        let assistant = Box::new(FakeAppAssistant);
        let mut app = App::new(sender, strategy, assistant);

        let view_key = ViewKey(42);
        app.create_additional_view(view_key, None).await.expect("create_additional_view");

        // A view whose strategy uses the default ViewStrategy impl returns NOT_SUPPORTED
        // without causing handle_message to fail.
        let power_response = app_sender.set_display_power_mode(view_key, PowerMode::Off);
        let message = receiver.try_recv().expect("queued SetDisplayPowerMode");
        app.handle_message(message).await.expect("handle_message");
        assert_eq!(power_response.await, Ok(Err(zx::Status::NOT_SUPPORTED)));

        // A missing view key returns NOT_FOUND without failing handle_message.
        let missing_response = app_sender.set_display_power_mode(ViewKey(999), PowerMode::On);
        let message = receiver.try_recv().expect("queued SetDisplayPowerMode");
        app.handle_message(message).await.expect("handle_message");
        assert_eq!(missing_response.await, Ok(Err(zx::Status::NOT_FOUND)));

        // Dropping the caller's receiver before handle_message runs must not error.
        let dropped_response = app_sender.set_display_power_mode(view_key, PowerMode::On);
        drop(dropped_response);
        let message = receiver.try_recv().expect("queued SetDisplayPowerMode");
        app.handle_message(message).await.expect("handle_message with dropped receiver");

        // Dropping a queued SetDisplayPowerMode before handle_message runs resolves to Canceled.
        let canceled_response = app_sender.set_display_power_mode(view_key, PowerMode::Off);
        let queued = receiver.try_recv().expect("queued SetDisplayPowerMode");
        drop(queued);
        assert_eq!(canceled_response.await, Err(oneshot::Canceled));

        // A strategy overriding set_display_power_mode receives each requested PowerMode.
        let recorded_modes = Rc::new(RefCell::new(Vec::new()));
        let recording_key = ViewKey(43);
        let recording_controller = ViewController::new_with_strategy(
            recording_key,
            Box::new(FakeViewAssistant),
            Box::new(RecordingPowerModeViewStrategy { recorded_modes: recorded_modes.clone() }),
            app.sender.clone(),
        )
        .await
        .expect("new_with_strategy");
        app.view_controllers.insert(recording_key, recording_controller);

        for mode in [PowerMode::Off, PowerMode::On] {
            let response = app_sender.set_display_power_mode(recording_key, mode);
            let message = receiver.try_recv().expect("queued SetDisplayPowerMode");
            app.handle_message(message).await.expect("handle_message");
            assert_eq!(response.await, Ok(Ok(())));
        }
        assert_eq!(*recorded_modes.borrow(), vec![PowerMode::Off, PowerMode::On]);
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_set_display_power_mode_propagates_to_siblings_and_new_views() {
        const TEST_DISPLAY_ID: DisplayId = DisplayId(42);
        const VIEW_1: ViewKey = ViewKey(1);
        const VIEW_2: ViewKey = ViewKey(2);
        const VSYNC_COOKIE: u64 = 99;

        let (sender, mut receiver) = unbounded::<MessageInternal>();
        let app_sender = AppSender { sender: sender.clone() };
        let (coordinator, mut coordinator_stream) = create_proxy_and_stream::<CoordinatorMarker>();
        let coordinator = Rc::new(coordinator);

        let direct_strategy = DisplayDirectAppStrategy::new(
            Some(DisplayCoordinator { coordinator: coordinator.clone() }),
            &US_QWERTY,
            sender.clone(),
            &Config::default(),
        );
        let mut app =
            App::new(sender.clone(), Box::new(direct_strategy), Box::new(FakeAppAssistant));

        let display_info = fidl_fuchsia_hardware_display::Info {
            id: TEST_DISPLAY_ID.into(),
            modes: vec![Mode {
                active_area: SizeU { width: 800, height: 600 },
                refresh_rate_millihertz: 60_000,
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

        // Register the display through OnDisplaysChanged so primary_display is populated.
        let (_listener_proxy, listener_stream) =
            create_proxy_and_stream::<CoordinatorListenerMarker>();
        app.handle_message(MessageInternal::DisplayCoordinatorListenerRequest(
            CoordinatorListenerRequest::OnDisplaysChanged {
                added: vec![display_info.clone()],
                removed: vec![],
                control_handle: listener_stream.control_handle(),
            },
        ))
        .await
        .expect("OnDisplaysChanged added");
        assert!(matches!(
            receiver.try_recv(),
            Ok(MessageInternal::CreateView(ViewStrategyParams::DisplayDirect(
                DisplayDirectParams { power_mode: PowerMode::On, .. }
            )))
        ));
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::SetVsyncEnabled {
                display_id,
                enabled: true,
                ..
            })) if display_id == TEST_DISPLAY_ID.into()
        ));

        // Insert two sibling views sharing TEST_DISPLAY_ID.
        let view1 = ViewController::new_with_strategy(
            VIEW_1,
            Box::new(FakeViewAssistant),
            Box::new(DisplayDirectViewStrategy::new_for_testing(
                VIEW_1,
                TEST_DISPLAY_ID,
                coordinator.clone(),
                sender.clone(),
                PowerMode::On,
            )),
            sender.clone(),
        )
        .await
        .expect("view1");
        let view2_renders = Rc::new(Cell::new(0));
        let view2 = ViewController::new_with_strategy(
            VIEW_2,
            Box::new(CountingViewAssistant { render_count: view2_renders.clone() }),
            Box::new(DisplayDirectViewStrategy::new_for_testing(
                VIEW_2,
                TEST_DISPLAY_ID,
                coordinator.clone(),
                sender.clone(),
                PowerMode::On,
            )),
            sender.clone(),
        )
        .await
        .expect("view2");
        app.view_controllers.insert(VIEW_1, view1);
        app.view_controllers.insert(VIEW_2, view2);

        // Confirming PowerMode::Off on VIEW_1 updates sibling VIEW_2 and strategy state.
        let off_response = app_sender.set_display_power_mode(VIEW_1, PowerMode::Off);
        let msg = receiver.try_recv().expect("queued SetDisplayPowerMode(Off)");
        let (handle_res, ()) = futures::join!(app.handle_message(msg), async {
            match coordinator_stream
                .next()
                .await
                .expect("coordinator request")
                .expect("fidl request")
            {
                CoordinatorRequest::SetDisplayPowerMode { display_id, power_mode, responder } => {
                    assert_eq!(display_id, TEST_DISPLAY_ID.into());
                    assert_eq!(power_mode, PowerMode::Off);
                    responder.send(Ok(())).expect("send reply");
                }
                other => panic!("unexpected coordinator request: {other:?}"),
            }
        });
        handle_res.expect("handle_message(Off)");
        assert_eq!(off_response.await, Ok(Ok(())));
        assert!(receiver.try_recv().is_err());

        // Additional views created on this display observe PowerMode::Off.
        assert!(matches!(
            app.strategy.create_view_strategy_params_for_additional_view(ViewKey(3)),
            ViewStrategyParams::DisplayDirect(DisplayDirectParams {
                power_mode: PowerMode::Off,
                ..
            })
        ));

        // Sibling VIEW_2 suppresses rendering and VSync-triggered renders while Off.
        app.get_view(VIEW_2).expect("view2").render().await;
        assert_eq!(view2_renders.get(), 0);
        app.get_view(VIEW_2)
            .expect("view2")
            .handle_display_coordinator_listener_request(CoordinatorListenerRequest::OnVsync2 {
                display_id: TEST_DISPLAY_ID.into(),
                timestamp: zx::MonotonicInstant::from_nanos(1_000_000),
                cookie: VsyncAckCookie { value: VSYNC_COOKIE },
                control_handle: listener_stream.control_handle(),
            })
            .await;
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::AcknowledgeVsync { cookie: VSYNC_COOKIE, .. }))
        ));
        assert!(receiver.try_recv().is_err());

        // Confirming PowerMode::On on VIEW_1 wakes both VIEW_1 and sibling VIEW_2 and
        // updates strategy state back to PowerMode::On.
        let on_response = app_sender.set_display_power_mode(VIEW_1, PowerMode::On);
        let msg = receiver.try_recv().expect("queued SetDisplayPowerMode(On)");
        let (handle_res, ()) = futures::join!(app.handle_message(msg), async {
            match coordinator_stream
                .next()
                .await
                .expect("coordinator request")
                .expect("fidl request")
            {
                CoordinatorRequest::SetDisplayPowerMode { display_id, power_mode, responder } => {
                    assert_eq!(display_id, TEST_DISPLAY_ID.into());
                    assert_eq!(power_mode, PowerMode::On);
                    responder.send(Ok(())).expect("send reply");
                }
                other => panic!("unexpected coordinator request: {other:?}"),
            }
        });
        handle_res.expect("handle_message(On)");
        assert_eq!(on_response.await, Ok(Ok(())));
        assert!(matches!(
            app.strategy.create_view_strategy_params_for_additional_view(ViewKey(4)),
            ViewStrategyParams::DisplayDirect(DisplayDirectParams {
                power_mode: PowerMode::On,
                ..
            })
        ));
        assert!(matches!(receiver.try_recv(), Ok(MessageInternal::Render(VIEW_1))));
        assert!(matches!(receiver.try_recv(), Ok(MessageInternal::Render(VIEW_2))));
        assert!(receiver.try_recv().is_err());

        app.get_view(VIEW_2).expect("view2").render().await;
        assert_eq!(view2_renders.get(), 1);
        // Drain VIEW_2's presentation calls.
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

        // Transition back to Off, then remove and re-add the display: removing clears
        // the cached display power mode back to default PowerMode::On.
        let off_response = app_sender.set_display_power_mode(VIEW_1, PowerMode::Off);
        let msg = receiver.try_recv().expect("queued SetDisplayPowerMode(Off)");
        let (handle_res, ()) = futures::join!(app.handle_message(msg), async {
            match coordinator_stream
                .next()
                .await
                .expect("coordinator request")
                .expect("fidl request")
            {
                CoordinatorRequest::SetDisplayPowerMode { responder, .. } => {
                    responder.send(Ok(())).expect("send reply");
                }
                other => panic!("unexpected coordinator request: {other:?}"),
            }
        });
        handle_res.expect("handle_message(Off)");
        assert_eq!(off_response.await, Ok(Ok(())));

        app.handle_message(MessageInternal::DisplayCoordinatorListenerRequest(
            CoordinatorListenerRequest::OnDisplaysChanged {
                added: vec![],
                removed: vec![TEST_DISPLAY_ID.into()],
                control_handle: listener_stream.control_handle(),
            },
        ))
        .await
        .expect("OnDisplaysChanged removed");
        assert!(matches!(
            receiver.try_recv(),
            Ok(MessageInternal::CloseViewsOnDisplay(TEST_DISPLAY_ID))
        ));

        app.handle_message(MessageInternal::DisplayCoordinatorListenerRequest(
            CoordinatorListenerRequest::OnDisplaysChanged {
                added: vec![display_info],
                removed: vec![],
                control_handle: listener_stream.control_handle(),
            },
        ))
        .await
        .expect("OnDisplaysChanged re-added");
        assert!(matches!(
            receiver.try_recv(),
            Ok(MessageInternal::CreateView(ViewStrategyParams::DisplayDirect(
                DisplayDirectParams { power_mode: PowerMode::On, .. }
            )))
        ));
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::SetVsyncEnabled {
                display_id,
                enabled: true,
                ..
            })) if display_id == TEST_DISPLAY_ID.into()
        ));
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_handle_message_routes_split_events_to_visible_view() {
        const TEST_DISPLAY_ID: DisplayId = DisplayId(42);
        const VIEW_1: ViewKey = ViewKey(1);
        const VSYNC_COOKIE: u64 = 77;

        let (sender, mut receiver) = unbounded::<MessageInternal>();
        let (coordinator, mut coordinator_stream) = create_proxy_and_stream::<CoordinatorMarker>();
        let coordinator = Rc::new(coordinator);

        let mut direct_strategy = DisplayDirectAppStrategy::new(
            Some(DisplayCoordinator { coordinator: coordinator.clone() }),
            &US_QWERTY,
            sender.clone(),
            &Config::default(),
        );
        direct_strategy.register_view_for_testing(TEST_DISPLAY_ID, VIEW_1);

        let mut app =
            App::new(sender.clone(), Box::new(direct_strategy), Box::new(FakeAppAssistant));
        let view1_renders = Rc::new(Cell::new(0));
        let view1 = ViewController::new_with_strategy(
            VIEW_1,
            Box::new(CountingViewAssistant { render_count: view1_renders }),
            Box::new(DisplayDirectViewStrategy::new_for_testing(
                VIEW_1,
                TEST_DISPLAY_ID,
                coordinator.clone(),
                sender.clone(),
                PowerMode::On,
            )),
            sender.clone(),
        )
        .await
        .expect("view1");
        app.view_controllers.insert(VIEW_1, view1);

        // Render once so a busy image with config stamp 1 is queued on VIEW_1.
        app.get_view(VIEW_1).expect("view1").render().await;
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

        let (_listener_proxy, listener_stream) =
            create_proxy_and_stream::<CoordinatorListenerMarker>();

        // `OnConfigLatched` routes to VIEW_1 and frees the stamp-1 busy image.
        app.handle_message(MessageInternal::DisplayCoordinatorListenerRequest(
            CoordinatorListenerRequest::OnConfigLatched {
                display_id: TEST_DISPLAY_ID.into(),
                timestamp: zx::MonotonicInstant::from_nanos(1_000_000),
                latched_config_stamp: ConfigStamp { value: 2 },
                control_handle: listener_stream.control_handle(),
            },
        ))
        .await
        .expect("handle OnConfigLatched");
        assert!(matches!(receiver.try_recv(), Ok(MessageInternal::ImageFreed(VIEW_1, _, _))));
        assert!(receiver.try_recv().is_err());

        // `OnVsync2` routes to VIEW_1, acks its cookie, and schedules Render.
        app.handle_message(MessageInternal::DisplayCoordinatorListenerRequest(
            CoordinatorListenerRequest::OnVsync2 {
                display_id: TEST_DISPLAY_ID.into(),
                timestamp: zx::MonotonicInstant::from_nanos(2_000_000),
                cookie: VsyncAckCookie { value: VSYNC_COOKIE },
                control_handle: listener_stream.control_handle(),
            },
        ))
        .await
        .expect("handle OnVsync2");
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::AcknowledgeVsync { cookie: VSYNC_COOKIE, .. }))
        ));
        assert!(matches!(receiver.try_recv(), Ok(MessageInternal::Render(VIEW_1))));
        assert!(receiver.try_recv().is_err());
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_handle_message_no_visible_view_acks_only_nonzero_cookies() {
        const TEST_DISPLAY_ID: DisplayId = DisplayId(42);
        const LEGACY_COOKIE: u64 = 55;
        const VSYNC2_COOKIE: u64 = 88;

        let (sender, mut receiver) = unbounded::<MessageInternal>();
        let (coordinator, mut coordinator_stream) = create_proxy_and_stream::<CoordinatorMarker>();
        let coordinator = Rc::new(coordinator);

        let direct_strategy = DisplayDirectAppStrategy::new(
            Some(DisplayCoordinator { coordinator }),
            &US_QWERTY,
            sender.clone(),
            &Config::default(),
        );
        let mut app = App::new(sender, Box::new(direct_strategy), Box::new(FakeAppAssistant));

        let (_listener_proxy, listener_stream) =
            create_proxy_and_stream::<CoordinatorListenerMarker>();

        // Legacy `OnVsync` with a non-zero cookie is acknowledged even with no visible view.
        app.handle_message(MessageInternal::DisplayCoordinatorListenerRequest(
            CoordinatorListenerRequest::OnVsync {
                display_id: TEST_DISPLAY_ID.into(),
                timestamp: zx::MonotonicInstant::from_nanos(1_000_000),
                displayed_config_stamp: ConfigStamp { value: 1 },
                cookie: VsyncAckCookie { value: LEGACY_COOKIE },
                control_handle: listener_stream.control_handle(),
            },
        ))
        .await
        .expect("handle OnVsync");
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::AcknowledgeVsync { cookie: LEGACY_COOKIE, .. }))
        ));

        // `OnVsync2` with `INVALID_DISP_ID` (0) and `OnConfigLatched` send no `AcknowledgeVsync`.
        app.handle_message(MessageInternal::DisplayCoordinatorListenerRequest(
            CoordinatorListenerRequest::OnVsync2 {
                display_id: TEST_DISPLAY_ID.into(),
                timestamp: zx::MonotonicInstant::from_nanos(2_000_000),
                cookie: VsyncAckCookie { value: INVALID_DISP_ID },
                control_handle: listener_stream.control_handle(),
            },
        ))
        .await
        .expect("handle OnVsync2 zero cookie");
        app.handle_message(MessageInternal::DisplayCoordinatorListenerRequest(
            CoordinatorListenerRequest::OnConfigLatched {
                display_id: TEST_DISPLAY_ID.into(),
                timestamp: zx::MonotonicInstant::from_nanos(3_000_000),
                latched_config_stamp: ConfigStamp { value: 2 },
                control_handle: listener_stream.control_handle(),
            },
        ))
        .await
        .expect("handle OnConfigLatched");
        assert!(coordinator_stream.next().now_or_never().is_none());

        // `OnVsync2` with a non-zero cookie is acknowledged.
        app.handle_message(MessageInternal::DisplayCoordinatorListenerRequest(
            CoordinatorListenerRequest::OnVsync2 {
                display_id: TEST_DISPLAY_ID.into(),
                timestamp: zx::MonotonicInstant::from_nanos(4_000_000),
                cookie: VsyncAckCookie { value: VSYNC2_COOKIE },
                control_handle: listener_stream.control_handle(),
            },
        ))
        .await
        .expect("handle OnVsync2 nonzero cookie");
        assert!(matches!(
            coordinator_stream.next().await,
            Some(Ok(CoordinatorRequest::AcknowledgeVsync { cookie: VSYNC2_COOKIE, .. }))
        ));
        assert!(receiver.try_recv().is_err());
    }
}
