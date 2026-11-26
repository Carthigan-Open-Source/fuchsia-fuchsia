// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Cobalt metrics reporting for sysmem (`sysmem_metrics` project ID 15).
//!
//! Runs on the single-threaded `LocalExecutor`, buffering occurrence counts and exponential
//! histogram buckets until a `fuchsia.metrics.MetricEventLogger` connection is established.

use fidl_fuchsia_metrics as fmetrics;
use fuchsia_async as fasync;
use metrics::sysmem_metrics;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

pub use metrics::sysmem_metrics::UnusedPageCheckMetricDimensionEvent;

/// Period over which successful unused-page pattern checks are batched before flushing to Cobalt.
const UNUSED_PAGE_CHECK_FLUSH_SUCCESS_PERIOD: zx::MonotonicDuration =
    zx::MonotonicDuration::from_minutes(30);

/// Default minimum interval between `LogMetricEvents` RPC batches sent to Cobalt.
const DEFAULT_MIN_LOGGING_PERIOD: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

/// Backoff delay before retrying `connect_from_incoming` after a Cobalt logger error.
const RECONNECT_BACKOFF: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

/// Exponential bucket floor table for Cobalt integer histograms.
struct ExponentialBucketFloors {
    floors: Vec<i64>,
}

impl ExponentialBucketFloors {
    fn new(floor: i64, num_buckets: u32, initial_step: u32, step_multiplier: u32) -> Self {
        let mut floors = Vec::with_capacity((num_buckets + 1) as usize);
        floors.push(floor);
        let mut offset = i64::from(initial_step);
        for _ in 1..=num_buckets {
            floors.push(floor.saturating_add(offset));
            offset = offset.saturating_mul(i64::from(step_multiplier));
        }
        Self { floors }
    }

    /// Computes the Cobalt bucket index for `val`:
    /// * `0`: underflow (`val < floors[0]`)
    /// * `1..=num_buckets`: `floors[i - 1] <= val < floors[i]`
    /// * `num_buckets + 1` (`floors.len()`): overflow (`val >= floors[num_buckets]`)
    fn bucket_index(&self, val: i64) -> u32 {
        if val < self.floors[0] {
            return 0;
        }
        for i in 1..self.floors.len() {
            if val >= self.floors[i - 1] && val < self.floors[i] {
                return i as u32;
            }
        }
        self.floors.len() as u32
    }
}

struct MetricsState {
    logger: Option<fmetrics::MetricEventLoggerProxy>,
    logger_generation: u64,
    // Pending occurrence counts keyed by `(metric_id, event_code)`.
    pending_counts: HashMap<(u32, u32), u64>,
    // Pending histogram tallies keyed by `(metric_id, event_code)` -> `(bucket_index -> count)`.
    pending_histograms: HashMap<(u32, u32), BTreeMap<u32, u64>>,
    last_flush_time: zx::MonotonicInstant,
    min_logging_period: zx::MonotonicDuration,
    flush_in_flight: bool,
    connect_from_incoming_enabled: bool,
    reconnect_in_flight: bool,
    #[cfg(test)]
    factory_connector: Option<Box<dyn FnMut() -> Option<fmetrics::MetricEventLoggerFactoryProxy>>>,
}

impl Default for MetricsState {
    fn default() -> Self {
        Self {
            logger: None,
            logger_generation: 0,
            pending_counts: HashMap::new(),
            pending_histograms: HashMap::new(),
            last_flush_time: zx::MonotonicInstant::INFINITE_PAST,
            min_logging_period: DEFAULT_MIN_LOGGING_PERIOD,
            flush_in_flight: false,
            connect_from_incoming_enabled: false,
            reconnect_in_flight: false,
            #[cfg(test)]
            factory_connector: None,
        }
    }
}

impl MetricsState {
    fn has_pending_events(&self) -> bool {
        !self.pending_counts.is_empty() || !self.pending_histograms.is_empty()
    }
}

/// Manages Cobalt telemetry for sysmem (`unused_page_check`, `weak_vmo_events`, and
/// `weak_vmo_histograms`).
pub struct SysmemMetrics {
    state: Rc<RefCell<MetricsState>>,
    weak_vmo_histogram_buckets: ExponentialBucketFloors,
    unused_page_check_pending_success_count: u64,
    unused_page_check_last_flush_time: zx::MonotonicInstant,
    scope: Option<fasync::Scope>,
}

impl Default for SysmemMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl SysmemMetrics {
    /// Creates an unconnected `SysmemMetrics` instance. Events recorded before calling
    /// [`SysmemMetrics::connect_from_incoming`] or [`SysmemMetrics::set_logger_proxy`] are
    /// buffered and flushed once a logger is attached.
    pub fn new() -> Self {
        let weak_vmo_histogram_buckets = ExponentialBucketFloors::new(
            sysmem_metrics::WEAK_VMO_HISTOGRAMS_INT_BUCKETS_FLOOR,
            sysmem_metrics::WEAK_VMO_HISTOGRAMS_INT_BUCKETS_NUM_BUCKETS,
            sysmem_metrics::WEAK_VMO_HISTOGRAMS_INT_BUCKETS_INITIAL_STEP,
            sysmem_metrics::WEAK_VMO_HISTOGRAMS_INT_BUCKETS_STEP_MULTIPLIER_FLOAT as u32,
        );
        Self {
            state: Rc::new(RefCell::new(MetricsState::default())),
            weak_vmo_histogram_buckets,
            unused_page_check_pending_success_count: 0,
            unused_page_check_last_flush_time: zx::MonotonicInstant::INFINITE_PAST,
            scope: None,
        }
    }

    fn ensure_scope_handle(&mut self) -> fasync::ScopeHandle {
        self.scope.get_or_insert_with(|| fasync::Scope::new_with_name("sysmem-metrics")).to_handle()
    }

    /// Opportunistically connects to `fuchsia.metrics.MetricEventLoggerFactory` from the
    /// component's incoming namespace and creates a `MetricEventLogger` for the sysmem project.
    ///
    /// Relies on FIDL pipelining: `proxy` is attached immediately before
    /// `create_metric_event_logger` completes so queued `log_metric_events` messages are delivered
    /// once Cobalt binds `server_end`, or fail (clearing `state.logger` and scheduling a backoff
    /// reconnect when events are pending) if logger creation fails.
    ///
    /// Must be called on a `fuchsia_async` executor.
    pub fn connect_from_incoming(&mut self) {
        self.state.borrow_mut().connect_from_incoming_enabled = true;
        let scope_handle = self.ensure_scope_handle();
        Self::do_connect_from_incoming(&self.state, &scope_handle);
    }

    fn connect_factory(
        state_rc: &Rc<RefCell<MetricsState>>,
    ) -> Option<fmetrics::MetricEventLoggerFactoryProxy> {
        #[cfg(test)]
        if let Some(connector) = state_rc.borrow_mut().factory_connector.as_mut() {
            return connector();
        }
        #[cfg(not(test))]
        let _ = state_rc;
        fuchsia_component::client::connect_to_protocol::<fmetrics::MetricEventLoggerFactoryMarker>()
            .ok()
    }

    fn do_connect_from_incoming(
        state_rc: &Rc<RefCell<MetricsState>>,
        scope_handle: &fasync::ScopeHandle,
    ) {
        let Some(factory) = Self::connect_factory(state_rc) else {
            log::warn!("Failed to connect to MetricEventLoggerFactory");
            let mut state = state_rc.borrow_mut();
            if state.connect_from_incoming_enabled && state.has_pending_events() {
                Self::maybe_schedule_reconnect_locked(&mut state, state_rc, scope_handle);
            }
            return;
        };
        let (proxy, server_end) =
            fidl::endpoints::create_proxy::<fmetrics::MetricEventLoggerMarker>();
        let project_spec = fmetrics::ProjectSpec {
            customer_id: Some(sysmem_metrics::CUSTOMER_ID),
            project_id: Some(sysmem_metrics::PROJECT_ID),
            ..Default::default()
        };
        // Attach `proxy` immediately via FIDL pipelining; queued RPCs wait on `server_end`.
        let gen_for_create = {
            let mut state = state_rc.borrow_mut();
            state.logger_generation = state.logger_generation.wrapping_add(1);
            state.logger = Some(proxy);
            state.logger_generation
        };
        let state_for_create = Rc::clone(state_rc);
        let scope_for_create = scope_handle.clone();
        scope_handle.spawn_local(async move {
            let failed = match factory.create_metric_event_logger(&project_spec, server_end).await {
                Ok(Ok(())) => false,
                Ok(Err(err)) => {
                    log::warn!("CreateMetricEventLogger returned error: {err:?}");
                    true
                }
                Err(err) => {
                    log::warn!("CreateMetricEventLogger FIDL error: {err:?}");
                    true
                }
            };
            if failed {
                let mut state = state_for_create.borrow_mut();
                if state.logger_generation == gen_for_create {
                    state.logger = None;
                }
                if state.connect_from_incoming_enabled && state.has_pending_events() {
                    Self::maybe_schedule_reconnect_locked(
                        &mut state,
                        &state_for_create,
                        &scope_for_create,
                    );
                }
            }
        });
        Self::try_schedule_flush_with_scope(state_rc, scope_handle);
    }

    fn maybe_schedule_reconnect_locked(
        state: &mut MetricsState,
        state_rc: &Rc<RefCell<MetricsState>>,
        scope_handle: &fasync::ScopeHandle,
    ) {
        if state.reconnect_in_flight
            || !state.connect_from_incoming_enabled
            || state.logger.is_some()
        {
            return;
        }
        state.reconnect_in_flight = true;
        // Compute the backoff deadline synchronously before spawning so the 5s window is anchored
        // to the disconnect/schedule instant (including under `TestExecutor` fake time).
        let deadline = fasync::MonotonicInstant::after(RECONNECT_BACKOFF);
        let state_clone = Rc::clone(state_rc);
        let scope_clone = scope_handle.clone();
        scope_handle.spawn_local(async move {
            fasync::Timer::new(deadline).await;
            let should_reconnect = {
                let mut st = state_clone.borrow_mut();
                st.reconnect_in_flight = false;
                st.connect_from_incoming_enabled && st.logger.is_none() && st.has_pending_events()
            };
            if should_reconnect {
                Self::do_connect_from_incoming(&state_clone, &scope_clone);
            }
        });
    }

    /// Attaches or detaches a `MetricEventLoggerProxy` directly (used by unit tests and custom
    /// harnesses).
    ///
    /// An active `fuchsia_async` executor is required whenever `proxy` is `Some` (if buffered
    /// events are pending) and on any subsequent `log_*` call while a logger is attached, because
    /// `try_schedule_flush` lazily creates an `fasync::Scope` and spawns a local flush task.
    #[cfg(test)]
    pub fn set_logger_proxy(&mut self, proxy: Option<fmetrics::MetricEventLoggerProxy>) {
        {
            let mut state = self.state.borrow_mut();
            state.connect_from_incoming_enabled = false;
            state.logger_generation = state.logger_generation.wrapping_add(1);
            state.logger = proxy;
        }
        self.try_schedule_flush();
    }

    /// Configures the minimum interval between Cobalt batch flushes (for unit tests).
    #[cfg(test)]
    pub fn set_min_logging_period_for_test(&mut self, period: zx::MonotonicDuration) {
        self.state.borrow_mut().min_logging_period = period;
    }

    #[cfg(test)]
    fn set_factory_connector_for_test(
        &mut self,
        connector: impl FnMut() -> Option<fmetrics::MetricEventLoggerFactoryProxy> + 'static,
    ) {
        self.state.borrow_mut().factory_connector = Some(Box::new(connector));
    }

    /// Logs a single `unused_page_check` event occurrence.
    pub fn log_unused_page_check(&mut self, event: UnusedPageCheckMetricDimensionEvent) {
        self.record_occurrence(sysmem_metrics::UNUSED_PAGE_CHECK_METRIC_ID, event as u32, 1);
    }

    /// Logs succeeded and failed unused-page pattern check counts, batching successes over a
    /// 30-minute window.
    pub fn log_unused_page_check_counts(&mut self, succeeded_count: u32, failed_count: u32) {
        self.log_unused_page_check_counts_at(
            succeeded_count,
            failed_count,
            zx::MonotonicInstant::get(),
        );
    }

    fn log_unused_page_check_counts_at(
        &mut self,
        succeeded_count: u32,
        failed_count: u32,
        now: zx::MonotonicInstant,
    ) {
        if succeeded_count > 0 {
            self.unused_page_check_pending_success_count += u64::from(succeeded_count);
        }
        if failed_count > 0 {
            self.record_occurrence(
                sysmem_metrics::UNUSED_PAGE_CHECK_METRIC_ID,
                UnusedPageCheckMetricDimensionEvent::PatternCheckFailed as u32,
                u64::from(failed_count),
            );
        }

        let flush_due = self.unused_page_check_last_flush_time
            == zx::MonotonicInstant::INFINITE_PAST
            || now
                >= self.unused_page_check_last_flush_time + UNUSED_PAGE_CHECK_FLUSH_SUCCESS_PERIOD;
        if (flush_due && self.unused_page_check_pending_success_count > 0)
            || self.unused_page_check_pending_success_count >= u64::from(u32::MAX / 2)
        {
            let count = self.unused_page_check_pending_success_count;
            self.unused_page_check_pending_success_count = 0;
            self.unused_page_check_last_flush_time = now;
            self.record_occurrence(
                sysmem_metrics::UNUSED_PAGE_CHECK_METRIC_ID,
                UnusedPageCheckMetricDimensionEvent::PatternCheckOk as u32,
                count,
            );
        }
    }

    /// Called once a `close_weak_asap` (per `buffer_index`) has taken 5s so far, regardless of
    /// whether all weak VMOs are ever closed after that.
    pub fn log_close_weak_asap_taking_too_long(&mut self) {
        self.record_occurrence(
            sysmem_metrics::WEAK_VMO_EVENTS_METRIC_ID,
            sysmem_metrics::WeakVmoEventsMetricDimensionEvent::CloseWeakAsapExceeded5Seconds as u32,
            1,
        );
    }

    /// Called once all weak VMOs (per `buffer_index`) have been closed. If they are never closed,
    /// this is never called (in contrast to [`SysmemMetrics::log_close_weak_asap_taking_too_long`]).
    pub fn log_close_weak_asap_duration(&mut self, duration: zx::MonotonicDuration) {
        let bucket = self.weak_vmo_histogram_buckets.bucket_index(duration.into_millis());
        {
            let mut state = self.state.borrow_mut();
            let entry = state
                .pending_histograms
                .entry((
                    sysmem_metrics::WEAK_VMO_HISTOGRAMS_METRIC_ID,
                    sysmem_metrics::WeakVmoHistogramsMetricDimensionOperation::CloseWeakAsapComplete
                        as u32,
                ))
                .or_default();
            *entry.entry(bucket).or_insert(0) += 1;
        }
        self.try_schedule_flush();
    }

    fn record_occurrence(&mut self, metric_id: u32, event_code: u32, count: u64) {
        {
            let mut state = self.state.borrow_mut();
            *state.pending_counts.entry((metric_id, event_code)).or_insert(0) += count;
        }
        self.try_schedule_flush();
    }

    fn try_schedule_flush(&mut self) {
        let needs_async = {
            let state = self.state.borrow();
            state.has_pending_events()
                && ((state.logger.is_some() && !state.flush_in_flight)
                    || (state.logger.is_none()
                        && state.connect_from_incoming_enabled
                        && !state.reconnect_in_flight))
        };
        if !needs_async {
            return;
        }
        let scope_handle = self.ensure_scope_handle();
        let state_rc = Rc::clone(&self.state);
        Self::try_schedule_flush_with_scope(&state_rc, &scope_handle);
    }

    // Spawns at most one background flush loop on `scope_handle` while `logger` is attached and
    // buffered events are pending (or schedules a reconnect if `connect_from_incoming_enabled` and
    // no logger is currently attached).
    //
    // Invariants:
    // * `state_rc.borrow_mut()` is never held across `Timer::new(...).await` or
    //   `logger.log_metric_events(&events).await`, so new events recorded during batching delays or
    //   in-flight RPCs can safely mutate `MetricsState`.
    // * `flush_in_flight` coalesces events arriving during the 5-second `min_logging_period` window
    //   or mid-flush into a single loop without spawning concurrent RPC tasks.
    // * `logger_generation` prevents an error on a superseded logger from clearing a newly attached
    //   logger.
    fn try_schedule_flush_with_scope(
        state_rc: &Rc<RefCell<MetricsState>>,
        scope_handle: &fasync::ScopeHandle,
    ) {
        let should_spawn = {
            let mut state = state_rc.borrow_mut();
            if !state.has_pending_events() {
                false
            } else if state.logger.is_none() {
                if state.connect_from_incoming_enabled {
                    Self::maybe_schedule_reconnect_locked(&mut state, state_rc, scope_handle);
                }
                false
            } else if state.flush_in_flight {
                false
            } else {
                state.flush_in_flight = true;
                true
            }
        };
        if !should_spawn {
            return;
        }

        let state_rc = Rc::clone(state_rc);
        let scope_handle = scope_handle.clone();
        scope_handle.clone().spawn_local(async move {
            loop {
                let wait_until = {
                    let mut state = state_rc.borrow_mut();
                    if state.logger.is_none() {
                        state.flush_in_flight = false;
                        if state.connect_from_incoming_enabled && state.has_pending_events() {
                            Self::maybe_schedule_reconnect_locked(
                                &mut state,
                                &state_rc,
                                &scope_handle,
                            );
                        }
                        return;
                    }
                    if !state.has_pending_events() {
                        state.flush_in_flight = false;
                        return;
                    }
                    if state.last_flush_time != zx::MonotonicInstant::INFINITE_PAST
                        && state.min_logging_period > zx::MonotonicDuration::ZERO
                    {
                        let now = fasync::MonotonicInstant::now().into_zx();
                        let next_allowed = state.last_flush_time + state.min_logging_period;
                        if now < next_allowed {
                            Some(fasync::MonotonicInstant::from_zx(next_allowed))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                if let Some(deadline) = wait_until {
                    fasync::Timer::new(deadline).await;
                }

                let (logger, gen_at_send, counts, histograms) = {
                    let mut state = state_rc.borrow_mut();
                    let Some(logger) = state.logger.clone() else {
                        state.flush_in_flight = false;
                        if state.connect_from_incoming_enabled && state.has_pending_events() {
                            Self::maybe_schedule_reconnect_locked(
                                &mut state,
                                &state_rc,
                                &scope_handle,
                            );
                        }
                        return;
                    };
                    let counts = std::mem::take(&mut state.pending_counts);
                    let histograms = std::mem::take(&mut state.pending_histograms);
                    if counts.is_empty() && histograms.is_empty() {
                        state.flush_in_flight = false;
                        return;
                    }
                    state.last_flush_time = fasync::MonotonicInstant::now().into_zx();
                    (logger, state.logger_generation, counts, histograms)
                };

                let mut events = Vec::with_capacity(counts.len() + histograms.len());
                for (&(metric_id, event_code), &count) in &counts {
                    events.push(fmetrics::MetricEvent {
                        metric_id,
                        event_codes: vec![event_code],
                        payload: fmetrics::MetricEventPayload::Count(count),
                    });
                }
                for (&(metric_id, event_code), buckets) in &histograms {
                    let histogram = buckets
                        .iter()
                        .map(|(&index, &count)| fmetrics::HistogramBucket { index, count })
                        .collect();
                    events.push(fmetrics::MetricEvent {
                        metric_id,
                        event_codes: vec![event_code],
                        payload: fmetrics::MetricEventPayload::Histogram(histogram),
                    });
                }

                match logger.log_metric_events(&events).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        log::warn!("Cobalt log_metric_events returned error: {err:?}");
                        let mut state = state_rc.borrow_mut();
                        if state.connect_from_incoming_enabled {
                            if state.logger_generation == gen_at_send {
                                state.logger = None;
                            }
                            if state.has_pending_events() {
                                Self::maybe_schedule_reconnect_locked(
                                    &mut state,
                                    &state_rc,
                                    &scope_handle,
                                );
                            }
                        }
                        // Continue loop rather than returning early so any events recorded while
                        // the RPC was in flight are re-checked (and flushed if a logger remains
                        // attached).
                    }
                    Err(err) => {
                        log::warn!("Cobalt log_metric_events FIDL error: {err:?}");
                        let mut state = state_rc.borrow_mut();
                        // Re-merge in-flight counts and histograms so pipelined early-boot events
                        // or events sent just before a Cobalt restart are retried on reconnect.
                        for (key, count) in counts {
                            *state.pending_counts.entry(key).or_insert(0) += count;
                        }
                        for (key, buckets) in histograms {
                            let dst = state.pending_histograms.entry(key).or_default();
                            for (bucket_idx, count) in buckets {
                                *dst.entry(bucket_idx).or_insert(0) += count;
                            }
                        }
                        if state.logger_generation == gen_at_send {
                            state.logger = None;
                        }
                        if state.connect_from_incoming_enabled && state.has_pending_events() {
                            Self::maybe_schedule_reconnect_locked(
                                &mut state,
                                &state_rc,
                                &scope_handle,
                            );
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;

    #[fuchsia::test]
    fn exponential_bucket_index_matches_cobalt_config() {
        let floors = ExponentialBucketFloors::new(0, 28, 1, 2);
        // Underflow
        assert_eq!(floors.bucket_index(-1), 0);
        // Bucket 1: [0, 1)
        assert_eq!(floors.bucket_index(0), 1);
        // Bucket 2: [1, 2)
        assert_eq!(floors.bucket_index(1), 2);
        // Bucket 3: [2, 4)
        assert_eq!(floors.bucket_index(2), 3);
        assert_eq!(floors.bucket_index(3), 3);
        // Bucket 4: [4, 8)
        assert_eq!(floors.bucket_index(4), 4);
        // Overflow: >= 2^27
        assert_eq!(floors.bucket_index(1 << 27), 29);
    }

    #[fuchsia::test]
    async fn buffers_events_and_flushes_to_logger() {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fmetrics::MetricEventLoggerMarker>();
        let mut metrics = SysmemMetrics::new();
        metrics.set_min_logging_period_for_test(zx::MonotonicDuration::ZERO);

        // Buffer events before connecting.
        metrics.log_unused_page_check(UnusedPageCheckMetricDimensionEvent::Connectivity);
        let t0 = zx::MonotonicInstant::from_nanos(1_000_000_000);
        // First call flushes immediately because last_flush_time is INFINITE_PAST.
        metrics.log_unused_page_check_counts_at(10, 2, t0);
        // Within 30 minutes, successes stay buffered while failures are recorded immediately.
        metrics.log_unused_page_check_counts_at(5, 0, t0 + zx::MonotonicDuration::from_minutes(10));
        metrics.log_close_weak_asap_taking_too_long();
        metrics.log_close_weak_asap_duration(zx::MonotonicDuration::from_millis(3));

        metrics.set_logger_proxy(Some(proxy));

        let req = stream.next().await.unwrap().unwrap();
        let events = match req {
            fmetrics::MetricEventLoggerRequest::LogMetricEvents { events, responder } => {
                responder.send(Ok(())).unwrap();
                events
            }
            other => panic!("unexpected request: {other:?}"),
        };

        assert!(events.iter().any(|e| {
            e.metric_id == sysmem_metrics::UNUSED_PAGE_CHECK_METRIC_ID
                && e.event_codes == vec![UnusedPageCheckMetricDimensionEvent::Connectivity as u32]
                && e.payload == fmetrics::MetricEventPayload::Count(1)
        }));
        assert!(events.iter().any(|e| {
            e.metric_id == sysmem_metrics::UNUSED_PAGE_CHECK_METRIC_ID
                && e.event_codes == vec![UnusedPageCheckMetricDimensionEvent::PatternCheckOk as u32]
                && e.payload == fmetrics::MetricEventPayload::Count(10)
        }));
        assert!(events.iter().any(|e| {
            e.metric_id == sysmem_metrics::UNUSED_PAGE_CHECK_METRIC_ID
                && e.event_codes
                    == vec![UnusedPageCheckMetricDimensionEvent::PatternCheckFailed as u32]
                && e.payload == fmetrics::MetricEventPayload::Count(2)
        }));
        assert!(events.iter().any(|e| {
            e.metric_id == sysmem_metrics::WEAK_VMO_EVENTS_METRIC_ID
                && e.payload == fmetrics::MetricEventPayload::Count(1)
        }));
        assert!(events.iter().any(|e| {
            e.metric_id == sysmem_metrics::WEAK_VMO_HISTOGRAMS_METRIC_ID
                && e.payload
                    == fmetrics::MetricEventPayload::Histogram(vec![fmetrics::HistogramBucket {
                        index: 3,
                        count: 1,
                    }])
        }));

        // After 30 minutes, the buffered 5 successes flush.
        metrics.log_unused_page_check_counts_at(0, 0, t0 + zx::MonotonicDuration::from_minutes(30));
        let req2 = stream.next().await.unwrap().unwrap();
        match req2 {
            fmetrics::MetricEventLoggerRequest::LogMetricEvents { events, responder } => {
                responder.send(Ok(())).unwrap();
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].payload, fmetrics::MetricEventPayload::Count(5));
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[fuchsia::test]
    fn batches_flushes_over_min_logging_period_and_preserves_new_logger_generation() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let (proxy1, mut stream1) =
            fidl::endpoints::create_proxy_and_stream::<fmetrics::MetricEventLoggerMarker>();
        let mut metrics = SysmemMetrics::new();
        metrics.set_logger_proxy(Some(proxy1));

        // First event flushes immediately (`last_flush_time == INFINITE_PAST`).
        metrics.log_close_weak_asap_taking_too_long();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        match exec.run_until_stalled(&mut stream1.next()) {
            std::task::Poll::Ready(Some(Ok(
                fmetrics::MetricEventLoggerRequest::LogMetricEvents { events, responder },
            ))) => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].payload, fmetrics::MetricEventPayload::Count(1));
                responder.send(Ok(())).unwrap();
            }
            other => panic!("expected first immediate flush, got {other:?}"),
        }

        // Subsequent events within the 5s window coalesce without sending immediately.
        metrics.log_close_weak_asap_taking_too_long();
        metrics.log_close_weak_asap_taking_too_long();
        exec.set_fake_time(exec.now() + zx::MonotonicDuration::from_seconds(4));
        exec.wake_expired_timers();
        assert!(matches!(exec.run_until_stalled(&mut stream1.next()), std::task::Poll::Pending));

        // At 5s, the batched events are sent in a single RPC. Hold responder open and swap to a
        // new logger (`proxy2`) before failing `stream1` to test `logger_generation` + non-stranded
        // events on error!
        exec.set_fake_time(exec.now() + zx::MonotonicDuration::from_seconds(1));
        exec.wake_expired_timers();
        let responder1 = match exec.run_until_stalled(&mut stream1.next()) {
            std::task::Poll::Ready(Some(Ok(
                fmetrics::MetricEventLoggerRequest::LogMetricEvents { events, responder },
            ))) => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].payload, fmetrics::MetricEventPayload::Count(2));
                responder
            }
            other => panic!("expected coalesced batch at 5s, got {other:?}"),
        };

        let (proxy2, mut stream2) =
            fidl::endpoints::create_proxy_and_stream::<fmetrics::MetricEventLoggerMarker>();
        metrics.set_logger_proxy(Some(proxy2));
        metrics.log_unused_page_check(UnusedPageCheckMetricDimensionEvent::Connectivity);

        // Fail the in-flight RPC on `stream1` with a domain error (`BufferFull`); `proxy2` must NOT
        // be cleared and the newly recorded event must not be stranded!
        responder1.send(Err(fmetrics::Error::BufferFull)).unwrap();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        exec.set_fake_time(exec.now() + zx::MonotonicDuration::from_seconds(5));
        exec.wake_expired_timers();
        match exec.run_until_stalled(&mut stream2.next()) {
            std::task::Poll::Ready(Some(Ok(
                fmetrics::MetricEventLoggerRequest::LogMetricEvents { events, responder },
            ))) => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].metric_id, sysmem_metrics::UNUSED_PAGE_CHECK_METRIC_ID);
                responder.send(Ok(())).unwrap();
            }
            other => panic!("expected event flushed to proxy2, got {other:?}"),
        }
    }

    #[fuchsia::test]
    fn connect_from_incoming_reconnects_after_backoff_when_events_pending() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let factory_streams = Rc::new(RefCell::new(Vec::new()));
        let factory_streams_clone = Rc::clone(&factory_streams);
        let mut metrics = SysmemMetrics::new();
        metrics.set_min_logging_period_for_test(zx::MonotonicDuration::ZERO);
        metrics.set_factory_connector_for_test(move || {
            let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<
                fmetrics::MetricEventLoggerFactoryMarker,
            >();
            factory_streams_clone.borrow_mut().push(stream);
            Some(proxy)
        });

        metrics.log_close_weak_asap_taking_too_long();
        metrics.connect_from_incoming();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(factory_streams.borrow().len(), 1);

        // Fail the first `CreateMetricEventLogger` request and drop `server_end`.
        let mut factory_stream_1 = factory_streams.borrow_mut().remove(0);
        match exec.run_until_stalled(&mut factory_stream_1.next()) {
            std::task::Poll::Ready(Some(Ok(
                fmetrics::MetricEventLoggerFactoryRequest::CreateMetricEventLogger {
                    logger,
                    responder,
                    ..
                },
            ))) => {
                drop(logger);
                responder.send(Err(fmetrics::Error::InvalidArguments)).unwrap();
            }
            other => panic!("expected CreateMetricEventLogger, got {other:?}"),
        }
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Record another event while disconnected; reconnect must wait for the 5s backoff.
        metrics.log_unused_page_check(UnusedPageCheckMetricDimensionEvent::Connectivity);
        exec.set_fake_time(exec.now() + zx::MonotonicDuration::from_seconds(4));
        exec.wake_expired_timers();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(factory_streams.borrow().is_empty());

        // At 5s backoff, `connect_from_incoming` retries automatically and flushes the new event!
        exec.set_fake_time(exec.now() + zx::MonotonicDuration::from_seconds(1));
        exec.wake_expired_timers();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(factory_streams.borrow().len(), 1);

        let mut factory_stream_2 = factory_streams.borrow_mut().remove(0);
        let mut logger_stream_2 = match exec.run_until_stalled(&mut factory_stream_2.next()) {
            std::task::Poll::Ready(Some(Ok(
                fmetrics::MetricEventLoggerFactoryRequest::CreateMetricEventLogger {
                    logger,
                    responder,
                    ..
                },
            ))) => {
                responder.send(Ok(())).unwrap();
                logger.into_stream()
            }
            other => panic!("expected second CreateMetricEventLogger, got {other:?}"),
        };

        match exec.run_until_stalled(&mut logger_stream_2.next()) {
            std::task::Poll::Ready(Some(Ok(
                fmetrics::MetricEventLoggerRequest::LogMetricEvents { events, responder },
            ))) => {
                // Both the pipelined pre-disconnect event (`WEAK_VMO_EVENTS`) and the event
                // recorded while disconnected (`UNUSED_PAGE_CHECK`) are preserved and flushed!
                assert_eq!(events.len(), 2);
                let mut metric_ids: Vec<u32> = events.iter().map(|e| e.metric_id).collect();
                metric_ids.sort_unstable();
                let mut expected = vec![
                    sysmem_metrics::UNUSED_PAGE_CHECK_METRIC_ID,
                    sysmem_metrics::WEAK_VMO_EVENTS_METRIC_ID,
                ];
                expected.sort_unstable();
                assert_eq!(metric_ids, expected);
                responder.send(Ok(())).unwrap();
            }
            other => panic!("expected reconnected flush, got {other:?}"),
        }
    }

    #[fuchsia::test]
    fn transport_error_remerges_counts_and_histograms_and_retries_after_none_factory() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let factory_streams = Rc::new(RefCell::new(Vec::new()));
        let factory_streams_clone = Rc::clone(&factory_streams);
        let attempt = Rc::new(std::cell::Cell::new(0u32));
        let attempt_clone = Rc::clone(&attempt);

        let mut metrics = SysmemMetrics::new();
        metrics.set_min_logging_period_for_test(zx::MonotonicDuration::ZERO);
        metrics.set_factory_connector_for_test(move || {
            let n = attempt_clone.get();
            attempt_clone.set(n + 1);
            // Attempt 0: initial connection succeeds.
            // Attempt 1: simulate `connect_factory()` returning `None` once.
            // Attempt 2+: reconnect succeeds.
            if n == 1 {
                return None;
            }
            let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<
                fmetrics::MetricEventLoggerFactoryMarker,
            >();
            factory_streams_clone.borrow_mut().push(stream);
            Some(proxy)
        });

        metrics.connect_from_incoming();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(factory_streams.borrow().len(), 1);
        let mut factory_stream_1 = factory_streams.borrow_mut().remove(0);
        let mut logger_stream_1 = match exec.run_until_stalled(&mut factory_stream_1.next()) {
            std::task::Poll::Ready(Some(Ok(
                fmetrics::MetricEventLoggerFactoryRequest::CreateMetricEventLogger {
                    logger,
                    responder,
                    ..
                },
            ))) => {
                responder.send(Ok(())).unwrap();
                logger.into_stream()
            }
            other => panic!("expected CreateMetricEventLogger, got {other:?}"),
        };

        // Record both a count and a `log_close_weak_asap_duration()` histogram event.
        metrics.log_close_weak_asap_taking_too_long();
        metrics.log_close_weak_asap_duration(zx::MonotonicDuration::from_millis(50));
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Receive the in-flight RPC on `logger_stream_1` and close the server stream without
        // replying to trigger the `Err(err)` transport-failure re-merge branch.
        match exec.run_until_stalled(&mut logger_stream_1.next()) {
            std::task::Poll::Ready(Some(Ok(
                fmetrics::MetricEventLoggerRequest::LogMetricEvents { events, responder },
            ))) => {
                assert_eq!(events.len(), 2);
                drop(responder);
                drop(logger_stream_1);
            }
            other => panic!("expected initial LogMetricEvents, got {other:?}"),
        }
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Record one more count and duration while disconnected so re-merge is exercised.
        metrics.log_close_weak_asap_taking_too_long();
        metrics.log_close_weak_asap_duration(zx::MonotonicDuration::from_millis(50));

        // First backoff (5s): `factory_connector` returns `None` (attempt 1) -> schedules retry.
        exec.set_fake_time(exec.now() + zx::MonotonicDuration::from_seconds(5));
        exec.wake_expired_timers();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(factory_streams.borrow().is_empty());
        assert_eq!(attempt.get(), 2);

        // Second backoff (5s): `factory_connector` succeeds (attempt 2) and flushes merged events.
        exec.set_fake_time(exec.now() + zx::MonotonicDuration::from_seconds(5));
        exec.wake_expired_timers();
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert_eq!(factory_streams.borrow().len(), 1);

        let mut factory_stream_2 = factory_streams.borrow_mut().remove(0);
        let mut logger_stream_2 = match exec.run_until_stalled(&mut factory_stream_2.next()) {
            std::task::Poll::Ready(Some(Ok(
                fmetrics::MetricEventLoggerFactoryRequest::CreateMetricEventLogger {
                    logger,
                    responder,
                    ..
                },
            ))) => {
                responder.send(Ok(())).unwrap();
                logger.into_stream()
            }
            other => panic!("expected reconnect CreateMetricEventLogger, got {other:?}"),
        };

        match exec.run_until_stalled(&mut logger_stream_2.next()) {
            std::task::Poll::Ready(Some(Ok(
                fmetrics::MetricEventLoggerRequest::LogMetricEvents { events, responder },
            ))) => {
                assert_eq!(events.len(), 2);
                let mut saw_count = false;
                let mut saw_histogram = false;
                for event in &events {
                    match &event.payload {
                        fmetrics::MetricEventPayload::Count(c) => {
                            assert_eq!(event.metric_id, sysmem_metrics::WEAK_VMO_EVENTS_METRIC_ID);
                            assert_eq!(*c, 2);
                            saw_count = true;
                        }
                        fmetrics::MetricEventPayload::Histogram(buckets) => {
                            assert_eq!(
                                event.metric_id,
                                sysmem_metrics::WEAK_VMO_HISTOGRAMS_METRIC_ID
                            );
                            let total: u64 = buckets.iter().map(|b| b.count).sum();
                            assert_eq!(total, 2);
                            saw_histogram = true;
                        }
                        other => panic!("unexpected payload: {other:?}"),
                    }
                }
                assert!(saw_count && saw_histogram);
                responder.send(Ok(())).unwrap();
            }
            other => panic!("expected merged retry flush, got {other:?}"),
        }
    }
}
