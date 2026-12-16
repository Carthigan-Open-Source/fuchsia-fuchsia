// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! devscreen: a readable boot dashboard for display-only `eng` builds.
//!
//! Runs directly on the display coordinator (above virtcon's priority) and
//! shows device identity, network addresses, battery state and basic metrics,
//! with on-screen buttons for fastboot, reboot and handing the panel back to virtcon.

mod telemetry;
mod ui;

use anyhow::{Context as _, Error};
use carnelian::app::{Config, ViewCreationParameters, ViewMode};
use carnelian::drawing::load_font;
use carnelian::{
    App, AppAssistant, AppSender, Message, MessageTarget, Size, ViewAssistant,
    ViewAssistantContext, ViewAssistantPtr, ViewKey, derive_handle_message, input,
    make_app_assistant, make_message,
};
use fidl_fuchsia_feedback as ffeedback;
use fidl_fuchsia_hardware_display::COMPOSITOR_CLIENT_PRIORITY_VALUE;
use fidl_fuchsia_hardware_display_types::PowerMode;
use fidl_fuchsia_hardware_power_statecontrol as fpower;
use fidl_fuchsia_input as finput;
use fidl_fuchsia_power_system as fsystem;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use futures::channel::oneshot;
use log::{error, info, warn};
use std::path::{Path, PathBuf};
use std::time::Duration;
use telemetry::Snapshot;
use ui::{Action, Dashboard, Fonts, Params};

/// How long an armed destructive action waits for its confirmation tap.
const CONFIRM_WINDOW: Duration = Duration::from_secs(4);

/// How long a result message ("Saved …") stays on the status line.
const STATUS_WINDOW: Duration = Duration::from_secs(30);

/// Where snapshots are saved. Retrieve with
/// `ffx component storage copy /core/devscreen::/snapshot-<uptime>.zip .`.
const SNAPSHOT_DIR: &str = "/data";
const SNAPSHOT_PREFIX: &str = "snapshot-";
/// Oldest snapshots are deleted beyond this many.
const SNAPSHOTS_KEPT: usize = 5;
/// Per-data-source budget handed to feedback; a full snapshot takes a
/// multiple of this in the worst case.
const SNAPSHOT_COLLECTION_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(20);

/// Messages delivered to the view.
pub enum DevscreenMessage {
    Snapshot(Box<Snapshot>),
    BeforeSuspend(std::sync::Mutex<Option<futures::channel::oneshot::Sender<()>>>),
    AfterResume,
    /// The confirmation window for an armed action elapsed.
    Disarm,
    /// Result of an action that was executed. `Ok(Some(text))` leaves a
    /// transient message on the status line.
    ActionFinished(Action, Result<Option<String>, String>),
    /// The transient status message expired.
    ClearStatus,
    /// Result of a display power mode transition requested via the power button.
    DisplayPowerModeChanged {
        power_mode: PowerMode,
        result: Result<(), zx::Status>,
    },
}

trait ViewHost: Clone + 'static {
    fn queue_message(&self, target: MessageTarget, message: Message);
    fn request_render(&self, target: ViewKey);
    fn set_display_power_mode(
        &self,
        target: ViewKey,
        power_mode: PowerMode,
    ) -> oneshot::Receiver<Result<(), zx::Status>>;
    fn spawn_poller(&self, view_key: ViewKey, snapshot: Snapshot) -> fasync::Task<()>;
}

impl ViewHost for AppSender {
    fn queue_message(&self, target: MessageTarget, message: Message) {
        AppSender::queue_message(self, target, message);
    }

    fn request_render(&self, target: ViewKey) {
        AppSender::request_render(self, target);
    }

    fn set_display_power_mode(
        &self,
        target: ViewKey,
        power_mode: PowerMode,
    ) -> oneshot::Receiver<Result<(), zx::Status>> {
        AppSender::set_display_power_mode(self, target, power_mode)
    }

    fn spawn_poller(&self, view_key: ViewKey, snapshot: Snapshot) -> fasync::Task<()> {
        fasync::Task::local(telemetry::run(self.clone(), view_key, snapshot))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DisplayPowerState {
    On,
    Off,
    Transitioning { confirmed_on: bool, target_on: bool },
}

#[derive(Debug, PartialEq, Eq)]
struct ScreenState {
    owned: bool,
    suspended: bool,
    power: DisplayPowerState,
}

impl ScreenState {
    fn new() -> Self {
        Self { owned: true, suspended: false, power: DisplayPowerState::On }
    }

    fn is_active(&self) -> bool {
        self.owned && !self.suspended && matches!(self.power, DisplayPowerState::On)
    }

    fn handle_consumer_control_event(
        &mut self,
        event: &input::consumer_control::Event,
    ) -> Option<PowerMode> {
        // Ignore events when unowned. While `suspended` is true, only allow
        // presses that wake toward `PowerMode::On` (on wake-from-suspend the
        // input report can arrive slightly before `AfterResume`).
        if !self.owned
            || event.button != finput::ConsumerControlButton::Power
            || event.phase != input::consumer_control::Phase::Down
        {
            return None;
        }

        match self.power {
            DisplayPowerState::On => {
                if self.suspended {
                    return None;
                }
                self.power =
                    DisplayPowerState::Transitioning { confirmed_on: true, target_on: false };
                Some(PowerMode::Off)
            }
            DisplayPowerState::Off => {
                self.power =
                    DisplayPowerState::Transitioning { confirmed_on: false, target_on: true };
                Some(PowerMode::On)
            }
            DisplayPowerState::Transitioning { confirmed_on, target_on } => {
                if self.suspended && target_on {
                    return None;
                }
                self.power =
                    DisplayPowerState::Transitioning { confirmed_on, target_on: !target_on };
                None
            }
        }
    }

    fn handle_power_mode_changed(
        &mut self,
        power_mode: PowerMode,
        result: Result<(), zx::Status>,
    ) -> Option<PowerMode> {
        let DisplayPowerState::Transitioning { confirmed_on, target_on } = self.power else {
            return None;
        };
        if result.is_ok() {
            let new_confirmed_on = power_mode != PowerMode::Off;
            if self.owned && new_confirmed_on != target_on {
                self.power =
                    DisplayPowerState::Transitioning { confirmed_on: new_confirmed_on, target_on };
                return Some(if target_on { PowerMode::On } else { PowerMode::Off });
            }
            self.power =
                if new_confirmed_on { DisplayPowerState::On } else { DisplayPowerState::Off };
        } else {
            self.power = if confirmed_on { DisplayPowerState::On } else { DisplayPowerState::Off };
        }
        None
    }
}

#[derive(Default)]
struct DevscreenAppAssistant;

impl AppAssistant for DevscreenAppAssistant {
    fn setup(&mut self) -> Result<(), Error> {
        Ok(())
    }

    fn create_view_assistant_with_parameters(
        &mut self,
        params: ViewCreationParameters,
    ) -> Result<ViewAssistantPtr, Error> {
        Ok(Box::new(DevscreenViewAssistant::new(params.app_sender, params.view_key)?))
    }

    fn filter_config(&mut self, config: &mut Config) {
        // Never fall back to Flatland; this app only makes sense on the bare
        // display coordinator, and `Direct` keeps watching for the display to
        // appear during boot instead of timing out.
        config.view_mode = ViewMode::Direct;
        // Connect above virtcon (`VIRTCON_CLIENT_PRIORITY_VALUE` = 100) using
        // the platform `COMPOSITOR_CLIENT_PRIORITY_VALUE` (200).
        config.client_priority = Some(COMPOSITOR_CLIENT_PRIORITY_VALUE);
        config.keyboard_autorepeat = false;
    }
}

struct DevscreenViewAssistant<H: ViewHost = AppSender> {
    host: H,
    view_key: ViewKey,
    screen: ScreenState,
    fonts: Fonts,
    snapshot: Snapshot,
    dashboard: Option<Dashboard>,
    /// Button hit-rects for the current size. Kept separately from
    /// `dashboard` so hit-testing keeps working while the scene is being
    /// rebuilt (`invalidate()` drops `dashboard` until the next render).
    buttons: Vec<ui::Button>,
    size: Size,
    armed: Option<Action>,
    /// Button under the finger when the current touch started.
    target: Option<Action>,
    /// Button currently highlighted.
    pressed: Option<Action>,
    tracking_pointer: Option<input::pointer::PointerId>,
    status: Option<String>,
    /// A snapshot collection is running; the button is disabled meanwhile.
    snapshot_busy: bool,
    // Held, not detached: dropping the view cancels them.
    poller: Option<fasync::Task<()>>,
    // At most one display power-mode request is in flight at a time.
    power_mode_task: Option<fasync::Task<()>>,
    disarm_timer: Option<fasync::Task<()>>,
    status_timer: Option<fasync::Task<()>>,
    snapshot_task: Option<fasync::Task<()>>,
    action_task: Option<fasync::Task<()>>,
    _suspend_blocker: fasync::Task<()>,
}

impl DevscreenViewAssistant {
    fn new(app_sender: AppSender, view_key: ViewKey) -> Result<Self, Error> {
        let suspend_blocker =
            if let Ok(governor) = connect_to_protocol::<fsystem::ActivityGovernorMarker>() {
                let (client, stream) =
                    fidl::endpoints::create_request_stream::<fsystem::SuspendBlockerMarker>();
                let sender = app_sender.clone();
                fasync::Task::local(async move {
                    match governor
                        .register_suspend_blocker(
                            fsystem::ActivityGovernorRegisterSuspendBlockerRequest {
                                name: Some("devscreen".to_string()),
                                suspend_blocker: Some(client),
                                ..Default::default()
                            },
                        )
                        .await
                    {
                        Ok(Ok(token)) => drop(token),
                        Ok(Err(e)) => {
                            warn!("register_suspend_blocker failed: {:?}", e);
                            return;
                        }
                        Err(e) => {
                            warn!("FIDL error registering suspend blocker: {:?}", e);
                            return;
                        }
                    }
                    drop(governor);
                    let mut stream = stream;
                    while let Ok(Some(req)) = futures::TryStreamExt::try_next(&mut stream).await {
                        match req {
                            fsystem::SuspendBlockerRequest::BeforeSuspend { responder } => {
                                let (tx, rx) = oneshot::channel();
                                sender.queue_message(
                                    MessageTarget::View(view_key),
                                    make_message(DevscreenMessage::BeforeSuspend(
                                        std::sync::Mutex::new(Some(tx)),
                                    )),
                                );
                                let _ = rx.await;
                                let _ = responder.send();
                            }
                            fsystem::SuspendBlockerRequest::AfterResume { responder } => {
                                sender.queue_message(
                                    MessageTarget::View(view_key),
                                    make_message(DevscreenMessage::AfterResume),
                                );
                                let _ = responder.send();
                            }
                            fsystem::SuspendBlockerRequest::_UnknownMethod { .. } => {}
                        }
                    }
                })
            } else {
                fasync::Task::local(async {})
            };
        Self::with_host(app_sender, view_key, suspend_blocker)
    }
}

impl<H: ViewHost> DevscreenViewAssistant<H> {
    fn with_host(
        host: H,
        view_key: ViewKey,
        suspend_blocker: fasync::Task<()>,
    ) -> Result<Self, Error> {
        let regular = load_font(PathBuf::from("/pkg/data/fonts/RobotoSlab-Regular.ttf"))
            .context("loading RobotoSlab")?;
        let mono = load_font(PathBuf::from("/pkg/data/fonts/RobotoMono-Regular.ttf"))
            .context("loading RobotoMono")?;
        let snapshot = Snapshot::default();
        let poller = host.spawn_poller(view_key, snapshot.clone());
        Ok(Self {
            host,
            view_key,
            screen: ScreenState::new(),
            fonts: Fonts { regular, mono },
            snapshot,
            dashboard: None,
            buttons: Vec::new(),
            size: Size::zero(),
            armed: None,
            target: None,
            pressed: None,
            tracking_pointer: None,
            status: None,
            snapshot_busy: false,
            poller: Some(poller),
            power_mode_task: None,
            disarm_timer: None,
            status_timer: None,
            snapshot_task: None,
            action_task: None,
            _suspend_blocker: suspend_blocker,
        })
    }

    fn invalidate(&mut self) {
        self.dashboard = None;
        if self.screen.is_active() {
            self.host.request_render(self.view_key);
        }
    }

    fn sync_activity(&mut self) {
        if self.screen.is_active() {
            let host = &self.host;
            let view_key = self.view_key;
            let snapshot = &self.snapshot;
            self.poller.get_or_insert_with(|| host.spawn_poller(view_key, snapshot.clone()));
            self.invalidate();
        } else {
            self.poller = None;
            self.tracking_pointer = None;
            self.target = None;
            self.pressed = None;
            self.armed = None;
            self.disarm_timer = None;
            self.dashboard = None;
        }
    }

    fn apply_display_power_mode(&mut self, power_mode: PowerMode) {
        info!("requesting display power mode: {power_mode:?}");
        self.sync_activity();
        let response = self.host.set_display_power_mode(self.view_key, power_mode);
        let host = self.host.clone();
        let view_key = self.view_key;
        self.power_mode_task = Some(fasync::Task::local(async move {
            let Ok(result) = response.await else {
                return;
            };
            host.queue_message(
                MessageTarget::View(view_key),
                make_message(DevscreenMessage::DisplayPowerModeChanged { power_mode, result }),
            );
        }));
    }

    fn ensure_dashboard(&mut self, size: Size) {
        if self.dashboard.is_none() || self.size != size {
            self.size = size;
            let dashboard = ui::build(Params {
                size,
                snapshot: &self.snapshot,
                fonts: &self.fonts,
                armed: self.armed,
                pressed: self.pressed,
                snapshot_busy: self.snapshot_busy,
                status: self.status.as_deref(),
            });
            self.buttons = dashboard.buttons.clone();
            self.dashboard = Some(dashboard);
        }
    }

    /// Button containing `location`, grown by `slop` pixels on every side.
    fn button_at(&self, location: &carnelian::IntPoint, slop: f32) -> Option<Action> {
        let point = location.to_f32();
        self.buttons.iter().find(|b| b.rect.inflate(slop, slop).contains(point)).map(|b| b.action)
    }

    /// Queues `message` to this view after `delay`.
    fn delayed(
        &self,
        delay: Duration,
        message: impl FnOnce() -> DevscreenMessage + 'static,
    ) -> fasync::Task<()> {
        let host = self.host.clone();
        let view_key = self.view_key;
        fasync::Task::local(async move {
            fasync::Timer::new(delay).await;
            host.queue_message(MessageTarget::View(view_key), make_message(message()));
        })
    }

    fn handle_devscreen_message(&mut self, message: &DevscreenMessage) {
        match message {
            DevscreenMessage::BeforeSuspend(tx) => {
                self.screen.suspended = true;
                self.sync_activity();
                if let Ok(mut tx_guard) = tx.lock() {
                    if let Some(tx) = tx_guard.take() {
                        let _ = tx.send(());
                    }
                }
            }
            DevscreenMessage::AfterResume => {
                self.screen.suspended = false;
                self.sync_activity();
            }
            DevscreenMessage::DisplayPowerModeChanged { power_mode, result } => {
                self.power_mode_task = None;
                if let Err(status) = result {
                    warn!("failed to set display power mode {power_mode:?}: {status}");
                }
                if let Some(next_mode) = self.screen.handle_power_mode_changed(*power_mode, *result)
                {
                    self.apply_display_power_mode(next_mode);
                } else {
                    self.sync_activity();
                }
            }
            DevscreenMessage::Snapshot(snapshot) => {
                self.snapshot = (**snapshot).clone();
                // Don't rebuild under a finger; the next snapshot will catch up.
                if self.tracking_pointer.is_none() {
                    self.invalidate();
                }
            }
            DevscreenMessage::Disarm => {
                if self.pressed.is_some() && self.pressed == self.armed {
                    // Don't disarm underneath a finger that is actively pressing CONFIRM.
                    self.disarm_timer =
                        Some(self.delayed(CONFIRM_WINDOW, || DevscreenMessage::Disarm));
                } else if self.armed.take().is_some() {
                    self.invalidate();
                }
            }
            DevscreenMessage::ActionFinished(action, result) => {
                if *action == Action::Snapshot {
                    self.snapshot_busy = false;
                    self.snapshot_task = None;
                } else {
                    self.action_task = None;
                }
                self.status = match result {
                    Ok(message) => message.clone(),
                    Err(e) => Some(format!("Failed: {e}")),
                };
                self.status_timer = self
                    .status
                    .is_some()
                    .then(|| self.delayed(STATUS_WINDOW, || DevscreenMessage::ClearStatus));
                self.invalidate();
            }
            DevscreenMessage::ClearStatus => {
                self.status = None;
                self.status_timer = None;
                self.invalidate();
            }
        }
    }

    fn tapped(&mut self, action: Action) {
        info!("tapped {action:?} (armed: {:?})", self.armed);
        if action.needs_confirmation() && self.armed != Some(action) {
            self.armed = Some(action);
            self.disarm_timer = Some(self.delayed(CONFIRM_WINDOW, || DevscreenMessage::Disarm));
            return;
        }
        self.armed = None;
        self.disarm_timer = None;
        self.execute(action);
    }

    fn execute(&mut self, action: Action) {
        match action {
            Action::ExitToVirtcon => {
                // Dropping the display coordinator connection hands the panel
                // back to virtcon. Re-launch with
                // `ffx component start /core/devscreen`.
                info!("exiting; handing the panel back to virtcon");
                std::process::exit(0);
            }
            Action::Snapshot if self.snapshot_busy => {}
            Action::Snapshot | Action::Fastboot | Action::Reboot => {
                self.status = Some(match action {
                    Action::Snapshot => "Collecting snapshot… (can take a minute)".to_string(),
                    Action::Fastboot => "Rebooting to bootloader…".to_string(),
                    _ => "Rebooting…".to_string(),
                });
                self.status_timer = None;
                let host = self.host.clone();
                let view_key = self.view_key;
                let task = fasync::Task::local(async move {
                    let result = perform(action).await.map_err(|e| format!("{e:#}"));
                    if let Err(e) = &result {
                        error!("{action:?} failed: {e}");
                    }
                    host.queue_message(
                        MessageTarget::View(view_key),
                        make_message(DevscreenMessage::ActionFinished(action, result)),
                    );
                });
                if action == Action::Snapshot {
                    self.snapshot_busy = true;
                    self.snapshot_task = Some(task);
                } else {
                    self.action_task = Some(task);
                }
            }
        }
    }
}

async fn perform(action: Action) -> Result<Option<String>, Error> {
    if action == Action::Snapshot {
        return save_snapshot().await.map(Some);
    }
    let admin = connect_to_protocol::<fpower::AdminMarker>()
        .context("connecting to fuchsia.hardware.power.statecontrol.Admin")?;
    let result = match action {
        Action::Fastboot => admin.reboot_to_bootloader().await.context("RebootToBootloader")?,
        Action::Reboot => admin
            .perform_reboot(&fpower::RebootOptions {
                reasons: Some(vec![fpower::RebootReason2::UserRequest]),
                ..Default::default()
            })
            .await
            .context("PerformReboot")?,
        Action::Snapshot | Action::ExitToVirtcon => Ok(()),
    };
    result
        .map(|()| None)
        .map_err(|status| anyhow::anyhow!("{:?}", zx::Status::err_from_raw(status)))
}

/// Asks feedback for a snapshot and stores the archive under [`SNAPSHOT_DIR`].
/// Returns the status-line message.
async fn save_snapshot() -> Result<String, Error> {
    let provider = connect_to_protocol::<ffeedback::DataProviderMarker>()
        .context("connecting to fuchsia.feedback.DataProvider")?;
    let params = ffeedback::GetSnapshotParameters {
        collection_timeout_per_data: Some(SNAPSHOT_COLLECTION_TIMEOUT.into_nanos()),
        ..Default::default()
    };
    let snapshot = provider.get_snapshot(params).await.context("GetSnapshot")?;
    let archive = snapshot.archive.context("snapshot has no archive (feedback unavailable?)")?;
    let size = archive.value.size as usize;

    let uptime_s = zx::MonotonicInstant::get().into_nanos() / 1_000_000_000;
    let path = Path::new(SNAPSHOT_DIR).join(format!("{SNAPSHOT_PREFIX}{uptime_s}.zip"));
    {
        use std::io::Write as _;
        let mut file = std::fs::File::create(&path)
            .with_context(|| format!("creating {} (is storage routed?)", path.display()))?;
        let mut buffer = vec![0u8; 1 << 20];
        let mut offset = 0usize;
        while offset < size {
            let chunk = buffer.len().min(size - offset);
            archive.value.vmo.read(&mut buffer[..chunk], offset as u64).context("reading VMO")?;
            file.write_all(&buffer[..chunk]).context("writing archive")?;
            offset += chunk;
        }
    }
    prune_snapshots(&path);
    info!("saved snapshot {} ({} bytes)", path.display(), size);
    Ok(format!(
        "Saved {} ({:.1} MB) · ffx component storage copy /core/devscreen::{} .",
        path.display(),
        size as f64 / 1e6,
        path.strip_prefix(SNAPSHOT_DIR).map(|p| format!("/{}", p.display())).unwrap_or_default()
    ))
}

/// Keeps only the newest [`SNAPSHOTS_KEPT`] archives; `latest` is never
/// removed (the clock may run backwards across boots on devices without an
/// RTC, so modification time alone is not trustworthy).
fn prune_snapshots(latest: &Path) {
    let Ok(entries) = std::fs::read_dir(SNAPSHOT_DIR) else { return };
    let mut archives: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(SNAPSHOT_PREFIX) && n.ends_with(".zip"))
        })
        .filter(|p| p != latest)
        .collect();
    // Uptime in the name restarts every boot, so order by modification time.
    archives.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    while archives.len() + 1 > SNAPSHOTS_KEPT {
        let old = archives.remove(0);
        if let Err(e) = std::fs::remove_file(&old) {
            warn!("could not remove {}: {e}", old.display());
        }
    }
}

impl<H: ViewHost> ViewAssistant for DevscreenViewAssistant<H> {
    fn resize(&mut self, new_size: &Size) -> Result<(), Error> {
        self.ensure_dashboard(*new_size);
        Ok(())
    }

    fn get_scene(&mut self, target_size: Size) -> Option<&mut carnelian::scene::scene::Scene> {
        self.ensure_dashboard(target_size);
        self.dashboard.as_mut().map(|d| &mut d.scene)
    }

    derive_handle_message!(DevscreenMessage => handle_devscreen_message);

    fn handle_pointer_event(
        &mut self,
        _context: &mut ViewAssistantContext,
        _event: &input::Event,
        pointer_event: &input::pointer::Event,
    ) -> Result<(), Error> {
        if !self.screen.is_active() {
            return Ok(());
        }
        let is_tracked = self.tracking_pointer.as_ref() == Some(&pointer_event.pointer_id);
        // Once a tap has started, be forgiving about the finger wandering a
        // little past the button edge.
        let move_slop = (self.size.width.min(self.size.height) * 0.04).max(24.0);
        match &pointer_event.phase {
            input::pointer::Phase::Down(location) => {
                if self.tracking_pointer.is_none() {
                    if let Some(action) = self.button_at(location, 0.0) {
                        self.tracking_pointer = Some(pointer_event.pointer_id.clone());
                        self.target = Some(action);
                        self.pressed = Some(action);
                        self.invalidate();
                    } else {
                        // Useful when diagnosing touch/display coordinate
                        // mismatches (rotation, scaling).
                        info!(
                            "touch down at ({}, {}) hit no button (view {}x{})",
                            location.x, location.y, self.size.width, self.size.height
                        );
                    }
                }
            }
            input::pointer::Phase::Moved(location) if is_tracked => {
                // Highlight only while the finger is still over the button it
                // started on; sliding clearly off cancels the tap.
                let inside = self.button_at(location, move_slop) == self.target;
                let pressed = if inside { self.target } else { None };
                if pressed != self.pressed {
                    self.pressed = pressed;
                    self.invalidate();
                }
            }
            input::pointer::Phase::Up if is_tracked => {
                self.tracking_pointer = None;
                self.target = None;
                if let Some(action) = self.pressed.take() {
                    self.tapped(action);
                }
                self.invalidate();
            }
            input::pointer::Phase::Remove | input::pointer::Phase::Cancel if is_tracked => {
                self.tracking_pointer = None;
                self.target = None;
                self.pressed = None;
                self.invalidate();
            }
            _ => {}
        }
        self.host.request_render(self.view_key);
        Ok(())
    }

    fn handle_consumer_control_event(
        &mut self,
        _context: &mut ViewAssistantContext,
        _event: &input::Event,
        consumer_control_event: &input::consumer_control::Event,
    ) -> Result<(), Error> {
        if let Some(power_mode) = self.screen.handle_consumer_control_event(consumer_control_event)
        {
            self.apply_display_power_mode(power_mode);
        }
        Ok(())
    }

    fn ownership_changed(&mut self, owned: bool) -> Result<(), Error> {
        info!("display ownership: {owned}");
        self.screen.owned = owned;
        if !owned {
            warn!("lost display ownership (another primary client connected)");
        }
        self.sync_activity();
        Ok(())
    }
}

#[fuchsia::main(logging_tags = ["devscreen"])]
fn main() -> Result<(), Error> {
    info!("devscreen starting");
    App::run(make_app_assistant::<DevscreenAppAssistant>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    const TEST_VIEW_KEY: ViewKey = ViewKey(7);

    #[derive(Default)]
    struct FakeViewHostState {
        queued_messages: VecDeque<(MessageTarget, Message)>,
        render_requests: usize,
        power_mode_requests: VecDeque<(PowerMode, oneshot::Sender<Result<(), zx::Status>>)>,
        poller_spawns: usize,
        active_pollers: usize,
    }

    struct ActivePollerGuard(Rc<RefCell<FakeViewHostState>>);

    impl Drop for ActivePollerGuard {
        fn drop(&mut self) {
            self.0.borrow_mut().active_pollers -= 1;
        }
    }

    #[derive(Clone, Default)]
    struct FakeViewHost {
        state: Rc<RefCell<FakeViewHostState>>,
    }

    impl ViewHost for FakeViewHost {
        fn queue_message(&self, target: MessageTarget, message: Message) {
            self.state.borrow_mut().queued_messages.push_back((target, message));
        }

        fn request_render(&self, _target: ViewKey) {
            self.state.borrow_mut().render_requests += 1;
        }

        fn set_display_power_mode(
            &self,
            _target: ViewKey,
            power_mode: PowerMode,
        ) -> oneshot::Receiver<Result<(), zx::Status>> {
            let (tx, rx) = oneshot::channel();
            self.state.borrow_mut().power_mode_requests.push_back((power_mode, tx));
            rx
        }

        fn spawn_poller(&self, _view_key: ViewKey, _snapshot: Snapshot) -> fasync::Task<()> {
            {
                let mut state = self.state.borrow_mut();
                state.poller_spawns += 1;
                state.active_pollers += 1;
            }
            let guard = ActivePollerGuard(self.state.clone());
            fasync::Task::local(async move {
                let _guard = guard;
                futures::future::pending::<()>().await;
            })
        }
    }

    fn consumer_control_event(
        button: finput::ConsumerControlButton,
        phase: input::consumer_control::Phase,
    ) -> input::consumer_control::Event {
        input::consumer_control::Event { button, phase }
    }

    fn power_down() -> input::consumer_control::Event {
        consumer_control_event(
            finput::ConsumerControlButton::Power,
            input::consumer_control::Phase::Down,
        )
    }

    fn power_up() -> input::consumer_control::Event {
        consumer_control_event(
            finput::ConsumerControlButton::Power,
            input::consumer_control::Phase::Up,
        )
    }

    fn dummy_input_event() -> input::Event {
        input::Event {
            event_time: 0,
            device_id: input::DeviceId::default(),
            event_type: input::EventType::ConsumerControl(power_down()),
        }
    }

    fn make_test_view() -> (DevscreenViewAssistant<FakeViewHost>, FakeViewHost) {
        let host = FakeViewHost::default();
        let view = DevscreenViewAssistant::with_host(
            host.clone(),
            TEST_VIEW_KEY,
            fasync::Task::local(async {}),
        )
        .expect("build DevscreenViewAssistant with bundled fonts");
        (view, host)
    }

    #[fuchsia::test]
    fn power_button_toggles_display_off_and_on() {
        let mut screen = ScreenState::new();
        assert!(screen.is_active());

        // Release and non-power buttons are ignored.
        assert_eq!(screen.handle_consumer_control_event(&power_up()), None);
        assert_eq!(
            screen.handle_consumer_control_event(&consumer_control_event(
                finput::ConsumerControlButton::VolumeUp,
                input::consumer_control::Phase::Down,
            )),
            None
        );
        assert_eq!(
            screen.handle_consumer_control_event(&consumer_control_event(
                finput::ConsumerControlButton::VolumeDown,
                input::consumer_control::Phase::Down,
            )),
            None
        );
        assert!(screen.is_active());

        // Power down starts transitioning off and immediately marks the screen inactive.
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert_eq!(
            screen.power,
            DisplayPowerState::Transitioning { confirmed_on: true, target_on: false }
        );
        assert!(!screen.is_active());
        assert_eq!(screen.handle_consumer_control_event(&power_up()), None);

        assert_eq!(screen.handle_power_mode_changed(PowerMode::Off, Ok(())), None);
        assert_eq!(screen.power, DisplayPowerState::Off);
        assert!(!screen.is_active());

        // Second power down transitions back on, remaining inactive until confirmed.
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::On));
        assert_eq!(
            screen.power,
            DisplayPowerState::Transitioning { confirmed_on: false, target_on: true }
        );
        assert!(!screen.is_active());

        assert_eq!(screen.handle_power_mode_changed(PowerMode::On, Ok(())), None);
        assert_eq!(screen.power, DisplayPowerState::On);
        assert!(screen.is_active());
    }

    #[fuchsia::test]
    fn power_mode_failures_revert_to_confirmed_state() {
        let mut screen = ScreenState::new();

        // Failing to turn off reverts to On and restores activity.
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert!(!screen.is_active());
        assert_eq!(
            screen.handle_power_mode_changed(PowerMode::Off, Err(zx::Status::NOT_SUPPORTED)),
            None
        );
        assert_eq!(screen.power, DisplayPowerState::On);
        assert!(screen.is_active());

        // Turn off successfully, then fail turning back on: reverts to Off.
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert_eq!(screen.handle_power_mode_changed(PowerMode::Off, Ok(())), None);
        assert_eq!(screen.power, DisplayPowerState::Off);

        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::On));
        assert!(!screen.is_active());
        assert_eq!(
            screen.handle_power_mode_changed(PowerMode::On, Err(zx::Status::NOT_CONNECTED)),
            None
        );
        assert_eq!(screen.power, DisplayPowerState::Off);
        assert!(!screen.is_active());
    }

    #[fuchsia::test]
    fn rapid_presses_coalesce_to_single_in_flight_transition() {
        // Double press: Off succeeds -> follow-up On succeeds or fails.
        for (label, on_result, expected_power, expected_active) in [
            ("follow-up on succeeds", Ok(()), DisplayPowerState::On, true),
            ("follow-up on fails", Err(zx::Status::INTERNAL), DisplayPowerState::Off, false),
        ] {
            let mut screen = ScreenState::new();
            assert_eq!(
                screen.handle_consumer_control_event(&power_down()),
                Some(PowerMode::Off),
                "{label}"
            );
            assert_eq!(screen.handle_consumer_control_event(&power_down()), None, "{label}");
            assert_eq!(
                screen.power,
                DisplayPowerState::Transitioning { confirmed_on: true, target_on: true },
                "{label}"
            );
            assert!(!screen.is_active(), "{label}");

            // Off succeeds: emits the coalesced follow-up On request.
            assert_eq!(
                screen.handle_power_mode_changed(PowerMode::Off, Ok(())),
                Some(PowerMode::On),
                "{label}"
            );
            assert_eq!(
                screen.power,
                DisplayPowerState::Transitioning { confirmed_on: false, target_on: true },
                "{label}"
            );
            assert!(!screen.is_active(), "{label}");

            assert_eq!(screen.handle_power_mode_changed(PowerMode::On, on_result), None, "{label}");
            assert_eq!(screen.power, expected_power, "{label}");
            assert_eq!(screen.is_active(), expected_active, "{label}");
        }

        // Double press when Off fails: settles straight to On without emitting a follow-up.
        let mut screen = ScreenState::new();
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert_eq!(screen.handle_consumer_control_event(&power_down()), None);
        assert_eq!(
            screen.power,
            DisplayPowerState::Transitioning { confirmed_on: true, target_on: true }
        );
        assert_eq!(
            screen.handle_power_mode_changed(PowerMode::Off, Err(zx::Status::NOT_SUPPORTED)),
            None
        );
        assert_eq!(screen.power, DisplayPowerState::On);
        assert!(screen.is_active());

        // Triple press (Off, On, Off): target matches Off, so Off success settles with no follow-up.
        let mut screen = ScreenState::new();
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert_eq!(screen.handle_consumer_control_event(&power_down()), None);
        assert_eq!(screen.handle_consumer_control_event(&power_down()), None);
        assert_eq!(
            screen.power,
            DisplayPowerState::Transitioning { confirmed_on: true, target_on: false }
        );
        assert_eq!(screen.handle_power_mode_changed(PowerMode::Off, Ok(())), None);
        assert_eq!(screen.power, DisplayPowerState::Off);
        assert!(!screen.is_active());
    }

    #[fuchsia::test]
    fn handle_power_mode_changed_is_noop_when_settled() {
        let mut screen = ScreenState::new();
        assert_eq!(screen.handle_power_mode_changed(PowerMode::Off, Ok(())), None);
        assert_eq!(screen.power, DisplayPowerState::On);
        assert!(screen.is_active());

        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert_eq!(screen.handle_power_mode_changed(PowerMode::Off, Ok(())), None);
        assert_eq!(screen.power, DisplayPowerState::Off);

        assert_eq!(screen.handle_power_mode_changed(PowerMode::On, Ok(())), None);
        assert_eq!(screen.power, DisplayPowerState::Off);
        assert!(!screen.is_active());
    }

    #[fuchsia::test]
    fn suspend_and_resume_preserve_power_state() {
        // Suspend/resume while screen is On restores activity.
        let mut screen = ScreenState::new();
        screen.suspended = true;
        assert!(!screen.is_active());
        screen.suspended = false;
        assert!(screen.is_active());

        // Suspend/resume while screen is Off keeps it inactive.
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert_eq!(screen.handle_power_mode_changed(PowerMode::Off, Ok(())), None);
        assert!(!screen.is_active());

        screen.suspended = true;
        assert!(!screen.is_active());
        screen.suspended = false;
        assert_eq!(screen.power, DisplayPowerState::Off);
        assert!(!screen.is_active());
    }

    #[fuchsia::test]
    fn suspended_power_button_only_wakes_toward_on() {
        // Suspended while On: power press is ignored (never turns screen Off while suspended).
        let mut screen = ScreenState::new();
        screen.suspended = true;
        assert_eq!(screen.handle_consumer_control_event(&power_down()), None);
        assert_eq!(screen.power, DisplayPowerState::On);

        // Suspended while Off: power press wakes toward On; a second press while still
        // suspended and targeting On is ignored.
        let mut screen = ScreenState::new();
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert_eq!(screen.handle_power_mode_changed(PowerMode::Off, Ok(())), None);
        screen.suspended = true;
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::On));
        assert_eq!(
            screen.power,
            DisplayPowerState::Transitioning { confirmed_on: false, target_on: true }
        );
        assert_eq!(screen.handle_consumer_control_event(&power_down()), None);
        assert_eq!(
            screen.power,
            DisplayPowerState::Transitioning { confirmed_on: false, target_on: true }
        );

        // Suspended while Transitioning toward Off: power press flips target back to On.
        let mut screen = ScreenState::new();
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        screen.suspended = true;
        assert_eq!(screen.handle_consumer_control_event(&power_down()), None);
        assert_eq!(
            screen.power,
            DisplayPowerState::Transitioning { confirmed_on: true, target_on: true }
        );
    }

    #[fuchsia::test]
    fn power_button_wake_race_with_resume_completes_in_either_order() {
        // Order 1: power mode On completes before AfterResume.
        let mut screen = ScreenState::new();
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert_eq!(screen.handle_power_mode_changed(PowerMode::Off, Ok(())), None);
        screen.suspended = true;

        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::On));
        assert!(!screen.is_active());

        assert_eq!(screen.handle_power_mode_changed(PowerMode::On, Ok(())), None);
        assert_eq!(screen.power, DisplayPowerState::On);
        assert!(!screen.is_active());

        screen.suspended = false;
        assert!(screen.is_active());

        // Order 2: AfterResume arrives before power mode On completes.
        let mut screen = ScreenState::new();
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert_eq!(screen.handle_power_mode_changed(PowerMode::Off, Ok(())), None);
        screen.suspended = true;

        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::On));
        assert!(!screen.is_active());

        screen.suspended = false;
        assert!(!screen.is_active());

        assert_eq!(screen.handle_power_mode_changed(PowerMode::On, Ok(())), None);
        assert_eq!(screen.power, DisplayPowerState::On);
        assert!(screen.is_active());
    }

    #[fuchsia::test]
    fn unowned_ignores_power_button_and_suppresses_follow_up() {
        let mut screen = ScreenState::new();
        screen.owned = false;
        assert!(!screen.is_active());
        assert_eq!(screen.handle_consumer_control_event(&power_down()), None);
        assert_eq!(screen.power, DisplayPowerState::On);
        assert!(!screen.is_active());

        // Ownership lost while Transitioning with a pending flip: further presses ignored,
        // and completion settles without emitting a follow-up request.
        let mut screen = ScreenState::new();
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        assert_eq!(screen.handle_consumer_control_event(&power_down()), None);
        screen.owned = false;
        assert_eq!(screen.handle_consumer_control_event(&power_down()), None);
        assert_eq!(screen.handle_power_mode_changed(PowerMode::Off, Ok(())), None);
        assert_eq!(screen.power, DisplayPowerState::Off);
        assert!(!screen.is_active());

        // Ownership lost while Transitioning and coordinator fails with NOT_CONNECTED.
        let mut screen = ScreenState::new();
        assert_eq!(screen.handle_consumer_control_event(&power_down()), Some(PowerMode::Off));
        screen.owned = false;
        assert_eq!(
            screen.handle_power_mode_changed(PowerMode::Off, Err(zx::Status::NOT_CONNECTED)),
            None
        );
        assert_eq!(screen.power, DisplayPowerState::On);
        assert!(!screen.is_active());
    }

    #[fuchsia::test]
    fn view_assistant_sync_activity_clears_and_restarts_state() {
        let mut exec = fasync::TestExecutor::new();
        let (mut view, host) = make_test_view();
        assert_eq!(host.state.borrow().poller_spawns, 1);
        assert_eq!(host.state.borrow().active_pollers, 1);

        // Calling sync_activity() while already active does not double-spawn the poller.
        view.sync_activity();
        assert_eq!(host.state.borrow().poller_spawns, 1);
        assert_eq!(host.state.borrow().active_pollers, 1);

        let populate_interaction_state = |view: &mut DevscreenViewAssistant<FakeViewHost>| {
            view.ensure_dashboard(Size::new(800.0, 1200.0));
            view.tracking_pointer =
                Some(input::pointer::PointerId::Contact(input::touch::ContactId(1)));
            view.target = Some(Action::Reboot);
            view.pressed = Some(Action::Reboot);
            view.armed = Some(Action::Reboot);
            view.disarm_timer = Some(fasync::Task::local(async {}));
        };
        let assert_interaction_cleared = |view: &DevscreenViewAssistant<FakeViewHost>| {
            assert!(view.poller.is_none());
            assert!(view.tracking_pointer.is_none());
            assert!(view.target.is_none());
            assert!(view.pressed.is_none());
            assert!(view.armed.is_none());
            assert!(view.disarm_timer.is_none());
            assert!(view.dashboard.is_none());
        };

        // BeforeSuspend clears poller, interaction state, and dashboard, and replies on oneshot.
        populate_interaction_state(&mut view);
        let (tx, mut rx) = oneshot::channel();
        view.handle_devscreen_message(&DevscreenMessage::BeforeSuspend(std::sync::Mutex::new(
            Some(tx),
        )));
        assert_interaction_cleared(&view);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(host.state.borrow().active_pollers, 0);
        assert_eq!(rx.try_recv(), Ok(Some(())));

        // AfterResume restarts the poller and requests a render.
        let renders_before = host.state.borrow().render_requests;
        view.handle_devscreen_message(&DevscreenMessage::AfterResume);
        assert!(view.poller.is_some());
        assert_eq!(host.state.borrow().poller_spawns, 2);
        assert_eq!(host.state.borrow().active_pollers, 1);
        assert_eq!(host.state.borrow().render_requests, renders_before + 1);

        // Ownership loss clears everything; regaining ownership restarts the poller.
        populate_interaction_state(&mut view);
        view.ownership_changed(false).expect("ownership_changed(false)");
        assert_interaction_cleared(&view);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(host.state.borrow().active_pollers, 0);

        view.ownership_changed(true).expect("ownership_changed(true)");
        assert!(view.poller.is_some());
        assert_eq!(host.state.borrow().poller_spawns, 3);
        assert_eq!(host.state.borrow().active_pollers, 1);

        // Power button press clears everything immediately upon transitioning off.
        populate_interaction_state(&mut view);
        let mut context = ViewAssistantContext::new_for_testing();
        view.handle_consumer_control_event(&mut context, &dummy_input_event(), &power_down())
            .expect("power_down");
        assert_interaction_cleared(&view);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(host.state.borrow().active_pollers, 0);
    }

    #[fuchsia::test]
    fn view_assistant_pointer_events_and_invalidate_respect_activity() {
        let _exec = fasync::TestExecutor::new();
        let (mut view, host) = make_test_view();
        view.ensure_dashboard(Size::new(800.0, 1200.0));
        let reboot_center = view
            .buttons
            .iter()
            .find(|b| b.action == Action::Reboot)
            .expect("Reboot button")
            .rect
            .center()
            .to_i32();
        let pointer_id = input::pointer::PointerId::Contact(input::touch::ContactId(1));
        let pointer_down = input::pointer::Event {
            phase: input::pointer::Phase::Down(reboot_center),
            pointer_id: pointer_id.clone(),
        };
        let pointer_up = input::pointer::Event { phase: input::pointer::Phase::Up, pointer_id };
        let mut context = ViewAssistantContext::new_for_testing();
        let event = dummy_input_event();

        // While active, invalidate() and pointer events request renders and update state.
        let renders_before = host.state.borrow().render_requests;
        view.invalidate();
        assert_eq!(host.state.borrow().render_requests, renders_before + 1);

        let renders_before = host.state.borrow().render_requests;
        view.handle_pointer_event(&mut context, &event, &pointer_down).expect("down");
        assert_eq!(view.target, Some(Action::Reboot));
        assert_eq!(view.pressed, Some(Action::Reboot));
        assert!(host.state.borrow().render_requests > renders_before);
        view.handle_pointer_event(&mut context, &event, &pointer_up).expect("up");
        assert_eq!(view.armed, Some(Action::Reboot));

        // While Transitioning, Off, or suspended: invalidate() and pointer events do nothing.
        for (label, power, suspended) in [
            (
                "transitioning",
                DisplayPowerState::Transitioning { confirmed_on: true, target_on: false },
                false,
            ),
            ("off", DisplayPowerState::Off, false),
            ("suspended", DisplayPowerState::On, true),
        ] {
            view.screen.power = power;
            view.screen.suspended = suspended;
            view.sync_activity();

            let renders_before = host.state.borrow().render_requests;
            view.invalidate();
            assert_eq!(host.state.borrow().render_requests, renders_before, "{label}");

            view.handle_pointer_event(&mut context, &event, &pointer_down).expect("ignored down");
            assert!(view.tracking_pointer.is_none(), "{label}");
            assert!(view.target.is_none(), "{label}");
            assert!(view.pressed.is_none(), "{label}");
            assert!(view.armed.is_none(), "{label}");
            assert_eq!(host.state.borrow().render_requests, renders_before, "{label}");
        }
    }

    #[fuchsia::test]
    fn view_assistant_consumer_control_coalesces_and_handles_canceled_oneshot() {
        let mut exec = fasync::TestExecutor::new();
        let (mut view, host) = make_test_view();
        let mut context = ViewAssistantContext::new_for_testing();
        let event = dummy_input_event();

        // First press queues PowerMode::Off; rapid second press coalesces without a second RPC.
        view.handle_consumer_control_event(&mut context, &event, &power_down()).expect("press 1");
        view.handle_consumer_control_event(&mut context, &event, &power_down()).expect("press 2");
        assert_eq!(host.state.borrow().power_mode_requests.len(), 1);
        let (mode1, responder1) =
            host.state.borrow_mut().power_mode_requests.pop_front().expect("first request");
        assert_eq!(mode1, PowerMode::Off);
        assert!(view.power_mode_task.is_some());

        // Completing PowerMode::Off delivers DisplayPowerModeChanged and fires follow-up On.
        responder1.send(Ok(())).expect("reply Off");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        let (_target, msg) =
            host.state.borrow_mut().queued_messages.pop_front().expect("DisplayPowerModeChanged");
        view.handle_message(msg);

        assert_eq!(host.state.borrow().power_mode_requests.len(), 1);
        let (mode2, responder2) =
            host.state.borrow_mut().power_mode_requests.pop_front().expect("follow-up request");
        assert_eq!(mode2, PowerMode::On);
        assert!(view.power_mode_task.is_some());
        assert!(view.poller.is_none());

        // Completing PowerMode::On settles to On, restarts poller, and requests a render.
        let renders_before = host.state.borrow().render_requests;
        responder2.send(Ok(())).expect("reply On");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        let (_target, msg) =
            host.state.borrow_mut().queued_messages.pop_front().expect("DisplayPowerModeChanged");
        view.handle_message(msg);

        assert!(view.power_mode_task.is_none());
        assert_eq!(view.screen.power, DisplayPowerState::On);
        assert!(view.poller.is_some());
        assert_eq!(host.state.borrow().active_pollers, 1);
        assert_eq!(host.state.borrow().render_requests, renders_before + 1);

        // An error reply reverts to On, restores the poller, and requests a render.
        let renders_before = host.state.borrow().render_requests;
        view.handle_consumer_control_event(&mut context, &event, &power_down()).expect("press 3");
        let (mode3, responder3) =
            host.state.borrow_mut().power_mode_requests.pop_front().expect("third request");
        assert_eq!(mode3, PowerMode::Off);
        assert!(view.poller.is_none());
        responder3.send(Err(zx::Status::NOT_SUPPORTED)).expect("reply Err");
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(host.state.borrow().active_pollers, 0);
        let (_target, msg) =
            host.state.borrow_mut().queued_messages.pop_front().expect("DisplayPowerModeChanged");
        view.handle_message(msg);

        assert!(view.power_mode_task.is_none());
        assert_eq!(view.screen.power, DisplayPowerState::On);
        assert!(view.poller.is_some());
        assert_eq!(host.state.borrow().active_pollers, 1);
        assert_eq!(host.state.borrow().render_requests, renders_before + 1);

        // If the oneshot sender is dropped (app stopping), the task exits without queueing a msg.
        view.handle_consumer_control_event(&mut context, &event, &power_down()).expect("press 4");
        let (mode4, responder4) =
            host.state.borrow_mut().power_mode_requests.pop_front().expect("fourth request");
        assert_eq!(mode4, PowerMode::Off);
        drop(responder4);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(host.state.borrow().queued_messages.is_empty());
    }
}
