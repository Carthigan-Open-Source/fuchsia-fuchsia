// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::task::{ArgNameAndValue, Kernel};
use crate::vfs::socket::AuditNetlinkClient;
use futures::future::poll_fn;
use futures::task::AtomicWaker;
use linux_uapi::{
    AUDIT_CONFIG_CHANGE, AUDIT_FAIL_PANIC, AUDIT_FAIL_PRINTK, AUDIT_FAIL_SILENT,
    AUDIT_FIRST_USER_MSG, AUDIT_FIRST_USER_MSG2, AUDIT_GET, AUDIT_LAST_USER_MSG,
    AUDIT_LAST_USER_MSG2, AUDIT_SET, AUDIT_STATUS_BACKLOG_LIMIT, AUDIT_STATUS_BACKLOG_WAIT_TIME,
    AUDIT_STATUS_ENABLED, AUDIT_STATUS_FAILURE, AUDIT_STATUS_LOST, AUDIT_STATUS_PID,
    AUDIT_STATUS_RATE_LIMIT, AUDIT_USER, AUDIT_USER_AVC,
};
use starnix_lifecycle::AtomicCounter;
use starnix_logging::log_warn;
use starnix_sync::{AuditSinkLock, LockDepMutex};
use starnix_uapi::errors::Errno;
use starnix_uapi::{audit_status, error, pid_t};
use std::collections::VecDeque;
use std::fmt::Display;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::SystemTime;

/// Default maximum number of queued audit messages when `audit_backlog_limit` is not specified.
const DEFAULT_BACKLOG_LIMIT: u32 = 128;
/// Duration of the fixed rate-limiting window over which `rate_limit` messages are permitted.
const RATE_LIMIT_WINDOW: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(1);
/// Minimum interval between emitted lost-record warnings under `AUDIT_FAIL_PRINTK`.
const LOSS_LOG_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(1);

/// Supported requests that manipulate the `AuditLogger`.
pub enum AuditRequest {
    AuditGet,
    AuditSet,
    AuditUser,
}

impl TryFrom<u32> for AuditRequest {
    type Error = Errno;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            AUDIT_GET => Ok(Self::AuditGet),
            AUDIT_SET => Ok(Self::AuditSet),
            AUDIT_USER
            | AUDIT_FIRST_USER_MSG..=AUDIT_LAST_USER_MSG
            | AUDIT_FIRST_USER_MSG2..=AUDIT_LAST_USER_MSG2 => Ok(Self::AuditUser),
            _ => error!(ENOTSUP),
        }
    }
}

/// Possible modes of the audit framework.
#[derive(PartialEq)]
enum AuditMode {
    Disabled,
    Unspecified,
    Enabled,
}

/// Runtime audit enabled state configured via `AUDIT_STATUS_ENABLED`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
enum AuditEnabled {
    Off = 0,
    On = 1,
    Locked = 2,
}

impl TryFrom<u32> for AuditEnabled {
    type Error = Errno;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Off),
            1 => Ok(Self::On),
            2 => Ok(Self::Locked),
            _ => error!(EINVAL),
        }
    }
}

/// Returns true for user-space audit message types suppressed when runtime auditing is off.
///
/// Matches Linux, where `AUDIT_USER_AVC` and kernel SELinux/config records continue to be logged
/// even after `AUDIT_STATUS_ENABLED` is set to `0`.
fn is_suppressed_when_off(audit_type: u16) -> bool {
    let audit_type = u32::from(audit_type);
    audit_type != AUDIT_USER_AVC
        && matches!(
            audit_type,
            AUDIT_USER
                | AUDIT_FIRST_USER_MSG..=AUDIT_LAST_USER_MSG
                | AUDIT_FIRST_USER_MSG2..=AUDIT_LAST_USER_MSG2
        )
}

/// Registered audit daemon client, its PID, and pending wakeup state.
struct AttachedClient {
    client: Arc<AuditNetlinkClient>,
    pid: pid_t,
    /// Whether the background notifier task should deliver a `POLLIN` wakeup to `client`.
    notify_pending: bool,
}

/// Mutable audit sink, queue, and configuration state guarded by `AuditSinkLock`.
struct AuditSinkState {
    /// Registered audit daemon, if any.
    attached: Option<AttachedClient>,
    /// Runtime enabled state (`0` = off, `1` = on, `2` = locked).
    enabled: AuditEnabled,
    /// Queued audit messages. Retained across daemon detaches when `audit=1`/`on` is set and
    /// cleared on detach when `audit=` is omitted.
    messages: VecDeque<AuditMessage>,
    /// Maximum number of queued audit messages (`0` disables the limit).
    backlog_limit: u32,
    /// Maximum audit messages permitted per second (`0` disables rate limiting).
    rate_limit: u32,
    /// Action taken on audit failure (`AUDIT_FAIL_*`).
    fail_action: u32,
    /// Total count of audit messages lost due to backlog or rate limits.
    lost: u32,
    /// Start of the active 1-second rate-limit window.
    rate_window_start: zx::MonotonicInstant,
    /// Number of audit messages accepted in the active rate-limit window.
    rate_window_count: u32,
    /// Timestamp of the last emitted loss warning, for 1-second throttling.
    last_loss_log: zx::MonotonicInstant,
}

impl Default for AuditSinkState {
    fn default() -> Self {
        Self {
            attached: None,
            enabled: AuditEnabled::On,
            messages: VecDeque::new(),
            backlog_limit: DEFAULT_BACKLOG_LIMIT,
            rate_limit: 0,
            fail_action: AUDIT_FAIL_PRINTK,
            lost: 0,
            rate_window_start: zx::MonotonicInstant::INFINITE_PAST,
            rate_window_count: 0,
            last_loss_log: zx::MonotonicInstant::INFINITE_PAST,
        }
    }
}

impl AuditSinkState {
    fn is_attached(&self, client: &Arc<AuditNetlinkClient>) -> bool {
        self.attached.as_ref().is_some_and(|attached| Arc::ptr_eq(&attached.client, client))
    }

    /// Detaches the active audit daemon, clearing unread messages when `retain_messages` is false.
    /// Returns the detached state so callers drop the client `Arc` outside `AuditSinkLock`.
    fn detach(&mut self, retain_messages: bool) -> Option<AttachedClient> {
        let detached = self.attached.take()?;
        if !retain_messages {
            self.messages.clear();
        }
        Some(detached)
    }

    fn is_backlog_full(&self) -> bool {
        self.backlog_limit != 0 && self.messages.len() >= self.backlog_limit as usize
    }

    /// Consumes one slot in the 1-second rate-limit window, returning `true` if permitted and
    /// `false` if the per-second limit has been reached.
    fn check_rate_limit(&mut self, now: zx::MonotonicInstant) -> bool {
        if self.rate_limit == 0 {
            return true;
        }
        if now >= self.rate_window_start + RATE_LIMIT_WINDOW {
            self.rate_window_start = now;
            self.rate_window_count = 1;
            return true;
        }
        if self.rate_window_count < self.rate_limit {
            self.rate_window_count += 1;
            return true;
        }
        false
    }

    /// Increments the lost-message counter and emits a throttled warning or panics according to
    /// `fail_action`. Returns `Some(reason)` when a warning was emitted.
    fn record_loss(
        &mut self,
        reason: &'static str,
        now: zx::MonotonicInstant,
    ) -> Option<&'static str> {
        self.lost = self.lost.wrapping_add(1);
        let should_panic = match self.fail_action {
            AUDIT_FAIL_PANIC => true,
            AUDIT_FAIL_PRINTK if now >= self.last_loss_log + LOSS_LOG_INTERVAL => {
                // Throttle loss warnings to at most once per second to prevent log storms.
                self.last_loss_log = now;
                false
            }
            _ => return None,
        };
        log_warn!(
            "audit: {}: audit_lost={} audit_rate_limit={} audit_backlog_limit={}",
            reason,
            self.lost,
            self.rate_limit,
            self.backlog_limit,
        );
        if should_panic {
            panic!("audit: {reason}");
        }
        Some(reason)
    }
}

/// Shared state between `AuditLogger` and its background wakeup task.
struct AuditSink {
    state: LockDepMutex<AuditSinkState, AuditSinkLock>,
    waker: AtomicWaker,
    /// Set by `AuditLogger::drop` without locking `state` so teardown is safe while holding
    /// another terminal lock (such as `ExpandoLock`).
    closed: AtomicBool,
}

/// Audit logging subsystem managing audit records and daemon registration.
pub struct AuditLogger {
    /// Audit mode configured by the kernel command line.
    audit_mode: AuditMode,
    /// Shared sink state and notifier waker.
    sink: Arc<AuditSink>,
    /// Monotonic counter for audit serial numbers.
    serial_counter: AtomicCounter<u64>,
}

impl Drop for AuditLogger {
    fn drop(&mut self) {
        self.sink.closed.store(true, Ordering::Release);
        self.sink.waker.wake();
    }
}

impl AuditLogger {
    pub fn new(kernel: &Kernel) -> Self {
        let logger = Self::from_cmdline(kernel.cmdline_args_iter());
        if !logger.is_disabled() {
            let sink = Arc::downgrade(&logger.sink);
            kernel.kthreads.spawn_future(move || Self::run_notifier(sink), "audit_notifier");
        }
        logger
    }

    /// Delivers `POLLIN` notifications to the attached `AuditNetlinkClient` on a dedicated task so
    /// `audit_log()` callers never acquire wait-queue or epoll locks while holding kernel locks.
    async fn run_notifier(sink: Weak<AuditSink>) {
        poll_fn(|cx| {
            let Some(sink) = sink.upgrade() else {
                return Poll::Ready(());
            };
            // Register before checking `notify_pending` and `closed` so concurrent wakeups and
            // teardown are never missed.
            sink.waker.register(cx.waker());
            let client = {
                let mut state = sink.state.lock();
                state.attached.as_mut().and_then(|attached| {
                    std::mem::take(&mut attached.notify_pending).then(|| attached.client.clone())
                })
            };
            if let Some(client) = client {
                client.notify();
            }
            if sink.closed.load(Ordering::Acquire) { Poll::Ready(()) } else { Poll::Pending }
        })
        .await;
    }

    fn from_cmdline<'a>(cmdline_iter: impl Iterator<Item = ArgNameAndValue<'a>>) -> Self {
        let mut audit_mode = AuditMode::Unspecified;
        let mut state = AuditSinkState::default();
        for arg in cmdline_iter {
            match arg {
                ArgNameAndValue { name: "audit", value: Some(value) } => match value {
                    "0" | "off" => audit_mode = AuditMode::Disabled,
                    // If the audit option is "1"/"on"/anything else, fully enable auditing.
                    _ => audit_mode = AuditMode::Enabled,
                },
                ArgNameAndValue { name: "audit_backlog_limit", value: Some(value) } => {
                    state.backlog_limit = value.parse().unwrap_or(DEFAULT_BACKLOG_LIMIT);
                }
                _ => (),
            }
        }
        if audit_mode == AuditMode::Disabled {
            state.enabled = AuditEnabled::Off;
        }
        Self {
            audit_mode,
            sink: Arc::new(AuditSink {
                state: LockDepMutex::new(state),
                waker: AtomicWaker::new(),
                closed: AtomicBool::new(false),
            }),
            // Audit event serial numbers start at 1 (0 is reserved to indicate an error in
            // `auparse_get_serial(3)`).
            serial_counter: AtomicCounter::new(1),
        }
    }

    pub fn is_disabled(&self) -> bool {
        self.audit_mode == AuditMode::Disabled
    }

    /// Returns the number of audit messages logged so far.
    #[cfg(test)]
    pub(super) fn audit_count(&self) -> u64 {
        self.serial_counter.get() - 1
    }

    /// Logs an audit message, invoking `audit_formatter` only when auditing is not disabled.
    ///
    /// Panics if the backlog or rate limit is exceeded while `AUDIT_FAIL_PANIC` is configured.
    pub fn audit_log<M: Display, T: FnOnce() -> M>(&self, audit_type: u16, audit_formatter: T) {
        self.audit_log_at(audit_type, audit_formatter, zx::MonotonicInstant::get);
    }

    fn audit_log_at<M: Display, T: FnOnce() -> M>(
        &self,
        audit_type: u16,
        audit_formatter: T,
        now: impl FnOnce() -> zx::MonotonicInstant,
    ) -> Option<&'static str> {
        if self.is_disabled() {
            return None;
        }
        if is_suppressed_when_off(audit_type) && self.sink.state.lock().enabled == AuditEnabled::Off
        {
            return None;
        }

        // Format outside `AuditSinkLock` because `audit_formatter` may acquire other terminal
        // locks.
        let audit_message = self.prepend_audit_metadata(audit_formatter);

        let mut should_wake = false;
        let mut loss_reason = None;
        {
            let mut state = self.sink.state.lock();
            if is_suppressed_when_off(audit_type) && state.enabled == AuditEnabled::Off {
                return None;
            }
            let now = now();
            if state.attached.is_some() {
                // Check backlog capacity before rate limit so backlog drops do not consume rate
                // quota.
                // TODO: https://fxbug.dev/440090442 - implement backlog waiting while attached.
                if state.is_backlog_full() {
                    loss_reason = state.record_loss("backlog limit exceeded", now);
                } else if !state.check_rate_limit(now) {
                    loss_reason = state.record_loss("rate limit exceeded", now);
                } else {
                    state.messages.push_back(AuditMessage {
                        audit_type,
                        message: audit_message.into_bytes(),
                    });
                    if let Some(attached) = state.attached.as_mut() {
                        attached.notify_pending = true;
                    }
                    should_wake = true;
                }
            } else if !state.check_rate_limit(now) {
                // Enforce rate limiting before echoing to klog so bursts cannot flood klog.
                loss_reason = state.record_loss("rate limit exceeded", now);
            } else if self.audit_mode == AuditMode::Enabled {
                log_warn!("audit: type={audit_type} msg={audit_message}");
                if state.is_backlog_full() {
                    loss_reason = state.record_loss("backlog limit exceeded", now);
                } else {
                    state.messages.push_back(AuditMessage {
                        audit_type,
                        message: audit_message.into_bytes(),
                    });
                }
            } else {
                log_warn!("audit: type={audit_type} msg={audit_message}");
            }
        }

        if should_wake {
            self.sink.waker.wake();
        }
        loss_reason
    }

    /// Pulls the next audit log from the backlog if `client` is the registered audit daemon.
    pub fn read_audit_log(&self, client: &Arc<AuditNetlinkClient>) -> Option<AuditMessage> {
        let mut state = self.sink.state.lock();
        if !state.is_attached(client) {
            return None;
        }
        let msg = state.messages.pop_front();
        if state.messages.is_empty() {
            if let Some(attached) = state.attached.as_mut() {
                attached.notify_pending = false;
            }
        }
        msg
    }

    /// Detaches `client` from the `AuditLogger` if it matches the currently registered client.
    pub fn detach_client(&self, client: &Arc<AuditNetlinkClient>) {
        let detached = {
            let mut state = self.sink.state.lock();
            if state.is_attached(client) {
                state.detach(self.audit_mode == AuditMode::Enabled)
            } else {
                None
            }
        };
        if let Some(detached) = detached {
            let pid = detached.pid;
            drop(detached);
            self.audit_log(AUDIT_CONFIG_CHANGE as u16, || format!("audit sink detached pid={pid}"));
        }
    }

    /// Applies the specified changes to the audit logger settings atomically.
    ///
    /// Returns `EINVAL` for invalid `enabled`, `failure`, or mismatched `pid` values, `EEXIST` if
    /// another audit daemon is already registered, and `EPERM` if a different PID attempts to
    /// unregister the active daemon or if configuration is locked (`enabled == 2`).
    pub fn set_status(
        &self,
        caller_pid: pid_t,
        status: audit_status,
        client: &Arc<AuditNetlinkClient>,
    ) -> Result<(), Errno> {
        // Validate all requested fields before mutating state so failed requests have no side
        // effects.
        let requested_enabled = if status.mask & AUDIT_STATUS_ENABLED != 0 {
            Some(AuditEnabled::try_from(status.enabled)?)
        } else {
            None
        };
        if status.mask & AUDIT_STATUS_FAILURE != 0
            && !matches!(status.failure, AUDIT_FAIL_SILENT | AUDIT_FAIL_PRINTK | AUDIT_FAIL_PANIC)
        {
            return error!(EINVAL);
        }

        let (config_changes, should_wake, _detached) = {
            let mut state = self.sink.state.lock();

            if state.enabled == AuditEnabled::Locked {
                let locked_fields = [
                    (AUDIT_STATUS_ENABLED, "audit_enabled", status.enabled, state.enabled as u32),
                    (AUDIT_STATUS_FAILURE, "audit_failure", status.failure, state.fail_action),
                    (
                        AUDIT_STATUS_RATE_LIMIT,
                        "audit_rate_limit",
                        status.rate_limit,
                        state.rate_limit,
                    ),
                    (
                        AUDIT_STATUS_BACKLOG_LIMIT,
                        "audit_backlog_limit",
                        status.backlog_limit,
                        state.backlog_limit,
                    ),
                    (
                        AUDIT_STATUS_BACKLOG_WAIT_TIME,
                        "audit_backlog_wait_time",
                        status.backlog_wait_time,
                        0,
                    ),
                ];
                if let Some((_, field, new, old)) =
                    locked_fields.into_iter().find(|&(flag, ..)| status.mask & flag != 0)
                {
                    drop(state);
                    self.audit_log(AUDIT_CONFIG_CHANGE as u16, || {
                        format!("{field}={new} old={old} res=0")
                    });
                    return error!(EPERM);
                }
            }

            let mut config_changes = [None, None];
            let mut should_wake = false;
            let mut detached = None;
            if status.mask & AUDIT_STATUS_PID != 0 {
                if status.pid == 0 {
                    if let Some(attached) = state.attached.as_ref() {
                        if caller_pid != attached.pid {
                            return error!(EPERM);
                        }
                        let pid = attached.pid;
                        detached = state.detach(self.audit_mode == AuditMode::Enabled);
                        config_changes[0] = Some(format!("audit sink detached pid={pid}"));
                    }
                } else if i32::try_from(status.pid).ok() != Some(caller_pid) {
                    return error!(EINVAL);
                } else if state.attached.is_some() {
                    return error!(EEXIST);
                } else {
                    let notify_pending = !state.messages.is_empty();
                    state.attached = Some(AttachedClient {
                        client: client.clone(),
                        pid: caller_pid,
                        notify_pending,
                    });
                    should_wake = notify_pending;
                    config_changes[0] = Some(format!("new audit sink attached pid={caller_pid}"));
                }
            }

            if let Some(enabled) = requested_enabled {
                let old_enabled = state.enabled;
                state.enabled = enabled;
                // Linux suppresses `AUDIT_CONFIG_CHANGE` when transitioning out of
                // `AuditEnabled::Off`, while still emitting it on transitions to `Off` and on
                // `AUDIT_STATUS_PID` attach/detach updates.
                if old_enabled != AuditEnabled::Off {
                    config_changes[1] = Some(format!(
                        "audit_enabled={} old={} res=1",
                        enabled as u32, old_enabled as u32
                    ));
                }
            }
            if status.mask & AUDIT_STATUS_BACKLOG_LIMIT != 0 {
                state.backlog_limit = status.backlog_limit;
            }
            if status.mask & AUDIT_STATUS_RATE_LIMIT != 0 {
                state.rate_limit = status.rate_limit;
                if state.rate_limit == 0 {
                    state.rate_window_start = zx::MonotonicInstant::INFINITE_PAST;
                    state.rate_window_count = 0;
                }
            }
            if status.mask & AUDIT_STATUS_FAILURE != 0 {
                state.fail_action = status.failure;
            }
            if status.mask & AUDIT_STATUS_LOST != 0 {
                state.lost = 0;
            }

            (config_changes, should_wake, detached)
        };

        if should_wake {
            self.sink.waker.wake();
        }
        for message in config_changes.into_iter().flatten() {
            self.audit_log(AUDIT_CONFIG_CHANGE as u16, || message);
        }
        Ok(())
    }

    /// Returns the current audit logger configuration and counters as an `audit_status`.
    pub fn get_status(&self) -> audit_status {
        let state = self.sink.state.lock();
        audit_status {
            mask: Default::default(),
            enabled: state.enabled as u32,
            failure: state.fail_action,
            pid: state.attached.as_ref().map_or(0, |attached| attached.pid as u32),
            rate_limit: state.rate_limit,
            backlog_limit: state.backlog_limit,
            lost: state.lost,
            backlog: u32::try_from(state.messages.len()).unwrap_or(u32::MAX),
            __bindgen_anon_1: Default::default(),
            backlog_wait_time: Default::default(),
            backlog_wait_time_actual: Default::default(),
        }
    }

    /// Returns the number of queued audit messages visible to `client`.
    pub fn get_backlog_count(&self, client: &Arc<AuditNetlinkClient>) -> usize {
        let state = self.sink.state.lock();
        if state.is_attached(client) {
            return state.messages.len();
        }
        0
    }

    /// Prepends an audit message with a timestamp and serial number.
    fn prepend_audit_metadata<M: Display, T: FnOnce() -> M>(&self, audit: T) -> String {
        let duration = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();

        format!(
            "audit({}.{:03}:{}): {}",
            duration.as_secs(),
            duration.subsec_millis(),
            self.serial_counter.next(),
            audit()
        )
    }
}

/// Audit message queued for delivery to an audit daemon.
pub struct AuditMessage {
    /// Type of the audit message (e.g., `AUDIT_AVC`).
    pub audit_type: u16,
    /// Formatted audit message payload.
    pub message: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex_lite::Regex;
    use starnix_sync::ExpandoLock;
    use starnix_uapi::errno;

    fn logger_from_args(args: &[&str]) -> AuditLogger {
        AuditLogger::from_cmdline(args.iter().copied().map(ArgNameAndValue::from))
    }

    fn attach_client(logger: &AuditLogger, pid: pid_t, client: &Arc<AuditNetlinkClient>) {
        let attach = audit_status { mask: AUDIT_STATUS_PID, pid: pid as u32, ..Default::default() };
        assert_eq!(logger.set_status(pid, attach, client), Ok(()));
    }

    #[::fuchsia::test]
    fn prepend_audit_metadata_formats_millis_and_serial() {
        let logger = logger_from_args(&[]);

        let re1 = Regex::new(r"^audit\(\d+\.\d{3}:1\): msg1$").unwrap();
        let msg1 = logger.prepend_audit_metadata(|| "msg1");
        assert!(re1.is_match(&msg1), "unexpected format: {msg1}");

        let re2 = Regex::new(r"^audit\(\d+\.\d{3}:2\): msg2$").unwrap();
        let msg2 = logger.prepend_audit_metadata(|| "msg2");
        assert!(re2.is_match(&msg2), "unexpected format: {msg2}");
    }

    #[::fuchsia::test]
    fn get_status_reports_backlog_len() {
        let logger = logger_from_args(&["audit=1"]);
        assert_eq!(logger.get_status().pid, 0);
        assert_eq!(logger.get_status().backlog, 0);
        assert_eq!(logger.get_status().rate_limit, 0);

        logger.audit_log(AUDIT_USER as u16, || "test audit message 1");
        assert_eq!(logger.get_status().backlog, 1);

        logger.audit_log(AUDIT_USER as u16, || "test audit message 2");
        assert_eq!(logger.get_status().backlog, 2);
    }

    #[::fuchsia::test]
    fn get_status_reports_enabled() {
        assert_eq!(logger_from_args(&["audit=1"]).get_status().enabled, 1);
        assert_eq!(logger_from_args(&[]).get_status().enabled, 1);
        assert_eq!(logger_from_args(&["audit=0"]).get_status().enabled, 0);
    }

    #[::fuchsia::test]
    fn rate_limit_window_and_loss_log_throttling() {
        let logger = logger_from_args(&["audit=1"]);
        logger.sink.state.lock().rate_limit = 2;

        let t0 = zx::MonotonicInstant::from_nanos(10_000_000_000);
        assert_eq!(logger.audit_log_at(AUDIT_USER as u16, || "msg1", || t0), None);
        assert_eq!(
            logger.audit_log_at(
                AUDIT_USER as u16,
                || "msg2",
                || t0 + zx::MonotonicDuration::from_millis(100),
            ),
            None
        );

        // Third message in the window is dropped and logs once; subsequent drops within 1s are
        // throttled.
        assert_eq!(
            logger.audit_log_at(
                AUDIT_USER as u16,
                || "msg3",
                || t0 + zx::MonotonicDuration::from_millis(200),
            ),
            Some("rate limit exceeded")
        );
        assert_eq!(
            logger.audit_log_at(
                AUDIT_USER as u16,
                || "msg4",
                || t0 + zx::MonotonicDuration::from_millis(500),
            ),
            None
        );
        assert_eq!(logger.get_status().backlog, 2);
        assert_eq!(logger.get_status().lost, 2);

        // Rate quota resets after 1s from window start; loss-log cooldown resets 1s after the
        // previous loss warning (`t0 + 200ms`).
        let t1 = t0 + RATE_LIMIT_WINDOW;
        assert_eq!(logger.audit_log_at(AUDIT_USER as u16, || "msg5", || t1), None);
        assert_eq!(logger.audit_log_at(AUDIT_USER as u16, || "msg6", || t1), None);
        assert_eq!(
            logger.audit_log_at(
                AUDIT_USER as u16,
                || "msg7",
                || t0 + zx::MonotonicDuration::from_millis(1100),
            ),
            None
        );
        assert_eq!(
            logger.audit_log_at(
                AUDIT_USER as u16,
                || "msg8",
                || t0 + zx::MonotonicDuration::from_millis(1200),
            ),
            Some("rate limit exceeded")
        );
        assert_eq!(logger.get_status().backlog, 4);
        assert_eq!(logger.get_status().lost, 4);
    }

    #[::fuchsia::test]
    fn backlog_overflow_does_not_consume_rate_quota() {
        let logger = Arc::new(logger_from_args(&["audit=1", "audit_backlog_limit=1"]));
        let client = Arc::new(AuditNetlinkClient::new(logger.clone()));
        attach_client(&logger, 100, &client);
        assert!(logger.read_audit_log(&client).is_some());
        logger.sink.state.lock().rate_limit = 2;

        let t0 = zx::MonotonicInstant::from_nanos(20_000_000_000);
        // Consumes slot 1/2 and fills the 1-entry backlog.
        assert_eq!(logger.audit_log_at(AUDIT_USER as u16, || "first", || t0), None);
        // Dropped by backlog limit; must not consume slot 2/2.
        assert_eq!(
            logger.audit_log_at(AUDIT_USER as u16, || "backlog_drop", || t0),
            Some("backlog limit exceeded")
        );

        // Draining frees the backlog; slot 2/2 is still available, and the next record hits the
        // rate limit.
        assert!(logger.read_audit_log(&client).is_some());
        assert_eq!(logger.audit_log_at(AUDIT_USER as u16, || "second_slot", || t0), None);
        assert!(logger.read_audit_log(&client).is_some());
        assert_eq!(logger.audit_log_at(AUDIT_USER as u16, || "rate_drop", || t0), None);
        assert_eq!(logger.get_status().lost, 2);

        logger.detach_client(&client);
    }

    #[::fuchsia::test]
    fn fail_silent_suppresses_loss_warnings() {
        let logger = logger_from_args(&["audit=1", "audit_backlog_limit=1"]);
        logger.sink.state.lock().fail_action = AUDIT_FAIL_SILENT;

        let t0 = zx::MonotonicInstant::from_nanos(30_000_000_000);
        assert_eq!(logger.audit_log_at(AUDIT_USER as u16, || "first", || t0), None);
        assert_eq!(logger.audit_log_at(AUDIT_USER as u16, || "overflow", || t0), None);
        assert_eq!(logger.get_status().lost, 1);
    }

    #[::fuchsia::test]
    #[should_panic(expected = "audit: backlog limit exceeded")]
    fn fail_panic_on_overflow() {
        let logger = logger_from_args(&["audit=1", "audit_backlog_limit=1"]);
        logger.sink.state.lock().fail_action = AUDIT_FAIL_PANIC;

        let t0 = zx::MonotonicInstant::from_nanos(40_000_000_000);
        logger.audit_log_at(AUDIT_USER as u16, || "first", || t0);
        logger.audit_log_at(AUDIT_USER as u16, || "overflow", || t0);
    }

    #[::fuchsia::test]
    fn set_status_errors_do_not_mutate_settings() {
        let logger = Arc::new(logger_from_args(&["audit=1", "audit_backlog_limit=1"]));
        let client1 = Arc::new(AuditNetlinkClient::new(logger.clone()));
        let client2 = Arc::new(AuditNetlinkClient::new(logger.clone()));
        attach_client(&logger, 100, &client1);
        logger.audit_log(AUDIT_USER as u16, || "drop_me");
        let before = logger.get_status();
        assert_eq!(before.enabled, 1);
        assert_eq!(before.lost, 1);

        let all_fields = AUDIT_STATUS_PID
            | AUDIT_STATUS_ENABLED
            | AUDIT_STATUS_BACKLOG_LIMIT
            | AUDIT_STATUS_RATE_LIMIT
            | AUDIT_STATUS_FAILURE
            | AUDIT_STATUS_LOST;
        let mutation = audit_status {
            mask: all_fields,
            enabled: 2,
            backlog_limit: 99,
            rate_limit: 5,
            failure: AUDIT_FAIL_SILENT,
            ..Default::default()
        };

        assert_eq!(
            logger.set_status(200, audit_status { pid: 200, ..mutation }, &client2),
            Err(errno!(EEXIST))
        );
        assert_eq!(
            logger.set_status(200, audit_status { pid: 0, ..mutation }, &client2),
            Err(errno!(EPERM))
        );
        assert_eq!(
            logger.set_status(200, audit_status { pid: 201, ..mutation }, &client2),
            Err(errno!(EINVAL))
        );
        assert_eq!(
            logger.set_status(100, audit_status { pid: 0, enabled: 3, ..mutation }, &client1),
            Err(errno!(EINVAL))
        );

        let after = logger.get_status();
        assert_eq!(after.pid, before.pid);
        assert_eq!(after.enabled, before.enabled);
        assert_eq!(after.backlog_limit, before.backlog_limit);
        assert_eq!(after.rate_limit, before.rate_limit);
        assert_eq!(after.failure, before.failure);
        assert_eq!(after.lost, before.lost);

        // Lock configuration with room in the backlog so denied `AUDIT_CONFIG_CHANGE` records do
        // not overflow and perturb `lost`.
        assert_eq!(
            logger.set_status(
                100,
                audit_status {
                    mask: AUDIT_STATUS_ENABLED | AUDIT_STATUS_BACKLOG_LIMIT,
                    enabled: 2,
                    backlog_limit: 64,
                    ..Default::default()
                },
                &client1,
            ),
            Ok(())
        );
        let locked_before = logger.get_status();
        assert_eq!(locked_before.enabled, 2);
        assert_eq!(locked_before.lost, 1);

        // Mixing a locked config bit with permitted `AUDIT_STATUS_PID` / `AUDIT_STATUS_LOST`
        // updates must fail with `EPERM` without detaching or clearing `lost`.
        assert_eq!(
            logger.set_status(
                100,
                audit_status {
                    mask: AUDIT_STATUS_PID | AUDIT_STATUS_LOST | AUDIT_STATUS_RATE_LIMIT,
                    pid: 0,
                    rate_limit: 5,
                    ..Default::default()
                },
                &client1,
            ),
            Err(errno!(EPERM))
        );
        let after_locked_detach = logger.get_status();
        assert_eq!(after_locked_detach.pid, 100);
        assert_eq!(after_locked_detach.enabled, 2);
        assert_eq!(after_locked_detach.rate_limit, locked_before.rate_limit);
        assert_eq!(after_locked_detach.lost, locked_before.lost);

        // Detaching without locked config bits still succeeds, and a subsequent mixed locked
        // request must not attach a new daemon or clear `lost`.
        assert_eq!(
            logger.set_status(
                100,
                audit_status { mask: AUDIT_STATUS_PID, pid: 0, ..Default::default() },
                &client1,
            ),
            Ok(())
        );
        assert_eq!(
            logger.set_status(
                200,
                audit_status {
                    mask: AUDIT_STATUS_PID | AUDIT_STATUS_LOST | AUDIT_STATUS_ENABLED,
                    pid: 200,
                    enabled: 0,
                    ..Default::default()
                },
                &client2,
            ),
            Err(errno!(EPERM))
        );
        let after_locked_attach = logger.get_status();
        assert_eq!(after_locked_attach.pid, 0);
        assert_eq!(after_locked_attach.enabled, 2);
        assert_eq!(after_locked_attach.lost, locked_before.lost);
    }

    #[::fuchsia::test]
    fn clearing_rate_limit_resets_active_window() {
        let logger = Arc::new(logger_from_args(&["audit=1"]));
        let client = Arc::new(AuditNetlinkClient::new(logger.clone()));
        let set_rate = |rate_limit| {
            let status =
                audit_status { mask: AUDIT_STATUS_RATE_LIMIT, rate_limit, ..Default::default() };
            assert_eq!(logger.set_status(100, status, &client), Ok(()));
        };

        let t0 = zx::MonotonicInstant::from_nanos(50_000_000_000);
        set_rate(1);
        assert_eq!(logger.audit_log_at(AUDIT_USER as u16, || "first", || t0), None);
        assert_eq!(
            logger.audit_log_at(
                AUDIT_USER as u16,
                || "dropped",
                || t0 + zx::MonotonicDuration::from_millis(100),
            ),
            Some("rate limit exceeded")
        );

        // Clearing `rate_limit` to 0 resets the window so re-enabling within the same second
        // permits a new record.
        set_rate(0);
        set_rate(1);
        assert_eq!(
            logger.audit_log_at(
                AUDIT_USER as u16,
                || "fresh_window",
                || t0 + zx::MonotonicDuration::from_millis(200),
            ),
            None
        );
        assert_eq!(logger.get_status().backlog, 2);
    }

    #[::fuchsia::test]
    fn detach_retains_unread_queue_only_when_enabled() {
        // With `audit=1`, unread records remain queued across detach.
        let enabled = Arc::new(logger_from_args(&["audit=1"]));
        let client1 = Arc::new(AuditNetlinkClient::new(enabled.clone()));
        let client2 = Arc::new(AuditNetlinkClient::new(enabled.clone()));
        enabled.audit_log(AUDIT_USER as u16, || "pre_attach");
        attach_client(&enabled, 100, &client1);
        enabled.audit_log(AUDIT_USER as u16, || "unread_while_attached");
        enabled.detach_client(&client1);
        enabled.audit_log(AUDIT_USER as u16, || "between_daemons");
        attach_client(&enabled, 101, &client2);

        let mut received = Vec::new();
        while let Some(msg) = enabled.read_audit_log(&client2) {
            received.push(String::from_utf8_lossy(&msg.message).into_owned());
        }
        let expected = [
            "pre_attach",
            "new audit sink attached pid=100",
            "unread_while_attached",
            "audit sink detached pid=100",
            "between_daemons",
            "new audit sink attached pid=101",
        ];
        assert_eq!(received.len(), expected.len(), "received: {received:?}");
        for (actual, needle) in received.iter().zip(expected.iter()) {
            assert!(actual.contains(needle), "expected '{needle}' in '{actual}'");
        }
        enabled.detach_client(&client2);

        // When `audit=` is omitted, detached records are echoed to klog without queuing or loss,
        // and unread records are discarded on detach.
        let unspecified = Arc::new(logger_from_args(&["audit_backlog_limit=2"]));
        let client = Arc::new(AuditNetlinkClient::new(unspecified.clone()));
        for i in 0..4 {
            unspecified.audit_log(AUDIT_USER as u16, || format!("detached_{i}"));
        }
        assert_eq!(unspecified.get_status().backlog, 0);
        assert_eq!(unspecified.get_status().lost, 0);

        attach_client(&unspecified, 200, &client);
        unspecified.audit_log(AUDIT_USER as u16, || "unread");
        assert_eq!(unspecified.get_status().backlog, 2);
        unspecified.detach_client(&client);
        assert_eq!(unspecified.get_status().backlog, 0);
        assert_eq!(unspecified.get_status().lost, 0);
    }

    #[::fuchsia::test]
    fn dropping_logger_under_terminal_lock_does_not_panic() {
        let logger = logger_from_args(&[]);
        // Simulates losing a concurrent `Expando::get_or_init()` race, which drops the unused
        // `AuditLogger` while `ExpandoLock` (a terminal lock) is held.
        let expando_lock: LockDepMutex<(), ExpandoLock> = LockDepMutex::new(());
        let _guard = expando_lock.lock();
        drop(logger);
    }
}
