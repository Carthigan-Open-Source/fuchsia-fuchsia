// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Alarm management subsystem.
//!
//! This subsystem serves the FIDL API `fuchsia.time.alarms/Wake`. To instantiate,
//! you can use the following approach:
//!
//! ```ignore
//! let proxy = client::connect_to_protocol::<ffhh::DeviceMarker>().map_err(
//!    |e| error!("error: {}", e)).expect("add proper error handling");
//!    let timer_loop = alarms::Handle::new(proxy);
//! ```
//!
//! From here, use the standard approach with [ServiceFs::new] to expose the
//! discoverable FIDL endpoint and call:
//!
//! ```ignore
//! let stream: fidl_fuchsia_time_alarms::WakeRequestStream = ... ;
//! alarms::serve(timer_loop, stream).await;
//! // ...
//! ```
//!
//! Of course, for everything to work well, your component will need appropriate
//! capability routing.  Refer to capability routing docs for those details.

mod emu;
mod timers;

use crate::emu::EmulationTimerOps;
use anyhow::{Context, Result};
use async_trait::async_trait;
use fidl::encoding::ProxyChannelBox;
use fidl::endpoints::{Proxy, RequestStream};
use fidl_fuchsia_driver_token as fdt;
use fidl_fuchsia_hardware_hrtimer as ffhh;
use fidl_fuchsia_power_system as fps;
use fidl_fuchsia_time_alarms as fta;
use fuchsia_async as fasync;
use fuchsia_component::client::Service;
use fuchsia_inspect as finspect;
use fuchsia_inspect::{IntProperty, NumericProperty, Property};
use fuchsia_runtime as fxr;
use fuchsia_trace as trace;
use futures::StreamExt;
use futures::channel::{mpsc, oneshot};
use futures::sink::SinkExt;
use log::{debug, error, warn};
use scopeguard::defer;
use std::cell::RefCell;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::LazyLock;
use time_pretty::{MSEC_IN_NANOS, format_duration, format_timer};
use zx::AsHandleRef;

static DEBUG_STACK_TRACE_TOKEN: std::sync::OnceLock<zx::Event> = std::sync::OnceLock::new();
static I64_MAX_AS_U64: LazyLock<u64> = LazyLock::new(|| i64::MAX.try_into().expect("infallible"));
static I32_MAX_AS_U64: LazyLock<u64> = LazyLock::new(|| i32::MAX.try_into().expect("infallible"));

/// The largest value of timer "ticks" that is still considered useful.
static MAX_USEFUL_TICKS: LazyLock<u64> = LazyLock::new(|| *I32_MAX_AS_U64);

/// The smallest value of "ticks" that we can program into the driver. To wit,
/// driver will reject "0" ticks, even though it probably shouldn't. See
/// for details: b/437177931.
static MIN_USEFUL_TICKS: u64 = 1;

/// The hrtimer ID used for scheduling wake alarms.  This ID is reused from
/// Starnix, and should eventually no longer be critical.
const MAIN_TIMER_ID: usize = 6;

/// This is what we consider a "long" delay in alarm operations.
const LONG_DELAY_NANOS: i64 = 2000 * MSEC_IN_NANOS;

const TIMEOUT_SECONDS: i64 = 40;

/// Minimum lead time before suspend to allow system suspend to proceed.
///
/// Coarse wake timers (such as a 1 Hz RTC) round deadlines up to the next tick,
/// so an alarm within this window can fire while the system enters suspend and
/// fail to wake it, or already be overdue in software while its rounded tick is
/// still pending. Hold a wake lease until any alarm in this window expires and
/// the next alarm is programmed.
const SUSPEND_GUARD: zx::BootDuration = zx::BootDuration::from_seconds(2);

const WAKE_LEASE_NAME: &str = "timekeeper-alarms";
const SUB_RESOLUTION_LEASE_NAME: &str = "timekeeper-sub-resolution-alarm";

enum ActivityGovernorState {
    Unconnected(Box<dyn FnOnce() -> Option<fps::ActivityGovernorProxy>>),
    Connected(Option<fps::ActivityGovernorProxy>),
}

/// Lazily obtains a `fuchsia.power.system/ActivityGovernor` proxy on the first
/// wake-lease request and caches the result (or `None` if unavailable).
///
/// Deferring the connection until a wake lease is actually needed avoids
/// starting an otherwise unused SAG component at startup (for example, in
/// Starnix test realms that tear down before SAG finishes initializing).
struct LazyActivityGovernor {
    state: RefCell<ActivityGovernorState>,
}

impl LazyActivityGovernor {
    fn from_proxy(proxy: Option<fps::ActivityGovernorProxy>) -> Self {
        Self { state: RefCell::new(ActivityGovernorState::Connected(proxy)) }
    }

    fn lazy(connect: impl FnOnce() -> Option<fps::ActivityGovernorProxy> + 'static) -> Self {
        Self { state: RefCell::new(ActivityGovernorState::Unconnected(Box::new(connect))) }
    }

    fn get(&self) -> Option<fps::ActivityGovernorProxy> {
        let connect = {
            let mut state = self.state.borrow_mut();
            match &*state {
                ActivityGovernorState::Connected(proxy) => return proxy.clone(),
                ActivityGovernorState::Unconnected(_) => {
                    match std::mem::replace(&mut *state, ActivityGovernorState::Connected(None)) {
                        ActivityGovernorState::Unconnected(connect) => connect,
                        ActivityGovernorState::Connected(_) => unreachable!(),
                    }
                }
            }
        };
        let proxy = connect();
        *self.state.borrow_mut() = ActivityGovernorState::Connected(proxy.clone());
        proxy
    }
}

async fn acquire_wake_lease(
    governor: &LazyActivityGovernor,
    name: &str,
) -> Option<fps::LeaseToken> {
    let proxy = governor.get()?;
    if proxy.is_closed() {
        return None;
    }
    match proxy.acquire_wake_lease(name).await {
        Ok(Ok(token)) => Some(token),
        Ok(Err(e)) => {
            error!("acquire_wake_lease({name}) failed: {e:?}");
            None
        }
        Err(e) => {
            // ActivityGovernor is an optional capability; PEER_CLOSED is expected when
            // SAG is not routed on the current product.
            debug!("acquire_wake_lease({name}) FIDL error: {e:?}");
            None
        }
    }
}

fn is_eventpair_peer_closed(ep: &zx::EventPair) -> bool {
    matches!(
        ep.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
        zx::WaitResult::Ok(_)
    )
}

async fn request_stack_trace() {
    if let Some(ev) = DEBUG_STACK_TRACE_TOKEN.get() {
        log::warn!("*** DRIVER STACK TRACE REQUESTED: expect a driver stack trace below.");
        let ev_dup = ev.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let debug_proxy = fuchsia_component::client::connect_to_protocol::<fdt::DebugMarker>();
        match debug_proxy {
            Ok(proxy) => {
                if let Err(e) = proxy.log_stack_trace(ev_dup).await {
                    log::warn!("failed to log stack trace: {:?}", e);
                }
            }
            Err(e) => {
                log::warn!("failed to connect to Debug protocol: {:?}", e);
            }
        }
    } else {
        log::warn!("DEBUG_STACK_TRACE_TOKEN not initialized, cannot log stack trace");
    }
}

/// Waits on a future, but if the future takes longer than `TIMEOUT_SECONDS`, we log a warning and
/// request a driver stack trace. A stack trace is requested at most once for each call.
macro_rules! log_long_op {
    ($fut:expr) => {{
        use futures::FutureExt;
        let fut = $fut;
        futures::pin_mut!(fut);
        let mut logged = false;
        loop {
            let timeout = fasync::Timer::new(zx::MonotonicDuration::from_seconds(TIMEOUT_SECONDS));
            futures::select! {
                res = fut.as_mut().fuse() => {
                    if logged {
                        log::warn!("unexpected blocking is now resolved: long-running async operation at {}:{}.",
                            file!(), line!());
                    }
                    break res;
                }
                _ = timeout.fuse() => {
                    // Check logs for a `kBadState` status reported from the hrtimer driver.
                    log::warn!("unexpected blocking: long-running async op at {}:{}. Report to `componentId:1408151`",
                        file!(), line!());
                    if !logged {
                        fasync::Task::local(request_stack_trace()).detach();
                    }
                    logged = true;
                }
            }
        }
    }};
}

/// Increments the value of an underlying inspect property during its lifetime.
struct ScopedInc<'a> {
    property: &'a IntProperty,
}

impl<'a> ScopedInc<'a> {
    fn new(property: &'a IntProperty) -> Self {
        property.add(1);
        Self { property }
    }
}

impl<'a> Drop for ScopedInc<'a> {
    fn drop(&mut self) {
        self.property.add(-1);
    }
}

/// Compares two optional deadlines and returns true if the `before is different from `after.
/// Nones compare as equal.
fn is_deadline_changed(
    before: Option<fasync::BootInstant>,
    after: Option<fasync::BootInstant>,
) -> bool {
    match (before, after) {
        (None, None) => false,
        (None, Some(_)) | (Some(_), None) => true,
        (Some(before), Some(after)) => before != after,
    }
}

// Errors returnable from [TimerOps] calls.
#[derive(Debug, Clone)]
pub(crate) enum TimerOpsError {
    /// The driver reported an error.
    Driver(ffhh::DriverError),
    /// FIDL-specific RPC error.
    Fidl(fidl::Error),
}

impl Into<fta::WakeAlarmsError> for TimerOpsError {
    /// Compute the error that gets propagated to callers, depending on messages
    /// from the driver.
    fn into(self) -> fta::WakeAlarmsError {
        match self {
            TimerOpsError::Fidl(fidl::Error::ClientChannelClosed { .. }) => {
                fta::WakeAlarmsError::DriverConnection
            }
            TimerOpsError::Driver(ffhh::DriverError::InternalError) => fta::WakeAlarmsError::Driver,
            _ => fta::WakeAlarmsError::Internal,
        }
    }
}

impl TimerOpsError {
    fn is_canceled(&self) -> bool {
        match self {
            TimerOpsError::Driver(ffhh::DriverError::Canceled) => true,
            _ => false,
        }
    }
}

trait SawResponseFut: std::future::Future<Output = Result<zx::EventPair, TimerOpsError>> {
    // nop
}

/// Abstracts away timer operations.
#[async_trait(?Send)]
pub(crate) trait TimerOps {
    /// Stop the timer with the specified ID.
    async fn stop(&self, id: u64);

    /// Examine the timer's properties, such as supported resolutions and tick
    /// counts.
    async fn get_timer_properties(&self) -> TimerConfig;

    /// This method must return an actual future, to handle the borrow checker:
    /// making this async will assume that `self` remains borrowed, which will
    /// thwart attempts to move the return value of this call into a separate
    /// closure.
    fn start_and_wait(
        &self,
        id: u64,
        resolution: &ffhh::Resolution,
        ticks: u64,
        setup_event: zx::Event,
    ) -> std::pin::Pin<Box<dyn SawResponseFut>>;
}

/// TimerOps backed by an actual hardware timer.
struct HardwareTimerOps {
    proxy: ffhh::DeviceProxy,
}

impl HardwareTimerOps {
    fn new(proxy: ffhh::DeviceProxy) -> Box<Self> {
        Box::new(Self { proxy })
    }
}

#[async_trait(?Send)]
impl TimerOps for HardwareTimerOps {
    async fn stop(&self, id: u64) {
        let _ = self
            .proxy
            .stop(id)
            .await
            .map(|result| {
                let _ = result.map_err(|e| warn!("stop_hrtimer: driver error: {:?}", e));
            })
            .map_err(|e| warn!("stop_hrtimer: could not stop prior timer: {}", e));
    }

    async fn get_timer_properties(&self) -> TimerConfig {
        match log_long_op!(self.proxy.get_properties()) {
            Ok(p) => {
                if let Some(token) = p.driver_node_token {
                    let _ = DEBUG_STACK_TRACE_TOKEN.set(token);
                }
                let timers_properties = &p.timers_properties.expect("timers_properties must exist");
                debug!("get_timer_properties: got: {:?}", timers_properties);

                // Pick the correct hrtimer to use for wakes.
                let timer_index = if timers_properties.len() > MAIN_TIMER_ID {
                    // Mostly vim3, where we have pre-existing timer allocations
                    // that we don't need to change.
                    MAIN_TIMER_ID
                } else if timers_properties.len() > 0 {
                    // Newer devices that don't need to allocate timer IDs, and/or
                    // may not even have as many timers as vim3 does. But, at least
                    // one timer is needed.
                    0
                } else {
                    // Give up.
                    return TimerConfig::new_empty();
                };
                let main_timer_properties = &timers_properties[timer_index];
                debug!("alarms: main_timer_properties: {:?}", main_timer_properties);
                // Not sure whether it is useful to have more ticks than this, so limit it.
                let max_ticks: u64 = std::cmp::min(
                    main_timer_properties.max_ticks.unwrap_or(*MAX_USEFUL_TICKS),
                    *MAX_USEFUL_TICKS,
                );
                let resolutions = &main_timer_properties
                    .supported_resolutions
                    .as_ref()
                    .expect("supported_resolutions is populated")
                    .iter()
                    .last() //  Limits the resolution to the coarsest available.
                    .map(|r| match *r {
                        ffhh::Resolution::Duration(d) => d,
                        _ => {
                            error!(
                            "get_timer_properties: Unknown resolution type, returning millisecond."
                        );
                            MSEC_IN_NANOS
                        }
                    })
                    .map(|d| zx::BootDuration::from_nanos(d))
                    .into_iter() // Used with .last() above.
                    .collect::<Vec<_>>();
                let timer_id = main_timer_properties.id.expect("timer ID is always present");
                TimerConfig::new_from_data(timer_id, resolutions, max_ticks)
            }
            Err(e) => {
                error!("could not get timer properties: {:?}", e);
                TimerConfig::new_empty()
            }
        }
    }

    fn start_and_wait(
        &self,
        id: u64,
        resolution: &ffhh::Resolution,
        ticks: u64,
        setup_event: zx::Event,
    ) -> std::pin::Pin<Box<dyn SawResponseFut>> {
        let inner = self.proxy.start_and_wait(id, resolution, ticks, setup_event);
        Box::pin(HwResponseFut { pinner: Box::pin(inner) })
    }
}

// Untangles the borrow checker issues that otherwise result from making
// TimerOps::start_and_wait an async function.
struct HwResponseFut {
    pinner: std::pin::Pin<
        Box<
            fidl::client::QueryResponseFut<
                ffhh::DeviceStartAndWaitResult,
                fidl::encoding::DefaultFuchsiaResourceDialect,
            >,
        >,
    >,
}

use std::task::Poll;
impl SawResponseFut for HwResponseFut {}
impl std::future::Future for HwResponseFut {
    type Output = Result<zx::EventPair, TimerOpsError>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let inner_poll = self.pinner.as_mut().poll(cx);
        match inner_poll {
            Poll::Ready(result) => Poll::Ready(match result {
                Ok(Ok(keep_alive)) => Ok(keep_alive),
                Ok(Err(e)) => Err(TimerOpsError::Driver(e)),
                Err(e) => Err(TimerOpsError::Fidl(e)),
            }),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Stops a currently running hardware timer.
async fn stop_hrtimer(hrtimer: &Box<dyn TimerOps>, timer_config: &TimerConfig) {
    trace::duration!("alarms", "hrtimer:stop", "id" => timer_config.id);
    debug!("stop_hrtimer: stopping hardware timer: {}", timer_config.id);
    log_long_op!(hrtimer.stop(timer_config.id));
    debug!("stop_hrtimer: stopped  hardware timer: {}", timer_config.id);
}

/// Stops the currently active timer and returns any held wake lease from a
/// sub-resolution software timer so callers can keep the system awake while
/// rescheduling the replacement timer.
async fn stop_active_timer(
    active_timer: Option<TimerState>,
    hrtimer: &Box<dyn TimerOps>,
    timer_config: &TimerConfig,
) -> Option<fps::LeaseToken> {
    let state = active_timer?;
    match state.kind {
        ActiveTimerKind::Hardware => {
            // Drop the wait task before stopping hardware so a stale
            // cancellation reply cannot race the new schedule.
            drop(state._task);
            log_long_op!(stop_hrtimer(hrtimer, timer_config));
            None
        }
        ActiveTimerKind::Software { wake_lease } => {
            drop(state._task);
            Some(wake_lease)
        }
    }
}

// The default size of the channels created in this module.
// This is very unlikely to create bottlenecks.
const CHANNEL_SIZE: usize = 1000;

/// A type handed around between the concurrent loops run by this module.
#[derive(Debug)]
enum Cmd {
    /// Request a timer to be started.
    Start {
        /// The unique connection ID.
        conn_id: zx::Koid,
        /// A timestamp (presumably in the future), at which to expire the timer.
        deadline: timers::Deadline,
        // The API supports several modes. See fuchsia.time.alarms/Wake.fidl.
        //
        // Optional, because not always needed:
        //
        // * `mode` is required for hanging get API calls (e.g. `StartAndWait`), as we must signal
        //   when the alarm is scheduled.
        // * The calls such as `SetUtc` which return only upon scheduling do not need a `mode`, as
        //   the caller can wait for the call to return immediately.
        mode: Option<fta::SetMode>,
        /// An alarm identifier, chosen by the caller.
        alarm_id: String,
        /// A responder that will be called when the timer expires. The
        /// client end of the connection will block until we send something
        /// on this responder.
        ///
        /// This is packaged into a Rc... only because both the "happy path"
        /// and the error path must consume the responder.  This allows them
        /// to be consumed, without the responder needing to implement Default.
        responder: Rc<dyn timers::Responder>,
    },
    StopById {
        done: zx::Event,
        timer_id: timers::Id,
    },
    Alarm {
        expired_deadline: fasync::BootInstant,
        keep_alive: fidl::EventPair,
        generation: u64,
    },
    AlarmFidlError {
        expired_deadline: fasync::BootInstant,
        error: fidl::Error,
        generation: u64,
    },
    AlarmDriverError {
        expired_deadline: fasync::BootInstant,
        error: ffhh::DriverError,

        // Added these for debugging details, otherwise not necessary.
        timer_config_id: u64,
        resolution_nanos: i64,
        ticks: u64,
        generation: u64,
    },
    /// The UTC clock transformation has been updated.
    UtcUpdated {
        // The new boot-to-utc clock transformation.
        transform: fxr::UtcClockTransform,
    },
    /// Reconcile pending alarms before system suspend so overdue or imminent
    /// alarms cannot block later wake alarms or race suspend entry.
    BeforeSuspend {
        done: oneshot::Sender<()>,
    },
    /// Triggered by `ImminentGuard` when a guarded deadline arrives so the
    /// alarm expires under the guard wake lease and the next alarm is armed.
    ExpireOverdue,
}

impl std::fmt::Display for Cmd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Cmd::Start { conn_id, deadline, alarm_id, .. } => {
                write!(
                    f,
                    "Start[alarm_id=\"{}\", conn_id={:?}, deadline={}]",
                    alarm_id, conn_id, deadline,
                )
            }
            Cmd::Alarm { expired_deadline, .. } => {
                write!(f, "Alarm[deadline={}]", format_timer((*expired_deadline).into()))
            }
            Cmd::AlarmFidlError { expired_deadline, error, .. } => {
                write!(
                    f,
                    "FIDLError[deadline={}, err={}, NO_WAKE_LEASE!]",
                    format_timer((*expired_deadline).into()),
                    error
                )
            }
            Cmd::AlarmDriverError { expired_deadline, error, .. } => {
                write!(
                    f,
                    "DriverError[deadline={}, err={:?}, NO_WAKE_LEASE!]",
                    format_timer((*expired_deadline).into()),
                    error
                )
            }
            Cmd::StopById { timer_id, done: _ } => {
                write!(f, "StopById[timerId={}]", timer_id,)
            }
            Cmd::UtcUpdated { transform } => {
                write!(f, "UtcUpdated[timerId={transform:?}]")
            }
            Cmd::BeforeSuspend { .. } => {
                write!(f, "BeforeSuspend")
            }
            Cmd::ExpireOverdue => {
                write!(f, "ExpireOverdue")
            }
        }
    }
}

/// Extracts a KOID from the underlying channel of the provided stream.
///
/// This function deconstructs the provided stream to access the underlying
/// channel and extract its KOID. It then reconstructs the stream and returns
/// it to the caller along with the KOID.
///
/// # Args
/// - `stream`: The `fta::WakeAlarmsRequestStream` to extract the KOID from.
///
/// # Returns
/// A tuple containing the `zx::Koid` of the stream's channel and the
/// reconstructed `fta::WakeAlarmsRequestStream`.
pub fn get_stream_koid(
    stream: fta::WakeAlarmsRequestStream,
) -> (zx::Koid, fta::WakeAlarmsRequestStream) {
    let (inner, is_terminated) = stream.into_inner();
    let koid = inner.channel().as_channel().as_handle_ref().koid().expect("infallible");
    let stream = fta::WakeAlarmsRequestStream::from_inner(inner, is_terminated);
    (koid, stream)
}

/// Serves a single Wake API client.
///
/// This function processes incoming requests from a `fta::WakeAlarmsRequestStream`,
/// handling each request by calling `handle_request`. It continues to process
/// requests until the stream is exhausted.
///
/// # Args
/// - `timer_loop`: A reference-counted pointer to the `Loop` that manages timers.
/// - `requests`: The stream of incoming `fta::WakeAlarmsRequest` from a client.
pub async fn serve(timer_loop: Rc<Loop>, requests: fta::WakeAlarmsRequestStream) {
    let timer_loop = timer_loop.clone();
    let timer_loop_send = || timer_loop.get_sender();
    let (conn_id, mut requests) = get_stream_koid(requests);
    let mut request_count = 0;
    debug!("alarms::serve: opened connection: {:?}", conn_id);
    while let Some(maybe_request) = requests.next().await {
        request_count += 1;
        debug!("alarms::serve: conn_id: {:?} incoming request: {}", conn_id, request_count);
        match maybe_request {
            Ok(request) => {
                // Should return quickly.
                handle_request(conn_id, timer_loop_send(), request).await;
            }
            Err(e) => {
                warn!("alarms::serve: error in request: {:?}", e);
            }
        }
        debug!("alarms::serve: conn_id: {:?} done request: {}", conn_id, request_count);
    }
    // Check if connection closure was intentional. It is way too easy to close
    // a FIDL connection inadvertently if doing non-mainstream things with FIDL.
    warn!("alarms::serve: CLOSED CONNECTION: conn_id: {:?}", conn_id);
}

async fn handle_cancel(alarm_id: String, conn_id: zx::Koid, cmd: &mut mpsc::Sender<Cmd>) {
    let done = zx::Event::create();
    let timer_id = timers::Id::new(alarm_id.clone(), conn_id);
    if let Err(e) = log_long_op!(cmd.send(Cmd::StopById {
        timer_id,
        done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("infallible"),
    })) {
        warn!("handle_request: error while trying to cancel: {}: {:?}", alarm_id, e);
    }
    log_long_op!(wait_signaled(&done));
}

/// Processes a single Wake API request from a single client.
/// This function is expected to return quickly.
///
/// # Args
/// - `conn_id`: the unique identifier of the connection producing these requests.
/// - `cmd`: the outbound queue of commands to deliver to the timer manager.
/// - `request`: a single inbound Wake FIDL API request.
async fn handle_request(
    conn_id: zx::Koid,
    mut cmd: mpsc::Sender<Cmd>,
    request: fta::WakeAlarmsRequest,
) {
    match request {
        fta::WakeAlarmsRequest::SetAndWait { deadline, mode, alarm_id, responder } => {
            // Since responder is consumed by the happy path and the error path, but not both,
            // and because the responder does not implement Default, this is a way to
            // send it in two mutually exclusive directions.  Each direction will reverse
            // this wrapping once the responder makes it to the other side.
            //
            // Rc required because of sharing a noncopyable struct; RefCell required because
            // borrow_mut() is needed to move out; and Option is required so we can
            // use take() to replace the struct with None so it does not need to leave
            // a Default in its place.
            let responder = Rc::new(RefCell::new(Some(responder)));

            // Alarm is not scheduled yet!
            debug!(
                "handle_request: scheduling alarm_id: \"{}\"\n\tconn_id: {:?}\n\tdeadline: {}",
                alarm_id,
                conn_id,
                format_timer(deadline.into())
            );
            // Expected to return quickly.
            let deadline = timers::Deadline::Boot(deadline.into());
            if let Err(e) = log_long_op!(cmd.send(Cmd::Start {
                conn_id,
                deadline,
                mode: Some(mode),
                alarm_id: alarm_id.clone(),
                responder: responder.clone(),
            })) {
                warn!("handle_request: error while trying to schedule `{}`: {:?}", alarm_id, e);
                responder
                    .borrow_mut()
                    .take()
                    .expect("always present if call fails")
                    .send(Err(fta::WakeAlarmsError::Internal))
                    .unwrap();
            }
        }
        fta::WakeAlarmsRequest::SetAndWaitUtc { deadline, mode, alarm_id, responder } => {
            // Quickly get rid of the custom wake alarms deadline type.
            let deadline =
                timers::Deadline::Utc(fxr::UtcInstant::from_nanos(deadline.timestamp_utc));

            // The rest of this match branch is the same as for `SetAndWait`. However, the handling
            // is for now simple enough that we don't need to explore factoring common actions out.
            let responder = Rc::new(RefCell::new(Some(responder)));
            debug!(
                "handle_request: scheduling alarm_id UTC: \"{alarm_id}\"\n\tconn_id: {conn_id:?}\n\tdeadline: {deadline}",
            );

            if let Err(e) = log_long_op!(cmd.send(Cmd::Start {
                conn_id,
                deadline,
                mode: Some(mode),
                alarm_id: alarm_id.clone(),
                responder: responder.clone(),
            })) {
                warn!("handle_request: error while trying to schedule `{}`: {:?}", alarm_id, e);
                responder
                    .borrow_mut()
                    .take()
                    .expect("always present if call fails")
                    .send(Err(fta::WakeAlarmsError::Internal))
                    .unwrap();
            }
        }
        fta::WakeAlarmsRequest::Cancel { alarm_id, .. } => {
            // TODO: b/383062441 - make this into an async task so that we wait
            // less to schedule the next alarm.
            handle_cancel(alarm_id, conn_id, &mut cmd).await;
        }
        fta::WakeAlarmsRequest::Set { notifier, deadline, mode, alarm_id, responder } => {
            // Alarm is not scheduled yet!
            debug!(
                "handle_request: scheduling alarm_id: \"{alarm_id}\"\n\tconn_id: {conn_id:?}\n\tdeadline: {}",
                format_timer(deadline.into())
            );
            // Expected to return quickly.
            if let Err(e) = log_long_op!(cmd.send(Cmd::Start {
                conn_id,
                deadline: timers::Deadline::Boot(deadline.into()),
                mode: Some(mode),
                alarm_id: alarm_id.clone(),
                responder: Rc::new(RefCell::new(Some(notifier))),
            })) {
                warn!("handle_request: error while trying to schedule `{}`: {:?}", alarm_id, e);
                responder.send(Err(fta::WakeAlarmsError::Internal)).unwrap();
            } else {
                // Successfully scheduled the alarm.
                responder.send(Ok(())).unwrap();
            }
        }
        fta::WakeAlarmsRequest::_UnknownMethod { .. } => {}
    };
}

/// Represents a single alarm event processing loop.
///
/// One instance is created per each alarm-capable low-level device. The `Loop`
/// is responsible for managing the lifecycle of wake alarms, including their
/// creation, scheduling, and cancellation. It interacts with the underlying
/// hardware timer through a `TimerOps` trait object.
pub struct Loop {
    // Given to any clients that need to send messages to `_task`
    // via [get_sender].
    snd: mpsc::Sender<Cmd>,
}

impl Loop {
    /// Creates a new instance of `Loop`.
    ///
    /// This function initializes a new `Loop` with a connection to a low-level
    /// hardware timer device. It spawns two background tasks: one for the main
    /// timer event loop and another for monitoring UTC clock changes.
    ///
    /// # Args
    /// - `scope`: The `fasync::ScopeHandle` to spawn background tasks in.
    /// - `device_proxy`: A `ffhh::DeviceProxy` for communicating with the hardware timer.
    /// - `inspect`: A `finspect::Node` for recording diagnostics.
    /// - `utc_clock`: A `fxr::UtcClock` for tracking UTC time.
    /// - `activity_governor`: Optional proxy for acquiring wake leases for
    ///   sub-resolution software timers and when flushing overdue or imminent
    ///   alarms across suspend transitions.
    ///
    /// # Returns
    /// A new instance of `Loop`.
    pub fn new(
        scope: fasync::ScopeHandle,
        device_proxy: ffhh::DeviceProxy,
        inspect: finspect::Node,
        utc_clock: fxr::UtcClock,
        activity_governor: Option<fps::ActivityGovernorProxy>,
    ) -> Self {
        let hw_device_timer_ops = HardwareTimerOps::new(device_proxy);
        Loop::new_internal(
            scope,
            hw_device_timer_ops,
            inspect,
            utc_clock,
            LazyActivityGovernor::from_proxy(activity_governor),
        )
    }

    /// Creates a new instance of `Loop` that connects to `ActivityGovernor` lazily
    /// on the first wake-lease request instead of eagerly at startup.
    pub fn new_with_lazy_governor(
        scope: fasync::ScopeHandle,
        device_proxy: ffhh::DeviceProxy,
        inspect: finspect::Node,
        utc_clock: fxr::UtcClock,
        connect_governor: impl FnOnce() -> Option<fps::ActivityGovernorProxy> + 'static,
    ) -> Self {
        let hw_device_timer_ops = HardwareTimerOps::new(device_proxy);
        Loop::new_internal(
            scope,
            hw_device_timer_ops,
            inspect,
            utc_clock,
            LazyActivityGovernor::lazy(connect_governor),
        )
    }

    /// Creates a new instance of `Loop` with emulated wake alarms.
    ///
    /// This function is similar to `new`, but it uses an emulated timer instead
    /// of a real hardware timer. This is useful for testing environments where
    /// a hardware timer may not be available.
    ///
    /// # Args
    /// - `scope`: The `fasync::ScopeHandle` to spawn background tasks in.
    /// - `inspect`: A `finspect::Node` for recording diagnostics.
    /// - `utc_clock`: A `fxr::UtcClock` for tracking UTC time.
    ///
    /// # Returns
    /// A new instance of `Loop` with an emulated timer.
    pub fn new_emulated(
        scope: fasync::ScopeHandle,
        inspect: finspect::Node,
        utc_clock: fxr::UtcClock,
    ) -> Self {
        let timer_ops = Box::new(EmulationTimerOps::new());
        Loop::new_internal(
            scope,
            timer_ops,
            inspect,
            utc_clock,
            LazyActivityGovernor::from_proxy(None),
        )
    }

    fn new_internal(
        scope: fasync::ScopeHandle,
        timer_ops: Box<dyn TimerOps>,
        inspect: finspect::Node,
        utc_clock: fxr::UtcClock,
        activity_governor: LazyActivityGovernor,
    ) -> Self {
        let utc_transform = Rc::new(RefCell::new(
            utc_clock.get_details().expect("has UTC clock READ capability").reference_to_synthetic,
        ));

        let (snd, rcv) = mpsc::channel(CHANNEL_SIZE);
        let loop_scope = scope.clone();

        scope.spawn_local(wake_timer_loop(
            loop_scope,
            snd.clone(),
            rcv,
            timer_ops,
            inspect,
            utc_transform,
            activity_governor,
        ));
        scope.spawn_local(monitor_utc_clock_changes(utc_clock, snd.clone()));
        Self { snd }
    }

    /// Prepares pending alarms for system suspend so overdue or imminent alarms
    /// do not block later wake alarms or race suspend entry.
    pub async fn before_suspend(&self) {
        let (done_tx, done_rx) = oneshot::channel();
        let mut cmd = self.get_sender();
        if let Err(e) = log_long_op!(cmd.send(Cmd::BeforeSuspend { done: done_tx })) {
            warn!("before_suspend: failed to send command: {e:?}");
            return;
        }
        let _ = log_long_op!(done_rx);
    }

    /// Gets a copy of a channel through which async commands may be sent to
    /// the [Loop].
    fn get_sender(&self) -> mpsc::Sender<Cmd> {
        self.snd.clone()
    }
}

// Forwards the clock transformation of an updated clock into the alarm manager, to allow
// correcting the boot time deadlines of clocks on the UTC timeline.
async fn monitor_utc_clock_changes(utc_clock: fxr::UtcClock, mut cmd: mpsc::Sender<Cmd>) {
    let koid = utc_clock.as_handle_ref().koid();
    log::info!("monitor_utc_clock_changes: entry");
    loop {
        // CLOCK_UPDATED signal is self-clearing.
        fasync::OnSignals::new(utc_clock.as_handle_ref(), zx::Signals::CLOCK_UPDATED)
            .await
            .expect("UTC clock is readable");

        let transform =
            utc_clock.get_details().expect("UTC clock details are readable").reference_to_synthetic;
        log::debug!("Received a UTC update: koid={koid:?}: {transform:?}");
        if let Err(err) = cmd.send(Cmd::UtcUpdated { transform }).await {
            // This is OK in tests.
            log::warn!("monitor_utc_clock_changes: exit: {err:?}");
            break;
        }
    }
}

/// Clones a handle infallibly with `zx::Rights::SAME_RIGHTS`.
///
/// This function duplicates a handle, preserving its rights. It will panic if
/// the handle duplication fails, which is not expected to happen under normal
/// circumstances.
///
/// # Args
/// - `handle`: A reference to a handle-based object to be cloned.
///
/// # Returns
/// A new handle with the same rights as the original.

async fn wait_signaled<H: fidl::AsHandleRef>(handle: &H) {
    fasync::OnSignals::new(&handle.as_handle_ref(), zx::Signals::EVENT_SIGNALED)
        .await
        .expect("infallible");
}

pub(crate) fn signal(event: &zx::Event) {
    event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED).expect("infallible");
}

/// A [TimerDuration] represents a duration of time that can be expressed by
/// a discrete timer register.
///
/// This is a low-level representation of time duration, used in interaction with
/// hardware devices. It is therefore necessarily discretized, with adaptive
/// resolution, depending on the physical characteristics of the underlying
/// hardware timer that it models.
#[derive(Debug, Clone, Copy)]
struct TimerDuration {
    // The resolution of each one of the `ticks` below.
    resolution: zx::BootDuration,
    // The number of ticks that encodes time duration. Each "tick" represents
    // one unit of `resolution` above.
    ticks: u64,
}

/// This and the comparison traits below are used to allow TimerDuration
/// calculations in a compact form.
impl Eq for TimerDuration {}

impl std::cmp::PartialOrd for TimerDuration {
    fn partial_cmp(&self, other: &TimerDuration) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::cmp::PartialEq for TimerDuration {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl std::cmp::Ord for TimerDuration {
    /// Two [TimerDuration]s compare equal if they model exactly the same duration of time,
    /// no matter the resolutions.
    fn cmp(&self, other: &TimerDuration) -> std::cmp::Ordering {
        let self_ticks_128: i128 = self.ticks as i128;
        let self_resolution: i128 = self.resolution_as_nanos() as i128;
        let self_nanos = self_resolution * self_ticks_128;

        let other_ticks_128: i128 = other.ticks as i128;
        let other_resolution: i128 = other.resolution_as_nanos() as i128;
        let other_nanos = other_resolution * other_ticks_128;

        self_nanos.cmp(&other_nanos)
    }
}

impl std::fmt::Display for TimerDuration {
    /// Human readable TimerDuration exposes both the tick count and the resolution,
    /// in the format of "ticks x resolution", with an end result of
    /// `10x5ms` for example.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ticks = self.ticks;
        let resolution = self.resolution();
        // Example: 10x1ms
        write!(f, "{}x{}", ticks, format_duration(resolution),)
    }
}

impl TimerDuration {
    /// The maximum representable TimerDuration that we allow.
    fn max() -> Self {
        TimerDuration::new(zx::BootDuration::from_nanos(1), *I64_MAX_AS_U64)
    }

    /// The zero [TimerDuration].
    fn zero() -> Self {
        TimerDuration::new(zx::BootDuration::from_nanos(1), 0)
    }

    /// Creates a new timer duration with the given parameters.
    fn new(resolution: zx::BootDuration, ticks: u64) -> Self {
        Self { resolution, ticks }
    }

    /// Creates a new timer duration using the resolution from `res_source` and
    /// a specified number of ticks.
    fn new_with_resolution(res_source: &TimerDuration, ticks: u64) -> Self {
        Self::new(res_source.resolution, ticks)
    }

    /// Returns the time duration represented by this TimerDuration.
    ///
    /// Due to the way duration is expressed, the same time duration
    /// can be represented in multiple ways.
    fn duration(&self) -> zx::BootDuration {
        let duration_as_nanos = self.resolution_as_nanos().saturating_mul(self.ticks);
        let clamp_duration = std::cmp::min(*I64_MAX_AS_U64, duration_as_nanos);
        zx::BootDuration::from_nanos(clamp_duration.try_into().expect("clamp_duration fits in i64"))
    }

    /// The resolution of this TimerDuration
    fn resolution(&self) -> zx::BootDuration {
        self.resolution
    }

    fn resolution_as_nanos(&self) -> u64 {
        self.resolution().into_nanos().try_into().expect("resolution is never negative")
    }

    /// The number of ticks of this [TimerDuration].
    fn ticks(&self) -> u64 {
        self.ticks
    }
}

impl From<zx::BootDuration> for TimerDuration {
    fn from(d: zx::BootDuration) -> TimerDuration {
        let nanos = d.into_nanos();
        assert!(nanos >= 0);
        let nanos_u64 = nanos.try_into().expect("guarded by assert");
        TimerDuration::new(zx::BootDuration::from_nanos(1), nanos_u64)
    }
}

impl std::ops::Div for TimerDuration {
    type Output = u64;
    fn div(self, rhs: Self) -> Self::Output {
        let self_nanos = self.resolution_as_nanos() * self.ticks;
        let rhs_nanos = rhs.resolution_as_nanos() * rhs.ticks;
        self_nanos / rhs_nanos
    }
}

impl std::ops::Mul<u64> for TimerDuration {
    type Output = Self;
    fn mul(self, rhs: u64) -> Self::Output {
        Self::new(self.resolution, self.ticks * rhs)
    }
}

/// Contains the configuration of a specific timer.
#[derive(Debug)]
pub(crate) struct TimerConfig {
    /// The resolutions supported by this timer. Each entry is one possible
    /// duration for on timer "tick".  The resolution is picked when a timer
    /// request is sent.
    ///
    /// The resolutions MUST be sorted from finest (index 0) to coarsest.
    ///
    /// There MUST be at least one resolution.
    resolutions: Vec<zx::BootDuration>,
    /// The maximum count of "ticks" that the timer supports. The timer usually
    /// has a register that counts up or down based on a clock signal with
    /// the period specified by `resolutions`.  This is the maximum value that
    /// the counter can count to without overflowing.
    max_ticks: u64,
    /// The stable ID of the timer with the above configuration.
    id: u64,
}

impl TimerConfig {
    /// Creates a new timer config with supported timer resolutions and the max
    /// ticks value for the timer's counter.
    fn new_from_data(timer_id: u64, resolutions: &[zx::BootDuration], max_ticks: u64) -> Self {
        debug!(
            "TimerConfig: resolutions: {:?}, max_ticks: {}, timer_id: {}",
            resolutions.iter().map(|r| format_duration(*r)).collect::<Vec<_>>(),
            max_ticks,
            timer_id
        );
        let resolutions = resolutions.iter().map(|d| *d).collect::<Vec<zx::BootDuration>>();
        TimerConfig { resolutions, max_ticks, id: timer_id }
    }

    fn new_empty() -> Self {
        error!("TimerConfig::new_empty() called, this is not OK.");
        TimerConfig { resolutions: vec![], max_ticks: 0, id: 0 }
    }

    /// Returns the finest (smallest positive) resolution supported by this timer, if any.
    fn finest_resolution(&self) -> Option<zx::BootDuration> {
        self.resolutions.iter().copied().filter(|&res| res > zx::BootDuration::ZERO).min()
    }

    /// Returns true if `timeout` is strictly positive and finer than the smallest
    /// resolution supported by the hardware timer (when `max_ticks > 0`).
    fn is_sub_resolution(&self, timeout: zx::BootDuration) -> bool {
        timeout > zx::BootDuration::ZERO
            && self.max_ticks > 0
            && self.finest_resolution().is_some_and(|finest| timeout < finest)
    }

    // Picks the most appropriate timer setting for it to fire as close as possible
    // when `duration` expires.
    //
    // If duration is too far in the future for what the timer supports,
    // return a smaller value, to allow the timer to be reprogrammed multiple
    // times.
    //
    // If the available menu of resolutions is such that we can wake only after
    // the intended deadline, begrudgingly return that option.
    fn pick_setting(&self, duration: zx::BootDuration) -> TimerDuration {
        assert!(self.resolutions.len() > 0, "there must be at least one supported resolution");

        // Driver does not support zero ticks, so we must accept the finest resolution duration
        // instead.
        if duration <= zx::BootDuration::ZERO {
            return TimerDuration::new(self.resolutions[0], 1);
        }

        //  0         |-------------->|<---------------|
        //  |---------+---------------+----------------+---->
        //  |---------^               |                |
        //  | best positive slack     |                |
        //  |-------------------------^ duration       |
        //  |------------------------------------------^ best negative slack.
        let mut best_positive_slack = TimerDuration::zero();
        let mut best_negative_slack = TimerDuration::max();

        if self.max_ticks == 0 {
            return TimerDuration::new(zx::BootDuration::from_millis(1), 0);
        }
        let duration_slack: TimerDuration = duration.into();

        for res1 in self.resolutions.iter() {
            let smallest_unit = TimerDuration::new(*res1, 1);
            let max_tick_at_res = TimerDuration::new(*res1, self.max_ticks);

            let smallest_slack_larger_than_duration = smallest_unit > duration_slack;
            let largest_slack_smaller_than_duration = max_tick_at_res < duration_slack;

            if smallest_slack_larger_than_duration {
                if duration_slack == TimerDuration::zero() {
                    best_negative_slack = TimerDuration::zero();
                } else if smallest_unit < best_negative_slack {
                    best_negative_slack = smallest_unit;
                }
            }
            if largest_slack_smaller_than_duration {
                if max_tick_at_res > best_positive_slack
                    || best_positive_slack == TimerDuration::zero()
                {
                    best_positive_slack = max_tick_at_res;
                }
            }

            // "Regular" case.
            if !smallest_slack_larger_than_duration && !largest_slack_smaller_than_duration {
                // Check whether duration divides evenly into the available slack options
                // for this resolution.  If it does, then that is the slack we're looking for.
                let q = duration_slack / smallest_unit;
                let d = smallest_unit * q;
                if d == duration_slack {
                    // Exact match, we can return right now.
                    return d;
                } else {
                    // Not an exact match, so q ticks is before, but q+1 is after.
                    if d > best_positive_slack {
                        best_positive_slack = TimerDuration::new_with_resolution(&smallest_unit, q);
                    }
                    let d_plus = TimerDuration::new_with_resolution(&smallest_unit, q + 1);
                    if d_plus < best_negative_slack {
                        best_negative_slack = d_plus;
                    }
                }
            }
        }

        let p_slack = duration - best_positive_slack.duration();
        let n_slack = best_negative_slack.duration() - duration;

        // Prefer waking at or after the deadline (`best_negative_slack`). Otherwise
        // single-resolution timers would wake early and then re-arm one more tick of the same
        // resolution.
        let has_finer_resolution =
            self.resolutions.iter().any(|&res| res < best_positive_slack.resolution());
        let ret = if best_negative_slack == TimerDuration::max()
            || (best_positive_slack.duration() > zx::BootDuration::ZERO
                && (has_finer_resolution || best_positive_slack.ticks() == self.max_ticks)
                && p_slack < n_slack)
        {
            best_positive_slack
        } else {
            best_negative_slack
        };
        debug!("TimerConfig: picked slack: {} for duration: {}", ret, format_duration(duration));
        assert!(
            ret.duration().into_nanos() >= 0,
            "ret: {}, p_slack: {}, n_slack: {}, orig.duration: {}\n\tbest_p_slack: {}\n\tbest_n_slack: {}\n\ttarget: {}\n\t 1: {} 2: {:?}, 3: {:?}",
            ret,
            format_duration(p_slack),
            format_duration(n_slack),
            format_duration(duration),
            best_positive_slack,
            best_negative_slack,
            duration_slack,
            p_slack != zx::BootDuration::ZERO,
            p_slack,
            zx::BootDuration::ZERO,
        );
        ret
    }
}

async fn get_timer_properties(hrtimer: &Box<dyn TimerOps>) -> TimerConfig {
    debug!("get_timer_properties: requesting timer properties.");
    hrtimer.get_timer_properties().await
}

/// Indicates how the currently armed proximate timer is backed.
#[derive(Debug)]
enum ActiveTimerKind {
    /// Armed in the hardware `hrtimer` driver (system may suspend).
    Hardware,
    /// Armed in-process with `fasync::Timer` while holding a SAG wake lease.
    Software { wake_lease: fps::LeaseToken },
}

/// The state of a single active proximate timer that we must bookkeep.
struct TimerState {
    // The task waiting for the proximate timer to expire.
    _task: fasync::Task<()>,
    // The deadline that the above task is waiting for.
    deadline: fasync::BootInstant,
    // Whether the active timer is backed by hardware or a software timer.
    kind: ActiveTimerKind,
    // Monotonic generation identifying this scheduled timer instance so stale
    // notifications from canceled/replaced timers can be ignored.
    generation: u64,
}

impl TimerState {
    fn wake_lease(&self) -> Option<&fps::LeaseToken> {
        match &self.kind {
            ActiveTimerKind::Hardware => None,
            ActiveTimerKind::Software { wake_lease } => Some(wake_lease),
        }
    }
}

/// Holds a system wake lease until an imminent alarm reaches its deadline so
/// the system does not enter suspend while the alarm is about to fire.
///
/// The lease is owned by `ImminentGuard` rather than the timer task so the
/// guard can be retargeted to an earlier imminent alarm without dropping and
/// re-acquiring the lease while another suspend blocker is still running.
struct ImminentGuard {
    deadline: fasync::BootInstant,
    keep_alive: zx::EventPair,
    _task: fasync::Task<()>,
}

impl ImminentGuard {
    fn new(
        scope: &fasync::ScopeHandle,
        mut snd: mpsc::Sender<Cmd>,
        deadline: fasync::BootInstant,
        keep_alive: zx::EventPair,
    ) -> Self {
        let _task = scope
            .spawn_local(async move {
                fasync::Timer::new(deadline).await;
                let _ = snd.send(Cmd::ExpireOverdue).await;
            })
            .into();
        Self { deadline, keep_alive, _task }
    }
}

/// The command loop for timer interaction.  All changes to the wake alarm device programming
/// come in form of commands through `cmd`.
///
/// Args:
/// - `snd`: the send end of `cmd` below, a clone is given to each spawned sub-task.
/// - `cmds``: the input queue of alarm related commands.
/// - `timer_proxy`: the FIDL API proxy for interacting with the hardware device.
/// - `inspect`: the inspect node to record loop info into.
async fn wake_timer_loop(
    scope: fasync::ScopeHandle,
    snd: mpsc::Sender<Cmd>,
    mut cmds: mpsc::Receiver<Cmd>,
    timer_proxy: Box<dyn TimerOps>,
    inspect: finspect::Node,
    utc_transform: Rc<RefCell<fxr::UtcClockTransform>>,
    activity_governor: LazyActivityGovernor,
) {
    debug!("wake_timer_loop: started");

    let mut timers = timers::Heap::new(utc_transform.clone());
    let timer_config = get_timer_properties(&timer_proxy).await;

    // Keeps the currently executing HrTimer task and its deadline/generation.
    let mut hrtimer_status: Option<TimerState> = None;
    let mut imminent_guard: Option<ImminentGuard> = None;

    // Initialize inspect properties. This must be done only once.
    //
    // Take note that these properties are updated when the `cmds` loop runs.
    // This means that repeated reads while no `cmds` activity occurs will return
    // old readings.  This is to ensure a consistent ability to replay the last
    // loop run if needed.
    let now_prop = inspect.create_int("now_ns", 0);
    let now_formatted_prop = inspect.create_string("now_formatted", "");
    let pending_timers_count_prop = inspect.create_uint("pending_timers_count", 0);
    let pending_timers_prop = inspect.create_string("pending_timers", "");
    let _deadline_histogram_prop = inspect.create_int_exponential_histogram(
        "requested_deadlines_ns",
        finspect::ExponentialHistogramParams {
            floor: 0,
            initial_step: zx::BootDuration::from_micros(1).into_nanos(),
            // Allows capturing deadlines up to dozens of days.
            step_multiplier: 10,
            buckets: 16,
        },
    );
    let slack_histogram_prop = inspect.create_int_exponential_histogram(
        "slack_ns",
        finspect::ExponentialHistogramParams {
            floor: 0,
            initial_step: zx::BootDuration::from_micros(1).into_nanos(),
            step_multiplier: 10,
            buckets: 16,
        },
    );
    let schedule_delay_prop = inspect.create_int_exponential_histogram(
        "schedule_delay_ns",
        finspect::ExponentialHistogramParams {
            floor: 0,
            initial_step: zx::BootDuration::from_micros(1).into_nanos(),
            step_multiplier: 10,
            buckets: 16,
        },
    );
    let boot_deadlines_count_prop = inspect.create_uint("boot_deadlines_count", 0);
    let utc_deadlines_count_prop = inspect.create_uint("utc_deadlines_count", 0);
    // Internals of what was programmed into the wake alarms hardware.
    let hw_node = inspect.create_child("hardware");
    let current_hw_deadline_prop = hw_node.create_string("current_deadline", "");
    let remaining_until_alarm_prop = hw_node.create_string("remaining_until_alarm", "");

    // Debug nodes for b/454085350.
    let debug_node = inspect.create_child("debug_node");
    let start_notify_setup_count = debug_node.create_int("start_notify_setup", 0);
    let start_count = debug_node.create_int("start_count", 0);
    let responder_count = debug_node.create_int("responder_count", 0);
    let stop_count = debug_node.create_int("stop", 0);
    let stop_responder_count = debug_node.create_int("stop_responder", 0);
    let stop_hrtimer_count = debug_node.create_int("stop_hrtimer", 0);
    let schedule_hrtimer_count = debug_node.create_int("schedule_hrtimer", 0);
    let alarm_count = debug_node.create_int("alarm", 0);
    let alarm_fidl_count = debug_node.create_int("alarm_fidl", 0);
    let alarm_driver_count = debug_node.create_int("alarm_driver", 0);
    let utc_update_count = debug_node.create_int("utc_update", 0);
    let status_count = debug_node.create_int("status", 0);
    let loop_count = debug_node.create_int("loop_count", 0);

    let hrtimer_node = debug_node.create_child("hrtimer");
    let mut rescheduler = Rescheduler {
        scope: &scope,
        timer_proxy: &timer_proxy,
        activity_governor: &activity_governor,
        snd: &snd,
        timer_config: &timer_config,
        next_generation: 0,
        schedule_delay_prop: &schedule_delay_prop,
        slack_histogram_prop: &slack_histogram_prop,
        hrtimer_node: &hrtimer_node,
        stop_hrtimer_count: &stop_hrtimer_count,
        schedule_hrtimer_count: &schedule_hrtimer_count,
    };

    const LRU_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(100).unwrap();
    let mut error_cache = lru::LruCache::new(LRU_CACHE_CAPACITY);

    while let Some(cmd) = cmds.next().await {
        let _i = ScopedInc::new(&loop_count);
        trace::duration!("alarms", "Cmd");
        // Use a consistent notion of "now" across commands.
        let now = fasync::BootInstant::now();
        trace::instant!("alarms", "wake_timer_loop", trace::Scope::Process, "now" => now.into_nanos());
        match cmd {
            Cmd::Start { conn_id, deadline, mode, alarm_id, responder } => {
                let _i = ScopedInc::new(&start_count);
                trace::duration!("alarms", "Cmd::Start");
                fuchsia_trace::flow_step!(
                    "alarms",
                    "hrtimer_lifecycle",
                    timers::get_trace_id(&alarm_id)
                );
                // NOTE: hold keep_alive until all work is done.
                debug!(
                    "wake_timer_loop: START alarm_id: \"{}\", conn_id: {:?}\n\tdeadline: {}\n\tnow:      {}",
                    alarm_id,
                    conn_id,
                    deadline,
                    format_timer(now.into()),
                );

                defer! {
                    let _i = ScopedInc::new(&start_notify_setup_count);
                    // This is the only option that requires further action.
                    if let Some(fta::SetMode::NotifySetupDone(ref setup_done)) = mode {
                        // Must signal once the setup is completed.
                        signal(setup_done);
                        debug!("wake_timer_loop: START: setup_done signaled");
                    }
                }
                let deadline_boot = deadline.as_boot(&*utc_transform.borrow());

                // TODO: b/444236931: re-enable.
                //// Bookkeeping, record the incidence of deadline types.
                //deadline_histogram_prop.insert((deadline_boot - now).into_nanos());
                match deadline {
                    timers::Deadline::Boot(_) => boot_deadlines_count_prop.add(1),
                    timers::Deadline::Utc(_) => utc_deadlines_count_prop.add(1),
                };

                if timers::Heap::expired(now, deadline_boot) {
                    trace::duration!("alarms", "Cmd::Start:immediate");
                    fuchsia_trace::flow_step!(
                        "alarms",
                        "hrtimer_lifecycle",
                        timers::get_trace_id(&alarm_id)
                    );
                    // A timer set into now or the past expires right away.
                    let (_lease, keep_alive) = zx::EventPair::create();
                    debug!(
                        "[{}] wake_timer_loop: bogus lease {:?}",
                        line!(),
                        keep_alive.koid().unwrap()
                    );

                    {
                        let _i1 = ScopedInc::new(&responder_count);
                        if let Err(e) = responder
                            .send(&alarm_id, Ok(keep_alive))
                            .expect("responder is always present")
                        {
                            error!(
                                "wake_timer_loop: conn_id: {conn_id:?}, alarm: {alarm_id}: could not notify, dropping: {e}",
                            );
                        } else {
                            debug!(
                                "wake_timer_loop: conn_id: {conn_id:?}, alarm: {alarm_id}: EXPIRED IMMEDIATELY\n\tdeadline({}) <= now({})\n\tfull deadline: {}",
                                format_timer(deadline_boot.into()),
                                format_timer(now.into()),
                                deadline,
                            )
                        }
                    }
                } else {
                    trace::duration!("alarms", "Cmd::Start:regular");
                    fuchsia_trace::flow_step!(
                        "alarms",
                        "hrtimer_lifecycle",
                        timers::get_trace_id(&alarm_id)
                    );
                    // A timer scheduled for the future gets inserted into the timer heap.
                    let was_empty = timers.is_empty();

                    let deadline_before = timers.peek_deadline_as_boot();
                    // On coarse hardware timers (e.g. 1 Hz RTC), an earlier head can already be
                    // overdue in software while its rounded hardware tick has not fired yet.
                    // Adding a later alarm leaves `deadline_after == deadline_before`, so flush
                    // the overdue head and program the next alarm immediately.
                    let head_expired =
                        deadline_before.is_some_and(|d| timers::Heap::expired(now, d));
                    let node = match deadline {
                        timers::Deadline::Boot(_) => {
                            timers.new_node_boot(deadline_boot, alarm_id, conn_id, responder)
                        }
                        timers::Deadline::Utc(d) => {
                            timers.new_node_utc(d, alarm_id, conn_id, responder)
                        }
                    };
                    timers.push(node);
                    let deadline_after = timers.peek_deadline_as_boot();

                    let deadline_changed = is_deadline_changed(deadline_before, deadline_after);
                    let needs_cancel =
                        hrtimer_status.is_some() && (deadline_changed || head_expired);
                    let needs_reschedule = was_empty || deadline_changed || head_expired;

                    if needs_reschedule {
                        let guard_lease = imminent_guard.as_ref().map(|g| &g.keep_alive);
                        let active_software_lease =
                            hrtimer_status.as_ref().and_then(|s| s.wake_lease());
                        let client_lease = match &mode {
                            Some(fta::SetMode::KeepAlive(lease)) => Some(lease),
                            _ => None,
                        };
                        let acquired_lease = if head_expired
                            && guard_lease.is_none()
                            && active_software_lease.is_none()
                        {
                            acquire_wake_lease(&activity_governor, WAKE_LEASE_NAME).await
                        } else {
                            None
                        };
                        let sag_lease = acquired_lease.as_ref().or(guard_lease);
                        rescheduler
                            .stop_and_reschedule(
                                &mut hrtimer_status,
                                needs_cancel,
                                &mut timers,
                                RescheduleLeases {
                                    held_sag: sag_lease,
                                    notify: sag_lease.or(client_lease),
                                },
                            )
                            .await;
                    }
                }
            }
            Cmd::StopById { timer_id, done } => {
                let _i = ScopedInc::new(&stop_count);
                defer! {
                    signal(&done);
                }
                trace::duration!("alarms", "Cmd::StopById", "alarm_id" => timer_id.alarm());
                fuchsia_trace::flow_step!(
                    "alarms",
                    "hrtimer_lifecycle",
                    timers::get_trace_id(&timer_id.alarm())
                );
                debug!("wake_timer_loop: STOP timer: {}", timer_id);
                let deadline_before = timers.peek_deadline_as_boot();

                if let Some(timer_node) = timers.remove_by_id(&timer_id) {
                    let deadline_after = timers.peek_deadline_as_boot();

                    {
                        let _i = ScopedInc::new(&stop_responder_count);
                        if let Some(res) = timer_node
                            .get_responder()
                            .send(timer_node.id().alarm(), Err(fta::WakeAlarmsError::Dropped))
                        {
                            // We must reply to the responder to keep the connection open.
                            res.expect("infallible");
                        }
                    }
                    if is_deadline_changed(deadline_before, deadline_after) {
                        // Reuse Timekeeper's own SAG wake lease (canceled software-timer lease
                        // or active guard lease) when present; otherwise `notify_all` provides
                        // a placeholder lease if any alarm expires immediately.
                        let guard_lease = imminent_guard.as_ref().map(|g| &g.keep_alive);
                        // Cancel the prior wait task and active timer if present (retaining any
                        // software-timer wake lease across rescheduling), then reschedule if
                        // another alarm remains.
                        let cancel = hrtimer_status.is_some();
                        rescheduler
                            .stop_and_reschedule(
                                &mut hrtimer_status,
                                cancel,
                                &mut timers,
                                RescheduleLeases::sag(guard_lease),
                            )
                            .await;
                    }
                } else {
                    // Imminent: the soonest to trigger, based on its timeline.
                    debug!("wake_timer_loop: STOP: removed non-imminent timer: {}", timer_id);
                }
            }
            Cmd::Alarm { expired_deadline, keep_alive, generation } => {
                let _i = ScopedInc::new(&alarm_count);

                trace::duration!("alarms", "Cmd::Alarm");
                let Some(state) = hrtimer_status.take_if(|s| s.generation == generation) else {
                    debug!(
                        "wake_timer_loop: ignoring stale Alarm (generation={generation}, deadline={})",
                        format_timer(expired_deadline.into()),
                    );
                    // Stale notifications leave timers, guards, and inspect state unchanged.
                    continue;
                };
                let (was_hardware, software_lease) = match state.kind {
                    ActiveTimerKind::Hardware => (true, None),
                    ActiveTimerKind::Software { wake_lease } => (false, Some(wake_lease)),
                };
                debug!(
                    "wake_timer_loop: ALARM!!! reached deadline: {}, wakey-wakey! {:?}",
                    format_timer(expired_deadline.into()),
                    keep_alive.koid().unwrap(),
                );
                // Expire all eligible alarms at `now`. On coarse hardware timers (e.g., 1 Hz RTC
                // with unknown sub-second phase) or multi-resolution timers, hardware may wake
                // before the requested deadline.
                let expired_count =
                    notify_all(&mut timers, Some(&keep_alive), now, None, &slack_histogram_prop)
                        .expect("notification succeeds");
                if was_hardware && expired_count == 0 {
                    // Early hardware wake: reset hardware timer state before re-evaluating.
                    debug!("wake_timer_loop: no expired alarms, reset hrtimer state");
                    {
                        let _i = ScopedInc::new(&stop_hrtimer_count);
                        log_long_op!(stop_hrtimer(&timer_proxy, &timer_config));
                    }
                    let now_after_stop = fasync::BootInstant::now();
                    let expired_after_stop = notify_all(
                        &mut timers,
                        Some(&keep_alive),
                        now_after_stop,
                        None,
                        &slack_histogram_prop,
                    )
                    .expect("notification succeeds");
                    if expired_after_stop == 0
                        && let Some(head) = timers.peek_deadline_as_boot()
                        && head < now_after_stop + SUSPEND_GUARD
                        && (imminent_guard.is_some() || !is_eventpair_peer_closed(&keep_alive))
                    {
                        // Hand the already-held live hrtimer wake lease directly to
                        // `ImminentGuard` instead of re-arming another coarse hardware tick or
                        // dropping the lease into a `BeforeSuspend` abort. If a guard is already
                        // active, preserve its existing lease without a gap; the end-of-loop block
                        // retargets if needed. If `keep_alive` is already peer-closed and no guard
                        // exists, fall through to reschedule so a live wake lease is acquired or
                        // hardware is re-armed.
                        if imminent_guard.is_none() {
                            debug!(
                                "wake_timer_loop: early wake holding hrtimer wake lease until {}",
                                format_timer(head.into()),
                            );
                            imminent_guard =
                                Some(ImminentGuard::new(&scope, snd.clone(), head, keep_alive));
                        }
                        // Leave `hrtimer_status = None` while `ImminentGuard` keeps the system
                        // awake until `head`.
                    } else {
                        let guard_lease = imminent_guard.as_ref().map(|g| &g.keep_alive);
                        hrtimer_status = rescheduler
                            .reschedule(
                                &mut timers,
                                RescheduleLeases {
                                    held_sag: guard_lease,
                                    notify: Some(&keep_alive),
                                },
                            )
                            .await;
                    }
                } else {
                    let guard_lease = imminent_guard.as_ref().map(|g| &g.keep_alive);
                    let held_sag_lease = software_lease.as_ref().or(guard_lease);
                    hrtimer_status = rescheduler
                        .reschedule(
                            &mut timers,
                            RescheduleLeases {
                                held_sag: held_sag_lease,
                                notify: Some(&keep_alive),
                            },
                        )
                        .await;
                }
                drop(software_lease);
            }
            Cmd::AlarmFidlError { expired_deadline, error, generation } => {
                let _i = ScopedInc::new(&alarm_fidl_count);

                trace::duration!("alarms", "Cmd::AlarmFidlError");
                let Some(active) = hrtimer_status.take_if(|s| s.generation == generation) else {
                    debug!(
                        "wake_timer_loop: ignoring stale AlarmFidlError (generation={generation}): {error}"
                    );
                    // Stale notifications leave timers, guards, and inspect state unchanged.
                    continue;
                };
                let error_string = format!("{}", error);
                if !error_cache.contains(&error_string) {
                    warn!(
                        "wake_timer_loop: FIDL error: {}, deadline: {}, scheduled_at: {}, now: {}",
                        error,
                        format_timer(active.deadline.into()),
                        format_timer(expired_deadline.into()),
                        format_timer(now.into()),
                    );
                    error_cache.put(error_string, ());
                }
                // Reuse the active guard wake lease if present; otherwise we do
                // not hold a wake lease and the system may sleep before we
                // schedule a new timer.
                let guard_lease = imminent_guard.as_ref().map(|g| &g.keep_alive);
                notify_all(
                    &mut timers,
                    guard_lease,
                    now,
                    Some(TimerOpsError::Fidl(error)),
                    &slack_histogram_prop,
                )
                .expect("notification succeeds");
                hrtimer_status =
                    rescheduler.reschedule(&mut timers, RescheduleLeases::sag(guard_lease)).await;
            }
            Cmd::AlarmDriverError {
                expired_deadline,
                error,
                timer_config_id,
                resolution_nanos,
                ticks,
                generation,
            } => {
                let _i = ScopedInc::new(&alarm_driver_count);

                trace::duration!("alarms", "Cmd::AlarmDriverError");
                let Some(active) = hrtimer_status.take_if(|s| s.generation == generation) else {
                    debug!(
                        "wake_timer_loop: ignoring stale AlarmDriverError (generation={generation}): {error:?}"
                    );
                    // Stale notifications leave timers, guards, and inspect state unchanged.
                    continue;
                };
                // Reuse the active guard wake lease if present; otherwise we do
                // not hold a wake lease and the system may sleep before we
                // schedule a new timer.
                let guard_lease = imminent_guard.as_ref().map(|g| &g.keep_alive);
                notify_all(
                    &mut timers,
                    guard_lease,
                    now,
                    Some(TimerOpsError::Driver(error)),
                    &slack_histogram_prop,
                )
                .expect("notification succeeds");
                match error {
                    fidl_fuchsia_hardware_hrtimer::DriverError::Canceled => {
                        let error_key = format!("driver:{error:?}");
                        if !error_cache.contains(&error_key) {
                            warn!(
                                "wake_timer_loop: unexpected CANCELED timer (deadline={}, scheduled_at={}, now={})",
                                format_timer(active.deadline.into()),
                                format_timer(expired_deadline.into()),
                                format_timer(now.into()),
                            );
                            error_cache.put(error_key, ());
                        }
                    }
                    _ => {
                        error!(
                            "wake_timer_loop: DRIVER SAYS: {:?}, deadline: {}, scheduled_at: {}, now: {}\n\ttimer_id={}\n\tresolution={}\n\tticks={}",
                            error,
                            format_timer(active.deadline.into()),
                            format_timer(expired_deadline.into()),
                            format_timer(now.into()),
                            timer_config_id,
                            resolution_nanos,
                            ticks,
                        );
                    }
                }
                hrtimer_status =
                    rescheduler.reschedule(&mut timers, RescheduleLeases::sag(guard_lease)).await;
            }
            Cmd::UtcUpdated { transform } => {
                let _i = ScopedInc::new(&utc_update_count);

                trace::duration!("alarms", "Cmd::UtcUpdated");
                debug!("wake_timer_loop: applying new clock transform: {transform:?}");

                // Assigning to this shared reference updates the deadlines of all
                // UTC timers.
                *utc_transform.borrow_mut() = transform;

                // Reschedule the proximate timer with the now-current deadline if there is an
                // active timer or imminent guard (which may be holding the head alarm without an
                // armed hardware timer after an early wake).
                if hrtimer_status.is_some() || imminent_guard.is_some() {
                    let guard_lease = imminent_guard.as_ref().map(|g| &g.keep_alive);
                    let cancel = hrtimer_status.is_some();
                    rescheduler
                        .stop_and_reschedule(
                            &mut hrtimer_status,
                            cancel,
                            &mut timers,
                            RescheduleLeases::sag(guard_lease),
                        )
                        .await;
                }
            }
            Cmd::BeforeSuspend { done } => {
                trace::duration!("alarms", "Cmd::BeforeSuspend");
                defer! {
                    let _ = done.send(());
                }

                if let Some(head) = timers.peek_deadline_as_boot() {
                    let head_expired = timers::Heap::expired(now, head);
                    let head_guarded = imminent_guard.as_ref().map(|g| g.deadline) == Some(head);
                    let hw_unscheduled =
                        !head_guarded && hrtimer_status.as_ref().map(|s| s.deadline) != Some(head);
                    let need_guard = head < now + SUSPEND_GUARD && !head_guarded;
                    let need_initial_lease =
                        (head_expired && !head_guarded) || hw_unscheduled || need_guard;

                    let guard_lease = imminent_guard.as_ref().map(|g| &g.keep_alive);
                    let software_lease = hrtimer_status.as_ref().and_then(|s| s.wake_lease());
                    let mut real_lease = if need_initial_lease {
                        software_lease.or(guard_lease).map(|l| {
                            l.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("infallible")
                        })
                    } else {
                        None
                    };
                    let mut attempted_acquire = false;
                    if need_initial_lease && real_lease.is_none() {
                        attempted_acquire = true;
                        real_lease = acquire_wake_lease(&activity_governor, WAKE_LEASE_NAME).await;
                    }

                    if head_expired || hw_unscheduled {
                        debug!(
                            "wake_timer_loop: BeforeSuspend flush head={} now={} exp={} unsched={}",
                            format_timer(head.into()),
                            format_timer(now.into()),
                            head_expired,
                            hw_unscheduled,
                        );
                        let cancel = hrtimer_status.is_some();
                        rescheduler
                            .stop_and_reschedule(
                                &mut hrtimer_status,
                                cancel,
                                &mut timers,
                                RescheduleLeases::sag(real_lease.as_ref().or(guard_lease)),
                            )
                            .await;
                    }

                    let now_after = fasync::BootInstant::now();
                    if let Some(next_head) = timers.peek_deadline_as_boot()
                        && next_head < now_after + SUSPEND_GUARD
                        && imminent_guard.is_none()
                    {
                        if real_lease.is_none() {
                            real_lease =
                                hrtimer_status.as_ref().and_then(|s| s.wake_lease()).map(|l| {
                                    l.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("infallible")
                                });
                        }
                        if real_lease.is_none() && !attempted_acquire {
                            real_lease =
                                acquire_wake_lease(&activity_governor, WAKE_LEASE_NAME).await;
                        }
                        if let Some(keep_alive) = real_lease {
                            debug!(
                                "wake_timer_loop: BeforeSuspend holding wake lease until {}",
                                format_timer(next_head.into()),
                            );
                            imminent_guard = Some(ImminentGuard::new(
                                &scope,
                                snd.clone(),
                                next_head,
                                keep_alive,
                            ));
                        }
                    }
                }
            }
            Cmd::ExpireOverdue => {
                trace::duration!("alarms", "Cmd::ExpireOverdue");
                if let Some(guard) = imminent_guard.as_ref()
                    && timers.peek_deadline_as_boot().is_some_and(|d| timers::Heap::expired(now, d))
                {
                    let cancel = hrtimer_status.is_some();
                    rescheduler
                        .stop_and_reschedule(
                            &mut hrtimer_status,
                            cancel,
                            &mut timers,
                            RescheduleLeases::sag(Some(&guard.keep_alive)),
                        )
                        .await;
                }
            }
        }

        // Keep the active guard lease alive if a command moved the head to another imminent alarm
        // (e.g., `Cmd::Start` inserting an earlier < 2 s alarm while another suspend blocker is
        // still inside `BeforeSuspend`), retargeting the timer without closing `keep_alive`.
        if let Some(guard) = imminent_guard.take() {
            let now_after = fasync::BootInstant::now();
            match timers.peek_deadline_as_boot() {
                Some(head) if head == guard.deadline => {
                    imminent_guard = Some(guard);
                }
                Some(head) if head < guard.deadline || head < now_after + SUSPEND_GUARD => {
                    imminent_guard =
                        Some(ImminentGuard::new(&scope, snd.clone(), head, guard.keep_alive));
                }
                _ => {}
            }
        }

        {
            let _i = ScopedInc::new(&status_count);

            // Print and record diagnostics after each iteration, record the
            // duration for performance awareness.  Note that iterations happen
            // only occasionally, so these stats can remain unchanged for a long
            // time.
            trace::duration!("timekeeper", "inspect");
            now_prop.set(now.into_nanos());
            let now_formatted = format_timer(now.into());
            debug!("wake_timer_loop: now:                             {}", now_formatted);
            now_formatted_prop.set(&now_formatted);

            let pending_timers_count: u64 =
                timers.timer_count().try_into().expect("always convertible");
            debug!("wake_timer_loop: currently pending timer count:   {}", pending_timers_count);
            pending_timers_count_prop.set(pending_timers_count);

            let pending_timers = format!("{}", timers);
            debug!("wake_timer_loop: currently pending timers:        \n\t{}", timers);
            pending_timers_prop.set(&pending_timers);

            let current_deadline: String = hrtimer_status
                .as_ref()
                .map(|s| format!("{}", format_timer(s.deadline.into())))
                .unwrap_or_else(|| "(none)".into());
            debug!("wake_timer_loop: current hardware timer deadline: {:?}", current_deadline);
            current_hw_deadline_prop.set(&current_deadline);

            let remaining_duration_until_alarm = hrtimer_status
                .as_ref()
                .map(|s| format!("{}", format_duration((s.deadline - now).into())))
                .unwrap_or_else(|| "(none)".into());
            debug!(
                "wake_timer_loop: remaining duration until alarm:  {}",
                remaining_duration_until_alarm
            );
            remaining_until_alarm_prop.set(&remaining_duration_until_alarm);
            debug!("---");
        }
    }

    // Prod code should not see this loop ever exiting. the wake alarm manager
    // should run forever.
    log::info!("wake_timer_loop: exiting. This is only correct in test code.");
}

/// Wake leases threaded into [`Rescheduler`] operations.
#[derive(Clone, Copy)]
struct RescheduleLeases<'a> {
    /// A real SAG wake lease currently held by Timekeeper (e.g., from an active
    /// `imminent_guard`, a stopped/expired software timer, or an explicit
    /// `acquire_wake_lease` call). Eligible to be duplicated for sub-resolution
    /// software timers as well as expired-alarm notifications.
    held_sag: Option<&'a zx::EventPair>,
    /// Lease to duplicate when notifying expired alarms (e.g., an hrtimer
    /// driver's `keep_alive` or a client's `SetMode::KeepAlive` token when no
    /// SAG wake lease is held). Falls back to `held_sag`, or a closed
    /// placeholder if both are `None`; never reused as a SAG wake lease.
    notify: Option<&'a zx::EventPair>,
}

impl<'a> RescheduleLeases<'a> {
    fn sag(lease: Option<&'a zx::EventPair>) -> Self {
        Self { held_sag: lease, notify: lease }
    }
}

struct Rescheduler<'a> {
    scope: &'a fasync::ScopeHandle,
    timer_proxy: &'a Box<dyn TimerOps>,
    activity_governor: &'a LazyActivityGovernor,
    snd: &'a mpsc::Sender<Cmd>,
    timer_config: &'a TimerConfig,
    next_generation: u64,
    schedule_delay_prop: &'a finspect::IntExponentialHistogramProperty,
    slack_histogram_prop: &'a finspect::IntExponentialHistogramProperty,
    hrtimer_node: &'a finspect::Node,
    stop_hrtimer_count: &'a IntProperty,
    schedule_hrtimer_count: &'a IntProperty,
}

impl<'a> Rescheduler<'a> {
    /// Schedules the earliest timer in `timers`, expiring any timers whose deadline
    /// has passed either before or during timer setup.
    ///
    /// When the proximate alarm's remaining duration is finer than the hardware
    /// timer's finest resolution, this duplicates `leases.held_sag` (or an already
    /// retained lease) if available, otherwise acquiring a SAG wake lease and
    /// arming an in-process `fasync::Timer` instead of rounding up to a full
    /// hardware tick. If a wake lease cannot be acquired, it falls back to the
    /// hardware timer to preserve suspend-wake guarantees.
    ///
    /// Note: When called from contexts that do not hold a real wake lease (such as
    /// `StopById` or `UtcUpdated` without an active `imminent_guard` or canceled
    /// software timer), `leases.notify` and `leases.held_sag` are `None` and
    /// `notify_all` provides a closed placeholder lease if any alarm expires
    /// immediately, matching `Start`.
    async fn reschedule(
        &mut self,
        timers: &mut timers::Heap,
        leases: RescheduleLeases<'_>,
    ) -> Option<TimerState> {
        let mut retained_wake_lease: Option<fps::LeaseToken> = None;
        loop {
            let now = fasync::BootInstant::now();
            let active_lease = retained_wake_lease.as_ref().or(leases.notify).or(leases.held_sag);
            notify_all(timers, active_lease, now, None, self.slack_histogram_prop)
                .expect("notification succeeds");

            let Some(deadline) = timers.peek_deadline_as_boot() else {
                return None;
            };

            let generation = self.next_generation;
            self.next_generation = self.next_generation.wrapping_add(1);

            let timeout = std::cmp::max(zx::BootDuration::ZERO, deadline - now);
            let (schedule_now, software_state) = if self.timer_config.is_sub_resolution(timeout) {
                let sub_resolution_lease =
                    if let Some(lease) = retained_wake_lease.as_ref().or(leases.held_sag) {
                        Some(lease.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("infallible"))
                    } else {
                        acquire_wake_lease(self.activity_governor, SUB_RESOLUTION_LEASE_NAME).await
                    };
                let now_after_acquire = fasync::BootInstant::now();
                if timers::Heap::expired(now_after_acquire, deadline) {
                    debug!(
                        "Rescheduler::reschedule: deadline {} expired during {} wake lease acquisition (now: {}), triggering immediately",
                        format_timer(deadline.into()),
                        if sub_resolution_lease.is_some() { "sub-resolution" } else { "failed" },
                        format_timer(now_after_acquire.into()),
                    );
                    if let Some(wake_lease) = sub_resolution_lease {
                        retained_wake_lease = Some(wake_lease);
                    }
                    continue;
                }
                let software_state = sub_resolution_lease.map(|wake_lease| {
                    schedule_software_timer(
                        self.scope.clone(),
                        now_after_acquire,
                        deadline,
                        generation,
                        wake_lease,
                        self.snd.clone(),
                    )
                });
                (now_after_acquire, software_state)
            } else {
                (now, None)
            };

            let state = match software_state {
                Some(state) => state,
                None => {
                    schedule_hrtimer(
                        self.scope.clone(),
                        schedule_now,
                        self.timer_proxy,
                        deadline,
                        generation,
                        self.snd.clone(),
                        self.timer_config,
                        self.schedule_delay_prop,
                        self.hrtimer_node,
                    )
                    .await
                }
            };

            let now_after = fasync::BootInstant::now();
            if !timers::Heap::expired(now_after, deadline) {
                return Some(state);
            }

            debug!(
                "Rescheduler::reschedule: deadline {} expired during scheduling (now: {}), triggering immediately",
                format_timer(deadline.into()),
                format_timer(now_after.into()),
            );
            // Drop `state` (canceling its task) and either stop the hardware timer
            // or retain any newly acquired software wake lease so the next
            // iteration's `notify_all` hands it to the expired alarm(s).
            if let Some(wake_lease) =
                stop_active_timer(Some(state), self.timer_proxy, self.timer_config).await
            {
                retained_wake_lease = Some(wake_lease);
            }
        }
    }

    async fn stop_and_reschedule(
        &mut self,
        hrtimer_status: &mut Option<TimerState>,
        cancel: bool,
        timers: &mut timers::Heap,
        leases: RescheduleLeases<'_>,
    ) {
        let stopped_lease = if cancel {
            let _i = ScopedInc::new(self.stop_hrtimer_count);
            stop_active_timer(hrtimer_status.take(), self.timer_proxy, self.timer_config).await
        } else {
            None
        };
        let _i = ScopedInc::new(self.schedule_hrtimer_count);
        let held_sag = stopped_lease.as_ref().or(leases.held_sag);
        let notify = stopped_lease.as_ref().or(leases.notify).or(held_sag);
        *hrtimer_status = self.reschedule(timers, RescheduleLeases { held_sag, notify }).await;
        drop(stopped_lease);
    }
}

/// Schedules an in-process software timer backed by a held SAG wake lease for
/// an alarm whose deadline is finer than the hardware timer's resolution.
fn schedule_software_timer(
    scope: fasync::ScopeHandle,
    now: fasync::BootInstant,
    deadline: fasync::BootInstant,
    generation: u64,
    wake_lease: fps::LeaseToken,
    mut command_send: mpsc::Sender<Cmd>,
) -> TimerState {
    let timeout = std::cmp::max(zx::BootDuration::ZERO, deadline - now);
    trace::duration!("alarms", "schedule_software_timer", "timeout" => timeout.into_nanos());
    debug!(
        "schedule_software_timer:\n\tnow: {}\n\tdeadline: {}\n\ttimeout: {}",
        format_timer(now.into()),
        format_timer(deadline.into()),
        format_duration(timeout),
    );
    trace::instant!(
        "alarms",
        "software_timer:programmed",
        trace::Scope::Process,
        "timeout_ns" => timeout.into_nanos()
    );
    let task_wake_lease = wake_lease.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("infallible");
    let task = scope
        .spawn_local(async move {
            fasync::Timer::new(deadline).await;
            trace::instant!("alarms", "software_timer:expired", trace::Scope::Process);
            debug!("software_timer_task: expired at deadline: {}", format_timer(deadline.into()));
            if let Err(e) = command_send
                .send(Cmd::Alarm {
                    expired_deadline: deadline,
                    keep_alive: task_wake_lease,
                    generation,
                })
                .await
            {
                warn!("software_timer_task: failed to send Alarm command: {:?}", e);
            }
        })
        .into();
    TimerState { _task: task, deadline, kind: ActiveTimerKind::Software { wake_lease }, generation }
}
/// Schedules a wake alarm.
///
/// # Args:
///
/// - `scope`: used to spawn async tasks.
/// - `now`: the time instant used as the value of current instant.
/// - `hrtimer`: the proxy for the hrtimer device driver.
/// - `deadline`: the time instant in the future at which the alarm should fire.
/// - `generation`: monotonic identifier for this scheduled timer instance.
/// - `command_send`: the sender channel to use when the timer expires.
/// - `timer_config`: a configuration of the hardware timer showing supported resolutions and
///   max tick value.
/// - `schedule_delay_histogram`: inspect instrumentation.
/// - `debug_node`: used for keeping debug counters.
async fn schedule_hrtimer(
    scope: fasync::ScopeHandle,
    now: fasync::BootInstant,
    hrtimer: &Box<dyn TimerOps>,
    deadline: fasync::BootInstant,
    generation: u64,
    mut command_send: mpsc::Sender<Cmd>,
    timer_config: &TimerConfig,
    _schedule_delay_histogram: &finspect::IntExponentialHistogramProperty,
    debug_node: &finspect::Node,
) -> TimerState {
    let timeout = std::cmp::max(zx::BootDuration::ZERO, deadline - now);
    trace::duration!("alarms", "schedule_hrtimer", "timeout" => timeout.into_nanos());
    // When signaled, the hrtimer has been scheduled.
    let hrtimer_scheduled = zx::Event::create();

    let schedule_count = debug_node.create_int("schedule", 0);
    let hrtimer_wait_count = debug_node.create_int("hrtimer_wait", 0);
    let wait_signaled_count = debug_node.create_int("wait_signaled", 0);

    let _sc = ScopedInc::new(&schedule_count);

    debug!(
        "schedule_hrtimer:\n\tnow: {}\n\tdeadline: {}\n\ttimeout: {}",
        format_timer(now.into()),
        format_timer(deadline.into()),
        format_duration(timeout),
    );

    let slack = timer_config.pick_setting(timeout);
    let resolution_nanos = slack.resolution.into_nanos();
    // The driver will reject "0" ticks, even though it probably shouldn't. See for details:
    // b/437177931.
    let useful_ticks = std::cmp::max(MIN_USEFUL_TICKS, slack.ticks());

    trace::instant!("alarms", "hrtimer:programmed",
        trace::Scope::Process,
        "resolution_ns" => resolution_nanos,
        "ticks" => useful_ticks
    );
    let timer_config_id = timer_config.id;
    let start_and_wait_fut = {
        let _sc = ScopedInc::new(&hrtimer_wait_count);
        hrtimer.start_and_wait(
            timer_config.id,
            &ffhh::Resolution::Duration(resolution_nanos),
            useful_ticks,
            hrtimer_scheduled.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("infallible"),
        )
    };

    let hrtimer_scheduled_if_error =
        hrtimer_scheduled.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("infallible");
    let hrtimer_task = scope.spawn_local(async move {
        debug!("hrtimer_task: waiting for hrtimer driver response");
        trace::instant!("alarms", "hrtimer:started", trace::Scope::Process);
        let response = start_and_wait_fut.await;
        trace::instant!("alarms", "hrtimer:response", trace::Scope::Process);
        match response {
            Err(TimerOpsError::Fidl(e)) => {
                defer! {
                    // Allow hrtimer_scheduled to proceed anyways.
                    signal(&hrtimer_scheduled_if_error);
                }
                trace::instant!("alarms", "hrtimer:response:fidl_error", trace::Scope::Process);
                command_send
                    .start_send(Cmd::AlarmFidlError { expired_deadline: now, error: e, generation })
                    .unwrap();
                // BAD: no way to keep alive.
            }
            Err(TimerOpsError::Driver(e)) => {
                defer! {
                    // This should be idempotent if the error occurs after
                    // the timer was scheduled.
                    signal(&hrtimer_scheduled_if_error);
                }
                let driver_error_str = format!("{:?}", e);
                trace::instant!("alarms", "hrtimer:response:driver_error", trace::Scope::Process, "error" => &driver_error_str[..]);
                // This is very common. For example, a "timer canceled" event
                // will result in this code path being hit.
                debug!("schedule_hrtimer: hrtimer driver error: {:?}", e);
                command_send
                    .start_send(Cmd::AlarmDriverError {
                        expired_deadline: now,
                        error: e,
                        timer_config_id,
                        resolution_nanos,
                        ticks: useful_ticks,
                        generation,
                    })
                    .unwrap();
                // BAD: no way to keep alive.
            }
            Ok(keep_alive) => {
                trace::instant!("alarms", "hrtimer:response:alarm", trace::Scope::Process);
                debug!("hrtimer: got alarm response: {:?}", keep_alive);
                // May trigger sooner than the deadline.
                command_send
                    .start_send(Cmd::Alarm { expired_deadline: deadline, keep_alive, generation })
                    .unwrap();
            }
        }
        debug!("hrtimer_task: exiting task.");
        trace::instant!("alarms", "hrtimer:task_exit", trace::Scope::Process);
    }).into();
    debug!("schedule_hrtimer: waiting for event to be signaled");

    {
        let _i = ScopedInc::new(&wait_signaled_count);
        // We must wait here to ensure that the wake alarm has been scheduled.
        log_long_op!(wait_signaled(&hrtimer_scheduled));
    }

    let now_after_signaled = fasync::BootInstant::now();
    let duration_until_scheduled: zx::BootDuration = (now_after_signaled - now).into();
    if duration_until_scheduled > zx::BootDuration::from_nanos(LONG_DELAY_NANOS) {
        trace::duration!("alarms", "schedule_hrtimer:unusual_duration",
            "duration" => duration_until_scheduled.into_nanos());
        warn!(
            "unusual duration until hrtimer scheduled: {}",
            format_duration(duration_until_scheduled)
        );
    }
    // TODO: b/444236931: re-enable.
    //schedule_delay_histogram.insert(duration_until_scheduled.into_nanos());
    debug!("schedule_hrtimer: hrtimer wake alarm has been scheduled.");
    TimerState { _task: hrtimer_task, deadline, kind: ActiveTimerKind::Hardware, generation }
}

/// Notify all `timers` that `reference_instant` has been reached.
///
/// The notified `timers` are removed from the list of timers to notify.
///
/// Args:
/// - `timers`: the collection of currently available timers.
/// - `lease_prototype`: an optional EventPair used as a wake lease. If `None`,
///   a closed placeholder EventPair is created lazily for each notified alarm.
/// - `reference_instant`: the time instant used as a reference for alarm notification.
/// - `timer_ops_error`: if set, this is the error that happened while attempting to
///   schedule or trigger a timer in hardware.
fn notify_all(
    timers: &mut timers::Heap,
    lease_prototype: Option<&zx::EventPair>,
    reference_instant: fasync::BootInstant,
    timer_ops_error: Option<TimerOpsError>,
    _unusual_slack_histogram: &finspect::IntExponentialHistogramProperty,
) -> Result<usize> {
    trace::duration!("alarms", "notify_all");
    let now = fasync::BootInstant::now();
    let mut expired = 0;
    while let Some(timer_node) = timers.maybe_expire_earliest(reference_instant) {
        expired += 1;
        // How much later than requested did the notification happen.
        let deadline = timer_node.get_boot_deadline();
        let alarm = timer_node.id().alarm();
        let alarm_id = alarm.to_string();
        trace::duration!("alarms", "notify_all:notified", "alarm_id" => &*alarm_id);
        fuchsia_trace::flow_step!("alarms", "hrtimer_lifecycle", timers::get_trace_id(&alarm_id));
        let conn_id = timer_node.id().conn.clone();
        let slack: zx::BootDuration = deadline - now;
        if slack < zx::BootDuration::from_nanos(-LONG_DELAY_NANOS) {
            trace::duration!("alarms", "schedule_hrtimer:unusual_slack", "slack" => slack.into_nanos());
            // This alarm triggered noticeably later than it should have.
            warn!(
                "alarm id: {} had an unusually large slack: {}",
                alarm_id,
                format_duration(slack)
            );
        }
        if slack < zx::BootDuration::ZERO {
            // TODO: b/444236931: re-enable.
            //unusual_slack_histogram.insert(-slack.into_nanos());
        }
        if let Some(ref err) = timer_ops_error {
            // Canceled timers are getting notified with alarm, but not other
            // errors.
            if !err.is_canceled() {
                timer_node.get_responder().send(alarm, Err(err.clone().into()));
                continue;
            }
        }
        debug!(
            concat!(
                "wake_alarm_loop: ALARM alarm_id: \"{}\"\n\tdeadline: {},\n\tconn_id: {:?},\n\t",
                "reference_instant: {},\n\tnow: {},\n\tslack: {}",
            ),
            alarm_id,
            format_timer(deadline.into()),
            conn_id,
            format_timer(reference_instant.into()),
            format_timer(now.into()),
            format_duration(slack),
        );
        let lease = match lease_prototype {
            Some(prototype) => {
                prototype.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("infallible")
            }
            None => {
                let (_placeholder_lease, peer) = zx::EventPair::create();
                debug!("bogus lease: {:?} [{}:{}]", peer.koid().unwrap(), file!(), line!());
                peer
            }
        };
        trace::instant!("alarms", "notify", trace::Scope::Process, "alarm_id" => &alarm_id[..], "conn_id" => conn_id);
        if let Some(Err(e)) = timer_node.get_responder().send(alarm, Ok(lease)) {
            error!("could not signal responder: {:?}", e);
        }
        trace::instant!("alarms", "notified", trace::Scope::Process);
    }
    trace::instant!("alarms", "notify", trace::Scope::Process, "expired_count" => expired);
    debug!("notify_all: expired count: {}", expired);
    Ok(expired)
    // A new timer is not scheduled yet here.
}

/// Connects to the high resolution timer device driver.
///
/// This function watches the hrtimer service and connects to the first
/// available hrtimer device.
///
/// # Returns
/// A `Result` containing a `ffhh::DeviceProxy` on success, or an error if
/// the connection fails.
pub async fn connect_to_hrtimer_async() -> Result<ffhh::DeviceProxy> {
    debug!("connect_to_hrtimer: trying service");
    let service = Service::open(ffhh::ServiceMarker).context("failed to open hrtimer service")?;
    let instance = service.watch_for_any().await.context("no hrtimer devices found")?;
    instance.connect_to_device().context("failed to connect to hrtimer device")
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use diagnostics_assertions::{AnyProperty, assert_data_tree};
    use fuchsia_async::TestExecutor;
    use futures::select;
    use std::pin::pin;
    use test_case::test_case;
    use test_util::{assert_gt, assert_lt};

    fn fake_wake_lease() -> fidl_fuchsia_power_system::LeaseToken {
        let (_lease, peer) = zx::EventPair::create();
        peer
    }

    #[test]
    fn timer_duration_no_overflow() {
        let duration1 = TimerDuration {
            resolution: zx::BootDuration::from_seconds(100_000_000),
            ticks: u64::MAX,
        };
        let duration2 = TimerDuration {
            resolution: zx::BootDuration::from_seconds(110_000_000),
            ticks: u64::MAX,
        };
        assert_eq!(duration1, duration1);
        assert_eq!(duration2, duration2);

        assert_lt!(duration1, duration2);
        assert_gt!(duration2, duration1);
    }

    #[test_case(
        TimerDuration::new(zx::BootDuration::from_nanos(1), 1),
        TimerDuration::new(zx::BootDuration::from_nanos(1), 1)
    )]
    #[test_case(
        TimerDuration::new(zx::BootDuration::from_nanos(1), 10),
        TimerDuration::new(zx::BootDuration::from_nanos(10), 1)
    )]
    #[test_case(
        TimerDuration::new(zx::BootDuration::from_nanos(10), 1),
        TimerDuration::new(zx::BootDuration::from_nanos(1), 10)
    )]
    #[test_case(
        TimerDuration::new(zx::BootDuration::from_micros(1), 1),
        TimerDuration::new(zx::BootDuration::from_nanos(1), 1000)
    )]
    fn test_slack_eq(one: TimerDuration, other: TimerDuration) {
        assert_eq!(one, other);
    }

    #[test_case(
        TimerDuration::new(zx::BootDuration::from_nanos(1), 1),
        TimerDuration::new(zx::BootDuration::from_nanos(1), 2)
    )]
    #[test_case(
        TimerDuration::new(zx::BootDuration::from_nanos(1), 1),
        TimerDuration::new(zx::BootDuration::from_nanos(10), 1)
    )]
    fn test_slack_lt(one: TimerDuration, other: TimerDuration) {
        assert_lt!(one, other);
    }

    #[test_case(
        TimerDuration::new(zx::BootDuration::from_nanos(1), 2),
        TimerDuration::new(zx::BootDuration::from_nanos(1), 1)
    )]
    #[test_case(
        TimerDuration::new(zx::BootDuration::from_nanos(10), 1),
        TimerDuration::new(zx::BootDuration::from_nanos(1), 1)
    )]
    fn test_slack_gt(one: TimerDuration, other: TimerDuration) {
        assert_gt!(one, other);
    }

    #[test_case(
        vec![zx::BootDuration::from_nanos(1)],
        100,
        zx::BootDuration::from_nanos(0),
        TimerDuration::new(zx::BootDuration::from_nanos(1), 1) ; "0ns becomes 1ns"
    )]
    #[test_case(
        vec![zx::BootDuration::from_nanos(1)],
        100,
        zx::BootDuration::from_nanos(50),
        TimerDuration::new(zx::BootDuration::from_nanos(1), 50) ; "Exact at 50x1ns"
    )]
    #[test_case(
        vec![zx::BootDuration::from_nanos(2)],
        100,
        zx::BootDuration::from_nanos(50),
        TimerDuration::new(zx::BootDuration::from_nanos(2), 25) ; "Exact at 25x2ns"
    )]
    #[test_case(
        vec![zx::BootDuration::from_nanos(3)],
        100,
        zx::BootDuration::from_nanos(50),
        // The closest duration is 51ns.
        TimerDuration::new(zx::BootDuration::from_nanos(3), 17) ; "Inexact at 51ns"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_nanos(3),
            zx::BootDuration::from_nanos(4)
        ],
        100,
        zx::BootDuration::from_nanos(50),
        TimerDuration::new(zx::BootDuration::from_nanos(3), 17) ; "3ns is a better resolution"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_nanos(1000),
        ],
        100,
        zx::BootDuration::from_nanos(50),
        TimerDuration::new(zx::BootDuration::from_nanos(1000), 1) ;
        "950ns negative slack is the best we can do"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_nanos(1),
        ],
        10,
        zx::BootDuration::from_nanos(50),
        TimerDuration::new(zx::BootDuration::from_nanos(1), 10) ;
        "10ns positive slack is the best we can do"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_millis(1),
            zx::BootDuration::from_micros(100),
            zx::BootDuration::from_micros(10),
            zx::BootDuration::from_micros(1),
        ],
        20,  // Make only one of the resolutions above match.
        zx::BootDuration::from_micros(150),
        TimerDuration::new(zx::BootDuration::from_micros(10), 15) ;
        "Realistic case with resolutions from driver, should be 15us"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_millis(1),
            zx::BootDuration::from_micros(100),
            zx::BootDuration::from_micros(10),
            zx::BootDuration::from_micros(1),
        ],
        2000,  // Make only one of the resolutions above match.
        zx::BootDuration::from_micros(6000),
        TimerDuration::new(zx::BootDuration::from_millis(1), 6) ;
        "Coarser exact unit wins"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_millis(1),
            zx::BootDuration::from_millis(10),
            zx::BootDuration::from_millis(100),
        ],
        1000,
        zx::BootDuration::from_micros(-10),
        TimerDuration::new(zx::BootDuration::from_millis(1), 1) ;
        "Negative duration gets the smallest timer duration"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_millis(1),
            zx::BootDuration::from_millis(10),
            zx::BootDuration::from_millis(100),
        ],
        1000,
        zx::BootDuration::ZERO,
        TimerDuration::new(zx::BootDuration::from_millis(1), 1) ;
        "Zero duration gets the smallest timer duration"
    )]
    #[test_case(
        vec![zx::BootDuration::from_nanos(3)],
        100,
        zx::BootDuration::from_nanos(49),
        TimerDuration::new(zx::BootDuration::from_nanos(3), 17) ;
        "Single resolution picks q+1 even when p_slack < n_slack"
    )]
    #[test_case(
        vec![zx::BootDuration::from_seconds(1)],
        1000,
        zx::BootDuration::from_millis(20_350),
        TimerDuration::new(zx::BootDuration::from_seconds(1), 21) ;
        "Single 1s coarse resolution with multi-second duration picks 21s"
    )]
    #[test_case(
        vec![zx::BootDuration::from_seconds(1)],
        1000,
        zx::BootDuration::from_millis(1_100),
        TimerDuration::new(zx::BootDuration::from_seconds(1), 2) ;
        "Single 1s coarse resolution picks 2s instead of early 1s wake"
    )]
    #[test_case(
        vec![zx::BootDuration::from_seconds(1)],
        60,
        zx::BootDuration::from_millis(100_200),
        TimerDuration::new(zx::BootDuration::from_seconds(1), 60) ;
        "Single 1s coarse resolution exceeding max_ticks clamps to max_ticks"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_millis(10),
            zx::BootDuration::from_seconds(1),
        ],
        20,
        zx::BootDuration::from_millis(5_150),
        TimerDuration::new(zx::BootDuration::from_seconds(1), 5) ;
        "Multi-resolution picks positive slack when finer resolution exists and p_slack < n_slack"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_seconds(1),
            zx::BootDuration::from_millis(10),
        ],
        20,
        zx::BootDuration::from_millis(5_150),
        TimerDuration::new(zx::BootDuration::from_seconds(1), 5) ;
        "Multi-resolution coarsest-first picks positive slack when finer resolution exists"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_millis(10),
            zx::BootDuration::from_seconds(1),
        ],
        20,
        zx::BootDuration::from_millis(5_850),
        TimerDuration::new(zx::BootDuration::from_seconds(1), 6) ;
        "Multi-resolution picks negative slack when n_slack < p_slack"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_millis(10),
            zx::BootDuration::from_seconds(1),
        ],
        20,
        zx::BootDuration::from_millis(152),
        TimerDuration::new(zx::BootDuration::from_millis(10), 16) ;
        "Multi-resolution already at finest resolution picks negative slack"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_micros(10),
            zx::BootDuration::from_seconds(1),
        ],
        65535,
        zx::BootDuration::from_millis(700),
        TimerDuration::new(zx::BootDuration::from_micros(10), 65535) ;
        "Finest resolution clamped to max_ticks is preferred over coarse overshoot"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_millis(1),
            zx::BootDuration::from_seconds(10),
        ],
        1000,
        zx::BootDuration::from_seconds(5),
        TimerDuration::new(zx::BootDuration::from_millis(1), 1000) ;
        "Clamped finest resolution beats coarse single-tick overshoot"
    )]
    #[test_case(
        vec![
            zx::BootDuration::from_millis(1),
            zx::BootDuration::from_seconds(1),
        ],
        100,
        zx::BootDuration::from_millis(150),
        TimerDuration::new(zx::BootDuration::from_millis(1), 100) ;
        "Remainder exceeding finest max_ticks reprograms at finest resolution"
    )]
    fn test_pick_setting(
        resolutions: Vec<zx::BootDuration>,
        max_ticks: u64,
        duration: zx::BootDuration,
        expected: TimerDuration,
    ) {
        let config = TimerConfig::new_from_data(MAIN_TIMER_ID as u64, &resolutions[..], max_ticks);
        let actual = config.pick_setting(duration);

        // .eq() does not work here, since we do not just require that the values
        // be equal, but also that the same resolution is used in both.
        assert_slack_eq(expected, actual);
    }

    // TimerDuration assertion with human-friendly output in case of an error.
    fn assert_slack_eq(expected: TimerDuration, actual: TimerDuration) {
        let slack = expected.duration() - actual.duration();
        assert_eq!(
            actual.resolution(),
            expected.resolution(),
            "\n\texpected: {} ({})\n\tactual  : {} ({})\n\tslack: expected-actual={}",
            expected,
            format_duration(expected.duration()),
            actual,
            format_duration(actual.duration()),
            format_duration(slack)
        );
        assert_eq!(
            actual.ticks(),
            expected.ticks(),
            "\n\texpected: {} ({})\n\tactual  : {} ({})\n\tslack: expected-actual={}",
            expected,
            format_duration(expected.duration()),
            actual,
            format_duration(actual.duration()),
            format_duration(slack)
        );
    }

    #[derive(Debug, Clone, Copy)]
    enum FakeWakeLeaseMode {
        Live,
        PeerClosed,
    }

    #[derive(Debug)]
    enum FakeCmd {
        SetProperties { resolutions: Vec<zx::BootDuration>, max_ticks: i64, done: zx::Event },
        SetScheduleDelay { delay: zx::BootDuration, done: zx::Event },
        SetStopDelay { delay: zx::BootDuration, done: zx::Event },
        FailActiveDriver { error: ffhh::DriverError, done: zx::Event },
        FireActiveEarly { lease_mode: FakeWakeLeaseMode, done: zx::Event },
        CloseChannel { done: zx::Event },
    }

    struct FakeHrtimerRecorder {
        scheduled_calls: Rc<RefCell<Vec<(i64, u64)>>>,
        stop_calls: Rc<RefCell<usize>>,
        lease_server_tokens: Rc<RefCell<Vec<zx::EventPair>>>,
    }

    use std::cell::RefCell;
    use std::rc::Rc;

    // A fake that emulates some aspects of the hrtimer driver.
    //
    // Specifically it can be configured with different resolutions, and will
    // bomb out if any waiting methods are called twice in a succession, without
    // canceling the timer in between.
    fn fake_hrtimer_connection(
        scope: fasync::ScopeHandle,
        rcv: mpsc::Receiver<FakeCmd>,
    ) -> (ffhh::DeviceProxy, FakeHrtimerRecorder) {
        debug!("fake_hrtimer_connection: entry.");
        let (hrtimer, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<ffhh::DeviceMarker>();
        let start_and_wait_calls = Rc::new(RefCell::new(Vec::new()));
        let recorded_calls = start_and_wait_calls.clone();
        let stop_calls = Rc::new(RefCell::new(0));
        let recorded_stops = stop_calls.clone();
        let lease_server_tokens = Rc::new(RefCell::new(Vec::new()));
        let recorded_leases = lease_server_tokens.clone();
        #[derive(Clone, Copy)]
        enum DropAction {
            Silent,
            Error(ffhh::DriverError),
            FireEarly(FakeWakeLeaseMode),
        }
        let scope_for_stop = scope.clone();
        scope.clone().spawn_local(async move {
            let mut rcv = rcv.fuse();
            let timer_properties = Rc::new(RefCell::new(None));
            let schedule_delay = Rc::new(RefCell::new(zx::BootDuration::ZERO));
            let stop_delay = Rc::new(RefCell::new(zx::BootDuration::ZERO));
            let running_task: Rc<RefCell<Option<(fasync::Task<()>, Rc<RefCell<DropAction>>)>>> =
                Rc::new(RefCell::new(None));

            // Set to true when the hardware timer is supposed to be running.
            // Hardware timer may not be reprogrammed without canceling it first,
            // make sure the tests fail the same way as production would.
            let timer_running = Rc::new(RefCell::new(false));

            loop {
                let timer_properties = timer_properties.clone();
                select! {
                    cmd = rcv.next() => {
                        debug!("fake_hrtimer_connection: cmd: {:?}", cmd);
                        match cmd {
                            Some(FakeCmd::SetProperties { resolutions, max_ticks, done }) => {
                                let mut timer_props = vec![];
                                for v in 0..10 {
                                    timer_props.push(ffhh::TimerProperties {
                                        supported_resolutions: Some(
                                            resolutions.iter()
                                                .map(|d| ffhh::Resolution::Duration(d.into_nanos())).collect()),
                                        max_ticks: Some(max_ticks.try_into().unwrap()),
                                        // start_and_wait method works.
                                        supports_wait: Some(true),
                                        id: Some(v),
                                        ..Default::default()
                                        },
                                    );
                                }
                                *timer_properties.borrow_mut() = Some(timer_props);
                                debug!("set timer properties to: {:?}", timer_properties);
                                signal(&done);
                            }
                            Some(FakeCmd::SetScheduleDelay { delay, done }) => {
                                *schedule_delay.borrow_mut() = delay;
                                signal(&done);
                            }
                            Some(FakeCmd::SetStopDelay { delay, done }) => {
                                *stop_delay.borrow_mut() = delay;
                                signal(&done);
                            }
                            Some(FakeCmd::FailActiveDriver { error, done }) => {
                                *timer_running.borrow_mut() = false;
                                if let Some((task, drop_action)) =
                                    running_task.borrow_mut().take()
                                {
                                    *drop_action.borrow_mut() = DropAction::Error(error);
                                    drop(task);
                                }
                                signal(&done);
                            }
                            Some(FakeCmd::FireActiveEarly { lease_mode, done }) => {
                                *timer_running.borrow_mut() = false;
                                let (task, drop_action) = running_task
                                    .borrow_mut()
                                    .take()
                                    .expect("FireActiveEarly called with no active hrtimer task");
                                *drop_action.borrow_mut() = DropAction::FireEarly(lease_mode);
                                drop(task);
                                signal(&done);
                            }
                            Some(FakeCmd::CloseChannel { done }) => {
                                *timer_running.borrow_mut() = false;
                                if let Some((task, drop_action)) =
                                    running_task.borrow_mut().take()
                                {
                                    *drop_action.borrow_mut() = DropAction::Silent;
                                    drop(task);
                                }
                                signal(&done);
                                break;
                            }
                            e => {
                                panic!("unrecognized command: {:?}", e);
                            }
                        }
                        // Set some responses if we have them.
                    },
                    event = stream.next() => {
                        debug!("fake_hrtimer_connection: event: {:?}", event);
                        if let Some(Ok(event)) = event {
                            match event {
                                ffhh::DeviceRequest::Start { responder, .. } => {
                                    assert!(!*timer_running.borrow(), "invariant broken: timer may not be running here");
                                    *timer_running.borrow_mut() = true;
                                    responder.send(Ok(())).expect("");
                                }
                                ffhh::DeviceRequest::Stop { responder, .. } => {
                                    *recorded_stops.borrow_mut() += 1;
                                    *timer_running.borrow_mut() = false;
                                    let _ = running_task.borrow_mut().take();
                                    let delay = *stop_delay.borrow();
                                    if delay > zx::BootDuration::ZERO {
                                        scope_for_stop.spawn_local(async move {
                                            fasync::Timer::new(delay).await;
                                            let _ = responder.send(Ok(()));
                                        });
                                    } else {
                                        responder.send(Ok(())).expect("");
                                    }
                                }
                                ffhh::DeviceRequest::GetTicksLeft { responder, .. } => {
                                    responder.send(Ok(1)).expect("");
                                }
                                ffhh::DeviceRequest::SetEvent { responder, .. } => {
                                    responder.send(Ok(())).expect("");
                                }
                                ffhh::DeviceRequest::StartAndWait { id, resolution, ticks, setup_event, responder, .. } => {
                                    assert!(!*timer_running.borrow(), "invariant broken: timer may not be running here");
                                    *timer_running.borrow_mut() = true;
                                    debug!("fake_hrtimer_connection: starting timer: \"{}\", resolution: {:?}, ticks: {}", id, resolution, ticks);
                                    let resolution_nanos = match resolution {
                                        ffhh::Resolution::Duration(e) => e,
                                        _ => {
                                            error!("resolution has an unexpected value");
                                            1
                                        }
                                    };
                                    recorded_calls.borrow_mut().push((resolution_nanos, ticks));
                                    let ticks: i64 = ticks.try_into().unwrap();
                                    let sleep_duration =
                                        zx::BootDuration::from_nanos(ticks * resolution_nanos);
                                    let delay = *schedule_delay.borrow();
                                    let timer_running_clone = timer_running.clone();
                                    let drop_action = Rc::new(RefCell::new(DropAction::Error(
                                        ffhh::DriverError::Canceled,
                                    )));
                                    let lease_tokens_for_guard = recorded_leases.clone();
                                    let lease_tokens_for_task = recorded_leases.clone();
                                    struct ResponderGuard {
                                        responder: Option<ffhh::DeviceStartAndWaitResponder>,
                                        drop_action: Rc<RefCell<DropAction>>,
                                        lease_tokens: Rc<RefCell<Vec<zx::EventPair>>>,
                                    }
                                    impl Drop for ResponderGuard {
                                        fn drop(&mut self) {
                                            if let Some(r) = self.responder.take() {
                                                match *self.drop_action.borrow() {
                                                    DropAction::Silent => {}
                                                    DropAction::Error(err) => {
                                                        let _ = r.send(Err(err));
                                                    }
                                                    DropAction::FireEarly(lease_mode) => {
                                                        let (server_token, client_token) =
                                                            zx::EventPair::create();
                                                        match lease_mode {
                                                            FakeWakeLeaseMode::Live => {
                                                                self.lease_tokens
                                                                    .borrow_mut()
                                                                    .push(server_token);
                                                            }
                                                            FakeWakeLeaseMode::PeerClosed => {
                                                                drop(server_token);
                                                            }
                                                        }
                                                        let _ = r.send(Ok(client_token));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    let mut responder_guard = ResponderGuard {
                                        responder: Some(responder),
                                        drop_action: drop_action.clone(),
                                        lease_tokens: lease_tokens_for_guard,
                                    };
                                    let task = fasync::Task::local(async move {
                                        if delay > zx::BootDuration::ZERO {
                                            fasync::Timer::new(delay).await;
                                        }
                                        // Signaling the setup event allows the client to proceed
                                        // with post-scheduling work.
                                        signal(&setup_event);

                                        // Respond after the requested sleep time. In tests this will
                                        // be sleeping in fake time.
                                        fasync::Timer::new(sleep_duration).await;
                                        *timer_running_clone.borrow_mut() = false;
                                        let (server_token, client_token) = zx::EventPair::create();
                                        lease_tokens_for_task.borrow_mut().push(server_token);
                                        responder_guard
                                            .responder
                                            .take()
                                            .unwrap()
                                            .send(Ok(client_token))
                                            .unwrap();
                                        debug!("StartAndWait: hrtimer expired");
                                    });
                                    *running_task.borrow_mut() = Some((task, drop_action));
                                }
                                ffhh::DeviceRequest::StartAndWait2 { responder, .. } => {
                                    assert!(!*timer_running.borrow(), "invariant broken: timer may not be running here");
                                    *timer_running.borrow_mut() = true;
                                    responder.send(Err(ffhh::DriverError::InternalError)).expect("");
                                }
                                ffhh::DeviceRequest::GetProperties { responder, .. } => {
                                    if (*timer_properties).borrow().is_none() {
                                        error!("timer_properties is empty, this is not what you want!");
                                    }
                                    responder
                                        .send(ffhh::Properties {
                                            timers_properties: (*timer_properties).borrow().clone(),
                                            ..Default::default()
                                        })
                                        .expect("");
                                }
                                ffhh::DeviceRequest::ReadTimer { responder, .. } => {
                                    responder.send(Err(ffhh::DriverError::NotSupported)).expect("");
                                }
                                ffhh::DeviceRequest::ReadClock { responder, .. } => {
                                    responder.send(Err(ffhh::DriverError::NotSupported)).expect("");
                                }
                                ffhh::DeviceRequest::_UnknownMethod { .. } => todo!(),
                            }
                        }
                    },
                }
            }
        });
        (
            hrtimer,
            FakeHrtimerRecorder {
                scheduled_calls: start_and_wait_calls,
                stop_calls,
                lease_server_tokens,
            },
        )
    }

    fn clone_utc_clock(orig: &fxr::UtcClock) -> fxr::UtcClock {
        orig.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
    }

    struct FakeSagState {
        acquired_leases: Vec<(String, zx::EventPair)>,
        acquire_delay: zx::BootDuration,
        fail_with: Option<fps::AcquireWakeLeaseError>,
        close_channel: bool,
        request_count: usize,
    }

    impl FakeSagState {
        fn new() -> Rc<RefCell<Self>> {
            Rc::new(RefCell::new(Self {
                acquired_leases: Vec::new(),
                acquire_delay: zx::BootDuration::ZERO,
                fail_with: None,
                close_channel: false,
                request_count: 0,
            }))
        }

        fn active_lease_count(&self) -> usize {
            self.acquired_leases
                .iter()
                .filter(|(_, server_token)| {
                    !matches!(
                        server_token.as_handle_ref().wait_one(
                            zx::Signals::EVENTPAIR_PEER_CLOSED,
                            zx::MonotonicInstant::INFINITE_PAST,
                        ),
                        zx::WaitResult::Ok(_)
                    )
                })
                .count()
        }
    }

    fn fake_activity_governor(
        scope: fasync::ScopeHandle,
        state: Rc<RefCell<FakeSagState>>,
    ) -> fps::ActivityGovernorProxy {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fps::ActivityGovernorMarker>();
        scope.spawn_local(async move {
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fps::ActivityGovernorRequest::AcquireWakeLease { name, responder } => {
                        let (delay, fail_with, close_channel) = {
                            let mut s = state.borrow_mut();
                            s.request_count += 1;
                            (s.acquire_delay, s.fail_with, s.close_channel)
                        };
                        if close_channel {
                            drop(responder);
                            break;
                        }
                        if delay > zx::BootDuration::ZERO {
                            fasync::Timer::new(fasync::BootInstant::after(delay)).await;
                        }
                        if let Some(err) = fail_with {
                            responder.send(Err(err)).unwrap();
                        } else {
                            let (server_token, client_token) = zx::EventPair::create();
                            state.borrow_mut().acquired_leases.push((name, server_token));
                            responder.send(Ok(client_token)).unwrap();
                        }
                    }
                    other => panic!("unexpected ActivityGovernorRequest: {other:?}"),
                }
            }
        });
        proxy
    }

    struct TestContext {
        wake_proxy: fta::WakeAlarmsProxy,
        alarms: Rc<Loop>,
        scheduled_calls: Rc<RefCell<Vec<(i64, u64)>>>,
        stop_calls: Rc<RefCell<usize>>,
        hrtimer_lease_server_tokens: Rc<RefCell<Vec<zx::EventPair>>>,
        sag_state: Rc<RefCell<FakeSagState>>,
        _scope: fasync::Scope,
        _cmd_tx: mpsc::Sender<FakeCmd>,
        // Use to manipulate the UTC clock from the test.
        utc_clock: fxr::UtcClock,
        utc_backstop: fxr::UtcInstant,
    }

    impl TestContext {
        async fn new() -> Self {
            Self::new_with_config(vec![zx::BootDuration::from_nanos(1)], 100, "test", false).await
        }

        async fn new_coarse_with_governor(node_name: &str) -> Self {
            Self::new_with_config(vec![zx::BootDuration::from_seconds(1)], 1000, node_name, true)
                .await
        }

        async fn new_coarse_with_lazy_governor(
            node_name: &str,
            connect_returns_proxy: bool,
        ) -> (Self, Rc<std::cell::Cell<usize>>) {
            let connect_calls = Rc::new(std::cell::Cell::new(0));
            let connect_calls_clone = connect_calls.clone();
            let ctx = Self::new_with_governor(
                vec![zx::BootDuration::from_seconds(1)],
                1000,
                node_name,
                move |scope, hrtimer_proxy, inspect, utc_clone, sag_state| {
                    let scope_for_connect = scope.clone();
                    Loop::new_with_lazy_governor(
                        scope,
                        hrtimer_proxy,
                        inspect,
                        utc_clone,
                        move || {
                            connect_calls_clone.set(connect_calls_clone.get() + 1);
                            connect_returns_proxy
                                .then(|| fake_activity_governor(scope_for_connect, sag_state))
                        },
                    )
                },
            )
            .await;
            (ctx, connect_calls)
        }

        async fn new_with_config(
            resolutions: Vec<zx::BootDuration>,
            max_ticks: i64,
            node_name: &str,
            with_governor: bool,
        ) -> Self {
            Self::new_with_governor(
                resolutions,
                max_ticks,
                node_name,
                move |scope, hrtimer_proxy, inspect, utc_clone, sag_state| {
                    let activity_governor =
                        with_governor.then(|| fake_activity_governor(scope.clone(), sag_state));
                    Loop::new(scope, hrtimer_proxy, inspect, utc_clone, activity_governor)
                },
            )
            .await
        }

        async fn new_with_governor(
            resolutions: Vec<zx::BootDuration>,
            max_ticks: i64,
            node_name: &str,
            make_loop: impl FnOnce(
                fasync::ScopeHandle,
                ffhh::DeviceProxy,
                finspect::Node,
                fxr::UtcClock,
                Rc<RefCell<FakeSagState>>,
            ) -> Loop,
        ) -> Self {
            TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(0)).await;

            let scope = fasync::Scope::new();
            let utc_backstop = fxr::UtcInstant::from_nanos(1000);
            let utc_clock =
                fxr::UtcClock::create(zx::ClockOpts::empty(), Some(utc_backstop)).unwrap();
            let utc_clone = clone_utc_clock(&utc_clock);
            let sag_state = FakeSagState::new();
            let (mut cmd_tx, wake_proxy, alarms, recorder) = {
                let (tx, rx) = mpsc::channel::<FakeCmd>(0);
                let (hrtimer_proxy, recorder) = fake_hrtimer_connection(scope.to_handle(), rx);

                let inspector = finspect::component::inspector();
                let alarms = Rc::new(make_loop(
                    scope.to_handle(),
                    hrtimer_proxy,
                    inspector.root().create_child(node_name),
                    utc_clone,
                    sag_state.clone(),
                ));

                let (proxy, stream) =
                    fidl::endpoints::create_proxy_and_stream::<fta::WakeAlarmsMarker>();
                let alarms_for_serve = alarms.clone();
                scope.spawn_local(async move {
                    serve(alarms_for_serve, stream).await;
                });
                (tx, proxy, alarms, recorder)
            };

            let done = zx::Event::create();
            cmd_tx
                .start_send(FakeCmd::SetProperties {
                    resolutions,
                    max_ticks,
                    done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                })
                .unwrap();

            // Wait until hrtimer configuration has completed.
            assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

            Self {
                wake_proxy,
                alarms,
                scheduled_calls: recorder.scheduled_calls,
                stop_calls: recorder.stop_calls,
                hrtimer_lease_server_tokens: recorder.lease_server_tokens,
                sag_state,
                _scope: scope,
                _cmd_tx: cmd_tx,
                utc_clock,
                utc_backstop,
            }
        }
    }

    impl Drop for TestContext {
        fn drop(&mut self) {
            assert_matches!(TestExecutor::next_timer(), None, "Unexpected lingering timers");
        }
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_basic_timed_wait() {
        let ctx = TestContext::new().await;

        let deadline = zx::BootInstant::from_nanos(100);
        let setup_done = zx::Event::create();
        let mut set_task = ctx.wake_proxy.set_and_wait(
            deadline.into(),
            fta::SetMode::NotifySetupDone(
                setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            ),
            "Hello".into(),
        );

        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task).await, Poll::Pending);

        let mut setup_done_task =
            pin!(fasync::OnSignals::new(setup_done, zx::Signals::EVENT_SIGNALED));
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut setup_done_task).await,
            Poll::Ready(Ok(_)),
            "Setup event not triggered after scheduling an alarm"
        );

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(100)).await;
        assert_matches!(TestExecutor::poll_until_stalled(set_task).await, Poll::Ready(Ok(Ok(_))));
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_basic_timed_wait_notify() {
        const ALARM_ID: &str = "Hello";
        let ctx = TestContext::new().await;

        let (notifier_client, mut notifier_stream) =
            fidl::endpoints::create_request_stream::<fta::NotifierMarker>();
        let setup_done = zx::Event::create();
        assert_matches!(
            ctx.wake_proxy
                .set(
                    notifier_client,
                    fidl::BootInstant::from_nanos(2),
                    fta::SetMode::NotifySetupDone(
                        setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
                    ),
                    ALARM_ID,
                )
                .await,
            Ok(Ok(()))
        );

        let mut done_task = pin!(fasync::OnSignals::new(setup_done, zx::Signals::EVENT_SIGNALED));
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut done_task).await,
            Poll::Ready(Ok(_)),
            "Setup event not triggered after scheduling an alarm"
        );

        let mut next_task = notifier_stream.next();
        assert_matches!(TestExecutor::poll_until_stalled(&mut next_task).await, Poll::Pending);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut next_task).await, Poll::Pending);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(2)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(next_task).await,
            Poll::Ready(Some(Ok(fta::NotifierRequest::Notify { alarm_id, .. }))) if alarm_id == ALARM_ID
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_two_alarms_same() {
        const DEADLINE_NANOS: i64 = 100;

        let ctx = TestContext::new().await;

        let mut set_task_1 = ctx.wake_proxy.set_and_wait(
            fidl::BootInstant::from_nanos(DEADLINE_NANOS),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "Hello1".into(),
        );
        let mut set_task_2 = ctx.wake_proxy.set_and_wait(
            fidl::BootInstant::from_nanos(DEADLINE_NANOS),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "Hello2".into(),
        );

        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task_1).await, Poll::Pending);
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task_2).await, Poll::Pending);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(DEADLINE_NANOS)).await;

        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task_1).await,
            Poll::Ready(Ok(Ok(_)))
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_two_alarms_same_notify() {
        const DEADLINE_NANOS: i64 = 100;
        const ALARM_ID_1: &str = "Hello1";
        const ALARM_ID_2: &str = "Hello2";

        let ctx = TestContext::new().await;

        let schedule = async |deadline_nanos: i64, alarm_id: &str| {
            let (notifier_client, notifier_stream) =
                fidl::endpoints::create_request_stream::<fta::NotifierMarker>();
            assert_matches!(
                ctx.wake_proxy
                    .set(
                        notifier_client,
                        fidl::BootInstant::from_nanos(deadline_nanos),
                        fta::SetMode::KeepAlive(fake_wake_lease()),
                        alarm_id,
                    )
                    .await,
                Ok(Ok(()))
            );
            notifier_stream
        };

        let mut notifier_1 = schedule(DEADLINE_NANOS, ALARM_ID_1).await;
        let mut notifier_2 = schedule(DEADLINE_NANOS, ALARM_ID_2).await;

        let mut next_task_1 = notifier_1.next();
        let mut next_task_2 = notifier_2.next();

        assert_matches!(TestExecutor::poll_until_stalled(&mut next_task_1).await, Poll::Pending);
        assert_matches!(TestExecutor::poll_until_stalled(&mut next_task_2).await, Poll::Pending);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(DEADLINE_NANOS)).await;

        assert_matches!(
            TestExecutor::poll_until_stalled(&mut next_task_1).await,
            Poll::Ready(Some(Ok(fta::NotifierRequest::Notify { alarm_id, .. }))) if alarm_id == ALARM_ID_1
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut next_task_2).await,
            Poll::Ready(Some(Ok(fta::NotifierRequest::Notify { alarm_id, .. }))) if alarm_id == ALARM_ID_2
        );

        assert_matches!(
            TestExecutor::poll_until_stalled(notifier_1.next()).await,
            Poll::Ready(None)
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(notifier_2.next()).await,
            Poll::Ready(None)
        );
    }

    #[test_case(100, 200 ; "push out")]
    #[test_case(200, 100 ; "pull in")]
    #[fuchsia::test(allow_stalls = false)]
    async fn test_two_alarms_different(
        // One timer scheduled at this instant (fake time starts from zero).
        first_deadline_nanos: i64,
        // Another timer scheduled at this instant.
        second_deadline_nanos: i64,
    ) {
        let ctx = TestContext::new().await;

        let mut set_task_1 = ctx.wake_proxy.set_and_wait(
            fidl::BootInstant::from_nanos(first_deadline_nanos),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "Hello1".into(),
        );
        let mut set_task_2 = ctx.wake_proxy.set_and_wait(
            fidl::BootInstant::from_nanos(second_deadline_nanos),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "Hello2".into(),
        );

        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task_1).await, Poll::Pending);
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task_2).await, Poll::Pending);

        // Sort alarms by their deadlines.
        let mut tasks = [(first_deadline_nanos, set_task_1), (second_deadline_nanos, set_task_2)];
        tasks.sort_by(|a, b| a.0.cmp(&b.0));
        let [mut first_task, mut second_task] = tasks;

        // Alarms should fire in order of deadlines.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(first_task.0)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut first_task.1).await,
            Poll::Ready(Ok(Ok(_)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut second_task.1).await, Poll::Pending);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(second_task.0)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut second_task.1).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    #[test_case(100, 200 ; "push out")]
    #[test_case(200, 100 ; "pull in")]
    #[fuchsia::test(allow_stalls = false)]
    async fn test_two_alarms_different_notify(
        // One timer scheduled at this instant (fake time starts from zero).
        first_deadline_nanos: i64,
        // Another timer scheduled at this instant.
        second_deadline_nanos: i64,
    ) {
        const ALARM_ID_1: &str = "Hello1";
        const ALARM_ID_2: &str = "Hello2";

        let ctx = TestContext::new().await;

        let schedule = async |deadline_nanos: i64, alarm_id: &str| {
            let (notifier_client, notifier_stream) =
                fidl::endpoints::create_request_stream::<fta::NotifierMarker>();
            assert_matches!(
                ctx.wake_proxy
                    .set(
                        notifier_client,
                        fidl::BootInstant::from_nanos(deadline_nanos),
                        fta::SetMode::KeepAlive(fake_wake_lease()),
                        alarm_id,
                    )
                    .await,
                Ok(Ok(()))
            );
            notifier_stream
        };

        // Sort alarms by their deadlines.
        let mut notifier_all = futures::stream::select_all([
            schedule(first_deadline_nanos, ALARM_ID_1).await,
            schedule(second_deadline_nanos, ALARM_ID_2).await,
        ]);
        let [(early_ns, early_alarm), (later_ns, later_alarm)] = {
            let mut tasks =
                [(first_deadline_nanos, ALARM_ID_1), (second_deadline_nanos, ALARM_ID_2)];
            tasks.sort_by(|a, b| a.0.cmp(&b.0));
            tasks
        };

        // Alarms should fire in order of deadlines.
        let mut next_task = notifier_all.next();
        assert_matches!(TestExecutor::poll_until_stalled(&mut next_task).await, Poll::Pending);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(early_ns)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(next_task).await,
            Poll::Ready(Some(Ok(fta::NotifierRequest::Notify { alarm_id, .. }))) if alarm_id == early_alarm
        );

        let mut next_task = notifier_all.next();
        assert_matches!(TestExecutor::poll_until_stalled(&mut next_task).await, Poll::Pending);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(later_ns)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(next_task).await,
            Poll::Ready(Some(Ok(fta::NotifierRequest::Notify { alarm_id, .. }))) if alarm_id == later_alarm
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(notifier_all.next()).await,
            Poll::Ready(None)
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_alarm_immediate() {
        let ctx = TestContext::new().await;
        let mut set_task = ctx.wake_proxy.set_and_wait(
            fidl::BootInstant::INFINITE_PAST,
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "Hello1".into(),
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_alarm_immediate_notify() {
        const ALARM_ID: &str = "Hello";
        let ctx = TestContext::new().await;

        let (notifier_client, mut notifier_stream) =
            fidl::endpoints::create_request_stream::<fta::NotifierMarker>();

        let mut set_task = ctx.wake_proxy.set(
            notifier_client,
            fidl::BootInstant::INFINITE_PAST,
            fta::SetMode::KeepAlive(fake_wake_lease()),
            ALARM_ID,
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(notifier_stream.next()).await,
            Poll::Ready(Some(Ok(fta::NotifierRequest::Notify { alarm_id, .. }))) if alarm_id == ALARM_ID
        );
    }

    // Rescheduling a timer will cancel the earlier call and use the new
    // deadline for the later call.
    #[test_case(200, 100 ; "pull in")]
    #[test_case(100, 200 ; "push out")]
    #[test_case(100, 100 ; "replace with the same deadline")]
    #[fuchsia::test(allow_stalls = false)]
    async fn test_reschedule(initial_deadline_nanos: i64, override_deadline_nanos: i64) {
        const ALARM_ID: &str = "Hello";

        let ctx = TestContext::new().await;

        let schedule = |deadline_nanos: i64| {
            let setup_done = zx::Event::create();
            let task = ctx.wake_proxy.set_and_wait(
                fidl::BootInstant::from_nanos(deadline_nanos),
                fta::SetMode::NotifySetupDone(
                    setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                ),
                ALARM_ID.into(),
            );
            (task, setup_done)
        };

        // Schedule timer with a long timeout first. Let it wait, then
        // try to reschedule the same timer
        let (mut set_task_1, setup_done_1) = schedule(initial_deadline_nanos);
        fasync::OnSignals::new(setup_done_1, zx::Signals::EVENT_SIGNALED).await.unwrap();
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task_1).await, Poll::Pending);

        // Schedule the same timer as above, but with a shorter deadline. This
        // should cancel the earlier call.
        let (mut set_task_2, setup_done_2) = schedule(override_deadline_nanos);
        fasync::OnSignals::new(setup_done_2, zx::Signals::EVENT_SIGNALED).await.unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task_1).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task_2).await, Poll::Pending);

        // The later call will be fired exactly on the new shorter deadline.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(override_deadline_nanos - 1))
            .await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task_2).await, Poll::Pending);
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(override_deadline_nanos))
            .await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task_2).await,
            Poll::Ready(Ok(Ok(_)))
        );

        // The values in the inspector tree are fixed because the test
        // runs fully deterministically in fake time.
        assert_data_tree!(finspect::component::inspector(), root: {
            test: {
                hardware: {
                    // All alarms fired, so this should be "none".
                    current_deadline: "(none)",
                    remaining_until_alarm: "(none)",
                },
                now_formatted: format!("{override_deadline_nanos}ns ({override_deadline_nanos})"),
                now_ns: override_deadline_nanos,
                pending_timers: "Boot:\n\t\n\tUTC:\n\t",
                pending_timers_count: 0u64,
                requested_deadlines_ns: AnyProperty,
                schedule_delay_ns: AnyProperty,
                slack_ns: AnyProperty,
                boot_deadlines_count: AnyProperty,
                utc_deadlines_count: AnyProperty,
                debug_node: contains {},
            },
        });
    }

    // Rescheduling a timer will send an error on the old notifier and use the
    // new notifier for the new deadline.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_reschedule_notify() {
        const ALARM_ID: &str = "Hello";
        const INITIAL_DEADLINE_NANOS: i64 = 100;
        const OVERRIDE_DEADLINE_NANOS: i64 = 200;

        let ctx = TestContext::new().await;

        let schedule = async |deadline_nanos: i64| {
            let (notifier_client, notifier_stream) =
                fidl::endpoints::create_request_stream::<fta::NotifierMarker>();
            assert_matches!(
                ctx.wake_proxy
                    .set(
                        notifier_client,
                        fidl::BootInstant::from_nanos(deadline_nanos),
                        fta::SetMode::KeepAlive(fake_wake_lease()),
                        ALARM_ID.into(),
                    )
                    .await,
                Ok(Ok(()))
            );
            notifier_stream
        };

        let mut notifier_1 = schedule(INITIAL_DEADLINE_NANOS).await;
        let mut next_task_1 = notifier_1.next();
        assert_matches!(TestExecutor::poll_until_stalled(&mut next_task_1).await, Poll::Pending);

        let mut notifier_2 = schedule(OVERRIDE_DEADLINE_NANOS).await;
        let mut next_task_2 = notifier_2.next();
        assert_matches!(TestExecutor::poll_until_stalled(&mut next_task_2).await, Poll::Pending);

        // First notifier is called with an error then closed.
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut next_task_1).await,
            Poll::Ready(Some(Ok(fta::NotifierRequest::NotifyError { alarm_id, error, .. }))) if alarm_id == ALARM_ID && error == fta::WakeAlarmsError::Dropped
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(notifier_1.next()).await,
            Poll::Ready(None)
        );

        // Second notifier is called upon the new deadline then closed.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(OVERRIDE_DEADLINE_NANOS))
            .await;
        assert_matches!(
            TestExecutor::poll_until_stalled(next_task_2).await,
            Poll::Ready(Some(Ok(fta::NotifierRequest::Notify { alarm_id, .. }))) if alarm_id == ALARM_ID
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(notifier_2.next()).await,
            Poll::Ready(None)
        );
    }

    // If we get two scheduling FIDL errors one after another, the wake alarm
    // manager must not lock up.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_fidl_error_on_reschedule() {
        const DEADLINE_NANOS: i64 = 100;

        let (wake_proxy, _stream) =
            fidl::endpoints::create_proxy_and_stream::<fta::WakeAlarmsMarker>();
        drop(_stream);

        assert_matches!(
            wake_proxy
                .set_and_wait(
                    zx::BootInstant::from_nanos(DEADLINE_NANOS).into(),
                    fta::SetMode::KeepAlive(fake_wake_lease()),
                    "hello1".into(),
                )
                .await,
            Err(fidl::Error::ClientChannelClosed { .. })
        );

        assert_matches!(
            wake_proxy
                .set_and_wait(
                    zx::BootInstant::from_nanos(DEADLINE_NANOS).into(),
                    fta::SetMode::KeepAlive(fake_wake_lease()),
                    "hello2".into(),
                )
                .await,
            Err(fidl::Error::ClientChannelClosed { .. })
        );
    }

    // Verify that if a UTC timer is scheduled in the future on the UTC timeline, then the
    // UTC clock is changed to move "now" beyond the timer's deadline, the timer fires.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_set_and_wait_utc() {
        const ALARM_ID: &str = "Hello_set_and_wait_utc";
        let ctx = TestContext::new().await;

        let now_boot = fasync::BootInstant::now();
        ctx.utc_clock
            .update(
                zx::ClockUpdate::builder()
                    .absolute_value(now_boot.into(), ctx.utc_backstop)
                    .build(),
            )
            .unwrap();

        let timestamp_utc = ctx.utc_backstop + fxr::UtcDuration::from_nanos(2);
        let mut wake_fut = ctx.wake_proxy.set_and_wait_utc(
            &fta::InstantUtc { timestamp_utc: timestamp_utc.into_nanos() },
            fta::SetMode::KeepAlive(fake_wake_lease()),
            ALARM_ID,
        );

        // Timer is not expired yet.
        assert_matches!(TestExecutor::poll_until_stalled(&mut wake_fut).await, Poll::Pending);

        // Move the UTC timeline.
        ctx.utc_clock
            .update(
                zx::ClockUpdate::builder()
                    .absolute_value(
                        now_boot.into(),
                        ctx.utc_backstop + fxr::UtcDuration::from_nanos(100),
                    )
                    .build(),
            )
            .unwrap();

        // See similar code in the test above.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1)).await;
        assert_matches!(TestExecutor::poll_until_stalled(wake_fut).await, Poll::Ready(_));
    }

    // Verify that if scheduling an alarm takes long enough that the deadline has
    // already passed by the time the hrtimer driver signals `setup_event`
    // (b/576315069), the alarm is triggered immediately post-schedule.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_alarm_expired_post_schedule() {
        let mut ctx = TestContext::new().await;

        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::SetScheduleDelay {
                delay: zx::BootDuration::from_nanos(30),
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

        // Start at t = 80ns and request an alarm for t = 100ns (20ns in the future).
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(80)).await;

        let setup_done = zx::Event::create();
        let mut set_task = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(100).into(),
            fta::SetMode::NotifySetupDone(
                setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            ),
            "post_schedule_expired".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task).await, Poll::Pending);

        // Advance to t = 110ns (when the 30ns schedule delay completes). Even though
        // the fake hardware timer was programmed for 20ns starting at t = 110ns
        // (which would otherwise not expire until t = 130ns), the post-schedule
        // check notices that deadline (100ns) <= now (110ns) and triggers the alarm
        // right away at t = 110ns.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(110)).await;

        let mut setup_done_task =
            pin!(fasync::OnSignals::new(setup_done, zx::Signals::EVENT_SIGNALED));
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut setup_done_task).await,
            Poll::Ready(Ok(_))
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // Verify that when an earlier alarm expires during scheduling, it is triggered
    // immediately and the next pending alarm in the heap is scheduled.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_alarm_expired_post_schedule_reschedules_next() {
        let mut ctx = TestContext::new().await;

        // First schedule a later alarm at t = 200ns with no schedule delay.
        let mut later_task = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(200).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "later_alarm".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut later_task).await, Poll::Pending);

        // Configure a 30ns schedule delay and advance to t = 80ns.
        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::SetScheduleDelay {
                delay: zx::BootDuration::from_nanos(30),
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(80)).await;

        // Schedule an earlier alarm for t = 100ns.
        let mut early_task = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(100).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "early_alarm".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut early_task).await, Poll::Pending);

        // Remove the schedule delay for subsequent schedules after the current one starts,
        // and advance to t = 110ns so `early_alarm` finishes scheduling after its deadline.
        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::SetScheduleDelay {
                delay: zx::BootDuration::ZERO,
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(110)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut early_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut later_task).await, Poll::Pending);

        // The later alarm at t = 200ns should still fire on time.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(200)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut later_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // Verify that canceling a non-imminent alarm does not disturb the running
    // hardware timer for the imminent alarm, and canceling the imminent alarm
    // reschedules the hardware timer for the next pending alarm.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_cancel_alarms() {
        let ctx = TestContext::new().await;

        let mut task_100 = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(100).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "alarm_100".into(),
        );
        // Schedule a UTC alarm at 150ns so `remove_by_id` returns `Some` when
        // removing the earliest UTC alarm while an earlier boot alarm is active.
        let now_boot = fasync::BootInstant::now();
        ctx.utc_clock
            .update(
                zx::ClockUpdate::builder()
                    .absolute_value(now_boot.into(), ctx.utc_backstop)
                    .build(),
            )
            .unwrap();
        let mut task_150_utc = ctx.wake_proxy.set_and_wait_utc(
            &fta::InstantUtc {
                timestamp_utc: (ctx.utc_backstop + fxr::UtcDuration::from_nanos(150)).into_nanos(),
            },
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "alarm_150_utc",
        );
        let mut task_200 = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(200).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "alarm_200".into(),
        );

        assert_matches!(TestExecutor::poll_until_stalled(&mut task_100).await, Poll::Pending);
        assert_matches!(TestExecutor::poll_until_stalled(&mut task_150_utc).await, Poll::Pending);
        assert_matches!(TestExecutor::poll_until_stalled(&mut task_200).await, Poll::Pending);

        // Cancel the UTC alarm at 150ns (non-imminent overall, since `alarm_100` is earlier).
        ctx.wake_proxy.cancel("alarm_150_utc").unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut task_150_utc).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut task_100).await, Poll::Pending);

        // Cancel the imminent alarm at 100ns; the hardware timer should reschedule to 200ns.
        ctx.wake_proxy.cancel("alarm_100").unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut task_100).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut task_200).await, Poll::Pending);

        // Advance to 200ns and verify `alarm_200` fires.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(200)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut task_200).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    impl TestContext {
        async fn schedule_boot_alarm(
            &self,
            nanos: i64,
            id: &str,
        ) -> fidl::client::QueryResponseFut<Result<zx::EventPair, fta::WakeAlarmsError>> {
            let setup_done = zx::Event::create();
            let mut alarm = self.wake_proxy.set_and_wait(
                zx::BootInstant::from_nanos(nanos).into(),
                fta::SetMode::NotifySetupDone(
                    setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                ),
                id.into(),
            );
            assert_matches!(TestExecutor::poll_until_stalled(&mut alarm).await, Poll::Pending);
            let mut setup_task =
                pin!(fasync::OnSignals::new(setup_done, zx::Signals::EVENT_SIGNALED));
            assert_matches!(
                TestExecutor::poll_until_stalled(&mut setup_task).await,
                Poll::Ready(Ok(_))
            );
            alarm
        }

        async fn schedule_utc_alarm(
            &self,
            utc_instant: fxr::UtcInstant,
            id: &str,
        ) -> fidl::client::QueryResponseFut<Result<zx::EventPair, fta::WakeAlarmsError>> {
            let setup_done = zx::Event::create();
            let mut alarm = self.wake_proxy.set_and_wait_utc(
                &fta::InstantUtc { timestamp_utc: utc_instant.into_nanos() },
                fta::SetMode::NotifySetupDone(
                    setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                ),
                id,
            );
            assert_matches!(TestExecutor::poll_until_stalled(&mut alarm).await, Poll::Pending);
            let mut setup_task =
                pin!(fasync::OnSignals::new(setup_done, zx::Signals::EVENT_SIGNALED));
            assert_matches!(
                TestExecutor::poll_until_stalled(&mut setup_task).await,
                Poll::Ready(Ok(_))
            );
            alarm
        }

        async fn fire_active_early(&mut self) {
            self.fire_active_early_with_lease(FakeWakeLeaseMode::Live).await;
        }

        async fn fire_active_early_with_closed_lease(&mut self) {
            self.fire_active_early_with_lease(FakeWakeLeaseMode::PeerClosed).await;
        }

        async fn fire_active_early_with_lease(&mut self, lease_mode: FakeWakeLeaseMode) {
            let done = zx::Event::create();
            self._cmd_tx
                .start_send(FakeCmd::FireActiveEarly {
                    lease_mode,
                    done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                })
                .unwrap();
            assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));
        }

        async fn set_stop_delay(&mut self, delay: zx::BootDuration) {
            let done = zx::Event::create();
            self._cmd_tx
                .start_send(FakeCmd::SetStopDelay {
                    delay,
                    done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                })
                .unwrap();
            assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));
        }

        fn is_wake_lease_closed(&self, index: usize) -> bool {
            is_eventpair_peer_closed(&self.sag_state.borrow().acquired_leases[index].1)
        }

        fn is_hrtimer_lease_closed(&self, index: usize) -> bool {
            is_eventpair_peer_closed(&self.hrtimer_lease_server_tokens.borrow()[index])
        }
    }

    // Verify that a single-resolution coarse timer schedules `q + 1` ticks (`2s`) for an inexact
    // `1.35s` deadline rather than waking early at `1s` and then arming a second `1s` tick.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_single_resolution_coarse_timer_no_early_double_wake() {
        let ctx = TestContext::new_with_config(
            vec![zx::BootDuration::from_seconds(1)],
            1000,
            "coarse_single_res_test",
            false,
        )
        .await;

        let mut set_task = ctx.schedule_boot_alarm(1_350_000_000, "coarse_alarm").await;

        // No early wake at 1s; the hardware timer must be programmed directly once for 2 x 1s.
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(2_000_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_before_suspend_overdue_head_programs_next_alarm() {
        let ctx = TestContext::new_coarse_with_governor("before_suspend_overdue").await;

        // 1 Hz hrtimer rounds 1.2s up to 2 ticks, leaving a sub-tick window where
        // alarm_1 is overdue in software before hardware fires.
        let mut alarm_1 = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);

        // Queue alarm_2 while alarm_1 is still in the future so `Cmd::Start` does not
        // flush alarm_1 early, isolating the `before_suspend` path.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(500_000_000)).await;
        let mut alarm_2 = ctx.schedule_boot_alarm(15_000_000_000, "alarm_2").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);

        // At t = 1.5s, alarm_1 (1.2s) is overdue while the rounded 2.0s tick is pending.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_500_000_000)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);

        ctx.alarms.before_suspend().await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire in before_suspend, got {other:?}"),
        };
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2), (1_000_000_000, 14)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));
        drop(client_lease);
        assert!(ctx.is_wake_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(15_500_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_before_suspend_imminent_head_holds_wake_lease_until_expiry() {
        let ctx = TestContext::new_coarse_with_governor("before_suspend_imminent").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(15_000_000_000, "alarm_2").await;

        // At t = 0.5s, alarm_1 (1.2s) falls inside `SUSPEND_GUARD` (2s) so suspend
        // must stay blocked until alarm_1 expires and alarm_2 is programmed.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(500_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_200_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire at 1.2s, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2), (1_000_000_000, 14)]);
        drop(client_lease);
        assert!(ctx.is_wake_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(15_200_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // Retargeting `imminent_guard` to an earlier imminent alarm must keep `keep_alive`
    // open so SAG does not see a lease gap while other suspend blockers finish.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_start_earlier_imminent_alarm_preserves_guard_wake_lease() {
        let ctx = TestContext::new_coarse_with_governor("start_earlier_imminent").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(1_800_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(15_000_000_000, "alarm_2").await;

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(500_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));

        // Simulate an earlier imminent alarm arriving while another suspend blocker
        // may still be running `BeforeSuspend`.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(600_000_000)).await;
        let mut alarm_0 = ctx.schedule_boot_alarm(1_000_000_000, "alarm_0").await;
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));

        // Even after alarm_0 drops its handle, alarm_1 (1.8s) is still within
        // `SUSPEND_GUARD` (1.0s + 2.0s), so the guard must keep the lease open.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        let client_lease_0 = match TestExecutor::poll_until_stalled(&mut alarm_0).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_0 to expire at 1.0s, got {other:?}"),
        };
        drop(client_lease_0);
        assert!(!ctx.is_wake_lease_closed(0));
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_800_000_000)).await;
        let client_lease_1 = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire at 1.8s, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        // `alarm_0` (0.4 s) and `alarm_1` (0.8 s) are sub-resolution on the 1 s
        // hrtimer, so they use software timers instead of programming 1 s ticks.
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2), (1_000_000_000, 14)]);
        assert!(!ctx.is_wake_lease_closed(0));
        drop(client_lease_1);
        assert!(ctx.is_wake_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(15_800_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_start_behind_overdue_head_programs_next_alarm() {
        let ctx = TestContext::new_coarse_with_governor("start_behind_overdue").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);

        // At t = 1.5s, alarm_1 (1.2s) is overdue while its rounded 2.0s tick is pending.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_500_000_000)).await;
        let mut alarm_2 = ctx.schedule_boot_alarm(15_000_000_000, "alarm_2").await;

        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected overdue alarm_1 to expire on Start, got {other:?}"),
        };
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2), (1_000_000_000, 14)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        drop(client_lease);
        assert!(ctx.is_wake_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(15_500_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // When `imminent_guard` is active and a UTC clock jump expires a UTC alarm
    // inside `Cmd::UtcUpdated`, the client must receive a duplicate of the
    // live guard wake lease rather than a closed placeholder lease.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_utc_updated_during_imminent_guard_preserves_wake_lease() {
        let ctx = TestContext::new_coarse_with_governor("utc_updated_guard").await;

        let now_boot = fasync::BootInstant::now();
        ctx.utc_clock
            .update(
                zx::ClockUpdate::builder()
                    .absolute_value(now_boot.into(), ctx.utc_backstop)
                    .build(),
            )
            .unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );

        let setup_done = zx::Event::create();
        let utc_deadline = ctx.utc_backstop + fxr::UtcDuration::from_nanos(1_500_000_000);
        let mut utc_alarm = ctx.wake_proxy.set_and_wait_utc(
            &fta::InstantUtc { timestamp_utc: utc_deadline.into_nanos() },
            fta::SetMode::NotifySetupDone(
                setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            ),
            "utc_alarm",
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut utc_alarm).await, Poll::Pending);
        let mut setup_task = pin!(fasync::OnSignals::new(setup_done, zx::Signals::EVENT_SIGNALED));
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut setup_task).await,
            Poll::Ready(Ok(_))
        );
        // Queue a distant alarm so `imminent_guard` drops once `utc_alarm` expires.
        let mut alarm_2 = ctx.schedule_boot_alarm(15_000_000_000, "alarm_2").await;

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(500_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut utc_alarm).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));

        // Jump UTC forward so `utc_alarm` expires inside `Cmd::UtcUpdated`.
        ctx.utc_clock
            .update(
                zx::ClockUpdate::builder()
                    .absolute_value(
                        fasync::BootInstant::now().into(),
                        ctx.utc_backstop + fxr::UtcDuration::from_seconds(3),
                    )
                    .build(),
            )
            .unwrap();

        let client_lease = match TestExecutor::poll_until_stalled(&mut utc_alarm).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected utc_alarm to expire on UtcUpdated, got {other:?}"),
        };
        // Let `wake_timer_loop` finish rescheduling `alarm_2` and drop `imminent_guard`.
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_matches!(
            client_lease
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
        assert!(!ctx.is_wake_lease_closed(0));
        drop(client_lease);
        assert!(ctx.is_wake_lease_closed(0));
    }

    // When `imminent_guard` is active and canceling the head alarm causes the
    // next alarm to expire inside `Cmd::StopById`, the client must receive a
    // duplicate of the live guard wake lease rather than a closed placeholder lease.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_stop_by_id_during_imminent_guard_preserves_wake_lease() {
        // Use a 100 ms hrtimer resolution so `alarm_2` (150 ms remaining when
        // `alarm_1` is canceled at 1.15 s) still programs hardware `hrtimer`
        // and exercises the `SetScheduleDelay` expiry path inside `Cmd::StopById`.
        let mut ctx = TestContext::new_with_config(
            vec![zx::BootDuration::from_millis(100)],
            1000,
            "stop_by_id_guard",
            true,
        )
        .await;

        let mut alarm_1 = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(1_300_000_000, "alarm_2").await;
        // Queue a distant alarm so `imminent_guard` drops once `alarm_2` expires.
        let mut alarm_3 = ctx.schedule_boot_alarm(15_000_000_000, "alarm_3").await;

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(500_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));

        // Delay hardware timer setup so `alarm_2` (1.3s) expires during
        // `Cmd::StopById`'s reschedule after canceling `alarm_1` at t = 1.15s.
        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::SetScheduleDelay {
                delay: zx::BootDuration::from_millis(200),
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_150_000_000)).await;
        ctx.wake_proxy.cancel("alarm_1").unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_1).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        // Wait for `Cmd::StopById` to submit `alarm_2` with the 200 ms setup delay
        // before resetting the delay for the subsequent `alarm_3` reschedule.
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(ctx.scheduled_calls.borrow().len(), 2);

        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::SetScheduleDelay {
                delay: zx::BootDuration::ZERO,
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_350_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_2).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_2 to expire during StopById, got {other:?}"),
        };
        // Let `wake_timer_loop` finish rescheduling `alarm_3` and drop `imminent_guard`.
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_3).await, Poll::Pending);
        assert_matches!(
            client_lease
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
        assert!(!ctx.is_wake_lease_closed(0));
        drop(client_lease);
        assert!(ctx.is_wake_lease_closed(0));
    }

    // When `imminent_guard` is active and canceling the head alarm moves the
    // head to another imminent alarm, `Cmd::StopById` must cancel the prior
    // hardware wait before stopping the timer and retarget `imminent_guard` so
    // the next alarm still receives the live guard wake lease when it expires.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_stop_by_id_retargets_imminent_guard_preserves_wake_lease() {
        let ctx = TestContext::new_coarse_with_governor("stop_by_id_retarget_guard").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        // 2.2s stays >= 1s (not sub-resolution) and < 2s (`SUSPEND_GUARD`) when
        // `alarm_1` is canceled at t = 1.15s, exercising hardware reschedule plus
        // `imminent_guard` retargeting.
        let mut alarm_2 = ctx.schedule_boot_alarm(2_200_000_000, "alarm_2").await;
        // Queue a distant alarm so `imminent_guard` drops once `alarm_2` expires.
        let mut alarm_3 = ctx.schedule_boot_alarm(15_000_000_000, "alarm_3").await;

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(500_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_150_000_000)).await;
        ctx.wake_proxy.cancel("alarm_1").unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_1).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(ctx.scheduled_calls.borrow().len(), 2);
        assert!(!ctx.is_wake_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(2_200_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_2).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_2 to expire at 2.2s, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_3).await, Poll::Pending);
        assert_matches!(
            client_lease
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
        assert!(!ctx.is_wake_lease_closed(0));
        drop(client_lease);
        assert!(ctx.is_wake_lease_closed(0));
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_stale_generation_guards_ignore_raced_notifications() {
        let ctx = TestContext::new().await;
        let mut cmd_tx = ctx.alarms.get_sender();

        // Generation 0 is armed for `alarm_later`, then replaced by generation 1 for
        // `alarm_earlier`.
        let mut alarm_later = ctx.schedule_boot_alarm(200, "alarm_later").await;
        let mut alarm_earlier = ctx.schedule_boot_alarm(100, "alarm_earlier").await;
        assert_eq!(ctx.scheduled_calls.borrow().len(), 2);

        // Inject raced stale notifications for generation 0 while generation 1 is active.
        let stale_deadline = fasync::BootInstant::from_nanos(200);
        cmd_tx
            .send(Cmd::Alarm {
                expired_deadline: stale_deadline,
                keep_alive: fake_wake_lease(),
                generation: 0,
            })
            .await
            .unwrap();
        cmd_tx
            .send(Cmd::AlarmFidlError {
                expired_deadline: stale_deadline,
                error: fidl::Error::InvalidHeader,
                generation: 0,
            })
            .await
            .unwrap();
        cmd_tx
            .send(Cmd::AlarmDriverError {
                expired_deadline: stale_deadline,
                error: ffhh::DriverError::InternalError,
                timer_config_id: 0,
                resolution_nanos: 1,
                ticks: 200,
                generation: 0,
            })
            .await
            .unwrap();

        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_earlier).await, Poll::Pending);
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_later).await, Poll::Pending);
        assert_eq!(ctx.scheduled_calls.borrow().len(), 2);

        // Cancel `alarm_earlier` (generation 1) while `alarm_later` stays pending (generation 2),
        // then cancel `alarm_later` so `hrtimer_status` becomes `None`.
        ctx.wake_proxy.cancel("alarm_earlier").unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_earlier).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        // Wait for `Cmd::StopById` to finish stopping generation 1 and arming generation 2.
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_later).await, Poll::Pending);
        assert_eq!(ctx.scheduled_calls.borrow().len(), 3);

        ctx.wake_proxy.cancel("alarm_later").unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_later).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );

        // Inject stale notifications when no hardware timer is active (`hrtimer_status == None`).
        let stops_before = *ctx.stop_calls.borrow();
        cmd_tx
            .send(Cmd::Alarm {
                expired_deadline: stale_deadline,
                keep_alive: fake_wake_lease(),
                generation: 2,
            })
            .await
            .unwrap();
        cmd_tx
            .send(Cmd::AlarmFidlError {
                expired_deadline: stale_deadline,
                error: fidl::Error::InvalidHeader,
                generation: 2,
            })
            .await
            .unwrap();
        cmd_tx
            .send(Cmd::AlarmDriverError {
                expired_deadline: stale_deadline,
                error: ffhh::DriverError::Canceled,
                timer_config_id: 0,
                resolution_nanos: 1,
                ticks: 200,
                generation: 2,
            })
            .await
            .unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );
        assert_eq!(ctx.scheduled_calls.borrow().len(), 3);
        assert_eq!(*ctx.stop_calls.borrow(), stops_before);

        let mut alarm_final = ctx.schedule_boot_alarm(300, "alarm_final").await;
        assert_eq!(ctx.scheduled_calls.borrow().len(), 4);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(300)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_final).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_active_generation_driver_canceled_reschedules() {
        let mut ctx = TestContext::new().await;

        let mut alarm = ctx.schedule_boot_alarm(100, "alarm_100").await;
        assert_eq!(ctx.scheduled_calls.borrow().len(), 1);

        // Simulate the hrtimer driver canceling the active generation unexpectedly.
        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::FailActiveDriver {
                error: ffhh::DriverError::Canceled,
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

        // Active-generation `DriverError::Canceled` must clear `hrtimer_status` and reschedule
        // the pending alarm so it still fires on time.
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm).await, Poll::Pending);
        assert_eq!(ctx.scheduled_calls.borrow().len(), 2);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(100)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm).await, Poll::Ready(Ok(Ok(_))));
    }

    // When `imminent_guard` is active and active-generation `DriverError::Canceled`
    // triggers a reschedule during which the imminent alarm expires, the client must
    // receive a live duplicate of the guard wake lease rather than a closed placeholder.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_active_generation_driver_canceled_preserves_imminent_guard_lease() {
        let mut ctx = TestContext::new_with_config(
            vec![zx::BootDuration::from_millis(50)],
            1000,
            "driver_canceled_guard",
            true,
        )
        .await;

        let mut alarm_1 = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(15_000_000_000, "alarm_2").await;

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(500_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert!(!ctx.is_wake_lease_closed(0));

        // Delay hardware timer setup so `alarm_1` (1.2s) expires while rescheduling
        // after an unexpected driver cancel at t = 1.1s.
        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::SetScheduleDelay {
                delay: zx::BootDuration::from_millis(200),
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_100_000_000)).await;
        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::FailActiveDriver {
                error: ffhh::DriverError::Canceled,
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_eq!(ctx.scheduled_calls.borrow().len(), 2);

        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::SetScheduleDelay {
                delay: zx::BootDuration::ZERO,
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_300_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire with guard lease, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_matches!(
            client_lease
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
        assert!(!ctx.is_wake_lease_closed(0));
        drop(client_lease);
        assert!(ctx.is_wake_lease_closed(0));
    }

    // When an active-generation `DriverError::Canceled` arrives while the head alarm
    // is already overdue in software, `Cmd::AlarmDriverError`'s `notify_all` call must
    // expire it as a normal alarm (not an error) and reschedule the next alarm.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_active_generation_driver_canceled_overdue_reschedules() {
        let mut ctx = TestContext::new_coarse_with_governor("driver_canceled_overdue").await;

        // 1 Hz hrtimer rounds 1.2s up to 2.0s, leaving a sub-tick window where
        // `alarm_1` is overdue in software before hardware fires.
        let mut alarm_1 = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(15_000_000_000, "alarm_2").await;

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_500_000_000)).await;
        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::FailActiveDriver {
                error: ffhh::DriverError::Canceled,
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_1).await,
            Poll::Ready(Ok(Ok(_)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(ctx.scheduled_calls.borrow().len(), 2);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(15_500_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_active_generation_driver_error_fails_overdue_and_reschedules() {
        let mut ctx = TestContext::new_coarse_with_governor("driver_error_overdue").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(15_000_000_000, "alarm_2").await;

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_500_000_000)).await;
        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::FailActiveDriver {
                error: ffhh::DriverError::InternalError,
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_1).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Driver)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(ctx.scheduled_calls.borrow().len(), 2);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(15_500_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_active_generation_fidl_error_fails_overdue_alarm() {
        let mut ctx = TestContext::new_coarse_with_governor("fidl_error_overdue").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_500_000_000)).await;
        let done = zx::Event::create();
        ctx._cmd_tx
            .start_send(FakeCmd::CloseChannel {
                done: done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            })
            .unwrap();
        assert_matches!(fasync::OnSignals::new(done, zx::Signals::EVENT_SIGNALED).await, Ok(_));

        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_1).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::DriverConnection)))
        );
    }

    // When a 1 Hz coarse hardware timer wakes early within `SUSPEND_GUARD` (e.g., due to unknown
    // sub-second RTC phase), hand the hrtimer's `keep_alive` wake lease directly to
    // `ImminentGuard` without re-arming another hardware tick or calling `AcquireWakeLease`.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_early_wake_within_suspend_guard_holds_hrtimer_lease_without_rearm() {
        let mut ctx = TestContext::new_coarse_with_governor("early_wake_imminent").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(44_700_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(90_000_000_000, "alarm_2").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);
        assert_eq!(*ctx.stop_calls.borrow(), 0);

        // Hardware fires 500ms before `alarm_1`'s deadline (44.2s vs 44.7s).
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_200_000_000)).await;
        ctx.fire_active_early().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);

        // No second `StartAndWait`, no `ActivityGovernor::AcquireWakeLease`, and the hrtimer
        // `keep_alive` wake lease stays open in `ImminentGuard`.
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);
        assert_eq!(ctx.hrtimer_lease_server_tokens.borrow().len(), 1);
        assert!(!ctx.is_hrtimer_lease_closed(0));

        // Even if `before_suspend` runs before `alarm_1` expires, `ImminentGuard` already guards
        // the head so no extra `AcquireWakeLease`, `Stop`, or `StartAndWait` occurs.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_400_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);
        assert!(!ctx.is_hrtimer_lease_closed(0));

        // At 44.7s, `alarm_1` fires with a live duplicate of the hrtimer wake lease and `alarm_2`
        // (45.3s remaining -> 46 ticks) is programmed on hardware without an extra `Stop`.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_700_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire at 44.7s, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45), (1_000_000_000, 46)]);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);
        assert_eq!(
            client_lease.basic_info().unwrap().related_koid,
            ctx.hrtimer_lease_server_tokens.borrow()[0].koid().unwrap()
        );
        assert!(!is_eventpair_peer_closed(&client_lease));
        assert!(!ctx.is_hrtimer_lease_closed(0));

        // Dropping the client lease closes the hrtimer wake lease (confirming `ImminentGuard`
        // dropped its handle once `alarm_2` became the distant head).
        drop(client_lease);
        assert!(ctx.is_hrtimer_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(90_700_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // Waking early beyond `SUSPEND_GUARD` must not hold `ImminentGuard`; it drops the hrtimer
    // wake lease and reprograms hardware for the remaining duration.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_early_wake_beyond_suspend_guard_reprograms_hardware_and_drops_lease() {
        let mut ctx = TestContext::new_coarse_with_governor("early_wake_beyond_guard").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(10_000_000_000, "alarm_1").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 10)]);

        // Wake 3.0s early (beyond `SUSPEND_GUARD` = 2.0s).
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(7_000_000_000)).await;
        ctx.fire_active_early().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);

        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 10), (1_000_000_000, 3)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);
        assert_eq!(ctx.hrtimer_lease_server_tokens.borrow().len(), 1);
        assert!(ctx.is_hrtimer_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(10_000_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire at 10.0s, got {other:?}"),
        };
        assert_eq!(ctx.hrtimer_lease_server_tokens.borrow().len(), 2);
        assert!(!ctx.is_hrtimer_lease_closed(1));
        drop(client_lease);
        assert!(ctx.is_hrtimer_lease_closed(1));
    }

    // If an early wake enters `ImminentGuard` with `hrtimer_status == None` and `UtcUpdated` then
    // pushes the UTC deadline past `SUSPEND_GUARD`, hardware must be reprogrammed, `ImminentGuard`
    // dropped (closing the wake lease), and the alarm fired at the updated deadline.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_early_wake_within_suspend_guard_then_utc_updated_reprograms_hardware() {
        let mut ctx = TestContext::new_coarse_with_governor("early_wake_utc_updated").await;

        // Start UTC well above `ctx.utc_backstop` so stepping UTC backward at fake boot 44.2s
        // still satisfies Zircon's `new_synthetic_now >= backstop` check regardless of the real
        // kernel boot uptime (which can be < 10s on a freshly booted VM).
        let initial_utc = ctx.utc_backstop + fxr::UtcDuration::from_seconds(100);
        let now_boot = fasync::BootInstant::now();
        ctx.utc_clock
            .update(zx::ClockUpdate::builder().absolute_value(now_boot.into(), initial_utc).build())
            .unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );

        let utc_deadline = initial_utc + fxr::UtcDuration::from_nanos(44_700_000_000);
        let mut utc_alarm = ctx.schedule_utc_alarm(utc_deadline, "utc_alarm").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);

        // Wake early at 44.2s -> guarded by `ImminentGuard`, `hrtimer_status == None`.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_200_000_000)).await;
        ctx.fire_active_early().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut utc_alarm).await, Poll::Pending);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);
        assert!(!ctx.is_hrtimer_lease_closed(0));

        // Step UTC backward by 10s so the UTC deadline moves from boot 44.7s to boot 54.7s
        // (10.5s remaining -> 11 ticks, past `SUSPEND_GUARD`).
        ctx.utc_clock
            .update(
                zx::ClockUpdate::builder()
                    .absolute_value(
                        fasync::BootInstant::now().into(),
                        initial_utc + fxr::UtcDuration::from_nanos(34_200_000_000),
                    )
                    .build(),
            )
            .unwrap();
        assert_matches!(TestExecutor::poll_until_stalled(&mut utc_alarm).await, Poll::Pending);

        // Hardware is reprogrammed without an extra `Stop` and `ImminentGuard` drops the lease.
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45), (1_000_000_000, 11)]);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert!(ctx.is_hrtimer_lease_closed(0));
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);

        // The old 44.7s guard deadline must not fire the updated alarm.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_700_000_000)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut utc_alarm).await, Poll::Pending);

        // Alarm fires once the reprogrammed 11s hardware timer expires at 55.2s.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(55_200_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut utc_alarm).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected utc_alarm to expire at 55.2s, got {other:?}"),
        };
        assert_eq!(ctx.hrtimer_lease_server_tokens.borrow().len(), 2);
        assert!(!ctx.is_hrtimer_lease_closed(1));
        drop(client_lease);
        assert!(ctx.is_hrtimer_lease_closed(1));
    }

    // Canceling the guarded head after an early wake (with `hrtimer_status == None`) must program
    // the next alarm on hardware without an extra `Stop` and drop `ImminentGuard` (closing its
    // wake lease).
    #[fuchsia::test(allow_stalls = false)]
    async fn test_early_wake_within_suspend_guard_then_stop_by_id_schedules_next() {
        let mut ctx = TestContext::new_coarse_with_governor("early_wake_stop_by_id").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(44_700_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(90_000_000_000, "alarm_2").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_200_000_000)).await;
        ctx.fire_active_early().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);
        assert!(!ctx.is_hrtimer_lease_closed(0));

        // Cancel the guarded head; `alarm_2` (45.8s remaining -> 46 ticks) is programmed with no
        // extra `Stop`, and the guard lease closes.
        ctx.wake_proxy.cancel("alarm_1").unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_1).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45), (1_000_000_000, 46)]);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert!(ctx.is_hrtimer_lease_closed(0));
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(90_200_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // If an early wake arrives within `SUSPEND_GUARD` while `BeforeSuspend` already holds an
    // `ImminentGuard`, preserve the existing guard lease with no gap, issue no extra
    // `StartAndWait`, and expire the alarm on time with the live guard lease.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_early_wake_within_suspend_guard_preserves_existing_before_suspend_guard() {
        let mut ctx = TestContext::new_coarse_with_governor("early_wake_existing_guard").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(44_700_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(90_000_000_000, "alarm_2").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);

        // `BeforeSuspend` at 43.5s acquires a SAG wake lease and installs `ImminentGuard`.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(43_500_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));

        // Early hardware wake arrives at 44.2s while `ImminentGuard` is already active.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_200_000_000)).await;
        ctx.fire_active_early().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);

        // The existing `BeforeSuspend` guard lease stays open continuously, the redundant hrtimer
        // lease drops cleanly, and no extra `StartAndWait` is issued.
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));
        assert_eq!(ctx.hrtimer_lease_server_tokens.borrow().len(), 1);
        assert!(ctx.is_hrtimer_lease_closed(0));
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);

        // At 44.7s, `alarm_1` fires with a live duplicate of the existing `BeforeSuspend` guard
        // lease and `alarm_2` is programmed on hardware.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_700_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire at 44.7s, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(
            client_lease.basic_info().unwrap().related_koid,
            ctx.sag_state.borrow().acquired_leases[0].1.koid().unwrap()
        );
        assert!(!is_eventpair_peer_closed(&client_lease));
        assert!(!ctx.is_wake_lease_closed(0));
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45), (1_000_000_000, 46)]);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        drop(client_lease);
        assert!(ctx.is_wake_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(90_700_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // If an early hardware wake returns an already-peer-closed `keep_alive` token while no
    // `ImminentGuard` is active, fall back to rescheduling hardware instead of installing a dead
    // `ImminentGuard` so `BeforeSuspend` can acquire a live SAG wake lease.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_early_wake_with_peer_closed_lease_reprograms_hardware_instead_of_guard() {
        let mut ctx = TestContext::new_coarse_with_governor("early_wake_closed_lease").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(44_700_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(90_000_000_000, "alarm_2").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);

        // Wake 1.5s early (within `SUSPEND_GUARD` = 2.0s, at or above coarse 1.0s resolution).
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(43_200_000_000)).await;
        ctx.fire_active_early_with_closed_lease().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);

        // Hardware was stopped and reprogrammed for 2 ticks (1.5s remaining) rather than holding
        // a dead `ImminentGuard`.
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45), (1_000_000_000, 2)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);

        // Because no dead `ImminentGuard` was installed, `BeforeSuspend` acquires a live SAG wake
        // lease to guard the remaining 1.3s.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(43_400_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));

        // At 44.7s, `alarm_1` fires with a live duplicate of the SAG wake lease, canceling the
        // reprogrammed 2s hardware tick and arming `alarm_2`.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_700_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire at 44.7s, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(
            client_lease.basic_info().unwrap().related_koid,
            ctx.sag_state.borrow().acquired_leases[0].1.koid().unwrap()
        );
        assert!(!is_eventpair_peer_closed(&client_lease));
        assert!(!ctx.is_wake_lease_closed(0));
        assert_eq!(
            *ctx.scheduled_calls.borrow(),
            vec![(1_000_000_000, 45), (1_000_000_000, 2), (1_000_000_000, 46)]
        );
        assert_eq!(*ctx.stop_calls.borrow(), 2);
        drop(client_lease);
        assert!(ctx.is_wake_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(90_700_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // If an early hardware wake returns an already-peer-closed `keep_alive` token with a
    // sub-resolution (< 1.0s) remaining duration and no active `ImminentGuard`, rescheduling
    // acquires a live SAG wake lease and arms a software timer without reprogramming hardware.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_early_wake_sub_resolution_with_peer_closed_lease_acquires_sag_lease() {
        let mut ctx = TestContext::new_coarse_with_governor("early_wake_closed_sub_res").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(44_700_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(90_000_000_000, "alarm_2").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_200_000_000)).await;
        ctx.fire_active_early_with_closed_lease().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);

        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(!ctx.is_wake_lease_closed(0));

        // At 44.7s, the software timer fires `alarm_1` with the live SAG wake lease and arms
        // `alarm_2` on hardware without an extra `Stop`.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_700_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire at 44.7s, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(
            client_lease.basic_info().unwrap().related_koid,
            ctx.sag_state.borrow().acquired_leases[0].1.koid().unwrap()
        );
        assert!(!is_eventpair_peer_closed(&client_lease));
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45), (1_000_000_000, 46)]);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        drop(client_lease);
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );
        assert!(ctx.is_wake_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(90_700_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // If the head alarm's deadline passes while `Cmd::Alarm`'s `stop_hrtimer` call is in flight,
    // `Cmd::Alarm` must expire the head immediately with `keep_alive` and reschedule the next
    // alarm instead of installing `ImminentGuard`.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_early_wake_deadline_expires_during_stop_hrtimer() {
        let mut ctx = TestContext::new_coarse_with_governor("early_wake_expires_during_stop").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(44_700_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(90_000_000_000, "alarm_2").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);

        // Delay `Stop` by 600 ms so an early wake at 44.2s finishes `stop_hrtimer` at 44.8s
        // (100 ms past `alarm_1`'s 44.7s deadline).
        ctx.set_stop_delay(zx::BootDuration::from_millis(600)).await;
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_200_000_000)).await;
        ctx.fire_active_early().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);
        assert_eq!(ctx.hrtimer_lease_server_tokens.borrow().len(), 1);
        assert!(!ctx.is_hrtimer_lease_closed(0));

        ctx.set_stop_delay(zx::BootDuration::ZERO).await;

        // Complete `stop_hrtimer` at 44.8s: `expired_after_stop > 0` notifies `alarm_1` with the
        // live hrtimer wake lease and reschedules `alarm_2` (45.2s -> 46 ticks) without installing
        // an `ImminentGuard`.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_800_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire after stop_hrtimer, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45), (1_000_000_000, 46)]);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);
        assert_eq!(
            client_lease.basic_info().unwrap().related_koid,
            ctx.hrtimer_lease_server_tokens.borrow()[0].koid().unwrap()
        );
        assert!(!is_eventpair_peer_closed(&client_lease));
        assert!(!ctx.is_hrtimer_lease_closed(0));
        drop(client_lease);
        assert!(ctx.is_hrtimer_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(90_800_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // Starting an earlier imminent alarm from `(hrtimer_status == None, imminent_guard == Some)`
    // after an early wake must not issue a redundant `Stop` and must preserve the live guard wake
    // lease across both imminent alarms.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_start_earlier_alarm_during_early_wake_guard_skips_stop_and_preserves_lease() {
        let mut ctx = TestContext::new_coarse_with_governor("early_wake_start_earlier").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(44_700_000_000, "alarm_1").await;
        let mut alarm_2 = ctx.schedule_boot_alarm(90_000_000_000, "alarm_2").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_200_000_000)).await;
        ctx.fire_active_early().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);
        assert!(!ctx.is_hrtimer_lease_closed(0));

        // Schedule an earlier sub-resolution alarm at 44.5s while `hrtimer_status == None`: no
        // extra `Stop` call, a software timer is armed reusing the live guard lease (no extra
        // hardware tick or `AcquireWakeLease`), and `ImminentGuard` retargets to 44.5s.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_300_000_000)).await;
        let mut alarm_0 = ctx.schedule_boot_alarm(44_500_000_000, "alarm_0").await;
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);
        assert!(!ctx.is_hrtimer_lease_closed(0));

        // At 44.5s, `alarm_0` expires with the guard lease and dropping its handle keeps the lease
        // open because `alarm_1` (44.7s) is still within `SUSPEND_GUARD`.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_500_000_000)).await;
        let client_lease_0 = match TestExecutor::poll_until_stalled(&mut alarm_0).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_0 to expire at 44.5s, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_eq!(
            client_lease_0.basic_info().unwrap().related_koid,
            ctx.hrtimer_lease_server_tokens.borrow()[0].koid().unwrap()
        );
        drop(client_lease_0);
        assert!(!ctx.is_hrtimer_lease_closed(0));

        // At 44.7s, `alarm_1` expires with the same guard lease, `alarm_2` is armed on hardware,
        // and dropping `client_lease_1` closes the hrtimer wake lease.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_700_000_000)).await;
        let client_lease_1 = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm_1 to expire at 44.7s, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_2).await, Poll::Pending);
        assert_eq!(
            client_lease_1.basic_info().unwrap().related_koid,
            ctx.hrtimer_lease_server_tokens.borrow()[0].koid().unwrap()
        );
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45), (1_000_000_000, 46)]);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert!(!ctx.is_hrtimer_lease_closed(0));
        drop(client_lease_1);
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );
        assert!(ctx.is_hrtimer_lease_closed(0));

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(90_700_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // Replacing the guarded head alarm with a distant deadline from
    // `(hrtimer_status == None, imminent_guard == Some)` must skip a redundant `Stop`, arm the
    // new deadline on hardware, and drop `ImminentGuard` (closing its wake lease).
    #[fuchsia::test(allow_stalls = false)]
    async fn test_start_replacing_early_wake_guarded_alarm_with_distant_deadline() {
        let mut ctx = TestContext::new_coarse_with_governor("early_wake_replace_distant").await;

        let mut alarm_1 = ctx.schedule_boot_alarm(44_700_000_000, "alarm_1").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_200_000_000)).await;
        ctx.fire_active_early().await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm_1).await, Poll::Pending);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45)]);
        assert!(!ctx.is_hrtimer_lease_closed(0));

        // Replace `"alarm_1"` with a distant 90.0s deadline (45.7s remaining -> 46 ticks).
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_300_000_000)).await;
        let mut alarm_1_replaced = ctx.schedule_boot_alarm(90_000_000_000, "alarm_1").await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_1).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 45), (1_000_000_000, 46)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);
        assert!(ctx.is_hrtimer_lease_closed(0));

        // Old 44.7s guard deadline must not fire the replaced alarm.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(44_700_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_1_replaced).await,
            Poll::Pending
        );

        // Replaced alarm fires at 44.3s + 46.0s = 90.3s with a fresh hrtimer wake lease.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(90_300_000_000)).await;
        let client_lease = match TestExecutor::poll_until_stalled(&mut alarm_1_replaced).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected replaced alarm_1 to expire at 90.3s, got {other:?}"),
        };
        assert_eq!(ctx.hrtimer_lease_server_tokens.borrow().len(), 2);
        assert!(!ctx.is_hrtimer_lease_closed(1));
        drop(client_lease);
        assert!(ctx.is_hrtimer_lease_closed(1));
    }

    // A sub-resolution deadline on a coarse 1s hrtimer fires on time via an in-process timer
    // while holding a real SAG wake lease, without programming the hrtimer.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_sub_resolution_alarm_uses_software_timer_with_wake_lease() {
        let ctx = TestContext::new_coarse_with_governor("subres_sw_timer").await;

        let deadline = zx::BootInstant::from_nanos(50_000_000); // 50ms < 1s
        let setup_done = zx::Event::create();
        let mut set_task = ctx.wake_proxy.set_and_wait(
            deadline.into(),
            fta::SetMode::NotifySetupDone(
                setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            ),
            "subres_50ms".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task).await, Poll::Pending);

        let mut setup_done_task =
            pin!(fasync::OnSignals::new(setup_done, zx::Signals::EVENT_SIGNALED));
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut setup_done_task).await,
            Poll::Ready(Ok(_))
        );

        // Hrtimer must not be programmed; SAG wake lease must be active.
        assert!(ctx.scheduled_calls.borrow().is_empty());
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases[0].0, SUB_RESOLUTION_LEASE_NAME);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        // Must not fire early at 49ms.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(49_000_000)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        // Fires right at 50ms and hands off the real SAG wake lease to the caller.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(50_000_000)).await;
        let caller_lease = match TestExecutor::poll_until_stalled(&mut set_task).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected alarm to fire with wake lease, got {other:?}"),
        };
        assert!(ctx.scheduled_calls.borrow().is_empty());
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        // Once the caller drops the handed-off lease, the SAG wake lease closes cleanly.
        drop(caller_lease);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
    }

    // Without SAG (or when SAG returns an error), sub-resolution deadlines fall back to 1 tick
    // of the hardware timer so suspend-wake guarantees are never lost.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_sub_resolution_alarm_falls_back_to_hrtimer_without_sag() {
        let ctx = TestContext::new_with_config(
            vec![zx::BootDuration::from_seconds(1)],
            1000,
            "subres_no_sag",
            false,
        )
        .await;

        let deadline = zx::BootInstant::from_nanos(50_000_000);
        let setup_done = zx::Event::create();
        let mut set_task = ctx.wake_proxy.set_and_wait(
            deadline.into(),
            fta::SetMode::NotifySetupDone(
                setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            ),
            "subres_fallback".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 1)]);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(50_000_000)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task).await, Poll::Pending);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_sub_resolution_alarm_falls_back_to_hrtimer_on_sag_error() {
        let ctx = TestContext::new_coarse_with_governor("subres_sag_error").await;
        ctx.sag_state.borrow_mut().fail_with = Some(fps::AcquireWakeLeaseError::Internal);

        let deadline = zx::BootInstant::from_nanos(50_000_000);
        let mut set_task = ctx.wake_proxy.set_and_wait(
            deadline.into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "subres_sag_err".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 1)]);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // Preempting an active hardware timer with a sub-resolution alarm stops the hrtimer,
    // fires the sub-resolution alarm on time, and then re-arms the hrtimer for the later alarm.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_sub_resolution_preempts_hrtimer_then_rearms_hrtimer() {
        let ctx = TestContext::new_coarse_with_governor("subres_preempt").await;

        let mut long_task = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(5_000_000_000).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "long_5s".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut long_task).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 5)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);

        let mut short_task = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(100_000_000).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "short_100ms".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut short_task).await, Poll::Pending);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        // Short alarm fires at 100ms, and the 5s alarm (4.9s remaining -> 5 x 1s) re-arms hrtimer.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(100_000_000)).await;
        let short_lease = match TestExecutor::poll_until_stalled(&mut short_task).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected short alarm to fire, got {other:?}"),
        };
        drop(short_lease);
        // Let the alarm loop finish re-arming the hardware timer and release its `keep_alive`.
        assert_matches!(TestExecutor::poll_until_stalled(&mut long_task).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 5), (1_000_000_000, 5)]);

        // Long alarm fires once the re-armed 5s hrtimer completes at 5.1s.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(5_100_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut long_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // Canceling an active sub-resolution alarm immediately drops its wake lease and does not
    // issue an unnecessary hrtimer Stop IPC.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_cancel_sub_resolution_alarm_drops_wake_lease_without_stopping_hrtimer() {
        let ctx = TestContext::new_coarse_with_governor("subres_cancel").await;

        let mut short_task = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(200_000_000).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "short_200ms".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut short_task).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);
        assert_eq!(*ctx.stop_calls.borrow(), 0);

        ctx.wake_proxy.cancel("short_200ms").unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut short_task).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        // Allow `handle_cancel` to observe `done` and drop its `log_long_op!` timer.
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
        assert_eq!(*ctx.stop_calls.borrow(), 0);
        assert!(ctx.scheduled_calls.borrow().is_empty());
    }

    // Back-to-back sub-resolution alarms reuse the already-held SAG wake lease without
    // extra `AcquireWakeLease` IPCs, while a >=1s deadline (including inexact 1.35s) still
    // uses a single coarse hrtimer wake with 0 SAG wake leases acquired initially.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_sub_resolution_back_to_back_and_coarse_threshold() {
        let ctx = TestContext::new_coarse_with_governor("subres_threshold").await;

        // 1.35s >= 1s must go directly to 2 x 1s hrtimer without acquiring a SAG wake lease.
        let mut coarse_task = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(1_350_000_000).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "coarse_1350ms".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut coarse_task).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);

        // Schedule two sub-resolution alarms at 200ms and 500ms, preempting the coarse hrtimer.
        let mut task_500 = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(500_000_000).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "subres_500ms".into(),
        );
        let mut task_200 = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(200_000_000).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "subres_200ms".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut task_200).await, Poll::Pending);
        assert_matches!(TestExecutor::poll_until_stalled(&mut task_500).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);

        // 200ms fires on time, then 500ms (300ms remaining) reuses the held wake lease.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(200_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut task_200).await,
            Poll::Ready(Ok(Ok(_)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut task_500).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);

        // 500ms fires on time, then coarse_1350ms has only 850ms remaining (< 1s), so it
        // finishes accurately at 1.35s via software timer, reusing the same SAG wake lease.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(500_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut task_500).await,
            Poll::Ready(Ok(Ok(_)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut coarse_task).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_350_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut coarse_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
    }

    // If a sub-resolution deadline elapses while awaiting ActivityGovernor.AcquireWakeLease,
    // the alarm is delivered immediately with the newly acquired real wake lease.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_sub_resolution_expires_during_wake_lease_acquire() {
        let ctx = TestContext::new_coarse_with_governor("subres_expire_during_acquire").await;
        ctx.sag_state.borrow_mut().acquire_delay = zx::BootDuration::from_millis(20);

        let mut set_task = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(10_000_000).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "subres_10ms".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task).await, Poll::Pending);

        // Advance 20ms so AcquireWakeLease completes after the 10ms deadline already passed.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(20_000_000)).await;
        let caller_lease = match TestExecutor::poll_until_stalled(&mut set_task).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected immediate expiry with real wake lease, got {other:?}"),
        };
        assert!(ctx.scheduled_calls.borrow().is_empty());
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);
        drop(caller_lease);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
    }

    // Canceling an active sub-resolution software timer while another sub-resolution
    // alarm remains reuses the already-held SAG wake lease without issuing another
    // `AcquireWakeLease` IPC or falling back to coarse `hrtimer` if SAG is failing.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_cancel_sub_resolution_reuses_held_wake_lease() {
        let ctx = TestContext::new_coarse_with_governor("subres_cancel_reuses_lease").await;

        let mut first_task = ctx.schedule_boot_alarm(100_000_000, "first_100ms").await;
        let mut second_task = ctx.schedule_boot_alarm(120_000_000, "second_120ms").await;
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(90_000_000)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut first_task).await, Poll::Pending);

        // Make any new `AcquireWakeLease` slow and failing; canceling `first_100ms` must
        // reuse the held wake lease directly without hitting SAG again.
        {
            let mut sag = ctx.sag_state.borrow_mut();
            sag.acquire_delay = zx::BootDuration::from_millis(50);
            sag.fail_with = Some(fps::AcquireWakeLeaseError::Internal);
        }

        ctx.wake_proxy.cancel("first_100ms").unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut first_task).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut second_task).await, Poll::Pending);
        assert!(ctx.scheduled_calls.borrow().is_empty());
        assert_eq!(ctx.sag_state.borrow().request_count, 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(120_000_000)).await;
        let caller_lease = match TestExecutor::poll_until_stalled(&mut second_task).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => {
                panic!("expected second_120ms to fire on time with reused lease, got {other:?}")
            }
        };
        assert!(ctx.scheduled_calls.borrow().is_empty());
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);
        drop(caller_lease);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
    }

    // Preempting an active sub-resolution software timer from `Cmd::Start` with
    // `SetMode::KeepAlive(fake_lease)` must prefer Timekeeper's held SAG wake lease over
    // the arbitrary caller token and reuse it for the replacement sub-resolution timer.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_start_keep_alive_prefers_held_sag_lease_over_client_token() {
        let ctx = TestContext::new_coarse_with_governor("start_keep_alive_prefers_sag").await;

        let mut later_task = ctx.schedule_boot_alarm(200_000_000, "later_200ms").await;
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        // Even if SAG fails now and `Cmd::Start` brings a placeholder `SetMode::KeepAlive`
        // eventpair, `stop_and_reschedule` must retain and reuse the existing SAG lease.
        ctx.sag_state.borrow_mut().fail_with = Some(fps::AcquireWakeLeaseError::Internal);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(50_000_000)).await;
        let mut earlier_task = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(100_000_000).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "earlier_100ms".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut earlier_task).await, Poll::Pending);
        assert!(ctx.scheduled_calls.borrow().is_empty());
        assert_eq!(ctx.sag_state.borrow().request_count, 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(100_000_000)).await;
        let earlier_lease = match TestExecutor::poll_until_stalled(&mut earlier_task).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected earlier_100ms to fire with SAG wake lease, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut later_task).await, Poll::Pending);
        assert_matches!(
            earlier_lease
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);
        drop(earlier_lease);
        // `later_200ms` still keeps the reused SAG wake lease open until it fires.
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(200_000_000)).await;
        let later_lease = match TestExecutor::poll_until_stalled(&mut later_task).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => {
                panic!("expected later_200ms to fire with reused SAG wake lease, got {other:?}")
            }
        };
        drop(later_lease);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
    }

    // A UTC clock update while a sub-resolution software timer is active retains and reuses
    // the held wake lease across rescheduling without an extra `AcquireWakeLease` IPC, and
    // delivers it to any UTC alarm that expires as a result of the clock jump.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_utc_update_retains_and_reuses_software_wake_lease() {
        let ctx = TestContext::new_coarse_with_governor("subres_utc_retains_lease").await;

        let now_boot = fasync::BootInstant::now();
        ctx.utc_clock
            .update(
                zx::ClockUpdate::builder()
                    .absolute_value(now_boot.into(), ctx.utc_backstop)
                    .build(),
            )
            .unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );

        let setup_done_1 = zx::Event::create();
        let mut early_utc = ctx.wake_proxy.set_and_wait_utc(
            &fta::InstantUtc {
                timestamp_utc: (ctx.utc_backstop + fxr::UtcDuration::from_millis(50)).into_nanos(),
            },
            fta::SetMode::NotifySetupDone(
                setup_done_1.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            ),
            "utc_50ms".into(),
        );
        let setup_done_2 = zx::Event::create();
        let mut later_utc = ctx.wake_proxy.set_and_wait_utc(
            &fta::InstantUtc {
                timestamp_utc: (ctx.utc_backstop + fxr::UtcDuration::from_millis(150)).into_nanos(),
            },
            fta::SetMode::NotifySetupDone(
                setup_done_2.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            ),
            "utc_150ms".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut early_utc).await, Poll::Pending);
        assert_matches!(TestExecutor::poll_until_stalled(&mut later_utc).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        // Jump UTC forward by 100ms so `utc_50ms` expires immediately while `utc_150ms`
        // remains 50ms in the future (sub-resolution), reusing the existing SAG lease.
        ctx.utc_clock
            .update(
                zx::ClockUpdate::builder()
                    .absolute_value(
                        now_boot.into(),
                        ctx.utc_backstop + fxr::UtcDuration::from_millis(100),
                    )
                    .build(),
            )
            .unwrap();
        let early_lease = match TestExecutor::poll_until_stalled(&mut early_utc).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => {
                panic!("expected early UTC alarm to receive retained wake lease, got {other:?}")
            }
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut later_utc).await, Poll::Pending);
        assert!(ctx.scheduled_calls.borrow().is_empty());
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);
        drop(early_lease);
        // `utc_150ms` holds the duplicated SAG wake lease open until it fires.
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(50_000_000)).await;
        let later_lease = match TestExecutor::poll_until_stalled(&mut later_utc).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected later UTC alarm to fire on time, got {other:?}"),
        };
        drop(later_lease);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
    }

    #[fuchsia::test]
    fn test_timer_config_is_sub_resolution_boundaries() {
        let coarse = TimerConfig {
            resolutions: vec![zx::BootDuration::from_seconds(1)],
            max_ticks: 1000,
            id: 0,
        };
        assert!(!coarse.is_sub_resolution(zx::BootDuration::from_nanos(-1)));
        assert!(!coarse.is_sub_resolution(zx::BootDuration::ZERO));
        assert!(coarse.is_sub_resolution(zx::BootDuration::from_nanos(1)));
        assert!(coarse.is_sub_resolution(zx::BootDuration::from_nanos(999_999_999)));
        assert!(!coarse.is_sub_resolution(zx::BootDuration::from_seconds(1)));

        let multi = TimerConfig {
            resolutions: vec![
                zx::BootDuration::from_seconds(1),
                zx::BootDuration::from_millis(100),
            ],
            max_ticks: 1000,
            id: 0,
        };
        assert!(multi.is_sub_resolution(zx::BootDuration::from_millis(50)));
        assert!(!multi.is_sub_resolution(zx::BootDuration::from_millis(100)));

        let zero_ticks = TimerConfig {
            resolutions: vec![zx::BootDuration::from_seconds(1)],
            max_ticks: 0,
            id: 0,
        };
        assert!(!zero_ticks.is_sub_resolution(zx::BootDuration::from_millis(50)));

        let empty = TimerConfig::new_empty();
        assert!(!empty.is_sub_resolution(zx::BootDuration::from_millis(50)));
    }

    // When optional ActivityGovernor closes with PEER_CLOSED, `acquire_wake_lease` falls back
    // to hardware `hrtimer` and short-circuits subsequent calls via `proxy.is_closed()`.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_sub_resolution_falls_back_on_closed_sag_channel() {
        let ctx = TestContext::new_coarse_with_governor("subres_sag_closed").await;
        ctx.sag_state.borrow_mut().close_channel = true;

        let mut first = ctx.schedule_boot_alarm(50_000_000, "first_50ms").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 1)]);
        assert_eq!(ctx.sag_state.borrow().request_count, 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut first).await, Poll::Ready(Ok(Ok(_))));

        // Second sub-resolution alarm hits `proxy.is_closed()` fast path without another IPC.
        let mut second = ctx.schedule_boot_alarm(1_050_000_000, "second_50ms").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 1), (1_000_000_000, 1)]);
        assert_eq!(ctx.sag_state.borrow().request_count, 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(2_000_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut second).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // `Cmd::BeforeSuspend` while a sub-resolution software timer is active reuses `software_lease`
    // without issuing a second `AcquireWakeLease` IPC, and closes it once the alarm completes.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_before_suspend_reuses_active_software_wake_lease() {
        let ctx = TestContext::new_coarse_with_governor("before_suspend_reuses_sw").await;

        let mut alarm = ctx.schedule_boot_alarm(200_000_000, "subres_200ms").await;
        assert!(ctx.scheduled_calls.borrow().is_empty());
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(50_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert_eq!(ctx.sag_state.borrow().request_count, 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(200_000_000)).await;
        let caller_lease = match TestExecutor::poll_until_stalled(&mut alarm).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected subres_200ms to fire with reused lease, got {other:?}"),
        };
        // Drain any raced `Cmd::ExpireOverdue` so `imminent_guard` is dropped before checking.
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );
        assert_matches!(
            caller_lease
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);
        drop(caller_lease);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
    }

    // When a hardware timer alarm completes (`was_hardware == true`) and the next alarm is
    // sub-resolution, Timekeeper acquires a SAG wake lease and arms a software timer.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_hardware_alarm_transitions_to_sub_resolution_software_timer() {
        let ctx = TestContext::new_coarse_with_governor("hw_to_subres").await;

        let mut hw_alarm = ctx.schedule_boot_alarm(1_000_000_000, "hw_1s").await;
        let mut subres_alarm = ctx.schedule_boot_alarm(1_200_000_000, "subres_1200ms").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 1)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut hw_alarm).await,
            Poll::Ready(Ok(Ok(_)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut subres_alarm).await, Poll::Pending);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 1)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases[0].0, SUB_RESOLUTION_LEASE_NAME);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_200_000_000)).await;
        let caller_lease = match TestExecutor::poll_until_stalled(&mut subres_alarm).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected subres_1200ms to fire at 1.2s, got {other:?}"),
        };
        assert_matches!(
            caller_lease
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
        drop(caller_lease);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
    }

    // Canceling a sub-resolution software timer when a coarse (`>= finest_resolution`) alarm
    // remains re-arms hardware `hrtimer`, avoids an extra hrtimer Stop IPC, and drops the lease.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_cancel_sub_resolution_rearms_coarse_hrtimer_and_drops_lease() {
        let ctx = TestContext::new_coarse_with_governor("cancel_subres_rearms_hw").await;

        let mut long_alarm = ctx.schedule_boot_alarm(5_000_000_000, "long_5s").await;
        let mut short_alarm = ctx.schedule_boot_alarm(200_000_000, "short_200ms").await;
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        ctx.wake_proxy.cancel("short_200ms").unwrap();
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut short_alarm).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut long_alarm).await, Poll::Pending);
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 5), (1_000_000_000, 5)]);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(5_000_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut long_alarm).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // When `Cmd::Start` arrives with a placeholder `SetMode::KeepAlive` while an earlier alarm
    // is overdue on a coarse hrtimer, Timekeeper must acquire its own SAG wake lease for the
    // overdue alarm rather than handing it the caller's unbacked token.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_start_keep_alive_behind_overdue_head_acquires_sag_lease() {
        let ctx = TestContext::new_coarse_with_governor("start_keep_alive_overdue").await;

        let mut overdue_alarm = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_500_000_000)).await;
        let mut later_alarm = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(15_000_000_000).into(),
            fta::SetMode::KeepAlive(fake_wake_lease()),
            "alarm_2".into(),
        );
        let client_lease = match TestExecutor::poll_until_stalled(&mut overdue_alarm).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected overdue alarm_1 to expire on Start, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut later_alarm).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert_matches!(
            client_lease
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);
        drop(client_lease);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(15_500_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut later_alarm).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // If `acquire_wake_lease` fails at the start of `Cmd::BeforeSuspend`, Timekeeper must not
    // issue a second redundant failing `AcquireWakeLease` IPC in the same turn.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_before_suspend_sag_error_does_not_retry_acquire_in_same_turn() {
        let ctx = TestContext::new_coarse_with_governor("before_suspend_no_retry").await;

        let mut alarm = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);

        ctx.sag_state.borrow_mut().fail_with = Some(fps::AcquireWakeLeaseError::Internal);
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(500_000_000)).await;
        ctx.alarms.before_suspend().await;
        assert_eq!(ctx.sag_state.borrow().request_count, 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 0);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(2_000_000_000)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm).await, Poll::Ready(Ok(Ok(_))));
    }

    // If a sub-resolution alarm's deadline elapses while `AcquireWakeLease` stalls and then fails,
    // the alarm is notified immediately without programming a spurious hardware timer.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_sub_resolution_expires_during_failed_wake_lease_acquire() {
        let ctx = TestContext::new_coarse_with_governor("subres_expire_on_sag_fail").await;
        {
            let mut sag = ctx.sag_state.borrow_mut();
            sag.acquire_delay = zx::BootDuration::from_millis(100);
            sag.fail_with = Some(fps::AcquireWakeLeaseError::Internal);
        }

        let setup_done = zx::Event::create();
        let mut set_task = ctx.wake_proxy.set_and_wait(
            zx::BootInstant::from_nanos(50_000_000).into(),
            fta::SetMode::NotifySetupDone(
                setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            ),
            "subres_50ms_fail".into(),
        );
        assert_matches!(TestExecutor::poll_until_stalled(&mut set_task).await, Poll::Pending);

        // Advance past both the 50ms deadline and the 100ms failing SAG call.
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(100_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut set_task).await,
            Poll::Ready(Ok(Ok(_)))
        );
        let mut setup_done_task =
            pin!(fasync::OnSignals::new(setup_done, zx::Signals::EVENT_SIGNALED));
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut setup_done_task).await,
            Poll::Ready(Ok(_))
        );
        assert_eq!(ctx.sag_state.borrow().request_count, 1);
        assert!(ctx.scheduled_calls.borrow().is_empty());
    }

    // Overwriting an existing alarm using the same `alarm_id` across the sub-resolution threshold
    // (coarse -> sub-resolution -> coarse) cleanly stops/re-arms the hrtimer and acquires/releases
    // the software-timer SAG wake lease.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_same_id_reschedule_across_sub_resolution_boundary() {
        let ctx = TestContext::new_coarse_with_governor("same_id_subres_boundary").await;

        let mut coarse_1 = ctx.schedule_boot_alarm(5_000_000_000, "shared_id").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 5)]);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);

        // Overwrite with a sub-resolution deadline using the same alarm_id.
        let mut subres = ctx.schedule_boot_alarm(100_000_000, "shared_id").await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut coarse_1).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 5)]);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        // Overwrite back to a coarse deadline using the same alarm_id.
        let mut coarse_2 = ctx.schedule_boot_alarm(4_000_000_000, "shared_id").await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut subres).await,
            Poll::Ready(Ok(Err(fta::WakeAlarmsError::Dropped)))
        );
        assert_eq!(*ctx.stop_calls.borrow(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 5), (1_000_000_000, 4)]);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(4_000_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut coarse_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }

    // When `Cmd::BeforeSuspend` flushes an overdue head alarm on a coarse hrtimer and the next
    // alarm is sub-resolution, it reuses the acquired SAG wake lease for both the overdue alarm
    // notification and the replacement software timer without a second SAG RPC.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_before_suspend_flushes_overdue_head_into_sub_resolution_timer() {
        let ctx = TestContext::new_coarse_with_governor("before_suspend_overdue_subres").await;

        let mut overdue = ctx.schedule_boot_alarm(1_200_000_000, "alarm_1").await;
        let mut subres_next = ctx.schedule_boot_alarm(1_700_000_000, "alarm_2").await;
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);
        assert_eq!(ctx.sag_state.borrow().request_count, 0);

        // At 1.5s, `alarm_1` (1.2s) is overdue and `alarm_2` (1.7s) is 200ms away (< 1s).
        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_500_000_000)).await;
        ctx.alarms.before_suspend().await;

        let overdue_lease = match TestExecutor::poll_until_stalled(&mut overdue).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected overdue alarm_1 to fire on BeforeSuspend, got {other:?}"),
        };
        assert_matches!(TestExecutor::poll_until_stalled(&mut subres_next).await, Poll::Pending);
        assert_eq!(ctx.sag_state.borrow().request_count, 1);
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);
        assert_matches!(
            overdue_lease
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
        drop(overdue_lease);
        // Software timer + guard keep the reused SAG wake lease alive until 1.7s.
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 1);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_700_000_000)).await;
        let next_lease = match TestExecutor::poll_until_stalled(&mut subres_next).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected subres alarm_2 to fire on time at 1.7s, got {other:?}"),
        };
        assert_matches!(
            next_lease
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::TimedOut(_)
        );
        drop(next_lease);
        // Allow the alarm loop to finish processing `Cmd::Alarm` and release its guard lease.
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
    }

    // Coarse alarms that never request a wake lease must not trigger the lazy
    // `ActivityGovernor` connector at startup or during alarm execution.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_lazy_governor_not_connected_for_coarse_alarm() {
        let (ctx, connect_calls) =
            TestContext::new_coarse_with_lazy_governor("lazy_gov_unused", true).await;
        assert_eq!(connect_calls.get(), 0);

        let mut alarm = ctx.schedule_boot_alarm(2_000_000_000, "coarse").await;
        assert_eq!(connect_calls.get(), 0);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 2)]);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(2_000_000_000)).await;
        assert_matches!(TestExecutor::poll_until_stalled(&mut alarm).await, Poll::Ready(Ok(Ok(_))));
        assert_eq!(connect_calls.get(), 0);
    }

    // The lazy `ActivityGovernor` connector runs once on the first wake-lease request
    // and caches the proxy across subsequent requests.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_lazy_governor_connects_once_and_caches_proxy() {
        let (ctx, connect_calls) =
            TestContext::new_coarse_with_lazy_governor("lazy_gov_cached", true).await;
        assert_eq!(connect_calls.get(), 0);

        let mut alarm_1 = ctx.schedule_boot_alarm(400_000_000, "subres_1").await;
        assert_eq!(connect_calls.get(), 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 1);
        assert!(ctx.scheduled_calls.borrow().is_empty());

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(400_000_000)).await;
        let lease_1 = match TestExecutor::poll_until_stalled(&mut alarm_1).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected subres_1 to fire at 400ms, got {other:?}"),
        };
        drop(lease_1);
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);

        // Second sub-resolution alarm reuses the cached proxy without calling `connect` again.
        let mut alarm_2 = ctx.schedule_boot_alarm(800_000_000, "subres_2").await;
        assert_eq!(connect_calls.get(), 1);
        assert_eq!(ctx.sag_state.borrow().acquired_leases.len(), 2);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(800_000_000)).await;
        let lease_2 = match TestExecutor::poll_until_stalled(&mut alarm_2).await {
            Poll::Ready(Ok(Ok(lease))) => lease,
            other => panic!("expected subres_2 to fire at 800ms, got {other:?}"),
        };
        drop(lease_2);
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut std::future::pending::<()>()).await,
            Poll::Pending
        );
        assert_eq!(ctx.sag_state.borrow().active_lease_count(), 0);
    }

    // If the lazy `ActivityGovernor` connector returns `None`, cache the absence
    // without retrying and fall back to programming the hardware timer.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_lazy_governor_returning_none_falls_back_without_retrying() {
        let (ctx, connect_calls) =
            TestContext::new_coarse_with_lazy_governor("lazy_gov_none", false).await;
        assert_eq!(connect_calls.get(), 0);

        let mut alarm_1 = ctx.schedule_boot_alarm(400_000_000, "subres_1").await;
        assert_eq!(connect_calls.get(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 1)]);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_1).await,
            Poll::Ready(Ok(Ok(_)))
        );

        let mut alarm_2 = ctx.schedule_boot_alarm(1_400_000_000, "subres_2").await;
        assert_eq!(connect_calls.get(), 1);
        assert_eq!(*ctx.scheduled_calls.borrow(), vec![(1_000_000_000, 1), (1_000_000_000, 1)]);

        TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(2_000_000_000)).await;
        assert_matches!(
            TestExecutor::poll_until_stalled(&mut alarm_2).await,
            Poll::Ready(Ok(Ok(_)))
        );
    }
}
