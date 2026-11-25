// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use futures::StreamExt;

use async_utils::hanging_get::client::HangingGetStream;

use fidl_fuchsia_hardware_usb_policy as fpolicy;
use fpolicy::{ControllerProxy, DeviceState};

use fuchsia_async::{MonotonicInstant, Timer};
use futures::channel::mpsc as fmpsc;
use zx::MonotonicDuration;

use fuchsia_inspect::Node;
use fuchsia_inspect_contrib::inspect_log;
use fuchsia_inspect_contrib::nodes::BoundedListNode;
use log::{error, info};
use std::sync::{Arc, Mutex};

const HISTORY_CAPACITY: usize = 50;

#[derive(Debug)]
struct InspectHistoryState {
    parent_node: Node,
    history: Option<BoundedListNode>,
    last_recorded: Option<UsbState>,
}

/// Shared, thread-safe handle to the component's `usb_state_history` Inspect list.
///
/// The `usb_state_history` child node is created lazily on the first recorded state so
/// startup without a bound controller does not publish an empty history node.
#[derive(Clone, Debug)]
pub struct SharedInspectHistory {
    inner: Arc<Mutex<InspectHistoryState>>,
}

impl SharedInspectHistory {
    pub fn new(parent_node: Node) -> Self {
        Self {
            inner: Arc::new(Mutex::new(InspectHistoryState {
                parent_node,
                history: None,
                last_recorded: None,
            })),
        }
    }

    fn record_locked(inner: &mut InspectHistoryState, state: UsbState) {
        let history = inner.history.get_or_insert_with(|| {
            BoundedListNode::new(
                inner.parent_node.create_child("usb_state_history"),
                HISTORY_CAPACITY,
            )
        });
        inspect_log!(
            history,
            state: device_state_to_str(state.device_state),
            address: state.address as u64
        );
        inner.last_recorded = Some(state);
    }

    /// Unconditionally appends an explicit controller state update (preserving repeated
    /// transitions such as back-to-back USB bus resets with distinct timestamps).
    pub fn record(&self, state: UsbState) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::record_locked(&mut guard, state);
    }

    /// Appends `state` only if it differs from the most recently recorded entry. Used for
    /// lifecycle transitions and NotAttached updates.
    pub fn record_if_changed(&self, state: UsbState) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.last_recorded == Some(state) {
            return;
        }
        Self::record_locked(&mut guard, state);
    }
}

fn device_state_to_str(state: DeviceState) -> &'static str {
    match state {
        DeviceState::NotAttached => "NotAttached",
        DeviceState::Attached => "Attached",
        DeviceState::Powered => "Powered",
        DeviceState::Default => "Default",
        DeviceState::Address => "Address",
        DeviceState::Configured => "Configured",
        DeviceState::Suspended => "Suspended",
        _ => "Unknown",
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsbState {
    pub device_state: DeviceState,
    pub address: u8,
}

struct InnerControllerState {
    usb_state: UsbState,
    // `Some` while the controller is open; `None` once closed so no new subscribers can register.
    watchers: Option<Vec<fmpsc::UnboundedSender<UsbState>>>,
}

pub struct ControllerState {
    proxy: ControllerProxy,
    inner: Mutex<InnerControllerState>,
    inspect_history: SharedInspectHistory,
}

impl ControllerState {
    #[cfg(test)]
    pub fn new(
        proxy: ControllerProxy,
        device_state: DeviceState, // initial state value
        address: u8,
        parent_node: Node,
    ) -> Self {
        let state = Self::with_inspect_history(
            proxy,
            device_state,
            address,
            SharedInspectHistory::new(parent_node),
        );
        state.record_current_state();
        state
    }

    /// Creates a controller state attached to a shared Inspect history. Initial Inspect recording
    /// is deferred until `record_current_state()` is called.
    pub fn with_inspect_history(
        proxy: ControllerProxy,
        device_state: DeviceState, // initial state value
        address: u8,
        inspect_history: SharedInspectHistory,
    ) -> Self {
        let initial_state = UsbState { device_state, address };
        Self {
            proxy,
            inner: Mutex::new(InnerControllerState {
                usb_state: initial_state,
                watchers: Some(Vec::new()),
            }),
            inspect_history,
        }
    }

    /// Records the controller's current state to the shared Inspect history if still open and
    /// distinct from the most recently recorded entry.
    pub fn record_current_state(&self) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.watchers.is_some() {
            self.inspect_history.record_if_changed(inner.usb_state);
        }
    }

    fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).watchers.is_none()
    }

    /// Subscribes to state updates if the controller is still open, returning `None` if closed.
    pub fn try_subscribe(&self) -> Option<(UsbState, fmpsc::UnboundedReceiver<UsbState>)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let watchers = inner.watchers.as_mut()?;
        watchers.retain(|tx| !tx.is_closed());
        let (tx, rx) = fmpsc::unbounded();
        watchers.push(tx);
        Some((inner.usb_state, rx))
    }

    #[cfg(test)]
    pub fn watcher_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).watchers.as_ref().map_or(0, Vec::len)
    }

    pub async fn monitor_device_state(&self) -> anyhow::Result<()> {
        // Clone the proxy to give the stream its own handle.
        let stream_proxy = self.proxy.clone();

        let mut stream = HangingGetStream::new(stream_proxy, |p| p.watch_device_state());

        while !self.is_closed() {
            let Some(result) = stream.next().await else {
                break;
            };
            match result {
                Ok(Ok(update)) => {
                    let new_state = update.state.unwrap_or_else(DeviceState::unknown);
                    let new_address = update.address.unwrap_or(0);
                    info!("Received new state: {:?} address: {}", new_state, new_address);
                    let usb_state = UsbState { device_state: new_state, address: new_address };

                    {
                        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        let inner = &mut *guard;
                        let Some(watchers) = inner.watchers.as_mut() else {
                            info!(
                                "monitor_device_state() loop exited because controller was closed."
                            );
                            return Ok(());
                        };
                        inner.usb_state = usb_state;
                        // Deduplicate NotAttached because Dwc3 may reply with its initial
                        // NotAttached(0) state right after the controller is installed, while
                        // preserving repeated non-NotAttached updates (e.g. back-to-back bus
                        // resets).
                        if usb_state.device_state == DeviceState::NotAttached {
                            self.inspect_history.record_if_changed(usb_state);
                        } else {
                            self.inspect_history.record(usb_state);
                        }
                        watchers.retain(|tx| tx.unbounded_send(usb_state).is_ok());
                    }

                    info!("State updated, waiting for next...");
                }
                Err(e) if e.is_closed() => {
                    info!(
                        "monitor_device_state() loop exited because the server closed the channel."
                    );
                    self.close();
                    return Ok(());
                }
                Ok(Err(_)) | Err(_) if self.is_closed() => {
                    info!("monitor_device_state() loop exited because controller was closed.");
                    return Ok(());
                }
                Ok(Err(e)) => {
                    error!("Monitor loop failed! System Error: {:?}", e);
                    Timer::new(MonotonicInstant::after(MonotonicDuration::from_seconds(1))).await;
                }
                Err(e) => {
                    error!("Monitor loop failed! FIDL Error: {:?}", e);
                    Timer::new(MonotonicInstant::after(MonotonicDuration::from_seconds(1))).await;
                }
            }
        }
        info!("monitor_device_state() loop exited because stream ended or controller closed.");
        self.close();
        Ok(())
    }

    pub fn close(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.watchers.take().is_none() {
            return;
        }
        let prev_state = std::mem::replace(
            &mut inner.usb_state,
            UsbState { device_state: DeviceState::NotAttached, address: 0 },
        );
        if prev_state.device_state != DeviceState::NotAttached {
            self.inspect_history.record_if_changed(inner.usb_state);
        }
    }

    pub fn get_state(&self) -> UsbState {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.usb_state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diagnostics_assertions::{AnyProperty, assert_data_tree};
    use fuchsia_async::TimeoutExt as _;
    use fuchsia_inspect::Inspector;
    use futures::FutureExt as _;
    use std::task::Poll;

    #[test]
    fn test_device_state_to_str_mapping() {
        assert_eq!(device_state_to_str(DeviceState::NotAttached), "NotAttached");
        assert_eq!(device_state_to_str(DeviceState::Attached), "Attached");
        assert_eq!(device_state_to_str(DeviceState::Powered), "Powered");
        assert_eq!(device_state_to_str(DeviceState::Default), "Default");
        assert_eq!(device_state_to_str(DeviceState::Address), "Address");
        assert_eq!(device_state_to_str(DeviceState::Configured), "Configured");
        assert_eq!(device_state_to_str(DeviceState::Suspended), "Suspended");
        assert_eq!(device_state_to_str(DeviceState::unknown()), "Unknown");
    }

    #[fuchsia::test]
    async fn test_controller_inspect_initialization() {
        let inspector = Inspector::default();

        let (controller_proxy, _) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();

        // Initialize controller
        let _controller = ControllerState::new(
            controller_proxy,
            DeviceState::Attached,
            42,
            inspector.root().clone_weak(),
        );

        // Verify the initial entry was logged
        assert_data_tree!(inspector, root: {
            usb_state_history: {
                "0": {
                    "@time": AnyProperty,
                    state: "Attached",
                    address: 42u64,
                }
            }
        });
    }

    #[fuchsia::test]
    async fn test_controller_inspect_series() -> anyhow::Result<()> {
        let inspector = Inspector::default();

        let (controller_proxy, mut request_stream) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();

        let controller = Arc::new(ControllerState::new(
            controller_proxy,
            DeviceState::NotAttached,
            0,
            inspector.root().clone_weak(),
        ));

        let (initial_state, mut state_rx) = controller
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("open controller must accept subscribers"))?;
        assert_eq!(initial_state.device_state, DeviceState::NotAttached);
        assert_eq!(initial_state.address, 0);

        let controller_clone = controller.clone();
        let _task = fuchsia_async::Task::local(async move {
            let _ = controller_clone.monitor_device_state().await;
        });

        // Simulate server responses
        for i in 1..=2 {
            if let Some(Ok(request)) = request_stream.next().await {
                match request {
                    fpolicy::ControllerRequest::WatchDeviceState { responder } => {
                        let (state, address) = if i == 1 {
                            (DeviceState::Attached, 42)
                        } else {
                            (DeviceState::Configured, 42)
                        };
                        responder.send(Ok(&fpolicy::DeviceStateUpdate {
                            state: Some(state),
                            address: Some(address),
                            ..Default::default()
                        }))?;
                    }
                    _ => panic!("Unexpected request"),
                }
            }
        }

        // Wait for and verify the expected state transitions in order.
        let state1 = match state_rx.next().await {
            Some(s) => s,
            None => return Err(anyhow::Error::msg("Stream closed before receiving Attached")),
        };
        assert_eq!(state1.device_state, DeviceState::Attached);
        assert_eq!(state1.address, 42);

        let state2 = match state_rx.next().await {
            Some(s) => s,
            None => return Err(anyhow::Error::msg("Stream closed before receiving Configured")),
        };
        assert_eq!(state2.device_state, DeviceState::Configured);
        assert_eq!(state2.address, 42);

        // Verify the entries
        assert_data_tree!(inspector, root: {
            usb_state_history: {
                "0": {
                    "@time": AnyProperty,
                    state: "NotAttached",
                    address: 0u64,
                },
                "1": {
                    "@time": AnyProperty,
                    state: "Attached",
                    address: 42u64,
                },
                "2": {
                    "@time": AnyProperty,
                    state: "Configured",
                    address: 42u64,
                }
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_monitor_device_state_terminates_on_channel_closed() -> anyhow::Result<()> {
        let inspector = Inspector::default();

        let (controller_proxy, request_stream) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();

        let controller = Arc::new(ControllerState::new(
            controller_proxy,
            DeviceState::NotAttached,
            0,
            inspector.root().clone_weak(),
        ));

        // Close the server end of the channel to simulate driver teardown (e.g. Dwc3::Stop).
        drop(request_stream);

        // Without the fix, monitor_device_state loops forever logging FIDL errors and sleeping 1s.
        // It must cleanly terminate with Ok(()) when the server closes the channel.
        let monitor_fut = controller.monitor_device_state();
        let result = monitor_fut
            .on_timeout(
                zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(500)),
                || {
                    Err(anyhow::anyhow!(
                        "monitor_device_state hung and did not terminate upon channel closure"
                    ))
                },
            )
            .await;
        assert!(result.is_ok(), "Expected monitor_device_state to terminate cleanly: {:?}", result);
        // Channel closure must also close the controller so no new subscribers can register.
        assert!(controller.try_subscribe().is_none(), "Expected the controller to be closed");
        Ok(())
    }

    #[fuchsia::test]
    async fn test_close_terminates_subscribers_resets_state_and_guards_shared_history()
    -> anyhow::Result<()> {
        let inspector = Inspector::default();
        let history = SharedInspectHistory::new(inspector.root().clone_weak());

        // Inspect child must not be published until a controller records a state.
        assert_data_tree!(inspector, root: {});

        let (proxy_1, mut stream_1) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_1 = Arc::new(ControllerState::with_inspect_history(
            proxy_1,
            DeviceState::Configured,
            7,
            history.clone(),
        ));
        controller_1.record_current_state();

        let (pre_state, mut pre_close_rx) = controller_1
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("open controller must accept subscribers"))?;
        assert_eq!(pre_state.device_state, DeviceState::Configured);
        assert_eq!(pre_state.address, 7);

        let monitor_1_ref = controller_1.clone();
        let monitor_1 =
            fuchsia_async::Task::spawn(async move { monitor_1_ref.monitor_device_state().await });
        let pending_responder = match stream_1.next().await {
            Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => responder,
            other => return Err(anyhow::anyhow!("Unexpected controller request: {other:?}")),
        };

        controller_1.close();

        // Keep `controller_1` alive while checking subscriber termination, reset state, and
        // rejection of future subscribers.
        assert_eq!(pre_close_rx.next().now_or_never(), Some(None));
        assert!(controller_1.try_subscribe().is_none());
        assert_eq!(
            controller_1.get_state(),
            UsbState { device_state: DeviceState::NotAttached, address: 0 }
        );

        // An in-flight WatchDeviceState reply arriving after close() must exit the monitor loop
        // without mutating state or appending to the shared Inspect history.
        pending_responder.send(Ok(&fpolicy::DeviceStateUpdate {
            state: Some(DeviceState::Configured),
            address: Some(99),
            ..Default::default()
        }))?;
        monitor_1.await?;
        assert_eq!(
            controller_1.get_state(),
            UsbState { device_state: DeviceState::NotAttached, address: 0 }
        );

        // A replacement controller advances the shared history to Configured(8).
        let (proxy_2, _stream_2) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_2 = ControllerState::with_inspect_history(
            proxy_2,
            DeviceState::Configured,
            8,
            history.clone(),
        );
        controller_2.record_current_state();

        // Closing the already-closed controller_1 again must NOT append NotAttached(0) after
        // controller_2's Configured(8).
        controller_1.close();
        // Calling record_current_state() on a closed controller must also be a no-op.
        controller_1.record_current_state();

        // Closing an open NotAttached controller must NOT append NotAttached(0) onto the shared
        // history either.
        let (proxy_idle, _stream_idle) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let idle_controller =
            ControllerState::with_inspect_history(proxy_idle, DeviceState::NotAttached, 0, history);
        idle_controller.close();

        assert_data_tree!(inspector, root: {
            usb_state_history: {
                "0": {
                    "@time": AnyProperty,
                    state: "Configured",
                    address: 7u64,
                },
                "1": {
                    "@time": AnyProperty,
                    state: "NotAttached",
                    address: 0u64,
                },
                "2": {
                    "@time": AnyProperty,
                    state: "Configured",
                    address: 8u64,
                },
            }
        });
        Ok(())
    }

    // Intentionally exercises `error!` retry logging in `monitor_device_state()`, which would fail
    // `max_severity_logs = "WARN"` if logging were initialized.
    #[fuchsia::test(logging = false)]
    fn test_monitor_exits_immediately_on_error_after_close() -> anyhow::Result<()> {
        let mut exec = fuchsia_async::TestExecutor::new_with_fake_time();
        let inspector = Inspector::default();
        let history = SharedInspectHistory::new(inspector.root().clone_weak());
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller = Arc::new(ControllerState::with_inspect_history(
            proxy,
            DeviceState::NotAttached,
            0,
            history.clone(),
        ));
        let monitor_ref = controller.clone();
        let mut monitor_fut = Box::pin(async move { monitor_ref.monitor_device_state().await });

        // While open, a transient system error must back off for 1s and retry WatchDeviceState.
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());
        let responder_1 = match exec.run_until_stalled(&mut stream.next()) {
            Poll::Ready(Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder }))) => {
                responder
            }
            other => {
                return Err(anyhow::anyhow!("Expected first WatchDeviceState, got {other:?}"));
            }
        };
        responder_1.send(Err(zx::Status::INTERNAL.into_raw()))?;
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());

        exec.set_fake_time(exec.now() + MonotonicDuration::from_seconds(1));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());
        let responder_2 = match exec.run_until_stalled(&mut stream.next()) {
            Poll::Ready(Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder }))) => {
                responder
            }
            other => {
                return Err(anyhow::anyhow!("Expected retried WatchDeviceState, got {other:?}"));
            }
        };

        // If close() occurs while parked in the retry timer, exiting the loop must not send a
        // fresh WatchDeviceState RPC on the closed controller.
        responder_2.send(Err(zx::Status::INTERNAL.into_raw()))?;
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());
        controller.close();
        exec.set_fake_time(exec.now() + MonotonicDuration::from_seconds(1));
        assert!(exec.wake_expired_timers());
        match exec.run_until_stalled(&mut monitor_fut) {
            Poll::Ready(Ok(())) => {}
            other => {
                return Err(anyhow::anyhow!(
                    "Expected clean exit after close() during retry backoff, got {other:?}"
                ));
            }
        }
        assert!(exec.run_until_stalled(&mut stream.next()).is_pending());

        // If close() occurs while WatchDeviceState is in flight and an error arrives, exit
        // immediately without sleeping on the 1s retry timer.
        let (proxy_2, mut stream_2) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_2 = Arc::new(ControllerState::with_inspect_history(
            proxy_2,
            DeviceState::NotAttached,
            0,
            history.clone(),
        ));
        let monitor_2_ref = controller_2.clone();
        let mut monitor_2_fut = Box::pin(async move { monitor_2_ref.monitor_device_state().await });
        assert!(exec.run_until_stalled(&mut monitor_2_fut).is_pending());
        let responder_3 = match exec.run_until_stalled(&mut stream_2.next()) {
            Poll::Ready(Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder }))) => {
                responder
            }
            other => {
                return Err(anyhow::anyhow!("Expected WatchDeviceState on c2, got {other:?}"));
            }
        };
        controller_2.close();
        responder_3.send(Err(zx::Status::INTERNAL.into_raw()))?;
        match exec.run_until_stalled(&mut monitor_2_fut) {
            Poll::Ready(Ok(())) => {}
            other => {
                return Err(anyhow::anyhow!(
                    "Expected immediate Ok(()) exit after close(), got {other:?}"
                ));
            }
        }

        // Also verify a non-is_closed() FIDL decode error (`Err(_)`) exits immediately once closed.
        let (client_end_3, server_end_3) =
            fidl::endpoints::create_endpoints::<fpolicy::ControllerMarker>();
        let controller_3 = Arc::new(ControllerState::with_inspect_history(
            client_end_3.into_proxy(),
            DeviceState::NotAttached,
            0,
            history,
        ));
        let monitor_3_ref = controller_3.clone();
        let mut monitor_3_fut = Box::pin(async move { monitor_3_ref.monitor_device_state().await });
        assert!(exec.run_until_stalled(&mut monitor_3_fut).is_pending());
        let server_channel_3 = server_end_3.into_channel();
        let mut msg_buf = zx::MessageBuf::new();
        server_channel_3.read(&mut msg_buf)?;
        let mut bad_reply = [0u8; 16];
        let txid = msg_buf
            .bytes()
            .get(..4)
            .ok_or_else(|| anyhow::anyhow!("WatchDeviceState request shorter than 4 bytes"))?;
        bad_reply.split_at_mut(4).0.copy_from_slice(txid);
        controller_3.close();
        server_channel_3.write(&bad_reply, &mut [])?;
        match exec.run_until_stalled(&mut monitor_3_fut) {
            Poll::Ready(Ok(())) => Ok(()),
            other => Err(anyhow::anyhow!(
                "Expected immediate Ok(()) on FIDL error after close(), got {other:?}"
            )),
        }
    }

    #[fuchsia::test]
    async fn test_shared_inspect_history_persists_across_controllers() -> anyhow::Result<()> {
        let inspector = Inspector::default();
        let history = SharedInspectHistory::new(inspector.root().clone_weak());

        // Inspect child must not exist before any controller binds.
        assert_data_tree!(inspector, root: {});

        for (iter, address) in [7u8, 8u8].into_iter().enumerate() {
            let (proxy, mut stream) =
                fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
            let controller = ControllerState::with_inspect_history(
                proxy,
                DeviceState::NotAttached,
                0,
                history.clone(),
            );
            // Lifecycle initial recording deduplicates consecutive NotAttached(0) across rebinds.
            controller.record_current_state();
            if iter == 0 {
                assert_data_tree!(inspector, root: {
                    usb_state_history: {
                        "0": {
                            "@time": AnyProperty,
                            state: "NotAttached",
                            address: 0u64,
                        },
                    }
                });
            }
            let monitor_task =
                fuchsia_async::Task::spawn(async move { controller.monitor_device_state().await });

            // Mirror real Dwc3 behavior: the first WatchDeviceState reply on bind reports
            // NotAttached(0) (deduplicated), consecutive Default(0) updates (e.g. repeated USB bus
            // resets) are preserved, and a live unplug (Configured -> NotAttached) is recorded
            // once without being duplicated when the controller subsequently closes.
            let updates: &[(DeviceState, u8)] = if iter == 0 {
                &[
                    (DeviceState::NotAttached, 0),
                    (DeviceState::Default, 0),
                    (DeviceState::Default, 0),
                    (DeviceState::Configured, address),
                ]
            } else {
                &[
                    (DeviceState::NotAttached, 0),
                    (DeviceState::Configured, address),
                    (DeviceState::NotAttached, 0),
                ]
            };
            for &(state, addr) in updates {
                match stream.next().await {
                    Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                        responder.send(Ok(&fpolicy::DeviceStateUpdate {
                            state: Some(state),
                            address: Some(addr),
                            ..Default::default()
                        }))?;
                    }
                    other => {
                        return Err(anyhow::anyhow!(
                            "Unexpected controller request for address {address}: {other:?}"
                        ));
                    }
                }
            }
            // Wait for the follow-up hanging-get request so Configured is committed, then
            // drop the responder and stream to close the channel.
            assert!(matches!(
                stream.next().await,
                Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { .. }))
            ));
            drop(stream);
            monitor_task.await?;
        }

        assert_data_tree!(inspector, root: {
            usb_state_history: {
                "0": {
                    "@time": AnyProperty,
                    state: "NotAttached",
                    address: 0u64,
                },
                "1": {
                    "@time": AnyProperty,
                    state: "Default",
                    address: 0u64,
                },
                "2": {
                    "@time": AnyProperty,
                    state: "Default",
                    address: 0u64,
                },
                "3": {
                    "@time": AnyProperty,
                    state: "Configured",
                    address: 7u64,
                },
                "4": {
                    "@time": AnyProperty,
                    state: "NotAttached",
                    address: 0u64,
                },
                "5": {
                    "@time": AnyProperty,
                    state: "Configured",
                    address: 8u64,
                },
                "6": {
                    "@time": AnyProperty,
                    state: "NotAttached",
                    address: 0u64,
                },
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_try_subscribe_prunes_closed_watchers() -> anyhow::Result<()> {
        let (proxy, _stream) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let inspector = Inspector::default();
        let controller = ControllerState::new(
            proxy,
            DeviceState::Attached,
            3,
            inspector.root().create_child("test"),
        );

        let (_state, rx_keep) = controller
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("Expected open controller for rx_keep"))?;
        let (_, rx_drop_1) = controller
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("Expected open controller for rx_drop_1"))?;
        let (_, rx_drop_2) = controller
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("Expected open controller for rx_drop_2"))?;
        assert_eq!(controller.watcher_count(), 3);

        drop(rx_drop_1);
        drop(rx_drop_2);

        let (_state, rx_new) = controller
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("Expected open controller for rx_new"))?;
        assert_eq!(controller.watcher_count(), 2);
        drop(rx_keep);
        drop(rx_new);
        Ok(())
    }
}
