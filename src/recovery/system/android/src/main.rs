// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context as _, Error};
use bootloader_message::{BootloaderMessage, RecoveryActionHandler};
use carnelian::app::ViewCreationParameters;
use carnelian::color::Color;
use carnelian::drawing::{DisplayRotation, FontFace};
use carnelian::render::rive::load_rive;
use carnelian::scene::facets::{
    FacetId, RiveFacet, SetTextMessage, TextFacetOptions, TextHorizontalAlignment,
    TextVerticalAlignment,
};
use carnelian::scene::layout::{
    CrossAxisAlignment, Flex, FlexOptions, MainAxisAlignment, MainAxisSize,
};
use carnelian::scene::scene::{Scene, SceneBuilder};
use carnelian::{
    App, AppAssistant, AppAssistantPtr, AppSender, IntPoint, Point, Size, ViewAssistant,
    ViewAssistantContext, ViewAssistantPtr, ViewKey, input,
};
use euclid::size2;
use fidl::endpoints::{DiscoverableProtocolMarker as _, ServerEnd};
use fidl_fuchsia_component as fcomponent;
use fidl_fuchsia_hardware_adb as fadb;
use fidl_fuchsia_hardware_power_statecontrol::ShutdownAction;
use fidl_fuchsia_input::ConsumerControlButton;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_recovery_android::{UpdaterMarker, UpdaterRequest, UpdaterRequestStream};
use fidl_fuchsia_sysinfo as fsysinfo;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use fuchsia_sync::Mutex;
use futures::channel::{mpsc, oneshot};
use futures::{StreamExt as _, TryFutureExt as _, TryStreamExt as _};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

mod bootloader;
mod logs;
use logs::{LogView, ScrollDirection};
mod menu;
use menu::Menu;
mod fdr;
mod power;
mod update;
mod usb;
mod view_sender;
use view_sender::ViewSender;

const LOGO_IMAGE_PATH: &str = "/system-recovery-config/logo.riv";
// Base pixel density in pixels per mm (254 DPI).
const BASE_PIXELS_PER_MM: f32 = 10.0;
const TEXT_FONT_SIZE: f32 = 25.0;
const BG_COLOR: Color = Color::new(); // Black
const HEADER_COLOR: Color = Color { r: 249, g: 194, b: 0, a: 255 };
const MESSAGE_COLOR: Color = Color { r: 247, g: 0, b: 6, a: 255 };
const MENU_COLOR: Color = Color { r: 0, g: 106, b: 157, a: 255 };
const MENU_ACTIVE_BG_COLOR: Color = Color { r: 0, g: 156, b: 100, a: 255 };
const MENU_SELECTED_COLOR: Color = Color::white();
const LOG_COLOR: Color = Color { r: 196, g: 196, b: 196, a: 255 };
// Minimum vertical gap between the menu block and the bottom-aligned log tail.
const MENU_LOG_GAP: f32 = 20.0;
const LOG_BOTTOM_MARGIN: f32 = 10.0;
const MENU_HELP_BUTTONS: &str = "Use volume up/down and power.";
const MENU_HELP_TOUCH: &str = "Swipe up/down to move.\nSwipe left/right to select.";
const SIDELOAD_FAILED_WARNING: &str = "WARNING: Previous installation has failed.";
const SIDELOAD_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_minutes(5);
const PRE_RECOVERY_BINDER_PATH: &str = "/svc/fuchsia.component.Binder.pre_recovery";
// Upper bound for offline pre-recovery work before continuing best-effort recovery startup so a
// hung `#pre_recovery` does not permanently wedge recovery UI.
const PRE_RECOVERY_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_minutes(10);
const CONSECUTIVE_POWER_KEYS_FOR_REBOOT: u8 = 7;
const WIPE_ERROR_REBOOT_DELAY: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

#[derive(Clone, Copy)]
enum PowerKeyRebootState {
    Enabled { consecutive_power_keys: u8 },
    Disabled,
}

enum Screen {
    /// Interactive menu (main menu or confirmation submenu) with any status logs shown below.
    Menu(Menu),
    /// Full-screen status log output for an active operation (sideload, wipe, or shutdown).
    Logs,
    /// Full-screen recovery log snapshot viewer, dismissible back to the main menu.
    LogViewer(LogView),
    /// Full-screen centered status message with input disabled (for example, "Erasing").
    Message(&'static str),
}

struct LogLayout {
    text_size: f32,
    max_width: f32,
    available_lines: usize,
    bottom_margin: f32,
}

struct RecoveryAppAssistant {
    display_rotation: DisplayRotation,
    touch_screen_enabled: bool,
    vertical_margin: u16,
    sideload_request_sender: Arc<Mutex<Option<oneshot::Sender<UpdaterRequest>>>>,
    exposed_dir: Arc<vfs::directory::simple::Simple>,
    svc_dir: Arc<vfs::directory::simple::Simple>,
    bootloader_message: Option<BootloaderMessage>,
    serial_number: Option<String>,
    usb_mode: Rc<Cell<usb::UsbMode>>,
    usb_mode_sender: mpsc::UnboundedSender<usb::UsbMode>,
    _usb_switcher_task: fasync::Task<()>,
}

impl RecoveryAppAssistant {
    #[allow(clippy::too_many_arguments)]
    fn new(
        display_rotation: DisplayRotation,
        touch_screen_enabled: bool,
        vertical_margin: u16,
        sideload_request_sender: Arc<Mutex<Option<oneshot::Sender<UpdaterRequest>>>>,
        exposed_dir: Arc<vfs::directory::simple::Simple>,
        svc_dir: Arc<vfs::directory::simple::Simple>,
        bootloader_message: Option<BootloaderMessage>,
        serial_number: Option<String>,
        usb_mode: Rc<Cell<usb::UsbMode>>,
        usb_mode_sender: mpsc::UnboundedSender<usb::UsbMode>,
        usb_switcher_task: fasync::Task<()>,
    ) -> Self {
        Self {
            display_rotation,
            touch_screen_enabled,
            vertical_margin,
            sideload_request_sender,
            exposed_dir,
            svc_dir,
            bootloader_message,
            serial_number,
            usb_mode,
            usb_mode_sender,
            _usb_switcher_task: usb_switcher_task,
        }
    }
}

impl AppAssistant for RecoveryAppAssistant {
    fn setup(&mut self) -> Result<(), Error> {
        Ok(())
    }

    fn create_view_assistant_with_parameters(
        &mut self,
        params: ViewCreationParameters,
    ) -> Result<ViewAssistantPtr, Error> {
        Ok(Box::new(RecoveryViewAssistant::new(
            params.view_key,
            params.app_sender,
            self.touch_screen_enabled,
            self.vertical_margin,
            Arc::clone(&self.sideload_request_sender),
            Arc::clone(&self.exposed_dir),
            Arc::clone(&self.svc_dir),
            self.bootloader_message.take(),
            self.serial_number.as_deref(),
            Rc::clone(&self.usb_mode),
            self.usb_mode_sender.clone(),
        )?))
    }

    fn filter_config(&mut self, config: &mut carnelian::app::Config) {
        config.view_mode = carnelian::app::ViewMode::Direct;
        config.display_rotation = self.display_rotation;
    }
}

struct RecoveryViewAssistant {
    view_sender: ViewSender,
    font_face: FontFace,
    logo_file: Option<rive_rs::File>,
    build_info: String,
    fastboot_info: String,
    scene: Option<Scene>,
    screen: Screen,
    logs: LogView,
    wheel_diff: i32,
    // tuple of touch contact id, start location, current location
    active_contact: Option<(input::touch::ContactId, IntPoint, IntPoint)>,
    touch_screen_enabled: bool,
    vertical_margin: u16,
    sideload_request_sender: Arc<Mutex<Option<oneshot::Sender<UpdaterRequest>>>>,
    exposed_dir: Arc<vfs::directory::simple::Simple>,
    svc_dir: Arc<vfs::directory::simple::Simple>,
    main_menu: Menu,
    usb_mode: Rc<Cell<usb::UsbMode>>,
    power_key_reboot_state: Rc<Cell<PowerKeyRebootState>>,
    active_task: Option<(u64, fasync::Task<()>)>,
    next_task_id: u64,
    usb_mode_sender: mpsc::UnboundedSender<usb::UsbMode>,
}

fn initial_usb_mode(bootloader_message: &BootloaderMessage) -> usb::UsbMode {
    struct Detector(usb::UsbMode);
    impl RecoveryActionHandler for Detector {
        fn wipe_data(&mut self) {}
        fn sideload(&mut self, _auto_reboot: bool) {}
        fn prompt_and_wipe_data(&mut self, _reason: Option<&str>) {}
        fn fastboot(&mut self) {
            self.0 = usb::UsbMode::Fastboot;
        }
        fn other(&mut self, _arg: &str, _reason: Option<&str>) {}
    }
    let mut detector = Detector(usb::UsbMode::Recovery);
    bootloader_message.handle_recovery_actions(&mut detector);
    detector.0
}

fn format_fastboot_info(product: &str, board: &str, serial_number: Option<&str>) -> String {
    fn non_empty_or_na(value: &str) -> &str {
        if value.is_empty() { "N/A" } else { value }
    }
    let product = non_empty_or_na(product);
    let serial = non_empty_or_na(serial_number.unwrap_or(""));
    let hw_version = non_empty_or_na(board);
    format!("Product name - {product}\nSerial number - {serial}\nHW version - {hw_version}")
}

impl RecoveryViewAssistant {
    #[allow(clippy::too_many_arguments)]
    fn new(
        view_key: ViewKey,
        app_sender: AppSender,
        touch_screen_enabled: bool,
        vertical_margin: u16,
        sideload_request_sender: Arc<Mutex<Option<oneshot::Sender<UpdaterRequest>>>>,
        exposed_dir: Arc<vfs::directory::simple::Simple>,
        svc_dir: Arc<vfs::directory::simple::Simple>,
        bootloader_message: Option<BootloaderMessage>,
        serial_number: Option<&str>,
        usb_mode: Rc<Cell<usb::UsbMode>>,
        usb_mode_sender: mpsc::UnboundedSender<usb::UsbMode>,
    ) -> Result<RecoveryViewAssistant, Error> {
        let view_sender = ViewSender::new(app_sender, view_key);
        let font_face = recovery_ui::font::get_default_font_face().clone();
        let logo_file = load_rive(LOGO_IMAGE_PATH).ok();
        let read_build_info = |name: &str| {
            std::fs::read_to_string(format!("/config/build-info/{name}"))
                .inspect_err(|e| log::warn!("Failed to read {name} from build-info: {e:?}"))
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let product = read_build_info("product");
        let board = read_build_info("board");
        let product_version = read_build_info("product_version");
        let platform_version = read_build_info("platform_version");
        let build_info = format!("{product}/{board}:{product_version}/{platform_version}");
        let fastboot_info = format_fastboot_info(&product, &board, serial_number);
        let main_menu = Menu::new(menu::MAIN_MENU);
        let initial_menu = if usb_mode.get() == usb::UsbMode::Fastboot {
            Menu::new(menu::FASTBOOT_MENU)
        } else {
            main_menu.clone()
        };

        let mut assistant = RecoveryViewAssistant {
            view_sender,
            font_face,
            logo_file,
            build_info,
            fastboot_info,
            scene: None,
            screen: Screen::Menu(initial_menu),
            logs: LogView::default(),
            wheel_diff: 0,
            active_contact: None,
            touch_screen_enabled,
            vertical_margin,
            sideload_request_sender,
            exposed_dir,
            svc_dir,
            main_menu,
            usb_mode,
            power_key_reboot_state: Rc::new(Cell::new(PowerKeyRebootState::Enabled {
                consecutive_power_keys: 0,
            })),
            active_task: None,
            next_task_id: 0,
            usb_mode_sender,
        };

        // *NOTE*: Handling recovery actions may trigger immediate action without user intervention
        // depending on what actions were specified in the bootloader message. Recovery actions can
        // also change the state of the main menu presented to the user.
        if let Some(bootloader_message) = bootloader_message {
            bootloader_message.handle_recovery_actions(&mut assistant);
        }

        Ok(assistant)
    }

    fn in_fastboot(&self) -> bool {
        self.usb_mode.get() == usb::UsbMode::Fastboot
    }

    fn set_usb_mode(&mut self, mode: usb::UsbMode) {
        if self.usb_mode.replace(mode) != mode {
            let _ = self.usb_mode_sender.unbounded_send(mode);
        }
    }

    fn log(&mut self, log: impl Into<String>) {
        let log = log.into();
        log::info!("log: {log}");
        self.logs.push(log);

        self.request_render();
    }

    fn request_render(&mut self) {
        self.scene = None;
        self.view_sender.request_render();
    }

    fn disable_power_key_reboot(&self) {
        self.power_key_reboot_state.set(PowerKeyRebootState::Disabled);
    }

    fn reset_power_key_count(&self) {
        if matches!(self.power_key_reboot_state.get(), PowerKeyRebootState::Enabled { .. }) {
            self.power_key_reboot_state
                .set(PowerKeyRebootState::Enabled { consecutive_power_keys: 0 });
        }
    }

    fn set_screen(&mut self, screen: Screen) {
        if matches!(screen, Screen::Logs) {
            self.logs.scroll_to_bottom();
        }
        self.screen = screen;
        self.active_task = None;
        self.active_contact = None;
        self.wheel_diff = 0;
        self.reset_power_key_count();
        self.request_render();
    }

    /// Replaces the active background task, cancelling any prior one and dropping its stale result.
    fn spawn_task(
        &mut self,
        fut: impl std::future::Future<Output = Option<RecoveryMessages>> + 'static,
    ) {
        let id = self.next_task_id;
        self.next_task_id = self.next_task_id.wrapping_add(1);
        let view_sender = self.view_sender.clone();
        let task = fasync::Task::local(async move {
            if let Some(message) = fut.await {
                view_sender
                    .queue_message(RecoveryMessages::TaskResult { id, message: Box::new(message) });
            }
        });
        self.active_task = Some((id, task));
    }

    fn start_shutdown(&mut self, action: ShutdownAction, log_msg: &str) {
        self.disable_power_key_reboot();
        self.set_screen(Screen::Logs);
        self.log(log_msg);
        self.view_sender.queue_message(RecoveryMessages::Shutdown { action });
    }

    fn schedule_shutdown(
        &mut self,
        action: ShutdownAction,
        delay: Option<zx::MonotonicDuration>,
        screen: Screen,
    ) {
        self.disable_power_key_reboot();
        self.set_screen(screen);
        let view_sender = self.view_sender.clone();
        self.spawn_task(async move {
            if let Some(delay) = delay {
                fasync::Timer::new(delay).await;
            }
            if let Err(e) = power::shutdown(action).await {
                view_sender.queue_message(RecoveryMessages::Log(format!(
                    "Failed to send shutdown message: {e:#}"
                )));
                Some(RecoveryMessages::TaskDone)
            } else {
                None
            }
        });
    }

    fn on_menu_select(&mut self) {
        let Screen::Menu(menu) = &self.screen else {
            return;
        };
        let item = *menu.current_item();
        if menu.items() == self.main_menu.items() {
            self.main_menu = menu.clone();
            self.main_menu.set_active(false);
        }
        match item {
            menu::MenuItem::Reboot => self.start_shutdown(ShutdownAction::Reboot, "Rebooting..."),
            menu::MenuItem::RebootBootloader => self
                .start_shutdown(ShutdownAction::RebootToBootloader, "Rebooting to bootloader..."),
            menu::MenuItem::EnterFastboot => {
                self.enter_fastboot();
            }
            menu::MenuItem::EnterRecovery => {
                self.enter_recovery();
            }
            menu::MenuItem::PowerOff => {
                self.start_shutdown(ShutdownAction::Poweroff, "Powering off...")
            }
            menu::MenuItem::Sideload => {
                self.sideload(/*auto_reboot=*/ false);
            }
            menu::MenuItem::WipeData => {
                self.set_screen(Screen::Menu(Menu::with_message(
                    menu::WIPE_DATA_MENU,
                    "Wipe all user data?\n  THIS CAN NOT BE UNDONE!",
                )));
            }
            menu::MenuItem::ViewLogs => {
                self.set_screen(Screen::LogViewer(LogView::new(vec![
                    "Loading recovery logs...".to_string(),
                ])));
                self.spawn_task(async move {
                    let entries = match logs::read_recovery_logs().await {
                        Ok(entries) if entries.is_empty() => {
                            log::warn!("ArchiveAccessor.logs returned no recovery logs");
                            vec!["No recovery logs available.".to_string()]
                        }
                        Ok(entries) => entries,
                        Err(e) => {
                            log::error!("Failed to read recovery logs: {e:#}");
                            vec![format!("Failed to read recovery logs: {e:#}")]
                        }
                    };
                    Some(RecoveryMessages::SetLogs(entries))
                });
            }
            menu::MenuItem::WipeDataCancel => {
                self.restore_main_menu();
            }
            menu::MenuItem::WipeDataConfirm => {
                let reboot_on_error = self.main_menu.items() == menu::PROMPT_WIPE_DATA_MENU;
                self.set_screen(Screen::Logs);
                self.view_sender.queue_message(RecoveryMessages::WipeData { reboot_on_error });
            }
        }
    }

    fn enter_fastboot(&mut self) {
        log::info!("Entering userspace fastboot mode.");
        self.set_usb_mode(usb::UsbMode::Fastboot);
        self.restore_main_menu();
    }

    fn enter_recovery(&mut self) {
        log::info!("Leaving userspace fastboot mode and returning to recovery.");
        self.set_usb_mode(usb::UsbMode::Recovery);
        self.restore_main_menu();
    }

    fn restore_main_menu(&mut self) {
        let menu = if self.in_fastboot() {
            Menu::new(menu::FASTBOOT_MENU)
        } else {
            self.main_menu.clone()
        };
        self.set_screen(Screen::Menu(menu));
    }

    fn handle_recovery_message(&mut self, message: RecoveryMessages) {
        match message {
            RecoveryMessages::Log(log) => {
                self.log(log);
            }
            RecoveryMessages::ReplaceLastLog(log) => {
                self.logs.replace_last(log);
                self.request_render();
            }
            RecoveryMessages::SetLogs(entries) => {
                if let Screen::LogViewer(view) = &mut self.screen {
                    *view = LogView::new(entries);
                    self.request_render();
                }
            }
            RecoveryMessages::TaskResult { id, message } => {
                if self.active_task.as_ref().is_some_and(|(active_id, _)| *active_id == id) {
                    self.active_task = None;
                    self.handle_recovery_message(*message);
                }
            }
            RecoveryMessages::TaskDone => {
                self.power_key_reboot_state
                    .set(PowerKeyRebootState::Enabled { consecutive_power_keys: 0 });
                self.restore_main_menu();
            }
            RecoveryMessages::SideloadDone { update_succeeded } => {
                if let Some(succeeded) = update_succeeded {
                    self.main_menu
                        .set_message((!succeeded).then(|| SIDELOAD_FAILED_WARNING.to_string()));
                }
                self.power_key_reboot_state
                    .set(PowerKeyRebootState::Enabled { consecutive_power_keys: 0 });
                self.restore_main_menu();
            }
            RecoveryMessages::Sideload { auto_reboot } => {
                let view_sender = self.view_sender.clone();
                let sideload_request_sender = Arc::clone(&self.sideload_request_sender);
                let exposed_dir = Arc::clone(&self.exposed_dir);
                let svc_dir = Arc::clone(&self.svc_dir);
                let power_key_reboot_state = Rc::clone(&self.power_key_reboot_state);
                self.spawn_task(async move {
                    let update_succeeded = match run_sideload(
                        auto_reboot,
                        &view_sender,
                        &sideload_request_sender,
                        exposed_dir,
                        svc_dir,
                        &power_key_reboot_state,
                    )
                    .await
                    {
                        Ok(update_succeeded) => update_succeeded,
                        Err(e) => {
                            log_error(&view_sender, e);
                            None
                        }
                    };
                    Some(if auto_reboot {
                        RecoveryMessages::Shutdown { action: ShutdownAction::Reboot }
                    } else {
                        RecoveryMessages::SideloadDone { update_succeeded }
                    })
                });
            }
            RecoveryMessages::Shutdown { action } => {
                self.schedule_shutdown(action, None, Screen::Logs);
            }
            RecoveryMessages::WipeData { reboot_on_error } => {
                self.log("Wiping data...");
                let view_sender = self.view_sender.clone();
                self.spawn_task(async move {
                    if let Err(e) = fdr::factory_data_reset().await {
                        view_sender.queue_message(RecoveryMessages::Log(format!(
                            "Failed to factory data reset: {e:#}"
                        )));
                        Some(if reboot_on_error {
                            RecoveryMessages::WipeFailedReboot
                        } else {
                            RecoveryMessages::TaskDone
                        })
                    } else {
                        None
                    }
                });
            }
            RecoveryMessages::WipeFailedReboot => {
                self.schedule_shutdown(
                    ShutdownAction::Reboot,
                    Some(WIPE_ERROR_REBOOT_DELAY),
                    Screen::Message("Error!"),
                );
            }
        }
    }
    fn line_height(&self, text_size: f32) -> f32 {
        self.font_face.ascent(text_size) - self.font_face.descent(text_size)
    }

    fn log_layout(&self, view_context: &ViewAssistantContext) -> LogLayout {
        let size = view_context.size;
        let scale = Self::display_scale(view_context);
        let text_size = TEXT_FONT_SIZE * scale;
        let max_width = size.width;
        let bottom_margin = self.bottom_margin(scale);
        let line_height = self.line_height(text_size);
        let available_height = (size.height - self.vertical_margin as f32 - bottom_margin).max(0.0);
        let available_lines =
            if line_height > 0.0 { (available_height / line_height).floor() as usize } else { 1 };
        LogLayout { text_size, max_width, available_lines, bottom_margin }
    }

    fn scroll_logs(&mut self, view_context: &ViewAssistantContext, direction: ScrollDirection) {
        let layout = self.log_layout(view_context);
        let log_view = match &mut self.screen {
            Screen::LogViewer(view) => view,
            _ => &mut self.logs,
        };
        if log_view.scroll(
            &self.font_face,
            layout.text_size,
            layout.max_width,
            layout.available_lines,
            direction,
        ) {
            self.request_render();
        }
    }

    fn display_scale(view_context: &ViewAssistantContext) -> f32 {
        let size = view_context.size;
        view_context
            .display_info
            .as_ref()
            .and_then(|info| {
                // `size` is affected by screen rotation, but because pixels are square, the
                // smallest mm size will always correspond to the smallest pixel size, and the x and
                // y density ratios are the same.
                let min_mm = info.horizontal_size_mm.min(info.vertical_size_mm) as f32;
                if min_mm > 0.0 {
                    let min_px = size.width.min(size.height);
                    Some(min_px / min_mm / BASE_PIXELS_PER_MM)
                } else {
                    None
                }
            })
            .unwrap_or(1.0)
    }

    fn bottom_margin(&self, scale: f32) -> f32 {
        (self.vertical_margin as f32).max(LOG_BOTTOM_MARGIN * scale)
    }

    fn add_text_row(
        builder: &mut SceneBuilder,
        face: &FontFace,
        text: &str,
        text_size: f32,
        color: Color,
    ) -> FacetId {
        let mut facet = None;
        builder.group().row().max_size().cross_align(CrossAxisAlignment::Start).contents(
            |builder| {
                facet = Some(builder.text(
                    face.clone(),
                    text,
                    text_size,
                    Point::zero(),
                    TextFacetOptions {
                        color,
                        horizontal_alignment: TextHorizontalAlignment::Left,
                        ..TextFacetOptions::default()
                    },
                ));
            },
        );
        facet.expect("text facet created")
    }

    fn build_message_scene(&self, view_context: &ViewAssistantContext, message: &str) -> Scene {
        let scale = Self::display_scale(view_context);
        let mut builder = SceneBuilder::new().background_color(BG_COLOR).round_scene_corners(true);
        builder.group().stack().expand().center().contents(|builder| {
            builder.text(
                self.font_face.clone(),
                message,
                28.0 * scale,
                Point::zero(),
                TextFacetOptions {
                    color: Color::white(),
                    horizontal_alignment: TextHorizontalAlignment::Center,
                    ..TextFacetOptions::default()
                },
            );
        });
        builder.build()
    }

    fn build_log_scene(&self, view_context: &ViewAssistantContext, log_view: &LogView) -> Scene {
        let size = view_context.size;
        let layout = self.log_layout(view_context);
        let window = log_view.visible_window(
            &self.font_face,
            layout.text_size,
            layout.max_width,
            layout.available_lines,
        );
        let status = window.status;
        let visible_text = window.lines.join("\n");

        let mut builder = SceneBuilder::new().background_color(BG_COLOR).round_scene_corners(true);
        builder
            .group()
            .column()
            .max_size()
            .main_align(MainAxisAlignment::End)
            .cross_align(CrossAxisAlignment::Start)
            .contents(|builder| {
                if !visible_text.is_empty() {
                    Self::add_text_row(
                        builder,
                        &self.font_face,
                        &visible_text,
                        layout.text_size,
                        LOG_COLOR,
                    );
                }
                if let Some(status) = &status {
                    Self::add_text_row(
                        builder,
                        &self.font_face,
                        status,
                        layout.text_size,
                        HEADER_COLOR,
                    );
                }
                builder.space(size2(size.width, layout.bottom_margin));
            });
        builder.build()
    }

    fn build_menu_scene(&self, view_context: &ViewAssistantContext, menu: &Menu) -> Scene {
        let size = view_context.size;
        let scale = Self::display_scale(view_context);
        let text_size = TEXT_FONT_SIZE * scale;
        let bottom_margin = self.bottom_margin(scale);
        let in_fastboot = self.in_fastboot();
        let has_logs = !self.logs.is_empty();
        let mut menu_end = None;
        let mut log_facet = None;

        let mut builder = SceneBuilder::new().background_color(BG_COLOR).round_scene_corners(true);

        let main_align =
            if has_logs { MainAxisAlignment::SpaceBetween } else { MainAxisAlignment::Start };
        builder.group().column().max_size().main_align(main_align).contents(|builder| {
            builder.group().column().min_size().main_align(MainAxisAlignment::Start).contents(
                |builder| {
                    if self.vertical_margin > 0 {
                        builder.space(size2(size.width, self.vertical_margin as f32));
                    }
                    if let Some(logo_file) = &self.logo_file {
                        // Centre the logo
                        builder.start_group(
                            "logo_row",
                            Flex::with_options_ptr(FlexOptions::row(
                                MainAxisSize::Max,
                                MainAxisAlignment::Center,
                                CrossAxisAlignment::End,
                            )),
                        );

                        let logo_size: Size = size2(50.0 * scale, 50.0 * scale);
                        let facet = RiveFacet::new_from_file(logo_size, &logo_file, None)
                            .expect("facet_from_file");
                        builder.facet(Box::new(facet));
                        builder.end_group(); // logo_row
                    }

                    builder.space(size2(size.width, 10.0 * scale));

                    builder.text(
                        self.font_face.clone(),
                        if in_fastboot { "Android Fastboot" } else { "Android Recovery" },
                        text_size,
                        Point::zero(),
                        TextFacetOptions {
                            horizontal_alignment: TextHorizontalAlignment::Center,
                            color: HEADER_COLOR,
                            ..TextFacetOptions::default()
                        },
                    );

                    let info = if in_fastboot { &self.fastboot_info } else { &self.build_info };
                    let help =
                        if self.touch_screen_enabled { MENU_HELP_TOUCH } else { MENU_HELP_BUTTONS };
                    builder
                        .group()
                        .row()
                        .max_size()
                        .cross_align(CrossAxisAlignment::Start)
                        .contents(|builder| {
                            builder.space(size2(size.width * 0.1, text_size));
                            builder.text(
                                self.font_face.clone(),
                                &format!("{info}\n{help}"),
                                text_size,
                                Point::zero(),
                                TextFacetOptions {
                                    color: HEADER_COLOR,
                                    horizontal_alignment: TextHorizontalAlignment::Left,
                                    max_width: Some(size.width * 0.8),
                                    ..TextFacetOptions::default()
                                },
                            );
                        });

                    builder.space(size2(size.width, 30.0 * scale));

                    builder
                        .group()
                        .column()
                        .min_size()
                        .main_align(MainAxisAlignment::Start)
                        .cross_align(CrossAxisAlignment::Start)
                        .contents(|builder| {
                            if let Some(message) = menu.message() {
                                builder
                                    .group()
                                    .row()
                                    .max_size()
                                    .cross_align(CrossAxisAlignment::Start)
                                    .contents(|builder| {
                                        // padding on the left of the message
                                        builder.space(size2(size.width * 0.1, text_size));
                                        builder.text(
                                            self.font_face.clone(),
                                            message,
                                            text_size,
                                            Point::zero(),
                                            TextFacetOptions {
                                                color: MESSAGE_COLOR,
                                                horizontal_alignment: TextHorizontalAlignment::Left,
                                                max_width: Some(size.width * 0.8),
                                                ..TextFacetOptions::default()
                                            },
                                        );
                                    });
                            }

                            let menu_item_height = 30.0 * scale;

                            for item in menu.items() {
                                builder.group().stack().contents(|builder| {
                                    builder
                                        .group()
                                        .row()
                                        .max_size()
                                        .cross_align(CrossAxisAlignment::Start)
                                        .contents(|builder| {
                                            // padding on the left of the menu text
                                            builder
                                                .space(size2(size.width * 0.1, menu_item_height));
                                            builder.text(
                                                self.font_face.clone(),
                                                item.title(),
                                                text_size,
                                                Point::zero(),
                                                TextFacetOptions {
                                                    horizontal_alignment:
                                                        TextHorizontalAlignment::Left,
                                                    vertical_alignment:
                                                        TextVerticalAlignment::Center,
                                                    color: if menu.current_item() == item {
                                                        MENU_SELECTED_COLOR
                                                    } else {
                                                        MENU_COLOR
                                                    },
                                                    max_width: Some(size.width * 0.8),
                                                    ..TextFacetOptions::default()
                                                },
                                            );
                                        });

                                    let rect_size = size2(size.width, menu_item_height);
                                    if menu.current_item() == item {
                                        builder.rectangle(
                                            rect_size,
                                            if menu.is_active() {
                                                MENU_ACTIVE_BG_COLOR
                                            } else {
                                                MENU_COLOR
                                            },
                                        );
                                    } else {
                                        builder.space(rect_size);
                                    }
                                });
                            }
                        });
                    if has_logs {
                        menu_end = Some(builder.space(Size::zero()));
                    }
                },
            );

            if has_logs {
                builder
                    .group()
                    .column()
                    .min_size()
                    .cross_align(CrossAxisAlignment::Start)
                    .contents(|builder| {
                        log_facet = Some(Self::add_text_row(
                            builder,
                            &self.font_face,
                            "",
                            text_size,
                            LOG_COLOR,
                        ));
                        builder.space(size2(size.width, bottom_margin));
                    });
            }
        });

        let mut scene = builder.build();
        if let (Some(menu_end), Some(log_facet)) = (menu_end, log_facet) {
            scene.layout(size);
            let menu_bottom = scene.get_facet_location(&menu_end).y;
            let remaining_height =
                (size.height - menu_bottom - MENU_LOG_GAP * scale - bottom_margin).max(0.0);
            let line_height = self.line_height(text_size);
            let max_lines = if line_height > 0.0 {
                (remaining_height / line_height).floor() as usize
            } else {
                0
            };
            let tail = self.logs.tail_lines(&self.font_face, text_size, size.width, max_lines);
            if !tail.is_empty() {
                scene.send_message(&log_facet, Box::new(SetTextMessage { text: tail.join("\n") }));
            }
        }
        scene
    }
}

impl ViewAssistant for RecoveryViewAssistant {
    fn setup(&mut self, _context: &ViewAssistantContext) -> Result<(), Error> {
        Ok(())
    }

    fn get_scene_with_contexts(
        &mut self,
        _render_context: &mut carnelian::render::Context,
        view_context: &ViewAssistantContext,
    ) -> Option<&mut Scene> {
        if self.scene.is_none() {
            let scene = match &self.screen {
                Screen::Menu(menu) => self.build_menu_scene(view_context, menu),
                Screen::Logs => self.build_log_scene(view_context, &self.logs),
                Screen::LogViewer(view) => self.build_log_scene(view_context, view),
                Screen::Message(message) => self.build_message_scene(view_context, message),
            };
            self.scene = Some(scene);
        }
        self.scene.as_mut()
    }

    fn handle_mouse_event(
        &mut self,
        context: &mut ViewAssistantContext,
        _event: &input::Event,
        mouse_event: &input::mouse::Event,
    ) -> Result<(), Error> {
        if matches!(mouse_event.phase, input::mouse::Phase::Wheel(_)) {
            self.reset_power_key_count();
        }
        if matches!(self.screen, Screen::Message(_)) {
            return Ok(());
        }
        if let input::mouse::Phase::Wheel(vector) = mouse_event.phase {
            self.wheel_diff += vector.y;
            if self.wheel_diff > 80 {
                self.wheel_diff = 0;
                match &mut self.screen {
                    Screen::Menu(menu) => {
                        menu.move_up();
                        self.request_render();
                    }
                    Screen::Logs | Screen::LogViewer(_) => {
                        self.scroll_logs(context, ScrollDirection::Up);
                    }
                    Screen::Message(_) => {}
                }
            } else if self.wheel_diff < -80 {
                self.wheel_diff = 0;
                match &mut self.screen {
                    Screen::Menu(menu) => {
                        menu.move_down();
                        self.request_render();
                    }
                    Screen::Logs | Screen::LogViewer(_) => {
                        self.scroll_logs(context, ScrollDirection::Down);
                    }
                    Screen::Message(_) => {}
                }
            }
        }
        Ok(())
    }

    fn handle_touch_event(
        &mut self,
        context: &mut ViewAssistantContext,
        _event: &input::Event,
        touch_event: &input::touch::Event,
    ) -> Result<(), Error> {
        if !self.touch_screen_enabled {
            return Ok(());
        }
        if !touch_event.contacts.is_empty() {
            self.reset_power_key_count();
        }
        if matches!(self.screen, Screen::Message(_)) {
            return Ok(());
        }
        match *touch_event.contacts {
            [
                input::touch::Contact {
                    contact_id,
                    phase: input::touch::Phase::Down(location, _size),
                },
            ] => {
                self.active_contact = Some((contact_id, location, location));
            }
            [
                input::touch::Contact {
                    contact_id,
                    phase: input::touch::Phase::Moved(location, _size),
                },
            ] => {
                let start_location = if let Some((active_contact_id, start_location, _)) =
                    self.active_contact
                    && contact_id == active_contact_id
                {
                    start_location
                } else {
                    location
                };

                self.active_contact = Some((contact_id, start_location, location));
            }
            [input::touch::Contact { contact_id, phase: input::touch::Phase::Up }] => {
                if let Some((active_contact_id, start_location, current_location)) =
                    self.active_contact
                    && contact_id == active_contact_id
                {
                    let delta = current_location - start_location;
                    let x = delta.x.abs() as f32;
                    let y = delta.y.abs() as f32;
                    if y > context.size.height * 0.4 && y > x * 2.0 {
                        match &mut self.screen {
                            Screen::Menu(menu) => {
                                if delta.y > 0 {
                                    menu.move_down();
                                } else {
                                    menu.move_up();
                                }
                                self.request_render();
                            }
                            Screen::Logs | Screen::LogViewer(_) => {
                                let direction = if delta.y > 0 {
                                    ScrollDirection::Up
                                } else {
                                    ScrollDirection::Down
                                };
                                self.scroll_logs(context, direction);
                            }
                            Screen::Message(_) => {}
                        }
                    } else if x > context.size.width * 0.4 && x > y * 2.0 {
                        match &mut self.screen {
                            Screen::Menu(menu) => {
                                menu.set_active(true);
                                self.on_menu_select();
                            }
                            Screen::LogViewer(_) => self.restore_main_menu(),
                            Screen::Logs | Screen::Message(_) => {}
                        }
                    }
                }
                self.active_contact = None;
            }
            _ => {
                self.active_contact = None;
            }
        }
        Ok(())
    }

    fn handle_consumer_control_event(
        &mut self,
        context: &mut ViewAssistantContext,
        _event: &input::Event,
        consumer_control_event: &input::consumer_control::Event,
    ) -> Result<(), Error> {
        if consumer_control_event.phase == input::consumer_control::Phase::Up {
            if consumer_control_event.button == ConsumerControlButton::Power {
                if let PowerKeyRebootState::Enabled { consecutive_power_keys } =
                    self.power_key_reboot_state.get()
                {
                    let consecutive_power_keys = consecutive_power_keys + 1;
                    if consecutive_power_keys >= CONSECUTIVE_POWER_KEYS_FOR_REBOOT {
                        self.start_shutdown(ShutdownAction::Reboot, "Rebooting...");
                        return Ok(());
                    }
                    self.power_key_reboot_state
                        .set(PowerKeyRebootState::Enabled { consecutive_power_keys });
                }
            } else {
                self.reset_power_key_count();
            }
        } else if consumer_control_event.button != ConsumerControlButton::Power {
            self.reset_power_key_count();
        }

        match &mut self.screen {
            Screen::Message(_) => {}
            Screen::Logs => match consumer_control_event {
                input::consumer_control::Event {
                    button: ConsumerControlButton::Function | ConsumerControlButton::VolumeDown,
                    phase: input::consumer_control::Phase::Up,
                } => self.scroll_logs(context, ScrollDirection::Down),
                input::consumer_control::Event {
                    button: ConsumerControlButton::VolumeUp,
                    phase: input::consumer_control::Phase::Up,
                } => self.scroll_logs(context, ScrollDirection::Up),
                _ => {}
            },
            Screen::LogViewer(_) => match consumer_control_event {
                input::consumer_control::Event {
                    button: ConsumerControlButton::Function | ConsumerControlButton::VolumeDown,
                    phase: input::consumer_control::Phase::Up,
                } => self.scroll_logs(context, ScrollDirection::Down),
                input::consumer_control::Event {
                    button: ConsumerControlButton::VolumeUp,
                    phase: input::consumer_control::Phase::Up,
                } => self.scroll_logs(context, ScrollDirection::Up),
                input::consumer_control::Event {
                    button: ConsumerControlButton::Power,
                    phase: input::consumer_control::Phase::Up,
                } => self.restore_main_menu(),
                _ => {}
            },
            Screen::Menu(menu) => match consumer_control_event {
                input::consumer_control::Event {
                    button: ConsumerControlButton::Power,
                    phase: input::consumer_control::Phase::Down,
                } => {
                    menu.set_active(true);
                    self.request_render();
                }
                input::consumer_control::Event {
                    button: ConsumerControlButton::Function | ConsumerControlButton::VolumeDown,
                    phase: input::consumer_control::Phase::Up,
                } => {
                    menu.move_down();
                    self.request_render();
                }
                input::consumer_control::Event {
                    button: ConsumerControlButton::VolumeUp,
                    phase: input::consumer_control::Phase::Up,
                } => {
                    menu.move_up();
                    self.request_render();
                }
                input::consumer_control::Event {
                    button: ConsumerControlButton::Power,
                    phase: input::consumer_control::Phase::Up,
                } => {
                    if menu.is_active() {
                        self.on_menu_select();
                    }
                }
                _ => {}
            },
        }
        Ok(())
    }

    fn handle_message(&mut self, message: carnelian::Message) {
        if let Ok(message) = message.downcast::<RecoveryMessages>() {
            self.handle_recovery_message(*message);
        }
    }
}

impl RecoveryActionHandler for RecoveryViewAssistant {
    fn wipe_data(&mut self) {
        // We immediately start the wipe data flow in this case without user intervention.
        log::info!("Starting factory data reset...");
        self.set_screen(Screen::Message("Erasing"));
        self.handle_recovery_message(RecoveryMessages::WipeData { reboot_on_error: true });
    }

    fn sideload(&mut self, auto_reboot: bool) {
        log::info!("Preparing to sideload (auto_reboot={auto_reboot}).");
        self.set_screen(Screen::Logs);
        self.log(
            "Now send the package you want to apply to the device with \
\"adb sideload <filename>\"...",
        );
        self.view_sender.queue_message(RecoveryMessages::Sideload { auto_reboot });
    }

    fn prompt_and_wipe_data(&mut self, reason: Option<&str>) {
        log::info!("Previous boot failed, prompting user to wipe data (reason={reason:?}).");
        // NOTE: This message differs slightly from the official Android one to improve readability
        // on devices with smaller screens. The original string specified in Android recovery can
        // be found at:
        // https://cs.android.com/android/platform/superproject/main/+/main:bootable/recovery/recovery.cpp;drc=61197364367c9e404c7da6900658f1b16c42d0da;l=205
        let msg = format!(
            "Android boot failure, factory reset may be required. {}{}",
            if reason.is_some() { "\nReason: " } else { "" },
            reason.unwrap_or("")
        );
        self.main_menu = Menu::with_message(menu::PROMPT_WIPE_DATA_MENU, msg);
        self.restore_main_menu();
    }

    fn fastboot(&mut self) {
        self.enter_fastboot();
    }

    fn other(&mut self, arg: &str, reason: Option<&str>) {
        log::warn!("Unknown recovery action: {arg} (reason: {reason:?})");
    }
}

#[derive(PartialEq, Eq)]
enum RecoveryMessages {
    Log(String),
    ReplaceLastLog(String),
    SetLogs(Vec<String>),
    TaskResult { id: u64, message: Box<RecoveryMessages> },
    TaskDone,
    SideloadDone { update_succeeded: Option<bool> },
    Shutdown { action: ShutdownAction },
    Sideload { auto_reboot: bool },
    WipeData { reboot_on_error: bool },
    WipeFailedReboot,
}

fn log_error(view_sender: &ViewSender, error: Error) {
    log::error!("{error:#}");
    view_sender.queue_message(RecoveryMessages::Log(format!("{error:#}")));
}

/// Runs an ADB sideload session.
///
/// Returns `Ok(Some(true))` if an update succeeded, `Ok(Some(false))` if applying the update
/// failed, `Ok(None)` if no update was attempted (for example, waiting for a package timed out),
/// or `Err` if entering ADB sideload mode failed.
async fn run_sideload(
    auto_reboot: bool,
    view_sender: &ViewSender,
    sideload_request_sender: &Mutex<Option<oneshot::Sender<UpdaterRequest>>>,
    exposed_dir: Arc<vfs::directory::simple::Simple>,
    svc_dir: Arc<vfs::directory::simple::Simple>,
    power_key_reboot_state: &Cell<PowerKeyRebootState>,
) -> Result<Option<bool>, Error> {
    let (sender, receiver) = oneshot::channel();
    *sideload_request_sender.lock() = Some(sender);

    let state_controller =
        fuchsia_component::client::connect_to_protocol::<fadb::StateControllerMarker>()
            .context("Failed to connect to adb StateController")?;
    set_adb_system_type(&state_controller, fadb::SystemType::Sideload).await?;

    let update_succeeded = match receiver
        .err_into::<Error>()
        .on_timeout(SIDELOAD_TIMEOUT, || anyhow::bail!("Timed out waiting for sideload package."))
        .await
    {
        Ok(UpdaterRequest::Update { manifest_url, responder }) => {
            power_key_reboot_state.set(PowerKeyRebootState::Disabled);

            let result = update::apply_update(&manifest_url, view_sender, exposed_dir, svc_dir)
                .await
                .context("Failed to apply update");
            if let Err(e) = responder.send() {
                log::error!("Error sending response for Update: {e:?}");
            }
            match result {
                Ok(()) => {
                    view_sender.queue_message(RecoveryMessages::Log(
                        "Successfully applied update!".into(),
                    ));
                    Some(true)
                }
                Err(e) => {
                    log_error(view_sender, e);
                    Some(false)
                }
            }
        }
        Err(e) => {
            log_error(view_sender, e);
            None
        }
    };

    if !auto_reboot {
        // Give adb sideload sometime to shutdown the server and send the
        // "sideload done" message before we set the system type which will
        // reset adb.
        fasync::Timer::new(std::time::Duration::from_millis(100)).await;
        if let Err(e) = set_adb_system_type(&state_controller, fadb::SystemType::Recovery).await {
            log_error(view_sender, e);
        }
    }
    Ok(update_succeeded)
}

async fn run_updater_service(
    mut stream: UpdaterRequestStream,
    sideload_request_sender: Arc<Mutex<Option<oneshot::Sender<UpdaterRequest>>>>,
) -> Result<(), Error> {
    while let Some(request) = stream.try_next().await.context("updater request stream")? {
        if sideload_request_sender.lock().take().is_none_or(|sender| sender.send(request).is_err())
        {
            log::warn!("Rejecting Updater.Update request while not waiting for sideload");
        }
    }
    Ok(())
}

async fn set_adb_system_type(
    state_controller: &fadb::StateControllerProxy,
    system_type: fadb::SystemType,
) -> Result<(), Error> {
    state_controller
        .set_system_type(system_type)
        .await
        .with_context(|| {
            format!("FIDL error calling adb StateController.SetSystemType({system_type:?})")
        })?
        .map_err(zx::Status::err_from_raw)
        .with_context(|| format!("adb failed to switch to {system_type:?}"))
}

async fn fetch_serial_number() -> Option<String> {
    let proxy = fuchsia_component::client::connect_to_protocol::<fsysinfo::SysInfoMarker>()
        .inspect_err(|e| log::warn!("Failed to connect to fuchsia.sysinfo.SysInfo: {e:?}"))
        .ok()?;
    match proxy.get_serial_number().await {
        Ok(Ok(serial)) => {
            let trimmed = serial.trim_end_matches('\0');
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Ok(Err(status)) => {
            log::warn!(
                "fuchsia.sysinfo.SysInfo/GetSerialNumber returned {:?}",
                zx::Status::try_from_raw(status)
            );
            None
        }
        Err(e) => {
            log::warn!("FIDL error calling fuchsia.sysinfo.SysInfo/GetSerialNumber: {e:?}");
            None
        }
    }
}

/// Starts `#pre_recovery` (if present in this recovery build) via its optional
/// `fuchsia.component.Binder` and waits for it to exit before touching `/block/misc` or running
/// factory reset.
///
/// `#pre_recovery` must be a lazy, run-to-exit sibling component exposing
/// `fuchsia.component.Binder` from `framework`. Because this runs before Carnelian initializes
/// display views, the recovery UI remains blank until `#pre_recovery` exits. If `#pre_recovery`
/// is absent (`NOT_FOUND` epitaph), fails to start, or exceeds `PRE_RECOVERY_TIMEOUT`, recovery
/// continues best-effort (note that dropping the binder on timeout does not stop `#pre_recovery`).
async fn wait_for_pre_recovery() {
    let proxy = match fuchsia_component::client::connect_to_protocol_at_path::<
        fcomponent::BinderMarker,
    >(PRE_RECOVERY_BINDER_PATH)
    {
        Ok(proxy) => proxy,
        Err(error) => {
            log::debug!(error:?; "pre_recovery binder unavailable; continuing");
            return;
        }
    };
    let waited = async { Some(proxy.take_event_stream().next().await) }
        .on_timeout(PRE_RECOVERY_TIMEOUT, || None)
        .await;
    match waited {
        Some(None) => {
            log::info!("pre_recovery binder closed; continuing recovery startup");
        }
        Some(Some(Err(fidl::Error::ClientChannelClosed { epitaph, .. })))
            if epitaph == zx::Status::NOT_FOUND =>
        {
            log::debug!("pre_recovery not present; continuing recovery startup");
        }
        Some(Some(Err(error))) => {
            log::warn!(error:?; "Error waiting for pre_recovery binder to close");
        }
        Some(Some(Ok(event))) => match event {},
        None => {
            log::error!("Timed out waiting for pre_recovery; continuing recovery startup");
        }
    }
}

/// Reads and clears the BCB in the /misc partition. Returns the bootloader message.
async fn process_bootloader_message() -> Result<BootloaderMessage, Error> {
    let store = bootloader::BootloaderMessageStore::new()
        .await
        .context("unable to initialize bootloader message store")?;
    // Read the message and log it.
    let message = store.read().await.context("unable to read bootloader message");
    if let Ok(ref message) = message {
        log::info!(message:?; "read bootloader message");
    }
    // Clear the message regardless of if we were able to process it or not. If we don't do this,
    // we will boot-loop back into the recovery image indefinitely.
    store.clear().await.context("unable to clear bootloader message")?;
    log::info!("cleared bootloader message in /misc");
    return message;
}

#[fuchsia::main]
fn main() -> Result<(), Error> {
    log::info!("recovery-android started.");

    let config = recovery_android_config::Config::take_from_startup_handle();
    let display_rotation = match config.display_rotation {
        0 => DisplayRotation::Deg0,
        180 => DisplayRotation::Deg180,
        // Carnelian uses an inverted z-axis for rotation
        90 => DisplayRotation::Deg270,
        270 => DisplayRotation::Deg90,
        val => {
            log::error!("Invalid display_rotation {}, defaulting to 0 degrees", val);
            DisplayRotation::Deg0
        }
    };

    App::run(Box::new(move |_| {
        Box::pin(async move {
            wait_for_pre_recovery().await;
            let bootloader_message = match process_bootloader_message().await {
                Ok(bootloader_message) => bootloader_message,
                Err(error) => {
                    log::error!(error:?; "error processing bootloader message");
                    BootloaderMessage::default()
                }
            };
            let serial_number = fetch_serial_number().await;
            let initial_mode = initial_usb_mode(&bootloader_message);
            let (usb_mode_sender, usb_mode_receiver) = mpsc::unbounded();
            let _ = usb_mode_sender.unbounded_send(initial_mode);
            let usb_switcher_task = fasync::Task::spawn(usb::run_usb_switcher(usb_mode_receiver));

            let sideload_request_sender = Arc::new(Mutex::new(None));

            let scope = vfs::execution_scope::ExecutionScope::new();
            let svc_dir = vfs::pseudo_directory! {
                UpdaterMarker::PROTOCOL_NAME => vfs::service::host({
                    let sideload_request_sender = Arc::clone(&sideload_request_sender);
                    move |stream| {
                        let sender = Arc::clone(&sideload_request_sender);
                        run_updater_service(stream, sender).unwrap_or_else(|e| {
                            log::error!("Updater service failed: {e:#}");
                        })
                    }
                })
            };
            let exposed_dir = vfs::pseudo_directory! {
                "svc" => Arc::clone(&svc_dir) as Arc<dyn vfs::directory::entry::DirectoryEntry>,
            };
            let handle = fuchsia_runtime::take_startup_handle(
                fuchsia_runtime::HandleType::DirectoryRequest.into(),
            )
            .context("taking startup handle")?;
            vfs::directory::serve_on(
                Arc::clone(&exposed_dir),
                fio::PERM_READABLE | fio::PERM_WRITABLE | fio::PERM_EXECUTABLE,
                scope.clone(),
                ServerEnd::new(handle.into()),
            );
            fasync::Task::local(async move { scope.wait().await }).detach();

            let assistant = Box::new(RecoveryAppAssistant::new(
                display_rotation,
                config.touch_screen_enabled,
                config.vertical_margin,
                sideload_request_sender,
                exposed_dir,
                svc_dir,
                Some(bootloader_message),
                serial_number,
                Rc::new(Cell::new(initial_mode)),
                usb_mode_sender,
                usb_switcher_task,
            ));
            Ok::<AppAssistantPtr, Error>(assistant)
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_build_menu_scene_truncates_logs_to_fit() {
        let mut assistant = RecoveryViewAssistant::new(
            ViewKey::default(),
            AppSender::new_for_testing_purposes_only(),
            false,
            0,
            Arc::new(Mutex::new(None)),
            vfs::pseudo_directory! {},
            vfs::pseudo_directory! {},
            None,
            None,
            Rc::new(Cell::new(usb::UsbMode::Recovery)),
            mpsc::unbounded().0,
        )
        .unwrap();
        let menu = Menu::new(menu::MAIN_MENU);
        let mut context = ViewAssistantContext::new_for_testing();
        context.size = size2(800.0, 600.0);

        for i in 0..100 {
            assistant.logs.push(format!("log line {i}"));
        }
        let mut scene = assistant.build_menu_scene(&context, &menu);
        scene.layout(context.size);
        let bounds = scene.all_facet_bounds();
        // The last three facets are `menu_end`, `log_facet`, and the `bottom_margin` spacer.
        let (menu_end, log_bounds, bottom_spacer) =
            (bounds[bounds.len() - 3], bounds[bounds.len() - 2], bounds[bounds.len() - 1]);
        assert!(log_bounds.size.height > 0.0, "expected visible log tail, got {log_bounds:?}");
        assert!(
            log_bounds.min_y() >= menu_end.max_y() + MENU_LOG_GAP,
            "log tail {log_bounds:?} overlaps menu ending at {}",
            menu_end.max_y()
        );
        let line_height = assistant.line_height(TEXT_FONT_SIZE);
        assert!(
            log_bounds.min_y() - (menu_end.max_y() + MENU_LOG_GAP) < line_height + 0.01,
            "log tail {log_bounds:?} left more than one line ({line_height}) unused below {}",
            menu_end.max_y() + MENU_LOG_GAP
        );
        assert!(
            log_bounds.max_y() <= bottom_spacer.min_y() + 0.01,
            "log tail {log_bounds:?} overflows bottom spacer {bottom_spacer:?}"
        );

        // When the viewport is too short for even one log line, the log facet stays empty.
        context.size = size2(800.0, menu_end.max_y() + MENU_LOG_GAP + LOG_BOTTOM_MARGIN);
        let mut tight_scene = assistant.build_menu_scene(&context, &menu);
        tight_scene.layout(context.size);
        let tight_bounds = tight_scene.all_facet_bounds();
        assert_eq!(tight_bounds[tight_bounds.len() - 2].size.height, 0.0);
    }
}
