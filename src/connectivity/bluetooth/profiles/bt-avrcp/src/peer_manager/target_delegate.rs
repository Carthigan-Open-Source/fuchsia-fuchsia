// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl::endpoints::Proxy;
use fidl_fuchsia_bluetooth_avrcp as fidl_avrcp;
use fidl_fuchsia_bluetooth_avrcp::{
    AbsoluteVolumeHandlerProxy, AddressedPlayerId, AvcPanelCommand, MediaAttributes,
    MediaPlayerItem, PlayStatus, PlayerApplicationSettingAttributeId, PlayerApplicationSettings,
    TargetAvcError, TargetHandlerProxy, TargetPassthroughError,
};
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use futures::TryFutureExt;
use log::debug;
use sapphire_sync::mutex::raw::StdMutex;
use std::fmt;
use std::sync::Arc;
use std::task::Poll;

use crate::types::PeerError as Error;

type VolumeMutex<T> = sapphire_sync::mutex::Mutex<StdMutex, T>;
type VolumeNotification = sapphire_async::notification::Notification<StdMutex>;

#[derive(Debug)]
struct VolumeInner {
    last_volume: Option<u8>,
    closed: bool,
    generation: u64,
    current_waiters: usize,
}

/// Shared volume-change synchronization state for the currently registered `AbsoluteVolumeHandler`.
struct VolumeState {
    inner: VolumeMutex<VolumeInner>,
    changed: VolumeNotification,
    watcher_wakeup: VolumeNotification,
}

impl fmt::Debug for VolumeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VolumeState").finish_non_exhaustive()
    }
}

struct WaiterGuard {
    state: Arc<VolumeState>,
    generation: u64,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let mut inner = self.state.inner.lock();
        if !inner.closed && inner.generation == self.generation {
            inner.current_waiters -= 1;
        }
    }
}

impl VolumeState {
    fn new() -> Self {
        Self {
            inner: VolumeMutex::new(VolumeInner {
                last_volume: None,
                closed: false,
                generation: 0,
                current_waiters: 0,
            }),
            changed: VolumeNotification::new(),
            watcher_wakeup: VolumeNotification::new(),
        }
    }

    fn is_closed(&self) -> bool {
        self.inner.lock().closed
    }

    fn close(&self) {
        {
            let mut inner = self.inner.lock();
            if inner.closed {
                return;
            }
            inner.closed = true;
            inner.generation = inner.generation.wrapping_add(1);
            inner.current_waiters = 0;
        }
        self.changed.notify_all();
        self.watcher_wakeup.notify_one();
    }

    fn notify_change(&self, volume: u8) {
        {
            let mut inner = self.inner.lock();
            if inner.closed {
                return;
            }
            inner.last_volume = Some(volume);
            inner.generation = inner.generation.wrapping_add(1);
            inner.current_waiters = 0;
        }
        self.changed.notify_all();
    }
}

#[derive(Debug)]
struct ActiveVolumeHandler {
    proxy: AbsoluteVolumeHandlerProxy,
    state: Arc<VolumeState>,
    _watch_task: fasync::Task<()>,
}

impl Drop for ActiveVolumeHandler {
    fn drop(&mut self) {
        self.state.close();
    }
}

/// Delegates commands received on any peer channels to the currently registered target handler and
/// absolute volume handler.
/// If no target handler or absolute volume handler is registered with the service, this delegate
/// will return appropriate stub responses.
/// If a target handler is changed or closed at any point, this delegate will handle the state
/// transitions for any outstanding and pending registered notifications.
#[derive(Debug)]
pub struct TargetDelegate {
    inner: Mutex<TargetDelegateInner>,
}

#[derive(Debug)]
struct TargetDelegateInner {
    target_handler: Option<TargetHandlerProxy>,
    absolute_volume_handler: Option<ActiveVolumeHandler>,
}

impl TargetDelegate {
    pub fn new() -> TargetDelegate {
        TargetDelegate {
            inner: Mutex::new(TargetDelegateInner {
                target_handler: None,
                absolute_volume_handler: None,
            }),
        }
    }

    fn spawn_volume_watcher(
        proxy: AbsoluteVolumeHandlerProxy,
        state: Arc<VolumeState>,
    ) -> fasync::Task<()> {
        fasync::Task::local(async move {
            loop {
                let has_waiters = state
                    .watcher_wakeup
                    .when(state.inner.lock(), |inner| {
                        if inner.closed {
                            Poll::Ready(false)
                        } else if inner.current_waiters > 0 {
                            Poll::Ready(true)
                        } else {
                            Poll::Pending
                        }
                    })
                    .await;
                if !has_waiters {
                    break;
                }
                match proxy.on_volume_changed().await {
                    Ok(volume) => {
                        state.notify_change(volume);
                    }
                    Err(err) => {
                        debug!("Absolute volume handler closed: {err:?}");
                        break;
                    }
                }
            }
            state.close();
        })
    }

    // Retrieves a clone of the current volume handler and its shared state, if there is one,
    // otherwise returns None.
    fn active_volume_handler(&self) -> Option<(AbsoluteVolumeHandlerProxy, Arc<VolumeState>)> {
        // Drop any stale handler outside `self.inner.lock()` so `ActiveVolumeHandler::drop`
        // closing `VolumeState` and dropping `_watch_task` does not nest locks or wake tasks
        // while holding `TargetDelegate.inner`.
        let _stale = {
            let mut guard = self.inner.lock();
            if let Some(handler) = guard.absolute_volume_handler.as_ref()
                && !handler.proxy.is_closed()
                && !handler.state.is_closed()
            {
                return Some((handler.proxy.clone(), Arc::clone(&handler.state)));
            }
            guard.absolute_volume_handler.take()
        };
        None
    }

    // Retrieves a clone of the current target handler, if there is one, otherwise returns None.
    fn target_handler(&self) -> Option<TargetHandlerProxy> {
        let mut guard = self.inner.lock();
        if guard.target_handler.as_ref().is_some_and(Proxy::is_closed) {
            guard.target_handler = None;
        }
        guard.target_handler.clone()
    }

    /// Sets the target delegate. Resets any pending registered notifications.
    /// If the delegate is already set, returns an Error.
    pub fn set_target_handler(&self, target_handler: TargetHandlerProxy) -> Result<(), Error> {
        let mut guard = self.inner.lock();
        if guard.target_handler.as_ref().is_some_and(|p| !p.is_closed()) {
            return Err(Error::TargetBound);
        }
        guard.target_handler = Some(target_handler);
        Ok(())
    }

    /// Sets the absolute volume handler delegate. Returns an error if one is currently active.
    pub fn set_absolute_volume_handler(
        &self,
        absolute_volume_handler: AbsoluteVolumeHandlerProxy,
    ) -> Result<(), Error> {
        // Drop any replaced handler outside `self.inner.lock()` so `ActiveVolumeHandler::drop`
        // closing `VolumeState` and dropping `_watch_task` does not nest locks or wake tasks
        // while holding `TargetDelegate.inner`.
        let _stale = {
            let mut guard = self.inner.lock();
            if guard
                .absolute_volume_handler
                .as_ref()
                .is_some_and(|handler| !handler.proxy.is_closed() && !handler.state.is_closed())
            {
                return Err(Error::TargetBound);
            }
            let state = Arc::new(VolumeState::new());
            let watch_task =
                Self::spawn_volume_watcher(absolute_volume_handler.clone(), Arc::clone(&state));
            guard.absolute_volume_handler.replace(ActiveVolumeHandler {
                proxy: absolute_volume_handler,
                state,
                _watch_task: watch_task,
            })
        };
        Ok(())
    }

    /// Send a passthrough panel command
    pub async fn send_passthrough_command(
        &self,
        command: AvcPanelCommand,
        pressed: bool,
    ) -> Result<(), TargetPassthroughError> {
        let target_handler =
            self.target_handler().ok_or(TargetPassthroughError::CommandRejected)?;

        // if we have a FIDL error, reject the passthrough command
        target_handler
            .send_command(command, pressed)
            .await
            .map_err(|_| TargetPassthroughError::CommandRejected)?
    }

    /// Get the supported events from the target handler or a default set of events if no
    /// target handler is set.
    /// This function always returns a result and not an error as this call may happen before a target handler is set.
    pub async fn get_supported_events(&self) -> Vec<fidl_avrcp::NotificationEvent> {
        // Spec requires that we reply with at least two notification types.
        // Reply we support volume change always and if there is no absolute volume handler, we
        // respond with an error of no players available.
        // Also respond we have address player change so we can synthesize that event.
        let mut default_events = vec![
            fidl_avrcp::NotificationEvent::VolumeChanged,
            fidl_avrcp::NotificationEvent::AddressedPlayerChanged,
        ];

        let cmd_fut = match self.target_handler() {
            None => return default_events,
            Some(x) => x.get_events_supported(),
        };

        if let Ok(Ok(mut events)) = cmd_fut.await {
            // We always also support volume change and addressed player changed.
            events.append(&mut default_events);
            events.sort_unstable();
            events.dedup();
            events
        } else {
            // Ignore FIDL errors and errors from the target handler and return the default set of notifications.
            default_events
        }
    }

    pub async fn send_get_play_status_command(&self) -> Result<PlayStatus, TargetAvcError> {
        let target_handler =
            self.target_handler().ok_or(TargetAvcError::RejectedNoAvailablePlayers)?;

        // if we have a FIDL error, return no players available
        target_handler
            .get_play_status()
            .await
            .map_err(|_| TargetAvcError::RejectedNoAvailablePlayers)?
    }

    /// Send a set absolute volume command to the absolute volume handler.
    pub async fn send_set_absolute_volume_command(&self, volume: u8) -> Result<u8, TargetAvcError> {
        let (abs_vol_handler, _volume_state) =
            self.active_volume_handler().ok_or(TargetAvcError::RejectedInvalidParameter)?;
        abs_vol_handler
            .set_volume(volume)
            .map_err(|_| TargetAvcError::RejectedInvalidParameter)
            .await
    }

    /// Get current value of the notification
    pub async fn send_get_notification(
        &self,
        event: fidl_avrcp::NotificationEvent,
    ) -> Result<fidl_avrcp::Notification, TargetAvcError> {
        if event == fidl_avrcp::NotificationEvent::VolumeChanged {
            let (abs_vol_handler, _volume_state) =
                self.active_volume_handler().ok_or(TargetAvcError::RejectedNoAvailablePlayers)?;
            // if we have a FIDL error return no players
            let volume = abs_vol_handler
                .get_current_volume()
                .map_err(|_| TargetAvcError::RejectedNoAvailablePlayers)
                .await?;

            return Ok(fidl_avrcp::Notification { volume: Some(volume), ..Default::default() });
        }
        let target_handler =
            self.target_handler().ok_or(TargetAvcError::RejectedNoAvailablePlayers)?;
        // if we have a FIDL error, return no players available
        target_handler
            .get_notification(event)
            .await
            .map_err(|_| TargetAvcError::RejectedNoAvailablePlayers)?
    }

    /// Watch for the change of the notification value
    pub async fn send_watch_notification(
        &self,
        event: fidl_avrcp::NotificationEvent,
        current_value: fidl_avrcp::Notification,
        pos_change_interval: u32,
    ) -> Result<fidl_avrcp::Notification, TargetAvcError> {
        if event == fidl_avrcp::NotificationEvent::VolumeChanged {
            let Some((_abs_vol_handler, volume_state)) = self.active_volume_handler() else {
                return Err(TargetAvcError::RejectedAddressedPlayerChanged);
            };
            let mut waiter_guard = None;
            let mut observed_gen = None;
            return volume_state
                .changed
                .when(volume_state.inner.lock(), |state| {
                    if state.closed {
                        return Poll::Ready(Err(TargetAvcError::RejectedAddressedPlayerChanged));
                    }
                    match observed_gen {
                        Some(generation) if state.generation != generation => {
                            let volume = state
                                .last_volume
                                .ok_or(TargetAvcError::RejectedAddressedPlayerChanged);
                            Poll::Ready(volume.map(|volume| fidl_avrcp::Notification {
                                volume: Some(volume),
                                ..Default::default()
                            }))
                        }
                        Some(_) => Poll::Pending,
                        None => {
                            // The caller already sent the AVRCP INTERIM response using
                            // `send_get_notification`, so wait for the next `OnVolumeChanged`
                            // update rather than returning a cached value immediately. Snapshot the
                            // current generation, register as an active waiter, and wake the
                            // watcher task if it is parked.
                            let generation = state.generation;
                            observed_gen = Some(generation);
                            state.current_waiters += 1;
                            waiter_guard =
                                Some(WaiterGuard { state: Arc::clone(&volume_state), generation });
                            volume_state.watcher_wakeup.notify_one();
                            Poll::Pending
                        }
                    }
                })
                .await;
        }
        let target_handler =
            self.target_handler().ok_or(TargetAvcError::RejectedAddressedPlayerChanged)?;
        // if we have a FIDL error, send that the players changed
        target_handler
            .watch_notification(event, &current_value, pos_change_interval)
            .await
            .map_err(|_| TargetAvcError::RejectedAddressedPlayerChanged)?
    }

    pub async fn send_get_media_attributes_command(
        &self,
    ) -> Result<MediaAttributes, TargetAvcError> {
        let target_handler =
            self.target_handler().ok_or(TargetAvcError::RejectedNoAvailablePlayers)?;
        target_handler
            .get_media_attributes()
            .await
            .map_err(|_| TargetAvcError::RejectedNoAvailablePlayers)?
    }

    pub async fn send_list_player_application_setting_attributes_command(
        &self,
    ) -> Result<Vec<PlayerApplicationSettingAttributeId>, TargetAvcError> {
        let target_handler =
            self.target_handler().ok_or(TargetAvcError::RejectedNoAvailablePlayers)?;
        target_handler
            .list_player_application_setting_attributes()
            .await
            .map_err(|_| TargetAvcError::RejectedNoAvailablePlayers)?
    }

    pub async fn send_get_player_application_settings_command(
        &self,
        attributes: Vec<PlayerApplicationSettingAttributeId>,
    ) -> Result<PlayerApplicationSettings, TargetAvcError> {
        let target_handler =
            self.target_handler().ok_or(TargetAvcError::RejectedNoAvailablePlayers)?;
        let send_command_fut = target_handler.get_player_application_settings(&attributes);
        send_command_fut.await.map_err(|_| TargetAvcError::RejectedNoAvailablePlayers)?
    }

    pub async fn send_set_player_application_settings_command(
        &self,
        requested_settings: PlayerApplicationSettings,
    ) -> Result<PlayerApplicationSettings, TargetAvcError> {
        let target_handler =
            self.target_handler().ok_or(TargetAvcError::RejectedNoAvailablePlayers)?;
        target_handler
            .set_player_application_settings(&requested_settings)
            .await
            .map_err(|_| TargetAvcError::RejectedNoAvailablePlayers)?
    }

    pub async fn send_get_media_player_items_command(
        &self,
    ) -> Result<Vec<MediaPlayerItem>, TargetAvcError> {
        let target_handler =
            self.target_handler().ok_or(TargetAvcError::RejectedNoAvailablePlayers)?;
        target_handler
            .get_media_player_items()
            .await
            .map_err(|_| TargetAvcError::RejectedNoAvailablePlayers)?
    }

    pub async fn send_set_addressed_player_command(
        &self,
        player_id: AddressedPlayerId,
    ) -> Result<(), TargetAvcError> {
        let target_handler =
            self.target_handler().ok_or(TargetAvcError::RejectedNoAvailablePlayers)?;
        target_handler
            .set_addressed_player(&player_id)
            .await
            .map_err(|_| TargetAvcError::RejectedNoAvailablePlayers)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use async_utils::PollExt;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_avrcp::{
        AbsoluteVolumeHandlerMarker, AbsoluteVolumeHandlerOnVolumeChangedResponder,
        AbsoluteVolumeHandlerRequest, AbsoluteVolumeHandlerRequestStream, Equalizer, ShuffleMode,
        TargetHandlerMarker, TargetHandlerRequest,
    };
    use futures::{Future, StreamExt};
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    const INITIAL_VOLUME: u8 = 0x20;
    const UPDATED_VOLUME: u8 = 0x45;

    #[track_caller]
    fn expect_on_volume_changed(
        exec: &mut fasync::TestExecutor,
        stream: &mut AbsoluteVolumeHandlerRequestStream,
    ) -> AbsoluteVolumeHandlerOnVolumeChangedResponder {
        match exec.run_until_stalled(&mut stream.next()).expect("OnVolumeChanged request") {
            Some(Ok(AbsoluteVolumeHandlerRequest::OnVolumeChanged { responder })) => responder,
            other => panic!("expected OnVolumeChanged request, got {other:?}"),
        }
    }

    // This also gets tested at a service level. Test that we get a TargetBound error on double set.
    // Test that we can set again after the target handler has closed.
    #[test]
    fn set_target_test() {
        let mut exec = fasync::TestExecutor::new();
        let (target_proxy_1, target_stream_1) = create_proxy_and_stream::<TargetHandlerMarker>();
        let (target_proxy_2, _target_stream_2) = create_proxy_and_stream::<TargetHandlerMarker>();

        let target_delegate = TargetDelegate::new();
        assert_matches!(target_delegate.set_target_handler(target_proxy_1), Ok(()));
        assert_matches!(
            target_delegate.set_target_handler(target_proxy_2.clone()),
            Err(Error::TargetBound)
        );

        // After the target handler is dropped, we should be able to set the handler.
        drop(target_stream_1);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        assert_matches!(target_delegate.set_target_handler(target_proxy_2), Ok(()));
    }

    #[test]
    // Test getting correct response from a get_media_attributes command.
    fn test_get_media_attributes() {
        let mut exec = fasync::TestExecutor::new();
        let target_delegate = TargetDelegate::new();

        let (target_proxy, mut target_stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        assert_matches!(target_delegate.set_target_handler(target_proxy), Ok(()));

        let mut get_media_attr_fut = pin!(target_delegate.send_get_media_attributes_command());
        assert!(exec.run_until_stalled(&mut get_media_attr_fut).is_pending());

        let mut select_next_some_fut = pin!(target_stream.select_next_some());
        match exec.run_until_stalled(&mut select_next_some_fut) {
            Poll::Ready(Ok(TargetHandlerRequest::GetMediaAttributes { responder })) => {
                assert!(responder.send(Ok(&MediaAttributes::default())).is_ok());
            }
            _ => assert!(false, "unexpected stream state"),
        };

        match exec.run_until_stalled(&mut get_media_attr_fut) {
            Poll::Ready(attributes) => {
                assert_eq!(attributes, Ok(MediaAttributes::default()));
            }
            _ => assert!(false, "unexpected state"),
        }
    }

    #[test]
    // Test getting correct response from a list_player_application_settings command.
    fn test_list_player_application_settings() {
        let mut exec = fasync::TestExecutor::new();
        let target_delegate = TargetDelegate::new();

        let (target_proxy, mut target_stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        assert_matches!(target_delegate.set_target_handler(target_proxy), Ok(()));

        let mut list_pas_fut =
            pin!(target_delegate.send_list_player_application_setting_attributes_command());
        assert!(exec.run_until_stalled(&mut list_pas_fut).is_pending());

        let mut select_next_some_fut = pin!(target_stream.select_next_some());
        match exec.run_until_stalled(&mut select_next_some_fut) {
            Poll::Ready(Ok(TargetHandlerRequest::ListPlayerApplicationSettingAttributes {
                responder,
            })) => {
                assert!(responder.send(Ok(&[])).is_ok());
            }
            _ => assert!(false, "unexpected stream state"),
        };

        match exec.run_until_stalled(&mut list_pas_fut) {
            Poll::Ready(attributes) => {
                assert_eq!(attributes, Ok(vec![]));
            }
            _ => assert!(false, "unexpected state"),
        }
    }

    #[test]
    // Test getting correct response from a get_player_application_settings command.
    fn test_get_player_application_settings() {
        let mut exec = fasync::TestExecutor::new();
        let target_delegate = TargetDelegate::new();

        let (target_proxy, mut target_stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        assert_matches!(target_delegate.set_target_handler(target_proxy), Ok(()));

        let attributes = vec![PlayerApplicationSettingAttributeId::ShuffleMode];
        let mut get_pas_fut =
            pin!(target_delegate.send_get_player_application_settings_command(attributes));
        assert!(exec.run_until_stalled(&mut get_pas_fut).is_pending());

        let mut select_next_some_fut = pin!(target_stream.select_next_some());
        match exec.run_until_stalled(&mut select_next_some_fut) {
            Poll::Ready(Ok(TargetHandlerRequest::GetPlayerApplicationSettings {
                responder,
                ..
            })) => {
                assert!(
                    responder
                        .send(Ok(&PlayerApplicationSettings {
                            shuffle_mode: Some(ShuffleMode::Off),
                            ..Default::default()
                        }))
                        .is_ok()
                );
            }
            _ => assert!(false, "unexpected stream state"),
        };

        match exec.run_until_stalled(&mut get_pas_fut) {
            Poll::Ready(attributes) => {
                assert_eq!(
                    attributes,
                    Ok(PlayerApplicationSettings {
                        shuffle_mode: Some(ShuffleMode::Off),
                        ..Default::default()
                    })
                );
            }
            _ => assert!(false, "unexpected state"),
        }
    }

    #[test]
    // Test getting correct response from a get_player_application_settings command.
    fn test_set_player_application_settings() {
        let mut exec = fasync::TestExecutor::new();
        let target_delegate = TargetDelegate::new();

        let (target_proxy, mut target_stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        assert_matches!(target_delegate.set_target_handler(target_proxy), Ok(()));

        // Current media doesn't support Equalizer.
        let attributes =
            PlayerApplicationSettings { equalizer: Some(Equalizer::Off), ..Default::default() };
        let mut set_pas_fut =
            pin!(target_delegate.send_set_player_application_settings_command(attributes));
        assert!(exec.run_until_stalled(&mut set_pas_fut).is_pending());

        let mut select_next_some_fut = pin!(target_stream.select_next_some());
        match exec.run_until_stalled(&mut select_next_some_fut) {
            Poll::Ready(Ok(TargetHandlerRequest::SetPlayerApplicationSettings {
                responder,
                ..
            })) => {
                assert!(responder.send(Ok(&PlayerApplicationSettings::default())).is_ok());
            }
            _ => assert!(false, "unexpected stream state"),
        };

        // We expect the returned `set_settings` to be empty, since we requested an
        // unsupported application setting.
        match exec.run_until_stalled(&mut set_pas_fut) {
            Poll::Ready(attr) => {
                assert_eq!(attr, Ok(PlayerApplicationSettings::default()));
            }
            _ => assert!(false, "unexpected state"),
        }
    }

    #[test]
    // Test getting correct response from a get_media_player_items request.
    fn test_get_media_player_items() {
        let mut exec = fasync::TestExecutor::new();
        let target_delegate = TargetDelegate::new();

        let (target_proxy, mut target_stream) = create_proxy_and_stream::<TargetHandlerMarker>();
        assert_matches!(target_delegate.set_target_handler(target_proxy), Ok(()));

        let mut get_media_fut = pin!(target_delegate.send_get_media_player_items_command());
        assert!(exec.run_until_stalled(&mut get_media_fut).is_pending());

        let mut select_next_some_fut = pin!(target_stream.select_next_some());
        match exec.run_until_stalled(&mut select_next_some_fut) {
            Poll::Ready(Ok(TargetHandlerRequest::GetMediaPlayerItems { responder, .. })) => {
                assert!(
                    responder
                        .send(Ok(&[MediaPlayerItem { player_id: Some(1), ..Default::default() }]))
                        .is_ok()
                );
            }
            _ => assert!(false, "unexpected stream state"),
        };

        match exec.run_until_stalled(&mut get_media_fut) {
            Poll::Ready(items) => {
                assert!(items.is_ok());
                let items = items.expect("Just checked");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].player_id, Some(1));
            }
            _ => assert!(false, "unexpected state"),
        }
    }

    // test we get the default response before a target handler is set and test we get the response
    // from a target handler that we expected.
    #[test]
    fn target_handler_response() {
        let mut exec = fasync::TestExecutor::new();

        let target_delegate = TargetDelegate::new();
        {
            // try without a target handler
            let mut get_supported_events_fut = pin!(target_delegate.get_supported_events());
            match exec.run_until_stalled(&mut get_supported_events_fut) {
                Poll::Ready(events) => {
                    assert_eq!(
                        events,
                        vec![
                            fidl_avrcp::NotificationEvent::VolumeChanged,
                            fidl_avrcp::NotificationEvent::AddressedPlayerChanged
                        ]
                    );
                }
                _ => assert!(false, "wrong default value"),
            };
        }

        {
            // try with a target handler
            let (target_proxy, mut target_stream) =
                create_proxy_and_stream::<TargetHandlerMarker>();
            assert_matches!(target_delegate.set_target_handler(target_proxy), Ok(()));

            let mut get_supported_events_fut = pin!(target_delegate.get_supported_events());
            assert!(exec.run_until_stalled(&mut get_supported_events_fut).is_pending());

            let mut select_next_some_fut = pin!(target_stream.select_next_some());
            match exec.run_until_stalled(&mut select_next_some_fut) {
                Poll::Ready(Ok(TargetHandlerRequest::GetEventsSupported { responder })) => {
                    assert!(
                        responder
                            .send(Ok(&[
                                fidl_avrcp::NotificationEvent::VolumeChanged,
                                fidl_avrcp::NotificationEvent::TrackPosChanged,
                            ]))
                            .is_ok()
                    );
                }
                _ => assert!(false, "unexpected stream state"),
            };

            match exec.run_until_stalled(&mut get_supported_events_fut) {
                Poll::Ready(events) => {
                    assert!(events.contains(&fidl_avrcp::NotificationEvent::VolumeChanged));
                    assert!(
                        events.contains(&fidl_avrcp::NotificationEvent::AddressedPlayerChanged)
                    );
                    assert!(events.contains(&fidl_avrcp::NotificationEvent::TrackPosChanged));
                }
                _ => assert!(false, "unexpected state"),
            }
        }
    }

    #[fuchsia::test]
    fn multiple_volume_watchers_share_single_hanging_get() {
        let mut exec = fasync::TestExecutor::new();
        let target_delegate = TargetDelegate::new();
        let (volume_proxy, mut volume_stream) =
            create_proxy_and_stream::<AbsoluteVolumeHandlerMarker>();
        assert_matches!(target_delegate.set_absolute_volume_handler(volume_proxy), Ok(()));

        // Registering a handler does not issue OnVolumeChanged while no peer is watching.
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("no OnVolumeChanged without waiters");

        // Fetching current volume uses GetCurrentVolume and still does not start OnVolumeChanged.
        let mut get_volume_fut = pin!(
            target_delegate.send_get_notification(fidl_avrcp::NotificationEvent::VolumeChanged)
        );
        exec.run_until_stalled(&mut get_volume_fut).expect_pending("waiting for GetCurrentVolume");
        match exec.run_until_stalled(&mut volume_stream.next()).expect("GetCurrentVolume request") {
            Some(Ok(AbsoluteVolumeHandlerRequest::GetCurrentVolume { responder })) => {
                responder.send(INITIAL_VOLUME).expect("send initial volume");
            }
            other => panic!("expected GetCurrentVolume request, got {other:?}"),
        }
        assert_eq!(
            exec.run_until_stalled(&mut get_volume_fut).expect("GetCurrentVolume resolved"),
            Ok(fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() })
        );
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("still no OnVolumeChanged without waiters");

        let current_notification =
            fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() };
        let mut peer_one_watch = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            current_notification.clone(),
            0,
        ));
        let mut peer_two_watch = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            current_notification.clone(),
            0,
        ));

        exec.run_until_stalled(&mut peer_one_watch).expect_pending("peer one waiting");
        exec.run_until_stalled(&mut peer_two_watch).expect_pending("peer two waiting");

        // Both waiters share a single OnVolumeChanged request.
        let watch_responder = expect_on_volume_changed(&mut exec, &mut volume_stream);
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("single outstanding OnVolumeChanged");

        watch_responder.send(UPDATED_VOLUME).expect("send updated volume");

        let expected =
            Ok(fidl_avrcp::Notification { volume: Some(UPDATED_VOLUME), ..Default::default() });
        assert_eq!(
            exec.run_until_stalled(&mut peer_one_watch).expect("peer one resolved"),
            expected
        );
        assert_eq!(
            exec.run_until_stalled(&mut peer_two_watch).expect("peer two resolved"),
            expected
        );

        // No follow-up OnVolumeChanged is sent until a peer registers to watch again.
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("no follow-up OnVolumeChanged without waiters");

        let mut peer_reregister_watch = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            current_notification,
            0,
        ));
        exec.run_until_stalled(&mut peer_reregister_watch).expect_pending("peer re-registered");
        let next_responder = expect_on_volume_changed(&mut exec, &mut volume_stream);
        next_responder.send(INITIAL_VOLUME).expect("send next volume");
        assert_eq!(
            exec.run_until_stalled(&mut peer_reregister_watch)
                .expect("re-registered peer resolved"),
            Ok(fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() })
        );
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("no extra OnVolumeChanged");
    }

    #[fuchsia::test]
    fn volume_handler_disconnect_fails_waiters_and_allows_reregistration() {
        let mut exec = fasync::TestExecutor::new();
        let target_delegate = TargetDelegate::new();

        // Without a handler, watch returns the expected AVRCP error.
        let mut no_handler_watch = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() },
            0,
        ));
        assert_eq!(
            exec.run_until_stalled(&mut no_handler_watch).expect("watch fails"),
            Err(TargetAvcError::RejectedAddressedPlayerChanged)
        );

        // Watcher exit cleanup path: dropping the server end and pumping the executor lets the
        // watcher task exit and close `VolumeState` to fail pending waiters; the stale handler
        // slot is cleared lazily on the next access or registration.
        let (volume_proxy_1, mut volume_stream_1) =
            create_proxy_and_stream::<AbsoluteVolumeHandlerMarker>();
        assert_matches!(target_delegate.set_absolute_volume_handler(volume_proxy_1), Ok(()));
        let mut pending_watch_1 = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() },
            0,
        ));
        exec.run_until_stalled(&mut pending_watch_1).expect_pending("waiting for volume change");
        let watch_responder_1 = expect_on_volume_changed(&mut exec, &mut volume_stream_1);
        drop(watch_responder_1);
        drop(volume_stream_1);
        assert_eq!(
            exec.run_until_stalled(&mut pending_watch_1)
                .expect("pending watch fails when watcher exits"),
            Err(TargetAvcError::RejectedAddressedPlayerChanged)
        );

        // Synchronous replacement path: dropping the server end and immediately registering a new
        // handler before pumping the executor aborts the old watcher task, closes its state to
        // fail pending waiters, and binds the replacement handler.
        let (volume_proxy_2, mut volume_stream_2) =
            create_proxy_and_stream::<AbsoluteVolumeHandlerMarker>();
        assert_matches!(target_delegate.set_absolute_volume_handler(volume_proxy_2), Ok(()));
        let mut pending_watch_2 = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() },
            0,
        ));
        exec.run_until_stalled(&mut pending_watch_2).expect_pending("waiting for volume change");
        let watch_responder_2 = expect_on_volume_changed(&mut exec, &mut volume_stream_2);

        drop(watch_responder_2);
        drop(volume_stream_2);
        let (volume_proxy_3, mut volume_stream_3) =
            create_proxy_and_stream::<AbsoluteVolumeHandlerMarker>();
        assert_matches!(target_delegate.set_absolute_volume_handler(volume_proxy_3), Ok(()));

        assert_eq!(
            exec.run_until_stalled(&mut pending_watch_2)
                .expect("pending watch fails on replacement"),
            Err(TargetAvcError::RejectedAddressedPlayerChanged)
        );

        // A fourth registration while the third handler is still open is rejected.
        let (volume_proxy_4, _volume_stream_4) =
            create_proxy_and_stream::<AbsoluteVolumeHandlerMarker>();
        assert_matches!(
            target_delegate.set_absolute_volume_handler(volume_proxy_4),
            Err(Error::TargetBound)
        );

        let mut watch_after_reregister = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() },
            0,
        ));
        exec.run_until_stalled(&mut watch_after_reregister)
            .expect_pending("handler 3 watch queued");
        let watch_responder_3 = expect_on_volume_changed(&mut exec, &mut volume_stream_3);
        watch_responder_3.send(UPDATED_VOLUME).expect("send volume from handler 3");
        assert_eq!(
            exec.run_until_stalled(&mut watch_after_reregister).expect("handler 3 serves watch"),
            Ok(fidl_avrcp::Notification { volume: Some(UPDATED_VOLUME), ..Default::default() })
        );
    }

    #[fuchsia::test]
    fn dropped_volume_waiters_are_pruned_and_do_not_affect_remaining_peers() {
        let mut exec = fasync::TestExecutor::new();
        let target_delegate = TargetDelegate::new();
        let (volume_proxy, mut volume_stream) =
            create_proxy_and_stream::<AbsoluteVolumeHandlerMarker>();
        assert_matches!(target_delegate.set_absolute_volume_handler(volume_proxy), Ok(()));

        let current =
            fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() };
        let mut kept_watch_one = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            current.clone(),
            0,
        ));
        exec.run_until_stalled(&mut kept_watch_one).expect_pending("kept watch one queued");
        let watch_responder = expect_on_volume_changed(&mut exec, &mut volume_stream);
        {
            let mut dropped_watch = pin!(target_delegate.send_watch_notification(
                fidl_avrcp::NotificationEvent::VolumeChanged,
                current.clone(),
                0,
            ));
            exec.run_until_stalled(&mut dropped_watch).expect_pending("dropped watch queued");
        }
        let mut kept_watch_two = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            current,
            0,
        ));
        exec.run_until_stalled(&mut kept_watch_two).expect_pending("kept watch two queued");
        {
            let guard = target_delegate.inner.lock();
            let state =
                guard.absolute_volume_handler.as_ref().expect("handler active").state.inner.lock();
            assert_eq!(state.current_waiters, 2);
        }

        watch_responder.send(UPDATED_VOLUME).expect("send updated volume");
        let expected =
            Ok(fidl_avrcp::Notification { volume: Some(UPDATED_VOLUME), ..Default::default() });
        assert_eq!(
            exec.run_until_stalled(&mut kept_watch_one).expect("kept watch one resolves"),
            expected
        );
        assert_eq!(
            exec.run_until_stalled(&mut kept_watch_two).expect("kept watch two resolves"),
            expected
        );
    }

    #[fuchsia::test]
    fn canceled_waiters_do_not_issue_spurious_or_overlapping_hanging_gets() {
        let mut exec = fasync::TestExecutor::new();
        let target_delegate = TargetDelegate::new();
        let (volume_proxy, mut volume_stream) =
            create_proxy_and_stream::<AbsoluteVolumeHandlerMarker>();
        assert_matches!(target_delegate.set_absolute_volume_handler(volume_proxy), Ok(()));

        // Let the watcher task park while idle.
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("no OnVolumeChanged while idle");

        let current =
            fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() };

        // A waiter that registers and cancels before the watcher task polls must not trigger a
        // spurious OnVolumeChanged request.
        {
            let mut canceled_before_poll = pin!(target_delegate.send_watch_notification(
                fidl_avrcp::NotificationEvent::VolumeChanged,
                current.clone(),
                0,
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(canceled_before_poll.as_mut().poll(&mut cx).is_pending());
        }
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("canceled waiter before poll does not send OnVolumeChanged");

        // Canceling all waiters while OnVolumeChanged is in flight keeps the existing request open
        // and does not issue a second overlapping OnVolumeChanged when another waiter arrives.
        let watch_responder = {
            let mut first_watch = pin!(target_delegate.send_watch_notification(
                fidl_avrcp::NotificationEvent::VolumeChanged,
                current.clone(),
                0,
            ));
            exec.run_until_stalled(&mut first_watch).expect_pending("first watch waiting");
            expect_on_volume_changed(&mut exec, &mut volume_stream)
        };

        let mut replacement_watch = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            current,
            0,
        ));
        exec.run_until_stalled(&mut replacement_watch)
            .expect_pending("replacement watch waiting on in-flight request");
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("no overlapping OnVolumeChanged while in-flight");

        watch_responder.send(UPDATED_VOLUME).expect("send updated volume");
        assert_eq!(
            exec.run_until_stalled(&mut replacement_watch)
                .expect("replacement watch resolves from in-flight request"),
            Ok(fidl_avrcp::Notification { volume: Some(UPDATED_VOLUME), ..Default::default() })
        );
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("no follow-up OnVolumeChanged without waiters");
    }

    #[fuchsia::test]
    fn dropping_woken_waiter_after_notify_preserves_next_generation_and_parking() {
        let mut exec = fasync::TestExecutor::new();
        let target_delegate = TargetDelegate::new();
        let (volume_proxy, mut volume_stream) =
            create_proxy_and_stream::<AbsoluteVolumeHandlerMarker>();
        assert_matches!(target_delegate.set_absolute_volume_handler(volume_proxy), Ok(()));

        let current =
            fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() };
        let mut waiter_one = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            current.clone(),
            0,
        ));
        let mut waiter_two = Some(Box::pin(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            current.clone(),
            0,
        )));
        exec.run_until_stalled(&mut waiter_one).expect_pending("waiter one waiting");
        exec.run_until_stalled(waiter_two.as_mut().unwrap()).expect_pending("waiter two waiting");

        let watch_responder = expect_on_volume_changed(&mut exec, &mut volume_stream);
        watch_responder.send(UPDATED_VOLUME).expect("send updated volume");

        // Even before the woken waiters are polled or dropped, the watcher parks immediately
        // instead of issuing a spurious follow-up OnVolumeChanged.
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("watcher parks immediately after notify_change");

        // A new waiter registers in the next generation.
        let mut next_gen_waiter = pin!(target_delegate.send_watch_notification(
            fidl_avrcp::NotificationEvent::VolumeChanged,
            current,
            0,
        ));
        exec.run_until_stalled(&mut next_gen_waiter).expect_pending("next-gen waiter waiting");

        // Dropping an unpolled waiter from the previous generation must not decrement
        // current_waiters for the new generation.
        drop(waiter_two.take());
        {
            let guard = target_delegate.inner.lock();
            let state =
                guard.absolute_volume_handler.as_ref().expect("handler active").state.inner.lock();
            assert_eq!(state.current_waiters, 1);
        }

        assert_eq!(
            exec.run_until_stalled(&mut waiter_one).expect("waiter one resolves"),
            Ok(fidl_avrcp::Notification { volume: Some(UPDATED_VOLUME), ..Default::default() })
        );

        let next_responder = expect_on_volume_changed(&mut exec, &mut volume_stream);
        next_responder.send(INITIAL_VOLUME).expect("send next volume");
        assert_eq!(
            exec.run_until_stalled(&mut next_gen_waiter).expect("next-gen waiter resolves"),
            Ok(fidl_avrcp::Notification { volume: Some(INITIAL_VOLUME), ..Default::default() })
        );
        exec.run_until_stalled(&mut volume_stream.next())
            .expect_pending("watcher parks after next-gen notification");
    }
}
